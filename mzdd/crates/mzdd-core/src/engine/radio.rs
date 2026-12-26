// SPDX-License-Identifier: GPL-3.0-or-later
//! Native FM scheduling. The guest owns the desired source. The hardware owns
//! the reported station. Command acceptance alone never fabricates a frequency.

use super::{err_ack, ok_ack, EngineStepOutput, MzdCoreEngine};
use crate::audio::{MediaInput, TauRouteEmission, TAU_ROUTE_CMD_SPACING_MS};
use crate::bus::HwBusCommand;
use mzd_protocol::{AckStatus, AudioStream, HalAck, RadioBand, VehicleRegion};

// Covers the last 4.2s route retry, its mute bracket and a tuner status cycle.
const FM_ACQUIRE_TIMEOUT_MS: u64 = 5_800;

#[derive(Debug, Clone, Copy)]
pub(super) enum Request {
    Tune { band: RadioBand, freq_khz: u32 },
    Seek { up: bool },
}

#[derive(Debug, Clone, Copy)]
pub(super) struct FmRequest {
    cmd: HwBusCommand,
    send_after_ms: u64,
    sent_ms: Option<u64>,
    deadline_ms: u64,
}

impl FmRequest {
    pub(super) fn next_deadline_ms(self, now_ms: u64) -> u64 {
        if self.sent_ms.is_none() && self.send_after_ms > now_ms {
            self.send_after_ms
        } else {
            self.deadline_ms
        }
    }
}

impl MzdCoreEngine {
    /// The current direct-control encoder is bench-verified on the NA grid only.
    /// Never infer a live channel grid from an unknown region or the CMU firmware.
    pub fn enable_live_fm(&mut self) -> bool {
        self.tuner.bus_tx_enabled = self.cfg.live_usb
            && !self.cfg.allow_sim_inject
            && self.cfg.region == VehicleRegion::NorthAmerica;
        self.tuner.bus_tx_enabled
    }

    fn radio_ready(&self, now_ms: u64) -> bool {
        self.is_tau_audio_allowed()
            && self.hal_ready
            && self.is_vip_alive(now_ms)
            && self.audio.tau_gate.routed
            && self.audio.tau_gate.is_tau_connected()
    }

    fn media_foreground(&self) -> bool {
        self.audio.active_stream() == AudioStream::Media
            && self.audio.tau_router.matches_stream(AudioStream::Media)
    }

    pub(super) fn fm_confirmed(&self) -> bool {
        self.audio.tau_gate.media_input() == MediaInput::Fm
            && self.audio.tau_gate.is_route_confirmed()
            && !self.audio.tau_gate.has_pending_tx()
    }

    pub(super) fn radio_command(
        &mut self,
        request: Request,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if let Request::Tune { band, freq_khz } = request {
            if !band.is_valid_frequency(self.cfg.region, freq_khz) {
                return err_ack(AckStatus::InvalidValue, "invalid radio frequency");
            }
        }
        if !self.cfg.allow_sim_inject {
            if !self.tuner.bus_tx_enabled {
                return err_ack(AckStatus::DisabledByPolicy, "native FM disabled");
            }
            if self.dual_rev.is_effective_reverse() {
                return err_ack(AckStatus::InhibitedByReverse, "radio inhibited in Reverse");
            }
            if !self.radio_ready(now_ms) || !self.media_foreground() {
                return err_ack(
                    AckStatus::BlockedByInterlock,
                    "TAU unavailable or prompt active",
                );
            }
            if matches!(request, Request::Seek { .. })
                && (!self.fm_confirmed() || self.tuner.freq_khz == 0 || self.fm_request.is_some())
            {
                return err_ack(
                    AckStatus::BlockedByInterlock,
                    "seek requires a tuned FM source",
                );
            }
        }
        let cmd = match request {
            Request::Tune { band, freq_khz } => match self.tuner.tune(band, freq_khz) {
                Ok(cmd) => cmd,
                Err(status) => return err_ack(status, "unsupported radio band or grid"),
            },
            Request::Seek { up } => self.tuner.seek(up),
        };
        if let Some(cmd) = cmd {
            // Coalesce a burst of dial detents into the latest target. Delayed
            // reports from superseded requests cannot confirm the replacement.
            self.cmu_return_deadline_ms = None;
            self.audio
                .tau_gate
                .retry_unconfirmed_input(MediaInput::Fm, now_ms);
            self.fm_request = Some(FmRequest {
                cmd,
                send_after_ms: now_ms.saturating_add(TAU_ROUTE_CMD_SPACING_MS),
                sent_ms: None,
                deadline_ms: now_ms.saturating_add(FM_ACQUIRE_TIMEOUT_MS),
            });
            ok_ack("FM request queued, awaiting tuner status", false)
        } else if self.cfg.allow_sim_inject {
            out.hal_events.push(self.tuner.to_hal_event());
            ok_ack(
                "simulated tuner updated",
                matches!(request, Request::Tune { .. }),
            )
        } else {
            err_ack(AckStatus::DisabledByPolicy, "tuner command unavailable")
        }
    }

    pub(super) fn fm_selected(&self) -> bool {
        self.tuner.bus_tx_enabled && (self.fm_request.is_some() || self.tuner.freq_khz != 0)
    }

    pub(super) fn release_fm(&mut self) {
        self.fm_request = None;
        self.audio.return_prompt_to_cmu();
        self.tuner.clear_hardware_station();
    }

    /// Media focus reclaims CMU after FM. Report zero only once the FM
    /// request has been cancelled before TX or the TAU has confirmed CMU.
    pub(super) fn request_cmu(
        &mut self,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> Result<(), HalAck> {
        let already_cmu = self.audio.tau_gate.cmu_already_selected();
        if !already_cmu {
            if self.dual_rev.is_effective_reverse() {
                return Err(err_ack(
                    AckStatus::InhibitedByReverse,
                    "source change inhibited in Reverse",
                ));
            }
            if !self.radio_ready(now_ms) {
                return Err(err_ack(AckStatus::BlockedByInterlock, "TAU unavailable"));
            }
        }
        self.release_fm();
        if already_cmu {
            self.cmu_return_deadline_ms = None;
            out.hal_events.push(self.tuner.to_hal_event());
        } else {
            if self.media_foreground() {
                self.audio
                    .tau_gate
                    .retry_unconfirmed_input(MediaInput::Cmu, now_ms);
            }
            self.cmu_return_deadline_ms = Some(now_ms.saturating_add(FM_ACQUIRE_TIMEOUT_MS));
        }
        Ok(())
    }

    pub(super) fn poll_audio_route(
        &mut self,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> Option<TauRouteEmission> {
        let allowed = self.is_tau_audio_allowed();
        if !self.tuner.bus_tx_enabled {
            return self.audio.tau_gate.poll_route_detailed(now_ms, allowed);
        }
        let ready = self.radio_ready(now_ms);
        let reversing = self.dual_rev.is_effective_reverse();
        if self.fm_selected()
            && (!ready
                || (self.media_foreground() && self.audio.tau_gate.fm_confirmation_lost(now_ms))
                || self
                    .fm_request
                    .is_some_and(|p| reversing || now_ms >= p.deadline_ms))
        {
            self.flight.record(
                now_ms,
                "radio",
                "FM interrupted or timed out, requesting CMU media",
            );
            self.release_fm();
            out.hal_events.push(self.tuner.to_hal_event());
        }
        let target = if self.fm_selected() {
            MediaInput::Fm
        } else {
            MediaInput::Cmu
        };
        let can_switch = ready && !reversing && self.media_foreground();
        let emission = self
            .audio
            .tau_gate
            .poll_media_route(now_ms, allowed, can_switch, target);
        if let Some(deadline) = self.cmu_return_deadline_ms {
            if !ready || now_ms >= deadline {
                self.cmu_return_deadline_ms = None;
                self.flight
                    .record(now_ms, "radio", "CMU return unconfirmed or interrupted");
            } else if self.media_foreground()
                && self.audio.tau_gate.media_input() == MediaInput::Cmu
                && self.audio.tau_gate.is_route_confirmed()
                && !self.audio.tau_gate.has_pending_tx()
            {
                self.cmu_return_deadline_ms = None;
                out.hal_events.push(self.tuner.to_hal_event());
            }
        }
        if can_switch && self.fm_confirmed() && emission.is_none() {
            if let Some(request) = &mut self.fm_request {
                if request.sent_ms.is_none() && now_ms >= request.send_after_ms {
                    request.sent_ms = Some(now_ms);
                    out.bus_tx.push(request.cmd);
                    self.flight
                        .record(now_ms, "radio", &format!("FM dispatch {:?}", request.cmd));
                }
            }
        }
        emission
    }

    pub(super) fn on_fm_channel(&mut self, step: u16, now_ms: u64, out: &mut EngineStepOutput) {
        let Some(request) = self.fm_request else {
            return;
        };
        if !self.fm_confirmed()
            || !self.media_foreground()
            || !self.radio_ready(now_ms)
            || self.dual_rev.is_effective_reverse()
            || now_ms >= request.deadline_ms
            || !request.sent_ms.is_some_and(|sent| now_ms > sent)
            || step == 0
        {
            return;
        }
        let (min, max, spacing) = RadioBand::Fm.region_grid(self.cfg.region);
        let khz = min + u32::from(step - 1) * spacing;
        if khz > max {
            return;
        }
        match request.cmd {
            HwBusCommand::RadioDirectTune { freq_khz, .. } if freq_khz == khz => {}
            HwBusCommand::RadioSeek { .. } if khz != self.tuner.freq_khz => {}
            _ => return,
        }
        self.tuner.clear_hardware_station();
        self.tuner.freq_khz = khz;
        self.fm_request = None;
        self.flight
            .record(now_ms, "radio", &format!("FM confirmed khz={khz}"));
        out.hal_events.push(self.tuner.to_hal_event());
    }
}
