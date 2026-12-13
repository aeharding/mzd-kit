// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone Model B (`libmzd`) direct-hardware example — running WITHOUT `mzdd`.
//!
//! Demonstrates how a power-user Guest OS that disables `mzdd` (`[runtime] mzdd = false` in
//! `mzd-guest.toml` or `mzd.mzdd=0` on the kernel command line) links `mzd-hal-mazda-gen1`
//! directly to own every Mazda Connect Gen-1 hardware bus with zero daemon hop:
//! - Renesas VIP SPI framing, cold-boot handshake, ATOD battery poll & Tier-1 telemetry (`vip`)
//! - Board-agnostic deterministic state machine (`core::engine::MzdCoreEngine`)
//! - Dual-source Reverse fusion (`core::reverse::DualSourceReverse`: GPIO43 + VIP `0x00C0[3]`)
//! - 7" LVDS Display MCU wake, PWM brightness, and multi-touch decoding (`lvds_uart`)
//! - UART5 RS-485 `jciTds` SDLP / RDS-TMC framing (`sdlp`, `linux_hw::Rs485RdsPort`)
//! - `DO_WDI` (`GPIO84`, 400 ms) watchdog keepalive + atomic `/run/mzd/healthy` settle recipe
//!
//! Modes:
//! - Default (macOS or Linux dev host): deterministic wire-replay self-check (`--self-test`),
//!   exercising the exact `libmzd` codecs and `MzdCoreEngine` without touching CMU hardware.
//! - Live CMU hardware (Linux ARMv7 with `mzdd` disabled): pass `--live` to open
//!   `/dev/spidev1.0`, `GPIO42`/`GPIO43`/`GPIO84`, `/dev/ttymxc0`, and `/dev/ttymxc4`.
//!
//! NEVER pass `--live` while `mzdd` is running — hardware buses strictly require a single writer.

#[cfg(target_os = "linux")]
use mzd_hal_mazda_gen1::core::engine::EngineStepOutput;
use mzd_hal_mazda_gen1::core::engine::{EngineConfig, MzdCoreEngine};
use mzd_hal_mazda_gen1::core::power::ACC_OFF_DEBOUNCE_MS;
use mzd_hal_mazda_gen1::core::reverse::DualSourceReverse;
use mzd_hal_mazda_gen1::lvds_uart::{decode_touch_frame, encode_brightness_cmd};
use mzd_hal_mazda_gen1::protocol::{HalEvent, HEALTHY_FILE};
use mzd_hal_mazda_gen1::sdlp::{
    decode_sdlp_payload, encode_sdlp_frame, SdlpDecoder, SdlpMessage, SDLP_MSG_RDS_TMC,
};
use mzd_hal_mazda_gen1::vip::{
    encode_hw_command, VipFrame, VipLinkState, VipMessage, VipSpiFramer,
    MSG_ENGINE_VEHICLE_THROTTLE, MSG_EPAS_CONTROL, MSG_GCC_TELEMETRY, MSG_GPIO_STATUS,
    MSG_HEC_MULTI_SWITCH_FUEL, MSG_POWERTRAIN_DATA, MSG_SYS_HELLO, MSG_SYS_POWER_STATE,
    MSG_WHEEL_SPEED,
};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

/// Atomically settle A/B boot health and stop the early init watchdog kicker once your OS owns
/// `DO_WDI` (`GPIO84`) and has brought up its display/main loop.
///
/// Rejects symlinks and writes via temp-file + `rename` so `/run/mzd/healthy` is never observed
/// half-written by `/init` or health monitors.
fn settle_healthy_marker(run_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(run_dir)?;
    let target = run_dir.join(HEALTHY_FILE);
    if let Ok(meta) = fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symlink at healthy marker path",
            ));
        }
    }
    let tmp = run_dir.join(".healthy.tmp");
    let _ = fs::remove_file(&tmp);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o644)
            .open(&tmp)?;
        f.write_all(b"status=healthy\n")?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let mut f = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
        f.write_all(b"status=healthy\n")?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &target)
}

/// Portable deterministic self-check exercising the complete `libmzd` stack with zero hardware I/O.
fn run_portable_self_test() {
    let dual_rev = Arc::new(DualSourceReverse::new());
    let mut engine = MzdCoreEngine::new(EngineConfig::default(), Arc::clone(&dual_rev));
    let mut framer = VipSpiFramer::new();
    let mut vip_link = VipLinkState::new();

    // 1. Cold-boot / hot-kexec 6-frame VIP startup handshake (0x0030, 0x0043, 0x0050, 0x0051, 0x0002, 0x0160).
    framer.enqueue_startup_handshake();
    assert_eq!(framer.tx_queue_len(), 6);
    let (first_tx, sent_data) = framer.next_tx_frame();
    assert!(sent_data);
    assert_eq!(u16::from_le_bytes([first_tx[0], first_tx[1]]), 0x0030);

    // 2. Decode real-car VIP SPI frames through VipFrame -> VipLinkState -> MzdCoreEngine.
    let wire_frames: [VipMessage; 7] = [
        VipMessage::empty(MSG_SYS_HELLO),
        // 0x0100: 4 wheels at 25.00 km/h (10000 + 2500 = 12500 = 0x30D4)
        VipMessage::new(
            MSG_WHEEL_SPEED,
            &[0x0f, 0xd4, 0x30, 0xd4, 0x30, 0xd4, 0x30, 0xd4, 0x30],
        ),
        // 0x015B: PCM 25.06 km/h, 1478 RPM, accel pedal 145
        VipMessage::new(
            MSG_ENGINE_VEHICLE_THROTTLE,
            &[
                0x2f, 0xca, 0x09, 0xe3, 0x02, 0x91, 0x00, 0x03, 0x00, 0x00, 0x00, 0x03,
            ],
        ),
        // 0x0107: coolant 85 C (0x7d - 40), baro 98 kPa (0x31 * 2)
        VipMessage::new(MSG_POWERTRAIN_DATA, &[0x0f, 0x7d, 0x29, 0xb4, 0x31]),
        // 0x0123 0xC001 (LE): synthetic odometer 123,456 km, ambient +1 C
        VipMessage::new(
            MSG_GCC_TELEMETRY,
            &[0x01, 0xc0, 0x40, 0xe2, 0x01, 0x00, 0x29],
        ),
        // 0x011B mask=0x04: fuel level raw 60
        VipMessage::new(MSG_HEC_MULTI_SWITCH_FUEL, &[0x04, 0x3c]),
        // 0x0119 mask=0x7E: EPAS assist power 10, torque -34 (0x5e - 128)
        VipMessage::new(
            MSG_EPAS_CONTROL,
            &[0x7e, 0x0a, 0x5e, 0x00, 0x00, 0x00, 0x00, 0x98, 0x00, 0x03],
        ),
    ];

    let mut now_ms = 1_000u64;
    let mut last_powertrain = None;
    for msg in wire_frames {
        let raw = msg.encode();
        let VipFrame::Data(decoded) = VipFrame::decode(&raw) else {
            panic!("invalid VIP frame checksum");
        };
        let bus_events = vip_link.handle_rx(decoded, now_ms);
        let step = engine.on_bus_events(&bus_events, now_ms);
        for cmd in step.bus_tx {
            framer.enqueue(encode_hw_command(cmd));
        }
        for ev in step.hal_events {
            if let HalEvent::Powertrain(pt) = ev {
                last_powertrain = Some(pt);
            }
        }
        now_ms += 50;
    }

    let snap = engine.snapshot(now_ms);
    let pt = last_powertrain.expect("merged powertrain telemetry");
    assert_eq!(snap.speed_kph_x10, 250);
    assert_eq!(pt.engine_rpm, Some(1_478));
    assert_eq!(pt.coolant_temp_c, Some(85));
    assert_eq!(pt.odometer_km, Some(123_456));
    assert_eq!(pt.fuel_level_raw, Some(60));
    assert_eq!(pt.steering_torque, Some(-34));

    // 3. Dual-source Reverse (GPIO43 instant + VIP 0x00C0[3] debounced).
    let step_rev = engine.on_gpio43_edge(true, now_ms);
    assert!(dual_rev.is_effective_reverse());
    assert!(step_rev
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::Reverse { engaged: true, .. })));
    let _ = vip_link.handle_rx(VipMessage::new(MSG_GPIO_STATUS, &[1, 1, 0, 1]), now_ms);
    let _ = engine.on_gpio43_edge(false, now_ms + 100);

    // 4. LVDS Display MCU brightness PWM frame + multi-touch decode.
    let pwm_cmd = encode_brightness_cmd(6_500);
    assert_eq!(pwm_cmd.len(), 11);
    let x: u16 = 400;
    let y_inv: u16 = 239;
    let mut touch_pkt = [0u8; 13];
    touch_pkt[0..5].copy_from_slice(&[0x79, 0x02, 0x00, 0x08, 0x03]);
    touch_pkt[5] = 2; // slot 0
    touch_pkt[6] = 0x01; // Down
    touch_pkt[7] = (x >> 2) as u8;
    touch_pkt[8] = (y_inv >> 2) as u8;
    touch_pkt[9] = (((x & 0x03) << 6) | ((y_inv & 0x03) << 2)) as u8;
    touch_pkt[12] = touch_pkt[..12].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    let mut touch_seq = 0u32;
    let touch_batch =
        decode_touch_frame(&touch_pkt, now_ms as u32, &mut touch_seq).expect("valid touch frame");
    assert_eq!(touch_batch.len, 1);

    // 5. UART5 RS-485 SDLP (0x01 RDS-TMC) decode into MzdCoreEngine::on_rds_groups().
    //    Payload: 5-byte TMC sub-header + group_count(1) + 8-byte RDS 0A group (PI=0x54A8, PS[0..2]="MZ").
    let mut sdlp_payload = [0u8; 14];
    sdlp_payload[5] = 1;
    sdlp_payload[6..8].copy_from_slice(&0x54a8u16.to_be_bytes());
    sdlp_payload[8..10].copy_from_slice(&0x0000u16.to_be_bytes());
    sdlp_payload[10..12].copy_from_slice(&0x0000u16.to_be_bytes());
    sdlp_payload[12..14].copy_from_slice(b"MZ");
    let wire_sdlp = encode_sdlp_frame(SDLP_MSG_RDS_TMC, 0, 1, &sdlp_payload).expect("encode sdlp");
    let mut sdlp = SdlpDecoder::new();
    let mut rds_groups = Vec::new();
    sdlp.feed_bytes_ref(&wire_sdlp, |res| {
        if let Ok(frame) = res {
            if let Ok(SdlpMessage::RdsTmc(tmc)) = decode_sdlp_payload(frame) {
                rds_groups.extend(tmc.groups());
            }
        }
    });
    assert_eq!(rds_groups.len(), 1);
    let _ = engine.on_rds_groups(&rds_groups);

    // 6. Verify ACC-OFF crank-sag debounce emits HalEvent::ShutdownRequested inside engine.tick().
    let acc_off_evs = vip_link.handle_rx(VipMessage::new(MSG_SYS_POWER_STATE, &[0x02]), now_ms);
    let _ = engine.on_bus_events(&acc_off_evs, now_ms);
    let shutdown_tick = engine.tick(now_ms + ACC_OFF_DEBOUNCE_MS);
    assert!(shutdown_tick
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::ShutdownRequested { .. })));

    // 7. Demonstrate atomic healthy settle marker in a scratch directory.
    let tmp_run = std::env::temp_dir().join(format!("libmzd-direct-{}", std::process::id()));
    settle_healthy_marker(&tmp_run).expect("write healthy marker");
    let content = fs::read_to_string(tmp_run.join(HEALTHY_FILE)).expect("read healthy marker");
    assert_eq!(content, "status=healthy\n");
    let _ = fs::remove_dir_all(&tmp_run);

    println!(
        "libmzd_direct self-test OK: speed={:.1} km/h rpm={} coolant={}C odo={}km fuel={} trq={:+} touch_slots={} rds_groups={}",
        snap.speed_kph(),
        pt.engine_rpm.unwrap_or(0),
        pt.coolant_temp_c.unwrap_or(0),
        pt.odometer_km.unwrap_or(0),
        pt.fuel_level_raw.unwrap_or(0),
        pt.steering_torque.unwrap_or(0),
        touch_batch.len,
        rds_groups.len(),
    );
}

#[cfg(target_os = "linux")]
fn apply_step_output(
    step: EngineStepOutput,
    framer: &mut VipSpiFramer,
    lvds: &mut Option<mzd_hal_mazda_gen1::lvds_uart::linux::LvdsUart>,
    powerdown_sent: &mut bool,
) {
    use mzd_hal_mazda_gen1::vip::MSG_MAP_POWERDOWN_READY;

    for cmd in step.bus_tx {
        framer.enqueue(encode_hw_command(cmd));
    }
    if let Some(disp) = lvds.as_mut() {
        if step.lvds_wake_requested {
            disp.send_cold_wake();
        }
        if let Some(pwm) = step.desired_pwm {
            let _ = disp.set_brightness(pwm);
        }
    }
    for ev in step.hal_events {
        match ev {
            HalEvent::Power { acc_on: true, .. } => {
                *powerdown_sent = false;
            }
            HalEvent::ShutdownRequested { .. } if !*powerdown_sent => {
                // `PowerSupervisor` emits `ShutdownRequested` inside `engine.tick(now_ms)` after the
                // 6 s ACC-OFF crank-sag debounce (or 30 s prewake timeout). Flush persistent state
                // within 250 ms, then tell VIP we are ready for powerdown.
                *powerdown_sent = true;
                framer.enqueue(VipMessage::ascii_bool(MSG_MAP_POWERDOWN_READY, true));
            }
            _ => {}
        }
    }
}

#[cfg(target_os = "linux")]
fn run_live_mazda_gen1() -> io::Result<()> {
    use mzd_hal_mazda_gen1::linux_hw::{LinuxReverseGpio, Rs485RdsPort};
    use mzd_hal_mazda_gen1::lvds_uart::{linux::LvdsUart, LVDS_UART_DEV};
    use mzd_hal_mazda_gen1::protocol::DEFAULT_RUN_DIR;
    use mzd_hal_mazda_gen1::vip::{
        linux::{probe_acc_on, VipSpiBus, WdiKicker},
        ATOD_BATTERY_CHANNEL, MSG_ATOD_REQUEST_1, MSG_HB_RESP, VIP_IRQ_GPIO, VIP_SPI_DEV,
    };
    use std::time::{Duration, Instant};

    // Single-writer safety: NEVER run with mzdd active.
    let dual_rev = Arc::new(DualSourceReverse::new());
    let mut cfg = EngineConfig::default();
    cfg.power.init_acc_on = probe_acc_on();
    let mut engine = MzdCoreEngine::new(cfg, Arc::clone(&dual_rev));

    // 1. Open hardware watchdog (DO_WDI GPIO84, 400 ms), Reverse GPIO43, VIP SPI, LVDS UART, & UART5 RS-485.
    let mut wdi = WdiKicker::open();
    let mut rev_gpio = LinuxReverseGpio::open_default();
    let mut vip_bus = VipSpiBus::open(VIP_SPI_DEV, VIP_IRQ_GPIO)
        .map_err(|e| io::Error::other(format!("open VIP SPI {VIP_SPI_DEV}: {e}")))?;
    let mut lvds = LvdsUart::open(LVDS_UART_DEV).ok();
    // On cold boot with a DRM/KMS compositor, the Mazda3 Display MCU ignores `send_cold_wake()`
    // and brightness PWM frames sent before `drmModeSetCrtc` establishes LVDS pixel-clock lock:
    // invoke `send_cold_wake()` + `set_brightness()` *after* your initial KMS modeset / Frame 0 flip.
    if let Some(ref mut disp) = lvds {
        disp.send_cold_wake();
        let _ = disp.set_brightness(engine.effective_lvds_pwm());
    }
    let mut rds_port = Rs485RdsPort::open_default();

    let mut framer = VipSpiFramer::new();
    framer.enqueue_startup_handshake();
    let mut vip_link = VipLinkState::new();

    // 2. Settle A/B boot and stop early init's temporary WDI kicker now that we own GPIO84.
    settle_healthy_marker(Path::new(DEFAULT_RUN_DIR))?;

    let started = Instant::now();
    let mut last_hb = Instant::now();
    let mut last_atod: Option<Instant> = None;
    let mut last_rev = rev_gpio.poll();
    let mut touch_seq = 0u32;
    let mut rds_buf = Vec::with_capacity(8);
    let mut powerdown_sent = false;

    loop {
        let now_ms = started.elapsed().as_millis() as u64;

        // Mandatory 400 ms hardware DO_WDI pulse on GPIO84.
        let _ = wdi.kick_if_due();

        // Instant GPIO43 Reverse check.
        let cur_rev = rev_gpio.poll();
        if cur_rev != last_rev {
            last_rev = cur_rev;
            let step = engine.on_gpio43_edge(cur_rev, now_ms);
            apply_step_output(step, &mut framer, &mut lvds, &mut powerdown_sent);
        }

        // Periodic 900 ms VIP heartbeat (0x0030) and 5 s ATOD channel-3 battery poll (0x0080 [0x03]).
        if last_hb.elapsed() >= Duration::from_millis(900) && framer.tx_queue_len() < 8 {
            last_hb = Instant::now();
            framer.enqueue(VipMessage::empty(MSG_HB_RESP));
        }
        if framer.is_link_ready()
            && framer.tx_queue_len() < 8
            && last_atod.map_or(true, |t| t.elapsed() >= Duration::from_secs(5))
        {
            last_atod = Some(Instant::now());
            framer.enqueue(VipMessage::new(MSG_ATOD_REQUEST_1, &[ATOD_BATTERY_CHANNEL]));
        }

        // Wait up to 10 ms for VIP GPIO42 falling-edge IRQ, then run one 20-byte full-duplex transfer.
        if vip_bus.wait_irq(10) {
            let (tx, sent_data) = framer.next_tx_frame();
            if let Ok(rx) = vip_bus.transfer(&tx) {
                if let VipFrame::Data(msg) = framer.on_rx_frame(&rx, sent_data) {
                    let bus_evs = vip_link.handle_rx(msg, now_ms);
                    while let Some(reply) = vip_link.next_tx_frame() {
                        framer.enqueue(reply);
                    }
                    let step = engine.on_bus_events(&bus_evs, now_ms);
                    apply_step_output(step, &mut framer, &mut lvds, &mut powerdown_sent);
                }
            }
        }

        // Poll 7" LVDS touch controller & optional UART5 RS-485 RDS-TMC stream.
        let touch_batch = lvds
            .as_mut()
            .and_then(|disp| disp.poll_touch_frame(now_ms as u32, &mut touch_seq));
        if let Some(batch) = touch_batch {
            for ev in batch.as_slice() {
                let mut step = EngineStepOutput::default();
                engine.process_input(*ev, now_ms, &mut step);
                apply_step_output(step, &mut framer, &mut lvds, &mut powerdown_sent);
            }
        }
        if let Some(ref mut rds) = rds_port {
            if rds.poll_rds_groups_into(&mut rds_buf) > 0 && !rds_buf.is_empty() {
                let _ = engine.on_rds_groups(&rds_buf);
            }
        }

        // Advance deterministic timers (VIP reverse debounce, ACC-OFF 6 s quiesce -> ShutdownRequested, backlight scrim).
        let tick = engine.tick(now_ms);
        apply_step_output(tick, &mut framer, &mut lvds, &mut powerdown_sent);
    }
}

fn main() {
    let live = std::env::args().any(|a| a == "--live");
    if !live {
        run_portable_self_test();
        return;
    }
    #[cfg(target_os = "linux")]
    {
        if let Err(e) = run_live_mazda_gen1() {
            eprintln!("libmzd_direct: live hardware error: {e}");
            std::process::exit(1);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("libmzd_direct: --live requires Linux on Mazda Connect Gen-1 hardware");
        std::process::exit(2);
    }
}
