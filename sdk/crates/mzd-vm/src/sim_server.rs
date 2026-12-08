// SPDX-License-Identifier: GPL-3.0-or-later
//! Built-in in-process `PROTOCOL_V1` virtual CMU server for `mzd-vm`.
//!
//! Uses canonical `mzd-protocol` codecs and transports (`StateShmWriter`, `HalServer`,
//! `InputServer`, `HalHello`, `HalEvent`, `HalCommand`, `SimInject`) so every `mzd-protocol`
//! Guest, `mzdctl`, `hello-cmu`, and `mzd-check` connects 1:1 identically to `mzdd` / `mzdd-sim`.

use mzd_protocol::{
    AckStatus, AudioEqDescriptor, AudioEqParam, AudioStream, CameraSignalState, CapabilitySupport,
    DrmYieldReason, GUEST_CAP_REVERSE_RENDER, GUEST_QUIESCE_BUDGET_MS, GuestStorageBacking,
    GuestStorageInfo, HAL_SOCK_FILE, HEALTHY_FILE, HalAck, HalCommand, HalConn, HalEvent, HalFrame,
    HalHello, HalServer, INPUT_FLAG_SIM, INPUT_SOCK_FILE, IgnitionState, InputServer,
    MAX_PLAUSIBLE_BATTERY_MV, MzdFlags, NightModePolicy, ProtocolError, RadioBand, ReverseSource,
    STATE_SHM_FILE, ShutdownReason, SimInject, StateShmWriter, StateSnapshot, VehicleGear,
    VideoStandard, endpoint_path,
};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Instant;

const MAX_HAL_CLIENTS: usize = 16;

/// Handle to a running virtual CMU `PROTOCOL_V1` simulator thread.
/// Automatically signals clean stop and joins on `Drop`.
pub struct SimServerHandle {
    run_dir: PathBuf,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl SimServerHandle {
    /// Start the virtual CMU server bound to `run_dir` (`state.shm`, `hal.sock`, `input.sock`).
    pub fn start(run_dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(run_dir)?;
        let _ = fs::set_permissions(run_dir, fs::Permissions::from_mode(0o750));

        let shm_path = endpoint_path(run_dir, STATE_SHM_FILE);
        let hal_path = endpoint_path(run_dir, HAL_SOCK_FILE);
        let input_path = endpoint_path(run_dir, INPUT_SOCK_FILE);

        let initial = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
            battery_mv: 12_600,
            backlight_pct: 70,
            volume: 20,
            max_volume: 63,
            active_stream: AudioStream::Media as u8,
            gear: VehicleGear::Park as u8,
            ignition: IgnitionState::Run as u8,
            camera_sig_state: CameraSignalState::Unknown as u8,
            boot_phase: 1,
            ..StateSnapshot::default()
        };
        let shm_writer = StateShmWriter::create(&shm_path, &initial)?;
        let hal_server = HalServer::bind(&hal_path)?;
        let input_server = InputServer::bind(&input_path)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let run_dir_bg = run_dir.to_path_buf();

        let join = thread::Builder::new()
            .name("mzd-vm-sim".to_string())
            .spawn(move || {
                run_sim_loop(
                    run_dir_bg,
                    shm_writer,
                    initial,
                    hal_server,
                    input_server,
                    stop_bg,
                );
            })?;

        Ok(Self {
            run_dir: run_dir.to_path_buf(),
            stop,
            join: Some(join),
        })
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for SimServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct SimState {
    run_dir: PathBuf,
    snap: StateSnapshot,
    dimmer_level: u8,
    video_standard: VideoStandard,
    cam_power_good: bool,
    eq: BTreeMap<AudioEqParam, i8>,
    media_vol: u8,
    nav_vol: u8,
    call_vol: u8,
    reverse_source: ReverseSource,
    guest_caps: u32,
    tuner_band: RadioBand,
    tuner_freq_khz: u32,
    tuner_station: Option<String>,
}

impl SimState {
    fn new(run_dir: PathBuf, snap: StateSnapshot) -> Self {
        let mut eq = BTreeMap::new();
        for p in [
            AudioEqParam::Bass,
            AudioEqParam::Treble,
            AudioEqParam::Fade,
            AudioEqParam::Balance,
            AudioEqParam::SpeedVolume,
            AudioEqParam::Centerpoint,
            AudioEqParam::Audiopilot,
        ] {
            eq.insert(p, 0);
        }
        Self {
            run_dir,
            media_vol: snap.volume,
            nav_vol: snap.volume,
            call_vol: snap.volume,
            snap,
            dimmer_level: 7,
            video_standard: VideoStandard::Ntsc,
            cam_power_good: false,
            eq,
            reverse_source: ReverseSource::Sim,
            guest_caps: 0,
            tuner_band: RadioBand::Fm,
            tuner_freq_khz: 89_900,
            tuner_station: Some("MZD-FM".to_string()),
        }
    }

    fn build_hello(&self) -> HalHello {
        let bose = self.snap.has_flag(MzdFlags::BOSE_AMP);
        HalHello {
            board_id: "mzd-vm-gen1-sim".to_string(),
            display: [800, 480],
            has_backup_camera: true,
            has_carplay: true,
            has_tuner: true,
            has_hud: false,
            hud_support: CapabilitySupport::OptInExperimental,
            hud_live_tx_enabled: false,
            bose_amp: bose,
            max_volume: self.snap.max_volume,
            region: mzd_protocol::VehicleRegion::NorthAmerica,
            boot1_bytes: 0,
            verified_eq_mask: 0x1F,
            verified_bcm_mask: 0,
            audio_eq: vec![
                AudioEqDescriptor {
                    param: AudioEqParam::Bass,
                    support: CapabilitySupport::Verified,
                    min: -6,
                    max: 6,
                    default: 0,
                    live_tx: true,
                },
                AudioEqDescriptor {
                    param: AudioEqParam::Treble,
                    support: CapabilitySupport::Verified,
                    min: -6,
                    max: 6,
                    default: 0,
                    live_tx: true,
                },
                AudioEqDescriptor {
                    param: AudioEqParam::Fade,
                    support: CapabilitySupport::Verified,
                    min: -6,
                    max: 6,
                    default: 0,
                    live_tx: true,
                },
                AudioEqDescriptor {
                    param: AudioEqParam::Balance,
                    support: CapabilitySupport::Verified,
                    min: -6,
                    max: 6,
                    default: 0,
                    live_tx: true,
                },
                AudioEqDescriptor {
                    param: AudioEqParam::SpeedVolume,
                    support: CapabilitySupport::Verified,
                    min: 0,
                    max: 5,
                    default: 0,
                    live_tx: true,
                },
                AudioEqDescriptor {
                    param: AudioEqParam::Centerpoint,
                    support: CapabilitySupport::OptInExperimental,
                    min: 0,
                    max: 1,
                    default: 0,
                    live_tx: bose,
                },
                AudioEqDescriptor {
                    param: AudioEqParam::Audiopilot,
                    support: CapabilitySupport::OptInExperimental,
                    min: 0,
                    max: 1,
                    default: 0,
                    live_tx: bose,
                },
            ],
            vehicle_settings: Vec::new(),
            guest_storage: GuestStorageInfo {
                path: "/var/lib/mzd/guest/demo-guest".to_string(),
                backing: GuestStorageBacking::Memory,
                quota_bytes: 64 * 1024 * 1024,
            },
        }
    }

    fn audio_event(&self) -> HalEvent {
        let stream = AudioStream::try_from(self.snap.active_stream).unwrap_or(AudioStream::Media);
        HalEvent::Audio {
            active_stream: stream,
            latched_stream: stream,
            volume: self.snap.volume,
            media_volume: self.media_vol,
            nav_volume: self.nav_vol,
            call_volume: self.call_vol,
            max_volume: self.snap.max_volume,
            muted: self.snap.has_flag(MzdFlags::MUTED),
            ducked: self.snap.has_flag(MzdFlags::DUCKED),
            mic_enabled: false,
            bose_amp: self.snap.has_flag(MzdFlags::BOSE_AMP),
            eq: self.eq.clone(),
        }
    }

    fn display_event(&self) -> HalEvent {
        HalEvent::Display {
            backlight_pct: self.snap.backlight_pct,
            scrim_alpha: self.snap.scrim_alpha,
            night_mode: self.snap.has_flag(MzdFlags::NIGHT_MODE),
            screen_off: self.snap.has_flag(MzdFlags::SCREEN_OFF),
            drm_failover: self.snap.has_flag(MzdFlags::DRM_FAILOVER),
            reverse_override: self.snap.has_flag(MzdFlags::REVERSE_ACTIVE),
            last_wake: None,
        }
    }

    fn power_event(&self) -> HalEvent {
        HalEvent::Power {
            acc_on: self.snap.has_flag(MzdFlags::ACC_ON),
            ignition: IgnitionState::try_from(self.snap.ignition).unwrap_or(IgnitionState::Run),
            battery_mv: self.snap.battery_mv_opt(),
            prewake_active: self.snap.has_flag(MzdFlags::PREWAKE_ACTIVE),
            stealth_dark: self.snap.has_flag(MzdFlags::STEALTH_DARK),
            quiescing: self.snap.has_flag(MzdFlags::QUIESCING),
        }
    }

    fn reverse_event(&self) -> HalEvent {
        HalEvent::Reverse {
            engaged: self.snap.has_flag(MzdFlags::REVERSE_ACTIVE),
            source: self.reverse_source,
        }
    }

    fn tuner_event(&self) -> HalEvent {
        HalEvent::Tuner {
            band: self.tuner_band,
            freq_khz: self.tuner_freq_khz,
            station: self.tuner_station.clone(),
            radio_text: None,
            pty: None,
            stereo: self.tuner_band == RadioBand::Fm,
            signal: 85,
            hd_subchannel: None,
        }
    }
}

fn send_initial_burst(client: &HalConn, st: &SimState) -> Result<(), ProtocolError> {
    client.send_hello(st.build_hello())?;
    client.send_event(st.power_event())?;
    client.send_event(st.display_event())?;
    client.send_event(st.audio_event())?;
    client.send_event(st.reverse_event())?;
    client.send_event(st.tuner_event())?;
    Ok(())
}

fn broadcast_event(clients: &mut Vec<HalConn>, ev: HalEvent) {
    let frame = HalFrame::Event(ev);
    clients.retain(|c| c.send_frame(&frame).is_ok());
}

fn run_sim_loop(
    run_dir: PathBuf,
    mut shm: StateShmWriter,
    initial: StateSnapshot,
    hal_server: HalServer,
    mut input_server: InputServer,
    stop: Arc<AtomicBool>,
) {
    let start = Instant::now();
    let mut st = SimState::new(run_dir, initial);
    let mut hal_clients: Vec<HalConn> = Vec::new();
    let mut input_seq: u32 = 1;

    while !stop.load(Ordering::Acquire) {
        let _ = input_server.accept_ready();

        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(1 + hal_clients.len());
        fds.push(libc::pollfd {
            fd: hal_server.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        for c in &hal_clients {
            fds.push(libc::pollfd {
                fd: c.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }

        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 10) };
        let _ = input_server.accept_ready();
        if rc <= 0 {
            continue;
        }

        // 1. Accept waiting hal.sock clients
        if (fds[0].revents & libc::POLLIN) != 0 {
            while let Ok(Some(client)) = hal_server.accept_nonblocking() {
                if hal_clients.len() >= MAX_HAL_CLIENTS {
                    break;
                }
                if send_initial_burst(&client, &st).is_ok() {
                    hal_clients.push(client);
                }
            }
        }

        // 2. Service ready hal.sock clients
        let mut ready_cmds: Vec<(usize, u32, bool, HalCommand)> = Vec::new();
        let mut unknown_ops: Vec<(usize, u16)> = Vec::new();
        let mut dead_hal: Vec<usize> = Vec::new();
        let hal_count = hal_clients.len().min(fds.len().saturating_sub(1));

        for i in 0..hal_count {
            let rev = fds[1 + i].revents;
            if (rev & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
                && (rev & libc::POLLIN) == 0
            {
                dead_hal.push(i);
                continue;
            }
            if (rev & libc::POLLIN) != 0 {
                loop {
                    match hal_clients[i].try_recv() {
                        Ok(Some(HalFrame::Command { id, want_ack, cmd })) => {
                            ready_cmds.push((i, id, want_ack, cmd));
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(ProtocolError::UnknownOpcode(op)) => {
                            unknown_ops.push((i, op));
                            break;
                        }
                        Err(_) => {
                            dead_hal.push(i);
                            break;
                        }
                    }
                }
            }
        }

        for (client_idx, op) in unknown_ops {
            let ack = HalAck {
                status: AckStatus::UnknownOpcode,
                detail: format!("unknown opcode 0x{op:04x}"),
                persisted: false,
            };
            if let Some(c) = hal_clients.get(client_idx)
                && c.send_ack(0, ack).is_err()
            {
                dead_hal.push(client_idx);
            }
        }

        for (client_idx, id, want_ack, cmd) in ready_cmds {
            let mut events: Vec<HalEvent> = Vec::new();
            let ack = handle_command(
                cmd,
                &mut st,
                &mut shm,
                start,
                &mut input_server,
                &mut input_seq,
                &mut events,
            );
            if want_ack
                && let Some(c) = hal_clients.get(client_idx)
                && c.send_ack(id, ack).is_err()
            {
                dead_hal.push(client_idx);
            }
            for ev in events {
                broadcast_event(&mut hal_clients, ev);
            }
        }

        if !dead_hal.is_empty() {
            dead_hal.sort_unstable();
            dead_hal.dedup();
            for i in dead_hal.into_iter().rev() {
                if i < hal_clients.len() {
                    hal_clients.swap_remove(i);
                }
            }
        }
    }
}

fn ok_ack() -> HalAck {
    HalAck {
        status: AckStatus::Ok,
        detail: String::new(),
        persisted: false,
    }
}

fn err_ack(status: AckStatus, detail: &str) -> HalAck {
    HalAck {
        status,
        detail: detail.to_string(),
        persisted: false,
    }
}

fn handle_command(
    cmd: HalCommand,
    st: &mut SimState,
    shm: &mut StateShmWriter,
    start: Instant,
    input_server: &mut InputServer,
    input_seq: &mut u32,
    events: &mut Vec<HalEvent>,
) -> HalAck {
    let mut dirty = false;
    let ack = match cmd {
        HalCommand::SetVolume { level, stream } => {
            if level > st.snap.max_volume {
                err_ack(AckStatus::InvalidValue, "volume exceeds max_volume")
            } else {
                let target = stream.unwrap_or_else(|| {
                    AudioStream::try_from(st.snap.active_stream).unwrap_or(AudioStream::Media)
                });
                match target {
                    AudioStream::Nav => st.nav_vol = level,
                    AudioStream::Call => st.call_vol = level,
                    _ => st.media_vol = level,
                }
                st.snap.active_stream = target as u8;
                st.snap.volume = level;
                dirty = true;
                events.push(st.audio_event());
                ok_ack()
            }
        }
        HalCommand::AdjustVolume { delta } => {
            let next =
                (i32::from(st.snap.volume) + delta).clamp(0, i32::from(st.snap.max_volume)) as u8;
            st.snap.volume = next;
            st.media_vol = next;
            dirty = true;
            events.push(st.audio_event());
            ok_ack()
        }
        HalCommand::SetMute { muted } => {
            set_flag(&mut st.snap.flags, MzdFlags::MUTED, muted);
            dirty = true;
            events.push(st.audio_event());
            ok_ack()
        }
        HalCommand::SetAudioFocus { stream, active } => {
            if active {
                st.snap.active_stream = stream as u8;
            }
            set_flag(
                &mut st.snap.flags,
                MzdFlags::DUCKED,
                active && matches!(stream, AudioStream::Nav | AudioStream::Voice),
            );
            dirty = true;
            events.push(st.audio_event());
            ok_ack()
        }
        HalCommand::SetVolumeHudHold { .. } => ok_ack(),
        HalCommand::SetEq { param, value } => {
            if st.snap.has_flag(MzdFlags::REVERSE_ACTIVE) {
                err_ack(
                    AckStatus::InhibitedByReverse,
                    "audio EQ inhibited in reverse",
                )
            } else {
                let valid = match param {
                    AudioEqParam::Bass
                    | AudioEqParam::Treble
                    | AudioEqParam::Fade
                    | AudioEqParam::Balance => (-6..=6).contains(&value),
                    AudioEqParam::SpeedVolume => (0..=5).contains(&value),
                    AudioEqParam::Centerpoint | AudioEqParam::Audiopilot => {
                        (0..=1).contains(&value)
                    }
                };
                if !valid {
                    err_ack(AckStatus::InvalidValue, "EQ value out of range")
                } else {
                    st.eq.insert(param, value);
                    events.push(st.audio_event());
                    ok_ack()
                }
            }
        }
        HalCommand::SetBrightness { percent } => {
            if percent > 100 {
                err_ack(AckStatus::InvalidValue, "brightness must be 0..=100")
            } else {
                st.snap.backlight_pct = percent;
                dirty = true;
                events.push(st.display_event());
                ok_ack()
            }
        }
        HalCommand::SetBrightnessStep { step } => {
            let next = (i16::from(st.snap.backlight_pct) + i16::from(step) * 5).clamp(0, 100) as u8;
            st.snap.backlight_pct = next;
            dirty = true;
            events.push(st.display_event());
            ok_ack()
        }
        HalCommand::SetNightMode { mode } => {
            let night = matches!(mode, NightModePolicy::Night);
            set_flag(&mut st.snap.flags, MzdFlags::NIGHT_MODE, night);
            dirty = true;
            events.push(st.display_event());
            ok_ack()
        }
        HalCommand::SetScreenOff { off } => {
            set_flag(&mut st.snap.flags, MzdFlags::SCREEN_OFF, off);
            dirty = true;
            events.push(st.display_event());
            ok_ack()
        }
        HalCommand::SetScreenOffTimeout { .. }
        | HalCommand::SetNightTrimStep { .. }
        | HalCommand::ReversePresented
        | HalCommand::SetRadioCoex { .. }
        | HalCommand::SyncGuestStorage
        | HalCommand::DumpFlightRecorder
        | HalCommand::CameraTestPattern { .. } => ok_ack(),
        HalCommand::ClaimDrmMaster => {
            set_flag(&mut st.snap.flags, MzdFlags::DRM_FAILOVER, false);
            dirty = true;
            events.push(st.display_event());
            ok_ack()
        }
        HalCommand::DrmYielded => {
            if st.snap.has_flag(MzdFlags::REVERSE_ACTIVE) {
                set_flag(&mut st.snap.flags, MzdFlags::DRM_FAILOVER, true);
                dirty = true;
                events.push(st.display_event());
            }
            ok_ack()
        }
        HalCommand::TuneRadio { freq_khz, band } => {
            let valid = match band {
                RadioBand::Fm => {
                    (87_700..=107_900).contains(&freq_khz) && (freq_khz - 87_700) % 200 == 0
                }
                RadioBand::Am => (530..=1_710).contains(&freq_khz) && (freq_khz - 530) % 10 == 0,
            };
            if !valid {
                err_ack(
                    AckStatus::InvalidValue,
                    "radio frequency out of NA band grid",
                )
            } else {
                st.tuner_band = band;
                st.tuner_freq_khz = freq_khz;
                st.tuner_station = None;
                events.push(st.tuner_event());
                ok_ack()
            }
        }
        HalCommand::SeekRadio { up } => {
            let (min_f, max_f, step) = match st.tuner_band {
                RadioBand::Fm => (87_700u32, 107_900u32, 200u32),
                RadioBand::Am => (530u32, 1_710u32, 10u32),
            };
            st.tuner_freq_khz = if up {
                if st.tuner_freq_khz + step > max_f {
                    min_f
                } else {
                    st.tuner_freq_khz + step
                }
            } else if st.tuner_freq_khz < min_f + step {
                max_f
            } else {
                st.tuner_freq_khz - step
            };
            st.tuner_station = None;
            events.push(st.tuner_event());
            ok_ack()
        }
        HalCommand::GuestReady { caps } => {
            st.guest_caps = caps;
            st.snap.boot_phase = 2;
            set_flag(&mut st.snap.flags, MzdFlags::GUEST_READY, true);
            let _ = fs::write(endpoint_path(&st.run_dir, HEALTHY_FILE), b"ready\n");
            dirty = true;
            ok_ack()
        }
        HalCommand::PowerdownReady => {
            set_flag(&mut st.snap.flags, MzdFlags::PREWAKE_ACTIVE, false);
            dirty = true;
            events.push(st.power_event());
            ok_ack()
        }
        HalCommand::GuestHeartbeat { .. } => {
            dirty = true;
            ok_ack()
        }
        HalCommand::SimInject(inj) => {
            handle_sim_inject(inj, st, &mut dirty, input_server, input_seq, events)
        }
        _ => err_ack(AckStatus::Unsupported, "command not enabled in mzd-vm"),
    };

    if dirty {
        st.snap.mono_ms = start.elapsed().as_millis() as u64;
        shm.publish(&st.snap);
    }
    ack
}

fn handle_sim_inject(
    inj: SimInject,
    st: &mut SimState,
    dirty: &mut bool,
    input_server: &mut InputServer,
    input_seq: &mut u32,
    events: &mut Vec<HalEvent>,
) -> HalAck {
    match inj {
        SimInject::Reverse { engaged, source } => {
            st.reverse_source = source;
            st.snap.flags &= !(MzdFlags::REVERSE_GPIO
                | MzdFlags::REVERSE_VIP
                | MzdFlags::REVERSE_ACTIVE
                | MzdFlags::DRM_FAILOVER);
            if engaged {
                st.snap.flags |= MzdFlags::REVERSE_ACTIVE;
                let guest_renders_reverse = (st.guest_caps & GUEST_CAP_REVERSE_RENDER) != 0;
                if !guest_renders_reverse {
                    st.snap.flags |= MzdFlags::DRM_FAILOVER;
                }
                match source {
                    ReverseSource::Gpio => st.snap.flags |= MzdFlags::REVERSE_GPIO,
                    ReverseSource::Vip => st.snap.flags |= MzdFlags::REVERSE_VIP,
                    ReverseSource::Sim => {
                        st.snap.flags |= MzdFlags::REVERSE_GPIO | MzdFlags::REVERSE_VIP;
                    }
                }
                st.snap.gear = VehicleGear::Reverse as u8;
                *dirty = true;
                events.push(st.reverse_event());
                if !guest_renders_reverse {
                    events.push(HalEvent::YieldDrmMaster {
                        reason: DrmYieldReason::Reverse,
                        deadline_ms: 150,
                    });
                }
                events.push(st.display_event());
                return ok_ack();
            } else if st.snap.gear == VehicleGear::Reverse as u8 {
                st.snap.gear = VehicleGear::Park as u8;
            }
            *dirty = true;
            events.push(st.reverse_event());
            events.push(st.display_event());
            ok_ack()
        }
        SimInject::Acc { on, ignition } => {
            set_flag(&mut st.snap.flags, MzdFlags::ACC_ON, on);
            set_flag(&mut st.snap.flags, MzdFlags::QUIESCING, !on);
            if on {
                set_flag(&mut st.snap.flags, MzdFlags::STEALTH_DARK, false);
                set_flag(&mut st.snap.flags, MzdFlags::PREWAKE_ACTIVE, false);
                if st.snap.backlight_pct == 0 {
                    st.snap.backlight_pct = 70;
                }
            }
            st.snap.ignition = ignition as u8;
            *dirty = true;
            events.push(st.power_event());
            if !on {
                events.push(HalEvent::ShutdownRequested {
                    reason: ShutdownReason::AccOff,
                    deadline_ms: GUEST_QUIESCE_BUDGET_MS,
                });
            }
            ok_ack()
        }
        SimInject::DoorUnlockWake => {
            st.snap.flags |= MzdFlags::PREWAKE_ACTIVE | MzdFlags::STEALTH_DARK;
            st.snap.backlight_pct = 0;
            *dirty = true;
            events.push(HalEvent::DoorUnlockWake);
            events.push(st.power_event());
            ok_ack()
        }
        SimInject::BatteryMv { mv } => {
            if mv > MAX_PLAUSIBLE_BATTERY_MV {
                return err_ack(AckStatus::InvalidValue, "battery_mv exceeds 20000 mV");
            }
            st.snap.battery_mv = mv;
            *dirty = true;
            events.push(st.power_event());
            ok_ack()
        }
        SimInject::Vehicle {
            speed_kph_x10,
            steering_deg_x10,
            gear,
            parking_brake,
        } => {
            st.snap.speed_kph_x10 = speed_kph_x10;
            st.snap.steering_deg_x10 = steering_deg_x10;
            st.snap.gear = gear as u8;
            set_flag(&mut st.snap.flags, MzdFlags::PARKING_BRAKE, parking_brake);
            *dirty = true;
            events.push(HalEvent::Vehicle {
                speed_kph_x10,
                gear,
                parking_brake,
                steering_deg_x10,
                night_mode: st.snap.has_flag(MzdFlags::NIGHT_MODE),
                dimmer_level: st.dimmer_level,
            });
            ok_ack()
        }
        SimInject::Illumination {
            night_mode,
            dimmer_level,
        } => {
            set_flag(&mut st.snap.flags, MzdFlags::NIGHT_MODE, night_mode);
            st.dimmer_level = dimmer_level;
            if dimmer_level > 0 {
                st.snap.backlight_pct = dimmer_level.min(100);
            }
            *dirty = true;
            events.push(st.display_event());
            ok_ack()
        }
        SimInject::Input(mut ev) => {
            ev.flags |= INPUT_FLAG_SIM;
            if ev.seq == 0 {
                ev.seq = *input_seq;
                *input_seq = input_seq.wrapping_add(1).max(1);
            }
            let _ = input_server.accept_ready();
            input_server.broadcast(&ev);
            ok_ack()
        }
        SimInject::Tuner {
            band,
            freq_khz,
            signal,
            stereo,
            station,
            radio_text,
        } => {
            st.tuner_band = band;
            st.tuner_freq_khz = freq_khz;
            st.tuner_station = station.clone();
            events.push(HalEvent::Tuner {
                band,
                freq_khz,
                station,
                radio_text,
                pty: None,
                stereo,
                signal,
                hd_subchannel: None,
            });
            ok_ack()
        }
        SimInject::AmpProfile { bose_amp } => {
            set_flag(&mut st.snap.flags, MzdFlags::BOSE_AMP, bose_amp);
            st.snap.max_volume = if bose_amp { 63 } else { 100 };
            if st.snap.volume > st.snap.max_volume {
                st.snap.volume = st.snap.max_volume;
            }
            *dirty = true;
            events.push(st.audio_event());
            ok_ack()
        }
        SimInject::CameraSignal {
            signal,
            standard,
            power_good,
        } => {
            st.snap.camera_sig_state = signal as u8;
            st.video_standard = standard;
            st.cam_power_good = power_good;
            set_flag(
                &mut st.snap.flags,
                MzdFlags::CAMERA_LOCKED,
                signal == CameraSignalState::Locked,
            );
            *dirty = true;
            events.push(HalEvent::Camera {
                signal,
                standard,
                power_good,
            });
            ok_ack()
        }
    }
}

#[inline]
fn set_flag(flags: &mut u32, mask: u32, on: bool) {
    if on {
        *flags |= mask;
    } else {
        *flags &= !mask;
    }
}
