// SPDX-License-Identifier: GPL-3.0-or-later
//! `hello-cmu` — Minimal copy-pasteable Layer-2 Guest starter for `mzd-kit`.
//!
//! Demonstrates the core `/run/mzd/*` binary C-ABI contracts:
//! 1. `< 50 ns` zero-syscall Reverse & telemetry polling via `/run/mzd/state.shm`.
//! 2. `< 5 us` 16-byte binary Commander/Volume rotary, button, & touch via `/run/mzd/input.sock`.
//! 3. Binary C-ABI + TLV control commands & ACK verification via `/run/mzd/hal.sock`.
//! 4. Readiness handoff via `CmdGuestReady` (Layer 1 `mzdd` owns & atomically writes
//!    `/run/mzd/healthy`), and `< 250 ms` ACC-OFF quiesce via `CmdPowerdownReady`.

use mzd_protocol::{
    endpoint_path, runtime_dir, AckStatus, AudioStream, CarKey, DisplayShmGuest, HalClient,
    HalCommand, HalEvent, HalFrame, InputClient, InputKind, InputPhase, MzdFlags, MzdInputEvent,
    MzdStateShm, ProtocolError, RadioBand, RotaryId, StateShmReader, DISPLAY_SHM_HEIGHT,
    DISPLAY_SHM_PIXEL_COUNT, DISPLAY_SHM_WIDTH, HAL_SOCK_FILE, INPUT_FLAG_L1_CONSUMED,
    INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    STOP.store(false, Ordering::SeqCst);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        let _ = libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
}

/// ISO 15008 minimum cap-height on 7.0" 800x480 133-PPI TN-LVDS (`docs/mazda-ux-invariants.md`).
const ISO15008_MIN_TEXT_PX: usize = 22;
const GLYPH_W: usize = 5;
const GLYPH_H: usize = 8;
/// Minimum bitmap scale (`8 * 3 = 24 px >= 22 px` ISO 15008 floor).
const MIN_TEXT_SCALE: usize = 3;
const _: () = assert!(GLYPH_H * MIN_TEXT_SCALE >= ISO15008_MIN_TEXT_PX);
/// Quiescent Neutral Slate for benign muted audio (`docs/mazda-ux-invariants.md` §5 — never red).
const MUTED_SLATE_XRGB: u32 = 0x94A3B8;

/// Live dashboard state rendered into `$MZD_SIM_DISPLAY_SHM` when running inside `mzd-vm`.
struct DashboardState {
    started: Instant,
    band: RadioBand,
    freq_khz: u32,
    station: String,
    last_input: String,
    last_touch: Option<(i16, i16)>,
    frame_count: u32,
}

impl Default for DashboardState {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            band: RadioBand::Fm,
            freq_khz: 89_900,
            station: "MZD-FM".to_string(),
            last_input: "READY - TURN DIAL OR TAP".to_string(),
            last_touch: None,
            frame_count: 0,
        }
    }
}

struct SimFb {
    guest: DisplayShmGuest,
    pixels: Vec<u32>,
}

impl SimFb {
    fn open_from_env() -> Option<Self> {
        match DisplayShmGuest::open_from_env() {
            Ok(Some(guest)) => Some(Self {
                guest,
                pixels: vec![0u32; DISPLAY_SHM_PIXEL_COUNT],
            }),
            Ok(None) => None,
            Err(e) => {
                eprintln!("[hello-cmu] warn: failed to open $MZD_SIM_DISPLAY_SHM: {e}");
                None
            }
        }
    }

    #[cfg(test)]
    fn open_path(path: &Path) -> Option<Self> {
        match DisplayShmGuest::open(path) {
            Ok(guest) => Some(Self {
                guest,
                pixels: vec![0u32; DISPLAY_SHM_PIXEL_COUNT],
            }),
            Err(e) => {
                eprintln!(
                    "[hello-cmu] warn: failed to open display.shm {}: {e}",
                    path.display()
                );
                None
            }
        }
    }

    fn render_and_present(&mut self, snap: &MzdStateShm, ui: &mut DashboardState) {
        render_dashboard_pixels(&mut self.pixels, snap, ui);
        let _ = self.guest.present_xrgb8888(&self.pixels);
    }
}

fn fill_rect(pixels: &mut [u32], x: usize, y: usize, rw: usize, rh: usize, col: u32) {
    const W: usize = DISPLAY_SHM_WIDTH as usize;
    const H: usize = DISPLAY_SHM_HEIGHT as usize;
    let x0 = x.min(W);
    let y0 = y.min(H);
    let x1 = x.saturating_add(rw).min(W);
    let y1 = y.saturating_add(rh).min(H);
    for row in y0..y1 {
        pixels[row * W + x0..row * W + x1].fill(col);
    }
}

fn draw_rect(pixels: &mut [u32], x: usize, y: usize, rw: usize, rh: usize, col: u32) {
    fill_rect(pixels, x, y, rw, 2, col);
    fill_rect(pixels, x, y + rh.saturating_sub(2), rw, 2, col);
    fill_rect(pixels, x, y, 2, rh, col);
    fill_rect(pixels, x + rw.saturating_sub(2), y, 2, rh, col);
}

fn draw_text_clipped(
    pixels: &mut [u32],
    x: usize,
    y: usize,
    max_x: usize,
    text: &str,
    scale: usize,
    col: u32,
) {
    let s = scale.max(MIN_TEXT_SCALE);
    let glyph_px_w = GLYPH_W * s;
    let advance = (GLYPH_W + 1) * s;
    let mut cx = x;
    for ch in text.bytes() {
        if cx.saturating_add(glyph_px_w) > max_x {
            break;
        }
        let g = glyph_5x8(ch.to_ascii_uppercase());
        for (row, &bits) in g.iter().enumerate() {
            for col_i in 0..GLYPH_W {
                if (bits & (1 << (4 - col_i))) != 0 {
                    fill_rect(pixels, cx + col_i * s, y + row * s, s, s, col);
                }
            }
        }
        cx = cx.saturating_add(advance);
    }
}

fn render_dashboard_pixels(pixels: &mut [u32], snap: &MzdStateShm, ui: &mut DashboardState) {
    const W: usize = DISPLAY_SHM_WIDTH as usize;
    const H: usize = DISPLAY_SHM_HEIGHT as usize;
    let night = snap.is_night_mode();
    let rev = snap.is_reverse();

    // Semantic palette per `docs/mazda-ux-invariants.md` §§4-5:
    // - Dark obsidian ground with >= 0.62 Night / >= 0.72 Day off-axis TN-LVDS text contrast.
    // - Sapphire for interactive/focus states; Red reserved strictly for faults & Reverse interlock.
    // - Muted volume bar uses Quiescent Neutral Slate (0x94A3B8), never red.
    let bg = if night { 0x03060A } else { 0x0C1320 };
    let bar = if night { 0x0D131F } else { 0x162236 };
    let card = if night { 0x0B101B } else { 0x131E30 };
    let track = 0x06090F;
    let border = if rev {
        0xDC2626
    } else if night {
        0x2B5C8F
    } else {
        0x3B82F6
    };
    let accent = if night { 0x7DD3FC } else { 0x4EA3FF };
    let fg = 0xF2F6FC;
    let muted = if night { 0xA3B4CC } else { 0xB8C7DC };

    pixels.fill(bg);
    fill_rect(pixels, 0, 0, W, 58, bar);
    fill_rect(pixels, 0, 58, W, 3, border);

    // Top status bar: all labels at 24 px (`scale = 3`, >= 22 px ISO 15008 floor).
    draw_text_clipped(pixels, 16, 17, 272, "HELLO-CMU RS", 3, fg);
    let secs = ui.started.elapsed().as_secs();
    let clock = format!("{:02}:{:02}", (secs / 60) % 100, secs % 60);
    draw_text_clipped(pixels, 286, 17, 400, &clock, 3, accent);

    let batt = format!("{:.1}V", f32::from(snap.battery_mv) / 1000.0);
    draw_text_clipped(pixels, 414, 17, 520, &batt, 3, fg);

    fill_rect(
        pixels,
        532,
        9,
        118,
        40,
        if night { 0x283552 } else { 0x1E4B7A },
    );
    let mode_lbl = if night { "NIGHT" } else { "DAY" };
    let mode_x = if night { 547 } else { 565 };
    draw_text_clipped(pixels, mode_x, 17, 646, mode_lbl, 3, fg);

    fill_rect(
        pixels,
        664,
        9,
        120,
        40,
        if rev { 0xDC2626 } else { 0x166534 },
    );
    draw_text_clipped(
        pixels,
        689,
        17,
        780,
        if rev { "REV!" } else { "SAFE" },
        3,
        fg,
    );

    // Left Card: FM / AM Tuner (x = 20..390, inner x = 36..374)
    fill_rect(pixels, 20, 74, 370, 304, card);
    draw_rect(pixels, 20, 74, 370, 304, border);
    draw_text_clipped(pixels, 36, 92, 374, "TUNER / RADIO", 3, muted);
    let freq_line = match ui.band {
        RadioBand::Fm => format!("{}.{} MHZ", ui.freq_khz / 1000, (ui.freq_khz % 1000) / 100),
        RadioBand::Am => format!("{} KHZ", ui.freq_khz),
    };
    // Hero frequency at 48 px (`scale = 6`, inside 44-58 px glanceable hero range).
    draw_text_clipped(pixels, 36, 136, 374, &freq_line, 6, fg);
    let band_line = if ui.station.is_empty() {
        match ui.band {
            RadioBand::Fm => "FM STEREO".to_string(),
            RadioBand::Am => "AM MONO".to_string(),
        }
    } else {
        format!(
            "{}  {}",
            match ui.band {
                RadioBand::Fm => "FM STEREO",
                RadioBand::Am => "AM MONO",
            },
            ui.station
        )
    };
    draw_text_clipped(pixels, 36, 204, 374, &band_line, 3, accent);

    let rev_status = if rev {
        "REVERSE: ACTIVE!"
    } else {
        "REVERSE: OFF"
    };
    draw_text_clipped(
        pixels,
        36,
        264,
        374,
        rev_status,
        3,
        if rev { 0xF87171 } else { 0x6EE7B7 },
    );
    let gear_str = match snap.gear {
        1 => "PARK",
        2 => "REVERSE",
        3 => "NEUTRAL",
        4 => "DRIVE",
        5 => "LOW",
        _ => "UNKNOWN",
    };
    let veh_line = format!("{gear_str} {:.1} KPH", snap.speed_kph());
    draw_text_clipped(pixels, 36, 314, 374, &veh_line, 3, muted);

    // Right Card: Audio Volume & Display Backlight (x = 410..780, inner x = 426..764)
    fill_rect(pixels, 410, 74, 370, 304, card);
    draw_rect(pixels, 410, 74, 370, 304, border);
    let is_muted = snap.has_flag(MzdFlags::MUTED);
    let vol_lbl = if is_muted {
        format!("VOL {:02}/{} MUTE", snap.volume, snap.max_volume)
    } else {
        format!("VOLUME {:02}/{}", snap.volume, snap.max_volume)
    };
    draw_text_clipped(pixels, 426, 92, 764, &vol_lbl, 3, fg);
    fill_rect(pixels, 426, 128, 338, 28, track);
    let vol_w = (usize::from(snap.volume) * 338) / usize::from(snap.max_volume.max(1));
    fill_rect(
        pixels,
        426,
        128,
        vol_w.min(338),
        28,
        if is_muted { MUTED_SLATE_XRGB } else { accent },
    );

    let bl_lbl = format!("BACKLIGHT {}%", snap.backlight_pct);
    draw_text_clipped(pixels, 426, 180, 764, &bl_lbl, 3, fg);
    fill_rect(pixels, 426, 216, 338, 28, track);
    let bl_w = (usize::from(snap.backlight_pct.min(100)) * 338) / 100;
    fill_rect(pixels, 426, 216, bl_w, 28, 0xF59E0B);

    let amp_lbl = if snap.has_flag(MzdFlags::BOSE_AMP) {
        "AMP: BOSE (0-63)"
    } else {
        "AMP: STD (0-100)"
    };
    draw_text_clipped(pixels, 426, 264, 764, amp_lbl, 3, muted);
    ui.frame_count = ui.frame_count.wrapping_add(1);
    let frame_lbl = format!("SEQ:{} FRM:#{}", snap.seq, ui.frame_count);
    draw_text_clipped(pixels, 426, 314, 764, &frame_lbl, 3, muted);

    // Bottom Input Status Banner (x = 20..780, y = 394..464, 24 px label)
    fill_rect(pixels, 20, 394, 760, 70, card);
    draw_rect(pixels, 20, 394, 760, 70, border);
    draw_text_clipped(pixels, 36, 417, 108, "IN:", 3, muted);
    draw_text_clipped(pixels, 108, 417, 764, &ui.last_input, 3, fg);

    if let Some((tx, ty)) = ui.last_touch {
        let cx = tx.clamp(8, (W - 9) as i16) as usize;
        let cy = ty.clamp(8, (H - 9) as i16) as usize;
        fill_rect(pixels, cx - 8, cy - 1, 17, 3, 0x7DD3FC);
        fill_rect(pixels, cx - 1, cy - 8, 3, 17, 0x7DD3FC);
    }
}

fn glyph_5x8(ch: u8) -> [u8; GLYPH_H] {
    match ch {
        b'A' => [0x0E, 0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x11, 0x1E],
        b'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x10, 0x11, 0x0E],
        b'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x11, 0x12, 0x1C],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10, 0x1F],
        b'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10, 0x10],
        b'G' => [0x0E, 0x11, 0x10, 0x10, 0x17, 0x11, 0x11, 0x0F],
        b'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11, 0x11],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        b'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11, 0x11],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        b'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11, 0x11],
        b'N' => [0x11, 0x19, 0x19, 0x15, 0x15, 0x13, 0x13, 0x11],
        b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'P' => [0x1E, 0x11, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'Q' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11, 0x11],
        b'S' => [0x0E, 0x11, 0x10, 0x0E, 0x01, 0x01, 0x11, 0x0E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'V' => [0x11, 0x11, 0x11, 0x11, 0x0A, 0x0A, 0x04, 0x04],
        b'W' => [0x11, 0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        b'X' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x0A, 0x11, 0x11],
        b'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'Z' => [0x1F, 0x01, 0x02, 0x04, 0x04, 0x08, 0x10, 0x1F],
        b'0' => [0x0E, 0x11, 0x13, 0x15, 0x15, 0x19, 0x11, 0x0E],
        b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        b'3' => [0x0E, 0x11, 0x01, 0x0E, 0x01, 0x01, 0x11, 0x0E],
        b'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02, 0x02],
        b'5' => [0x1F, 0x10, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        b'6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x0E],
        b'7' => [0x1F, 0x01, 0x02, 0x04, 0x04, 0x08, 0x08, 0x08],
        b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x11, 0x0E],
        b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x02, 0x0C],
        b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        b',' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        b':' => [0x00, 0x0C, 0x0C, 0x00, 0x00, 0x0C, 0x0C, 0x00],
        b'/' => [0x01, 0x01, 0x02, 0x04, 0x04, 0x08, 0x10, 0x10],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00, 0x00],
        b'+' => [0x00, 0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        b'%' => [0x19, 0x19, 0x02, 0x04, 0x04, 0x08, 0x13, 0x13],
        b'(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x08, 0x04, 0x02],
        b')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x02, 0x04, 0x08],
        b'!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04, 0x04],
        b'#' => [0x00, 0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00],
        b'<' => [0x00, 0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        b'>' => [0x00, 0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        b'=' => [0x00, 0x00, 0x1F, 0x00, 0x00, 0x1F, 0x00, 0x00],
        _ => [0x00; GLYPH_H],
    }
}

/// Send a HAL command (`want_ack = true`) and wait for the matching `Ack` within `timeout`,
/// logging any interleaved events (such as the initial connect burst).
fn send_cmd_checked(
    hal: &mut HalClient,
    next_id: &mut u32,
    cmd: HalCommand,
    timeout: Duration,
    ui: &mut DashboardState,
) -> Result<AckStatus, String> {
    let id = *next_id;
    *next_id = next_id.wrapping_add(1).max(1);
    hal.send_cmd(id, true, cmd)
        .map_err(|e| format!("send_cmd failed: {e}"))?;

    let deadline = Instant::now() + timeout;
    loop {
        while let Some(frame) = hal
            .try_recv()
            .map_err(|e| format!("hal recv failed: {e}"))?
        {
            match frame {
                HalFrame::Ack { id: ack_id, ack } if ack_id == id => return Ok(ack.status),
                HalFrame::Hello(h) => {
                    println!(
                        "[hello-cmu] hal hello: board={} {}x{} max_vol={}",
                        h.board_id, h.display[0], h.display[1], h.max_volume
                    );
                }
                HalFrame::Event(HalEvent::Tuner {
                    band,
                    freq_khz,
                    station,
                    ..
                }) => {
                    ui.band = band;
                    ui.freq_khz = freq_khz;
                    ui.station = station.unwrap_or_default();
                }
                HalFrame::Event(ev) => {
                    println!("[hello-cmu] hal event: {ev:?}");
                }
                _ => {}
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!("timed out waiting for HAL ack id={id}"));
        }
        let mut pfd = libc::pollfd {
            fd: hal.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rem_ms = (deadline - now).as_millis().min(100) as libc::c_int;
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(format!("poll failed: {}", io::Error::last_os_error()));
        }
    }
}

/// Handle a 16-byte binary input event from `/run/mzd/input.sock`.
fn handle_input(
    ev: &MzdInputEvent,
    reverse_active: bool,
    brightness: &mut u8,
    hal: &HalClient,
    next_id: &mut u32,
    ui: &mut DashboardState,
) {
    match InputKind::try_from(ev.kind) {
        Ok(InputKind::Rotary) => match RotaryId::try_from(ev.code) {
            Ok(RotaryId::Volume) => {
                // Fork A/C v1 invariant: skip volume adjustment if Layer 1 (`mzdd`) already
                // applied this hardware detent (`INPUT_FLAG_L1_CONSUMED`) to avoid double-stepping!
                if (ev.flags & INPUT_FLAG_L1_CONSUMED) == 0 {
                    let id = *next_id;
                    *next_id = next_id.wrapping_add(1).max(1);
                    let _ = hal.send_cmd(
                        id,
                        false,
                        HalCommand::AdjustVolume {
                            delta: i32::from(ev.x),
                        },
                    );
                }
                ui.last_input = format!("VOLUME DIAL {:+}", ev.x);
                println!("[hello-cmu] volume dial delta={:+}", ev.x);
            }
            Ok(RotaryId::Commander) => {
                if !reverse_active {
                    let next = (i32::from(*brightness) + i32::from(ev.x) * 5).clamp(10, 100) as u8;
                    if next != *brightness {
                        *brightness = next;
                        let id = *next_id;
                        *next_id = next_id.wrapping_add(1).max(1);
                        let _ =
                            hal.send_cmd(id, false, HalCommand::SetBrightness { percent: next });
                    }
                }
                ui.last_input = format!("COMMANDER {:+} -> BL {}%", ev.x, *brightness);
                println!(
                    "[hello-cmu] commander dial delta={:+} -> brightness={}%",
                    ev.x, *brightness
                );
            }
            Err(_) => {}
        },
        Ok(InputKind::Button) => {
            if let Ok(key) = CarKey::try_from(ev.code) {
                let pressed = ev.phase == InputPhase::Down as u8;
                if pressed {
                    ui.last_input = format!("BUTTON {key:?}").to_ascii_uppercase();
                }
                println!("[hello-cmu] button {key:?} pressed={pressed}");
            }
        }
        Ok(InputKind::Touch) => {
            ui.last_touch = Some((ev.x, ev.y));
            ui.last_input = format!("TOUCH ({}, {}) PHASE {}", ev.x, ev.y, ev.phase);
            println!(
                "[hello-cmu] touch slot={} phase={} ({}, {})",
                ev.code, ev.phase, ev.x, ev.y
            );
        }
        Err(_) => {}
    }
}

/// Run the Guest event loop. Returns after clean shutdown or when `max_input_events` are handled.
fn run_guest(run_dir: &Path, max_input_events: Option<usize>) -> Result<(), String> {
    run_guest_with_display(run_dir, SimFb::open_from_env(), max_input_events)
}

fn run_guest_with_display(
    run_dir: &Path,
    mut sim_fb: Option<SimFb>,
    max_input_events: Option<usize>,
) -> Result<(), String> {
    // 1. Open 64-byte state.shm for < 50 ns lock-free Reverse & vehicle polling.
    let shm = StateShmReader::open(&endpoint_path(run_dir, STATE_SHM_FILE))
        .map_err(|e| format!("open state.shm failed: {e}"))?;
    let snap = shm
        .try_read()
        .ok_or_else(|| "state.shm header invalid or uninitialized".to_string())?;
    let mut last_reverse = snap.is_reverse();
    let mut brightness = if snap.backlight_pct > 0 {
        snap.backlight_pct
    } else {
        70
    };
    println!(
        "[hello-cmu] state.shm seq={} reverse={} backlight={}% vol={}/{}",
        snap.seq, last_reverse, snap.backlight_pct, snap.volume, snap.max_volume
    );

    // 2. Connect to 16-byte binary input.sock and binary C-ABI + TLV hal.sock.
    let mut input = InputClient::connect(&endpoint_path(run_dir, INPUT_SOCK_FILE))
        .map_err(|e| format!("connect input.sock failed: {e}"))?;
    let mut hal = HalClient::connect(&endpoint_path(run_dir, HAL_SOCK_FILE))
        .map_err(|e| format!("connect hal.sock failed: {e}"))?;
    hal.set_nonblocking(true)
        .map_err(|e| format!("hal nonblocking failed: {e}"))?;

    // 3. Configure initial brightness/volume and announce GuestReady (`caps = 0`, fail-safe default;
    //    `mzdd` atomically writes `/run/mzd/healthy` and keeps `/run/mzd` read-only to Guests).
    let mut ui = DashboardState::default();
    let mut next_id: u32 = 1;
    let ack_timeout = Duration::from_secs(2);
    let _ = send_cmd_checked(
        &mut hal,
        &mut next_id,
        HalCommand::SetBrightness {
            percent: brightness,
        },
        ack_timeout,
        &mut ui,
    )?;
    let _ = send_cmd_checked(
        &mut hal,
        &mut next_id,
        HalCommand::SetVolume {
            level: snap.volume.min(snap.max_volume.max(1)),
            stream: Some(AudioStream::Media),
        },
        ack_timeout,
        &mut ui,
    )?;
    let ready_status = send_cmd_checked(
        &mut hal,
        &mut next_id,
        HalCommand::GuestReady { caps: 0 },
        ack_timeout,
        &mut ui,
    )?;
    if ready_status != AckStatus::Ok {
        return Err(format!("CmdGuestReady rejected: {ready_status:?}"));
    }
    println!("[hello-cmu] ready (CmdGuestReady acked; mzdd manages healthy)");

    if let Some(fb) = sim_fb.as_mut() {
        let cur = shm.try_read().unwrap_or(snap);
        fb.render_and_present(&cur, &mut ui);
    }

    // 4. Zero-spin event loop polling input.sock + hal.sock while checking state.shm (< 50 ns).
    let mut handled_inputs: usize = 0;
    let mut last_snap = snap;
    while !STOP.load(Ordering::SeqCst) {
        if let Some(live) = shm.try_read() {
            last_snap = live;
            let rev = live.is_reverse();
            if rev != last_reverse {
                last_reverse = rev;
                println!(
                    "[hello-cmu] FMVSS 111 Reverse transition: active={rev} drm_failover={}",
                    live.is_drm_failover()
                );
            }
        }

        loop {
            match input.try_recv() {
                Ok(Some(ev)) => {
                    handle_input(
                        &ev,
                        last_reverse,
                        &mut brightness,
                        &hal,
                        &mut next_id,
                        &mut ui,
                    );
                    handled_inputs += 1;
                    if let Some(fb) = sim_fb.as_mut() {
                        let cur = shm.try_read().unwrap_or(last_snap);
                        fb.render_and_present(&cur, &mut ui);
                    }
                    if let Some(limit) = max_input_events {
                        if handled_inputs >= limit {
                            return Ok(());
                        }
                    }
                }
                Ok(None) => break,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(e) => return Err(format!("input.sock read failed: {e}")),
            }
        }

        loop {
            match hal.try_recv() {
                Ok(Some(HalFrame::Event(HalEvent::ShutdownRequested {
                    reason,
                    deadline_ms,
                }))) => {
                    println!(
                        "[hello-cmu] shutdown requested ({reason:?}, budget={deadline_ms} ms) — flushing"
                    );
                    if let Some(fb) = sim_fb.as_mut() {
                        let cur = shm.try_read().unwrap_or(last_snap);
                        fb.render_and_present(&cur, &mut ui);
                    }
                    let id = next_id;
                    let _ = hal.send_cmd(id, true, HalCommand::PowerdownReady);
                    return Ok(());
                }
                Ok(Some(HalFrame::Event(HalEvent::YieldDrmMaster {
                    reason,
                    deadline_ms,
                }))) => {
                    println!(
                        "[hello-cmu] DRM yield requested ({reason:?}, budget={deadline_ms} ms)"
                    );
                    let id = next_id;
                    next_id = next_id.wrapping_add(1).max(1);
                    let _ = hal.send_cmd(id, false, HalCommand::DrmYielded);
                }
                Ok(Some(HalFrame::Event(HalEvent::Tuner {
                    band,
                    freq_khz,
                    station,
                    ..
                }))) => {
                    ui.band = band;
                    ui.freq_khz = freq_khz;
                    ui.station = station.unwrap_or_default();
                }
                Ok(Some(HalFrame::Event(ev))) => {
                    println!("[hello-cmu] hal event: {ev:?}");
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(());
                }
                Err(e) => return Err(format!("hal.sock decode failed: {e}")),
            }
        }

        if let Some(fb) = sim_fb.as_mut() {
            let cur = shm.try_read().unwrap_or(last_snap);
            fb.render_and_present(&cur, &mut ui);
        }

        let mut pfds = [
            libc::pollfd {
                fd: input.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: hal.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, 100) };
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(format!("poll failed: {}", io::Error::last_os_error()));
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    install_signals();
    let mut run_dir: Option<PathBuf> = None;
    let mut max_events: Option<usize> = None;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run-dir" => {
                if let Some(v) = args.get(i + 1) {
                    run_dir = Some(PathBuf::from(v));
                    i += 2;
                } else {
                    eprintln!("error: missing value for --run-dir");
                    return ExitCode::from(2);
                }
            }
            "--max-events" => {
                if let Some(v) = args.get(i + 1) {
                    match v.parse() {
                        Ok(n) => max_events = Some(n),
                        Err(_) => {
                            eprintln!("error: invalid --max-events: {v}");
                            return ExitCode::from(2);
                        }
                    }
                    i += 2;
                } else {
                    eprintln!("error: missing value for --max-events");
                    return ExitCode::from(2);
                }
            }
            "-h" | "--help" => {
                println!("Usage: hello-cmu [--run-dir <DIR>] [--max-events <N>]");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("error: unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let dir = run_dir.unwrap_or_else(runtime_dir);
    match run_guest(&dir, max_events) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_protocol::{
        HalAck, HalServer, InputServer, MzdFlags, ShutdownReason, StateShmWriter, StateSnapshot,
    };
    use std::process::Command;
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("hello-cmu-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rust_starter_e2e_against_mock_mzdd() {
        let dir = temp_dir("rust");
        let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
        let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);

        let initial = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
            backlight_pct: 60,
            volume: 18,
            max_volume: 63,
            ..StateSnapshot::default()
        };
        let mut shm_writer = StateShmWriter::create(&shm_path, &initial).unwrap();
        let mut inp_srv = InputServer::bind(&inp_path).unwrap();
        let hal_srv = HalServer::bind(&hal_path).unwrap();

        let srv_handle = thread::spawn(move || {
            while inp_srv.accept_ready() == 0 {
                thread::sleep(Duration::from_millis(2));
            }
            let mut hal_conn = loop {
                if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };

            let mut cmds = Vec::new();
            // Expect startup sequence: SetBrightness, SetVolume, GuestReady
            while cmds.len() < 3 {
                if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap()
                {
                    cmds.push(cmd);
                    if want_ack {
                        hal_conn
                            .send_ack(
                                id,
                                HalAck {
                                    status: AckStatus::Ok,
                                    detail: String::new(),
                                    persisted: false,
                                },
                            )
                            .unwrap();
                    }
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }

            // Flip Reverse in state.shm and broadcast rotary + button + touch events.
            let mut rev_snap = initial;
            rev_snap.flags |= MzdFlags::REVERSE_ACTIVE;
            shm_writer.publish(&rev_snap);
            inp_srv.broadcast(&MzdInputEvent::rotary(100, RotaryId::Volume, 2, 1));
            inp_srv.broadcast(&MzdInputEvent::touch(110, 0, InputPhase::Down, 400, 240, 2));

            // Receive Volume AdjustVolume command triggered by the rotary event.
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && cmds.len() < 4 {
                if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                    cmds.push(cmd);
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }

            // Request ACC-OFF shutdown and verify PowerdownReady reply.
            hal_conn
                .send_event(HalEvent::ShutdownRequested {
                    reason: ShutdownReason::AccOff,
                    deadline_ms: 250,
                })
                .unwrap();

            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && cmds.len() < 5 {
                if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                    cmds.push(cmd);
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            cmds
        });

        run_guest(&dir, None).expect("rust starter must exit cleanly on ShutdownRequested");
        let cmds = srv_handle.join().unwrap();

        assert_eq!(cmds[0], HalCommand::SetBrightness { percent: 60 });
        assert_eq!(
            cmds[1],
            HalCommand::SetVolume {
                level: 18,
                stream: Some(AudioStream::Media),
            }
        );
        assert_eq!(cmds[2], HalCommand::GuestReady { caps: 0 });
        assert_eq!(cmds[3], HalCommand::AdjustVolume { delta: 2 });
        assert_eq!(cmds[4], HalCommand::PowerdownReady);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rust_starter_renders_visual_dashboard_into_display_shm() {
        use mzd_protocol::{DisplayShmHost, DISPLAY_SHM_FILE};
        let dir = temp_dir("rust-disp");
        let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
        let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);

        let initial = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
            battery_mv: 12_800,
            backlight_pct: 75,
            volume: 24,
            max_volume: 63,
            ..StateSnapshot::default()
        };
        let _shm_writer = StateShmWriter::create(&shm_path, &initial).unwrap();
        let disp_host = DisplayShmHost::create(&disp_path).unwrap();
        let mut inp_srv = InputServer::bind(&inp_path).unwrap();
        let hal_srv = HalServer::bind(&hal_path).unwrap();

        let srv_handle = thread::spawn(move || {
            while inp_srv.accept_ready() == 0 {
                thread::sleep(Duration::from_millis(2));
            }
            let mut hal_conn = loop {
                if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };
            let mut acked = 0usize;
            while acked < 3 {
                if let Some(HalFrame::Command { id, want_ack, .. }) = hal_conn.try_recv().unwrap() {
                    if want_ack {
                        hal_conn
                            .send_ack(
                                id,
                                HalAck {
                                    status: AckStatus::Ok,
                                    detail: String::new(),
                                    persisted: false,
                                },
                            )
                            .unwrap();
                    }
                    acked += 1;
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            hal_conn
                .send_event(HalEvent::Tuner {
                    band: RadioBand::Fm,
                    freq_khz: 99_500,
                    station: Some("MZD".to_string()),
                    radio_text: None,
                    pty: None,
                    stereo: true,
                    signal: 90,
                    hd_subchannel: None,
                })
                .unwrap();
            inp_srv.broadcast(&MzdInputEvent::touch(50, 0, InputPhase::Down, 400, 240, 1));
            thread::sleep(Duration::from_millis(40));
            hal_conn
                .send_event(HalEvent::ShutdownRequested {
                    reason: ShutdownReason::AccOff,
                    deadline_ms: 250,
                })
                .unwrap();
        });

        run_guest_with_display(&dir, SimFb::open_path(&disp_path), None)
            .expect("hello-cmu must render dashboard and exit cleanly on ShutdownRequested");
        srv_handle.join().unwrap();

        let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        let seq = disp_host
            .read_latest_xrgb(&mut frame)
            .expect("hello-cmu must present at least one frame to $MZD_SIM_DISPLAY_SHM");
        assert!(seq >= 2);
        let unique: std::collections::HashSet<u32> = frame.iter().copied().collect();
        assert!(
            unique.len() >= 5,
            "Rust hello-cmu dashboard must render multi-color UI (got {} unique colors)",
            unique.len()
        );
        for ch in b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.,:/-+%()!#<>=" {
            assert_ne!(
                glyph_5x8(*ch),
                [0u8; GLYPH_H],
                "missing Rust hello-cmu 5x8 glyph for '{}'",
                *ch as char
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ux_invariants_iso15008_floor_and_muted_quiescent_slate() {
        // Even if called with scale=1, draw_text_clipped must clamp to >= 22 px height.
        let mut probe = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        draw_text_clipped(&mut probe, 10, 10, 200, "H", 1, 0xFFFFFF);
        let w = DISPLAY_SHM_WIDTH as usize;
        let h = DISPLAY_SHM_HEIGHT as usize;
        let mut min_y = h;
        let mut max_y = 0usize;
        for y in 0..h {
            if probe[y * w..(y + 1) * w].contains(&0xFFFFFF) {
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
        let rendered_h = max_y.saturating_sub(min_y) + 1;
        assert!(
            rendered_h >= ISO15008_MIN_TEXT_PX,
            "rendered glyph height {rendered_h} px < ISO 15008 floor {ISO15008_MIN_TEXT_PX} px"
        );

        // Muted volume bar MUST use Quiescent Neutral Slate (0x94A3B8), never red (0x9C3636).
        for night_flag in [0u32, MzdFlags::NIGHT_MODE] {
            let snap = MzdStateShm {
                flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::MUTED | night_flag,
                volume: 32,
                max_volume: 63,
                backlight_pct: 70,
                battery_mv: 12_800,
                ..MzdStateShm::default()
            };

            let mut ui = DashboardState::default();
            let mut fb = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
            render_dashboard_pixels(&mut fb, &snap, &mut ui);

            // Sample inside the muted volume bar fill (x = 426..590, y = 128..156).
            let bar_px = fb[140 * w + 450];
            assert_eq!(
                bar_px, MUTED_SLATE_XRGB,
                "muted volume bar must render Quiescent Neutral Slate (0x94A3B8), got 0x{bar_px:06X}"
            );
            assert!(
                !fb.contains(&0x9C3636),
                "legacy red muted color 0x9C3636 must never appear"
            );
        }
    }

    #[test]
    fn c11_starter_compiles_strict_and_passes_e2e_against_mock_mzdd() {
        let dir = temp_dir("c11");
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let include_dir = manifest_dir.join("../../include");
        let c_src = manifest_dir.join("c/hello_cmu.c");
        let bin_path = dir.join("hello_cmu_c");

        let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
        let compile = Command::new(&cc)
            .args([
                "-std=c11",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-Wpedantic",
                "-I",
                include_dir.to_str().unwrap(),
                c_src.to_str().unwrap(),
                "-o",
                bin_path.to_str().unwrap(),
            ])
            .output()
            .expect("failed to invoke C compiler");
        assert!(
            compile.status.success(),
            "C11 compile failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&compile.stdout),
            String::from_utf8_lossy(&compile.stderr)
        );

        use mzd_protocol::{DisplayShmHost, DISPLAY_SHM_FILE};
        let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
        let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);

        let initial = StateSnapshot {
            flags: MzdFlags::ACC_ON
                | MzdFlags::HAL_READY
                | MzdFlags::REVERSE_ACTIVE
                | MzdFlags::MUTED,
            backlight_pct: 70,
            volume: 22,
            max_volume: 63,
            ..StateSnapshot::default()
        };
        let _shm_writer = StateShmWriter::create(&shm_path, &initial).unwrap();
        let disp_host = DisplayShmHost::create(&disp_path).unwrap();
        let mut inp_srv = InputServer::bind(&inp_path).unwrap();
        let hal_srv = HalServer::bind(&hal_path).unwrap();

        let srv_handle = thread::spawn(move || {
            while inp_srv.accept_ready() == 0 {
                thread::sleep(Duration::from_millis(2));
            }
            let mut hal_conn = loop {
                if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };

            let mut cmds = Vec::new();
            while cmds.len() < 3 {
                if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap()
                {
                    cmds.push(cmd);
                    if want_ack {
                        hal_conn
                            .send_ack(
                                id,
                                HalAck {
                                    status: AckStatus::Ok,
                                    detail: String::new(),
                                    persisted: false,
                                },
                            )
                            .unwrap();
                    }
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }

            inp_srv.broadcast(&MzdInputEvent::rotary(200, RotaryId::Commander, 1, 1));
            inp_srv.broadcast(&MzdInputEvent::rotary(205, RotaryId::Volume, -1, 2));
            inp_srv.broadcast(&MzdInputEvent::button(210, CarKey::Home, true, 3));

            // Synchronize on the C11 Guest's AdjustVolume reply before sending ShutdownRequested.
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && cmds.len() < 4 {
                if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                    cmds.push(cmd);
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }

            hal_conn
                .send_event(HalEvent::ShutdownRequested {
                    reason: ShutdownReason::User,
                    deadline_ms: 250,
                })
                .unwrap();

            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && cmds.len() < 5 {
                if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                    cmds.push(cmd);
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            cmds
        });

        let run = Command::new(&bin_path)
            .env("MZD_RUN_DIR", &dir)
            .env(mzd_protocol::ENV_SIM_DISPLAY_SHM, &disp_path)
            .output()
            .expect("failed to execute compiled hello_cmu_c binary");
        let cmds = srv_handle.join().unwrap();

        let stdout = String::from_utf8_lossy(&run.stdout);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(
            run.status.success(),
            "hello_cmu_c failed ({:?}):\nstdout: {stdout}\nstderr: {stderr}",
            run.status
        );
        assert!(stdout.contains("reverse=1"), "stdout:\n{stdout}");
        assert!(stdout.contains("commander"), "stdout:\n{stdout}");
        assert_eq!(cmds[0], HalCommand::SetBrightness { percent: 70 });
        assert_eq!(
            cmds[1],
            HalCommand::SetVolume {
                level: 22,
                stream: Some(AudioStream::Media),
            }
        );
        assert_eq!(cmds[2], HalCommand::GuestReady { caps: 0 });
        assert_eq!(cmds[3], HalCommand::AdjustVolume { delta: -1 });
        assert_eq!(cmds[4], HalCommand::PowerdownReady);

        // Verify C11 muted volume bar uses Quiescent Neutral Slate (0x94A3B8), never red.
        let mut c_frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        let c_seq = disp_host
            .read_latest_xrgb(&mut c_frame)
            .expect("hello_cmu_c must present at least one frame to $MZD_SIM_DISPLAY_SHM");
        assert!(c_seq >= 1);
        let c_bar_px = c_frame[140 * DISPLAY_SHM_WIDTH as usize + 450];
        assert_eq!(
            c_bar_px, MUTED_SLATE_XRGB,
            "C11 muted volume bar must render Quiescent Neutral Slate (0x94A3B8), got 0x{c_bar_px:06X}"
        );
        assert!(
            !c_frame.contains(&0x9C3636),
            "C11 template must never render legacy red muted color 0x9C3636"
        );

        // Regression [P1-1]: 0-byte state.shm and symlink state.shm must exit cleanly (code 1), never SIGBUS.
        let bad_dir = temp_dir("c11-bad-shm");
        std::fs::File::create(endpoint_path(&bad_dir, STATE_SHM_FILE)).unwrap();
        let bad_run = Command::new(&bin_path)
            .env("MZD_RUN_DIR", &bad_dir)
            .output()
            .expect("failed to execute hello_cmu_c against 0-byte state.shm");
        assert_eq!(
            bad_run.status.code(),
            Some(1),
            "0-byte state.shm must exit(1) without SIGBUS: status={:?} stderr={}",
            bad_run.status,
            String::from_utf8_lossy(&bad_run.stderr)
        );
        let _ = std::fs::remove_dir_all(&bad_dir);

        let sym_dir = temp_dir("c11-sym-shm");
        std::os::unix::fs::symlink(
            endpoint_path(&dir, STATE_SHM_FILE),
            endpoint_path(&sym_dir, STATE_SHM_FILE),
        )
        .unwrap();
        let sym_run = Command::new(&bin_path)
            .env("MZD_RUN_DIR", &sym_dir)
            .output()
            .expect("failed to execute hello_cmu_c against symlink state.shm");
        assert_eq!(
            sym_run.status.code(),
            Some(1),
            "symlink state.shm must be rejected via O_NOFOLLOW: status={:?}",
            sym_run.status
        );
        let _ = std::fs::remove_dir_all(&sym_dir);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
