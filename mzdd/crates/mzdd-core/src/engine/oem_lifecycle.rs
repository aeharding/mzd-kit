// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed OEM HUD, vehicle settings, maintenance, and OS lifecycle command handlers (zero re-matching).

use super::state::MzdCoreEngine;
use super::types::{err_ack, ok_ack, EngineStepOutput, LifecycleRequest, UsbUpdateRequest};
use crate::bus::HwBusCommand;
use crate::power::{evaluate_lifecycle_interlock, evaluate_usb_try_interlock};
use crate::settings::{is_persisted_hud_key, SettingWriteContext};
use mzd_protocol::{
    AckStatus, CapabilitySupport, HalAck, HalEvent, HudGuidanceSource, IgnitionState,
    InterlockBlock, MaintenanceAction, MaintenanceActionKind, UsbBundleInfo, UsbUpdateMode,
    VehicleSettingKey, VehicleSettingValue,
};

pub(super) struct HudNavUpdate<'a> {
    pub(super) source: HudGuidanceSource,
    pub(super) maneuver: &'a str,
    pub(super) distance_m: u32,
    pub(super) road: Option<&'a str>,
    pub(super) speed_limit_kph: Option<u16>,
}

impl MzdCoreEngine {
    pub(super) fn clear_hud_for_safety(
        &mut self,
        reason: &str,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.backlight.on_nav_cleared();
        self.hud.clear_for_safety(
            reason,
            &mut self.oem,
            &mut self.hud_tx,
            now_ms,
            &mut self.flight,
            out,
        );
    }

    fn apply_nav_wake(
        &mut self,
        maneuver: &str,
        distance_m: u32,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if self.backlight.on_nav_maneuver(maneuver, distance_m, now_ms) {
            out.desired_pwm = Some(self.effective_lvds_pwm());
            out.hal_events
                .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
        }
    }

    pub(super) fn handle_set_hud_nav(
        &mut self,
        nav: HudNavUpdate<'_>,
        client_id: u64,
        rev: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        let HudNavUpdate {
            source,
            maneuver,
            distance_m,
            road,
            speed_limit_kph,
        } = nav;
        match self.oem.set_hud_nav(source, rev) {
            Ok(()) => {
                self.apply_nav_wake(maneuver, distance_m, now_ms, out);
                self.hud.set_nav_owner_client(client_id);
                let hud_tx_allowed = self.oem.policy.hud_live_tx
                    && self.power.acc_on()
                    && !self.power.is_stealth_dark()
                    && !self.power.is_quiescing();
                if hud_tx_allowed {
                    let use_imperial = self.hud.use_imperial();
                    let em = self.hud_tx.update(
                        maneuver,
                        distance_m,
                        road,
                        speed_limit_kph,
                        use_imperial,
                    );
                    if !em.cmds.is_empty() {
                        out.bus_tx.extend(em.cmds);
                        if em.cleared {
                            self.flight
                                .record(now_ms, "hud", "hud_nav_clear reason=noturn");
                        } else {
                            let safe_street = em.street_display.replace('"', "'");
                            self.flight.record(
                                now_ms,
                                "hud",
                                &format!(
                                    "hud_nav_tx icon={} dist={}u{} spd={}u{} sync={} street=\"{}\"",
                                    em.dir_icon,
                                    em.dist_x10,
                                    em.dist_unit,
                                    em.speed_limit,
                                    em.speed_unit,
                                    em.sync_bit,
                                    safe_street,
                                ),
                            );
                        }
                    }
                }
                self.hud.sync_owner_in_status(&self.oem, out);
                ok_ack("hud guidance updated", false)
            }
            Err(status) => {
                if matches!(status, AckStatus::Unsupported | AckStatus::DisabledByPolicy) {
                    self.apply_nav_wake(maneuver, distance_m, now_ms, out);
                }
                err_ack(status, "hud guidance rejected")
            }
        }
    }

    pub(super) fn handle_set_hud_brightness(
        &mut self,
        percent: u8,
        rev: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if rev {
            return err_ack(
                AckStatus::InhibitedByReverse,
                "hud brightness inhibited in reverse",
            );
        }
        if self.oem.policy.hud_support == CapabilitySupport::Unsupported {
            return err_ack(AckStatus::Unsupported, "hud unsupported on this vehicle");
        }
        if !self.oem.policy.hud_live_tx {
            return err_ack(
                AckStatus::DisabledByPolicy,
                "hud live TX disabled by policy",
            );
        }
        if !self.oem.settings.is_hud_live_confirmed() {
            return err_ack(
                AckStatus::BlockedByInterlock,
                "hud hardware not yet confirmed on vehicle bus",
            );
        }
        if self.power.ignition != IgnitionState::Run
            || !self.power.acc_on()
            || self.power.is_stealth_dark()
            || self.power.is_quiescing()
        {
            return err_ack(
                AckStatus::BlockedByInterlock,
                "hud brightness requires ignition on",
            );
        }
        match self.oem.set_hud_brightness(percent, rev) {
            Ok(()) => {
                if let Some((bus_cmd, setting_ev)) = self
                    .oem
                    .settings
                    .record_hud_brightness_pct_tx(percent, now_ms)
                {
                    let tx_suffix = self.format_bus_tx_suffix(bus_cmd);
                    self.flight.record(
                        now_ms,
                        "hud",
                        &format!("hud_brightness_tx pct={percent}{tx_suffix}"),
                    );
                    out.bus_tx.push(bus_cmd);
                    if let Some(ev) = setting_ev {
                        out.hal_events.push(ev);
                    }
                    out.persistence.hw_prefs = true;
                }
                ok_ack("hud brightness updated", true)
            }
            Err(status) => err_ack(status, "hud brightness rejected"),
        }
    }

    pub(super) fn handle_clear_hud(
        &mut self,
        source: HudGuidanceSource,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        match self.oem.clear_hud(source) {
            Ok(()) => {
                if self.oem.hud_owner().is_none() {
                    self.backlight.on_nav_cleared();
                    self.hud.clear_nav_owner_client();
                    if self.oem.policy.hud_live_tx {
                        let cmds = self.hud_tx.clear();
                        if !cmds.is_empty() {
                            out.bus_tx.extend(cmds);
                            self.flight
                                .record(now_ms, "hud", "hud_nav_clear reason=cmd");
                        }
                    }
                }
                self.hud.sync_owner_in_status(&self.oem, out);
                ok_ack("hud cleared", false)
            }
            Err(status) => {
                if status == AckStatus::Unsupported {
                    self.backlight.on_nav_cleared();
                }
                err_ack(status, "hud clear rejected")
            }
        }
    }

    pub(super) fn handle_set_vehicle_setting(
        &mut self,
        key_id: VehicleSettingKey,
        key: &str,
        value: VehicleSettingValue,
        rev: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        let ctx = SettingWriteContext {
            reverse_active: rev,
            ignition_active: self.power.ignition == IgnitionState::Run
                && self.power.acc_on()
                && !self.power.is_stealth_dark()
                && !self.power.is_quiescing(),
            is_parked: self.telem.is_parked(),
            now_ms,
        };
        match self.oem.set_vehicle_setting(key_id, key, value, ctx) {
            Ok((resolved_id, resolved_key, bus_cmd)) => {
                let tx_suffix = self.format_bus_tx_suffix(bus_cmd);
                self.flight.record(
                    now_ms,
                    "veh_setting",
                    &format!("veh_setting_tx key={resolved_key} val={value:?}{tx_suffix}"),
                );
                out.bus_tx.push(bus_cmd);
                out.hal_events.push(HalEvent::VehicleSetting {
                    key_id: resolved_id,
                    key: resolved_key,
                    value,
                });
                if is_persisted_hud_key(resolved_id) {
                    out.persistence.hw_prefs = true;
                }
                if self.cfg.virtual_cmu_profile
                    && resolved_id == VehicleSettingKey::DistanceUnitMiles
                {
                    if let VehicleSettingValue::Bool(miles) = value {
                        self.sim_sync_dist_unit_from_setting(miles, out);
                    }
                }
                ok_ack("vehicle setting updated", true)
            }
            Err((status, reason)) => err_ack(status, reason),
        }
    }

    /// Replay persisted `0x0133` ADD HUD settings strictly once per power cycle once VIP bus
    /// handshake is ready, HUD TX is verified & enabled, ignition is `Run`, ACC is on, and
    /// neither Reverse nor stealth/quiesce sleep is active.
    pub(super) fn try_sync_persisted_hud_settings(
        &mut self,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if !self.oem.settings.has_pending_hud_boot_sync()
            || !self.guest.hal_ready()
            || self.oem.policy.hud_support != CapabilitySupport::Verified
            || !self.oem.policy.hud_live_tx
            || !self.oem.policy.bcm_live_tx
            || self.power.ignition != IgnitionState::Run
            || !self.power.acc_on()
            || self.power.is_stealth_dark()
            || self.power.is_quiescing()
            || self.dual_rev.is_effective_reverse()
        {
            return;
        }
        let _ = self
            .oem
            .settings
            .sync_policy(self.oem.policy.bcm_live_tx, self.oem.policy.hud_live_tx);
        let (tx_list, events) = self.oem.settings.take_hud_boot_sync_tx(now_ms);
        if tx_list.is_empty() && events.is_empty() {
            return;
        }
        let mut keys = Vec::with_capacity(tx_list.len());
        for (key, _val, cmd) in tx_list {
            keys.push(key.as_str());
            out.bus_tx.push(cmd);
        }
        if !keys.is_empty() {
            self.flight.record(
                now_ms,
                "hud",
                &format!(
                    "hud_prefs_boot_sync count={} keys={}",
                    keys.len(),
                    keys.join(",")
                ),
            );
        }
        out.hal_events.extend(events);
    }

    pub(super) fn handle_maintenance_action(
        &mut self,
        act: MaintenanceAction,
        rev: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        let Ok(kind) = act.kind() else {
            return err_ack(AckStatus::InvalidValue, "unknown maintenance action");
        };
        let is_write = kind != MaintenanceActionKind::PollEngineConf;
        if is_write && rev {
            return err_ack(
                AckStatus::InhibitedByReverse,
                "maintenance write inhibited in reverse",
            );
        }
        if is_write
            && (self.telem.speed_kph_x10() > 0
                || self.power.ignition != IgnitionState::Run
                || !self.power.acc_on()
                || self.power.is_stealth_dark()
                || self.power.is_quiescing())
        {
            return err_ack(
                AckStatus::BlockedByInterlock,
                "maintenance write requires parked IG-ON active state",
            );
        }
        if let Err(reason) = act.validate() {
            return err_ack(AckStatus::InvalidValue, reason);
        }
        let bus_cmd = HwBusCommand::MaintenanceAction(act);
        let wire = match self.cfg.bus_tx_wire_fmt {
            Some(fmt_fn) => fmt_fn(bus_cmd),
            None => format!(
                "action={} val={} dist={}",
                act.action, act.value_u8, act.distance_u32
            ),
        };
        self.flight.record(
            now_ms,
            "maint",
            &format!("maint_tx action={kind:?} wire={wire}"),
        );
        out.bus_tx.push(bus_cmd);
        self.eco.arm_maint_release(kind, act.value_u8, now_ms);
        if self.cfg.virtual_cmu_profile {
            self.apply_virtual_cmu_maintenance_action(kind, act.value_u8, out);
        }
        ok_ack("maintenance action queued", false)
    }

    pub(super) fn handle_usb_update(
        &mut self,
        mode: UsbUpdateMode,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        let bundle = match mode {
            UsbUpdateMode::ApplyStaged => {
                if !self.can_two_stage_flash() {
                    let detail = if self.cfg.boot.live_usb {
                        "staged update unavailable in Live-USB Try mode"
                    } else {
                        "staged update unavailable: Two-Stage /dev/mmcblk0p4 not installed"
                    };
                    self.flight.record(
                        now_ms,
                        "lifecycle",
                        &format!("CmdUsbUpdate(ApplyStaged) unsupported ({detail})"),
                    );
                    return err_ack(AckStatus::Unsupported, detail);
                }
                UsbBundleInfo::absent()
            }
            UsbUpdateMode::Install | UsbUpdateMode::Try => {
                let Some(bundle) = self
                    .guest
                    .usb_bundle()
                    .cloned()
                    .filter(|b| b.present && !b.bundle_dir.is_empty())
                else {
                    return err_ack(AckStatus::BadRequest, "no verified usb bundle present");
                };
                if mode == UsbUpdateMode::Install {
                    if !self.can_two_stage_flash() {
                        let detail = if self.cfg.boot.live_usb {
                            "usb install unavailable in Live-USB Try mode"
                        } else {
                            "usb install unavailable: Two-Stage /dev/mmcblk0p4 not installed"
                        };
                        self.flight.record(
                            now_ms,
                            "lifecycle",
                            &format!("CmdUsbUpdate(Install) unsupported ({detail})"),
                        );
                        return err_ack(AckStatus::Unsupported, detail);
                    }
                    if !bundle.can_install {
                        self.flight.record(
                            now_ms,
                            "lifecycle",
                            "CmdUsbUpdate(Install) unsupported (bundle can_install=false)",
                        );
                        return err_ack(
                            AckStatus::Unsupported,
                            "usb bundle does not support install (try-only)",
                        );
                    }
                }
                bundle
            }
        };
        let block = match mode {
            UsbUpdateMode::Install | UsbUpdateMode::ApplyStaged => {
                evaluate_lifecycle_interlock(self.interlock_inputs(now_ms), true)
            }
            UsbUpdateMode::Try => evaluate_usb_try_interlock(self.interlock_inputs(now_ms)),
        };
        if block == InterlockBlock::None {
            self.flight
                .record(now_ms, "lifecycle", &format!("CmdUsbUpdate({mode:?}) ok"));
            LifecycleRequest::merge_into(
                &mut out.lifecycle_request,
                Some(LifecycleRequest::UsbUpdate(UsbUpdateRequest {
                    mode,
                    bundle,
                })),
            );
            ok_ack("usb_update scheduled", false)
        } else {
            err_ack(AckStatus::BlockedByInterlock, "usb_update blocked")
        }
    }

    pub(super) fn handle_reboot_stock(
        &mut self,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if !self.can_reboot_stock_available() {
            self.flight.record(
                now_ms,
                "lifecycle",
                "CmdRebootStock unsupported (no stock reboot path)",
            );
            return err_ack(
                AckStatus::Unsupported,
                "stock reboot unavailable: missing stock backup",
            );
        }
        if self.reboot_stock_interlock(now_ms) == InterlockBlock::None {
            self.flight.record(now_ms, "lifecycle", "CmdRebootStock ok");
            LifecycleRequest::merge_into(
                &mut out.lifecycle_request,
                Some(LifecycleRequest::RebootStock),
            );
            ok_ack("rebooting to stock", false)
        } else {
            err_ack(AckStatus::BlockedByInterlock, "reboot_stock blocked")
        }
    }

    pub(super) fn handle_enter_boot_menu(
        &mut self,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if !self.can_reboot_stock_available() {
            self.flight.record(
                now_ms,
                "lifecycle",
                "CmdEnterBootMenu unsupported (no boot menu path)",
            );
            return err_ack(
                AckStatus::Unsupported,
                "boot menu unavailable: missing Path A boot-state or stock backup",
            );
        }
        if self.reboot_stock_interlock(now_ms) == InterlockBlock::None {
            self.flight
                .record(now_ms, "lifecycle", "CmdEnterBootMenu ok");
            if !self.cfg.virtual_cmu_profile {
                out.persistence.guest_storage_sync = true;
                self.request_or_arm_boot_menu(now_ms, out);
            }
            ok_ack("entering boot menu", false)
        } else {
            err_ack(AckStatus::BlockedByInterlock, "enter_boot_menu blocked")
        }
    }

    pub(super) fn handle_uninstall(&mut self, now_ms: u64, out: &mut EngineStepOutput) -> HalAck {
        if !self.can_two_stage_flash() {
            let detail = if self.cfg.boot.live_usb {
                "uninstall unavailable in Live-USB Try mode"
            } else {
                "uninstall unavailable: Two-Stage /dev/mmcblk0p4 not installed"
            };
            self.flight.record(
                now_ms,
                "lifecycle",
                &format!("CmdUninstall unsupported ({detail})"),
            );
            return err_ack(AckStatus::Unsupported, detail);
        }
        let block = evaluate_lifecycle_interlock(self.interlock_inputs(now_ms), true);
        if block == InterlockBlock::None {
            self.flight.record(now_ms, "lifecycle", "CmdUninstall ok");
            LifecycleRequest::merge_into(
                &mut out.lifecycle_request,
                Some(LifecycleRequest::Uninstall),
            );
            ok_ack("uninstall scheduled", false)
        } else {
            err_ack(AckStatus::BlockedByInterlock, "uninstall blocked")
        }
    }
}
