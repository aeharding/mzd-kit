// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency human-readable and RFC-8259 JSON formatters for `mzdctl`.
//!
//! Note: JSON formatting exists strictly inside `mzdctl` for developer/agent ergonomics —
//! `/run/mzd/*` wire sockets remain 100% pure binary C-ABI + TLV.

use mzd_protocol::{
    AckStatus, AudioEqParam, AudioStream, CarKey, DrmYieldReason, GnssFixQuality,
    GuestStorageBacking, HalAck, HalEvent, HalFrame, HalHello, IgnitionState, InputKind,
    InputPhase, InterlockBlock, MzdFlags, MzdInputEvent, PowerPhase, RadioBand, ReverseSource,
    RotaryId, ShutdownReason, StateSnapshot, TimeSource, VehicleGear, VehicleRegion,
    VehicleSettingValue, VideoStandard, VolumeEventOrigin, INPUT_FLAG_REPEAT,
    INPUT_FLAG_REVERSE_ACTIVE, INPUT_FLAG_SIM, INPUT_FLAG_STEALTH_DARK, INPUT_FLAG_WAKE_CONSUMED,
};
use std::fmt::Write as _;

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn power_phase_name(p: PowerPhase) -> &'static str {
    match p {
        PowerPhase::Running => "running",
        PowerPhase::PreWake => "prewake",
        PowerPhase::AccOffDebounce => "acc_off_debounce",
        PowerPhase::PowerHold => "power_hold",
        PowerPhase::Quiescing => "quiescing",
        PowerPhase::PoweringDown => "powering_down",
    }
}

pub fn time_source_name(src: TimeSource) -> &'static str {
    match src {
        TimeSource::Unknown => "unknown",
        TimeSource::Gnss => "gnss",
        TimeSource::Rtc => "rtc",
        TimeSource::VehicleBus => "vehicle_bus",
        TimeSource::Sim => "sim",
    }
}

pub fn stream_name(v: u8) -> &'static str {
    match AudioStream::try_from(v) {
        Ok(AudioStream::Media) => "media",
        Ok(AudioStream::Nav) => "nav",
        Ok(AudioStream::Voice) => "voice",
        Ok(AudioStream::Call) => "call",
        Ok(AudioStream::Chime) => "chime",
        Err(_) => "unknown",
    }
}

pub fn gear_name(v: u8) -> &'static str {
    match VehicleGear::try_from(v) {
        Ok(VehicleGear::Park) => "park",
        Ok(VehicleGear::Reverse) => "reverse",
        Ok(VehicleGear::Neutral) => "neutral",
        Ok(VehicleGear::Drive) => "drive",
        Ok(VehicleGear::Low) => "low",
        _ => "unknown",
    }
}

pub fn ignition_name(v: u8) -> &'static str {
    match IgnitionState::try_from(v) {
        Ok(IgnitionState::Off) => "off",
        Ok(IgnitionState::Acc) => "acc",
        Ok(IgnitionState::Run) => "run",
        Ok(IgnitionState::Start) => "start",
        Err(_) => "unknown",
    }
}

pub fn camera_sig_name(v: u8) -> &'static str {
    match v {
        1 => "no_signal",
        2 => "locked",
        _ => "unknown",
    }
}

pub fn boot_phase_name(v: u8) -> &'static str {
    match v {
        0 => "early_sock",
        1 => "vip_ready",
        2 => "normal",
        _ => "unknown",
    }
}

pub fn ack_status_name(s: AckStatus) -> &'static str {
    match s {
        AckStatus::Ok => "ok",
        AckStatus::Unsupported => "unsupported",
        AckStatus::DisabledByPolicy => "disabled_by_policy",
        AckStatus::InhibitedByReverse => "inhibited_by_reverse",
        AckStatus::InhibitedByTbtOwner => "inhibited_by_tbt_owner",
        AckStatus::BlockedByInterlock => "blocked_by_interlock",
        AckStatus::InvalidValue => "invalid_value",
        AckStatus::BadRequest => "bad_request",
        AckStatus::UnknownOpcode => "unknown_opcode",
    }
}

fn eq_param_name(p: AudioEqParam) -> &'static str {
    match p {
        AudioEqParam::Bass => "bass",
        AudioEqParam::Treble => "treble",
        AudioEqParam::Fade => "fade",
        AudioEqParam::Balance => "balance",
        AudioEqParam::SpeedVolume => "speed_volume",
        AudioEqParam::Centerpoint => "centerpoint",
        AudioEqParam::Audiopilot => "audiopilot",
    }
}

fn reverse_src_name(s: ReverseSource) -> &'static str {
    match s {
        ReverseSource::Gpio => "gpio",
        ReverseSource::Vip => "vip",
        ReverseSource::Sim => "sim",
    }
}

fn video_std_name(s: VideoStandard) -> &'static str {
    match s {
        VideoStandard::Unknown => "unknown",
        VideoStandard::Ntsc => "ntsc",
        VideoStandard::Pal => "pal",
    }
}

fn shutdown_reason_name(r: ShutdownReason) -> &'static str {
    match r {
        ShutdownReason::AccOff => "acc_off",
        ShutdownReason::LowVoltage => "low_voltage",
        ShutdownReason::Thermal => "thermal",
        ShutdownReason::User => "user",
    }
}

fn band_name(b: RadioBand) -> &'static str {
    match b {
        RadioBand::Fm => "fm",
        RadioBand::Am => "am",
    }
}

fn storage_name(b: GuestStorageBacking) -> &'static str {
    match b {
        GuestStorageBacking::Memory => "memory",
        GuestStorageBacking::Boot1 => "boot1",
        GuestStorageBacking::Removable => "removable",
    }
}

fn interlock_name(b: InterlockBlock) -> &'static str {
    match b {
        InterlockBlock::None => "none",
        InterlockBlock::Reverse => "reverse",
        InterlockBlock::NotParked => "not_parked",
        InterlockBlock::AccOff => "acc_off",
        InterlockBlock::LowBattery => "low_battery",
        InterlockBlock::StaleVip => "stale_vip",
        InterlockBlock::UnverifiedBackup => "unverified_backup",
    }
}

fn car_key_name(code: u8) -> &'static str {
    match CarKey::try_from(code) {
        Ok(CarKey::Nav) => "nav",
        Ok(CarKey::Home) => "home",
        Ok(CarKey::Music) => "music",
        Ok(CarKey::Back) => "back",
        Ok(CarKey::Favorites) => "favorites",
        Ok(CarKey::CommanderPush) => "commander_push",
        Ok(CarKey::CommanderUp) => "commander_up",
        Ok(CarKey::CommanderDown) => "commander_down",
        Ok(CarKey::CommanderLeft) => "commander_left",
        Ok(CarKey::CommanderRight) => "commander_right",
        Ok(CarKey::SwcVolUp) => "swc_vol_up",
        Ok(CarKey::SwcVolDown) => "swc_vol_down",
        Ok(CarKey::SwcMute) => "swc_mute",
        Ok(CarKey::SwcTrackNext) => "swc_track_next",
        Ok(CarKey::SwcTrackPrev) => "swc_track_prev",
        Ok(CarKey::SwcVoice) => "swc_voice",
        Ok(CarKey::SwcCallAnswer) => "swc_call_answer",
        Ok(CarKey::SwcCallHangup) => "swc_call_hangup",
        Err(_) => "unknown",
    }
}

fn phase_name(p: u8) -> &'static str {
    match InputPhase::try_from(p) {
        Ok(InputPhase::Up) => "up",
        Ok(InputPhase::Down) => "down",
        Ok(InputPhase::Move) => "move",
        Ok(InputPhase::Cancel) => "cancel",
        Err(_) => "unknown",
    }
}

fn region_name(r: VehicleRegion) -> &'static str {
    match r {
        VehicleRegion::Unknown => "unknown",
        VehicleRegion::NorthAmerica => "na",
        VehicleRegion::Europe => "eu",
        VehicleRegion::Japan => "jp",
    }
}

fn yield_reason_name(r: DrmYieldReason) -> &'static str {
    match r {
        DrmYieldReason::Reverse => "reverse",
        DrmYieldReason::Recovery => "recovery",
        DrmYieldReason::BootPrompt => "boot_prompt",
    }
}

fn volume_origin_name(o: VolumeEventOrigin) -> &'static str {
    match o {
        VolumeEventOrigin::UserKnob => "user_knob",
        VolumeEventOrigin::UserSwc => "user_swc",
        VolumeEventOrigin::UserMute => "user_mute",
        VolumeEventOrigin::HardwareSync => "hardware_sync",
    }
}

pub fn active_flag_names(flags: u32) -> Vec<&'static str> {
    const TABLE: &[(u32, &str)] = &[
        (MzdFlags::REVERSE_GPIO, "reverse_gpio"),
        (MzdFlags::REVERSE_VIP, "reverse_vip"),
        (MzdFlags::REVERSE_ACTIVE, "reverse_active"),
        (MzdFlags::ACC_ON, "acc_on"),
        (MzdFlags::STEALTH_DARK, "stealth_dark"),
        (MzdFlags::NIGHT_MODE, "night_mode"),
        (MzdFlags::SCREEN_OFF, "screen_off"),
        (MzdFlags::MUTED, "muted"),
        (MzdFlags::BOSE_AMP, "bose_amp"),
        (MzdFlags::DRM_FAILOVER, "drm_failover"),
        (MzdFlags::PREWAKE_ACTIVE, "prewake_active"),
        (MzdFlags::QUIESCING, "quiescing"),
        (MzdFlags::HAL_READY, "hal_ready"),
        (MzdFlags::PARKING_BRAKE, "parking_brake"),
        (MzdFlags::DUCKED, "ducked"),
        (MzdFlags::CAMERA_LOCKED, "camera_locked"),
        (MzdFlags::GUEST_READY, "guest_ready"),
        (MzdFlags::BT_PAIRING_ACTIVE, "bt_pairing_active"),
        (MzdFlags::CRASH_RECOVERY, "crash_recovery"),
        (MzdFlags::POWER_HOLD_ACTIVE, "power_hold_active"),
        (MzdFlags::BATTERY_FRESH, "battery_fresh"),
        (MzdFlags::LIVE_USB, "live_usb"),
    ];
    TABLE
        .iter()
        .filter_map(|&(bit, name)| ((flags & bit) != 0).then_some(name))
        .collect()
}

pub fn format_status_text(s: &StateSnapshot) -> String {
    let mut out = String::with_capacity(384);
    let batt = match s.battery_mv_opt() {
        Some(mv) => format!("{}.{:03} V ({mv} mV)", mv / 1000, mv % 1000),
        None => "unknown".to_string(),
    };
    let flags = active_flag_names(s.flags);
    let flags_str = if flags.is_empty() {
        "none".to_string()
    } else {
        flags.join(", ")
    };

    let _ = writeln!(
        out,
        "state.shm    MZDS v{} ({} B)  seq={}  mono_ms={}  phase={}",
        s.version,
        s.size_bytes,
        s.seq,
        s.mono_ms,
        boot_phase_name(s.boot_phase)
    );
    let _ = writeln!(
        out,
        "vehicle      gear={}  speed={:.1} km/h  steer={:+.1} deg  reverse={}  park_brake={}",
        gear_name(s.gear),
        s.speed_kph(),
        s.steering_deg(),
        s.is_reverse(),
        s.has_flag(MzdFlags::PARKING_BRAKE)
    );
    let pphase = PowerPhase::try_from(s.power_phase)
        .map(power_phase_name)
        .unwrap_or("unknown");
    let _ = writeln!(
        out,
        "power        acc={}  ignition={}  phase={}  hold={}  battery={}  fresh={}  quiescing={}",
        s.is_acc_on(),
        ignition_name(s.ignition),
        pphase,
        s.is_power_hold_active(),
        batt,
        s.is_battery_fresh(),
        s.has_flag(MzdFlags::QUIESCING)
    );
    let _ = writeln!(
        out,
        "display      backlight={}%  scrim={}  night={}  screen_off={}  drm_failover={}",
        s.backlight_pct,
        s.scrim_alpha,
        s.is_night_mode(),
        s.has_flag(MzdFlags::SCREEN_OFF),
        s.is_drm_failover()
    );
    let _ = writeln!(
        out,
        "audio        volume={}/{}  stream={}  muted={}  ducked={}  bose={}",
        s.volume,
        s.max_volume,
        stream_name(s.active_stream),
        s.has_flag(MzdFlags::MUTED),
        s.has_flag(MzdFlags::DUCKED),
        s.has_flag(MzdFlags::BOSE_AMP)
    );
    let _ = writeln!(
        out,
        "camera       signal={}  locked={}",
        camera_sig_name(s.camera_sig_state),
        s.has_flag(MzdFlags::CAMERA_LOCKED)
    );
    let _ = writeln!(out, "flags        0x{:08X} [{}]", s.flags, flags_str);
    out
}

pub fn format_status_json(s: &StateSnapshot) -> String {
    let mut out = String::with_capacity(512);
    let batt = match s.battery_mv_opt() {
        Some(mv) => mv.to_string(),
        None => "null".to_string(),
    };
    let flags = active_flag_names(s.flags);
    let _ = write!(
        out,
        "{{\"version\":{},\"size_bytes\":{},\"seq\":{},\"mono_ms\":{},\"boot_phase\":{},\"flags_raw\":{},\"flags\":[",
        s.version,
        s.size_bytes,
        s.seq,
        s.mono_ms,
        json_escape(boot_phase_name(s.boot_phase)),
        s.flags
    );
    for (idx, name) in flags.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&json_escape(name));
    }
    let pphase = PowerPhase::try_from(s.power_phase)
        .map(power_phase_name)
        .unwrap_or("unknown");
    let _ = write!(
        out,
        "],\"reverse\":{},\"acc_on\":{},\"night_mode\":{},\"screen_off\":{},\"muted\":{},\"ducked\":{},\"bose_amp\":{},\"drm_failover\":{},\"hal_ready\":{},\"quiescing\":{},\"parking_brake\":{},\"camera_locked\":{},\"power_hold_active\":{},\"battery_fresh\":{},\"power_phase\":{},\"battery_mv\":{},\"speed_kph_x10\":{},\"steering_deg_x10\":{},\"backlight_pct\":{},\"scrim_alpha\":{},\"volume\":{},\"max_volume\":{},\"active_stream\":{},\"gear\":{},\"ignition\":{},\"camera_signal\":{}}}",
        s.is_reverse(),
        s.is_acc_on(),
        s.is_night_mode(),
        s.has_flag(MzdFlags::SCREEN_OFF),
        s.has_flag(MzdFlags::MUTED),
        s.has_flag(MzdFlags::DUCKED),
        s.has_flag(MzdFlags::BOSE_AMP),
        s.is_drm_failover(),
        s.is_hal_ready(),
        s.has_flag(MzdFlags::QUIESCING),
        s.has_flag(MzdFlags::PARKING_BRAKE),
        s.has_flag(MzdFlags::CAMERA_LOCKED),
        s.is_power_hold_active(),
        s.is_battery_fresh(),
        json_escape(pphase),
        batt,
        s.speed_kph_x10,
        s.steering_deg_x10,
        s.backlight_pct,
        s.scrim_alpha,
        s.volume,
        s.max_volume,
        json_escape(stream_name(s.active_stream)),
        json_escape(gear_name(s.gear)),
        json_escape(ignition_name(s.ignition)),
        json_escape(camera_sig_name(s.camera_sig_state)),
    );
    out
}

pub fn format_ack_text(id: u32, ack: &HalAck) -> String {
    let status = ack_status_name(ack.status);
    let persisted = if ack.persisted { " persisted" } else { "" };
    if ack.detail.is_empty() {
        format!("ack id={id} status={status}{persisted}")
    } else {
        format!(
            "ack id={id} status={status}{persisted} detail={}",
            ack.detail
        )
    }
}

pub fn format_ack_json(id: u32, ack: &HalAck) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"ack\",\"id\":{id},\"status\":{},\"persisted\":{},\"detail\":{}}}",
        json_escape(ack_status_name(ack.status)),
        ack.persisted,
        json_escape(&ack.detail)
    )
}

pub fn format_input_event_text(ev: &MzdInputEvent) -> String {
    let mut flags = Vec::new();
    if (ev.flags & INPUT_FLAG_SIM) != 0 {
        flags.push("sim");
    }
    if (ev.flags & INPUT_FLAG_REPEAT) != 0 {
        flags.push("repeat");
    }
    if (ev.flags & INPUT_FLAG_WAKE_CONSUMED) != 0 {
        flags.push("wake");
    }
    if (ev.flags & INPUT_FLAG_REVERSE_ACTIVE) != 0 {
        flags.push("rev");
    }
    if (ev.flags & INPUT_FLAG_STEALTH_DARK) != 0 {
        flags.push("stealth");
    }
    let fstr = if flags.is_empty() {
        String::new()
    } else {
        format!(" flags=[{}]", flags.join(","))
    };

    match InputKind::try_from(ev.kind) {
        Ok(InputKind::Rotary) => {
            let id = match RotaryId::try_from(ev.code) {
                Ok(RotaryId::Commander) => "commander",
                Ok(RotaryId::Volume) => "volume",
                Err(_) => "unknown",
            };
            format!(
                "[input] seq={} ts={}ms rotary id={} delta={:+}{}",
                ev.seq, ev.ts_ms, id, ev.x, fstr
            )
        }
        Ok(InputKind::Button) => format!(
            "[input] seq={} ts={}ms button key={} phase={}{}",
            ev.seq,
            ev.ts_ms,
            car_key_name(ev.code),
            phase_name(ev.phase),
            fstr
        ),
        Ok(InputKind::Touch) => format!(
            "[input] seq={} ts={}ms touch slot={} phase={} x={} y={}{}",
            ev.seq,
            ev.ts_ms,
            ev.code,
            phase_name(ev.phase),
            ev.x,
            ev.y,
            fstr
        ),
        Err(k) => format!(
            "[input] seq={} ts={}ms unknown kind={} code={} phase={} x={} y={}{}",
            ev.seq, ev.ts_ms, k, ev.code, ev.phase, ev.x, ev.y, fstr
        ),
    }
}

pub fn format_input_event_json(ev: &MzdInputEvent) -> String {
    match InputKind::try_from(ev.kind) {
        Ok(InputKind::Rotary) => {
            let id = match RotaryId::try_from(ev.code) {
                Ok(RotaryId::Commander) => "commander",
                Ok(RotaryId::Volume) => "volume",
                Err(_) => "unknown",
            };
            format!(
                "{{\"source\":\"input\",\"kind\":\"rotary\",\"id\":{},\"delta\":{},\"ts_ms\":{},\"seq\":{},\"flags\":{}}}",
                json_escape(id),
                ev.x,
                ev.ts_ms,
                ev.seq,
                ev.flags
            )
        }
        Ok(InputKind::Button) => format!(
            "{{\"source\":\"input\",\"kind\":\"button\",\"key\":{},\"phase\":{},\"ts_ms\":{},\"seq\":{},\"flags\":{}}}",
            json_escape(car_key_name(ev.code)),
            json_escape(phase_name(ev.phase)),
            ev.ts_ms,
            ev.seq,
            ev.flags
        ),
        Ok(InputKind::Touch) => format!(
            "{{\"source\":\"input\",\"kind\":\"touch\",\"slot\":{},\"phase\":{},\"x\":{},\"y\":{},\"ts_ms\":{},\"seq\":{},\"flags\":{}}}",
            ev.code,
            json_escape(phase_name(ev.phase)),
            ev.x,
            ev.y,
            ev.ts_ms,
            ev.seq,
            ev.flags
        ),
        Err(k) => format!(
            "{{\"source\":\"input\",\"kind\":\"unknown\",\"kind_raw\":{},\"code\":{},\"phase\":{},\"x\":{},\"y\":{},\"ts_ms\":{},\"seq\":{},\"flags\":{}}}",
            k, ev.code, ev.phase, ev.x, ev.y, ev.ts_ms, ev.seq, ev.flags
        ),
    }
}

pub fn format_hal_frame_text(frame: &HalFrame) -> String {
    match frame {
        HalFrame::Hello(h) => format_hello_text(h),
        HalFrame::Ack { id, ack } => format!("[hal]   {}", format_ack_text(*id, ack)),
        HalFrame::Event(ev) => format_hal_event_text(ev),
        HalFrame::Command { id, want_ack, cmd } => {
            format!("[hal]   cmd id={id} want_ack={want_ack} {cmd:?}")
        }
    }
}

fn format_hello_text(h: &HalHello) -> String {
    format!(
        "[hal]   hello board={} region={} display={}x{} max_vol={} bose={} hud={} cam={} carplay={} tuner={} boot1={}B eq_mask=0x{:X} bcm_mask=0x{:X} storage={}:{} ({}B)",
        h.board_id,
        region_name(h.region),
        h.display[0],
        h.display[1],
        h.max_volume,
        h.bose_amp,
        h.has_hud,
        h.has_backup_camera,
        h.has_carplay,
        h.has_tuner,
        h.boot1_bytes,
        h.verified_eq_mask,
        h.verified_bcm_mask,
        storage_name(h.guest_storage.backing),
        h.guest_storage.path,
        h.guest_storage.quota_bytes
    )
}

fn format_hal_event_text(ev: &HalEvent) -> String {
    match ev {
        HalEvent::Reverse { engaged, source } => format!(
            "[hal]   reverse engaged={} source={}",
            engaged,
            reverse_src_name(*source)
        ),
        HalEvent::Camera {
            signal,
            standard,
            power_good,
        } => format!(
            "[hal]   camera signal={} std={} power_good={}",
            camera_sig_name(*signal as u8),
            video_std_name(*standard),
            power_good
        ),
        HalEvent::Audio {
            active_stream,
            latched_stream,
            volume,
            media_volume,
            nav_volume,
            call_volume,
            max_volume,
            muted,
            ducked,
            mic_enabled,
            bose_amp,
            eq,
        } => {
            let mut s = format!(
                "[hal]   audio vol={}/{} active={} latched={} media={} nav={} call={} muted={} ducked={} mic={} bose={}",
                volume,
                max_volume,
                stream_name(*active_stream as u8),
                stream_name(*latched_stream as u8),
                media_volume,
                nav_volume,
                call_volume,
                muted,
                ducked,
                mic_enabled,
                bose_amp
            );
            if !eq.is_empty() {
                s.push_str(" eq={");
                for (i, (k, v)) in eq.iter().enumerate() {
                    if i > 0 {
                        s.push(',');
                    }
                    let _ = write!(s, "{}={}", eq_param_name(*k), v);
                }
                s.push('}');
            }
            s
        }
        HalEvent::Display {
            backlight_pct,
            scrim_alpha,
            night_mode,
            screen_off,
            drm_failover,
            reverse_override,
            last_wake,
        } => format!(
            "[hal]   display backlight={}% scrim={} night={} screen_off={} drm_failover={} rev_override={} wake={}",
            backlight_pct,
            scrim_alpha,
            night_mode,
            screen_off,
            drm_failover,
            reverse_override,
            last_wake.as_deref().unwrap_or("-")
        ),
        HalEvent::Power {
            acc_on,
            ignition,
            battery_mv,
            prewake_active,
            stealth_dark,
            quiescing,
            power_hold_active,
            battery_fresh,
            power_phase,
        } => format!(
            "[hal]   power acc={} ign={} batt_mv={} fresh={} hold={} phase={} prewake={} stealth={} quiescing={}",
            acc_on,
            ignition_name(*ignition as u8),
            battery_mv
                .map(|m| m.to_string())
                .unwrap_or_else(|| "unknown".into()),
            battery_fresh,
            power_hold_active,
            power_phase_name(*power_phase),
            prewake_active,
            stealth_dark,
            quiescing
        ),
        HalEvent::DoorUnlockWake => "[hal]   door_unlock_wake".to_string(),
        HalEvent::ShutdownRequested {
            reason,
            deadline_ms,
        } => format!(
            "[hal]   shutdown_requested reason={} deadline_ms={}",
            shutdown_reason_name(*reason),
            deadline_ms
        ),
        HalEvent::WatchdogHeartbeat { seq, uptime_ms } => {
            format!("[hal]   watchdog_heartbeat seq={seq} uptime_ms={uptime_ms}")
        }
        HalEvent::Vehicle {
            speed_kph_x10,
            gear,
            parking_brake,
            steering_deg_x10,
            night_mode,
            dimmer_level,
        } => format!(
            "[hal]   vehicle speed={:.1}kph gear={} brake={} steer={:+.1}deg night={} dimmer={}",
            f32::from(*speed_kph_x10) * 0.1,
            gear_name(*gear as u8),
            parking_brake,
            f32::from(*steering_deg_x10) * 0.1,
            night_mode,
            dimmer_level
        ),
        HalEvent::Tuner {
            band,
            freq_khz,
            station,
            radio_text,
            pty,
            stereo,
            signal,
            hd_subchannel,
        } => format!(
            "[hal]   tuner band={} freq={}kHz sig={} stereo={} hd={} station={} text={} pty={}",
            band_name(*band),
            freq_khz,
            signal,
            stereo,
            hd_subchannel
                .map(|h| h.to_string())
                .unwrap_or_else(|| "-".into()),
            station.as_deref().unwrap_or("-"),
            radio_text.as_deref().unwrap_or("-"),
            pty.as_deref().unwrap_or("-")
        ),
        HalEvent::Bluetooth {
            adapter_name,
            discoverable,
            remaining_s,
            pairable,
            bt_ready,
            devices,
            fault,
        } => format!(
            "[hal]   bluetooth adapter={} ready={} disc={}({}s) pair={} devices={} fault={}",
            adapter_name,
            bt_ready,
            discoverable,
            remaining_s,
            pairable,
            devices.len(),
            fault.as_deref().unwrap_or("-")
        ),
        HalEvent::BtSspRequest {
            address,
            name,
            passkey,
        } => format!(
            "[hal]   bt_ssp_request addr={} name={} passkey={:06}",
            address, name, passkey
        ),
        HalEvent::BtSspCleared => "[hal]   bt_ssp_cleared".to_string(),
        HalEvent::VehicleSetting { key_id, key, value } => match value {
            VehicleSettingValue::Bool(b) => {
                format!("[hal]   vehicle_setting id={} {key}={b}", *key_id as u16)
            }
            VehicleSettingValue::Int(v) => {
                format!("[hal]   vehicle_setting id={} {key}={v}", *key_id as u16)
            }
        },
        HalEvent::Lifecycle {
            storage,
            can_reboot_stock,
            can_uninstall,
            usb_update_ready,
            first_boot_notice,
            interlock_block,
        } => format!(
            "[hal]   lifecycle storage={} reboot_stock={} uninstall={} usb_upd={} first_boot={} interlock={}",
            storage_name(*storage),
            can_reboot_stock,
            can_uninstall,
            usb_update_ready,
            first_boot_notice,
            interlock_name(*interlock_block)
        ),
        HalEvent::VolumeUi(ui) => format!(
            "[hal]   volume_ui display={} latched={} level={}/{} muted={} user_initiated={} origin={}",
            stream_name(ui.display_stream as u8),
            stream_name(ui.latched_stream as u8),
            ui.level,
            ui.max_level,
            ui.music_muted,
            ui.user_initiated,
            volume_origin_name(ui.event_origin)
        ),
        HalEvent::YieldDrmMaster {
            reason,
            deadline_ms,
        } => format!(
            "[hal]   yield_drm_master reason={} deadline_ms={deadline_ms}",
            yield_reason_name(*reason)
        ),
        HalEvent::FlightRecorder {
            chunk_index,
            total_chunks,
            total_entries,
            dropped_entries,
            text,
        } => format!(
            "[hal]   flight_recorder chunk={}/{total_chunks} entries={total_entries} dropped={dropped_entries} bytes={}",
            chunk_index + 1,
            text.len()
        ),
        HalEvent::TimeObservation(obs) => format!(
            "[hal]   time_observation source={} valid={} mono_ms={} utc_ms={} utc_offset_min={} dst_offset_min={} uncertainty_ms={}",
            time_source_name(obs.source),
            obs.valid,
            obs.observed_mono_ms,
            obs.utc_ms
                .map(|v| v.to_string())
                .unwrap_or_else(|| "none".into()),
            obs.utc_offset_min
                .map(|v| v.to_string())
                .unwrap_or_else(|| "none".into()),
            obs.dst_offset_min
                .map(|v| v.to_string())
                .unwrap_or_else(|| "none".into()),
            obs.uncertainty_ms
                .map(|v| v.to_string())
                .unwrap_or_else(|| "none".into()),
        ),
        HalEvent::UsbBundleReady(b) => {
            if b.present {
                format!(
                    "[hal]   usb_bundle_ready present=true name={} version={} board={} schema={} can_install={} kernel={}B initramfs={}B total={}B dir={}",
                    if b.name.is_empty() { "<unnamed>" } else { &b.name },
                    if b.version.is_empty() { "-" } else { &b.version },
                    if b.board.is_empty() { "-" } else { &b.board },
                    b.schema,
                    b.can_install,
                    b.kernel_bytes,
                    b.initramfs_bytes,
                    b.total_bytes,
                    if b.bundle_dir.is_empty() { "-" } else { &b.bundle_dir },
                )
            } else {
                "[hal]   usb_bundle_ready present=false".to_string()
            }
        }
        HalEvent::Powertrain(pt) => {
            let mut parts = Vec::new();
            if let Some(rpm) = pt.engine_rpm {
                parts.push(format!("rpm={rpm}"));
            }
            if let Some(spd) = pt.pcm_speed_kph_x100 {
                parts.push(format!("pcm_speed={:.2}km/h", f64::from(spd) / 100.0));
            }
            if let Some(ped) = pt.accel_pedal_raw {
                parts.push(format!("pedal={ped}"));
            }
            if let Some(cool) = pt.coolant_temp_c {
                parts.push(format!("coolant={cool}C"));
            }
            if let Some(baro) = pt.baro_kpa {
                parts.push(format!("baro={baro}kPa"));
            }
            if let Some(odo) = pt.odometer_km {
                parts.push(format!("odo={odo}km"));
            }
            if let Some(amb) = pt.ambient_temp_c {
                parts.push(format!("ambient={amb}C"));
            }
            if let Some(mv) = pt.can_battery_mv {
                parts.push(format!("can_batt={mv}mV"));
            }
            if let Some(fuel) = pt.fuel_level_raw {
                parts.push(format!("fuel_raw={fuel}"));
            }
            if let Some(trq) = pt.steering_torque {
                parts.push(format!("steer_trq={trq:+}"));
            }
            if let Some(pwr) = pt.epas_assist_power {
                parts.push(format!("epas_pwr={pwr}"));
            }
            if parts.is_empty() {
                "[hal]   powertrain empty".to_string()
            } else {
                format!("[hal]   powertrain {}", parts.join(" "))
            }
        }
        HalEvent::GnssFix(fix) => {
            let q = match fix.fix_quality {
                GnssFixQuality::Invalid => "invalid",
                GnssFixQuality::Gps => "gps",
                GnssFixQuality::Dgps => "dgps",
                GnssFixQuality::DeadReckoning => "dr",
            };
            let mut parts = vec![format!("quality={q}"), format!("sats={}", fix.satellites)];
            if let (Some(lat), Some(lon)) = (fix.lat_e7, fix.lon_e7) {
                parts.push(format!(
                    "pos={:.6},{:.6}",
                    f64::from(lat) / 1e7,
                    f64::from(lon) / 1e7
                ));
            }
            if let Some(alt) = fix.alt_mm {
                parts.push(format!("alt={:.2}m", f64::from(alt) / 1000.0));
            }
            if let Some(spd) = fix.speed_cm_s {
                parts.push(format!("spd={:.2}m/s", f64::from(spd) / 100.0));
            }
            if let Some(hdg) = fix.heading_mdeg {
                parts.push(format!("hdg={:.1}deg", f64::from(hdg) / 1000.0));
            }
            if let Some(hdop) = fix.hdop_e2 {
                parts.push(format!("hdop={:.2}", f64::from(hdop) / 100.0));
            }
            if let Some(utc) = fix.utc_ms {
                parts.push(format!("utc_ms={utc}"));
            }
            if !fix.nmea_sentences.is_empty() {
                parts.push(format!("nmea={}", fix.nmea_sentences.len()));
            }
            format!("[hal]   gnss_fix {}", parts.join(" "))
        }
        HalEvent::EnergyEconomy(eem) => format!(
            "[hal]   energy_economy mask=0x{:04x} odo_p={} fuel_p={} avg={} regen={}W load={}W soc={}% ctl={} dcdc=0x{:02x}/u{}/o{} bars={}/{} flow={} istop=0x{:04x} cyl={} ieloop={:?} istop_eq={:?}",
            eem.valid_mask,
            eem.odo_pulse_total,
            eem.fuel_pulse_total,
            eem.cluster_avg_fuel_raw,
            eem.regen_power_iel_raw,
            eem.elec_load_iel_raw,
            eem.cap_soc_pct_warn,
            eem.regen_ctl_stat,
            eem.dcdc_flags,
            eem.dcdc_out_u_rq,
            eem.dcdc_soc_chrg_over_u_rq,
            eem.regen_bar_lvl,
            eem.cap_charge_bar_lvl,
            eem.energy_flow_state,
            eem.istop_flags,
            eem.cyl_state,
            eem.ieloop_equipped(),
            eem.istop_equipped(),
        ),
        HalEvent::Maintenance(m) => format!(
            "[hal]   maintenance mask=0x{:04x} oil_pct={} warn={} active={} reset_echo={} oil_lvl={} sens_warn={} wrench={} fuel_type={} ols={}",
            m.valid_mask,
            m.oil_deterioration_pct,
            m.oil_deterioration_warn,
            m.oil_deterioration_active,
            m.oil_deterioration_reset_echo,
            m.oil_level_monitor,
            m.oil_level_sens_warn,
            m.maint_wrench_active,
            m.fuel_type,
            m.ols_variant,
        ),
        HalEvent::KeylessAndDriver(k) => format!(
            "[hal]   keyless_driver mask=0x{:04x} start_key={} driver={:?} tx_no={} door_lock={} flags=0x{:02x} key_red={} escl={}",
            k.valid_mask,
            k.engine_start_key,
            k.driver_id(),
            k.transmitter_no,
            k.door_lock_state,
            k.key_flags,
            k.lamp_key_red,
            k.escl_display,
        ),
        HalEvent::BodyLightingWipers(b) => format!(
            "[hal]   body_lighting_wipers mask=0x{:04x} doors=0x{:02x} turn_haz=0x{:02x} lamps=0x{:02x} hl={} rls_hl={} wiper={} rls_w={} rear_w={} wash={} brk_fl={} oil_p={}",
            b.valid_mask,
            b.doors_ajar_mask,
            b.turn_hazard_mask,
            b.exterior_lamp_mask,
            b.headlight_mode,
            b.rls_headlight_req,
            b.front_wiper_state,
            b.rls_wiper_req,
            b.rear_wiper_active,
            b.washer_fluid_level,
            b.brake_fluid_level,
            b.oil_pressure_warn,
        ),
        HalEvent::SafetyAndAdas(s) => format!(
            "[hal]   safety_adas mask=0x{:04x} occ=0x{:02x} ril={} ocs={} pad={} bsm=({},{},st={}) rcta_st={} bsm_flags=0x{:02x} tpms=({},{},{}) dsc=0x{:02x} abs={} slip={} scbs={} lamps={:?} faults=0x{:02x}",
            s.valid_mask,
            s.occupant_flags,
            s.rcm_ril_req,
            s.ocs_status,
            s.pad_ind,
            s.bsm_warn_left,
            s.bsm_warn_right,
            s.bsm_status,
            s.rcta_status,
            s.bsm_rcta_flags,
            s.tpms_lamp,
            s.tpms_display,
            s.tpms_buzzer,
            s.dsc_active_flags,
            s.abs_lamp,
            s.slip_lamp,
            s.scbs_status,
            s.adas_lamps_acc_ldw_hbc,
            s.adas_fault_flags,
        ),
        HalEvent::VehicleClock(vc) => format!(
            "[hal]   vehicle_clock mono={}ms flags=0x{:02x} grt_ds={} ig_timer={}s power_mode={}",
            vc.observed_mono_ms,
            vc.flags,
            vc.global_real_time_ds()
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            vc.ig_on_timer_s()
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            vc.power_mode_raw()
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
        ),
        HalEvent::VehicleCapabilities(c) => format!(
            "[hal]   vehicle_capabilities blocks=0x{:04x} feat=0x{:04x} brand=0x{:02x} vtype=0x{:04x} body=0x{:02x} fuel={} gbx={} tire_mm={} amp={} bsm={} regen={} mrcc={} psm={} hud={} dest={} drv={}",
            c.observed_blocks_mask,
            c.feature_flags,
            c.brand,
            c.vehicle_type,
            c.body_style,
            c.fuel_capability,
            c.gearbox_type,
            c.tire_circumference_mm()
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            c.amp_type,
            c.bsm_type,
            c.regen_type,
            c.pcs_mrcc_type,
            c.psm_type,
            c.hud_type,
            c.destination_region,
            c.drive_type,
        ),
        HalEvent::ParkingSensors(p) => format!(
            "[hal]   parking_sensors mask=0x{:02x} status=0x{:02x} sys_var={} zones=[{},{},{},{},{},{}] cam_view={} view_sys={}",
            p.valid_mask,
            p.status_flags,
            p.sys_variation,
            p.zones[0],
            p.zones[1],
            p.zones[2],
            p.zones[3],
            p.zones[4],
            p.zones[5],
            p.camera_view_status,
            p.view_system_status,
        ),
        HalEvent::VehicleDynamics(d) => format!(
            "[hal]   vehicle_dynamics mask=0x{:02x} yaw={} long={} lat={} brake={}",
            d.valid_mask,
            d.yaw_rate_deg_s_x10()
                .map_or_else(|| "SNA".to_string(), |v| format!("{:+.1}deg/s", f64::from(v) * 0.1)),
            d.long_accel_cm_s2()
                .map_or_else(|| "SNA".to_string(), |v| format!("{:+.2}m/s2", f64::from(v) * 0.01)),
            d.lat_accel_cm_s2()
                .map_or_else(|| "SNA".to_string(), |v| format!("{:+.2}m/s2", f64::from(v) * 0.01)),
            d.brake_pressure_kpa()
                .map_or_else(|| "SNA".to_string(), |v| format!("{v}kPa")),
        ),
        HalEvent::HudStatus(h) => format!(
            "[hal]   hud_status mask=0x{:02x} equipped={} active={} type={} owner={} tsr={}",
            h.valid_mask,
            h.is_equipped()
                .map_or_else(|| "-".to_string(), |v| if v { "1" } else { "0" }.to_string()),
            h.is_active()
                .map_or_else(|| "-".to_string(), |v| if v { "1" } else { "0" }.to_string()),
            h.hud_type()
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            if h.has_valid(mzd_protocol::HUD_VALID_OWNER) {
                match h.guidance_owner() {
                    Some(mzd_protocol::HudGuidanceSource::NativeMaps) => "native".to_string(),
                    Some(mzd_protocol::HudGuidanceSource::Carplay) => "carplay".to_string(),
                    Some(mzd_protocol::HudGuidanceSource::Guest) => "guest".to_string(),
                    None => "none".to_string(),
                }
            } else {
                "-".to_string()
            },
            h.tsr()
                .map_or_else(|| "-".to_string(), |(m, s)| format!("{m}/{s}")),
        ),
        HalEvent::VehicleWarnings(w) => format!(
            "[hal]   vehicle_warnings src=0x{:02x} bits=0x{:08x} count={} coolant_raw={} tpms_raw={} epb_raw={}",
            w.valid_mask,
            w.active_warning_bits(),
            w.active_warning_count(),
            w.coolant_warn_raw,
            w.tpms_state_raw,
            w.epb_disp_raw,
        ),
    }
}

pub fn format_hal_frame_json(frame: &HalFrame) -> String {
    match frame {
        HalFrame::Hello(h) => format!(
            "{{\"source\":\"hal\",\"type\":\"hello\",\"board_id\":{},\"region\":{},\"display\":[{},{}],\"max_volume\":{},\"bose_amp\":{},\"has_hud\":{},\"has_backup_camera\":{},\"has_carplay\":{},\"has_tuner\":{},\"boot1_bytes\":{},\"verified_eq_mask\":{},\"verified_bcm_mask\":{},\"storage_backing\":{},\"storage_path\":{},\"storage_quota_bytes\":{}}}",
            json_escape(&h.board_id),
            json_escape(region_name(h.region)),
            h.display[0],
            h.display[1],
            h.max_volume,
            h.bose_amp,
            h.has_hud,
            h.has_backup_camera,
            h.has_carplay,
            h.has_tuner,
            h.boot1_bytes,
            h.verified_eq_mask,
            h.verified_bcm_mask,
            json_escape(storage_name(h.guest_storage.backing)),
            json_escape(&h.guest_storage.path),
            h.guest_storage.quota_bytes
        ),
        HalFrame::Ack { id, ack } => format_ack_json(*id, ack),
        HalFrame::Command { id, want_ack, cmd } => format!(
            "{{\"source\":\"hal\",\"type\":\"command\",\"id\":{id},\"want_ack\":{want_ack},\"detail\":{}}}",
            json_escape(&format!("{cmd:?}"))
        ),
        HalFrame::Event(ev) => format_hal_event_json(ev),
    }
}

fn opt_json_str(s: &Option<String>) -> String {
    match s {
        Some(v) => json_escape(v),
        None => "null".to_string(),
    }
}

fn format_hal_event_json(ev: &HalEvent) -> String {
    match ev {
        HalEvent::Reverse { engaged, source } => format!(
            "{{\"source\":\"hal\",\"type\":\"reverse\",\"engaged\":{engaged},\"reverse_source\":{}}}",
            json_escape(reverse_src_name(*source))
        ),
        HalEvent::Camera {
            signal,
            standard,
            power_good,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"camera\",\"signal\":{},\"standard\":{},\"power_good\":{power_good}}}",
            json_escape(camera_sig_name(*signal as u8)),
            json_escape(video_std_name(*standard))
        ),
        HalEvent::Audio {
            active_stream,
            latched_stream,
            volume,
            media_volume,
            nav_volume,
            call_volume,
            max_volume,
            muted,
            ducked,
            mic_enabled,
            bose_amp,
            eq,
        } => {
            let mut eq_json = String::from("{");
            for (idx, (k, v)) in eq.iter().enumerate() {
                if idx > 0 {
                    eq_json.push(',');
                }
                let _ = write!(eq_json, "{}:{}", json_escape(eq_param_name(*k)), v);
            }
            eq_json.push('}');
            format!(
                "{{\"source\":\"hal\",\"type\":\"audio\",\"active_stream\":{},\"latched_stream\":{},\"volume\":{volume},\"media_volume\":{media_volume},\"nav_volume\":{nav_volume},\"call_volume\":{call_volume},\"max_volume\":{max_volume},\"muted\":{muted},\"ducked\":{ducked},\"mic_enabled\":{mic_enabled},\"bose_amp\":{bose_amp},\"eq\":{eq_json}}}",
                json_escape(stream_name(*active_stream as u8)),
                json_escape(stream_name(*latched_stream as u8))
            )
        }
        HalEvent::Display {
            backlight_pct,
            scrim_alpha,
            night_mode,
            screen_off,
            drm_failover,
            reverse_override,
            last_wake,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"display\",\"backlight_pct\":{backlight_pct},\"scrim_alpha\":{scrim_alpha},\"night_mode\":{night_mode},\"screen_off\":{screen_off},\"drm_failover\":{drm_failover},\"reverse_override\":{reverse_override},\"last_wake\":{}}}",
            opt_json_str(last_wake)
        ),
        HalEvent::Power {
            acc_on,
            ignition,
            battery_mv,
            prewake_active,
            stealth_dark,
            quiescing,
            power_hold_active,
            battery_fresh,
            power_phase,
        } => {
            let batt = battery_mv
                .map(|m| m.to_string())
                .unwrap_or_else(|| "null".to_string());
            format!(
                "{{\"source\":\"hal\",\"type\":\"power\",\"acc_on\":{acc_on},\"ignition\":{},\"battery_mv\":{batt},\"battery_fresh\":{battery_fresh},\"power_hold_active\":{power_hold_active},\"power_phase\":{},\"prewake_active\":{prewake_active},\"stealth_dark\":{stealth_dark},\"quiescing\":{quiescing}}}",
                json_escape(ignition_name(*ignition as u8)),
                json_escape(power_phase_name(*power_phase))
            )
        }
        HalEvent::DoorUnlockWake => {
            "{\"source\":\"hal\",\"type\":\"door_unlock_wake\"}".to_string()
        }
        HalEvent::ShutdownRequested {
            reason,
            deadline_ms,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"shutdown_requested\",\"reason\":{},\"deadline_ms\":{deadline_ms}}}",
            json_escape(shutdown_reason_name(*reason))
        ),
        HalEvent::WatchdogHeartbeat { seq, uptime_ms } => format!(
            "{{\"source\":\"hal\",\"type\":\"watchdog_heartbeat\",\"seq\":{seq},\"uptime_ms\":{uptime_ms}}}"
        ),
        HalEvent::Vehicle {
            speed_kph_x10,
            gear,
            parking_brake,
            steering_deg_x10,
            night_mode,
            dimmer_level,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"vehicle\",\"speed_kph_x10\":{speed_kph_x10},\"gear\":{},\"parking_brake\":{parking_brake},\"steering_deg_x10\":{steering_deg_x10},\"night_mode\":{night_mode},\"dimmer_level\":{dimmer_level}}}",
            json_escape(gear_name(*gear as u8))
        ),
        HalEvent::Tuner {
            band,
            freq_khz,
            station,
            radio_text,
            pty,
            stereo,
            signal,
            hd_subchannel,
        } => {
            let hd = hd_subchannel
                .map(|h| h.to_string())
                .unwrap_or_else(|| "null".to_string());
            format!(
                "{{\"source\":\"hal\",\"type\":\"tuner\",\"band\":{},\"freq_khz\":{freq_khz},\"station\":{},\"radio_text\":{},\"pty\":{},\"stereo\":{stereo},\"signal\":{signal},\"hd_subchannel\":{hd}}}",
                json_escape(band_name(*band)),
                opt_json_str(station),
                opt_json_str(radio_text),
                opt_json_str(pty)
            )
        }
        HalEvent::Bluetooth {
            adapter_name,
            discoverable,
            remaining_s,
            pairable,
            bt_ready,
            devices,
            fault,
        } => {
            let mut devs = String::from("[");
            for (idx, d) in devices.iter().enumerate() {
                if idx > 0 {
                    devs.push(',');
                }
                let _ = write!(
                    devs,
                    "{{\"address\":{},\"name\":{},\"connected\":{},\"connecting\":{}}}",
                    json_escape(&d.address),
                    json_escape(&d.name),
                    d.connected,
                    d.connecting
                );
            }
            devs.push(']');
            format!(
                "{{\"source\":\"hal\",\"type\":\"bluetooth\",\"adapter_name\":{},\"bt_ready\":{bt_ready},\"discoverable\":{discoverable},\"remaining_s\":{remaining_s},\"pairable\":{pairable},\"devices\":{devs},\"fault\":{}}}",
                json_escape(adapter_name),
                opt_json_str(fault)
            )
        }
        HalEvent::BtSspRequest {
            address,
            name,
            passkey,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"bt_ssp_request\",\"address\":{},\"name\":{},\"passkey\":{passkey}}}",
            json_escape(address),
            json_escape(name)
        ),
        HalEvent::BtSspCleared => "{\"source\":\"hal\",\"type\":\"bt_ssp_cleared\"}".to_string(),
        HalEvent::VehicleSetting { key_id, key, value } => {
            let v = match value {
                VehicleSettingValue::Bool(b) => b.to_string(),
                VehicleSettingValue::Int(i) => i.to_string(),
            };
            format!(
                "{{\"source\":\"hal\",\"type\":\"vehicle_setting\",\"key_id\":{},\"key\":{},\"value\":{v}}}",
                *key_id as u16,
                json_escape(key)
            )
        }
        HalEvent::Lifecycle {
            storage,
            can_reboot_stock,
            can_uninstall,
            usb_update_ready,
            first_boot_notice,
            interlock_block,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"lifecycle\",\"storage\":{},\"can_reboot_stock\":{can_reboot_stock},\"can_uninstall\":{can_uninstall},\"usb_update_ready\":{usb_update_ready},\"first_boot_notice\":{first_boot_notice},\"interlock_block\":{}}}",
            json_escape(storage_name(*storage)),
            json_escape(interlock_name(*interlock_block))
        ),
        HalEvent::VolumeUi(ui) => format!(
            "{{\"source\":\"hal\",\"type\":\"volume_ui\",\"display_stream\":{},\"latched_stream\":{},\"level\":{},\"max_level\":{},\"music_muted\":{},\"user_initiated\":{},\"event_origin\":{}}}",
            json_escape(stream_name(ui.display_stream as u8)),
            json_escape(stream_name(ui.latched_stream as u8)),
            ui.level,
            ui.max_level,
            ui.music_muted,
            ui.user_initiated,
            json_escape(volume_origin_name(ui.event_origin))
        ),
        HalEvent::YieldDrmMaster {
            reason,
            deadline_ms,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"yield_drm_master\",\"reason\":{},\"deadline_ms\":{deadline_ms}}}",
            json_escape(yield_reason_name(*reason))
        ),
        HalEvent::FlightRecorder {
            chunk_index,
            total_chunks,
            total_entries,
            dropped_entries,
            text,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"flight_recorder\",\"chunk_index\":{chunk_index},\"total_chunks\":{total_chunks},\"total_entries\":{total_entries},\"dropped_entries\":{dropped_entries},\"text\":{}}}",
            json_escape(text)
        ),
        HalEvent::TimeObservation(obs) => {
            let utc = obs
                .utc_ms
                .map(|v| v.to_string())
                .unwrap_or_else(|| "null".into());
            let off = obs
                .utc_offset_min
                .map(|v| v.to_string())
                .unwrap_or_else(|| "null".into());
            let dst = obs
                .dst_offset_min
                .map(|v| v.to_string())
                .unwrap_or_else(|| "null".into());
            let unc = obs
                .uncertainty_ms
                .map(|v| v.to_string())
                .unwrap_or_else(|| "null".into());
            format!(
                "{{\"source\":\"hal\",\"type\":\"time_observation\",\"time_source\":{},\"valid\":{},\"observed_mono_ms\":{},\"utc_ms\":{utc},\"utc_offset_min\":{off},\"dst_offset_min\":{dst},\"uncertainty_ms\":{unc}}}",
                json_escape(time_source_name(obs.source)),
                obs.valid,
                obs.observed_mono_ms,
            )
        }
        HalEvent::UsbBundleReady(b) => format!(
            "{{\"source\":\"hal\",\"type\":\"usb_bundle_ready\",\"present\":{},\"can_install\":{},\"has_initramfs\":{},\"schema\":{},\"kernel_bytes\":{},\"initramfs_bytes\":{},\"total_bytes\":{},\"name\":{},\"version\":{},\"board\":{},\"sha256\":{},\"bundle_dir\":{}}}",
            b.present,
            b.can_install,
            b.has_initramfs,
            b.schema,
            b.kernel_bytes,
            b.initramfs_bytes,
            b.total_bytes,
            json_escape(&b.name),
            json_escape(&b.version),
            json_escape(&b.board),
            json_escape(&b.sha256),
            json_escape(&b.bundle_dir),
        ),
        HalEvent::Powertrain(pt) => {
            fn opt_num<T: ToString>(v: Option<T>) -> String {
                v.map(|x| x.to_string()).unwrap_or_else(|| "null".into())
            }
            format!(
                "{{\"source\":\"hal\",\"type\":\"powertrain\",\"valid_mask\":{},\"engine_rpm\":{},\"pcm_speed_kph_x100\":{},\"accel_pedal_raw\":{},\"coolant_temp_c\":{},\"baro_kpa\":{},\"odometer_km\":{},\"ambient_temp_c\":{},\"can_battery_mv\":{},\"fuel_level_raw\":{},\"steering_torque\":{},\"epas_assist_power\":{}}}",
                pt.valid_mask(),
                opt_num(pt.engine_rpm),
                opt_num(pt.pcm_speed_kph_x100),
                opt_num(pt.accel_pedal_raw),
                opt_num(pt.coolant_temp_c),
                opt_num(pt.baro_kpa),
                opt_num(pt.odometer_km),
                opt_num(pt.ambient_temp_c),
                opt_num(pt.can_battery_mv),
                opt_num(pt.fuel_level_raw),
                opt_num(pt.steering_torque),
                opt_num(pt.epas_assist_power),
            )
        }
        HalEvent::GnssFix(fix) => {
            fn opt_num<T: ToString>(v: Option<T>) -> String {
                v.map(|x| x.to_string()).unwrap_or_else(|| "null".into())
            }
            let q = match fix.fix_quality {
                GnssFixQuality::Invalid => "invalid",
                GnssFixQuality::Gps => "gps",
                GnssFixQuality::Dgps => "dgps",
                GnssFixQuality::DeadReckoning => "dead_reckoning",
            };
            let nmea_json: Vec<String> = fix
                .nmea_sentences
                .iter()
                .map(|s| json_escape(s))
                .collect();
            format!(
                "{{\"source\":\"hal\",\"type\":\"gnss_fix\",\"observed_mono_ms\":{},\"utc_ms\":{},\"valid_mask\":{},\"fix_quality\":{},\"satellites\":{},\"lat_e7\":{},\"lon_e7\":{},\"alt_mm\":{},\"geoid_sep_mm\":{},\"speed_cm_s\":{},\"heading_mdeg\":{},\"hdop_e2\":{},\"nmea_sentences\":[{}]}}",
                fix.observed_mono_ms,
                opt_num(fix.utc_ms),
                fix.valid_mask(),
                json_escape(q),
                fix.satellites,
                opt_num(fix.lat_e7),
                opt_num(fix.lon_e7),
                opt_num(fix.alt_mm),
                opt_num(fix.geoid_sep_mm),
                opt_num(fix.speed_cm_s),
                opt_num(fix.heading_mdeg),
                opt_num(fix.hdop_e2),
                nmea_json.join(","),
            )
        }
        HalEvent::EnergyEconomy(eem) => format!(
            "{{\"source\":\"hal\",\"type\":\"energy_economy\",\"valid_mask\":{},\"odo_pulse_total\":{},\"fuel_pulse_total\":{},\"cluster_avg_fuel_raw\":{},\"svd_fuel_rate_raw\":{},\"svd_fuel_ieloop_raw\":{},\"regen_power_iel_raw\":{},\"elec_load_iel_raw\":{},\"istop_flags\":{},\"regen_bar_lvl\":{},\"cap_charge_bar_lvl\":{},\"cap_to_elec_active\":{},\"energy_flow_state\":{},\"cap_soc_level\":{},\"cap_soc_pct_warn\":{},\"siss_status\":{},\"siss_engine_state\":{},\"cyl_state\":{},\"dist_unit_cfg\":{},\"fuel_unit_cfg\":{},\"regen_type\":{},\"bisg_type\":{},\"fuel_type\":{},\"oil_deteriorate_lvl\":{},\"trip_reset_sync_mode\":{},\"dcdc_flags\":{},\"dcdc_out_u_rq\":{},\"dcdc_soc_chrg_over_u_rq\":{},\"regen_ctl_stat\":{}}}",
            eem.valid_mask,
            eem.odo_pulse_total,
            eem.fuel_pulse_total,
            eem.cluster_avg_fuel_raw,
            eem.svd_fuel_rate_raw,
            eem.svd_fuel_ieloop_raw,
            eem.regen_power_iel_raw,
            eem.elec_load_iel_raw,
            eem.istop_flags,
            eem.regen_bar_lvl,
            eem.cap_charge_bar_lvl,
            eem.cap_to_elec_active,
            eem.energy_flow_state,
            eem.cap_soc_level,
            eem.cap_soc_pct_warn,
            eem.siss_status,
            eem.siss_engine_state,
            eem.cyl_state,
            eem.dist_unit_cfg,
            eem.fuel_unit_cfg,
            eem.regen_type,
            eem.bisg_type,
            eem.fuel_type,
            eem.oil_deteriorate_lvl,
            eem.trip_reset_sync_mode,
            eem.dcdc_flags,
            eem.dcdc_out_u_rq,
            eem.dcdc_soc_chrg_over_u_rq,
            eem.regen_ctl_stat,
        ),
        HalEvent::Maintenance(m) => format!(
            "{{\"source\":\"hal\",\"type\":\"maintenance\",\"valid_mask\":{},\"oil_deterioration_pct\":{},\"oil_deterioration_warn\":{},\"oil_deterioration_active\":{},\"oil_deterioration_reset_echo\":{},\"oil_level_monitor\":{},\"oil_level_sens_warn\":{},\"maint_wrench_active\":{},\"fuel_type\":{},\"ols_variant\":{}}}",
            m.valid_mask,
            m.oil_deterioration_pct,
            m.oil_deterioration_warn,
            m.oil_deterioration_active,
            m.oil_deterioration_reset_echo,
            m.oil_level_monitor,
            m.oil_level_sens_warn,
            m.maint_wrench_active,
            m.fuel_type,
            m.ols_variant,
        ),
        HalEvent::KeylessAndDriver(k) => format!(
            "{{\"source\":\"hal\",\"type\":\"keyless_driver\",\"valid_mask\":{},\"engine_start_key\":{},\"transmitter_no\":{},\"door_lock_state\":{},\"key_flags\":{},\"lamp_key_red\":{},\"escl_display\":{}}}",
            k.valid_mask,
            k.engine_start_key,
            k.transmitter_no,
            k.door_lock_state,
            k.key_flags,
            k.lamp_key_red,
            k.escl_display,
        ),
        HalEvent::BodyLightingWipers(b) => format!(
            "{{\"source\":\"hal\",\"type\":\"body_lighting_wipers\",\"valid_mask\":{},\"doors_ajar_mask\":{},\"turn_hazard_mask\":{},\"exterior_lamp_mask\":{},\"headlight_mode\":{},\"rls_headlight_req\":{},\"front_wiper_state\":{},\"rls_wiper_req\":{},\"rear_wiper_active\":{},\"washer_fluid_level\":{},\"brake_fluid_level\":{},\"oil_pressure_warn\":{}}}",
            b.valid_mask,
            b.doors_ajar_mask,
            b.turn_hazard_mask,
            b.exterior_lamp_mask,
            b.headlight_mode,
            b.rls_headlight_req,
            b.front_wiper_state,
            b.rls_wiper_req,
            b.rear_wiper_active,
            b.washer_fluid_level,
            b.brake_fluid_level,
            b.oil_pressure_warn,
        ),
        HalEvent::SafetyAndAdas(s) => format!(
            "{{\"source\":\"hal\",\"type\":\"safety_adas\",\"valid_mask\":{},\"occupant_flags\":{},\"rcm_ril_req\":{},\"ocs_status\":{},\"pad_ind\":{},\"bsm_warn_left\":{},\"bsm_warn_right\":{},\"bsm_status\":{},\"rcta_status\":{},\"bsm_rcta_flags\":{},\"tpms_lamp\":{},\"tpms_display\":{},\"tpms_buzzer\":{},\"dsc_active_flags\":{},\"abs_lamp\":{},\"slip_lamp\":{},\"scbs_status\":{},\"adas_lamps_acc_ldw_hbc\":[{},{},{}],\"adas_fault_flags\":{}}}",
            s.valid_mask,
            s.occupant_flags,
            s.rcm_ril_req,
            s.ocs_status,
            s.pad_ind,
            s.bsm_warn_left,
            s.bsm_warn_right,
            s.bsm_status,
            s.rcta_status,
            s.bsm_rcta_flags,
            s.tpms_lamp,
            s.tpms_display,
            s.tpms_buzzer,
            s.dsc_active_flags,
            s.abs_lamp,
            s.slip_lamp,
            s.scbs_status,
            s.adas_lamps_acc_ldw_hbc[0],
            s.adas_lamps_acc_ldw_hbc[1],
            s.adas_lamps_acc_ldw_hbc[2],
            s.adas_fault_flags,
        ),
        HalEvent::VehicleClock(vc) => format!(
            "{{\"source\":\"hal\",\"type\":\"vehicle_clock\",\"observed_mono_ms\":{},\"flags\":{},\"global_real_time_ds\":{},\"ig_on_timer_s\":{},\"power_mode_raw\":{}}}",
            vc.observed_mono_ms,
            vc.flags,
            vc.global_real_time_ds()
                .map_or_else(|| "null".to_string(), |v| v.to_string()),
            vc.ig_on_timer_s()
                .map_or_else(|| "null".to_string(), |v| v.to_string()),
            vc.power_mode_raw()
                .map_or_else(|| "null".to_string(), |v| v.to_string()),
        ),
        HalEvent::VehicleCapabilities(c) => format!(
            "{{\"source\":\"hal\",\"type\":\"vehicle_capabilities\",\"observed_blocks_mask\":{},\"feature_flags\":{},\"vehicle_type\":{},\"tire_circumference_mm\":{},\"brand\":{},\"body_style\":{},\"fuel_capability\":{},\"gearbox_type\":{},\"amp_type\":{},\"bsm_type\":{},\"regen_type\":{},\"pcs_mrcc_type\":{},\"psm_type\":{},\"hud_type\":{},\"destination_region\":{},\"drive_type\":{}}}",
            c.observed_blocks_mask,
            c.feature_flags,
            c.vehicle_type,
            c.tire_circumference_mm()
                .map_or_else(|| "null".to_string(), |v| v.to_string()),
            c.brand,
            c.body_style,
            c.fuel_capability,
            c.gearbox_type,
            c.amp_type,
            c.bsm_type,
            c.regen_type,
            c.pcs_mrcc_type,
            c.psm_type,
            c.hud_type,
            c.destination_region,
            c.drive_type,
        ),
        HalEvent::ParkingSensors(p) => format!(
            "{{\"source\":\"hal\",\"type\":\"parking_sensors\",\"valid_mask\":{},\"status_flags\":{},\"sys_variation\":{},\"zones\":[{},{},{},{},{},{}],\"camera_view_status\":{},\"view_system_status\":{}}}",
            p.valid_mask,
            p.status_flags,
            p.sys_variation,
            p.zones[0],
            p.zones[1],
            p.zones[2],
            p.zones[3],
            p.zones[4],
            p.zones[5],
            p.camera_view_status,
            p.view_system_status,
        ),
        HalEvent::VehicleDynamics(d) => format!(
            "{{\"source\":\"hal\",\"type\":\"vehicle_dynamics\",\"valid_mask\":{},\"yaw_rate_sum_raw\":{},\"yaw_sample_count\":{},\"yaw_rate_deg_s_x10\":{},\"long_accel_raw\":{},\"long_accel_qf\":{},\"long_accel_cm_s2\":{},\"brake_pressure_raw\":{},\"brake_pressure_qf\":{},\"brake_pressure_kpa\":{},\"lat_accel_raw\":{},\"lat_accel_qf\":{},\"lat_accel_cm_s2\":{}}}",
            d.valid_mask,
            d.yaw_rate_sum_raw,
            d.yaw_sample_count,
            d.yaw_rate_deg_s_x10()
                .map_or_else(|| "null".to_string(), |v| v.to_string()),
            d.long_accel_raw,
            d.long_accel_qf,
            d.long_accel_cm_s2()
                .map_or_else(|| "null".to_string(), |v| v.to_string()),
            d.brake_pressure_raw,
            d.brake_pressure_qf,
            d.brake_pressure_kpa()
                .map_or_else(|| "null".to_string(), |v| v.to_string()),
            d.lat_accel_raw,
            d.lat_accel_qf,
            d.lat_accel_cm_s2()
                .map_or_else(|| "null".to_string(), |v| v.to_string()),
        ),
        HalEvent::HudStatus(h) => format!(
            "{{\"source\":\"hal\",\"type\":\"hud_status\",\"valid_mask\":{},\"equipped\":{},\"active\":{},\"hud_type\":{},\"owner\":{},\"tsr_mode\":{},\"tsr_status\":{}}}",
            h.valid_mask,
            h.is_equipped()
                .map_or_else(|| "null".to_string(), |v| v.to_string()),
            h.is_active()
                .map_or_else(|| "null".to_string(), |v| v.to_string()),
            h.hud_type()
                .map_or_else(|| "null".to_string(), |v| v.to_string()),
            if h.has_valid(mzd_protocol::HUD_VALID_OWNER) {
                h.owner.to_string()
            } else {
                "null".to_string()
            },
            h.tsr()
                .map_or_else(|| "null".to_string(), |(m, _)| m.to_string()),
            h.tsr()
                .map_or_else(|| "null".to_string(), |(_, s)| s.to_string()),
        ),
        HalEvent::VehicleWarnings(w) => format!(
            "{{\"source\":\"hal\",\"type\":\"vehicle_warnings\",\"valid_mask\":{},\"warning_bits_lo\":{},\"active_warning_bits\":{},\"active_warning_count\":{},\"coolant_warn_raw\":{},\"tpms_state_raw\":{},\"epb_disp_raw\":{}}}",
            w.valid_mask,
            w.warning_bits_lo,
            w.active_warning_bits(),
            w.active_warning_count(),
            w.coolant_warn_raw,
            w.tpms_state_raw,
            w.epb_disp_raw,
        ),
    }
}
