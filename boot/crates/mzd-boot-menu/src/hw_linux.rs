// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-libc Linux DRM dumb-buffer scanout, write-only 37-byte LVDS cold-wake, Renesas VIP
//! SPI Commander-only listener + `DO_WDI` kicker, live `/dev/sd*` USB bundle scanner, and
//! hosted `--stdin-keys --no-hw-io` runner for `mzd-boot` (Phase 2).
//!
//! Safety invariants:
//! - Zero external crate dependencies (zero `libc` crate, zero `serde`, zero Mesa/EGL/libdrm).
//! - Zero touchscreen RX (`LVDS_TOUCH_POLL_CMD` never sent; `/dev/ttymxc0` opened strictly
//!   `O_WRONLY` ONLY in standalone early-boot mode).
//! - Zero hardcoded `/dev/dri/card0` (dynamically discovers `imx-drm` LVDS KMS node).
//! - Uses `mmap64(..., offset as i64)` so 32-bit ARMv7 DRM GEM offsets never truncate.
//! - Strictly permits ONLY `/dev/spidev1.0` (never `spidev0.*`).
//! - Live USB scan ONLY inspects removable `/sys/block/sd*` partitions (never `mmcblk*`/`ffx*`).

use crate::render::{render_menu, Canvas};
#[cfg(target_os = "linux")]
use crate::render::{SCREEN_H, SCREEN_W};
#[cfg(target_os = "linux")]
use crate::state::BenchStdinDecoder;
#[cfg(target_os = "linux")]
use crate::state::ScratchIssue;
use crate::state::{
    parse_stdin_key_byte, DefaultOsChoice, InitialScreen, MenuAction, MenuInput, MenuState,
    ScratchMedia, UsbBundleInfo,
};
use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Periodic CPU wakeup interval (ms) for [`run_with_rcu_kicker`] / [`umount2_rcu_safe`].
///
/// Stock Mazda `74.00.324A` Linux `3.0.35` (`CONFIG_NO_HZ` + `CONFIG_TREE_RCU` + i.MX6Q WAIT-mode
/// errata) stalls indefinitely inside `sys_umount -> release_mounts -> synchronize_rcu()` (~19.8 s
/// until Renesas VIP watchdog hard-resets the CMU!) whenever Stage 2 PID 1 calls `umount2()`
/// single-threaded with zero runnable threads waking a CPU. A lightweight 20 ms timer wakeup forces
/// RCU grace-period completion in `<= 20-40 ms` while `Condvar::notify_all()` joins in `< 0.1 ms`
/// the instant `umount2()` returns.
pub const UMOUNT_RCU_KICK_INTERVAL_MS: u64 = 20;

/// Linux `umount2(2)` detach flag (`MNT_DETACH = 2`).
pub const MNT_DETACH: i32 = 2;

fn run_with_rcu_kicker_with_interval<T, F>(
    interval: Duration,
    on_tick: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    f: F,
) -> T
where
    F: FnOnce() -> T,
{
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Condvar, Mutex};

    struct RcuKickerGuard {
        state: Arc<(Mutex<bool>, Condvar)>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for RcuKickerGuard {
        fn drop(&mut self) {
            let (lock, cv) = &*self.state;
            {
                let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
                *done = true;
            }
            cv.notify_all();
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let worker_state = Arc::clone(&state);
    let handle = match std::thread::Builder::new()
        .name("mzd-rcu-kick".to_string())
        .spawn(move || {
            let (lock, cv) = &*worker_state;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*done {
                let (next, _) = cv
                    .wait_timeout(done, interval)
                    .unwrap_or_else(|e| e.into_inner());
                done = next;
                if let Some(ref ticks) = on_tick {
                    ticks.fetch_add(1, Ordering::Relaxed);
                }
            }
        }) {
        Ok(h) => Some(h),
        Err(e) => {
            eprintln!(
                "MZD_BOOT_UMOUNT_RCU_WARN: failed to spawn mzd-rcu-kick thread ({e}); running umount2 directly"
            );
            None
        }
    };
    let _guard = RcuKickerGuard { state, handle };
    f()
}

/// Execute `f` while a lightweight `20 ms` timer-wakeup thread keeps Linux `3.0.35`'s `CONFIG_NO_HZ`
/// `CONFIG_TREE_RCU` grace periods progressing. Unconditionally stops and joins the kicker thread
/// (even on panic) via RAII before returning.
pub fn run_with_rcu_kicker<T, F: FnOnce() -> T>(f: F) -> T {
    run_with_rcu_kicker_with_interval(Duration::from_millis(UMOUNT_RCU_KICK_INTERVAL_MS), None, f)
}

/// Maximum OS-sourced first-time install tips loaded from `boot/install-tips.txt`.
pub const MAX_INSTALL_TIPS: usize = 8;
/// Maximum byte length of each printable-ASCII OS-sourced install tip (`INTER_REG_22` 736 px cap).
pub const MAX_INSTALL_TIP_BYTES: usize = 72;
/// Maximum byte length of `install-tips.txt` (bounded read cap).
pub const MAX_INSTALL_TIPS_FILE_BYTES: u64 = 4096;

/// Load optional OS-sourced first-time install tips from `<bundle_dir>/boot/install-tips.txt` (or
/// fallback `<bundle_dir>/install-tips.txt`). Strictly rejects symlinks / non-regular files,
/// enforces a 4 KiB bounded read, trims each line, skips blank lines, rejects non-printable-ASCII
/// lines loudly, and caps at 8 lines × 72 bytes. Returns an empty `Vec` when omitted.
pub fn load_optional_install_tips(bundle_dir: &Path) -> Vec<String> {
    use std::io::Read;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    for rel in ["boot/install-tips.txt", "install-tips.txt"] {
        // Also reject symlinked intermediate `boot` directory!
        if rel.contains('/') {
            let boot_dir = bundle_dir.join("boot");
            match std::fs::symlink_metadata(&boot_dir) {
                Ok(m) if m.file_type().is_symlink() || !m.file_type().is_dir() => {
                    eprintln!(
                        "MZD_BOOT_INSTALL_TIPS_WARN: refusing symlink/non-dir {}",
                        boot_dir.display()
                    );
                    return Vec::new();
                }
                Err(_) => continue,
                Ok(_) => {}
            }
        }
        let path = bundle_dir.join(rel);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                eprintln!("MZD_BOOT_INSTALL_TIPS_WARN: lstat {}: {e}", path.display());
                return Vec::new();
            }
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            eprintln!(
                "MZD_BOOT_INSTALL_TIPS_WARN: refusing symlink/non-regular {}",
                path.display()
            );
            return Vec::new();
        }
        if meta.len() > MAX_INSTALL_TIPS_FILE_BYTES {
            eprintln!(
                "MZD_BOOT_INSTALL_TIPS_WARN: {} exceeds {} bytes ({} bytes); ignoring",
                path.display(),
                MAX_INSTALL_TIPS_FILE_BYTES,
                meta.len()
            );
            return Vec::new();
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(target_os = "linux")]
        {
            #[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
            const OPEN_NOFOLLOW: i32 = 0o100000;
            #[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
            const OPEN_NOFOLLOW: i32 = 0o400000;
            const OPEN_CLOEXEC: i32 = 0o2000000;
            opts.custom_flags(OPEN_NOFOLLOW | OPEN_CLOEXEC);
        }
        #[cfg(target_os = "macos")]
        {
            const OPEN_NOFOLLOW: i32 = 0x0100;
            const OPEN_CLOEXEC: i32 = 0x0100_0000;
            opts.custom_flags(OPEN_NOFOLLOW | OPEN_CLOEXEC);
        }
        let file = match opts.open(&path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("MZD_BOOT_INSTALL_TIPS_WARN: open {}: {e}", path.display());
                return Vec::new();
            }
        };
        if !file.metadata().is_ok_and(|m| m.file_type().is_file()) {
            eprintln!(
                "MZD_BOOT_INSTALL_TIPS_WARN: {} is not a regular file after open; ignoring",
                path.display()
            );
            return Vec::new();
        }
        let mut raw = Vec::new();
        if let Err(e) = file
            .take(MAX_INSTALL_TIPS_FILE_BYTES + 1)
            .read_to_end(&mut raw)
        {
            eprintln!("MZD_BOOT_INSTALL_TIPS_WARN: read {}: {e}", path.display());
            return Vec::new();
        }
        if (raw.len() as u64) > MAX_INSTALL_TIPS_FILE_BYTES {
            eprintln!(
                "MZD_BOOT_INSTALL_TIPS_WARN: {} grew past {} bytes during read; ignoring",
                path.display(),
                MAX_INSTALL_TIPS_FILE_BYTES
            );
            return Vec::new();
        }
        let text = match std::str::from_utf8(&raw) {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "MZD_BOOT_INSTALL_TIPS_WARN: {} invalid UTF-8: {e}",
                    path.display()
                );
                return Vec::new();
            }
        };
        let mut tips = Vec::new();
        for (idx, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if tips.len() >= MAX_INSTALL_TIPS {
                eprintln!(
                    "MZD_BOOT_INSTALL_TIPS_WARN: {} has > {} tips; truncating",
                    path.display(),
                    MAX_INSTALL_TIPS
                );
                break;
            }
            if trimmed.len() > MAX_INSTALL_TIP_BYTES
                || !trimmed.bytes().all(|b| (0x20..=0x7e).contains(&b))
            {
                eprintln!(
                    "MZD_BOOT_INSTALL_TIPS_WARN: {}:{} invalid printable-ASCII/length tip; skipping",
                    path.display(),
                    idx + 1
                );
                continue;
            }
            tips.push(trimmed.to_string());
        }
        return tips;
    }
    Vec::new()
}

#[cfg(target_os = "linux")]
fn is_media_absent_open_errno(errno: Option<i32>) -> bool {
    // Linux asm-generic errno values (identical on ARM32/AArch64/x86_64):
    // ENOENT=2, ENXIO=6, ENODEV=19, ENOMEDIUM=123
    matches!(errno, Some(2 | 6 | 19 | 123))
}

#[cfg(target_os = "linux")]
fn probe_linux_removable_disk_media_absent(disk_sysfs: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;

    if disk_sysfs.parent() != Some(Path::new("/sys/block")) {
        return false;
    }
    let Some(disk) = disk_sysfs.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !disk.starts_with("sd")
        || disk.len() < 3
        || disk.len() > 4
        || !disk[2..].bytes().all(|b| b.is_ascii_lowercase())
    {
        return false;
    }
    if std::fs::read_to_string(disk_sysfs.join("removable"))
        .map(|s| s.trim() != "1")
        .unwrap_or(true)
    {
        return false;
    }
    let dev_path = PathBuf::from(format!("/dev/{disk}"));
    match ensure_dev_node_from_sysfs(&dev_path, &disk_sysfs.join("dev"), SysfsDevKind::Block) {
        Ok(false) => return true,
        Err(_) => return false,
        Ok(true) => {}
    }
    // Open O_RDONLY without O_NONBLOCK so Linux 3.0.35 `sd_open()` runs `check_disk_change()` ->
    // SCSI `TEST UNIT READY` -> `-ENOMEDIUM` (and updates `/sys/block/<disk>/size` to `0`) even
    // when `events_dfl_poll_msecs == 0` and no `udevd` runs in Stage 2 PID-1.
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true)
        .custom_flags(linux_hw::O_NOFOLLOW | linux_hw::O_CLOEXEC);
    match opts.open(&dev_path) {
        Ok(_) => false,
        Err(e) => is_media_absent_open_errno(e.raw_os_error()),
    }
}

/// True when a removable block device's sysfs directory no longer exists (USB stick unplugged),
/// its `/sys/block/<disk>/size` reads `0` (SD card ejected from Mazda Connect's permanently
/// attached internal `Generic Ultra HS-COMBO` USB card reader, where `/sys/block/sda` stays
/// present forever), or a live Linux `O_RDONLY` open on `/dev/<disk>` reports `-ENOMEDIUM` /
/// `-ENXIO` / `-ENODEV` (forcing `sd_open() -> check_disk_change()` under Stock `3.0.35` PID-1
/// where `events_dfl_poll_msecs == 0` and no `udevd` is running).
pub fn is_removable_disk_sysfs_absent_or_empty(disk_sysfs: &Path) -> bool {
    if !disk_sysfs.exists() {
        return true;
    }
    match std::fs::read_to_string(disk_sysfs.join("size")) {
        Ok(s) if s.trim().parse::<u64>().ok() == Some(0) => return true,
        // If `size` vanished mid-hotplug unplug, treat as removed!
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
        Ok(_) => {}
    }
    #[cfg(target_os = "linux")]
    {
        probe_linux_removable_disk_media_absent(disk_sysfs)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Testable sysfs root variant of [`is_removable_disk_absent_or_empty`].
pub fn is_removable_disk_absent_or_empty_at(sys_block_root: &Path, disk: &str) -> bool {
    is_removable_disk_sysfs_absent_or_empty(&sys_block_root.join(disk))
}

/// True when `/sys/block/<disk>` is absent (USB stick pulled) OR `/sys/block/<disk>/size` is `0`
/// (SD card ejected from a permanent USB card reader such as Mazda's `Generic Ultra HS-COMBO`).
pub fn is_removable_disk_absent_or_empty(disk: &str) -> bool {
    is_removable_disk_absent_or_empty_at(Path::new("/sys/block"), disk)
}

/// Stock `3.0.35`-safe `umount2(2)` wrapper — the **ONLY** permitted `umount2` call site across
/// `mzd-boot-menu` and `mzd-option-a2-ffx00` (compile-time enforced by keeping `extern "C" fn
/// umount2` strictly function-local here!).
///
/// Captures `std::io::Error::last_os_error()` strictly inside the syscall closure before stopping
/// and joining the `mzd-rcu-kick` thread so exact `errno` is always preserved.
#[cfg(target_os = "linux")]
pub fn umount2_rcu_safe(path: &Path, flags: i32) -> std::io::Result<()> {
    use std::ffi::{c_char, c_int, CString};
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn umount2(target: *const c_char, flags: c_int) -> c_int;
    }

    let cpath = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("umount2 path contains interior NUL: {}", path.display()),
        )
    })?;
    run_with_rcu_kicker(|| {
        // SAFETY: `cpath` is a valid NUL-terminated path for the duration of the syscall.
        let rc = unsafe { umount2(cpath.as_ptr(), flags as c_int) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    })
}

/// Frozen exit codes for `mzd-boot usb-prompt` (synced 1:1 with `mzdd` Phase 3).
pub const EXIT_DISMISS: u8 = 0;
pub const EXIT_ERROR: u8 = 1;
pub const EXIT_TRY_USB: u8 = 10;
pub const EXIT_INSTALL_USB: u8 = 11;
pub const EXIT_PREEMPTED: u8 = 12;
pub const EXIT_DEFERRED_ON_REVERSE: u8 = 13;

/// Strictly permitted Renesas VIP MCU SPI bus (`ecspi2 @ 0x0200c000`).
pub const VIP_SPI_DEV: &str = "/dev/spidev1.0";
pub const VIP_SPI_SPEED_HZ: u32 = 4_000_000;
pub const VIP_SPI_MODE: u8 = 3;
pub const VIP_FRAME_LEN: usize = 20;
pub const VIP_IRQ_GPIO: u32 = 42;
/// Ordered `/sys/class/gpio/<name>` aliases for `VIP_IRQ_GPIO` (`gpio42`).
pub const VIP_IRQ_ALIASES: [&str; 3] = ["VIP Interrupt", "SPI Interrupt", "gpio42"];
pub const REVERSE_GPIO: u32 = 43;
/// External hardware watchdog kick GPIO (`GPIO3_IO20`, `DO_WDI`: `1 -> 300 us -> 0`).
pub const HW_WDI_GPIO: u32 = 84;
/// Ordered `/sys/class/gpio/<name>` aliases for `HW_WDI_GPIO` (`gpio84`).
pub const HW_WDI_ALIASES: [&str; 2] = ["Watchdog Interrupt", "gpio84"];
/// External hardware watchdog disable GPIO (`GPIO3_IO23`, `DO_WDI_DISABLE`: `1 = disabled`).
pub const HW_WDI_DISABLE_GPIO: u32 = 87;
/// Ordered `/sys/class/gpio/<name>` aliases for `HW_WDI_DISABLE_GPIO` (`gpio87`).
pub const HW_WDI_DISABLE_ALIASES: [&str; 2] = ["Watchdog Disable", "gpio87"];
/// Stock `3.0.35` USB Host1 hub VBUS enable GPIO (`GPIO3_IO31`, active-HIGH).
pub const USB_HOST1_PWR_GPIO: u32 = 95;
/// Ordered `/sys/class/gpio/<name>` aliases for `USB_HOST1_PWR_GPIO` (`gpio95`).
pub const USB_HOST1_PWR_ALIASES: [&str; 2] = ["DO_HOST1_PWR", "gpio95"];
/// Stock `3.0.35` USB OTG hub VBUS enable GPIO (`GPIO4_IO15`, active-HIGH).
pub const USB_OTG_PWR_GPIO: u32 = 111;
/// Ordered `/sys/class/gpio/<name>` aliases for `USB_OTG_PWR_GPIO` (`gpio111`).
pub const USB_OTG_PWR_ALIASES: [&str; 2] = ["DO_OTG_PWR", "gpio111"];

/// Verified Renesas VIP SPI control frames & MsgIDs.
pub const VIP_FRAME_IDLE: [u8; VIP_FRAME_LEN] = [0u8; VIP_FRAME_LEN];
pub const VIP_FRAME_ACK: [u8; VIP_FRAME_LEN] = [
    0xc1, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
pub const VIP_FRAME_NACK: [u8; VIP_FRAME_LEN] = [
    0xc2, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

pub const VIP_MSG_SYS_HELLO: u16 = 0x0002;
pub const VIP_MSG_HB_RESP: u16 = 0x0030;
pub const VIP_MSG_HB_REQ: u16 = 0x0031;
pub const VIP_MSG_POWER_HOLD: u16 = 0x0043;
pub const VIP_MSG_MAP_NORMAL_MODE: u16 = 0x0050;
pub const VIP_MSG_MAP_POWERDOWN_READY: u16 = 0x0051;
pub const VIP_MSG_CAN_DAY_MODE: u16 = 0x00e0;
pub const VIP_MSG_HEC_ILLUMINATION_STATUS: u16 = 0x0118;
pub const VIP_MSG_SPI_COMM_READY: u16 = 0x0160;
/// Renesas VIP 12 V battery ADC channel request/response (verified on DPS-150 Mazda Gen-1 silicon).
pub const VIP_MSG_ATOD_REQUEST_1: u16 = 0x0080;
pub const VIP_MSG_ATOD_RESPONSE_1: u16 = 0x0081;
pub const VIP_ATOD_BATTERY_CHANNEL: u8 = 0x03;
/// Verified Stock `74.00.324A` Mazda Gen-1 physical `★` Favorites button (`SW3Button5` = `KEY_T`).
pub const VIP_MSG_FAVORITES_BTN: u16 = 0x00a9;
/// Legacy `KEY_F3` switch ID accepted alongside `0x00a9` for backwards compatibility.
pub const VIP_MSG_FAVORITES_BTN_LEGACY: u16 = 0x00b6;

/// Safe inter-frame pacing delay (ms) between consecutive blind VIP SPI frames when `VIP_IRQ`
/// (`gpio42`) is unexported (e.g., Stock `3.0.35` Stage 2), preventing 50 us back-to-back SPI
/// bursts from outrunning Renesas VIP MCU DMA re-arm after `VIP_FRAME_ACK`.
pub const VIP_BLIND_POLL_INTER_FRAME_DELAY_MS: u64 = 2;

/// Maximum consecutive VIP SPI frames drained per `pump_vip_burst()` call under live-car CAN load
/// (23+ full stop-and-wait Data+ACK pairs in one burst, keeping `DO_WDI` well inside its 350 ms
/// cadence while draining ~20+ queued vehicle CAN frames + Commander events without stalling).
pub const VIP_PUMP_MAX_BURST: usize = 48;

/// Idle sleep interval (ms) between menu iterations when VIP SPI is idle and no UI redraw ran
/// (cut from 16 ms -> 4 ms for `< 8 ms` Commander responsiveness when idle).
pub const VIP_MENU_IDLE_SLEEP_MS: u64 = 4;

/// Return the inter-frame pacing delay between consecutive frames in a single `pump_vip` burst:
/// `None` when hardware `VIP_IRQ` paces transfers, `Some(2 ms)` under blind polling.
pub const fn vip_blind_poll_inter_frame_delay(vip_irq_asserted: bool) -> Option<Duration> {
    if vip_irq_asserted {
        None
    } else {
        Some(Duration::from_millis(VIP_BLIND_POLL_INTER_FRAME_DELAY_MS))
    }
}

/// Safe cold-wake LVDS brightness (~45%): readable in sun, never blinding at night before `0x0118`.
pub const LVDS_BRIGHTNESS_WAKE_SAFE: u16 = 4500;
/// Daytime LVDS brightness (~80%).
pub const LVDS_BRIGHTNESS_DAY: u16 = 8000;
/// Nighttime LVDS brightness floor (~18%) and ceiling (~30%) scaled by HEC dimmer `payload[4]`.
pub const LVDS_BRIGHTNESS_NIGHT_MIN: u16 = 1800;
pub const LVDS_BRIGHTNESS_NIGHT_MAX: u16 = 3000;
/// MAX9259 GMSL pixel-clock lock settle delay after `DRM_IOCTL_MODE_SETCRTC` or `LVDS Powerdown`
/// (`gpio148`) HIGH release before Pass 1 of the write-only LVDS HDCP-off / wake sequence
/// (silicon-proven `100 ms` settle eliminates warm-kexec RGB HDCP confetti snow).
pub const LVDS_GMSL_SETTLE_MS: u64 = 100;
/// Delay after initial `DRM_IOCTL_MODE_SETCRTC` for the single idempotent Pass 2 write-only LVDS
/// HDCP-off / wake sequence inside `run_standalone_menu_linux` (matches `mzdd`'s 150 ms post-DRM
/// wake window while keeping VIP SPI / `DO_WDI` heartbeats active in between).
pub const LVDS_WAKE_RETRY_DELAY_MS: u64 = 150;
/// MAX9259 LVDS serializer power-down release GPIO (`GPIO5_IO20`, active-HIGH).
pub const LVDS_PWRDWN_GPIO: u32 = 148;
/// Ordered `/sys/class/gpio/<name>` candidate directories for `LVDS_PWRDWN_GPIO` (`gpio148`).
///
/// Stock `3.0.35` `gpiolib` creates `/sys/class/gpio/LVDS Powerdown/` (with a space — verified
/// from `/jci/lvds/lvds_service` `lvds_RestartSerializer` and live Mazda3 silicon) ONLY AFTER
/// `"148\n"` is written to `/sys/class/gpio/export`. Linux `7.x` DT / generic kernels may expose
/// `DO_LVDS_PWRDWN` or numeric `gpio148`.
pub const LVDS_PWRDWN_ALIASES: [&str; 3] = ["LVDS Powerdown", "DO_LVDS_PWRDWN", "gpio148"];

/// Find an already-exported sysfs GPIO directory under `sys_gpio_root`, checking each named
/// alias in order and falling back to numeric `gpio{gpio}`.
pub fn find_exported_sysfs_gpio_dir(
    sys_gpio_root: &Path,
    aliases: &[&str],
    gpio: u32,
) -> Option<PathBuf> {
    for alias in aliases {
        if alias.is_empty() {
            continue;
        }
        let dir = sys_gpio_root.join(alias);
        if dir.join("value").exists() {
            return Some(dir);
        }
    }
    let numeric = sys_gpio_root.join(format!("gpio{gpio}"));
    if numeric.join("value").exists() {
        return Some(numeric);
    }
    None
}

fn write_existing_sysfs_attr(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?;
    f.write_all(data)
}

/// Export (if needed) and drive a sysfs GPIO output under `sys_gpio_root`, re-resolving ALL
/// candidate `aliases` (plus numeric `gpio{gpio}`) **after** writing `{gpio}\n` to `export`.
///
/// Re-resolving aliases post-export is mandatory on Stock Mazda `3.0.35`, where writing `148` to
/// `/sys/class/gpio/export` synchronously creates `/sys/class/gpio/LVDS Powerdown/` (with a space)
/// rather than `/sys/class/gpio/gpio148/`.
///
/// `on_after_export` is invoked immediately after a successful `export` write (no-op in
/// production; test hook in unit tests to simulate `gpiolib` creating the exported directory).
pub fn set_sysfs_gpio_output_at<F>(
    sys_gpio_root: &Path,
    gpio: u32,
    aliases: &[&str],
    high: bool,
    on_after_export: F,
) -> Result<PathBuf, String>
where
    F: FnOnce(),
{
    let dir = match find_exported_sysfs_gpio_dir(sys_gpio_root, aliases, gpio) {
        Some(existing) => existing,
        None => {
            let export_path = sys_gpio_root.join("export");
            let payload = format!("{gpio}\n");
            let export_err = write_existing_sysfs_attr(&export_path, payload.as_bytes()).err();
            if export_err.is_none() {
                on_after_export();
            }
            match find_exported_sysfs_gpio_dir(sys_gpio_root, aliases, gpio) {
                Some(created) => created,
                None => {
                    let exp_detail = match export_err {
                        Some(e) => format!("export write failed: {e}"),
                        None => "export succeeded but no matching GPIO dir appeared".to_string(),
                    };
                    return Err(format!(
                        "sysfs gpio {gpio} not found under {} (checked {:?} + gpio{gpio}; {exp_detail})",
                        sys_gpio_root.display(),
                        aliases,
                    ));
                }
            }
        }
    };

    let dir_path = dir.join("direction");
    let val_path = dir.join("value");
    let dir_bytes: &[u8] = if high { b"high\n" } else { b"low\n" };
    let val_bytes: &[u8] = if high { b"1\n" } else { b"0\n" };

    match write_existing_sysfs_attr(&dir_path, dir_bytes) {
        Ok(()) => {
            // Confirm/update `value` as well (idempotent on Linux gpiolib once direction is
            // output, and keeps fake-sysfs tests consistent across both attributes).
            write_existing_sysfs_attr(&val_path, val_bytes).map_err(|val_err| {
                format!(
                    "sysfs gpio {gpio} ({}) value write failed after direction set: {val_err}",
                    dir.display()
                )
            })?;
            Ok(dir)
        }
        Err(dir_err) => {
            // Fallback for kernels rejecting "high"/"low" shorthand or pre-exported board GPIOs
            // with `direction_may_change=0` (where `direction` is absent/unwritable while `value`
            // is directly writable).
            let _ = write_existing_sysfs_attr(&dir_path, b"out\n");
            write_existing_sysfs_attr(&val_path, val_bytes).map_err(|val_err| {
                format!(
                    "sysfs gpio {gpio} ({}) write failed (direction: {dir_err}; value: {val_err})",
                    dir.display()
                )
            })?;
            Ok(dir)
        }
    }
}

/// Export (if needed) and drive a sysfs GPIO output under `/sys/class/gpio` using the shared
/// post-export alias resolver.
pub fn set_sysfs_gpio_output(gpio: u32, aliases: &[&str], high: bool) -> Result<PathBuf, String> {
    set_sysfs_gpio_output_at(Path::new("/sys/class/gpio"), gpio, aliases, high, || {})
}

/// Drive the MAX9259 LVDS serializer `PWDNB` GPIO (`GPIO5_IO20`, `gpio148`) LOW (`false`) or
/// HIGH (`true`) using the shared `/sys/class/gpio` alias resolver (`LVDS Powerdown`,
/// `DO_LVDS_PWRDWN`, `gpio148`).
pub fn set_lvds_pwrdwn_gpio(high: bool) -> Result<PathBuf, String> {
    set_sysfs_gpio_output(LVDS_PWRDWN_GPIO, &LVDS_PWRDWN_ALIASES, high)
}

/// Pulse the external hardware watchdog kick GPIO (`HW_WDI_GPIO` = `gpio84` /
/// `"Watchdog Interrupt"`): `1 -> 300 us -> 0` under `sys_gpio_root`.
pub fn kick_hw_wdi_at(sys_gpio_root: &Path) -> Result<PathBuf, String> {
    let dir = set_sysfs_gpio_output_at(sys_gpio_root, HW_WDI_GPIO, &HW_WDI_ALIASES, true, || {})?;
    std::thread::sleep(Duration::from_micros(300));
    write_existing_sysfs_attr(&dir.join("value"), b"0\n").map_err(|e| {
        format!(
            "sysfs gpio {HW_WDI_GPIO} ({}) low pulse write failed: {e}",
            dir.display()
        )
    })?;
    Ok(dir)
}

/// Pure deterministic scheduler for the single idempotent post-modeset LVDS wake retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LvdsWakeRetry {
    modeset_at: Option<Instant>,
    delay: Duration,
    second_pass_sent: bool,
}

impl LvdsWakeRetry {
    pub const fn new() -> Self {
        Self::with_delay(Duration::from_millis(LVDS_WAKE_RETRY_DELAY_MS))
    }

    pub const fn with_delay(delay: Duration) -> Self {
        Self {
            modeset_at: None,
            delay,
            second_pass_sent: false,
        }
    }

    /// Arm the one-shot retry timer when initial `DRM_IOCTL_MODE_SETCRTC` completes.
    /// Subsequent calls are ignored so the second pass fires at most once per menu session.
    pub fn arm(&mut self, modeset_at: Instant) {
        if self.modeset_at.is_none() {
            self.modeset_at = Some(modeset_at);
            self.second_pass_sent = false;
        }
    }

    /// Returns `true` at most once when `now >= modeset_at + delay`, consuming the retry.
    pub fn take_due(&mut self, now: Instant) -> bool {
        if self.second_pass_sent {
            return false;
        }
        let Some(armed_at) = self.modeset_at else {
            return false;
        };
        if now.saturating_duration_since(armed_at) >= self.delay {
            self.second_pass_sent = true;
            true
        } else {
            false
        }
    }

    pub const fn is_armed(&self) -> bool {
        self.modeset_at.is_some()
    }

    pub const fn second_pass_sent(&self) -> bool {
        self.second_pass_sent
    }
}

impl Default for LvdsWakeRetry {
    fn default() -> Self {
        Self::new()
    }
}

/// Compute LVDS backlight PWM (`0..=10000`) from Mazda CAN illumination (`0x0118` / `0x00e0`).
/// Daytime returns ~80% (`8000`); nighttime scales HEC cluster dimmer `28..=100` into `1800..=3000`
/// (~20–25% typical, with a safe readable floor of 18%).
pub fn compute_lvds_brightness_level(night_mode: bool, dimmer_pct: u8) -> u16 {
    if !night_mode {
        return LVDS_BRIGHTNESS_DAY;
    }
    let d = u32::from(dimmer_pct.clamp(28, 100));
    let span = u32::from(LVDS_BRIGHTNESS_NIGHT_MAX - LVDS_BRIGHTNESS_NIGHT_MIN);
    LVDS_BRIGHTNESS_NIGHT_MIN + (((d - 28) * span) / 72) as u16
}

/// Classify a removable `/sys/block/sdX` device as `SdCard` vs `UsbDrive` from vendor/model strings.
pub fn classify_removable_scratch_kind(vendor: &str, model: &str) -> ScratchMedia {
    let combined = format!("{vendor} {model}").to_ascii_lowercase();
    if combined.contains("sd/mmc")
        || combined.contains("sd card")
        || combined.contains("card reader")
        || combined.contains("sdcard")
        || combined.contains("multi-card")
        || combined.contains("cf/sd")
        || combined.contains("mmc/sd")
        || combined.contains("hs-combo")
        || combined
            .split_whitespace()
            .any(|tok| tok == "sd" || tok == "sdhc" || tok == "sdxc")
    {
        ScratchMedia::SdCard
    } else {
        ScratchMedia::UsbDrive
    }
}

/// Unsupported removable filesystem detected from sector 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsupportedFsKind {
    Exfat,
    Ntfs,
    Unformatted,
}

/// Pure-safe 512-byte boot-sector sniffer for exFAT / NTFS OEM IDs (offset `3..11`) and
/// wiped/unformatted all-zero media (`0x00 * 512`).
/// Stock Mazda 3.0.35 kernel only ships FAT32 (`vfat`) and `ext4` drivers, so identifying
/// exFAT/NTFS/unformatted media lets `mzd-boot` show explicit amber guidance.
pub fn sniff_unsupported_fs_magic(sector0: &[u8]) -> Option<UnsupportedFsKind> {
    if sector0.len() >= 11 {
        match &sector0[3..11] {
            b"EXFAT   " => return Some(UnsupportedFsKind::Exfat),
            b"NTFS    " => return Some(UnsupportedFsKind::Ntfs),
            _ => {}
        }
    }
    if sector0.len() >= 512 && sector0[..512].iter().all(|&b| b == 0) {
        return Some(UnsupportedFsKind::Unformatted);
    }
    None
}

/// Extract base removable SCSI disk name (`"sda"`, `"sdb"`, ...) from a block device path
/// like `"/dev/sda1"` or `"/dev/sdb"` so `/sys/block/<disk>` unplug polling works reliably.
pub fn block_disk_name_from_dev_path(dev: &Path) -> Option<String> {
    let name = dev.file_name()?.to_str()?;
    if !name.starts_with("sd") {
        return None;
    }
    let disk: String = name
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    if disk.starts_with("sd") && disk.len() >= 3 && disk.len() <= 4 {
        Some(disk)
    } else {
        None
    }
}

/// Verified 11-byte write-only LVDS backlight-off command (`PWM = 0`).
pub const LVDS_BACKLIGHT_BLANK_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, 0x00, 0x00, 0x87,
];

/// Verified 11-byte Stock-matched `LVDS_SendSleepMode()` command (mode 6 sleep, checksum `0x87`).
pub const LVDS_SLEEP_MODE_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x87,
];

/// Best-effort write-only LVDS backlight blank (`PWM = 0`) + 25 ms UART/MCU settle before
/// tearing down DRM or kexecing into another kernel (eliminates pulsing static flicker!).
pub fn blank_lvds_backlight_write_only() {
    #[cfg(target_os = "linux")]
    linux_hw::blank_lvds_backlight_write_only_linux();
}

/// Direct Linux `mount(NULL, mnt, NULL, MS_REMOUNT | ..., NULL)` helper for `mmcblk0p3`
/// (bypasses BusyBox `/etc/fstab` lookup and preserves `exec` permissions — never sets `MS_NOEXEC`).
pub fn remount_p3_mountpoint(mnt: &Path, rw: bool, sync_io: bool) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        linux_hw::remount_p3_mountpoint_linux(mnt, rw, sync_io)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (mnt, rw, sync_io);
        Err("remount_p3_mountpoint requires Linux".to_string())
    }
}

/// Flush kernel dirty buffers directly via libc `sync(2)` (no subprocess).
pub fn sync_filesystems() {
    #[cfg(target_os = "linux")]
    linux_hw::sync_filesystems_linux();
}

/// Verified 37-byte write-only Mazda Gen-1 LVDS cold-wake + ~70% brightness sequence
/// (strictly TX-only on `/dev/ttymxc0`, 230400 8E1; zero touch polling).
pub const LVDS_SER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x80, 0x95, 0x01, 0x00];
pub const LVDS_DESER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x90, 0x95, 0x01, 0x00];
pub const LVDS_DESER_AUTO_RESET_CMD: [u8; 5] = [0x79, 0x90, 0x06, 0x01, 0x4f];
pub const LVDS_NORMAL_MODE_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00, 0x88,
];

pub fn encode_lvds_brightness_cmd(level: u16) -> [u8; 11] {
    let clamped = level.min(10_000);
    let [lo, hi] = clamped.to_le_bytes();
    let csum = 0x87u8.wrapping_add(lo).wrapping_add(hi);
    [0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, lo, hi, csum]
}

pub fn vip_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

pub fn encode_vip_frame(msg_id: u16, payload: &[u8]) -> [u8; VIP_FRAME_LEN] {
    let mut frame = [0u8; VIP_FRAME_LEN];
    let id = msg_id.to_le_bytes();
    frame[0] = id[0];
    frame[1] = id[1];
    let len = payload.len().min(16);
    frame[2] = len as u8;
    frame[3..3 + len].copy_from_slice(&payload[..len]);
    frame[19] = vip_checksum(&frame[..19]);
    frame
}

/// Decode Mazda Gen-1 VIP `0x0081` (`MSG_ATOD_RESPONSE_1`) battery channel ADC counts into
/// calibrated millivolts (`18.367 mV/LSB + 186 mV`, plausible automotive rail `5,000..=20,000 mV`).
pub fn decode_vip_atod_battery_mv(payload: &[u8]) -> Option<u16> {
    let lo = *payload.first()?;
    let hi = *payload.get(1)?;
    let raw = u16::from_le_bytes([lo, hi]);
    if raw == 0 || raw == 0xffff {
        return None;
    }
    let mv = ((u64::from(raw) * 18_367 + 500) / 1_000) + 186;
    if !(5_000..=20_000).contains(&mv) {
        return None;
    }
    Some(mv as u16)
}

/// Pure-safe Renesas VIP SPI stop-and-wait link + Commander-only input decoder.
#[derive(Debug, Default)]
pub struct VipMenuLink {
    tx_queue: VecDeque<[u8; VIP_FRAME_LEN]>,
    in_flight: Option<[u8; VIP_FRAME_LEN]>,
    awaiting_ack: bool,
    send_count: u8,
    tx_ctrl_kind: u8,
    pressed_msg_ids: Vec<u16>,
    logged_unknown_sw: Vec<u16>,
    /// Authoritative CAN Day/Night state (`Some(true)` = Night, `Some(false)` = Day) latched from
    /// `0x00e0` (`VIP_MSG_CAN_DAY_MODE`, active-high Day bit 0) so `0x00e0` and `0x0118` never
    /// fight or oscillate UART1 brightness frames.
    can_day_mode_night: Option<bool>,
    last_rx_bad_checksum: bool,
    pub back_pressed_seen: bool,
    pub last_dimmer_pct: u8,
    pub desired_lvds_brightness: Option<u16>,
    /// Latest calibrated 12 V automotive battery rail reading (`mV`) decoded from VIP `0x0081`.
    pub last_battery_mv: Option<u16>,
    pub rx_acks: u64,
    pub rx_valid: u64,
    pub transfers: u64,
    pub cs_change: u8,
    cs_fallback_done: bool,
}

impl VipMenuLink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enqueue(&mut self, frame: [u8; VIP_FRAME_LEN]) {
        if self.tx_queue.len() < 32 {
            self.tx_queue.push_back(frame);
        }
    }

    pub fn enqueue_startup_handshake(&mut self) {
        self.enqueue_heartbeat();
        self.enqueue(encode_vip_frame(VIP_MSG_POWER_HOLD, b"1"));
        self.enqueue(encode_vip_frame(VIP_MSG_MAP_NORMAL_MODE, b"1"));
        self.enqueue(encode_vip_frame(VIP_MSG_MAP_POWERDOWN_READY, b"0"));
        self.enqueue(encode_vip_frame(VIP_MSG_SYS_HELLO, &[]));
        self.enqueue(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]));
        self.enqueue_battery_poll();
    }

    /// Queue a single Renesas VIP `0x0080` ATOD battery channel 3 poll frame.
    pub fn enqueue_battery_poll(&mut self) {
        self.enqueue(encode_vip_frame(
            VIP_MSG_ATOD_REQUEST_1,
            &[VIP_ATOD_BATTERY_CHANNEL],
        ));
    }

    /// Minimal early-boot VIP SPI handshake (`0x0002` + `0x0160` `MSG_SPI_COMM_READY` + `0x0030`)
    /// verified on live Mazda Gen-1 silicon: VIP switch MsgIDs (`0x00b3` Back, dev `0x009b`) are
    /// RX edge-only and require `0x0160` before reporting presses. Adds `< 2 ms` with `probe_ms=0`
    /// and never touches DRM.
    pub fn enqueue_early_probe_handshake(&mut self) {
        self.enqueue(encode_vip_frame(VIP_MSG_SYS_HELLO, &[]));
        self.enqueue(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]));
        self.enqueue_heartbeat();
    }

    pub fn enqueue_heartbeat(&mut self) {
        self.enqueue(encode_vip_frame(VIP_MSG_HB_RESP, &[]));
    }

    pub fn next_tx_frame(&mut self) -> ([u8; VIP_FRAME_LEN], bool) {
        if self.tx_ctrl_kind == 1 {
            return (VIP_FRAME_ACK, false);
        }
        if self.tx_ctrl_kind == 2 {
            return (VIP_FRAME_NACK, false);
        }
        if !self.awaiting_ack {
            if self.in_flight.is_none() {
                if let Some(frame) = self.tx_queue.pop_front() {
                    self.in_flight = Some(frame);
                    self.send_count = 0;
                }
            }
            if let Some(frame) = self.in_flight {
                return (frame, true);
            }
        }
        (VIP_FRAME_IDLE, false)
    }

    /// True iff the stop-and-wait VIP link needs another immediate SPI transfer (to send a
    /// pending `ACK`/`NACK`, transmit a queued command, or clock out VIP's `ACK` for an in-flight
    /// command).
    pub fn has_pending_tx(&self) -> bool {
        self.tx_ctrl_kind != 0
            || self.awaiting_ack
            || self.in_flight.is_some()
            || !self.tx_queue.is_empty()
    }

    /// Process one 20-byte RX frame, updating heartbeat/ACK state and emitting any decoded
    /// Commander-only [`MenuInput`] events (strictly zero touch events).
    ///
    /// Returns `true` iff the received frame was non-idle (`!is_idle`).
    pub fn on_rx_frame(
        &mut self,
        raw: &[u8; VIP_FRAME_LEN],
        sent_data: bool,
        out: &mut Vec<MenuInput>,
    ) -> bool {
        self.transfers = self.transfers.saturating_add(1);
        let is_idle = raw[0] == 0x00 && raw[1] == 0x00;
        let is_ack = raw[0] == 0xc1 && raw[1] == 0x03;
        let is_nack = raw[0] == 0xc2 && raw[1] == 0x03;
        self.last_rx_bad_checksum = false;

        let pop_in_flight =
            self.awaiting_ack && self.in_flight.is_some() && (is_ack || self.send_count > 1);

        if is_idle {
            self.tx_ctrl_kind = 0;
        } else if is_ack {
            self.rx_acks = self.rx_acks.saturating_add(1);
            self.tx_ctrl_kind = 0;
        } else if is_nack {
            self.tx_ctrl_kind = 0;
        } else if raw[19] != vip_checksum(&raw[..19]) {
            self.tx_ctrl_kind = 2;
            self.last_rx_bad_checksum = true;
        } else {
            self.rx_valid = self.rx_valid.saturating_add(1);
            self.tx_ctrl_kind = 1;
            let msg_id = u16::from_le_bytes([raw[0], raw[1]]) & 0x03ff;
            let len = (raw[2] as usize).min(16);
            let payload = &raw[3..3 + len];
            self.dispatch_vip_msg(msg_id, payload, out);
        }

        if sent_data {
            self.awaiting_ack = true;
            self.send_count = self.send_count.saturating_add(1);
        } else {
            self.awaiting_ack = false;
        }
        if pop_in_flight {
            self.in_flight = None;
            self.send_count = 0;
        }

        if !self.cs_fallback_done && self.transfers >= 12 && self.rx_acks == 0 && self.rx_valid == 0
        {
            self.cs_fallback_done = true;
            self.cs_change = 1;
            self.in_flight = None;
            self.awaiting_ack = false;
            self.send_count = 0;
            self.tx_queue.clear();
            self.enqueue_startup_handshake();
        }
        !is_idle
    }

    fn dispatch_vip_msg(&mut self, msg_id: u16, payload: &[u8], out: &mut Vec<MenuInput>) {
        match msg_id {
            VIP_MSG_HB_REQ => self.enqueue_heartbeat(),
            VIP_MSG_SYS_HELLO => self.enqueue(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[])),
            VIP_MSG_ATOD_RESPONSE_1 => {
                if let Some(mv) = decode_vip_atod_battery_mv(payload) {
                    self.last_battery_mv = Some(mv);
                }
            }
            // Mazda CAN Day/Night illumination (`0x00e0`: payload[0] bit0 = active-high DAY mode:
            // `0x01 = Day`, `0x00 = Night`; verified 173/173 on car + Stock 74.00.324A disassembly!).
            // Optional payload[1] carries dimmer pct; 1-byte frames preserve `last_dimmer_pct`
            // (defaulting to 50 only until `0x0118` / 2-byte `0x00e0` sets a real value, never
            // clamping a <50% cluster dimmer back up to 50).
            VIP_MSG_CAN_DAY_MODE => {
                if let Some(&b0) = payload.first() {
                    let night_mode = (b0 & 0x01) == 0;
                    self.can_day_mode_night = Some(night_mode);
                    let dimmer = match payload.get(1).copied() {
                        Some(d) => {
                            self.last_dimmer_pct = d;
                            d
                        }
                        None if self.last_dimmer_pct == 0 => 50,
                        None => self.last_dimmer_pct,
                    };
                    self.desired_lvds_brightness =
                        Some(compute_lvds_brightness_level(night_mode, dimmer));
                }
            }
            // Mazda HEC cluster illumination (`0x0118`, 11 B real frame: [0] bit0 valid,
            // [3]=headlights, [4]=dimmer 28..=100, [5]=dimmer_cancel).
            // Aligned with `mzdd`: once authoritative `0x00e0` (`MSG_CAN_DAY_MODE`) has arrived,
            // `0x0118` updates `dimmer_pct` only and honors `0x00e0`'s `night_mode` so the two
            // messages never fight or oscillate UART1 brightness frames; before the first `0x00e0`,
            // fall back to `headlights && !dimmer_cancel`.
            VIP_MSG_HEC_ILLUMINATION_STATUS => {
                if payload.len() >= 11 && (payload[0] & 0x01) != 0 {
                    let headlights = payload[3] != 0;
                    let dimmer_pct = payload[4];
                    let dimmer_cancel = payload[5] != 0;
                    self.last_dimmer_pct = dimmer_pct;
                    let night_mode = self
                        .can_day_mode_night
                        .unwrap_or(headlights && !dimmer_cancel);
                    self.desired_lvds_brightness =
                        Some(compute_lvds_brightness_level(night_mode, dimmer_pct));
                }
            }
            // Verified-on-car Commander Rotary CW / CCW (`payload[0]` = step count 1..=16)
            0x0086 => {
                let steps = payload.first().copied().unwrap_or(1).clamp(1, 16);
                for _ in 0..steps {
                    out.push(MenuInput::RotateCw);
                }
            }
            0x0087 => {
                let steps = payload.first().copied().unwrap_or(1).clamp(1, 16);
                for _ in 0..steps {
                    out.push(MenuInput::RotateCcw);
                }
            }
            // All buttons released
            0x008a => {
                self.pressed_msg_ids.clear();
                out.push(MenuInput::OkRelease);
            }
            // Verified-on-car Commander switches + ★ Favorites (`0x00a9`, legacy `0x00b6`) (1 = pressed, 0 = released)
            0x009b
            | 0x00b3
            | 0x009d
            | 0x00aa
            | 0x009e
            | 0x00ab
            | 0x009f
            | 0x00ac
            | 0x00a0
            | 0x00ad
            | 0x00a1
            | 0x00ae
            | VIP_MSG_FAVORITES_BTN
            | VIP_MSG_FAVORITES_BTN_LEGACY => {
                let pressed = payload.first().copied().unwrap_or(1) != 0;
                if pressed {
                    if !self.pressed_msg_ids.contains(&msg_id) {
                        if self.pressed_msg_ids.len() < 16 {
                            self.pressed_msg_ids.push(msg_id);
                        }
                        match msg_id {
                            0x009b | 0x00b3 => {
                                self.back_pressed_seen = true;
                                out.push(MenuInput::Back);
                            }
                            0x009d | 0x00aa => out.push(MenuInput::RotateCcw),
                            0x009f | 0x00ac => out.push(MenuInput::RotateCw),
                            0x00a0 | 0x00ad => out.push(MenuInput::Left),
                            0x00a1 | 0x00ae => out.push(MenuInput::Right),
                            0x009e | 0x00ab => out.push(MenuInput::OkPress),
                            VIP_MSG_FAVORITES_BTN | VIP_MSG_FAVORITES_BTN_LEGACY => {
                                out.push(MenuInput::Favorite)
                            }
                            _ => {}
                        }
                    }
                } else {
                    self.pressed_msg_ids.retain(|&id| id != msg_id);
                    if matches!(msg_id, 0x009e | 0x00ab) {
                        out.push(MenuInput::OkRelease);
                    }
                }
            }
            // Log unrecognized VIP switch MsgIDs (`0x0088..=0x00bf`) once per ID on UART2
            // to aid live-car diagnostics (e.g., trim-specific Favorites/switch IDs).
            0x0088..=0x00bf => {
                let b0 = payload.first().copied().unwrap_or(0);
                if b0 != 0
                    && self.logged_unknown_sw.len() < 32
                    && !self.logged_unknown_sw.contains(&msg_id)
                {
                    self.logged_unknown_sw.push(msg_id);
                    eprintln!(
                        "MZD_BOOT_VIP_UNHANDLED_SW: msg_id=0x{msg_id:04x} len={} b0=0x{b0:02x}",
                        payload.len()
                    );
                }
            }
            _ => {}
        }
    }
}

/// Result of one bounded [`pump_vip_burst`] Renesas VIP SPI drain cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VipPumpStats {
    pub transfers: usize,
    pub non_idle_rx: usize,
    pub hit_burst_cap: bool,
}

impl VipPumpStats {
    /// True iff VIP had active RX traffic or hit the burst cap (caller should skip idle sleep
    /// and loop immediately to keep draining live-car CAN traffic with zero added latency).
    #[inline]
    pub const fn is_busy(self) -> bool {
        self.hit_burst_cap || self.non_idle_rx > 0
    }
}

/// Drain pending Renesas VIP SPI frames in a single bounded burst, immediately transmitting
/// `VIP_FRAME_ACK`/`VIP_FRAME_NACK` in the same burst. Under Stock `3.0.35` blind polling
/// (`has_hw_irq == false`), probes once after any `ACK`/`NACK` so a stop-and-wait VIP slave
/// (which returns `IDLE` while clocking in our `ACK` and only advances its TX FIFO afterward)
/// empties its live-car CAN backlog without 16 ms/frame stalls. When hardware `VIP_IRQ` is live
/// (`has_hw_irq == true`), `is_irq_asserted()` paces draining directly with zero blind-poll sleeps.
pub fn pump_vip_burst<X, I, S>(
    link: &mut VipMenuLink,
    out_events: &mut Vec<MenuInput>,
    max_burst: usize,
    has_hw_irq: bool,
    mut xfer: X,
    mut is_irq_asserted: I,
    mut sleep: S,
) -> VipPumpStats
where
    X: FnMut(&[u8; VIP_FRAME_LEN], &mut [u8; VIP_FRAME_LEN], u8) -> bool,
    I: FnMut() -> bool,
    S: FnMut(Duration),
{
    let mut rx = [0u8; VIP_FRAME_LEN];
    let mut transfers = 0usize;
    let mut non_idle_rx = 0usize;
    let mut bad_csum_streak = 0usize;
    let cap = max_burst.max(1);
    let mut hit_burst_cap = false;

    loop {
        let (tx, sd) = link.next_tx_frame();
        let sent_ctrl = tx == VIP_FRAME_ACK || tx == VIP_FRAME_NACK;
        let rx_was_non_idle = if xfer(&tx, &mut rx, link.cs_change) {
            let non_idle = link.on_rx_frame(&rx, sd, out_events);
            if non_idle {
                non_idle_rx += 1;
            }
            if link.last_rx_bad_checksum {
                bad_csum_streak += 1;
            } else {
                bad_csum_streak = 0;
            }
            non_idle
        } else {
            break;
        };
        transfers += 1;

        let irq_now = is_irq_asserted();
        let blind_ack_probe = !has_hw_irq && sent_ctrl;
        let keep_draining = irq_now || link.has_pending_tx() || rx_was_non_idle || blind_ack_probe;
        if bad_csum_streak >= 4 {
            break;
        }
        // Never exit with an un-ACKed valid RX frame pending (`tx_ctrl_kind != 0`): allow at most
        // one extra transfer (`cap + 1`) to flush the final `VIP_FRAME_ACK`/`VIP_FRAME_NACK`.
        if transfers >= cap && (link.tx_ctrl_kind == 0 || transfers > cap) {
            hit_burst_cap = keep_draining;
            break;
        }
        if !keep_draining {
            break;
        }
        if let Some(gap) = vip_blind_poll_inter_frame_delay(irq_now) {
            sleep(gap);
        }
    }

    VipPumpStats {
        transfers,
        non_idle_rx,
        hit_burst_cap,
    }
}

/// Pre-opened sysfs GPIO input pin for `VIP_IRQ` (`gpio42`), reading via zero-alloc `pread`
/// (`FileExt::read_at` at offset 0) with zero `open()`/`close()` syscalls per SPI frame.
///
/// Degrades cleanly to `is_asserted() == false` (0 syscalls) when Stock `3.0.35` leaves `gpio42`
/// unexported, while honoring sibling `active_low` polarity if a named alias or Linux 7 sysfs
/// node is present.
#[cfg(unix)]
pub struct VipIrqPin {
    file: Option<std::fs::File>,
    asserted_byte: u8,
}

#[cfg(unix)]
impl VipIrqPin {
    /// Resolve (exporting once if needed), configure `direction = in`, and pre-open `value` under
    /// `sys_gpio_root`. Logs `MZD_BOOT_GPIO_IN_WARN` once if missing or unreadable.
    pub fn open_at(sys_gpio_root: &Path, gpio: u32, aliases: &[&str]) -> Self {
        let dir = match find_exported_sysfs_gpio_dir(sys_gpio_root, aliases, gpio) {
            Some(d) => d,
            None => {
                let payload = format!("{gpio}\n");
                let _ =
                    write_existing_sysfs_attr(&sys_gpio_root.join("export"), payload.as_bytes());
                match find_exported_sysfs_gpio_dir(sys_gpio_root, aliases, gpio) {
                    Some(d) => d,
                    None => {
                        eprintln!("MZD_BOOT_GPIO_IN_WARN: gpio{gpio} missing after export");
                        return Self {
                            file: None,
                            asserted_byte: b'0',
                        };
                    }
                }
            }
        };
        let dir_attr = dir.join("direction");
        if dir_attr.exists() {
            if let Err(e) = write_existing_sysfs_attr(&dir_attr, b"in\n") {
                eprintln!("MZD_BOOT_GPIO_IN_WARN: {}: {e}", dir.display());
            }
        }
        // Raw hardware `GPIO42` (`VIP_IRQ`) is active-LOW (`0` = asserted). If a boardfile alias
        // sets sysfs `active_low = 1`, the kernel inverts `value` so `1` = asserted.
        let asserted_byte = if std::fs::read_to_string(dir.join("active_low"))
            .ok()
            .is_some_and(|s| s.trim() == "1")
        {
            b'1'
        } else {
            b'0'
        };
        let val_path = dir.join("value");
        if std::fs::symlink_metadata(&val_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            eprintln!(
                "MZD_BOOT_GPIO_IN_WARN: refusing symlink {}",
                val_path.display()
            );
            return Self {
                file: None,
                asserted_byte,
            };
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(linux_hw::O_NOFOLLOW | linux_hw::O_CLOEXEC);
        }
        match opts.open(&val_path) {
            Ok(file) => Self {
                file: Some(file),
                asserted_byte,
            },
            Err(e) => {
                eprintln!("MZD_BOOT_GPIO_IN_WARN: open {}: {e}", val_path.display());
                Self {
                    file: None,
                    asserted_byte,
                }
            }
        }
    }

    /// Return `true` iff the cached sysfs `value` file is present and reads as asserted.
    /// Costs `0` syscalls when `VIP_IRQ` is unexported, and `1` zero-alloc `pread` otherwise.
    #[inline]
    pub fn is_asserted(&self) -> bool {
        use std::os::unix::fs::FileExt;
        let Some(ref f) = self.file else {
            return false;
        };
        let mut buf = [0u8; 8];
        f.read_at(&mut buf, 0)
            .ok()
            .is_some_and(|n| n > 0 && buf[0] == self.asserted_byte)
    }

    /// Return `true` iff a live sysfs `value` fd is cached.
    #[inline]
    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }
}

/// Strictly validate VIP SPI device path (only `/dev/spidev1.0` permitted).
pub fn validate_vip_spi_dev(path: &str) -> Result<(), String> {
    if path != VIP_SPI_DEV {
        return Err(format!(
            "refusing non-VIP SPI path `{path}` (only `{VIP_SPI_DEV}` is permitted)"
        ));
    }
    Ok(())
}

/// Configuration for running `mzd-boot usb-prompt` in hosted `--stdin-keys --no-hw-io` mode.
#[derive(Debug, Clone)]
pub struct HostedPromptConfig {
    pub drm_device: Option<PathBuf>,
    pub headless: bool,
}

/// Map a terminal [`MenuAction`] from `usb-prompt` to its frozen process exit code.
pub fn prompt_action_to_exit_code(action: &MenuAction) -> Option<u8> {
    match action {
        MenuAction::None => None,
        MenuAction::Dismiss => Some(EXIT_DISMISS),
        MenuAction::TryUsb(_) => Some(EXIT_TRY_USB),
        MenuAction::InstallUsb(_) => Some(EXIT_INSTALL_USB),
        MenuAction::Preempted => Some(EXIT_PREEMPTED),
        _ => Some(EXIT_DISMISS),
    }
}

/// Deterministic headless `--stdin-keys` runner (used on non-Linux hosts, CI tests, and
/// `--headless` invocations) exercising the exact same state machine & renderer!
pub fn run_stdin_prompt_headless<R: Read>(
    state: &mut MenuState,
    reader: &mut R,
) -> Result<(u8, Canvas), String> {
    let mut canvas = Canvas::new();
    render_menu(state, &mut canvas);
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => {
                let act = state.handle_input(MenuInput::Preempt);
                return Ok((
                    prompt_action_to_exit_code(&act).unwrap_or(EXIT_PREEMPTED),
                    canvas,
                ));
            }
            Ok(_) => {
                if let Some(ev) = parse_stdin_key_byte(byte[0]) {
                    let act = state.handle_input(ev);
                    render_menu(state, &mut canvas);
                    if let Some(code) = prompt_action_to_exit_code(&act) {
                        return Ok((code, canvas));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("stdin read failed: {e}")),
        }
    }
}

/// Run hosted `mzd-boot usb-prompt` (`--stdin-keys --no-hw-io`):
/// - On Linux (when `!cfg.headless`): opens ONLY `imx-drm` dumb-buffer scanout (zero SPI, zero
///   WDI, zero UART1, zero GPIO!) and reads 1-byte Commander tokens from `stdin`.
/// - On non-Linux (or `cfg.headless`): runs the identical state machine & renderer against `stdin`.
pub fn run_hosted_usb_prompt(
    state: &mut MenuState,
    cfg: &HostedPromptConfig,
) -> Result<u8, String> {
    #[cfg(target_os = "linux")]
    if !cfg.headless {
        return linux_hw::run_hosted_usb_prompt_drm(state, cfg.drm_device.as_deref());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cfg;
    let mut stdin = std::io::stdin();
    let (code, _canvas) = run_stdin_prompt_headless(state, &mut stdin)?;
    Ok(code)
}

/// Default USB enumeration settle wait (ms) when launching `--initial-screen confirm-install`.
/// Exits immediately as soon as the USB stick enumerates (~200–500 ms on fast sticks), while
/// keeping slower USB 2.0 sticks covered with active VIP SPI + `DO_WDI` heartbeats.
pub const DEFAULT_USB_SETTLE_MS: u64 = 4_000;

/// Maximum valid Stock 3.0.35 `0..=7,783` snapshot size (`3,985,408 B` <= `4 MiB`).
const MAX_USB_STOCK_TOOB_BYTES: u64 = 4 * 1024 * 1024;

/// Best-effort fail-closed copy of a Bone-Stock USB handoff snapshot
/// (`<usb_bundle_dir>/MZD_RECOVERY/stock-ffx00.bin`) into a RAM destination (e.g.
/// `/run/mzd-boot/ffx00-stock.bin`) when no on-board `/lib/stock/ffx00-stock.bin` exists yet.
/// Rejects symlinks, invalid sizes, and non-`TOOB` payloads (logging loudly when a present
/// snapshot is rejected or fails I/O).
pub fn stage_usb_stock_toob_fallback(bundle_dir: &Path, dst: &Path) -> Option<PathBuf> {
    let rec_dir = bundle_dir.join("MZD_RECOVERY");
    let rec_meta = match std::fs::symlink_metadata(&rec_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!(
                "MZD_BOOT_STOCK_FALLBACK_SKIP: stat {}: {e}",
                rec_dir.display()
            );
            return None;
        }
    };
    if rec_meta.file_type().is_symlink() || !rec_meta.file_type().is_dir() {
        eprintln!(
            "MZD_BOOT_STOCK_FALLBACK_SKIP: rejecting non-dir/symlink {}",
            rec_dir.display()
        );
        return None;
    }
    let src = rec_dir.join("stock-ffx00.bin");
    let src_meta = match std::fs::symlink_metadata(&src) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!("MZD_BOOT_STOCK_FALLBACK_SKIP: stat {}: {e}", src.display());
            return None;
        }
    };
    if src_meta.file_type().is_symlink()
        || !src_meta.file_type().is_file()
        || src_meta.len() < 512
        || src_meta.len() > MAX_USB_STOCK_TOOB_BYTES
    {
        eprintln!(
            "MZD_BOOT_STOCK_FALLBACK_SKIP: invalid source {} (symlink={}, file={}, len={})",
            src.display(),
            src_meta.file_type().is_symlink(),
            src_meta.file_type().is_file(),
            src_meta.len()
        );
        return None;
    }
    let bytes = match std::fs::read(&src) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("MZD_BOOT_STOCK_FALLBACK_SKIP: read {}: {e}", src.display());
            return None;
        }
    };
    if bytes.len() < 512 || bytes.len() as u64 > MAX_USB_STOCK_TOOB_BYTES || &bytes[..4] != b"TOOB"
    {
        eprintln!(
            "MZD_BOOT_STOCK_FALLBACK_SKIP: invalid TOOB header/len ({} B) in {}",
            bytes.len(),
            src.display()
        );
        return None;
    }
    if let Some(parent) = dst.parent() {
        match std::fs::symlink_metadata(parent) {
            Ok(pm) => {
                if pm.file_type().is_symlink() || !pm.file_type().is_dir() {
                    eprintln!(
                        "MZD_BOOT_STOCK_FALLBACK_SKIP: rejecting dst parent {}",
                        parent.display()
                    );
                    return None;
                }
            }
            Err(_) => {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    eprintln!(
                        "MZD_BOOT_STOCK_FALLBACK_SKIP: mkdir {}: {e}",
                        parent.display()
                    );
                    return None;
                }
            }
        }
    }
    if let Ok(dm) = std::fs::symlink_metadata(dst) {
        if dm.file_type().is_symlink() {
            eprintln!(
                "MZD_BOOT_STOCK_FALLBACK_SKIP: rejecting symlink dst {}",
                dst.display()
            );
            return None;
        }
    }
    let tmp = dst.with_extension(format!("tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    {
        use std::io::Write;
        let mut f = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(e) => {
                eprintln!(
                    "MZD_BOOT_STOCK_FALLBACK_SKIP: create {}: {e}",
                    tmp.display()
                );
                return None;
            }
        };
        if let Err(e) = f.write_all(&bytes).and_then(|()| f.sync_all()) {
            eprintln!(
                "MZD_BOOT_STOCK_FALLBACK_SKIP: write/sync {}: {e}",
                tmp.display()
            );
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o444)) {
            eprintln!("MZD_BOOT_STOCK_FALLBACK_SKIP: chmod {}: {e}", tmp.display());
        }
    }
    if let Err(e) = std::fs::rename(&tmp, dst) {
        eprintln!(
            "MZD_BOOT_STOCK_FALLBACK_SKIP: rename {} -> {}: {e}",
            tmp.display(),
            dst.display()
        );
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(dst.to_path_buf())
}

/// Hardware display scanout backend for [`run_standalone_menu`] / [`run_standalone_menu_with_fb0`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MenuDisplayBackend {
    /// Mainline Linux 7 `imx-drm` dumb-buffer KMS scanout (default).
    #[default]
    Drm,
    /// Stock `3.0.35` `/dev/fb0` (`mxc_ipuv3_fb`) scanout via [`crate::fbdev::Fb0Display`].
    Fb0,
}

/// Standalone early-boot menu configuration (`mzd-boot menu` & Stage 2 Stock `3.0.35` menu).
#[derive(Debug, Clone)]
pub struct StandaloneMenuConfig {
    pub drm_device: Option<PathBuf>,
    pub probe_ms: u64,
    pub skip_hw_probe: bool,
    pub initial_screen: InitialScreen,
    /// Bounded USB enumeration settle wait (ms) for `--initial-screen confirm-install`.
    pub usb_settle_ms: u64,
    /// Optional RAM destination to stage `<usb>/MZD_RECOVERY/stock-ffx00.bin` when no
    /// on-board `/lib/stock/ffx00-stock.bin` exists (Bone-Stock first-time install handoff).
    pub stock_toob_fallback_dst: Option<PathBuf>,
    /// Strictly opt-in HIL/bench serial stdin input (`--bench-stdin`, ONLY passed by init when
    /// `/proc/cmdline` explicitly contains `mzd.bench=1`). Always `false` on production boots!
    pub bench_stdin: bool,
    /// Optional removable block device (e.g. `/dev/sda1`) to monitor for physical unplug while
    /// showing `Screen::ActionComplete` (updates `"Remove the USB drive..."` -> `"Drive removed."`).
    pub watch_removed_dev: Option<PathBuf>,
    /// When `true`, preserve the caller-supplied `state.screen` (e.g. `ActionComplete` or `Error`)
    /// instead of running `apply_initial_screen()` on entry.
    pub skip_initial_screen_override: bool,
    /// Hardware scanout backend (`Drm` on Linux 7; `Fb0` on Pure-Stock-3.0.35 Stage 2).
    pub display_backend: MenuDisplayBackend,
    /// When `true`, skip initial LVDS cold-wake & Pass 2 retry (used when re-entering Stage 2
    /// menu on an already-awake continuous `/dev/fb0` session with zero flicker).
    pub lvds_already_awake: bool,
}

impl Default for StandaloneMenuConfig {
    fn default() -> Self {
        Self {
            drm_device: None,
            probe_ms: 0,
            skip_hw_probe: false,
            initial_screen: InitialScreen::Menu,
            usb_settle_ms: DEFAULT_USB_SETTLE_MS,
            stock_toob_fallback_dst: None,
            bench_stdin: false,
            watch_removed_dev: None,
            skip_initial_screen_override: false,
            display_backend: MenuDisplayBackend::Drm,
            lvds_already_awake: false,
        }
    }
}

/// Quick early-boot trigger check (0 ms DRM overhead — never opens DRM!).
/// Returns `Ok(true)` iff Commander `Back` is held OR a valid USB OS bundle is present.
pub fn check_early_boot_trigger(probe_ms: u64) -> Result<(bool, Option<UsbBundleInfo>), String> {
    #[cfg(target_os = "linux")]
    {
        linux_hw::check_early_boot_trigger_linux(probe_ms)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = probe_ms;
        Ok((false, None))
    }
}

/// Standalone menu outcome keeping any active USB mountpoint and/or progress DRM scanout
/// alive until the caller finishes executing `action` (e.g. `TryUsb` / `InstallUsb` /
/// `UninstallStock`), then cleanly unmounting and releasing DRM master on `Drop`.
pub struct StandaloneMenuOutcome {
    pub action: MenuAction,
    /// Verified writable `>= 3 GiB` removable USB/SD scratch block device (if detected).
    pub scratch_dev: Option<PathBuf>,
    /// Verified OS USB bundle block device (if detected).
    pub usb_dev: Option<PathBuf>,
    /// Populated when a Bone-Stock USB handoff staged `<usb>/MZD_RECOVERY/stock-ffx00.bin`
    /// into RAM during USB settle/detection.
    pub recovered_stock_toob: Option<PathBuf>,
    /// Latest calibrated 12 V automotive battery voltage (`mV`) received from VIP ATOD (`0x0081`),
    /// used by Stage 2's pre-install `MIN_SAFE_BATTERY_MV` (`11.0 V`) interlock.
    pub last_battery_mv: Option<u16>,
    /// True iff `run_standalone_menu_linux` already blanked `/dev/fb0` / LVDS dark (`PWM = 0` +
    /// `LVDS_SLEEP_MODE_CMD` + `LVDS Powerdown LOW`) immediately upon exit (e.g. `Restart` / `BootStock`).
    pub lvds_blanked: bool,
    #[cfg(target_os = "linux")]
    _guard: linux_hw::StandaloneMenuGuard,
}

impl StandaloneMenuOutcome {
    /// Take ownership of the live `/dev/fb0` display handle (if running on
    /// [`MenuDisplayBackend::Fb0`]) so Stage 2 can seamlessly drive Progress / ActionComplete /
    /// Error screens on the exact same framebuffer with zero reopen or flicker.
    pub fn take_fb0_display(&mut self) -> Option<crate::fbdev::Fb0Display> {
        #[cfg(target_os = "linux")]
        {
            self._guard.fb0_display.take()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    /// Return the active RO USB mount directory retained by this outcome (if any).
    pub fn usb_mount_dir(&self) -> Option<&Path> {
        #[cfg(target_os = "linux")]
        {
            self._guard.usb_mount_dir.as_deref()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

/// Run the full interactive standalone early-boot `mzd-boot menu` on Linux hardware.
/// `on_default_changed` is invoked live whenever the user presses `★` Favorites (`VIP 0x00a9`)
/// so `MZB1 v2` persists atomically while keeping the menu open; returning
/// `Err(msg)` logs loudly to `stderr`, reverts the star, and shows an inline amber notice!
pub fn run_standalone_menu<F>(
    state: &mut MenuState,
    cfg: &StandaloneMenuConfig,
    on_default_changed: F,
) -> Result<StandaloneMenuOutcome, String>
where
    F: FnMut(DefaultOsChoice) -> Result<(), String>,
{
    run_standalone_menu_with_fb0(state, cfg, None, on_default_changed)
}

/// Run the full interactive standalone menu while optionally reusing an already-open
/// [`crate::fbdev::Fb0Display`] (used by Pure-Stock-3.0.35 Stage 2 for one continuous
/// zero-flicker `/dev/fb0` session across menu, progress, complete, and error screens).
pub fn run_standalone_menu_with_fb0<F>(
    state: &mut MenuState,
    cfg: &StandaloneMenuConfig,
    existing_fb0: Option<crate::fbdev::Fb0Display>,
    on_default_changed: F,
) -> Result<StandaloneMenuOutcome, String>
where
    F: FnMut(DefaultOsChoice) -> Result<(), String>,
{
    #[cfg(target_os = "linux")]
    {
        linux_hw::run_standalone_menu_linux(state, cfg, existing_fb0, on_default_changed)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (state, cfg, existing_fb0, on_default_changed);
        Err("standalone hardware menu requires Linux ARMv7 (use --dump-png or --stdin-keys on host)".to_string())
    }
}

/// Linux device node kind for `CONFIG_DEVTMPFS=n` `SYS_mknodat` materialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SysfsDevKind {
    Block,
    Char,
}

impl SysfsDevKind {
    fn label(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::Char => "char",
        }
    }
}

/// Parse a Linux sysfs `dev` attribute (`"<major>:<minor>\n"`) into validated `(major, minor)`.
/// Enforces Linux 12-bit major (`1..=4095`) and 20-bit minor (`0..=1_048_575`) bounds.
pub fn parse_sysfs_dev_major_minor(raw: &str) -> Result<(u32, u32), String> {
    let trimmed = raw.trim();
    let (maj_s, min_s) = trimmed
        .split_once(':')
        .ok_or_else(|| format!("malformed sysfs dev string {trimmed:?} (expected major:minor)"))?;
    let major = maj_s
        .parse::<u32>()
        .map_err(|e| format!("invalid sysfs major {maj_s:?}: {e}"))?;
    let minor = min_s
        .parse::<u32>()
        .map_err(|e| format!("invalid sysfs minor {min_s:?}: {e}"))?;
    if major == 0 || major > 0x0fff {
        return Err(format!("sysfs dev major {major} outside 1..=4095"));
    }
    if minor > 0x000f_ffff {
        return Err(format!("sysfs dev minor {minor} outside 0..=1048575"));
    }
    Ok((major, minor))
}

/// Encode `(major, minor)` into Linux kernel `dev_t` format (`<linux/kdev_t.h>` `new_encode_dev` /
/// glibc `makedev` for 12-bit major and 20-bit minor).
pub fn encode_linux_dev(major: u32, minor: u32) -> u64 {
    let maj = u64::from(major & 0x0fff);
    let min_lo = u64::from(minor & 0xff);
    let min_hi = u64::from(minor & !0xff);
    min_lo | (maj << 8) | (min_hi << 12)
}

/// Ensure `dev_path` exists as a verified non-symlink block or char device matching explicit
/// `(major, minor)`. Shared by [`ensure_dev_node_from_sysfs`] and early PID-1 `/dev/console`
/// (`5:1`) bring-up before `/sys` is mounted.
pub fn ensure_dev_node_major_minor(
    dev_path: &Path,
    kind: SysfsDevKind,
    major: u32,
    minor: u32,
) -> Result<(), String> {
    if major == 0 || major > 0x0fff {
        return Err(format!("sysfs dev major {major} outside 1..=4095"));
    }
    if minor > 0x000f_ffff {
        return Err(format!("sysfs dev minor {minor} outside 0..=1048575"));
    }
    let expected_dev = encode_linux_dev(major, minor);
    let kind_lbl = kind.label();

    match std::fs::symlink_metadata(dev_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing symlinked {kind_lbl} device {}",
                    dev_path.display()
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{FileTypeExt, MetadataExt};
                let matches_kind = match kind {
                    SysfsDevKind::Block => meta.file_type().is_block_device(),
                    SysfsDevKind::Char => meta.file_type().is_char_device(),
                };
                if !matches_kind {
                    return Err(format!(
                        "{} exists but is not a {kind_lbl} device",
                        dev_path.display()
                    ));
                }
                if meta.rdev() == expected_dev {
                    return Ok(());
                }
                #[cfg(target_os = "linux")]
                {
                    // Stale CONFIG_DEVTMPFS=n node from a previous hotplug: replace cleanly.
                    std::fs::remove_file(dev_path).map_err(|e| {
                        format!(
                            "remove stale {kind_lbl} node {} (rdev={:#x}, want {major}:{minor}): {e}",
                            dev_path.display(),
                            meta.rdev()
                        )
                    })?;
                }
                #[cfg(not(target_os = "linux"))]
                {
                    return Err(format!(
                        "stale {kind_lbl} node {} (rdev={:#x}, want {major}:{minor}) requires Linux mknodat",
                        dev_path.display(),
                        meta.rdev()
                    ));
                }
            }
            #[cfg(not(unix))]
            {
                return Err(format!(
                    "{} exists but device nodes require Linux",
                    dev_path.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!("stat {}: {e}", dev_path.display()));
        }
    }

    #[cfg(target_os = "linux")]
    {
        linux_hw::mknodat_and_verify(dev_path, kind, major, minor, expected_dev)?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(format!(
            "mknodat({}, {kind_lbl} {major}:{minor}) requires Linux",
            dev_path.display()
        ))
    }
}

/// Ensure `dev_path` exists as a verified non-symlink block or char device matching the
/// `major:minor` published in `sysfs_dev_path`.
///
/// Single source of truth shared across `LiveUsbScanner`, `LiveScratchScanner`, and Stock `3.0.35`
/// Stage 2 PID-1 (`option-a2-ffx00`):
/// - Returns `Ok(false)` when `sysfs_dev_path` does not exist (device/partition absent).
/// - On `CONFIG_DEVTMPFS=y` (Linux 7), verifies non-symlink + exact device kind + exact `rdev`
///   and returns `Ok(true)` with zero `mknodat` syscalls.
/// - On Stock `3.0.35` (`CONFIG_DEVTMPFS=n`, no `udev` in Stage 2 PID 1), materializes missing
///   nodes via `SYS_mknodat(AT_FDCWD, path, S_IFBLK|S_IFCHR | 0o600, dev)` and refreshes stale
///   `rdev` nodes on hotplug replug.
/// - Fails closed (`Err`) on symlinks, wrong-type squatters (regular file or char-vs-block
///   mismatch), malformed sysfs, or `mknodat`/`remove_file` errors.
pub fn ensure_dev_node_from_sysfs(
    dev_path: &Path,
    sysfs_dev_path: &Path,
    kind: SysfsDevKind,
) -> Result<bool, String> {
    let raw = match std::fs::read_to_string(sysfs_dev_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(format!("read {}: {e}", sysfs_dev_path.display()));
        }
    };
    let (major, minor) = parse_sysfs_dev_major_minor(&raw)?;
    ensure_dev_node_major_minor(dev_path, kind, major, minor)?;
    Ok(true)
}

/// Poll [`ensure_dev_node_from_sysfs`] up to `attempts` times (sleeping `delay` between
/// `Ok(false)` polls while the kernel probes the driver) until `dev_path` exists and matches
/// `sysfs_dev_path`. Fails fast on the first `Err` (symlink, squatter, malformed sysfs, or
/// `mknodat` failure).
pub fn wait_dev_node_from_sysfs(
    dev_path: &Path,
    sysfs_dev_path: &Path,
    kind: SysfsDevKind,
    attempts: usize,
    delay: Duration,
) -> Result<bool, String> {
    for attempt in 0..attempts {
        if ensure_dev_node_from_sysfs(dev_path, sysfs_dev_path, kind)? {
            return Ok(true);
        }
        if attempt + 1 < attempts && !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }
    Ok(false)
}

/// Run a potentially slow blocking I/O closure (`work`) on a short-lived worker thread while
/// repeatedly invoking `on_keepalive` on the caller thread every `tick` until completion.
///
/// Guarantees Renesas VIP SPI `0x0030` heartbeats and hardware `DO_WDI` kicks NEVER stall > ~40 ms
/// during slow USB 2.0 `mount()` / `verify_os_bundle()` / `stage_usb_stock_toob_fallback()` /
/// `probe_rw_3gib()` operations — even on 1–2 MiB/s USB sticks!
///
/// Always joins the worker thread before returning and fails loudly (`Err`) if thread spawn fails
/// or the worker panics.
pub fn run_with_keepalive<T, W, K>(
    tick: Duration,
    work: W,
    mut on_keepalive: K,
) -> Result<T, String>
where
    T: Send + 'static,
    W: FnOnce() -> T + Send + 'static,
    K: FnMut(),
{
    let (tx, rx) = std::sync::mpsc::sync_channel::<T>(1);
    let handle = std::thread::Builder::new()
        .name("mzd-usb-io".to_string())
        .spawn(move || {
            let val = work();
            let _ = tx.send(val);
        })
        .map_err(|e| format!("spawn mzd-usb-io worker thread failed: {e}"))?;

    let step = if tick.is_zero() {
        Duration::from_millis(1)
    } else {
        tick
    };

    let res = loop {
        on_keepalive();
        match rx.recv_timeout(step) {
            Ok(val) => break Ok(val),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                break Err("mzd-usb-io worker terminated without returning a result".to_string());
            }
        }
    };

    match handle.join() {
        Ok(()) => res,
        Err(_) => Err("mzd-usb-io worker thread panicked".to_string()),
    }
}

/// Non-blocking single-shot background worker handle with cooperative cancellation and
/// guaranteed thread join (`try_take` never blocks the VIP SPI / Commander UI event loop).
pub struct NonBlockingJob<T: Send + 'static> {
    rx: std::sync::mpsc::Receiver<T>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    name: &'static str,
}

impl<T: Send + 'static> NonBlockingJob<T> {
    pub fn spawn<W>(name: &'static str, work: W) -> Result<Self, String>
    where
        W: FnOnce(std::sync::Arc<std::sync::atomic::AtomicBool>) -> T + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::sync_channel::<T>(1);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_worker = std::sync::Arc::clone(&cancel);
        let handle = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let val = work(cancel_worker);
                let _ = tx.send(val);
            })
            .map_err(|e| format!("spawn {name} worker thread failed: {e}"))?;
        Ok(Self {
            rx,
            cancel,
            handle: Some(handle),
            name,
        })
    }

    pub fn request_cancel(&self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Strictly non-blocking completion poll (`0` blocking waits).
    /// Returns `None` while the worker is still running; joins the thread cleanly once finished.
    pub fn try_take(&mut self) -> Option<Result<T, String>> {
        match self.rx.try_recv() {
            Ok(val) => {
                let joined = self.join_handle();
                Some(joined.map(|()| val))
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                let _ = self.join_handle();
                Some(Err(format!(
                    "{} worker terminated without returning a result",
                    self.name
                )))
            }
        }
    }

    /// Wait for the worker to finish while invoking `on_keepalive` every `tick` (keeping VIP
    /// `0x0030` + `DO_WDI` continuously fed), optionally signaling cooperative cancellation first.
    pub fn join_with_keepalive<K>(
        mut self,
        cancel_first: bool,
        tick: Duration,
        mut on_keepalive: K,
    ) -> Result<T, String>
    where
        K: FnMut(),
    {
        if cancel_first {
            self.request_cancel();
        }
        let step = if tick.is_zero() {
            Duration::from_millis(1)
        } else {
            tick
        };
        let res = loop {
            on_keepalive();
            match self.rx.recv_timeout(step) {
                Ok(val) => break Ok(val),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    break Err(format!(
                        "{} worker terminated without returning a result",
                        self.name
                    ));
                }
            }
        };
        match self.join_handle() {
            Ok(()) => res,
            Err(err) => Err(err),
        }
    }

    fn join_handle(&mut self) -> Result<(), String> {
        if let Some(h) = self.handle.take() {
            h.join()
                .map_err(|_| format!("{} worker thread panicked", self.name))?;
        }
        Ok(())
    }
}

impl<T: Send + 'static> Drop for NonBlockingJob<T> {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = self.join_handle();
    }
}

/// Return `true` iff FMVSS 111 Reverse gear is engaged (fails closed `true` on corrupt state).
pub fn is_reverse_gpio_engaged() -> bool {
    mzd_boot_kexec::kexec::probe_reverse_engaged(None, None).unwrap_or(true)
}

/// True iff `LiveScratchScanner` is permitted to run RW `>= 3 GiB` scratch probes on `screen`.
/// Gated strictly to `Screen::ConfirmUninstall` so `Main` / `MainWithUsb` / `ConfirmInstall`
/// perform strictly ZERO RW mounts, ZERO FAT32 `statvfs` scans, and ZERO `.mzd-boot-probe` fsyncs!
pub fn should_poll_scratch_scanner(allow_uninstall: bool, screen: &crate::state::Screen) -> bool {
    allow_uninstall && matches!(screen, crate::state::Screen::ConfirmUninstall { .. })
}

/// True iff leaving `Screen::ConfirmUninstall` should invalidate cached `LiveScratchScanner` state
/// (any transition out of `ConfirmUninstall` except committing `MenuAction::UninstallStock`, which
/// still consumes the verified `scratch_dev` handle).
pub fn should_reset_scratch_on_transition(
    prev: &crate::state::Screen,
    next: &crate::state::Screen,
    action: &MenuAction,
) -> bool {
    matches!(prev, crate::state::Screen::ConfirmUninstall { .. })
        && !matches!(next, crate::state::Screen::ConfirmUninstall { .. })
        && !matches!(action, MenuAction::UninstallStock)
}

/// Optional short transition screen title painted when leaving the standalone menu.
///
/// Every exit/boot/restart action (`BootStock`, `Restart`, `BootInstalled`, `TryUsb`) returns
/// `None` so Stage 2 / `mzd-boot` NEVER flashes a transient sub-second `"Restarting..."` or
/// `"Starting <OS>..."` message right before blanking LVDS dark and executing warm reset / kexec.
pub fn standalone_transition_title(act: &MenuAction, _installed_base_name: &str) -> Option<String> {
    let _ = act;
    None
}

#[cfg(target_os = "linux")]
mod linux_hw {
    use super::*;
    use mzd_boot_kexec::kexec::{verify_os_bundle_cancellable, KexecError};
    use std::ffi::{c_char, c_int, c_long, c_ulong, c_void, CString};
    use std::fs::{self, File, OpenOptions};
    use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::path::Path;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    /// Compile-time capability token minted ONLY inside worker spawn helpers.
    /// Required by every blocking USB/scratch I/O primitive so calling any blocking USB/scratch
    /// filesystem probe directly on the VIP SPI UI thread is a compile-time error.
    struct KeepaliveWorkerToken(());

    fn spawn_blocking_io_job<T, W>(name: &'static str, work: W) -> Result<NonBlockingJob<T>, String>
    where
        T: Send + 'static,
        W: FnOnce(KeepaliveWorkerToken, Arc<AtomicBool>) -> T + Send + 'static,
    {
        NonBlockingJob::spawn(name, move |cancel| work(KeepaliveWorkerToken(()), cancel))
    }

    fn stage_usb_stock_toob_fallback_blocking(
        _worker: KeepaliveWorkerToken,
        bundle_dir: &Path,
        dst: &Path,
    ) -> Option<PathBuf> {
        stage_usb_stock_toob_fallback(bundle_dir, dst)
    }

    pub(super) const O_NONBLOCK: c_int = 0o4000;
    const O_NOCTTY: c_int = 0o400;
    // Linux UAPI `O_NOFOLLOW`: ARM32/AArch64 use 0o100000 (0o400000 is O_LARGEFILE on ARM!).
    #[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
    pub(super) const O_NOFOLLOW: c_int = 0o100000;
    #[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
    pub(super) const O_NOFOLLOW: c_int = 0o400000;
    pub(super) const O_CLOEXEC: c_int = 0o2000000;
    const PROT_READ: c_int = 1;
    const PROT_WRITE: c_int = 2;
    const MAP_SHARED: c_int = 1;
    const MAP_FAILED: *mut c_void = !0usize as *mut c_void;
    const POLLIN: i16 = 0x0001;
    const POLLHUP: i16 = 0x0010;
    const POLLERR: i16 = 0x0008;
    pub(super) const F_GETFL: c_int = 3;
    const F_SETFL: c_int = 4;

    const MS_RDONLY: c_ulong = 1;
    const MS_NOSUID: c_ulong = 2;
    const MS_NODEV: c_ulong = 4;
    const MS_NOEXEC: c_ulong = 8;
    const MS_SYNCHRONOUS: c_ulong = 16;
    pub(super) const MS_REMOUNT: c_ulong = 32;
    const MS_NOATIME: c_ulong = 1024;
    const MS_NODIRATIME: c_ulong = 2048;
    const ENOENT_ERRNO: i32 = 2;
    const EINTR_ERRNO: i32 = 4;
    const EAGAIN_ERRNO: i32 = 11;
    pub(super) const EBUSY_ERRNO: i32 = 16;
    const EINVAL_ERRNO: i32 = 22;
    const ENOTTY_ERRNO: i32 = 25;

    fn umount2_detach_best_effort(path: &Path) {
        if let Err(err) = umount2_rcu_safe(path, MNT_DETACH) {
            if !matches!(err.raw_os_error(), Some(ENOENT_ERRNO | EINVAL_ERRNO)) {
                eprintln!("MZD_BOOT_UMOUNT_WARN: {}: {err}", path.display());
            }
        }
    }

    // SPI ioctls (Linux UAPI)
    const SPI_IOC_WR_MODE: c_ulong = 0x4001_6b01;
    const SPI_IOC_WR_BITS_PER_WORD: c_ulong = 0x4001_6b03;
    const SPI_IOC_WR_MAX_SPEED_HZ: c_ulong = 0x4004_6b04;
    const SPI_IOC_MESSAGE_1: c_ulong = 0x4020_6b00;

    // DRM UAPI constants & ioctls (verified identical across x86_64/armhf Linux UAPI)
    const DRM_IOCTL_SET_MASTER: c_ulong = 0x0000_641e;
    const DRM_IOCTL_DROP_MASTER: c_ulong = 0x0000_641f;
    const DRM_IOCTL_MODE_GETRESOURCES: c_ulong = 0xc040_64a0;
    const DRM_IOCTL_MODE_SETCRTC: c_ulong = 0xc068_64a2;
    const DRM_IOCTL_MODE_GETENCODER: c_ulong = 0xc014_64a6;
    const DRM_IOCTL_MODE_GETCONNECTOR: c_ulong = 0xc050_64a7;
    const DRM_IOCTL_MODE_RMFB: c_ulong = 0xc004_64af;
    const DRM_IOCTL_MODE_CREATE_DUMB: c_ulong = 0xc020_64b2;
    const DRM_IOCTL_MODE_MAP_DUMB: c_ulong = 0xc010_64b3;
    const DRM_IOCTL_MODE_DESTROY_DUMB: c_ulong = 0xc004_64b4;
    const DRM_IOCTL_MODE_ADDFB2: c_ulong = 0xc068_64b8;
    const DRM_MODE_CONNECTED: u32 = 1;
    const DRM_MODE_CONNECTOR_LVDS: u32 = 7;
    const DRM_FORMAT_XRGB8888: u32 =
        (b'X' as u32) | ((b'R' as u32) << 8) | ((b'2' as u32) << 16) | ((b'4' as u32) << 24);

    // Linux termios constants (verified identical across ARM32/AArch64/x86_64 Linux UAPI)
    pub(super) const TCSANOW: c_int = 0;
    pub(super) const TCSAFLUSH: c_int = 2;
    pub(super) const INLCR: u32 = 0o000100;
    pub(super) const IGNCR: u32 = 0o000200;
    pub(super) const ICRNL: u32 = 0o000400;
    pub(super) const IXON: u32 = 0o002000;
    pub(super) const ISIG: u32 = 0o000001;
    pub(super) const ICANON: u32 = 0o000002;
    pub(super) const ECHO: u32 = 0o000010;
    pub(super) const ECHONL: u32 = 0o000100;
    pub(super) const VTIME: usize = 5;
    pub(super) const VMIN: usize = 6;
    const B230400: u32 = 0o010003;
    const CBAUD: u32 = 0o010017;
    const CSIZE: u32 = 0o000060;
    const CS8: u32 = 0o000060;
    const PARENB: u32 = 0o000400;
    const PARODD: u32 = 0o001000;
    const CSTOPB: u32 = 0o000100;
    const CLOCAL: u32 = 0o004000;
    const CREAD: u32 = 0o000200;
    const CRTSCTS: u32 = 0o20000000000;

    #[repr(C)]
    pub(super) struct PollFd {
        pub(super) fd: c_int,
        pub(super) events: i16,
        pub(super) revents: i16,
    }

    #[repr(C)]
    #[derive(Default)]
    struct SpiIocTransfer {
        tx_buf: u64,
        rx_buf: u64,
        len: u32,
        speed_hz: u32,
        delay_usecs: u16,
        bits_per_word: u8,
        cs_change: u8,
        tx_nbits: u8,
        rx_nbits: u8,
        word_delay_usecs: u8,
        pad: u8,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(super) struct Termios {
        pub(super) c_iflag: u32,
        pub(super) c_oflag: u32,
        pub(super) c_cflag: u32,
        pub(super) c_lflag: u32,
        c_line: u8,
        pub(super) c_cc: [u8; 32],
        c_ispeed: u32,
        c_ospeed: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeCardRes {
        fb_id_ptr: u64,
        crtc_id_ptr: u64,
        connector_id_ptr: u64,
        encoder_id_ptr: u64,
        count_fbs: u32,
        count_crtcs: u32,
        count_connectors: u32,
        count_encoders: u32,
        min_width: u32,
        max_width: u32,
        min_height: u32,
        max_height: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeModeInfo {
        clock: u32,
        hdisplay: u16,
        hsync_start: u16,
        hsync_end: u16,
        htotal: u16,
        hskew: u16,
        vdisplay: u16,
        vsync_start: u16,
        vsync_end: u16,
        vtotal: u16,
        vscan: u16,
        vrefresh: u32,
        flags: u32,
        type_: u32,
        name: [u8; 32],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeGetConnector {
        encoders_ptr: u64,
        modes_ptr: u64,
        props_ptr: u64,
        prop_values_ptr: u64,
        count_modes: u32,
        count_props: u32,
        count_encoders: u32,
        encoder_id: u32,
        connector_id: u32,
        connector_type: u32,
        connector_type_id: u32,
        connection: u32,
        mm_width: u32,
        mm_height: u32,
        subpixel: u32,
        pad: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeGetEncoder {
        encoder_id: u32,
        encoder_type: u32,
        crtc_id: u32,
        possible_crtcs: u32,
        possible_clones: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeCreateDumb {
        height: u32,
        width: u32,
        bpp: u32,
        flags: u32,
        handle: u32,
        pitch: u32,
        size: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeMapDumb {
        handle: u32,
        pad: u32,
        offset: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeDestroyDumb {
        handle: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeFbCmd2 {
        fb_id: u32,
        width: u32,
        height: u32,
        pixel_format: u32,
        flags: u32,
        handles: [u32; 4],
        pitches: [u32; 4],
        offsets: [u32; 4],
        modifier: [u64; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeCrtc {
        set_connectors_ptr: u64,
        count_connectors: u32,
        crtc_id: u32,
        fb_id: u32,
        x: u32,
        y: u32,
        gamma_size: u32,
        mode_valid: u32,
        mode: DrmModeModeInfo,
    }

    const AT_FDCWD: c_int = -100;
    const S_IFCHR: u32 = 0o020_000;
    const S_IFBLK: u32 = 0o060_000;
    const EEXIST: i32 = 17;

    #[cfg(target_arch = "arm")]
    const SYS_MKNODAT: c_long = 324;
    #[cfg(target_arch = "x86_64")]
    const SYS_MKNODAT: c_long = 259;
    #[cfg(target_arch = "aarch64")]
    const SYS_MKNODAT: c_long = 33;

    pub(super) fn mknodat_and_verify(
        dev_path: &Path,
        kind: SysfsDevKind,
        major: u32,
        minor: u32,
        expected_dev: u64,
    ) -> Result<(), String> {
        let kind_lbl = kind.label();
        let cpath = CString::new(dev_path.to_string_lossy().as_bytes())
            .map_err(|_| format!("invalid {kind_lbl} device path {}", dev_path.display()))?;
        let type_bits = match kind {
            SysfsDevKind::Block => S_IFBLK,
            SysfsDevKind::Char => S_IFCHR,
        };
        let mode: c_ulong = (type_bits | 0o600) as c_ulong;
        // SAFETY: Valid AT_FDCWD + NUL-terminated path + Linux-encoded dev_t.
        let rc = unsafe {
            syscall(
                SYS_MKNODAT,
                AT_FDCWD as c_long,
                cpath.as_ptr(),
                mode,
                expected_dev as c_ulong,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(EEXIST) {
                return Err(format!(
                    "mknodat({}, {kind_lbl} {major}:{minor}) failed: {err}",
                    dev_path.display()
                ));
            }
        }

        let meta = fs::symlink_metadata(dev_path)
            .map_err(|e| format!("post-mknod stat {} failed: {e}", dev_path.display()))?;
        let matches_kind = match kind {
            SysfsDevKind::Block => meta.file_type().is_block_device(),
            SysfsDevKind::Char => meta.file_type().is_char_device(),
        };
        if meta.file_type().is_symlink() || !matches_kind {
            return Err(format!(
                "{} is not a non-symlink {kind_lbl} device after mknodat",
                dev_path.display()
            ));
        }
        if meta.rdev() != expected_dev {
            return Err(format!(
                "{} rdev mismatch after mknodat (got {:#x}, expected {:#x} for {major}:{minor})",
                dev_path.display(),
                meta.rdev(),
                expected_dev
            ));
        }
        Ok(())
    }

    unsafe extern "C" {
        fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
        fn syscall(num: c_long, ...) -> c_long;
        #[cfg(target_env = "musl")]
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        #[cfg(not(target_env = "musl"))]
        fn mmap64(
            addr: *mut c_void,
            length: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, length: usize) -> c_int;
        pub(super) fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
        fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        fn tcgetattr(fd: c_int, termios_p: *mut Termios) -> c_int;
        fn tcsetattr(fd: c_int, optional_actions: c_int, termios_p: *const Termios) -> c_int;
        fn mount(
            source: *const c_char,
            target: *const c_char,
            filesystemtype: *const c_char,
            mountflags: c_ulong,
            data: *const c_void,
        ) -> c_int;
        fn sync();
        #[cfg(not(all(target_pointer_width = "32", not(target_env = "musl"))))]
        fn statvfs(path: *const c_char, buf: *mut c_void) -> c_int;
        #[cfg(all(target_pointer_width = "32", not(target_env = "musl")))]
        fn statvfs64(path: *const c_char, buf: *mut c_void) -> c_int;
    }

    #[cfg(target_pointer_width = "64")]
    #[repr(C)]
    struct LinuxStatvfs {
        f_bsize: c_ulong,
        f_frsize: c_ulong,
        f_blocks: u64,
        f_bfree: u64,
        f_bavail: u64,
        f_files: u64,
        f_ffree: u64,
        f_favail: u64,
        f_fsid: c_ulong,
        f_flag: c_ulong,
        f_namemax: c_ulong,
        __f_spare: [c_int; 6],
    }

    #[cfg(target_pointer_width = "32")]
    #[repr(C)]
    struct LinuxStatvfs {
        f_bsize: c_ulong,
        f_frsize: c_ulong,
        f_blocks: u64,
        f_bfree: u64,
        f_bavail: u64,
        f_files: u64,
        f_ffree: u64,
        f_favail: u64,
        f_fsid: c_ulong,
        __f_unused: c_int,
        f_flag: c_ulong,
        f_namemax: c_ulong,
        __f_spare: [c_int; 6],
    }

    fn statvfs_free_bytes(dir: &Path) -> Option<u64> {
        let cpath = CString::new(dir.to_string_lossy().as_bytes()).ok()?;
        // SAFETY: Zeroed LinuxStatvfs matches target ARM32/64-bit statvfs64/statvfs ABI.
        let mut st: LinuxStatvfs = unsafe { std::mem::zeroed() };
        #[cfg(all(target_pointer_width = "32", not(target_env = "musl")))]
        let rc = unsafe { statvfs64(cpath.as_ptr(), (&mut st as *mut LinuxStatvfs).cast()) };
        #[cfg(not(all(target_pointer_width = "32", not(target_env = "musl"))))]
        let rc = unsafe { statvfs(cpath.as_ptr(), (&mut st as *mut LinuxStatvfs).cast()) };
        if rc != 0 {
            return None;
        }
        let unit = if st.f_frsize > 0 {
            st.f_frsize as u64
        } else {
            st.f_bsize as u64
        };
        Some(st.f_bavail.saturating_mul(unit))
    }

    /// Minimal pure-libc KMS dumb-buffer scanout (`800×480 XRGB8888`).
    struct DrmDumbDisplay {
        file: File,
        crtc_id: u32,
        conn_id: u32,
        mode: DrmModeModeInfo,
        handle: u32,
        fb_id: u32,
        pitch: usize,
        size: usize,
        map_ptr: *mut u8,
        modeset_done: bool,
        modeset_at: Option<Instant>,
    }

    impl DrmDumbDisplay {
        fn open(preferred: Option<&Path>) -> Result<Self, String> {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(p) = preferred {
                candidates.push(p.to_path_buf());
            } else {
                // Dynamically discover KMS nodes (prefer `imx-drm`, never hardcode card0!)
                let mut imx_nodes = Vec::new();
                let mut other_nodes = Vec::new();
                for idx in 0..8u8 {
                    let dev = PathBuf::from(format!("/dev/dri/card{idx}"));
                    if !dev.exists() {
                        continue;
                    }
                    let uevent = format!("/sys/class/drm/card{idx}/device/uevent");
                    if fs::read_to_string(&uevent)
                        .map(|s| s.contains("imx-drm"))
                        .unwrap_or(false)
                    {
                        imx_nodes.push(dev);
                    } else {
                        other_nodes.push(dev);
                    }
                }
                candidates.extend(imx_nodes);
                candidates.extend(other_nodes);
            }

            let mut best: Option<(File, bool, u32, u32, DrmModeModeInfo)> = None;
            for path in candidates {
                if let Some(found) = Self::probe_card(&path) {
                    let is_lvds = found.1;
                    best = Some(found);
                    if is_lvds {
                        break;
                    }
                }
            }
            let (file, _is_lvds, conn_id, crtc_id, mode) = best.ok_or_else(|| {
                "no connected DRM KMS display found (is imx-drm ready / DRM master free?)"
                    .to_string()
            })?;

            let fd = file.as_raw_fd();
            // SAFETY: Valid DRM fd; acquiring DRM master for dumb-buffer scanout.
            if unsafe { ioctl(fd, DRM_IOCTL_SET_MASTER) } != 0 {
                eprintln!(
                    "MZD_BOOT_DRM_WARN: DRM_IOCTL_SET_MASTER failed: {}",
                    std::io::Error::last_os_error()
                );
            }

            let mut create = DrmModeCreateDumb {
                width: SCREEN_W as u32,
                height: SCREEN_H as u32,
                bpp: 32,
                ..Default::default()
            };
            // SAFETY: Valid DRM fd and correctly sized UAPI struct.
            if unsafe { ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &mut create) } != 0 {
                return Err("DRM_IOCTL_MODE_CREATE_DUMB failed".to_string());
            }

            let pitch = create.pitch as usize;
            let size = create.size as usize;
            if pitch < SCREEN_W * 4 || (pitch % 4) != 0 || size < pitch * SCREEN_H {
                let mut d = DrmModeDestroyDumb {
                    handle: create.handle,
                };
                unsafe {
                    let _ = ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
                }
                return Err(format!(
                    "invalid DRM dumb buffer geometry (pitch={pitch}, size={size})"
                ));
            }

            let mut fb = DrmModeFbCmd2 {
                width: SCREEN_W as u32,
                height: SCREEN_H as u32,
                pixel_format: DRM_FORMAT_XRGB8888,
                handles: [create.handle, 0, 0, 0],
                pitches: [create.pitch, 0, 0, 0],
                ..Default::default()
            };
            // SAFETY: Valid DRM fd and initialized DrmModeFbCmd2.
            if unsafe { ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &mut fb) } != 0 {
                let mut d = DrmModeDestroyDumb {
                    handle: create.handle,
                };
                unsafe {
                    let _ = ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
                }
                return Err("DRM_IOCTL_MODE_ADDFB2 failed".to_string());
            }

            let mut map_req = DrmModeMapDumb {
                handle: create.handle,
                pad: 0,
                offset: 0,
            };
            // SAFETY: Valid DRM fd and handle.
            if unsafe { ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &mut map_req) } != 0 {
                let mut fb_id = fb.fb_id;
                let mut d = DrmModeDestroyDumb {
                    handle: create.handle,
                };
                unsafe {
                    let _ = ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut fb_id);
                    let _ = ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
                }
                return Err("DRM_IOCTL_MODE_MAP_DUMB failed".to_string());
            }

            // SAFETY: Valid GEM dumb offset passed as 64-bit off_t (critical on 32-bit ARMv7!).
            #[cfg(target_env = "musl")]
            let ptr = unsafe {
                mmap(
                    ptr::null_mut(),
                    size,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    fd,
                    map_req.offset as i64,
                )
            };
            #[cfg(not(target_env = "musl"))]
            let ptr = unsafe {
                mmap64(
                    ptr::null_mut(),
                    size,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    fd,
                    map_req.offset as i64,
                )
            };
            if ptr == MAP_FAILED {
                let mut fb_id = fb.fb_id;
                let mut d = DrmModeDestroyDumb {
                    handle: create.handle,
                };
                unsafe {
                    let _ = ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut fb_id);
                    let _ = ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
                }
                return Err("mmap64 DRM dumb buffer failed".to_string());
            }

            Ok(Self {
                file,
                crtc_id,
                conn_id,
                mode,
                handle: create.handle,
                fb_id: fb.fb_id,
                pitch,
                size,
                map_ptr: ptr as *mut u8,
                modeset_done: false,
                modeset_at: None,
            })
        }

        fn modeset_at(&self) -> Option<Instant> {
            self.modeset_at
        }

        fn probe_card(path: &Path) -> Option<(File, bool, u32, u32, DrmModeModeInfo)> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(O_NOFOLLOW | O_CLOEXEC)
                .open(path)
                .ok()?;
            let fd = file.as_raw_fd();
            let mut res = DrmModeCardRes::default();
            if unsafe { ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res) } != 0
                || res.count_connectors == 0
                || res.count_crtcs == 0
            {
                return None;
            }
            let mut conns = vec![0u32; res.count_connectors as usize];
            let mut crtcs = vec![0u32; res.count_crtcs as usize];
            let mut encs = vec![0u32; res.count_encoders.max(1) as usize];
            let mut fbs = vec![0u32; res.count_fbs.max(1) as usize];
            res.connector_id_ptr = conns.as_mut_ptr() as u64;
            res.crtc_id_ptr = crtcs.as_mut_ptr() as u64;
            res.encoder_id_ptr = encs.as_mut_ptr() as u64;
            res.fb_id_ptr = fbs.as_mut_ptr() as u64;
            if unsafe { ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res) } != 0 {
                return None;
            }

            let mut best: Option<(bool, u32, u32, DrmModeModeInfo)> = None;
            for &cid in &conns {
                let mut c = DrmModeGetConnector {
                    connector_id: cid,
                    ..Default::default()
                };
                if unsafe { ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut c) } != 0
                    || c.connection != DRM_MODE_CONNECTED
                    || c.count_modes == 0
                {
                    continue;
                }
                let mut modes = vec![DrmModeModeInfo::default(); c.count_modes as usize];
                let mut c_encs = vec![0u32; c.count_encoders.max(1) as usize];
                let mut props = vec![0u32; c.count_props.max(1) as usize];
                let mut prop_vals = vec![0u64; c.count_props.max(1) as usize];
                c.modes_ptr = modes.as_mut_ptr() as u64;
                c.encoders_ptr = c_encs.as_mut_ptr() as u64;
                c.props_ptr = props.as_mut_ptr() as u64;
                c.prop_values_ptr = prop_vals.as_mut_ptr() as u64;
                if unsafe { ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut c) } != 0 {
                    continue;
                }

                let mut crtc_id = crtcs[0];
                let enc_id = if c.encoder_id != 0 {
                    c.encoder_id
                } else {
                    c_encs[0]
                };
                if enc_id != 0 {
                    let mut e = DrmModeGetEncoder {
                        encoder_id: enc_id,
                        ..Default::default()
                    };
                    if unsafe { ioctl(fd, DRM_IOCTL_MODE_GETENCODER, &mut e) } == 0 {
                        if e.crtc_id != 0 {
                            crtc_id = e.crtc_id;
                        } else if e.possible_crtcs != 0 {
                            for (idx, &cand) in crtcs.iter().enumerate() {
                                if (e.possible_crtcs & (1u32 << idx)) != 0 {
                                    crtc_id = cand;
                                    break;
                                }
                            }
                        }
                    }
                }
                let is_lvds = c.connector_type == DRM_MODE_CONNECTOR_LVDS;
                best = Some((is_lvds, cid, crtc_id, modes[0]));
                if is_lvds {
                    break;
                }
            }
            let (is_lvds, cid, crtc_id, mode) = best?;
            Some((file, is_lvds, cid, crtc_id, mode))
        }

        fn present(
            &mut self,
            canvas: &Canvas,
            wake_lvds_on_first_frame: bool,
        ) -> Result<(), String> {
            let row_bytes = SCREEN_W * 4;
            for y in 0..SCREEN_H {
                let src = &canvas.pixels[y * SCREEN_W..(y + 1) * SCREEN_W];
                // SAFETY: `self.map_ptr` covers `self.size >= self.pitch * SCREEN_H` bytes.
                unsafe {
                    let dst = self.map_ptr.add(y * self.pitch);
                    ptr::copy_nonoverlapping(src.as_ptr() as *const u8, dst, row_bytes);
                }
            }
            if !self.modeset_done {
                let conn = self.conn_id;
                let mut crtc = DrmModeCrtc {
                    set_connectors_ptr: (&conn as *const u32) as u64,
                    count_connectors: 1,
                    crtc_id: self.crtc_id,
                    fb_id: self.fb_id,
                    x: 0,
                    y: 0,
                    gamma_size: 0,
                    mode_valid: 1,
                    mode: self.mode,
                };
                // SAFETY: Valid DRM fd, connector pointer, and mode info.
                if unsafe { ioctl(self.file.as_raw_fd(), DRM_IOCTL_MODE_SETCRTC, &mut crtc) } != 0 {
                    return Err("DRM_IOCTL_MODE_SETCRTC failed".to_string());
                }
                self.modeset_done = true;
                self.modeset_at = Some(Instant::now());
                if wake_lvds_on_first_frame {
                    // Wait 100 ms for MAX9259 GMSL pixel-clock lock after IPU/LDB modeset reset
                    // before firing HDCP-off + wake (prevents warm-kexec RGB HDCP confetti snow).
                    thread::sleep(Duration::from_millis(LVDS_GMSL_SETTLE_MS));
                    wake_lvds_backlight_write_only(LVDS_BRIGHTNESS_WAKE_SAFE);
                }
            }
            Ok(())
        }
    }

    impl Drop for DrmDumbDisplay {
        fn drop(&mut self) {
            let fd = self.file.as_raw_fd();
            // SAFETY: Valid mapped pointer, fb_id, and dumb handle owned by self.
            unsafe {
                let _ = munmap(self.map_ptr as *mut c_void, self.size);
                let mut fb_id = self.fb_id;
                let _ = ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut fb_id);
                let mut d = DrmModeDestroyDumb {
                    handle: self.handle,
                };
                let _ = ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
                let _ = ioctl(fd, DRM_IOCTL_DROP_MASTER);
            }
        }
    }

    pub(super) struct StandaloneMenuGuard {
        pub(super) usb_mount_dir: Option<PathBuf>,
        _drm_display: Option<DrmDumbDisplay>,
        pub(super) fb0_display: Option<crate::fbdev::Fb0Display>,
    }

    enum StandaloneDisplay {
        Drm(DrmDumbDisplay),
        Fb0 {
            display: crate::fbdev::Fb0Display,
            modeset_at: Option<Instant>,
        },
    }

    impl StandaloneDisplay {
        fn open(
            cfg: &StandaloneMenuConfig,
            existing_fb0: Option<crate::fbdev::Fb0Display>,
        ) -> Result<Self, String> {
            match cfg.display_backend {
                MenuDisplayBackend::Drm => {
                    Ok(Self::Drm(DrmDumbDisplay::open(cfg.drm_device.as_deref())?))
                }
                MenuDisplayBackend::Fb0 => {
                    let disp = match existing_fb0 {
                        Some(d) if d.is_active() => d,
                        _ => crate::fbdev::Fb0Display::open_best_effort(),
                    };
                    if !disp.is_active() {
                        return Err(
                            "failed to open /dev/fb0 for Stage 2 menu (device absent or unsupported geometry)"
                                .to_string(),
                        );
                    }
                    Ok(Self::Fb0 {
                        display: disp,
                        modeset_at: None,
                    })
                }
            }
        }

        fn modeset_at(&self) -> Option<Instant> {
            match self {
                Self::Drm(d) => d.modeset_at(),
                Self::Fb0 { modeset_at, .. } => *modeset_at,
            }
        }

        fn present(
            &mut self,
            canvas: &Canvas,
            wake_lvds_on_first_frame: bool,
        ) -> Result<(), String> {
            match self {
                Self::Drm(d) => d.present(canvas, wake_lvds_on_first_frame),
                Self::Fb0 {
                    display,
                    modeset_at,
                } => {
                    display.present_canvas(canvas);
                    if wake_lvds_on_first_frame && modeset_at.is_none() {
                        // Match silicon-proven Stock 3.0.35 IPU1/LDB clock settle + MAX9259
                        // `LVDS Powerdown` (`gpio148`) HIGH release + 100 ms GMSL lock before
                        // Pass 1 37 B wake.
                        thread::sleep(Duration::from_millis(120));
                        release_lvds_pwrdwn_gpio_best_effort();
                        thread::sleep(Duration::from_millis(LVDS_GMSL_SETTLE_MS));
                        wake_lvds_backlight_write_only(LVDS_BRIGHTNESS_WAKE_SAFE);
                        *modeset_at = Some(Instant::now());
                    }
                    Ok(())
                }
            }
        }
    }

    impl Drop for StandaloneMenuGuard {
        fn drop(&mut self) {
            if let Some(ref dir) = self.usb_mount_dir {
                umount2_detach_best_effort(dir);
            }
        }
    }

    /// Open `/dev/ttymxc0` strictly write-only (`230400 8E1`, `CREAD=0`) — NEVER polls touch!
    fn open_lvds_tx_only() -> Result<File, String> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(O_NOCTTY | O_NOFOLLOW | O_CLOEXEC)
            .open("/dev/ttymxc0")
            .map_err(|e| format!("open /dev/ttymxc0: {e}"))?;
        let fd = file.as_raw_fd();
        let mut tio = Termios::default();
        // SAFETY: Valid TTY fd and initialized Termios struct.
        if unsafe { tcgetattr(fd, &mut tio) } == 0 {
            tio.c_iflag = 0;
            tio.c_oflag = 0;
            tio.c_lflag = 0;
            tio.c_cflag = (tio.c_cflag & !(CSIZE | PARODD | CSTOPB | CRTSCTS | CBAUD | CREAD))
                | CS8
                | PARENB
                | CLOCAL
                | B230400;
            tio.c_ispeed = B230400;
            tio.c_ospeed = B230400;
            if unsafe { tcsetattr(fd, TCSANOW, &tio) } != 0 {
                eprintln!(
                    "MZD_BOOT_LVDS_TTY_WARN: tcsetattr /dev/ttymxc0 failed: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
        Ok(file)
    }

    fn write_lvds_frame_best_effort(fd: RawFd, frame: &[u8], tag: &str) {
        // SAFETY: Valid open write-only TTY fd and bounded slice.
        let n = unsafe { write(fd, frame.as_ptr() as *const c_void, frame.len()) };
        if n < 0 {
            eprintln!(
                "MZD_BOOT_LVDS_TX_WARN: {tag} write failed: {}",
                std::io::Error::last_os_error()
            );
        } else if (n as usize) != frame.len() {
            eprintln!(
                "MZD_BOOT_LVDS_TX_WARN: {tag} short write ({n}/{})",
                frame.len()
            );
        }
    }

    /// 37-byte write-only LVDS cold-wake + brightness on `/dev/ttymxc0` (`230400 8E1`).
    /// Strictly `O_WRONLY` (`CREAD=0`) — NEVER reads UART1 or polls touchscreen!
    /// Uses 4 × 10 ms inter-frame delays (40 ms total) so the VIP SPI / `DO_WDI` loop is never
    /// blocked > 50 ms.
    fn wake_lvds_backlight_write_only(brightness_level: u16) {
        let file = match open_lvds_tx_only() {
            Ok(f) => f,
            Err(e) => {
                eprintln!("MZD_BOOT_LVDS_TTY_WARN: wake skipped ({e})");
                return;
            }
        };
        let fd = file.as_raw_fd();
        let brightness_cmd = encode_lvds_brightness_cmd(brightness_level);
        let frames: [&[u8]; 5] = [
            &LVDS_SER_HDCP_OFF_CMD,
            &LVDS_DESER_HDCP_OFF_CMD,
            &LVDS_DESER_AUTO_RESET_CMD,
            &LVDS_NORMAL_MODE_CMD,
            &brightness_cmd,
        ];
        for (idx, f) in frames.iter().enumerate() {
            write_lvds_frame_best_effort(fd, f, "wake");
            if idx + 1 < frames.len() {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// Send an 11-byte write-only LVDS brightness adjustment frame (`0x0118` / `0x00e0` day/night).
    fn send_lvds_brightness_write_only(level: u16) {
        let file = match open_lvds_tx_only() {
            Ok(f) => f,
            Err(e) => {
                eprintln!("MZD_BOOT_LVDS_TTY_WARN: brightness skipped ({e})");
                return;
            }
        };
        let cmd = encode_lvds_brightness_cmd(level);
        write_lvds_frame_best_effort(file.as_raw_fd(), &cmd, "brightness");
    }

    /// Blank LVDS cleanly (`PWM = 0` + 8 ms settle + Stock `LVDS_SLEEP_MODE_CMD` mode 6 + 8 ms
    /// settle) before DRM teardown, `WDOG1` reset, or kexec handover so the MAX9259/panel stays
    /// pitch dark with zero pulsing static or backlight linger.
    pub(super) fn blank_lvds_backlight_write_only_linux() {
        let file = match open_lvds_tx_only() {
            Ok(f) => f,
            Err(e) => {
                crate::diag_log::log_stderr(&format!(
                    "MZD_BOOT_LVDS_TTY_WARN: blank skipped ({e})"
                ));
                return;
            }
        };
        let fd = file.as_raw_fd();
        write_lvds_frame_best_effort(fd, &LVDS_BACKLIGHT_BLANK_CMD, "blank");
        thread::sleep(Duration::from_millis(8));
        write_lvds_frame_best_effort(fd, &LVDS_SLEEP_MODE_CMD, "sleep");
        thread::sleep(Duration::from_millis(8));
    }

    pub(super) fn remount_p3_mountpoint_linux(
        mnt: &Path,
        rw: bool,
        sync_io: bool,
    ) -> Result<(), String> {
        let ctgt = CString::new(mnt.to_string_lossy().as_bytes())
            .map_err(|_| format!("invalid mountpoint path {}", mnt.display()))?;
        let mut flags = MS_REMOUNT | MS_NOSUID | MS_NODEV | MS_NOATIME | MS_NODIRATIME;
        if !rw {
            flags |= MS_RDONLY;
        }
        if sync_io {
            flags |= MS_SYNCHRONOUS;
        }
        // SAFETY: Valid NUL-terminated target mountpoint path with MS_REMOUNT flag.
        let rc = unsafe { mount(ptr::null(), ctgt.as_ptr(), ptr::null(), flags, ptr::null()) };
        if rc != 0 {
            return Err(format!(
                "mount(MS_REMOUNT, {}, rw={rw}, sync={sync_io}) failed: {}",
                mnt.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    pub(super) fn sync_filesystems_linux() {
        // SAFETY: Standard POSIX/Linux sync(2) takes no arguments and cannot fail.
        unsafe {
            sync();
        }
    }

    fn release_lvds_pwrdwn_gpio_best_effort() {
        match set_lvds_pwrdwn_gpio(true) {
            Ok(dir) => {
                let name = dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("gpio148");
                crate::diag_log::log_stderr(&format!("MZD_BOOT_LVDS_PWRDWN: high ({name})"));
            }
            Err(e) => {
                crate::diag_log::log_stderr(&format!(
                    "MZD_BOOT_LVDS_PWRDWN_WARN: high failed: {e}"
                ));
            }
        }
    }

    fn ensure_stock_wdi_disable_high_best_effort() {
        if let Err(e) = set_sysfs_gpio_output(HW_WDI_DISABLE_GPIO, &HW_WDI_DISABLE_ALIASES, true) {
            eprintln!("MZD_BOOT_WDI_DISABLE_WARN: high failed: {e}");
        }
    }

    fn authorize_usb_devices_best_effort() {
        let Ok(rd) = fs::read_dir("/sys/bus/usb/devices") else {
            return;
        };
        for entry in rd.flatten() {
            let dir = entry.path();
            for fname in ["authorized_default", "authorized"] {
                let p = dir.join(fname);
                if p.exists()
                    && fs::read_to_string(&p)
                        .map(|s| s.trim() != "1")
                        .unwrap_or(true)
                {
                    if let Err(e) = fs::write(&p, b"1\n") {
                        eprintln!("MZD_BOOT_USB_AUTH_WARN: {}: {e}", p.display());
                    }
                }
            }
        }
    }

    fn kick_hw_wdi() {
        static LOGGED_WDI_WARN: AtomicBool = AtomicBool::new(false);
        if let Err(e) = kick_hw_wdi_at(Path::new("/sys/class/gpio")) {
            if !LOGGED_WDI_WARN.swap(true, Ordering::Relaxed) {
                eprintln!("MZD_BOOT_WDI_WARN: {e}");
            }
        }
    }

    fn ensure_gpio_input(gpio: u32, aliases: &[&str]) {
        let root = Path::new("/sys/class/gpio");
        let dir = match find_exported_sysfs_gpio_dir(root, aliases, gpio) {
            Some(d) => d,
            None => {
                let payload = format!("{gpio}\n");
                let _ = write_existing_sysfs_attr(&root.join("export"), payload.as_bytes());
                match find_exported_sysfs_gpio_dir(root, aliases, gpio) {
                    Some(d) => d,
                    None => {
                        eprintln!("MZD_BOOT_GPIO_IN_WARN: gpio{gpio} missing after export");
                        return;
                    }
                }
            }
        };
        let dir_attr = dir.join("direction");
        if dir_attr.exists() {
            if let Err(e) = write_existing_sysfs_attr(&dir_attr, b"in\n") {
                eprintln!("MZD_BOOT_GPIO_IN_WARN: {}: {e}", dir.display());
            }
        }
    }

    fn is_reverse_gpio_engaged() -> bool {
        super::is_reverse_gpio_engaged()
    }

    struct VipSpiDevice {
        file: File,
    }

    impl VipSpiDevice {
        fn open() -> Result<Self, String> {
            validate_vip_spi_dev(VIP_SPI_DEV)?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(O_NOFOLLOW | O_CLOEXEC)
                .open(VIP_SPI_DEV)
                .map_err(|e| format!("open {VIP_SPI_DEV}: {e}"))?;
            let fd = file.as_raw_fd();
            let mode = VIP_SPI_MODE;
            let bits: u8 = 8;
            let speed = VIP_SPI_SPEED_HZ;
            // SAFETY: Valid spidev fd and correctly sized UAPI pointers.
            unsafe {
                if ioctl(fd, SPI_IOC_WR_MODE, &mode) < 0 {
                    return Err(format!(
                        "SPI_IOC_WR_MODE({mode}) on {VIP_SPI_DEV} failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                if ioctl(fd, SPI_IOC_WR_BITS_PER_WORD, &bits) < 0 {
                    return Err(format!(
                        "SPI_IOC_WR_BITS_PER_WORD({bits}) on {VIP_SPI_DEV} failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                if ioctl(fd, SPI_IOC_WR_MAX_SPEED_HZ, &speed) < 0 {
                    return Err(format!(
                        "SPI_IOC_WR_MAX_SPEED_HZ({speed}) on {VIP_SPI_DEV} failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }
            Ok(Self { file })
        }

        fn xfer(
            &self,
            tx: &[u8; VIP_FRAME_LEN],
            rx: &mut [u8; VIP_FRAME_LEN],
            cs_change: u8,
        ) -> bool {
            let tr = SpiIocTransfer {
                tx_buf: tx.as_ptr() as u64,
                rx_buf: rx.as_mut_ptr() as u64,
                len: VIP_FRAME_LEN as u32,
                speed_hz: VIP_SPI_SPEED_HZ,
                bits_per_word: 8,
                cs_change,
                ..Default::default()
            };
            // SAFETY: Valid spidev fd and 20-byte TX/RX buffers alive across ioctl.
            unsafe { ioctl(self.file.as_raw_fd(), SPI_IOC_MESSAGE_1, &tr) >= 0 }
        }
    }

    enum UsbProbeOutcome {
        Verified {
            info: Box<UsbBundleInfo>,
            recovered_stock_toob: Option<PathBuf>,
        },
        NotBundle,
        Cancelled,
    }

    enum UsbScanEvent {
        Inserted {
            info: Box<UsbBundleInfo>,
            recovered_stock_toob: Option<PathBuf>,
        },
        Removed,
    }

    struct UsbInFlight {
        dev: String,
        job: NonBlockingJob<UsbProbeOutcome>,
    }

    /// Live removable USB `/dev/sd*` scanner (read-only mount, ignores music/charging USBs).
    /// Runs slow USB 2.0 `mount()` + SHA-256 `verify_os_bundle_cancellable()` + optional stock
    /// TOOB staging asynchronously on a cancellable background worker so the Commander UI loop
    /// experiences **0 ms** scroll/input stall.
    pub(super) struct LiveUsbScanner {
        mount_dir: PathBuf,
        mounted_dev: Option<String>,
        ignored_devs: Vec<String>,
        current_bundle: Option<UsbBundleInfo>,
        in_flight: Option<UsbInFlight>,
    }

    impl LiveUsbScanner {
        fn new() -> Self {
            // Prefer root-owned `/run/mzd-boot/usb` (fall back to `/tmp/mzd-boot-usb` only if
            // `/run` is absent/non-writable); `prepare_mount_dir()` verifies symlink-free before mount.
            let mount_dir = if Path::new("/run").is_dir() {
                PathBuf::from("/run/mzd-boot/usb")
            } else {
                PathBuf::from("/tmp/mzd-boot-usb")
            };
            Self {
                mount_dir,
                mounted_dev: None,
                ignored_devs: Vec::new(),
                current_bundle: None,
                in_flight: None,
            }
        }

        fn prepare_mount_dir(&self) -> bool {
            if let Some(parent) = self.mount_dir.parent() {
                if let Ok(meta) = fs::symlink_metadata(parent) {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return false;
                    }
                }
            }
            if let Ok(meta) = fs::symlink_metadata(&self.mount_dir) {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return false;
                }
                return true;
            }
            if fs::create_dir_all(&self.mount_dir).is_err() {
                return false;
            }
            fs::symlink_metadata(&self.mount_dir)
                .map(|m| !m.file_type().is_symlink() && m.is_dir())
                .unwrap_or(false)
        }

        fn list_removable_usb_parts() -> Vec<String> {
            let mut parts = Vec::new();
            let Ok(rd) = fs::read_dir("/sys/block") else {
                return parts;
            };
            let mut disks: Vec<String> = rd
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with("sd") && n.len() <= 4)
                .collect();
            disks.sort();
            for disk in disks {
                let rem_path = format!("/sys/block/{disk}/removable");
                if fs::read_to_string(&rem_path)
                    .map(|s| s.trim() == "1")
                    .unwrap_or(false)
                {
                    // Skip empty card-reader slots (e.g., `Generic Ultra HS-COMBO` with size == 0)
                    // so we never materialize or cache-ignore empty slots on CONFIG_DEVTMPFS=n.
                    let size_sectors = fs::read_to_string(format!("/sys/block/{disk}/size"))
                        .ok()
                        .and_then(|s| s.trim().parse::<u64>().ok());
                    if size_sectors == Some(0) {
                        continue;
                    }
                    let mut found_part = false;
                    for p in 1..=4u8 {
                        let cand = format!("/dev/{disk}{p}");
                        let sysfs_dev = format!("/sys/block/{disk}/{disk}{p}/dev");
                        match ensure_dev_node_from_sysfs(
                            Path::new(&cand),
                            Path::new(&sysfs_dev),
                            SysfsDevKind::Block,
                        ) {
                            Ok(true) => {
                                parts.push(cand);
                                found_part = true;
                            }
                            Ok(false) => {}
                            Err(e) => {
                                eprintln!("MZD_BOOT_USB_DEV_ERR: {cand}: {e}");
                            }
                        }
                    }
                    if !found_part {
                        let whole = format!("/dev/{disk}");
                        let sysfs_dev = format!("/sys/block/{disk}/dev");
                        match ensure_dev_node_from_sysfs(
                            Path::new(&whole),
                            Path::new(&sysfs_dev),
                            SysfsDevKind::Block,
                        ) {
                            Ok(true) => parts.push(whole),
                            Ok(false) => {}
                            Err(e) => {
                                eprintln!("MZD_BOOT_USB_DEV_ERR: {whole}: {e}");
                            }
                        }
                    }
                }
            }
            parts
        }

        fn unmount_current(&mut self) {
            if self.mounted_dev.take().is_some() {
                umount2_detach_best_effort(&self.mount_dir);
            }
            self.current_bundle = None;
        }

        /// Transfer ownership of the active USB mountpoint and block device out of this scanner
        /// so `Drop` does not unmount it before the caller executes `TryUsb` / `InstallUsb`.
        pub(super) fn take_mount_dir_and_dev(&mut self) -> Option<(PathBuf, String)> {
            self.mounted_dev
                .take()
                .map(|dev| (self.mount_dir.clone(), dev))
        }

        #[cfg(test)]
        pub(super) fn for_test_with_mounted(mount_dir: PathBuf, dev: &str) -> Self {
            Self {
                mount_dir,
                mounted_dev: Some(dev.to_string()),
                ignored_devs: Vec::new(),
                current_bundle: None,
                in_flight: None,
            }
        }

        fn is_busy(&self) -> bool {
            self.in_flight.is_some()
        }

        fn mounted_dev(&self) -> Option<&str> {
            self.mounted_dev.as_deref()
        }

        fn mount_dir(&self) -> &Path {
            &self.mount_dir
        }

        fn probe_usb_partition_blocking(
            worker: KeepaliveWorkerToken,
            dev: &str,
            mount_dir: &Path,
            stock_toob_fallback_dst: Option<&Path>,
            cancel: &AtomicBool,
        ) -> UsbProbeOutcome {
            if cancel.load(Ordering::Relaxed) {
                return UsbProbeOutcome::Cancelled;
            }
            let Ok(csrc) = CString::new(dev.as_bytes()) else {
                eprintln!("MZD_BOOT_USB_MOUNT_SKIP: dev={dev} (invalid device path)");
                return UsbProbeOutcome::NotBundle;
            };
            let Ok(ctgt) = CString::new(mount_dir.to_string_lossy().as_bytes()) else {
                eprintln!("MZD_BOOT_USB_MOUNT_SKIP: dev={dev} (invalid mount dir)");
                return UsbProbeOutcome::NotBundle;
            };
            let mut mounted = false;
            let mut mount_errs = Vec::new();
            for fstype in ["vfat", "ext4"] {
                if cancel.load(Ordering::Relaxed) {
                    return UsbProbeOutcome::Cancelled;
                }
                let Ok(cfs) = CString::new(fstype) else {
                    continue;
                };
                // SAFETY: Valid NUL-terminated strings; strictly read-only mount flags.
                let rc = unsafe {
                    mount(
                        csrc.as_ptr(),
                        ctgt.as_ptr(),
                        cfs.as_ptr(),
                        MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC,
                        ptr::null(),
                    )
                };
                if rc == 0 {
                    mounted = true;
                    break;
                }
                mount_errs.push(format!("{fstype}={}", std::io::Error::last_os_error()));
            }
            if !mounted {
                crate::diag_log::log_stderr(&format!(
                    "MZD_BOOT_USB_MOUNT_SKIP: dev={dev} ({})",
                    mount_errs.join(", ")
                ));
                return UsbProbeOutcome::NotBundle;
            }
            if cancel.load(Ordering::Relaxed) {
                umount2_detach_best_effort(mount_dir);
                return UsbProbeOutcome::Cancelled;
            }
            let cand_root = mount_dir.to_path_buf();
            let cand_sub = mount_dir.join("boot");
            let t0 = Instant::now();
            let verified = verify_os_bundle_cancellable(&cand_root, cancel)
                .map(|r| (cand_root, r))
                .or_else(|root_err| {
                    if matches!(root_err, KexecError::Cancelled) {
                        return Err(root_err);
                    }
                    if cand_sub.join("cmu-boot.toml").is_file() {
                        verify_os_bundle_cancellable(&cand_sub, cancel).map(|r| (cand_sub, r))
                    } else {
                        Err(root_err)
                    }
                });
            let elapsed_ms = t0.elapsed().as_millis();
            match verified {
                Ok((dir, rep)) => {
                    if cancel.load(Ordering::Relaxed) {
                        umount2_detach_best_effort(mount_dir);
                        return UsbProbeOutcome::Cancelled;
                    }
                    crate::diag_log::log_stderr(&format!(
                        "MZD_BOOT_USB_VERIFIED: dev={} name={} ms={}",
                        dev, rep.name, elapsed_ms
                    ));
                    let recovered_stock_toob = stock_toob_fallback_dst
                        .and_then(|dst| stage_usb_stock_toob_fallback_blocking(worker, &dir, dst));
                    if cancel.load(Ordering::Relaxed) {
                        umount2_detach_best_effort(mount_dir);
                        return UsbProbeOutcome::Cancelled;
                    }
                    let two_stage = match (
                        rep.stage1_bin_path,
                        rep.stage1_bin_sha256,
                        rep.stage1_version,
                        rep.stage2_overlay_path,
                        rep.stage2_overlay_sha256,
                    ) {
                        (Some(s1_rel), Some(s1_sha), Some(s1_ver), Some(s2_rel), Some(s2_sha)) => {
                            Some(crate::state::TwoStageBundleInfo {
                                stage1_bin_path: dir.join(s1_rel),
                                stage1_bin_sha256: s1_sha,
                                stage1_version: s1_ver,
                                stage2_overlay_path: dir.join(s2_rel),
                                stage2_overlay_sha256: s2_sha,
                                slot_initramfs_path: rep.slot_initramfs_path.map(|p| dir.join(p)),
                                slot_initramfs_sha256: rep.slot_initramfs_sha256,
                            })
                        }
                        _ => None,
                    };
                    UsbProbeOutcome::Verified {
                        info: Box::new(UsbBundleInfo {
                            bundle_dir: dir.clone(),
                            id: rep.id,
                            name: rep.name,
                            version: rep.version,
                            kernel_path: dir.join(&rep.kernel_path),
                            kernel_sha256: rep.kernel_sha256.to_string(),
                            dtb_path: dir.join(&rep.dtb_path),
                            dtb_sha256: rep.dtb_sha256.to_string(),
                            initramfs_path: rep.initramfs_path.map(|p| dir.join(p)),
                            initramfs_sha256: rep.initramfs_sha256.map(|d| d.to_string()),
                            two_stage,
                            rootfs_tar_sha256: rep.rootfs_tar_sha256.map(|d| d.to_string()),
                            cmdline: rep.cmdline,
                            bundled_mzd_boot_sha256: rep.mzd_boot_payload_sha256,
                            bundled_mzd_boot_version: rep.mzd_boot_version,
                            install_tips: load_optional_install_tips(&dir),
                        }),
                        recovered_stock_toob,
                    }
                }
                Err(KexecError::Cancelled) => {
                    crate::diag_log::log_stderr(&format!(
                        "MZD_BOOT_USB_VERIFY_CANCELLED: dev={} ms={}",
                        dev, elapsed_ms
                    ));
                    umount2_detach_best_effort(mount_dir);
                    UsbProbeOutcome::Cancelled
                }
                Err(err) => {
                    crate::diag_log::log_stderr(&format!(
                        "MZD_BOOT_USB_VERIFY_ERR: dev={} ms={} err={}",
                        dev, elapsed_ms, err
                    ));
                    // Not a valid OS USB stick (e.g. music/charging) -> immediately unmount!
                    umount2_detach_best_effort(mount_dir);
                    UsbProbeOutcome::NotBundle
                }
            }
        }

        fn apply_outcome(
            &mut self,
            dev: String,
            outcome: Result<UsbProbeOutcome, String>,
        ) -> (Option<UsbScanEvent>, bool) {
            match outcome {
                Ok(UsbProbeOutcome::Verified {
                    info,
                    recovered_stock_toob,
                }) => {
                    self.mounted_dev = Some(dev);
                    self.current_bundle = Some((*info).clone());
                    (
                        Some(UsbScanEvent::Inserted {
                            info,
                            recovered_stock_toob,
                        }),
                        false,
                    )
                }
                Ok(UsbProbeOutcome::NotBundle) => {
                    self.ignored_devs.push(dev);
                    (None, true)
                }
                Ok(UsbProbeOutcome::Cancelled) => (None, false),
                Err(worker_err) => {
                    eprintln!("MZD_BOOT_USB_VERIFY_WORKER_ERR: dev={dev} err={worker_err}");
                    // Clean up RCU-safely if worker panicked post-mount.
                    umount2_detach_best_effort(&self.mount_dir);
                    self.ignored_devs.push(dev);
                    (None, true)
                }
            }
        }

        /// Strictly non-blocking check on an in-flight USB worker (`0` blocking waits, `0` sysfs
        /// reads). Returns `(event, probe_next_immediately)`.
        fn try_collect_in_flight(&mut self) -> (Option<UsbScanEvent>, bool) {
            let Some(mut active) = self.in_flight.take() else {
                return (None, false);
            };
            match active.job.try_take() {
                None => {
                    self.in_flight = Some(active);
                    (None, false)
                }
                Some(outcome) => self.apply_outcome(active.dev, outcome),
            }
        }

        /// Non-blocking scan step: collects any completed job, detects unplug of an active USB
        /// mount, and (when `allow_spawn` is true and idle) spawns at most ONE background probe
        /// job before returning immediately with **0 ms** UI stall.
        fn poll_nonblocking(
            &mut self,
            stock_toob_fallback_dst: Option<&Path>,
            allow_spawn: bool,
        ) -> (Option<UsbScanEvent>, bool) {
            let (ev, probe_next) = self.try_collect_in_flight();
            if ev.is_some() || self.in_flight.is_some() {
                return (ev, probe_next);
            }

            let parts = Self::list_removable_usb_parts();
            self.ignored_devs.retain(|d| parts.contains(d));

            if let Some(ref active) = self.mounted_dev {
                if !parts.contains(active) {
                    self.unmount_current();
                    return (Some(UsbScanEvent::Removed), false);
                }
            }
            if self.current_bundle.is_some() || !allow_spawn {
                return (None, false);
            }
            if !self.prepare_mount_dir() {
                return (None, false);
            }

            for dev in parts {
                if self.ignored_devs.contains(&dev) {
                    continue;
                }
                let dev_owned = dev.clone();
                let mount_dir_owned = self.mount_dir.clone();
                let fallback_owned = stock_toob_fallback_dst.map(Path::to_path_buf);
                match spawn_blocking_io_job("mzd-usb-io", move |worker, cancel| {
                    Self::probe_usb_partition_blocking(
                        worker,
                        &dev_owned,
                        &mount_dir_owned,
                        fallback_owned.as_deref(),
                        &cancel,
                    )
                }) {
                    Ok(job) => {
                        self.in_flight = Some(UsbInFlight { dev, job });
                    }
                    Err(e) => {
                        eprintln!("MZD_BOOT_USB_VERIFY_WORKER_ERR: dev={dev} err={e}");
                        self.ignored_devs.push(dev);
                    }
                }
                break;
            }
            (None, false)
        }

        /// Synchronous keepalive-fed USB scan (used strictly pre-paint on `ConfirmInstall`
        /// direct-entry settle and `check_early_boot_trigger_linux`, never inside the live UI
        /// event loop).
        fn poll_with_keepalive<K: FnMut()>(
            &mut self,
            stock_toob_fallback_dst: Option<&Path>,
            mut keepalive: K,
        ) -> Option<UsbScanEvent> {
            let parts = Self::list_removable_usb_parts();
            self.ignored_devs.retain(|d| parts.contains(d));

            if let Some(ref active) = self.mounted_dev {
                if !parts.contains(active) {
                    self.unmount_current();
                    return Some(UsbScanEvent::Removed);
                }
            }
            if self.current_bundle.is_some() {
                return None;
            }
            if !self.prepare_mount_dir() {
                return None;
            }

            for dev in parts {
                if self.ignored_devs.contains(&dev) {
                    continue;
                }
                let dev_owned = dev.clone();
                let mount_dir_owned = self.mount_dir.clone();
                let fallback_owned = stock_toob_fallback_dst.map(Path::to_path_buf);
                let job = match spawn_blocking_io_job("mzd-usb-io", move |worker, cancel| {
                    Self::probe_usb_partition_blocking(
                        worker,
                        &dev_owned,
                        &mount_dir_owned,
                        fallback_owned.as_deref(),
                        &cancel,
                    )
                }) {
                    Ok(job) => job,
                    Err(worker_err) => {
                        eprintln!("MZD_BOOT_USB_VERIFY_WORKER_ERR: dev={dev} err={worker_err}");
                        self.ignored_devs.push(dev);
                        continue;
                    }
                };
                let outcome =
                    job.join_with_keepalive(false, Duration::from_millis(40), &mut keepalive);
                let (ev, _) = self.apply_outcome(dev, outcome);
                if ev.is_some() {
                    return ev;
                }
            }
            None
        }

        /// Cooperatively cancel any in-flight USB probe worker, feed keepalive while joining, and
        /// unmount cleanly if the cancelled worker completed just before noticing cancellation.
        fn cancel_and_join_with_keepalive<K: FnMut()>(&mut self, keepalive: K) {
            if let Some(active) = self.in_flight.take() {
                let res =
                    active
                        .job
                        .join_with_keepalive(true, Duration::from_millis(40), keepalive);
                if matches!(res, Ok(UsbProbeOutcome::Verified { .. }) | Err(_)) {
                    umount2_detach_best_effort(&self.mount_dir);
                }
            }
        }
    }

    impl Drop for LiveUsbScanner {
        fn drop(&mut self) {
            if let Some(active) = self.in_flight.take() {
                let res = active
                    .job
                    .join_with_keepalive(true, Duration::from_millis(10), || {});
                if matches!(res, Ok(UsbProbeOutcome::Verified { .. }) | Err(_)) {
                    umount2_detach_best_effort(&self.mount_dir);
                }
            }
            self.unmount_current();
        }
    }

    pub(super) fn check_early_boot_trigger_linux(
        probe_ms: u64,
    ) -> Result<(bool, Option<UsbBundleInfo>), String> {
        // 1. Instant removable USB check (< 0.2 ms when no /sys/block/sd* exists; keeps DO_WDI fed
        //    on slow USB sticks while verifying!)
        let mut scanner = LiveUsbScanner::new();
        let mut last_wdi = Instant::now();
        let usb_ev = scanner.poll_with_keepalive(None, || {
            let now = Instant::now();
            if now.saturating_duration_since(last_wdi) >= Duration::from_millis(350) {
                kick_hw_wdi();
                last_wdi = now;
            }
        });
        if let Some(UsbScanEvent::Inserted { info, .. }) = usb_ev {
            // Unmount cleanly here; menu will remount on entry.
            return Ok((true, Some(*info)));
        }

        // 2. Fast VIP SPI Back-held check (zero DRM touched!)
        let vip_irq =
            VipIrqPin::open_at(Path::new("/sys/class/gpio"), VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
        let Ok(spi) = VipSpiDevice::open() else {
            return Ok((false, None));
        };
        let mut link = VipMenuLink::new();
        let mut events = Vec::new();
        let mut rx = [0u8; VIP_FRAME_LEN];
        let deadline = Instant::now() + Duration::from_millis(probe_ms);
        let max_instant = if vip_irq.is_asserted() { 32 } else { 10 };

        // Send verified live-silicon minimal handshake (`0x0002` + `0x0160` + `0x0030`) so VIP
        // enables RX edge-only Commander Back (`0x00b3 [0x01]` / dev `0x009b [0x01]`) events.
        link.enqueue_early_probe_handshake();
        let mut xfers = 0usize;
        loop {
            let (tx, sd) = link.next_tx_frame();
            if spi.xfer(&tx, &mut rx, link.cs_change) {
                link.on_rx_frame(&rx, sd, &mut events);
            }
            xfers += 1;
            if link.back_pressed_seen {
                return Ok((true, None));
            }
            if probe_ms == 0 {
                if xfers >= max_instant && !vip_irq.is_asserted() {
                    break;
                }
                if xfers >= 36 {
                    break;
                }
            } else if Instant::now() >= deadline {
                break;
            } else if !vip_irq.is_asserted() && tx == VIP_FRAME_IDLE {
                thread::sleep(Duration::from_millis(5));
            }
        }
        Ok((false, None))
    }

    pub(super) fn run_hosted_usb_prompt_drm(
        state: &mut MenuState,
        drm_device: Option<&Path>,
    ) -> Result<u8, String> {
        let mut disp = DrmDumbDisplay::open(drm_device)?;
        let mut canvas = Canvas::new();
        render_menu(state, &mut canvas);
        disp.present(&canvas, false)?; // mzdd owns LVDS backlight in hosted mode!

        let stdin_fd: RawFd = 0;
        // SAFETY: Standard fcntl F_GETFL/F_SETFL on stdin fd 0.
        unsafe {
            let flags = fcntl(stdin_fd, F_GETFL);
            if flags >= 0 {
                let _ = fcntl(stdin_fd, F_SETFL, flags | O_NONBLOCK);
            }
        }

        let mut buf = [0u8; 32];
        loop {
            let mut pfd = PollFd {
                fd: stdin_fd,
                events: POLLIN,
                revents: 0,
            };
            // SAFETY: Valid stack PollFd.
            let prc = unsafe { poll(&mut pfd, 1, 250) };
            if prc < 0 {
                continue;
            }
            if prc == 0 {
                continue;
            }
            if (pfd.revents & (POLLHUP | POLLERR)) != 0 && (pfd.revents & POLLIN) == 0 {
                return Ok(EXIT_PREEMPTED);
            }
            if (pfd.revents & POLLIN) != 0 {
                // SAFETY: Valid stack buffer and stdin fd.
                let n = unsafe { read(stdin_fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
                if n == 0 {
                    return Ok(EXIT_PREEMPTED);
                }
                if n > 0 {
                    let mut dirty = false;
                    for &b in &buf[..n as usize] {
                        if let Some(ev) = parse_stdin_key_byte(b) {
                            let act = state.handle_input(ev);
                            dirty = true;
                            if let Some(code) = prompt_action_to_exit_code(&act) {
                                return Ok(code);
                            }
                        }
                    }
                    if dirty {
                        render_menu(state, &mut canvas);
                        disp.present(&canvas, false)?;
                    }
                }
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ProbeScratchResult {
        Ready,
        InsufficientSpace,
        UnsupportedFs(UnsupportedFsKind),
        WriteProtected,
        NotSuitable,
        Busy,
    }

    fn sniff_dev_unsupported_fs(dev: &str) -> Option<UnsupportedFsKind> {
        let mut f = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_CLOEXEC)
            .open(dev)
            .ok()?;
        let mut buf = [0u8; 512];
        f.read_exact(&mut buf).ok()?;
        sniff_unsupported_fs_magic(&buf)
    }

    pub(super) fn probe_dir_rw_min_bytes(dir: &Path, min_free_bytes: u64) -> bool {
        let enough_space = statvfs_free_bytes(dir)
            .map(|b| b >= min_free_bytes)
            .unwrap_or(false);
        if !enough_space {
            return false;
        }
        use std::io::Write;
        let probe = dir.join(format!(".mzd-boot-probe.{}", std::process::id()));
        let _ = fs::remove_file(&probe);
        let w_ok = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .and_then(|mut f| {
                f.write_all(&[0xA5u8; 512])?;
                f.sync_all()
            })
            .is_ok();
        let _ = fs::remove_file(&probe);
        w_ok
    }

    struct ScratchInFlight {
        dev: String,
        kind: ScratchMedia,
        is_active_usb: bool,
        job: NonBlockingJob<ProbeScratchResult>,
    }

    /// Live removable USB/SD scratch scanner for Option 2A Uninstall (`>= 3 GiB` free + write-test,
    /// detecting RO/exFAT/NTFS/low-space SD cards explicitly so the driver gets clear guidance and
    /// coordinating cleanly with `LiveUsbScanner`'s RO mount so an inserted OS USB stick never hits `-EBUSY`).
    /// Strictly non-blocking (`try_recv()`) and gated strictly to `Screen::ConfirmUninstall`.
    pub(super) struct LiveScratchScanner {
        mount_dir: PathBuf,
        pub(super) ready_dev: Option<(String, ScratchMedia)>,
        pub(super) rejected_devs: Vec<(String, Option<ScratchIssue>)>,
        pub(super) busy_backoff: Vec<(String, Instant)>,
        pub(super) last_issue: Option<ScratchIssue>,
        in_flight: Option<ScratchInFlight>,
    }

    impl LiveScratchScanner {
        const MIN_FREE_BYTES: u64 = 3 * 1024 * 1024 * 1024;
        const BUSY_BACKOFF: Duration = Duration::from_secs(2);

        pub(super) fn new() -> Self {
            let mount_dir = if Path::new("/run").is_dir() {
                PathBuf::from("/run/mzd-boot/scratch")
            } else {
                PathBuf::from("/tmp/mzd-boot-scratch")
            };
            Self {
                mount_dir,
                ready_dev: None,
                rejected_devs: Vec::new(),
                busy_backoff: Vec::new(),
                last_issue: None,
                in_flight: None,
            }
        }

        fn prepare_mount_dir(&self) -> bool {
            if let Some(parent) = self.mount_dir.parent() {
                if let Ok(meta) = fs::symlink_metadata(parent) {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return false;
                    }
                }
            }
            if let Ok(meta) = fs::symlink_metadata(&self.mount_dir) {
                return !meta.file_type().is_symlink() && meta.is_dir();
            }
            if fs::create_dir_all(&self.mount_dir).is_err() {
                return false;
            }
            fs::symlink_metadata(&self.mount_dir)
                .map(|m| !m.file_type().is_symlink() && m.is_dir())
                .unwrap_or(false)
        }

        fn list_removable_parts() -> Vec<(String, ScratchMedia, bool)> {
            let mut out = Vec::new();
            let Ok(rd) = fs::read_dir("/sys/block") else {
                return out;
            };
            let mut disks: Vec<String> = rd
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with("sd") && n.len() <= 4)
                .collect();
            disks.sort();
            for disk in disks {
                let rem = fs::read_to_string(format!("/sys/block/{disk}/removable"))
                    .map(|s| s.trim() == "1")
                    .unwrap_or(false);
                if !rem {
                    continue;
                }
                // Skip empty card-reader slots (e.g. `Generic Ultra HS-COMBO` with no SD inserted -> size == 0).
                let size_sectors = fs::read_to_string(format!("/sys/block/{disk}/size"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                if size_sectors == 0 {
                    continue;
                }
                let ro = fs::read_to_string(format!("/sys/block/{disk}/ro"))
                    .map(|s| s.trim() == "1")
                    .unwrap_or(true);
                let vendor = fs::read_to_string(format!("/sys/block/{disk}/device/vendor"))
                    .unwrap_or_default();
                let model = fs::read_to_string(format!("/sys/block/{disk}/device/model"))
                    .unwrap_or_default();
                let kind = classify_removable_scratch_kind(&vendor, &model);
                let mut found = false;
                for p in 1..=4u8 {
                    let cand = format!("/dev/{disk}{p}");
                    let sysfs_dev = format!("/sys/block/{disk}/{disk}{p}/dev");
                    match ensure_dev_node_from_sysfs(
                        Path::new(&cand),
                        Path::new(&sysfs_dev),
                        SysfsDevKind::Block,
                    ) {
                        Ok(true) => {
                            out.push((cand, kind, ro));
                            found = true;
                        }
                        Ok(false) => {}
                        Err(e) => {
                            eprintln!("MZD_BOOT_SCRATCH_DEV_ERR: {cand}: {e}");
                        }
                    }
                }
                if !found {
                    let whole = format!("/dev/{disk}");
                    let sysfs_dev = format!("/sys/block/{disk}/dev");
                    match ensure_dev_node_from_sysfs(
                        Path::new(&whole),
                        Path::new(&sysfs_dev),
                        SysfsDevKind::Block,
                    ) {
                        Ok(true) => out.push((whole, kind, ro)),
                        Ok(false) => {}
                        Err(e) => {
                            eprintln!("MZD_BOOT_SCRATCH_DEV_ERR: {whole}: {e}");
                        }
                    }
                }
            }
            out
        }

        /// Probe an already-RO-mounted OS USB mountpoint cleanly without triggering `-EBUSY`:
        /// checks `statvfs` free space while RO first, then performs a brief `MS_REMOUNT` rw ->
        /// 512 B create+write+fsync+unlink -> unconditional `MS_REMOUNT | MS_RDONLY`.
        fn probe_already_mounted_ro_3gib(existing_mount: &Path) -> ProbeScratchResult {
            let enough_space = statvfs_free_bytes(existing_mount)
                .map(|b| b >= Self::MIN_FREE_BYTES)
                .unwrap_or(false);
            if !enough_space {
                return ProbeScratchResult::InsufficientSpace;
            }
            let Ok(ctgt) = CString::new(existing_mount.to_string_lossy().as_bytes()) else {
                return ProbeScratchResult::NotSuitable;
            };
            // SAFETY: Valid NUL-terminated mountpoint; strictly brief MS_REMOUNT rw for 512 B probe.
            let rw_rc = unsafe {
                mount(
                    ptr::null(),
                    ctgt.as_ptr(),
                    ptr::null(),
                    MS_REMOUNT | MS_NOSUID | MS_NODEV | MS_NOEXEC,
                    ptr::null(),
                )
            };
            if rw_rc != 0 {
                return ProbeScratchResult::WriteProtected;
            }
            let ok = probe_dir_rw_min_bytes(existing_mount, Self::MIN_FREE_BYTES);
            // Always restore strictly read-only mount immediately!
            // SAFETY: Valid NUL-terminated mountpoint.
            unsafe {
                let _ = mount(
                    ptr::null(),
                    ctgt.as_ptr(),
                    ptr::null(),
                    MS_REMOUNT | MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC,
                    ptr::null(),
                );
            }
            if ok {
                ProbeScratchResult::Ready
            } else {
                ProbeScratchResult::WriteProtected
            }
        }

        fn probe_rw_3gib_at(
            _worker: KeepaliveWorkerToken,
            mount_dir: &Path,
            dev: &str,
            active_usb_mount: Option<(&str, &Path)>,
        ) -> ProbeScratchResult {
            if let Some((usb_dev, usb_dir)) = active_usb_mount {
                if usb_dev == dev {
                    return Self::probe_already_mounted_ro_3gib(usb_dir);
                }
            }
            let Ok(csrc) = CString::new(dev.as_bytes()) else {
                return ProbeScratchResult::NotSuitable;
            };
            let Ok(ctgt) = CString::new(mount_dir.to_string_lossy().as_bytes()) else {
                return ProbeScratchResult::NotSuitable;
            };
            let mut mounted = false;
            let mut saw_ebusy = false;
            for fstype in ["vfat", "ext4"] {
                let Ok(cfs) = CString::new(fstype) else {
                    continue;
                };
                // SAFETY: Valid NUL-terminated strings; brief RW mount strictly for statvfs + probe.
                let rc = unsafe {
                    mount(
                        csrc.as_ptr(),
                        ctgt.as_ptr(),
                        cfs.as_ptr(),
                        MS_NOSUID | MS_NODEV | MS_NOEXEC,
                        ptr::null(),
                    )
                };
                if rc == 0 {
                    mounted = true;
                    break;
                }
                if std::io::Error::last_os_error().raw_os_error() == Some(EBUSY_ERRNO) {
                    saw_ebusy = true;
                }
            }
            if !mounted {
                if saw_ebusy {
                    return ProbeScratchResult::Busy;
                }
                if let Some(fs_kind) = sniff_dev_unsupported_fs(dev) {
                    return ProbeScratchResult::UnsupportedFs(fs_kind);
                }
                return ProbeScratchResult::NotSuitable;
            }

            let enough_space = statvfs_free_bytes(mount_dir)
                .map(|b| b >= Self::MIN_FREE_BYTES)
                .unwrap_or(false);
            let res = if !enough_space {
                ProbeScratchResult::InsufficientSpace
            } else if probe_dir_rw_min_bytes(mount_dir, Self::MIN_FREE_BYTES) {
                ProbeScratchResult::Ready
            } else {
                ProbeScratchResult::WriteProtected
            };

            // Always unmount immediately so user files stay completely safe!
            umount2_detach_best_effort(mount_dir);
            res
        }

        fn is_busy(&self) -> bool {
            self.in_flight.is_some()
        }

        fn active_dev(&self) -> Option<&str> {
            self.ready_dev.as_ref().map(|(d, _)| d.as_str())
        }

        fn emit_updated_issue(&mut self, out: &mut Vec<MenuInput>) {
            let next_issue = self.rejected_devs.iter().filter_map(|(_, iss)| *iss).next();
            if next_issue != self.last_issue {
                self.last_issue = next_issue;
                out.push(MenuInput::ScratchIssueChanged(next_issue));
            }
        }

        fn apply_probe_result(
            &mut self,
            dev: String,
            kind: ScratchMedia,
            is_active_usb: bool,
            outcome: Result<ProbeScratchResult, String>,
            out: &mut Vec<MenuInput>,
        ) -> bool {
            let probe_res = match outcome {
                Ok(res) => res,
                Err(worker_err) => {
                    eprintln!("MZD_BOOT_SCRATCH_PROBE_WORKER_ERR: dev={dev} err={worker_err}");
                    if !is_active_usb {
                        umount2_detach_best_effort(&self.mount_dir);
                    }
                    ProbeScratchResult::NotSuitable
                }
            };
            match probe_res {
                ProbeScratchResult::Ready => {
                    self.ready_dev = Some((dev, kind));
                    self.last_issue = None;
                    out.push(MenuInput::ScratchMediaChanged(Some(kind)));
                    false
                }
                ProbeScratchResult::UnsupportedFs(fs_kind) => {
                    let issue = (kind == ScratchMedia::SdCard).then_some(match fs_kind {
                        UnsupportedFsKind::Exfat => ScratchIssue::ExfatSd,
                        UnsupportedFsKind::Ntfs => ScratchIssue::NtfsSd,
                        UnsupportedFsKind::Unformatted => ScratchIssue::UnformattedSd,
                    });
                    self.rejected_devs.push((dev, issue));
                    self.emit_updated_issue(out);
                    true
                }
                ProbeScratchResult::InsufficientSpace => {
                    let issue =
                        (kind == ScratchMedia::SdCard).then_some(ScratchIssue::InsufficientSpaceSd);
                    self.rejected_devs.push((dev, issue));
                    self.emit_updated_issue(out);
                    true
                }
                ProbeScratchResult::WriteProtected => {
                    let issue = (kind == ScratchMedia::SdCard).then_some(ScratchIssue::ReadOnlySd);
                    self.rejected_devs.push((dev, issue));
                    self.emit_updated_issue(out);
                    true
                }
                ProbeScratchResult::NotSuitable => {
                    self.rejected_devs.push((dev, None));
                    self.emit_updated_issue(out);
                    true
                }
                ProbeScratchResult::Busy => {
                    // Never permanently blacklist a transiently busy device; back off 2 s.
                    let until = Instant::now() + Self::BUSY_BACKOFF;
                    self.busy_backoff.retain(|(d, _)| d != &dev);
                    self.busy_backoff.push((dev, until));
                    true
                }
            }
        }

        /// Strictly non-blocking check on an in-flight scratch probe worker (`0` blocking waits).
        /// Returns `true` if a non-Ready result arrived so the next candidate can start promptly.
        fn try_collect_in_flight(&mut self, out: &mut Vec<MenuInput>) -> bool {
            let Some(mut active) = self.in_flight.take() else {
                return false;
            };
            match active.job.try_take() {
                None => {
                    self.in_flight = Some(active);
                    false
                }
                Some(outcome) => self.apply_probe_result(
                    active.dev,
                    active.kind,
                    active.is_active_usb,
                    outcome,
                    out,
                ),
            }
        }

        /// Strictly non-blocking scratch probe step (spawns at most ONE background worker and
        /// returns immediately with **0 ms** UI stall).
        fn poll_nonblocking(
            &mut self,
            active_usb_mount: Option<(&str, &Path)>,
            out: &mut Vec<MenuInput>,
        ) {
            let _ = self.try_collect_in_flight(out);
            if self.in_flight.is_some() {
                return;
            }

            let now = Instant::now();
            let parts = Self::list_removable_parts();
            self.rejected_devs
                .retain(|(d, _)| parts.iter().any(|(p, _, _)| p == d));
            self.busy_backoff
                .retain(|(d, until)| *until > now && parts.iter().any(|(p, _, _)| p == d));

            if let Some((ref active_dev, _)) = self.ready_dev {
                if !parts.iter().any(|(p, _, ro)| p == active_dev && !ro) {
                    self.ready_dev = None;
                    out.push(MenuInput::ScratchMediaChanged(None));
                } else {
                    return;
                }
            }

            for (dev, kind, ro) in &parts {
                if self.rejected_devs.iter().any(|(d, _)| d == dev)
                    || self.busy_backoff.iter().any(|(d, _)| d == dev)
                {
                    continue;
                }
                if *ro {
                    let issue = (*kind == ScratchMedia::SdCard).then_some(ScratchIssue::ReadOnlySd);
                    self.rejected_devs.push((dev.clone(), issue));
                    continue;
                }
                let is_active_usb = active_usb_mount
                    .map(|(usb_dev, _)| usb_dev == dev.as_str())
                    .unwrap_or(false);
                if !is_active_usb && !self.prepare_mount_dir() {
                    self.rejected_devs.push((dev.clone(), None));
                    continue;
                }
                let mount_dir_owned = self.mount_dir.clone();
                let dev_owned = dev.clone();
                let active_usb_owned =
                    active_usb_mount.map(|(d, p)| (d.to_string(), p.to_path_buf()));
                match spawn_blocking_io_job("mzd-scratch-io", move |worker, _cancel| {
                    let active_ref = active_usb_owned
                        .as_ref()
                        .map(|(d, p)| (d.as_str(), p.as_path()));
                    Self::probe_rw_3gib_at(worker, &mount_dir_owned, &dev_owned, active_ref)
                }) {
                    Ok(job) => {
                        self.in_flight = Some(ScratchInFlight {
                            dev: dev.clone(),
                            kind: *kind,
                            is_active_usb,
                            job,
                        });
                        break;
                    }
                    Err(e) => {
                        eprintln!("MZD_BOOT_SCRATCH_PROBE_WORKER_ERR: dev={dev} err={e}");
                        self.rejected_devs.push((dev.clone(), None));
                    }
                }
            }

            // Pick the highest-priority SD card issue (if any) so ConfirmUninstall can explain why.
            self.emit_updated_issue(out);
        }

        fn clear_cached_state(&mut self) {
            self.ready_dev = None;
            self.rejected_devs.clear();
            self.busy_backoff.clear();
            self.last_issue = None;
        }

        pub(super) fn reset_on_leave_confirm_uninstall<K: FnMut()>(&mut self, keepalive: K) {
            self.cancel_and_join_with_keepalive(keepalive);
            self.clear_cached_state();
        }

        fn cancel_and_join_with_keepalive<K: FnMut()>(&mut self, keepalive: K) {
            if let Some(active) = self.in_flight.take() {
                let res =
                    active
                        .job
                        .join_with_keepalive(true, Duration::from_millis(40), keepalive);
                if res.is_err() && !active.is_active_usb {
                    umount2_detach_best_effort(&self.mount_dir);
                }
            }
        }
    }

    impl Drop for LiveScratchScanner {
        fn drop(&mut self) {
            if let Some(active) = self.in_flight.take() {
                let res = active
                    .job
                    .join_with_keepalive(true, Duration::from_millis(10), || {});
                if res.is_err() && !active.is_active_usb {
                    umount2_detach_best_effort(&self.mount_dir);
                }
            }
        }
    }

    type DiagFlushJobResult = (Result<crate::diag_log::FlushOutcome, String>, Vec<String>);

    /// Non-blocking ~5 s periodic USB diagnostic log flusher (`mzd-drive-logs/mzd-boot.log`).
    /// Strictly opt-in (`MZD_DRIVE_DIAG` regular non-symlink file on a removable FAT32 USB drive),
    /// runs off the VIP SPI Commander thread via [`NonBlockingJob`], and stays mutually exclusive
    /// with `LiveUsbScanner` and `LiveScratchScanner`.
    struct LiveDiagLogFlusher {
        ignored_devs: Vec<String>,
        in_flight: Option<NonBlockingJob<DiagFlushJobResult>>,
    }

    impl LiveDiagLogFlusher {
        fn new() -> Self {
            Self {
                ignored_devs: Vec::new(),
                in_flight: None,
            }
        }

        fn is_busy(&self) -> bool {
            self.in_flight.is_some()
        }

        fn try_collect_in_flight(&mut self) {
            let Some(mut job) = self.in_flight.take() else {
                return;
            };
            match job.try_take() {
                None => self.in_flight = Some(job),
                Some(Ok((res, updated_ignored))) => {
                    self.ignored_devs = updated_ignored;
                    if let Err(err) = res {
                        // Use plain eprintln! (never record_line) so warnings cannot self-feed!
                        eprintln!("MZD_BOOT_DIAG_LOG_WARN: {err}");
                    }
                }
                Some(Err(worker_err)) => {
                    eprintln!("MZD_BOOT_DIAG_LOG_WORKER_ERR: {worker_err}");
                }
            }
        }

        fn poll_nonblocking(&mut self, active_usb_mount: Option<(&str, &Path)>) {
            self.try_collect_in_flight();
            if self.in_flight.is_some() || !crate::diag_log::has_pending_bytes() {
                return;
            }
            let active_owned = active_usb_mount.map(|(d, p)| (d.to_string(), p.to_path_buf()));
            let mut ignored_owned = self.ignored_devs.clone();
            match spawn_blocking_io_job("mzd-diag-log", move |_worker, _cancel| {
                let mut skip_dev: Option<String> = None;
                if let Some((ref dev, ref mnt)) = active_owned {
                    skip_dev = Some(dev.clone());
                    if !ignored_owned.iter().any(|d| d == dev) {
                        match crate::diag_log::flush_to_existing_ro_mount(mnt) {
                            Ok(crate::diag_log::FlushOutcome::Written { bytes, rotated }) => {
                                return (
                                    Ok(crate::diag_log::FlushOutcome::Written { bytes, rotated }),
                                    ignored_owned,
                                );
                            }
                            Ok(crate::diag_log::FlushOutcome::NothingToWrite) => {
                                return (
                                    Ok(crate::diag_log::FlushOutcome::NothingToWrite),
                                    ignored_owned,
                                );
                            }
                            Ok(crate::diag_log::FlushOutcome::NotArmed) => {
                                ignored_owned.push(dev.clone());
                            }
                            Err(e) => return (Err(e), ignored_owned),
                        }
                    }
                }
                let res = crate::diag_log::flush_to_any_armed_usb_blocking(
                    skip_dev.as_deref(),
                    Some(&mut ignored_owned),
                );
                (res, ignored_owned)
            }) {
                Ok(job) => self.in_flight = Some(job),
                Err(e) => eprintln!("MZD_BOOT_DIAG_LOG_WORKER_ERR: {e}"),
            }
        }

        fn join_with_keepalive<K: FnMut()>(&mut self, keepalive: K) {
            if let Some(job) = self.in_flight.take() {
                match job.join_with_keepalive(true, Duration::from_millis(20), keepalive) {
                    Ok((res, updated_ignored)) => {
                        self.ignored_devs = updated_ignored;
                        if let Err(err) = res {
                            eprintln!("MZD_BOOT_DIAG_LOG_WARN: {err}");
                        }
                    }
                    Err(e) => eprintln!("MZD_BOOT_DIAG_LOG_WORKER_ERR: {e}"),
                }
            }
        }
    }

    impl Drop for LiveDiagLogFlusher {
        fn drop(&mut self) {
            if let Some(job) = self.in_flight.take() {
                let _ = job.join_with_keepalive(true, Duration::from_millis(10), || {});
            }
        }
    }

    /// RAII guard switching an input fd (stdin fd 0 in `--bench-stdin` mode) into non-blocking,
    /// non-canonical no-echo raw input and unconditionally restoring exact original termios and
    /// `O_NONBLOCK` file status flags on `Drop`.
    ///
    /// Strictly instantiated ONLY when `cfg.bench_stdin == true` (`mzd.bench=1`). Fails closed
    /// (disabling reads) if `O_NONBLOCK` cannot be enabled so a blocking `read()` can never starve
    /// the VIP SPI `0x0030` + `DO_WDI` keepalive loop.
    pub(super) struct BenchStdinGuard {
        fd: RawFd,
        restore_flags: Option<c_int>,
        orig_termios: Option<Termios>,
        is_tty: bool,
        decoder: BenchStdinDecoder,
        eof: bool,
    }

    impl BenchStdinGuard {
        fn enter_stdin() -> Self {
            Self::enter_fd(0)
        }

        pub(super) fn enter_fd(fd: RawFd) -> Self {
            // SAFETY: Standard fcntl F_GETFL/F_SETFL on an open file descriptor.
            let (nonblocking_ready, restore_flags) = unsafe {
                let flags = fcntl(fd, F_GETFL);
                if flags < 0 {
                    eprintln!(
                        "MZD_BOOT_BENCH_STDIN_ERR: fcntl(fd={fd}, F_GETFL) failed: {}",
                        std::io::Error::last_os_error()
                    );
                    (false, None)
                } else if (flags & O_NONBLOCK) != 0 {
                    (true, None)
                } else if fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0 {
                    (true, Some(flags))
                } else {
                    eprintln!(
                        "MZD_BOOT_BENCH_STDIN_ERR: fcntl(fd={fd}, F_SETFL, O_NONBLOCK) failed: {}",
                        std::io::Error::last_os_error()
                    );
                    (false, None)
                }
            };

            if !nonblocking_ready {
                return Self {
                    fd,
                    restore_flags: None,
                    orig_termios: None,
                    is_tty: false,
                    decoder: BenchStdinDecoder::new(),
                    eof: true,
                };
            }

            let mut tio = Termios::default();
            // SAFETY: Valid Termios pointer; non-TTY fds (pipes/devnull) cleanly return -1 ENOTTY.
            let tcget_rc = unsafe { tcgetattr(fd, &mut tio) };
            let is_tty = tcget_rc == 0;
            let orig_termios = if is_tty {
                let orig = tio;
                // Disable kernel CR/NL translation + software flow control (`IXON`, so stray 0x13
                // XOFF warm-kexec UART noise can never pause console TX!) and disable canonical /
                // echo / signal processing (`ISIG`). Use `TCSAFLUSH` to discard any stale pre-entry
                // UART RX noise bytes before entering the interactive menu.
                // Keep `VMIN = 1, VTIME = 0` so Linux `n_tty_read()` with `O_NONBLOCK` returns
                // `-1 EAGAIN` (never `0`) when the TTY buffer is empty.
                tio.c_iflag &= !(INLCR | IGNCR | ICRNL | IXON);
                tio.c_lflag &= !(ICANON | ECHO | ECHONL | ISIG);
                tio.c_cc[VMIN] = 1;
                tio.c_cc[VTIME] = 0;
                // SAFETY: Valid fd and modified copy of retrieved Termios (c_oflag preserved).
                if unsafe { tcsetattr(fd, TCSAFLUSH, &tio) } == 0 {
                    Some(orig)
                } else {
                    eprintln!(
                        "MZD_BOOT_BENCH_STDIN_ERR: tcsetattr(fd={fd}, TCSAFLUSH) failed: {}",
                        std::io::Error::last_os_error()
                    );
                    None
                }
            } else {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(ENOTTY_ERRNO) {
                    eprintln!("MZD_BOOT_BENCH_STDIN_WARN: tcgetattr(fd={fd}) failed: {err}");
                }
                None
            };

            Self {
                fd,
                restore_flags,
                orig_termios,
                is_tty,
                decoder: BenchStdinDecoder::new(),
                eof: false,
            }
        }

        /// True iff non-blocking input succeeded AND (for TTYs) raw `TCSAFLUSH` termios succeeded.
        pub(super) fn is_ready(&self) -> bool {
            !self.eof && (!self.is_tty || self.orig_termios.is_some())
        }

        pub(super) fn poll(&mut self, out: &mut Vec<MenuInput>, now: Instant) {
            if !self.eof {
                let mut buf = [0u8; 32];
                // Bounded drain (<= 256 B per 16 ms tick) so flooded UART cannot starve VIP SPI.
                for _ in 0..8 {
                    // SAFETY: Valid stack buffer and verified non-blocking fd.
                    let n = unsafe { read(self.fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
                    if n > 0 {
                        for &b in &buf[..n as usize] {
                            self.decoder.push_byte(b, now, out);
                        }
                        if (n as usize) < buf.len() {
                            break;
                        }
                    } else if n == 0 {
                        // Only latch permanent EOF on non-TTY streams (pipes / `/dev/null`).
                        // Never latch permanent EOF on a live serial TTY.
                        if !self.is_tty {
                            self.eof = true;
                        }
                        break;
                    } else {
                        match std::io::Error::last_os_error().raw_os_error() {
                            Some(EINTR_ERRNO) => continue,
                            Some(EAGAIN_ERRNO) => break,
                            _ => break,
                        }
                    }
                }
            }
            self.decoder.flush_timeout(now, out);
        }

        #[cfg(test)]
        pub(super) fn is_eof(&self) -> bool {
            self.eof
        }
    }

    impl Drop for BenchStdinGuard {
        fn drop(&mut self) {
            if let Some(ref orig_tio) = self.orig_termios {
                // SAFETY: Valid fd and exact original Termios saved on enter.
                unsafe {
                    let _ = tcsetattr(self.fd, TCSANOW, orig_tio);
                }
            }
            if let Some(orig_flags) = self.restore_flags {
                // SAFETY: Valid fd and exact original file status flags saved on enter.
                unsafe {
                    let _ = fcntl(self.fd, F_SETFL, orig_flags);
                }
            }
        }
    }

    fn apply_usb_scan_event(
        ev: UsbScanEvent,
        recovered_stock_toob: &mut Option<PathBuf>,
        state: &mut MenuState,
    ) -> MenuInput {
        match ev {
            UsbScanEvent::Inserted {
                info,
                recovered_stock_toob: staged,
            } => {
                if recovered_stock_toob.is_none() {
                    if let Some(path) = staged {
                        *recovered_stock_toob = Some(path);
                        state.allow_install = true;
                    }
                }
                MenuInput::UsbInserted(info)
            }
            UsbScanEvent::Removed => MenuInput::UsbRemoved,
        }
    }

    pub(super) fn run_standalone_menu_linux<F>(
        state: &mut MenuState,
        cfg: &StandaloneMenuConfig,
        existing_fb0: Option<crate::fbdev::Fb0Display>,
        mut on_default_changed: F,
    ) -> Result<StandaloneMenuOutcome, String>
    where
        F: FnMut(DefaultOsChoice) -> Result<(), String>,
    {
        crate::diag_log::init_session("mzd-boot-menu");
        let vip_irq =
            VipIrqPin::open_at(Path::new("/sys/class/gpio"), VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
        ensure_gpio_input(REVERSE_GPIO, &["Reverse"]);
        if cfg.display_backend == MenuDisplayBackend::Fb0 {
            ensure_stock_wdi_disable_high_best_effort();
            authorize_usb_devices_best_effort();
        }

        // Open VIP SPI + kick DO_WDI BEFORE any USB settle wait or DRM modeset so warm-Stock
        // active-mode (~7 s) watchdog stays continuously fed from t=0! Fail loudly on open error
        // (never silently swallow `/dev/spidev1.0` errors!).
        let spi = match VipSpiDevice::open() {
            Ok(dev) => Some(dev),
            Err(e) => {
                crate::diag_log::log_stderr(&format!("MZD_BOOT_VIP_OPEN_ERR: {e}"));
                None
            }
        };
        let mut link = VipMenuLink::new();
        link.enqueue_startup_handshake();
        link.enqueue_heartbeat();
        kick_hw_wdi();

        let mut last_hb = Instant::now();
        let mut last_wdi = Instant::now();
        let mut settle_discard_events = Vec::new();

        let pump_vip = |spi_opt: &Option<VipSpiDevice>,
                        link: &mut VipMenuLink,
                        last_wdi: &mut Instant,
                        last_hb: &mut Instant,
                        out_events: &mut Vec<MenuInput>|
         -> VipPumpStats {
            let now = Instant::now();
            if now.saturating_duration_since(*last_wdi) >= Duration::from_millis(350) {
                kick_hw_wdi();
                *last_wdi = now;
            }
            if now.saturating_duration_since(*last_hb) >= Duration::from_millis(850) {
                link.enqueue_heartbeat();
                *last_hb = now;
            }
            if let Some(ref dev) = spi_opt {
                pump_vip_burst(
                    link,
                    out_events,
                    VIP_PUMP_MAX_BURST,
                    vip_irq.is_open(),
                    |tx, rx, cs_change| dev.xfer(tx, rx, cs_change),
                    || vip_irq.is_asserted(),
                    thread::sleep,
                )
            } else {
                VipPumpStats::default()
            }
        };

        let mut scanner = LiveUsbScanner::new();
        let mut scratch_scanner = LiveScratchScanner::new();
        let mut diag_flusher = LiveDiagLogFlusher::new();
        let mut recovered_stock_toob: Option<PathBuf> = None;

        // Immediately pump startup VIP frames so active-mode watchdog gets an instant 0x0030.
        pump_vip(
            &spi,
            &mut link,
            &mut last_wdi,
            &mut last_hb,
            &mut settle_discard_events,
        );
        settle_discard_events.clear();

        if !cfg.skip_initial_screen_override {
            if cfg.initial_screen == InitialScreen::ConfirmInstall {
                // Bounded USB enumeration settle (~2 s default, up to 5 s) so newly-booted USB
                // sticks appear before first paint (going directly to `Install <Name>?` without
                // flashing Main Menu). Periodically re-authorize USB devices (~200 ms) on Stock
                // 3.0.35 Fb0 so hubs that finish enumerating mid-settle get authorized immediately!
                let settle_budget = Duration::from_millis(cfg.usb_settle_ms.min(5_000));
                let settle_start = Instant::now();
                let mut last_usb_auth = Instant::now();
                if cfg.display_backend == MenuDisplayBackend::Fb0 {
                    authorize_usb_devices_best_effort();
                }
                loop {
                    let now = Instant::now();
                    if cfg.display_backend == MenuDisplayBackend::Fb0
                        && now.saturating_duration_since(last_usb_auth)
                            >= Duration::from_millis(200)
                    {
                        authorize_usb_devices_best_effort();
                        last_usb_auth = now;
                    }
                    let fallback_dst = if recovered_stock_toob.is_none() {
                        cfg.stock_toob_fallback_dst.as_deref()
                    } else {
                        None
                    };
                    let usb_ev = scanner.poll_with_keepalive(fallback_dst, || {
                        pump_vip(
                            &spi,
                            &mut link,
                            &mut last_wdi,
                            &mut last_hb,
                            &mut settle_discard_events,
                        );
                        settle_discard_events.clear();
                    });
                    if let Some(ev) = usb_ev {
                        if let MenuInput::UsbInserted(info) =
                            apply_usb_scan_event(ev, &mut recovered_stock_toob, state)
                        {
                            state.usb = Some(*info);
                            break;
                        }
                    }
                    if now.saturating_duration_since(settle_start) >= settle_budget {
                        break;
                    }
                    pump_vip(
                        &spi,
                        &mut link,
                        &mut last_wdi,
                        &mut last_hb,
                        &mut settle_discard_events,
                    );
                    settle_discard_events.clear();
                    thread::sleep(Duration::from_millis(40));
                }
                state.apply_initial_screen(InitialScreen::ConfirmInstall);
            } else {
                // Paint Main / ConfirmRestore IMMEDIATELY (0 ms pre-paint USB/scratch block!):
                // LiveUsbScanner and (strictly on ConfirmUninstall) LiveScratchScanner launch
                // asynchronously on tick 0 via non-blocking `try_recv()` background workers.
                state.apply_initial_screen(cfg.initial_screen);
            }
        }

        let watched_disk = cfg
            .watch_removed_dev
            .as_deref()
            .and_then(block_disk_name_from_dev_path);
        let mut watched_media_removed = false;
        if let Some(ref disk) = watched_disk {
            if is_removable_disk_absent_or_empty(disk) {
                watched_media_removed = true;
                let _ = state.handle_input(MenuInput::WatchedMediaRemoved);
            }
        } else if matches!(
            state.screen,
            crate::state::Screen::ActionComplete {
                kind,
                media_removed: false,
                ..
            } if kind.requires_media_removal()
        ) {
            // No-deadlock fallback: if no watchable disk handle was provided on a media-removal-
            // gated completion screen (`Restore`), unlock Restart now.
            watched_media_removed = true;
            let _ = state.handle_input(MenuInput::WatchedMediaRemoved);
        }

        pump_vip(
            &spi,
            &mut link,
            &mut last_wdi,
            &mut last_hb,
            &mut settle_discard_events,
        );
        settle_discard_events.clear();
        let mut disp = StandaloneDisplay::open(cfg, existing_fb0)?;
        let mut canvas = Canvas::new();
        render_menu(state, &mut canvas);
        let wake_lvds = !cfg.lvds_already_awake;
        disp.present(&canvas, wake_lvds)?;
        pump_vip(
            &spi,
            &mut link,
            &mut last_wdi,
            &mut last_hb,
            &mut settle_discard_events,
        );
        settle_discard_events.clear();
        let mut last_sent_brightness: u16 = LVDS_BRIGHTNESS_WAKE_SAFE;
        let mut lvds_wake_retry = LvdsWakeRetry::new();
        if wake_lvds {
            lvds_wake_retry.arm(disp.modeset_at().unwrap_or_else(Instant::now));
        }

        // Strictly opt-in HIL/bench serial stdin input (`--bench-stdin`, ONLY passed by init when
        // `/proc/cmdline` contains `mzd.bench=1`). On every production boot (`bench_stdin == false`),
        // fd 0 is NEVER touched (zero tcgetattr/tcsetattr/fcntl/read calls).
        let mut bench_stdin = if cfg.bench_stdin {
            let guard = BenchStdinGuard::enter_stdin();
            if guard.is_ready() {
                eprintln!("MZD_BOOT_BENCH_STDIN: ready");
            } else {
                eprintln!(
                    "MZD_BOOT_BENCH_STDIN_ERR: stdin not ready (eof={} is_tty={} termios_ok={})",
                    guard.eof,
                    guard.is_tty,
                    guard.orig_termios.is_some()
                );
            }
            Some(guard)
        } else {
            None
        };

        let mut last_sec = Instant::now();
        let mut last_atod = Instant::now();
        let mut last_usb = Instant::now();
        let mut last_diag_flush = Instant::now();
        // Kick off first async USB / (if ConfirmUninstall) scratch worker on tick 0 immediately!
        let mut force_media_poll = true;
        let mut events = Vec::new();

        loop {
            let now = Instant::now();
            let mut dirty = false;

            let vip_stats = pump_vip(&spi, &mut link, &mut last_wdi, &mut last_hb, &mut events);
            if let Some(ref mut stdin_guard) = bench_stdin {
                stdin_guard.poll(&mut events, now);
            }
            // Dynamically apply Day/Night LVDS brightness whenever VIP `0x0118` / `0x00e0` updates!
            if let Some(target_lvl) = link.desired_lvds_brightness {
                if target_lvl.abs_diff(last_sent_brightness) >= 150 {
                    send_lvds_brightness_write_only(target_lvl);
                    last_sent_brightness = target_lvl;
                }
            }
            // Single idempotent Pass 2 LVDS HDCP-off + wake ~150 ms after first modeset so even
            // slow warm-kexec MAX9259 GMSL pixel-clock relocks always clear RGB HDCP snow while
            // preserving the current Day/Night brightness level.
            if lvds_wake_retry.take_due(now) {
                wake_lvds_backlight_write_only(last_sent_brightness);
            }

            // Always harvest completed background worker results non-blockingly (`try_recv()`,
            // 0 ms stall, 0 sysfs I/O) on every tick so completion latency is < 16 ms!
            diag_flusher.try_collect_in_flight();
            let (usb_done, usb_probe_next) = scanner.try_collect_in_flight();
            if let Some(ev) = usb_done {
                events.push(apply_usb_scan_event(ev, &mut recovered_stock_toob, state));
            }
            if usb_probe_next {
                force_media_poll = true;
            }
            let mut scratch_done_events = Vec::new();
            let scratch_probe_next =
                scratch_scanner.try_collect_in_flight(&mut scratch_done_events);
            events.extend(scratch_done_events);
            if scratch_probe_next {
                force_media_poll = true;
            }

            if force_media_poll
                || now.saturating_duration_since(last_usb) >= Duration::from_millis(250)
            {
                force_media_poll = false;
                // Skip redundant `/sys/bus/usb/devices` walks on steady `ConfirmInstall` once the
                // verified USB bundle is already mounted (eliminates 4 Hz synchronous sysfs scans).
                let skip_usb_auth =
                    matches!(state.screen, crate::state::Screen::ConfirmInstall { .. })
                        && state.usb.is_some();
                if cfg.display_backend == MenuDisplayBackend::Fb0 && !skip_usb_auth {
                    authorize_usb_devices_best_effort();
                }
                if !watched_media_removed {
                    if let Some(ref disk) = watched_disk {
                        if is_removable_disk_absent_or_empty(disk) {
                            watched_media_removed = true;
                            events.push(MenuInput::WatchedMediaRemoved);
                        }
                    }
                }
                if !matches!(
                    state.screen,
                    crate::state::Screen::ActionComplete { .. }
                        | crate::state::Screen::Error { .. }
                ) {
                    let on_confirm_uninstall =
                        should_poll_scratch_scanner(state.allow_uninstall, &state.screen);
                    // Never race `LiveUsbScanner` unmount/mount against an active `LiveScratchScanner`
                    // or `LiveDiagLogFlusher` job (which may be briefly remounting `scanner.mount_dir()`).
                    if !scratch_scanner.is_busy() && !diag_flusher.is_busy() {
                        let fallback_dst = if recovered_stock_toob.is_none() {
                            cfg.stock_toob_fallback_dst.as_deref()
                        } else {
                            None
                        };
                        // On `ConfirmUninstall`, still detect unplug of any already-mounted USB
                        // stick, but do NOT spawn a new 2 s OS SHA-256 job so `LiveScratchScanner`
                        // unlocks Restore Factory immediately!
                        let (usb_ev, next_usb) =
                            scanner.poll_nonblocking(fallback_dst, !on_confirm_uninstall);
                        if let Some(ev) = usb_ev {
                            events.push(apply_usb_scan_event(ev, &mut recovered_stock_toob, state));
                        }
                        if next_usb {
                            force_media_poll = true;
                        }
                    }
                    // Gate `LiveScratchScanner` STRICTLY to `Screen::ConfirmUninstall`: ZERO RW
                    // mounts, ZERO FAT32 `statvfs` scans, and ZERO `.mzd-boot-probe` fsyncs on
                    // `Main`, `MainWithUsb`, `Recovery`, or `ConfirmInstall`!
                    if on_confirm_uninstall && !scanner.is_busy() && !diag_flusher.is_busy() {
                        let active_usb = scanner.mounted_dev().map(|d| (d, scanner.mount_dir()));
                        let mut scratch_events = Vec::new();
                        scratch_scanner.poll_nonblocking(active_usb, &mut scratch_events);
                        events.extend(scratch_events);
                    }
                }
                last_usb = Instant::now();
            }
            // Non-blocking ~5 s periodic flush of Stage 2 diagnostic log to any armed FAT32 USB
            // stick carrying regular non-symlink `MZD_DRIVE_DIAG` (0 ms VIP thread stall!).
            if now.saturating_duration_since(last_diag_flush)
                >= crate::diag_log::PERIODIC_FLUSH_INTERVAL
                && !diag_flusher.is_busy()
                && !scanner.is_busy()
                && !scratch_scanner.is_busy()
            {
                let active_usb = scanner.mounted_dev().map(|d| (d, scanner.mount_dir()));
                diag_flusher.poll_nonblocking(active_usb);
                last_diag_flush = now;
            }
            if now.saturating_duration_since(last_atod) >= Duration::from_secs(2) {
                link.enqueue_battery_poll();
                last_atod = now;
            }
            if now.saturating_duration_since(last_sec) >= Duration::from_secs(1) {
                events.push(MenuInput::Tick1s);
                last_sec = now;
            }

            for ev in events.drain(..) {
                let prev_screen = state.screen;
                let rev = if state.input_needs_reverse_check(&ev) {
                    is_reverse_gpio_engaged()
                } else {
                    false
                };
                let prev_default = state.default_os;
                let (act, suppressed, visual_changed) =
                    state.handle_input_with_change_report(ev, rev);
                if let Some(ref sup) = suppressed {
                    crate::diag_log::log_stderr(&format!(
                        "MZD_BOOT_REVERSE_SUPPRESSED: action={} screen={:?}",
                        sup.log_label(),
                        state.screen
                    ));
                }
                if visual_changed {
                    dirty = true;
                }
                // Clear cached `LiveScratchScanner` & `MenuState` scratch state upon leaving
                // `ConfirmUninstall` (except when committing `UninstallStock`) so unplugging the
                // scratch drive while on `Main` never leaves a stale Ready handle on re-entry!
                if should_reset_scratch_on_transition(&prev_screen, &state.screen, &act) {
                    scratch_scanner.reset_on_leave_confirm_uninstall(|| {
                        pump_vip(
                            &spi,
                            &mut link,
                            &mut last_wdi,
                            &mut last_hb,
                            &mut settle_discard_events,
                        );
                        settle_discard_events.clear();
                    });
                    state.scratch_media = None;
                    state.scratch_issue = None;
                }
                // Kick off scratch probing immediately upon entering `ConfirmUninstall` (instead
                // of waiting up to 250 ms for the next timer tick).
                if !matches!(prev_screen, crate::state::Screen::ConfirmUninstall { .. })
                    && matches!(state.screen, crate::state::Screen::ConfirmUninstall { .. })
                {
                    force_media_poll = true;
                }
                if let MenuAction::PersistDefaultOs(choice) = act {
                    crate::diag_log::log_stderr(&format!(
                        "MZD_BOOT_MENU_ACTION: {}",
                        act.log_label()
                    ));
                    if let Err(err) = on_default_changed(choice) {
                        crate::diag_log::log_stderr(&format!(
                            "MZD_BOOT_DEFAULT_PERSIST_ERR: {err}"
                        ));
                        state.default_os = prev_default;
                        state.status_notice = Some("Could not save default.".to_string());
                        dirty = true;
                    } else if state.status_notice.take().is_some() {
                        dirty = true;
                    }
                    continue;
                }
                if act != MenuAction::None {
                    crate::diag_log::log_stderr(&format!(
                        "MZD_BOOT_MENU_ACTION: {}",
                        act.log_label()
                    ));
                    let keep_usb = matches!(act, MenuAction::TryUsb(_) | MenuAction::InstallUsb(_));
                    let keep_progress_display =
                        matches!(act, MenuAction::InstallUsb(_) | MenuAction::UninstallStock);
                    let transition_title =
                        standalone_transition_title(&act, state.installed_base_name());
                    let mut lvds_blanked = false;
                    let should_blank_dark = match disp {
                        // On Stock 3.0.35 Stage 2 (`/dev/fb0`), all four exit/boot/restart actions
                        // immediately trigger warm reset or kexec -> blank dark with zero transient
                        // `"Restarting..."` or `"Starting <OS>..."` flash!
                        StandaloneDisplay::Fb0 { .. } => matches!(
                            act,
                            MenuAction::BootStock
                                | MenuAction::Restart
                                | MenuAction::BootInstalled
                                | MenuAction::TryUsb(_)
                        ),
                        // On Linux 7 DRM (`mzd-boot menu`), `BootInstalled` returns to `/init` ->
                        // `mzdd` -> guest without rebooting, while `BootStock`/`Restart`/`TryUsb`
                        // reboot or kexec immediately -> blank LVDS dark immediately on those.
                        StandaloneDisplay::Drm(_) => matches!(
                            act,
                            MenuAction::BootStock | MenuAction::Restart | MenuAction::TryUsb(_)
                        ),
                    };
                    if keep_progress_display {
                        render_menu(state, &mut canvas);
                        let _ = disp.present(&canvas, false);
                    } else if let Some(ref title) = transition_title {
                        let status_canvas =
                            crate::render::render_standalone_status(title, None, &state.version);
                        let _ = disp.present(&status_canvas, false);
                    } else if should_blank_dark {
                        // Instant pitch-black LVDS blank (zero transient `"Restarting..."` /
                        // `"Starting..."` flash!): blank `/dev/fb0` + PWM=0 + LVDS Sleep Mode 6 +
                        // MAX9259 PWDNB LOW immediately before worker join / unmount!
                        if let StandaloneDisplay::Fb0 {
                            ref mut display, ..
                        } = disp
                        {
                            display.blank_black();
                        }
                        blank_lvds_backlight_write_only_linux();
                        if matches!(disp, StandaloneDisplay::Fb0 { .. }) {
                            let _ = set_lvds_pwrdwn_gpio(false);
                        }
                        lvds_blanked = true;
                    }
                    // Cleanly cancel & join any in-flight background workers BEFORE taking
                    // ownership of mounts or returning (`diag_flusher` & `scratch_scanner` first
                    // so any brief remount on `scanner.mount_dir()` completes before `scanner`
                    // hands off or unmounts!).
                    diag_flusher.join_with_keepalive(|| {
                        pump_vip(
                            &spi,
                            &mut link,
                            &mut last_wdi,
                            &mut last_hb,
                            &mut settle_discard_events,
                        );
                        settle_discard_events.clear();
                    });
                    scratch_scanner.cancel_and_join_with_keepalive(|| {
                        pump_vip(
                            &spi,
                            &mut link,
                            &mut last_wdi,
                            &mut last_hb,
                            &mut settle_discard_events,
                        );
                        settle_discard_events.clear();
                    });
                    scanner.cancel_and_join_with_keepalive(|| {
                        pump_vip(
                            &spi,
                            &mut link,
                            &mut last_wdi,
                            &mut last_hb,
                            &mut settle_discard_events,
                        );
                        settle_discard_events.clear();
                    });
                    let (usb_mount_dir, usb_dev) = if keep_usb {
                        match scanner.take_mount_dir_and_dev() {
                            Some((dir, dev)) => (Some(dir), Some(PathBuf::from(dev))),
                            None => (None, None),
                        }
                    } else {
                        scanner.unmount_current();
                        (None, None)
                    };
                    let (drm_guard, fb0_guard) = match disp {
                        StandaloneDisplay::Drm(drm) => {
                            if keep_progress_display {
                                (Some(drm), None)
                            } else {
                                if matches!(
                                    act,
                                    MenuAction::BootStock
                                        | MenuAction::TryUsb(_)
                                        | MenuAction::Restart
                                ) && !lvds_blanked
                                {
                                    blank_lvds_backlight_write_only_linux();
                                    lvds_blanked = true;
                                }
                                drop(drm);
                                if matches!(act, MenuAction::BootStock | MenuAction::Restart) {
                                    crate::diag_log::flush_final_before_reboot_best_effort(None);
                                }
                                (None, None)
                            }
                        }
                        StandaloneDisplay::Fb0 { display, .. } => {
                            if lvds_blanked {
                                drop(display);
                                (None, None)
                            } else {
                                // Keep `/dev/fb0` and LVDS awake on handoff to `stage2_menu.rs` so
                                // painted progress / "Starting <OS>..." frames stay visible until
                                // `stage2_menu.rs` blanks cleanly before reboot / kexec!
                                (None, Some(display))
                            }
                        }
                    };
                    let scratch_dev = scratch_scanner.active_dev().map(PathBuf::from);
                    return Ok(StandaloneMenuOutcome {
                        action: act,
                        scratch_dev,
                        usb_dev,
                        recovered_stock_toob,
                        last_battery_mv: link.last_battery_mv,
                        lvds_blanked,
                        _guard: StandaloneMenuGuard {
                            usb_mount_dir,
                            _drm_display: drm_guard,
                            fb0_display: fb0_guard,
                        },
                    });
                }
            }

            if dirty {
                render_menu(state, &mut canvas);
                disp.present(&canvas, false)?;
            }
            if !dirty && !vip_stats.is_busy() {
                thread::sleep(Duration::from_millis(VIP_MENU_IDLE_SLEEP_MS));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::UsbBundleInfo;
    use std::io::Cursor;

    #[test]
    fn vip_menu_link_decodes_commander_keys_and_rejects_bad_spidev() {
        assert!(validate_vip_spi_dev("/dev/spidev1.0").is_ok());
        assert!(validate_vip_spi_dev("/dev/spidev2.0").is_err());
        let bad_bus0 = format!("/dev/{}0.0", "spidev");
        assert!(validate_vip_spi_dev(&bad_bus0).is_err());

        let mut link = VipMenuLink::new();
        let mut out = Vec::new();

        // Verify early-boot probe handshake emits 0x0002 -> 0x0160 -> 0x0030 via stop-and-wait
        // (Transfer N: TX data / RX IDLE; Transfer N+1: TX IDLE / RX ACK) before Back RX.
        let mut probe_link = VipMenuLink::new();
        probe_link.enqueue_early_probe_handshake();
        for expected_id in [VIP_MSG_SYS_HELLO, VIP_MSG_SPI_COMM_READY, VIP_MSG_HB_RESP] {
            let (tx, sd) = probe_link.next_tx_frame();
            assert!(sd, "expected data TX for 0x{expected_id:04x}");
            assert_eq!(u16::from_le_bytes([tx[0], tx[1]]), expected_id);
            probe_link.on_rx_frame(&VIP_FRAME_IDLE, sd, &mut out);
            let (tx_ack_poll, sd_poll) = probe_link.next_tx_frame();
            assert!(!sd_poll);
            assert_eq!(tx_ack_poll, VIP_FRAME_IDLE);
            probe_link.on_rx_frame(&VIP_FRAME_ACK, sd_poll, &mut out);
        }
        assert!(!probe_link.back_pressed_seen);
        // Fresh 0x00b3 [0x01] Back press triggers early-boot menu!
        let f_back_fresh = encode_vip_frame(0x00b3, &[1]);
        probe_link.on_rx_frame(&f_back_fresh, false, &mut out);
        assert!(probe_link.back_pressed_seen);
        out.clear();

        // Rotary CW 2 steps
        let f_cw = encode_vip_frame(0x0086, &[2]);
        link.on_rx_frame(&f_cw, false, &mut out);
        assert_eq!(out, vec![MenuInput::RotateCw, MenuInput::RotateCw]);
        out.clear();

        // Back press + hold deduplication + release
        let f_back = encode_vip_frame(0x00b3, &[1]);
        link.on_rx_frame(&f_back, false, &mut out);
        link.on_rx_frame(&f_back, false, &mut out); // held repeat suppressed
        assert_eq!(out, vec![MenuInput::Back]);
        assert!(link.back_pressed_seen);
        out.clear();

        // OK press (0x00ab) + All Released (0x008a)
        let f_ok = encode_vip_frame(0x00ab, &[1]);
        link.on_rx_frame(&f_ok, false, &mut out);
        let f_rel = encode_vip_frame(0x008a, &[]);
        link.on_rx_frame(&f_rel, false, &mut out);
        assert_eq!(out, vec![MenuInput::OkPress, MenuInput::OkRelease]);
        out.clear();

        // Mazda physical ★ Favorites button (`0x00b6`) press + repeat deduplication
        let f_fav = encode_vip_frame(VIP_MSG_FAVORITES_BTN, &[1]);
        link.on_rx_frame(&f_fav, false, &mut out);
        link.on_rx_frame(&f_fav, false, &mut out);
        assert_eq!(out, vec![MenuInput::Favorite]);
        out.clear();

        // Day/Night LVDS brightness via HEC `0x0118` (11-byte Mazda frame)
        // Truncated 6-byte `0x0118` frame must be rejected fail-closed (P2-3)
        let f_trunc = encode_vip_frame(VIP_MSG_HEC_ILLUMINATION_STATUS, &[0x1f, 0, 1, 1, 50, 0]);
        link.on_rx_frame(&f_trunc, false, &mut out);
        assert_eq!(link.desired_lvds_brightness, None);
        // Daytime (headlights=0, dimmer=60, cancel=0) -> ~80% (8000)
        let f_day = encode_vip_frame(
            VIP_MSG_HEC_ILLUMINATION_STATUS,
            &[0x1f, 0, 1, 0, 60, 0, 0, 0, 0, 0, 0],
        );
        link.on_rx_frame(&f_day, false, &mut out);
        assert_eq!(link.desired_lvds_brightness, Some(LVDS_BRIGHTNESS_DAY));
        // Nighttime (headlights=1, dimmer=50, cancel=0) -> ~21-22% (within 1800..=3000)
        let f_night = encode_vip_frame(
            VIP_MSG_HEC_ILLUMINATION_STATUS,
            &[0x1f, 0, 1, 1, 50, 0, 0, 0, 0, 0, 0],
        );
        link.on_rx_frame(&f_night, false, &mut out);
        let night_lvl = link.desired_lvds_brightness.unwrap();
        assert!((2000..=2500).contains(&night_lvl), "night_lvl={night_lvl}");
        // Dimmer cancel at night forces daytime (8000)
        let f_cancel = encode_vip_frame(
            VIP_MSG_HEC_ILLUMINATION_STATUS,
            &[0x1f, 0, 1, 1, 28, 1, 0, 0, 0, 0, 0],
        );
        link.on_rx_frame(&f_cancel, false, &mut out);
        assert_eq!(link.desired_lvds_brightness, Some(LVDS_BRIGHTNESS_DAY));
    }

    #[test]
    fn headless_stdin_prompt_matches_frozen_exit_codes() {
        let usb = UsbBundleInfo {
            bundle_dir: PathBuf::from("/mnt/usb"),
            id: Some("myos".to_string()),
            name: "MyOS".to_string(),
            version: Some("1.0".to_string()),
            kernel_path: PathBuf::from("/mnt/usb/boot/zImage"),
            kernel_sha256: "aa".repeat(32),
            dtb_path: PathBuf::from("/mnt/usb/boot/imx6q-mazda-cmu.dtb"),
            dtb_sha256: "bb".repeat(32),
            initramfs_path: None,
            initramfs_sha256: None,
            two_stage: None,
            rootfs_tar_sha256: None,
            cmdline: None,
            bundled_mzd_boot_sha256: None,
            bundled_mzd_boot_version: None,
            install_tips: Vec::new(),
        };

        // 1. Default Cancel -> 'p' exits 0 (EXIT_DISMISS)
        let mut st1 = MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), usb.clone(), true);
        let (code, _) = run_stdin_prompt_headless(&mut st1, &mut Cursor::new(b"po")).unwrap();
        assert_eq!(code, EXIT_DISMISS);

        // 2. Rotate CW -> Try -> 'p' exits 10 (EXIT_TRY_USB)
        let mut st2 = MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), usb.clone(), true);
        let (code, _) = run_stdin_prompt_headless(&mut st2, &mut Cursor::new(b"+p")).unwrap();
        assert_eq!(code, EXIT_TRY_USB);

        // 3. Rotate CW x2 -> Install -> ConfirmInstall (Cancel default) -> Rotate CW -> Install -> exits 11
        let mut st3 = MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), usb.clone(), true);
        let (code, _) = run_stdin_prompt_headless(&mut st3, &mut Cursor::new(b"++p+p")).unwrap();
        assert_eq!(code, EXIT_INSTALL_USB);

        // 4. Preempted ('q' or EOF) -> exits 12 (EXIT_PREEMPTED)
        let mut st4 = MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), usb, true);
        let (code, _) = run_stdin_prompt_headless(&mut st4, &mut Cursor::new(b"q")).unwrap();
        assert_eq!(code, EXIT_PREEMPTED);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_o_nofollow_rejects_symlinks_with_eloop() {
        use std::os::unix::fs::{symlink, OpenOptionsExt};
        #[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
        assert_eq!(linux_hw::O_NOFOLLOW, 0o100000);
        #[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
        assert_eq!(linux_hw::O_NOFOLLOW, 0o400000);

        let dir = std::env::temp_dir().join(format!("mzd-menu-nofollow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real");
        let link = dir.join("link");
        std::fs::write(&real, b"ok").unwrap();
        symlink(&real, &link).unwrap();

        let err = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(linux_hw::O_NOFOLLOW)
            .open(&link)
            .expect_err("O_NOFOLLOW must reject symlink on ARM/Linux");
        assert_eq!(err.raw_os_error(), Some(40)); // ELOOP == 40 across Linux arches

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_scratch_probe_constants_and_rw_dir_check() {
        assert_eq!(linux_hw::MS_REMOUNT, 32);
        assert_eq!(linux_hw::EBUSY_ERRNO, 16);
        let dir = std::env::temp_dir().join(format!("mzd-menu-scratch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(linux_hw::probe_dir_rw_min_bytes(&dir, 4096));
        // Impossibly huge free-space threshold fails closed cleanly
        assert!(!linux_hw::probe_dir_rw_min_bytes(&dir, u64::MAX));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_live_usb_scanner_take_mount_dir_preserves_usb_dev() {
        let mut scanner = linux_hw::LiveUsbScanner::for_test_with_mounted(
            PathBuf::from("/run/mzd-boot/usb"),
            "/dev/sdb1",
        );
        let taken = scanner
            .take_mount_dir_and_dev()
            .expect("must return both mount_dir and usb_dev");
        assert_eq!(taken.0, PathBuf::from("/run/mzd-boot/usb"));
        assert_eq!(taken.1, "/dev/sdb1");
        // Second take is None (Drop will not unmount after ownership transfer)
        assert!(scanner.take_mount_dir_and_dev().is_none());
    }

    #[test]
    fn stage_usb_stock_toob_fallback_validates_magic_size_and_rejects_symlinks() {
        let base =
            std::env::temp_dir().join(format!("mzd-menu-stock-toob-fb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let usb = base.join("usb");
        let rec = usb.join("MZD_RECOVERY");
        std::fs::create_dir_all(&rec).unwrap();
        let dst = base.join("run/ffx00-stock.bin");

        // Missing file -> None
        assert!(stage_usb_stock_toob_fallback(&usb, &dst).is_none());

        // Bad magic -> None
        let mut bad = vec![0u8; 512];
        bad[..4].copy_from_slice(b"NOPE");
        std::fs::write(rec.join("stock-ffx00.bin"), &bad).unwrap();
        assert!(stage_usb_stock_toob_fallback(&usb, &dst).is_none());
        assert!(!dst.exists());

        // Valid TOOB header -> copied cleanly
        let mut good = vec![0x55u8; 1024];
        good[..4].copy_from_slice(b"TOOB");
        std::fs::write(rec.join("stock-ffx00.bin"), &good).unwrap();
        let staged = stage_usb_stock_toob_fallback(&usb, &dst).expect("valid TOOB staged");
        assert_eq!(staged, dst);
        assert_eq!(std::fs::read(&dst).unwrap(), good);

        // Symlinked source rejected fail-closed
        #[cfg(unix)]
        {
            let real = base.join("outside.bin");
            std::fs::write(&real, &good).unwrap();
            let _ = std::fs::remove_file(rec.join("stock-ffx00.bin"));
            std::os::unix::fs::symlink(&real, rec.join("stock-ffx00.bin")).unwrap();
            let dst2 = base.join("run/ffx00-stock-2.bin");
            assert!(stage_usb_stock_toob_fallback(&usb, &dst2).is_none());
            assert!(!dst2.exists());
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn standalone_menu_config_defaults_bench_stdin_false() {
        let cfg = StandaloneMenuConfig::default();
        assert!(!cfg.bench_stdin);
        assert_eq!(cfg.initial_screen, InitialScreen::Menu);
        assert_eq!(cfg.usb_settle_ms, DEFAULT_USB_SETTLE_MS);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_bench_stdin_guard_nonblocking_decode_and_raii_restore() {
        use std::ffi::{c_int, c_void};
        use std::time::{Duration, Instant};

        unsafe extern "C" {
            fn pipe(fds: *mut c_int) -> c_int;
            fn close(fd: c_int) -> c_int;
            fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
            fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        }

        // Verify Linux glibc/ARMv7 struct termios ABI size == 60 bytes
        assert_eq!(std::mem::size_of::<linux_hw::Termios>(), 60);

        let mut fds = [-1 as c_int; 2];
        assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
        let rfd = fds[0];
        let wfd = fds[1];

        let orig_flags = unsafe { fcntl(rfd, linux_hw::F_GETFL) };
        assert!(orig_flags >= 0);
        assert_eq!(orig_flags & linux_hw::O_NONBLOCK, 0);

        let mut events = Vec::new();
        {
            let mut guard = linux_hw::BenchStdinGuard::enter_fd(rfd);
            let during_flags = unsafe { fcntl(rfd, linux_hw::F_GETFL) };
            assert_ne!(during_flags & linux_hw::O_NONBLOCK, 0);

            // Empty pipe must return immediately without blocking (EAGAIN)
            let t0 = Instant::now();
            guard.poll(&mut events, t0);
            assert!(events.is_empty());
            assert!(!guard.is_eof());

            // Write ANSI Down + 'j' + '\r\n' + 'f' + standalone ESC
            let payload = b"\x1b[Bj\r\nf\x1b";
            assert_eq!(
                unsafe { write(wfd, payload.as_ptr() as *const c_void, payload.len()) },
                payload.len() as isize
            );
            guard.poll(&mut events, t0);
            assert_eq!(
                events,
                vec![
                    MenuInput::RotateCw,
                    MenuInput::RotateCw,
                    MenuInput::OkPress,
                    MenuInput::Favorite,
                ]
            );
            events.clear();

            // Lone ESC flushes to Back once BENCH_STDIN_ESC_TIMEOUT elapses
            guard.poll(&mut events, t0 + Duration::from_millis(65));
            assert_eq!(events, vec![MenuInput::Back]);
            events.clear();

            // Close write end -> EOF handled cleanly without spinning or crashing
            assert_eq!(unsafe { close(wfd) }, 0);
            guard.poll(&mut events, t0 + Duration::from_millis(70));
            assert!(guard.is_eof());
            assert!(events.is_empty());
        }

        // Drop MUST restore exact original blocking F_GETFL flags!
        let restored_flags = unsafe { fcntl(rfd, linux_hw::F_GETFL) };
        assert_eq!(restored_flags, orig_flags);
        assert_eq!(unsafe { close(rfd) }, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_bench_stdin_guard_tty_disables_icrnl_dedups_crlf_and_restores_termios() {
        use std::ffi::{c_char, c_int, c_void, CStr};
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        use std::time::{Duration, Instant};

        const O_RDWR: c_int = 2;
        const O_NOCTTY_VAL: c_int = 0o400;

        unsafe extern "C" {
            fn posix_openpt(flags: c_int) -> c_int;
            fn grantpt(fd: c_int) -> c_int;
            fn unlockpt(fd: c_int) -> c_int;
            fn ptsname(fd: c_int) -> *const c_char;
            fn close(fd: c_int) -> c_int;
            fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
            fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
            fn tcgetattr(fd: c_int, termios_p: *mut linux_hw::Termios) -> c_int;
            fn tcsetattr(
                fd: c_int,
                optional_actions: c_int,
                termios_p: *const linux_hw::Termios,
            ) -> c_int;
        }

        let master_fd = unsafe { posix_openpt(O_RDWR | O_NOCTTY_VAL) };
        assert!(master_fd >= 0, "posix_openpt failed");
        assert_eq!(unsafe { grantpt(master_fd) }, 0);
        assert_eq!(unsafe { unlockpt(master_fd) }, 0);
        let slave_name_ptr = unsafe { ptsname(master_fd) };
        assert!(!slave_name_ptr.is_null());
        let slave_name = unsafe { CStr::from_ptr(slave_name_ptr) }
            .to_str()
            .expect("valid UTF-8 ptsname");

        let slave_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_NOCTTY_VAL)
            .open(slave_name)
            .expect("open PTY slave");
        let slave_fd = slave_file.as_raw_fd();

        // Seed realistic Linux serial console defaults (ICRNL + IXON + ICANON + ECHO + ISIG) with
        // distinct VMIN/VTIME so Drop restoration proves all modified flags are genuinely undone.
        let mut orig_tio = linux_hw::Termios::default();
        assert_eq!(unsafe { tcgetattr(slave_fd, &mut orig_tio) }, 0);
        orig_tio.c_iflag |= linux_hw::ICRNL | linux_hw::IXON;
        orig_tio.c_lflag |= linux_hw::ICANON | linux_hw::ECHO | linux_hw::ISIG;
        orig_tio.c_cc[linux_hw::VMIN] = 0;
        orig_tio.c_cc[linux_hw::VTIME] = 2;
        assert_eq!(
            unsafe { tcsetattr(slave_fd, linux_hw::TCSANOW, &orig_tio) },
            0
        );
        // Read back exact kernel-normalized original termios & blocking flags
        assert_eq!(unsafe { tcgetattr(slave_fd, &mut orig_tio) }, 0);
        let orig_flags = unsafe { fcntl(slave_fd, linux_hw::F_GETFL) };
        assert_eq!(orig_flags & linux_hw::O_NONBLOCK, 0);

        // Pre-stuff stale warm-kexec UART noise bytes (including XOFF `0x13` + CR line terminator)
        // and wait until Linux's async PTY `flush_to_ldisc` kworker actually delivers them into
        // `slave_fd`'s `n_tty` input queue (`POLLIN`) BEFORE calling `enter_fd()`, so `TCSAFLUSH`
        // is deterministically proven to discard already-queued pre-entry input!
        let stale = b"q\x13\r";
        assert_eq!(
            unsafe { write(master_fd, stale.as_ptr() as *const c_void, stale.len()) },
            stale.len() as isize
        );
        let mut pfd = linux_hw::PollFd {
            fd: slave_fd,
            events: 0x0001, // POLLIN
            revents: 0,
        };
        assert_eq!(
            unsafe { linux_hw::poll(&mut pfd, 1, 500) },
            1,
            "PTY slave must receive stale pre-entry line before TCSAFLUSH test"
        );
        assert_ne!(pfd.revents & 0x0001, 0);

        {
            let mut guard = linux_hw::BenchStdinGuard::enter_fd(slave_fd);
            assert!(guard.is_ready(), "valid PTY must report is_ready() == true");

            // Active TTY must have INLCR/IGNCR/ICRNL/IXON and ICANON/ECHO/ECHONL/ISIG cleared,
            // c_oflag intact, and VMIN=1/VTIME=0 so empty O_NONBLOCK reads return EAGAIN (never 0 EOF).
            let mut raw_tio = linux_hw::Termios::default();
            assert_eq!(unsafe { tcgetattr(slave_fd, &mut raw_tio) }, 0);
            assert_eq!(
                raw_tio.c_iflag
                    & (linux_hw::INLCR | linux_hw::IGNCR | linux_hw::ICRNL | linux_hw::IXON),
                0
            );
            assert_eq!(
                raw_tio.c_lflag
                    & (linux_hw::ICANON | linux_hw::ECHO | linux_hw::ECHONL | linux_hw::ISIG),
                0
            );
            assert_eq!(raw_tio.c_oflag, orig_tio.c_oflag);
            assert_eq!(raw_tio.c_cc[linux_hw::VMIN], 1);
            assert_eq!(raw_tio.c_cc[linux_hw::VTIME], 0);

            // Regression: polling an EMPTY PTY first (after TCSAFLUSH dropped stale noise!) must
            // return cleanly without latching EOF!
            let mut events = Vec::new();
            let t0 = Instant::now();
            for tick in 0..3u64 {
                guard.poll(&mut events, t0 + Duration::from_millis(tick * 16));
                assert!(events.is_empty());
                assert!(!guard.is_eof());
            }

            // Subsequent `\x13j\r\n` over real PTY MUST ignore XOFF and decode cleanly to
            // `[RotateCw, OkPress]` (both post-empty-poll input AND single-OkPress CRLF dedup)!
            let payload = b"\x13j\r\n";
            assert_eq!(
                unsafe { write(master_fd, payload.as_ptr() as *const c_void, payload.len()) },
                payload.len() as isize
            );
            let t1 = t0 + Duration::from_millis(60);
            for _ in 0..10 {
                guard.poll(&mut events, t1);
                if events.len() >= 2 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            // Poll once more after a brief settle to ensure no delayed duplicate OkPress arrives
            std::thread::sleep(Duration::from_millis(5));
            guard.poll(&mut events, t1 + Duration::from_millis(5));
            assert_eq!(events, vec![MenuInput::RotateCw, MenuInput::OkPress]);
            assert!(!guard.is_eof());
        }

        // Drop MUST restore exact original c_iflag (including ICRNL), c_lflag, c_cc, and blocking flags!
        let mut restored_tio = linux_hw::Termios::default();
        assert_eq!(unsafe { tcgetattr(slave_fd, &mut restored_tio) }, 0);
        assert_eq!(restored_tio.c_iflag, orig_tio.c_iflag);
        assert_eq!(restored_tio.c_lflag, orig_tio.c_lflag);
        assert_eq!(restored_tio.c_oflag, orig_tio.c_oflag);
        assert_eq!(
            restored_tio.c_cc[linux_hw::VMIN],
            orig_tio.c_cc[linux_hw::VMIN]
        );
        assert_eq!(
            restored_tio.c_cc[linux_hw::VTIME],
            orig_tio.c_cc[linux_hw::VTIME]
        );
        let restored_flags = unsafe { fcntl(slave_fd, linux_hw::F_GETFL) };
        assert_eq!(restored_flags, orig_flags);

        drop(slave_file);
        assert_eq!(unsafe { close(master_fd) }, 0);
    }

    #[test]
    fn lvds_wake_retry_fires_once_after_delay_and_uses_saturating_time() {
        assert_eq!(LVDS_GMSL_SETTLE_MS, 100);
        assert_eq!(LVDS_WAKE_RETRY_DELAY_MS, 150);

        let t0 = Instant::now();
        let mut retry = LvdsWakeRetry::new();
        assert!(!retry.is_armed());
        assert!(!retry.second_pass_sent());
        assert!(!retry.take_due(t0));
        assert!(!retry.take_due(t0 + Duration::from_secs(1)));

        // Arm at t0 + 10 ms so we can also test an earlier timestamp (saturating_duration_since).
        let armed_at = t0 + Duration::from_millis(10);
        retry.arm(armed_at);
        assert!(retry.is_armed());
        assert!(!retry.second_pass_sent());

        // Earlier / before-deadline timestamps never fire and never panic.
        assert!(!retry.take_due(t0));
        assert!(!retry.take_due(armed_at));
        assert!(!retry.take_due(armed_at + Duration::from_millis(50)));
        assert!(!retry.take_due(armed_at + Duration::from_millis(149)));
        assert!(!retry.second_pass_sent());

        // Fires exactly once at >= 150 ms after modeset.
        assert!(retry.take_due(armed_at + Duration::from_millis(150)));
        assert!(retry.second_pass_sent());

        // Subsequent polls and duplicate arm() calls NEVER fire a third pass.
        assert!(!retry.take_due(armed_at + Duration::from_millis(150)));
        assert!(!retry.take_due(armed_at + Duration::from_millis(300)));
        retry.arm(armed_at + Duration::from_millis(500));
        assert!(retry.second_pass_sent());
        assert!(!retry.take_due(armed_at + Duration::from_secs(5)));
    }

    #[test]
    fn favorites_0x00a9_primary_and_0x00b6_legacy_sd_sniffing_and_lvds_blank_cmd() {
        assert_eq!(VIP_MSG_FAVORITES_BTN, 0x00a9);
        assert_eq!(VIP_MSG_FAVORITES_BTN_LEGACY, 0x00b6);
        assert_eq!(LVDS_BACKLIGHT_BLANK_CMD, encode_lvds_brightness_cmd(0));

        let mut link = VipMenuLink::new();
        let mut out = Vec::new();
        // Primary Stock 74.00.324A Favorites (`0x00a9`) emits MenuInput::Favorite (edge-deduped)
        let f_fav_press = encode_vip_frame(0x00a9, &[1]);
        link.on_rx_frame(&f_fav_press, false, &mut out);
        link.on_rx_frame(&f_fav_press, false, &mut out);
        assert_eq!(out, vec![MenuInput::Favorite]);
        out.clear();
        // Release `0x00a9` + press again fires once more
        link.on_rx_frame(&encode_vip_frame(0x00a9, &[0]), false, &mut out);
        link.on_rx_frame(&f_fav_press, false, &mut out);
        assert_eq!(out, vec![MenuInput::Favorite]);
        out.clear();
        // Legacy `0x00b6` also emits MenuInput::Favorite
        link.on_rx_frame(&encode_vip_frame(0x00b6, &[1]), false, &mut out);
        assert_eq!(out, vec![MenuInput::Favorite]);
        out.clear();
        // Unrecognized switch MsgID (`0x00a5`) logs once and emits zero menu actions
        link.on_rx_frame(&encode_vip_frame(0x00a5, &[1]), false, &mut out);
        assert!(out.is_empty());

        // Mazda built-in SD reader `Generic Ultra HS-COMBO` classifies as SdCard
        assert_eq!(
            classify_removable_scratch_kind("Generic", "Ultra HS-COMBO"),
            ScratchMedia::SdCard
        );

        // Sector 0 sniffer detects exFAT, NTFS, and all-zero unformatted media
        let mut exfat = [0u8; 512];
        exfat[3..11].copy_from_slice(b"EXFAT   ");
        assert_eq!(
            sniff_unsupported_fs_magic(&exfat),
            Some(UnsupportedFsKind::Exfat)
        );
        let mut ntfs = [0u8; 512];
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        assert_eq!(
            sniff_unsupported_fs_magic(&ntfs),
            Some(UnsupportedFsKind::Ntfs)
        );
        let all_zero = [0u8; 512];
        assert_eq!(
            sniff_unsupported_fs_magic(&all_zero),
            Some(UnsupportedFsKind::Unformatted)
        );
        let mut fat32 = [0u8; 512];
        fat32[3..11].copy_from_slice(b"MSDOS5.0");
        fat32[510] = 0x55;
        fat32[511] = 0xAA;
        assert_eq!(sniff_unsupported_fs_magic(&fat32), None);

        // Block disk name extractor handles partitions and whole disks while rejecting non-sd*
        assert_eq!(
            block_disk_name_from_dev_path(Path::new("/dev/sda1")).as_deref(),
            Some("sda")
        );
        assert_eq!(
            block_disk_name_from_dev_path(Path::new("/dev/sdb")).as_deref(),
            Some("sdb")
        );
        assert_eq!(
            block_disk_name_from_dev_path(Path::new("/dev/mmcblk0p3")),
            None
        );
    }

    #[test]
    fn sysfs_dev_major_minor_parser_and_linux_dev_encoding() {
        assert_eq!(parse_sysfs_dev_major_minor("8:1\n").unwrap(), (8, 1));
        assert_eq!(parse_sysfs_dev_major_minor("8:17").unwrap(), (8, 17));
        assert_eq!(parse_sysfs_dev_major_minor("179:0\n").unwrap(), (179, 0));
        assert_eq!(
            parse_sysfs_dev_major_minor("4095:1048575").unwrap(),
            (4095, 1_048_575)
        );

        // Linux new_encode_dev(maj, min) == (min & 0xff) | ((maj & 0xfff) << 8) | ((min & !0xff) << 12)
        assert_eq!(encode_linux_dev(1, 3), 0x0103);
        assert_eq!(encode_linux_dev(8, 17), (8 << 8) | 17);
        assert_eq!(encode_linux_dev(179, 4), (179 << 8) | 4);
        assert_eq!(encode_linux_dev(8, 256), (8 << 8) | (256 << 12));
        assert_eq!(
            encode_linux_dev(4095, 0x000f_ffff),
            0xff | (0x0fff << 8) | (0x000f_ff00 << 12)
        );

        // Fail-closed bounds & syntax checks
        assert!(parse_sysfs_dev_major_minor("").is_err());
        assert!(parse_sysfs_dev_major_minor("8").is_err());
        assert!(parse_sysfs_dev_major_minor("0:1").is_err());
        assert!(parse_sysfs_dev_major_minor("4096:0").is_err());
        assert!(parse_sysfs_dev_major_minor("8:1048576").is_err());
        assert!(parse_sysfs_dev_major_minor("abc:1").is_err());
        assert!(parse_sysfs_dev_major_minor("8:def").is_err());
        assert!(parse_sysfs_dev_major_minor("-1:1").is_err());
    }

    #[test]
    fn run_with_keepalive_pumps_repeatedly_during_slow_work_and_surfaces_panics() {
        let mut ticks = 0usize;
        let out = run_with_keepalive(
            Duration::from_millis(15),
            || {
                std::thread::sleep(Duration::from_millis(120));
                42u32
            },
            || {
                ticks += 1;
            },
        )
        .expect("worker result returned cleanly");
        assert_eq!(out, 42);
        assert!(
            ticks >= 3,
            "expected >= 3 keepalive ticks during 120 ms slow work, got {ticks}"
        );

        let mut panic_ticks = 0usize;
        let err = run_with_keepalive(
            Duration::from_millis(10),
            || -> u32 {
                panic!("simulated worker failure");
            },
            || {
                panic_ticks += 1;
            },
        )
        .expect_err("panicking worker must fail loudly");
        assert!(panic_ticks >= 1);
        assert!(
            err.contains("panicked"),
            "expected panic diagnostic, got: {err}"
        );
    }

    #[test]
    fn stock_3035_fake_sysfs_devtmpfs_contract_block_and_char_nodes() {
        #[cfg(unix)]
        use std::os::unix::fs::symlink;

        let tmp = std::env::temp_dir().join(format!(
            "mzd-boot-stock3035-devtmpfs-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // 1. Missing sysfs `dev` returns Ok(false) across sd*, mmcblk0p*, and ttymxc0.
        for (dev_name, kind) in [
            ("sdb1", SysfsDevKind::Block),
            ("mmcblk0p4", SysfsDevKind::Block),
            ("ttymxc0", SysfsDevKind::Char),
        ] {
            let res = ensure_dev_node_from_sysfs(
                &tmp.join(dev_name),
                &tmp.join(format!("missing-{dev_name}-dev")),
                kind,
            )
            .expect("missing sysfs dev must return Ok(false)");
            assert!(!res);
        }

        // 2. Malformed sysfs `dev` fails closed for both block and char devices.
        let bad_sysfs = tmp.join("sysfs-bad");
        std::fs::write(&bad_sysfs, "not-a-dev\n").unwrap();
        assert!(
            ensure_dev_node_from_sysfs(&tmp.join("sdb1"), &bad_sysfs, SysfsDevKind::Block).is_err()
        );
        assert!(
            ensure_dev_node_from_sysfs(&tmp.join("ttymxc0"), &bad_sysfs, SysfsDevKind::Char)
                .is_err()
        );

        // 3. Symlinked targets & regular-file squatters fail closed across sd*, mmcblk0p*, ttymxc0.
        let sd_sysfs = tmp.join("sysfs-sdb1");
        let mmc_sysfs = tmp.join("sysfs-mmcblk0p4");
        let tty_sysfs = tmp.join("sysfs-ttymxc0");
        std::fs::write(&sd_sysfs, "8:17\n").unwrap();
        std::fs::write(&mmc_sysfs, "179:4\n").unwrap();
        std::fs::write(&tty_sysfs, "207:16\n").unwrap();

        #[cfg(unix)]
        for (name, sysfs, kind, expected_word) in [
            ("sdb1-sym", &sd_sysfs, SysfsDevKind::Block, "block"),
            ("mmcblk0p4-sym", &mmc_sysfs, SysfsDevKind::Block, "block"),
            ("ttymxc0-sym", &tty_sysfs, SysfsDevKind::Char, "char"),
        ] {
            let sym_dev = tmp.join(name);
            symlink("/dev/null", &sym_dev).unwrap();
            let err = ensure_dev_node_from_sysfs(&sym_dev, sysfs, kind)
                .expect_err("symlinked device node must fail closed");
            assert!(err.contains("symlink"), "{err}");
            assert!(err.contains(expected_word), "{err}");
            // wait_dev_node_from_sysfs must fail fast on attempt 0 (no multi-attempt sleep!)
            let wait_err =
                wait_dev_node_from_sysfs(&sym_dev, sysfs, kind, 5, Duration::from_secs(10))
                    .expect_err("wait_dev_node_from_sysfs must propagate symlink error");
            assert!(wait_err.contains("symlink"), "{wait_err}");
        }

        for (name, sysfs, kind, expected_phrase) in [
            (
                "sdb1-reg",
                &sd_sysfs,
                SysfsDevKind::Block,
                "not a block device",
            ),
            (
                "mmcblk0p4-reg",
                &mmc_sysfs,
                SysfsDevKind::Block,
                "not a block device",
            ),
            (
                "ttymxc0-reg",
                &tty_sysfs,
                SysfsDevKind::Char,
                "not a char device",
            ),
        ] {
            let reg_dev = tmp.join(name);
            std::fs::write(&reg_dev, b"squatter").unwrap();
            let err = ensure_dev_node_from_sysfs(&reg_dev, sysfs, kind)
                .expect_err("regular file squatter must fail closed");
            assert!(err.contains(expected_phrase), "{err}");
        }

        // 4. wait_dev_node_from_sysfs returns Ok(false) cleanly on 0 attempts or persistent absence.
        assert!(!wait_dev_node_from_sysfs(
            &tmp.join("absent"),
            &tmp.join("absent-sysfs"),
            SysfsDevKind::Block,
            2,
            Duration::from_millis(1),
        )
        .unwrap());

        // 5. Linux-specific real SYS_mknodat materialization, rdev drift refresh, and
        //    cross-kind (char-at-block / block-at-char) squatter rejection!
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;

            if let Ok(meta) = std::fs::metadata("/dev/null") {
                assert_eq!(meta.rdev(), encode_linux_dev(1, 3));
            }

            // Block node (/dev/sdb1 8:17 -> hotplug drift 8:33) + mmcblk0p4 (179:4)
            let new_sd = tmp.join("sdb1-new");
            match ensure_dev_node_from_sysfs(&new_sd, &sd_sysfs, SysfsDevKind::Block) {
                Ok(true) => {
                    assert_eq!(
                        std::fs::symlink_metadata(&new_sd).unwrap().rdev(),
                        encode_linux_dev(8, 17)
                    );
                    // Zero-syscall fast path on matching rdev
                    assert!(
                        ensure_dev_node_from_sysfs(&new_sd, &sd_sysfs, SysfsDevKind::Block)
                            .unwrap()
                    );
                    // Hotplug rdev drift refresh: 8:17 -> 8:33
                    let drifted_sd = tmp.join("sysfs-sdb1-drifted");
                    std::fs::write(&drifted_sd, "8:33\n").unwrap();
                    assert!(
                        ensure_dev_node_from_sysfs(&new_sd, &drifted_sd, SysfsDevKind::Block)
                            .unwrap()
                    );
                    assert_eq!(
                        std::fs::symlink_metadata(&new_sd).unwrap().rdev(),
                        encode_linux_dev(8, 33)
                    );
                    // Cross-kind squatter: block node at char path MUST fail closed!
                    let wrong_kind =
                        ensure_dev_node_from_sysfs(&new_sd, &tty_sysfs, SysfsDevKind::Char)
                            .expect_err("block node squatting at char path must fail closed");
                    assert!(wrong_kind.contains("not a char device"), "{wrong_kind}");

                    // mmcblk0p4 block node (179:4)
                    let new_mmc = tmp.join("mmcblk0p4-new");
                    assert!(
                        ensure_dev_node_from_sysfs(&new_mmc, &mmc_sysfs, SysfsDevKind::Block)
                            .unwrap()
                    );
                    assert_eq!(
                        std::fs::symlink_metadata(&new_mmc).unwrap().rdev(),
                        encode_linux_dev(179, 4)
                    );

                    // Char node (/dev/ttymxc0 207:16 -> rdev drift 207:17)
                    let new_tty = tmp.join("ttymxc0-new");
                    assert!(
                        ensure_dev_node_from_sysfs(&new_tty, &tty_sysfs, SysfsDevKind::Char)
                            .unwrap()
                    );
                    assert_eq!(
                        std::fs::symlink_metadata(&new_tty).unwrap().rdev(),
                        encode_linux_dev(207, 16)
                    );
                    let drifted_tty = tmp.join("sysfs-ttymxc0-drifted");
                    std::fs::write(&drifted_tty, "207:17\n").unwrap();
                    assert!(
                        ensure_dev_node_from_sysfs(&new_tty, &drifted_tty, SysfsDevKind::Char)
                            .unwrap()
                    );
                    assert_eq!(
                        std::fs::symlink_metadata(&new_tty).unwrap().rdev(),
                        encode_linux_dev(207, 17)
                    );
                    // Cross-kind squatter: char node at block path MUST fail closed!
                    let wrong_blk =
                        ensure_dev_node_from_sysfs(&new_tty, &sd_sysfs, SysfsDevKind::Block)
                            .expect_err("char node squatting at block path must fail closed");
                    assert!(wrong_blk.contains("not a block device"), "{wrong_blk}");
                }
                Ok(false) => panic!("expected Ok(true) or Err on missing node with valid sysfs"),
                Err(e) => {
                    assert!(e.contains("mknodat("), "unexpected error: {e}");
                }
            }
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn stock_3035_fake_sysfs_gpio_aliases_wdi_usb_pwr_and_fail_loudly() {
        assert_eq!(HW_WDI_GPIO, 84);
        assert_eq!(HW_WDI_ALIASES, ["Watchdog Interrupt", "gpio84"]);
        assert_eq!(HW_WDI_DISABLE_GPIO, 87);
        assert_eq!(HW_WDI_DISABLE_ALIASES, ["Watchdog Disable", "gpio87"]);
        assert_eq!(USB_HOST1_PWR_GPIO, 95);
        assert_eq!(USB_HOST1_PWR_ALIASES, ["DO_HOST1_PWR", "gpio95"]);
        assert_eq!(USB_OTG_PWR_GPIO, 111);
        assert_eq!(USB_OTG_PWR_ALIASES, ["DO_OTG_PWR", "gpio111"]);

        let tmp = std::env::temp_dir().join(format!(
            "mzd-boot-stock3035-gpio-suite-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // 1. Pre-exported Stock 3.0.35 space-containing `Watchdog Disable` & `Watchdog Interrupt`
        //    with `direction_may_change=0` (NO `direction` file, ONLY `value`).
        let wdi_dis = tmp.join("Watchdog Disable");
        let wdi_int = tmp.join("Watchdog Interrupt");
        std::fs::create_dir_all(&wdi_dis).unwrap();
        std::fs::create_dir_all(&wdi_int).unwrap();
        std::fs::write(wdi_dis.join("value"), "0\n").unwrap();
        std::fs::write(wdi_int.join("value"), "0\n").unwrap();

        let dis_dir = set_sysfs_gpio_output_at(
            &tmp,
            HW_WDI_DISABLE_GPIO,
            &HW_WDI_DISABLE_ALIASES,
            true,
            || panic!("must not export pre-exported Watchdog Disable"),
        )
        .expect("Watchdog Disable must drive HIGH via value-only fallback");
        assert_eq!(dis_dir, wdi_dis);
        assert!(!wdi_dis.join("direction").exists());
        assert_eq!(
            std::fs::read_to_string(wdi_dis.join("value")).unwrap(),
            "1\n"
        );

        let kicked_dir =
            kick_hw_wdi_at(&tmp).expect("kick_hw_wdi_at must pulse Watchdog Interrupt");
        assert_eq!(kicked_dir, wdi_int);
        assert!(!wdi_int.join("direction").exists());
        // Final state after 1 -> 300 us -> 0 pulse is LOW ("0\n")!
        assert_eq!(
            std::fs::read_to_string(wdi_int.join("value")).unwrap(),
            "0\n"
        );

        // 2. USB VBUS power GPIOs (`DO_HOST1_PWR` = 95, `DO_OTG_PWR` = 111) resolve both when
        //    pre-exported with `direction_may_change=0` and when created post-export.
        let h1_dir = tmp.join("DO_HOST1_PWR");
        std::fs::create_dir_all(&h1_dir).unwrap();
        std::fs::write(h1_dir.join("value"), "0\n").unwrap();
        let h1_res = set_sysfs_gpio_output_at(
            &tmp,
            USB_HOST1_PWR_GPIO,
            &USB_HOST1_PWR_ALIASES,
            true,
            || panic!("must not export pre-exported DO_HOST1_PWR"),
        )
        .expect("DO_HOST1_PWR must drive HIGH");
        assert_eq!(h1_res, h1_dir);
        assert_eq!(
            std::fs::read_to_string(h1_dir.join("value")).unwrap(),
            "1\n"
        );

        let export_file = tmp.join("export");
        std::fs::write(&export_file, "").unwrap();
        let otg_res =
            set_sysfs_gpio_output_at(&tmp, USB_OTG_PWR_GPIO, &USB_OTG_PWR_ALIASES, true, || {
                assert_eq!(std::fs::read_to_string(&export_file).unwrap(), "111\n");
                let d = tmp.join("DO_OTG_PWR");
                std::fs::create_dir_all(&d).unwrap();
                std::fs::write(d.join("direction"), "in\n").unwrap();
                std::fs::write(d.join("value"), "0\n").unwrap();
            })
            .expect("post-export DO_OTG_PWR must resolve");
        assert_eq!(otg_res, tmp.join("DO_OTG_PWR"));
        assert_eq!(
            std::fs::read_to_string(otg_res.join("direction")).unwrap(),
            "high\n"
        );
        assert_eq!(
            std::fs::read_to_string(otg_res.join("value")).unwrap(),
            "1\n"
        );

        // 3. kick_hw_wdi_at fails loudly when neither alias nor export exists.
        let empty_root = tmp.join("empty-gpio");
        std::fs::create_dir_all(&empty_root).unwrap();
        let wdi_err = kick_hw_wdi_at(&empty_root).expect_err("missing gpio84 must fail loudly");
        assert!(wdi_err.contains("sysfs gpio 84"), "{wdi_err}");
        assert!(wdi_err.contains("Watchdog Interrupt"), "{wdi_err}");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn keepalive_fires_continuously_during_slow_simulated_usb_verify() {
        let tmp = std::env::temp_dir().join(format!(
            "mzd-boot-keepalive-usb-verify-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let boot_dir = tmp.join("boot");
        std::fs::create_dir_all(&boot_dir).unwrap();

        // Build a minimal real valid ARM zImage + FDT + cmu-boot.toml bundle.
        let mut z = vec![0x5Au8; 4096];
        z[0x24..0x28].copy_from_slice(&0x016f_2818u32.to_le_bytes());
        z[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
        let zlen = z.len() as u32;
        z[0x2c..0x30].copy_from_slice(&zlen.to_le_bytes());

        // Minimal 64-byte valid FDT v17 header with empty root node.
        let mut dtb = vec![0u8; 64];
        dtb[0..4].copy_from_slice(&0xd00d_feedu32.to_be_bytes()); // magic
        dtb[4..8].copy_from_slice(&64u32.to_be_bytes()); // totalsize
        dtb[8..12].copy_from_slice(&40u32.to_be_bytes()); // off_dt_struct
        dtb[12..16].copy_from_slice(&64u32.to_be_bytes()); // off_dt_strings
        dtb[16..20].copy_from_slice(&40u32.to_be_bytes()); // off_mem_rsvmap
        dtb[20..24].copy_from_slice(&17u32.to_be_bytes()); // version
        dtb[24..28].copy_from_slice(&16u32.to_be_bytes()); // last_comp_version
        dtb[32..36].copy_from_slice(&0u32.to_be_bytes()); // size_dt_strings
        dtb[36..40].copy_from_slice(&24u32.to_be_bytes()); // size_dt_struct
        dtb[40..44].copy_from_slice(&1u32.to_be_bytes()); // FDT_BEGIN_NODE
        dtb[44..48].copy_from_slice(&0u32.to_be_bytes()); // "" + pad
        dtb[48..52].copy_from_slice(&2u32.to_be_bytes()); // FDT_END_NODE
        dtb[52..56].copy_from_slice(&9u32.to_be_bytes()); // FDT_END

        let k_sha = mzd_boot_kexec::sha256::Sha256::hash_bytes(&z);
        let d_sha = mzd_boot_kexec::sha256::Sha256::hash_bytes(&dtb);
        std::fs::write(boot_dir.join("zImage"), &z).unwrap();
        std::fs::write(boot_dir.join("cmu.dtb"), &dtb).unwrap();
        std::fs::write(
            tmp.join("cmu-boot.toml"),
            format!(
                "schema = 1\nname = \"Slow Stick OS\"\nboard = \"mazda-gen1-imx6q\"\n\
                 kernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\n\
                 [sha256]\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\n\
                 [safety]\nmax_unsettled_boots = 2\ndefer_on_reverse = true\nescape_hatch = \"hold-back\"\n"
            ),
        )
        .unwrap();

        let bundle_dir = tmp.clone();
        let mut ticks = 0usize;
        let rep = run_with_keepalive(
            Duration::from_millis(15),
            move || {
                // Simulate a slow $3 USB 2.0 stick while verifying the real OS bundle.
                std::thread::sleep(Duration::from_millis(120));
                mzd_boot_kexec::kexec::verify_os_bundle(&bundle_dir).map_err(|e| e.to_string())
            },
            || {
                ticks += 1;
            },
        )
        .expect("keepalive worker must succeed")
        .expect("real OS bundle must verify cleanly");

        assert!(
            ticks >= 4,
            "keepalive must pump continuously during slow USB verify (got {ticks} ticks)"
        );
        assert_eq!(rep.name, "Slow Stick OS");
        assert_eq!(rep.kernel_sha256.to_string(), k_sha.to_string());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sysfs_lvds_pwrdwn_resolves_stock_space_alias_after_export_and_fails_loudly() {
        assert_eq!(LVDS_PWRDWN_GPIO, 148);
        assert_eq!(
            LVDS_PWRDWN_ALIASES,
            ["LVDS Powerdown", "DO_LVDS_PWRDWN", "gpio148"]
        );
        assert_eq!(LVDS_GMSL_SETTLE_MS, 100);

        let tmp =
            std::env::temp_dir().join(format!("mzd-boot-lvds-gpio-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // 1. Simulate Stock 3.0.35 gpiolib: writing "148\n" to `export` creates
        //    `/sys/class/gpio/LVDS Powerdown/{direction,value}` (WITH A SPACE!),
        //    NOT `gpio148/` and NOT `DO_LVDS_PWRDWN/`.
        let stock_root = tmp.join("stock-3035");
        std::fs::create_dir_all(&stock_root).unwrap();
        let export_file = stock_root.join("export");
        std::fs::write(&export_file, "").unwrap();
        let mut export_hook_calls = 0usize;

        let created = set_sysfs_gpio_output_at(
            &stock_root,
            LVDS_PWRDWN_GPIO,
            &LVDS_PWRDWN_ALIASES,
            false,
            || {
                export_hook_calls += 1;
                assert_eq!(std::fs::read_to_string(&export_file).unwrap(), "148\n");
                let alias_dir = stock_root.join("LVDS Powerdown");
                std::fs::create_dir_all(&alias_dir).unwrap();
                std::fs::write(alias_dir.join("direction"), "in\n").unwrap();
                std::fs::write(alias_dir.join("value"), "1\n").unwrap();
            },
        )
        .expect("Stock 3.0.35 post-export 'LVDS Powerdown' alias must resolve");

        assert_eq!(export_hook_calls, 1);
        assert_eq!(created, stock_root.join("LVDS Powerdown"));
        assert_eq!(
            std::fs::read_to_string(created.join("direction")).unwrap(),
            "low\n"
        );
        assert_eq!(
            std::fs::read_to_string(created.join("value")).unwrap(),
            "0\n"
        );

        // 2. Subsequent call (releasing PWDNB HIGH) reuses `LVDS Powerdown` directly without
        //    re-writing `export` (avoids EBUSY on real Linux).
        std::fs::write(&export_file, "UNTOUCHED\n").unwrap();
        let reused = set_sysfs_gpio_output_at(
            &stock_root,
            LVDS_PWRDWN_GPIO,
            &LVDS_PWRDWN_ALIASES,
            true,
            || panic!("must not invoke export hook when alias already exists"),
        )
        .expect("already-exported 'LVDS Powerdown' must reuse cleanly");
        assert_eq!(reused, stock_root.join("LVDS Powerdown"));
        assert_eq!(
            std::fs::read_to_string(&export_file).unwrap(),
            "UNTOUCHED\n"
        );
        assert_eq!(
            std::fs::read_to_string(reused.join("direction")).unwrap(),
            "high\n"
        );
        assert_eq!(
            std::fs::read_to_string(reused.join("value")).unwrap(),
            "1\n"
        );

        // 3. Pre-exported `DO_LVDS_PWRDWN` with `direction_may_change=0` (only `value` exists,
        //    no `direction` file) falls back cleanly to writing `value` without creating
        //    a bogus `direction` file.
        let fixed_dir_root = tmp.join("fixed-direction");
        let fixed_alias = fixed_dir_root.join("DO_LVDS_PWRDWN");
        std::fs::create_dir_all(&fixed_alias).unwrap();
        std::fs::write(fixed_alias.join("value"), "0\n").unwrap();
        let fixed_res = set_sysfs_gpio_output_at(
            &fixed_dir_root,
            LVDS_PWRDWN_GPIO,
            &LVDS_PWRDWN_ALIASES,
            true,
            || panic!("must not export pre-exported DO_LVDS_PWRDWN"),
        )
        .expect("direction_may_change=0 value-only GPIO must succeed");
        assert_eq!(fixed_res, fixed_alias);
        assert!(!fixed_alias.join("direction").exists());
        assert_eq!(
            std::fs::read_to_string(fixed_alias.join("value")).unwrap(),
            "1\n"
        );

        // 4. Generic Linux kernel creating numeric `gpio148` after export resolves cleanly too.
        let numeric_root = tmp.join("numeric-linux7");
        std::fs::create_dir_all(&numeric_root).unwrap();
        let num_export = numeric_root.join("export");
        std::fs::write(&num_export, "").unwrap();
        let num_res = set_sysfs_gpio_output_at(
            &numeric_root,
            LVDS_PWRDWN_GPIO,
            &LVDS_PWRDWN_ALIASES,
            true,
            || {
                let d = numeric_root.join("gpio148");
                std::fs::create_dir_all(&d).unwrap();
                std::fs::write(d.join("direction"), "in\n").unwrap();
                std::fs::write(d.join("value"), "0\n").unwrap();
            },
        )
        .expect("numeric gpio148 fallback must resolve");
        assert_eq!(num_res, numeric_root.join("gpio148"));
        assert_eq!(
            std::fs::read_to_string(num_res.join("value")).unwrap(),
            "1\n"
        );

        // 5. Missing `export` OR export succeeding without creating any matching alias fails
        //    loudly with actionable diagnostics.
        let missing_export_root = tmp.join("missing-export");
        std::fs::create_dir_all(&missing_export_root).unwrap();
        let err_no_export = set_sysfs_gpio_output_at(
            &missing_export_root,
            LVDS_PWRDWN_GPIO,
            &LVDS_PWRDWN_ALIASES,
            false,
            || panic!("export failed so on_after_export must not run"),
        )
        .expect_err("missing export must fail loudly");
        assert!(err_no_export.contains("sysfs gpio 148"), "{err_no_export}");
        assert!(
            err_no_export.contains("export write failed"),
            "{err_no_export}"
        );

        let silent_export_root = tmp.join("silent-export");
        std::fs::create_dir_all(&silent_export_root).unwrap();
        std::fs::write(silent_export_root.join("export"), "").unwrap();
        let err_no_dir = set_sysfs_gpio_output_at(
            &silent_export_root,
            LVDS_PWRDWN_GPIO,
            &LVDS_PWRDWN_ALIASES,
            false,
            || {},
        )
        .expect_err("export without matching dir must fail loudly");
        assert!(err_no_dir.contains("LVDS Powerdown"), "{err_no_dir}");
        assert!(
            err_no_dir.contains("no matching GPIO dir appeared"),
            "{err_no_dir}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn vip_blind_poll_pacing_and_reverse_suppression_reporting_work() {
        assert_eq!(vip_blind_poll_inter_frame_delay(true), None);
        assert_eq!(
            vip_blind_poll_inter_frame_delay(false),
            Some(Duration::from_millis(VIP_BLIND_POLL_INTER_FRAME_DELAY_MS))
        );

        let mut st = MenuState::new_main("v1.0.0", Some("Greenlight"), None, true, true);
        st.is_first_time_install = true;
        st.cancel_exits_to_stock = true;
        st.usb = Some(UsbBundleInfo {
            bundle_dir: PathBuf::from("/mnt/usb"),
            id: Some("greenlight".to_string()),
            name: "Greenlight".to_string(),
            version: Some("2.0.0".to_string()),
            kernel_path: PathBuf::from("/mnt/usb/boot/zImage"),
            kernel_sha256: "aa".repeat(32),
            dtb_path: PathBuf::from("/mnt/usb/boot/imx6q-mazda-cmu.dtb"),
            dtb_sha256: "bb".repeat(32),
            initramfs_path: None,
            initramfs_sha256: None,
            two_stage: None,
            rootfs_tar_sha256: None,
            cmdline: None,
            bundled_mzd_boot_sha256: None,
            bundled_mzd_boot_version: None,
            install_tips: Vec::new(),
        });
        st.apply_initial_screen(InitialScreen::ConfirmInstall);

        // Tick1s in Reverse produces no action and MUST NOT report a false suppression.
        let (act_tick, sup_tick) =
            st.handle_input_with_reverse_guard_report(MenuInput::Tick1s, true);
        assert_eq!(act_tick, MenuAction::None);
        assert_eq!(sup_tick, None);

        // OkPress on ConfirmInstall Exit (focus=0) in Reverse MUST suppress BootStock and report it!
        let (act_rev, sup_rev) =
            st.handle_input_with_reverse_guard_report(MenuInput::OkPress, true);
        assert_eq!(act_rev, MenuAction::None);
        assert_eq!(sup_rev, Some(MenuAction::BootStock));
        assert_eq!(sup_rev.unwrap().log_label(), "boot-stock");

        // Outside Reverse, OkPress immediately emits BootStock with zero suppression.
        let (act_ok, sup_ok) = st.handle_input_with_reverse_guard_report(MenuInput::OkPress, false);
        assert_eq!(act_ok, MenuAction::BootStock);
        assert_eq!(act_ok.log_label(), "boot-stock");
        assert_eq!(sup_ok, None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_bench_stdin_guard_bad_fd_fails_closed_not_ready() {
        let guard = linux_hw::BenchStdinGuard::enter_fd(-1);
        assert!(!guard.is_ready(), "invalid fd must never report ready");
        assert!(guard.is_eof(), "invalid fd must fail closed with eof=true");
    }

    #[test]
    fn rcu_kicker_ticks_joins_fast_and_survives_panic() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        // 1. Proves the kicker thread genuinely runs & ticks periodically during a slow syscall.
        let ticks = Arc::new(AtomicUsize::new(0));
        let res = run_with_rcu_kicker_with_interval(
            Duration::from_millis(10),
            Some(Arc::clone(&ticks)),
            || {
                std::thread::sleep(Duration::from_millis(55));
                42u32
            },
        );
        assert_eq!(res, 42);
        let after_return = ticks.load(Ordering::Relaxed);
        assert!(
            after_return >= 2,
            "kicker must wake periodically during blocked call (ticks={after_return})"
        );
        // After returning, thread MUST already be joined (no further ticks!).
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(
            ticks.load(Ordering::Relaxed),
            after_return,
            "kicker thread must be joined before returning"
        );

        // 2. Proves Condvar notify wakes & joins fast without sleeping a full 5 s interval.
        let t_fast = Instant::now();
        let fast_val = run_with_rcu_kicker_with_interval(Duration::from_secs(5), None, || "fast");
        assert_eq!(fast_val, "fast");
        assert!(
            t_fast.elapsed() < Duration::from_millis(500),
            "kicker join must wake immediately via Condvar, not wait a full interval"
        );

        // 3. Proves RAII Drop stops & joins the kicker cleanly even if the closure panics.
        let panic_ticks = Arc::new(AtomicUsize::new(0));
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_with_rcu_kicker_with_interval(
                Duration::from_millis(10),
                Some(Arc::clone(&panic_ticks)),
                || {
                    std::thread::sleep(Duration::from_millis(25));
                    panic!("simulated unwind");
                },
            )
        }));
        assert!(caught.is_err());
        let after_panic = panic_ticks.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(
            panic_ticks.load(Ordering::Relaxed),
            after_panic,
            "kicker thread must be stopped and joined on panic unwind"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_umount2_rcu_safe_preserves_errno_and_rejects_nul() {
        // Interior NUL must fail closed with InvalidInput before syscall.
        let nul_err = umount2_rcu_safe(Path::new("/tmp/mzd\0bad"), MNT_DETACH)
            .expect_err("interior NUL must fail");
        assert_eq!(nul_err.kind(), std::io::ErrorKind::InvalidInput);

        // Non-existent path must return exact Linux errno (ENOENT=2, EINVAL=22, or EPERM=1 in
        // unprivileged containers), proving RcuKickerGuard::drop never clobbers errno!
        let missing = Path::new("/tmp/mzd-boot-nonexistent-mountpoint-rcu-test-999999");
        let err = umount2_rcu_safe(missing, MNT_DETACH)
            .expect_err("non-existent mountpoint must return error");
        let raw = err.raw_os_error().expect("must preserve raw OS errno");
        assert!(
            matches!(raw, 1 | 2 | 22),
            "expected preserved EPERM(1)/ENOENT(2)/EINVAL(22), got {raw} ({err})"
        );
    }

    #[test]
    fn systemic_guard_zero_raw_umount2_outside_umount2_rcu_safe_in_stage2_crates() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let crates_root = manifest_dir
            .parent()
            .expect("boot/crates parent of mzd-boot-menu");
        let targets = [
            crates_root.join("mzd-boot-menu/src"),
            crates_root.join("mzd-option-a2-ffx00/src"),
        ];
        let raw_needle = concat!("umount2", "(");
        let safe_needle = concat!("umount2_rcu_safe", "(");
        let decl_needle = concat!("fn umount2", "(target:");
        let call_needle = concat!("unsafe { umount2", "(cpath.as_ptr()");

        let mut raw_calls = Vec::new();
        for dir in &targets {
            let entries = std::fs::read_dir(dir)
                .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()));
            for ent in entries.flatten() {
                let p = ent.path();
                if p.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let src = std::fs::read_to_string(&p)
                    .unwrap_or_else(|e| panic!("read {}: {e}", p.display()));
                for (idx, line) in src.lines().enumerate() {
                    let trimmed = line.trim();
                    if trimmed.starts_with("//") {
                        continue;
                    }
                    let code = trimmed.split("//").next().unwrap_or("");
                    if code.contains(raw_needle) && !code.contains(safe_needle) {
                        raw_calls.push(format!("{}:{}: {}", p.display(), idx + 1, trimmed));
                    }
                }
            }
        }
        // Exactly two code lines permitted across BOTH Stage 2 crates:
        //   1. `fn umount2(...)` extern declaration strictly inside `umount2_rcu_safe()`
        //   2. `unsafe { umount2(cpath.as_ptr(), ...) }` strictly inside `umount2_rcu_safe()`
        assert_eq!(
            raw_calls.len(),
            2,
            "expected ONLY the single-source extern decl + call inside umount2_rcu_safe; found:\n{}",
            raw_calls.join("\n")
        );
        assert!(
            raw_calls
                .iter()
                .all(|hit| hit.contains("mzd-boot-menu/src/hw_linux.rs")),
            "raw umount2 found outside hw_linux.rs:\n{}",
            raw_calls.join("\n")
        );
        assert!(
            raw_calls.iter().any(|hit| hit.contains(decl_needle)),
            "missing local extern decl inside umount2_rcu_safe:\n{}",
            raw_calls.join("\n")
        );
        assert!(
            raw_calls.iter().any(|hit| hit.contains(call_needle)),
            "missing single-source syscall inside umount2_rcu_safe:\n{}",
            raw_calls.join("\n")
        );
    }

    #[test]
    fn load_optional_install_tips_validates_bounds_ascii_and_rejects_symlinks() {
        let base = std::env::temp_dir().join(format!(
            "mzd-boot-install-tips-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // 1. Missing file -> empty Vec cleanly (OS-agnostic default)
        assert!(load_optional_install_tips(&base).is_empty());

        // 2. Valid boot/install-tips.txt with blank lines, non-ASCII line skipped, and >8 cap
        let boot_dir = base.join("boot");
        std::fs::create_dir_all(&boot_dir).unwrap();
        let tips_content = "\
Dual-boot anytime: hold Back at boot, or switch in Settings.

Restore to stock removes everything like it was never there.
Non-ASCII café line must be skipped
Touchscreen unlocked, right alongside the Commander knob.
Wireless CarPlay on stock hardware. No dongles or hub swap.
";
        std::fs::write(boot_dir.join("install-tips.txt"), tips_content).unwrap();
        let loaded = load_optional_install_tips(&base);
        assert_eq!(
            loaded,
            vec![
                "Dual-boot anytime: hold Back at boot, or switch in Settings.".to_string(),
                "Restore to stock removes everything like it was never there.".to_string(),
                "Touchscreen unlocked, right alongside the Commander knob.".to_string(),
                "Wireless CarPlay on stock hardware. No dongles or hub swap.".to_string(),
            ]
        );

        // 3. Flat install-tips.txt fallback when boot/ subdir absent
        let flat_dir = base.join("flat");
        std::fs::create_dir_all(&flat_dir).unwrap();
        std::fs::write(flat_dir.join("install-tips.txt"), "Tip one.\nTip two.\n").unwrap();
        assert_eq!(
            load_optional_install_tips(&flat_dir),
            vec!["Tip one.".to_string(), "Tip two.".to_string()]
        );

        // 4. Oversized (> 4096 B) rejected cleanly
        let big_dir = base.join("big");
        std::fs::create_dir_all(big_dir.join("boot")).unwrap();
        std::fs::write(big_dir.join("boot/install-tips.txt"), vec![b'a'; 4097]).unwrap();
        assert!(load_optional_install_tips(&big_dir).is_empty());

        // 5. Symlinked install-tips.txt and symlinked boot/ dir rejected cleanly
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym_file_dir = base.join("sym-file");
            std::fs::create_dir_all(sym_file_dir.join("boot")).unwrap();
            symlink(
                flat_dir.join("install-tips.txt"),
                sym_file_dir.join("boot/install-tips.txt"),
            )
            .unwrap();
            assert!(load_optional_install_tips(&sym_file_dir).is_empty());

            let sym_boot_dir = base.join("sym-boot");
            std::fs::create_dir_all(&sym_boot_dir).unwrap();
            symlink(&boot_dir, sym_boot_dir.join("boot")).unwrap();
            assert!(load_optional_install_tips(&sym_boot_dir).is_empty());
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn removable_disk_absent_or_empty_handles_usb_unplug_and_hs_combo_sd_eject() {
        let base = std::env::temp_dir().join(format!(
            "mzd-boot-removable-disk-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // 1. Absent /sys/block/sdb (USB stick physically unplugged) -> removed
        assert!(is_removable_disk_absent_or_empty_at(&base, "sdb"));

        // 2. Present /sys/block/sda with size > 0 (SD card / USB stick still inserted) -> plugged
        let sda = base.join("sda");
        std::fs::create_dir_all(&sda).unwrap();
        std::fs::write(sda.join("size"), "15633408\n").unwrap();
        assert!(!is_removable_disk_absent_or_empty_at(&base, "sda"));

        // 3. Present /sys/block/sda with size == 0 (SD ejected from Mazda HS-COMBO reader!) -> removed
        std::fs::write(sda.join("size"), "0\n").unwrap();
        assert!(is_removable_disk_absent_or_empty_at(&base, "sda"));

        // 4. Present /sys/block/sda with missing `size` (mid-unplug race) -> removed
        std::fs::remove_file(sda.join("size")).unwrap();
        assert!(is_removable_disk_absent_or_empty_at(&base, "sda"));

        #[cfg(target_os = "linux")]
        {
            // 5. Linux `sd_open()` media-absent errnos (ENOENT/ENXIO/ENODEV/ENOMEDIUM) vs EACCES/EBUSY
            assert!(is_media_absent_open_errno(Some(2))); // ENOENT
            assert!(is_media_absent_open_errno(Some(6))); // ENXIO
            assert!(is_media_absent_open_errno(Some(19))); // ENODEV
            assert!(is_media_absent_open_errno(Some(123))); // ENOMEDIUM
            assert!(!is_media_absent_open_errno(Some(13))); // EACCES
            assert!(!is_media_absent_open_errno(Some(16))); // EBUSY
            assert!(!is_media_absent_open_errno(None));
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn vip_menu_link_polls_and_decodes_calibrated_atod_battery_mv() {
        // Exact match with Mazda Gen-1 DPS-150 calibration (`18.367 mV/LSB + 186 mV`)
        assert_eq!(
            decode_vip_atod_battery_mv(&741u16.to_le_bytes()),
            Some(13_796)
        );
        assert_eq!(
            decode_vip_atod_battery_mv(&643u16.to_le_bytes()),
            Some(11_996)
        );
        assert_eq!(
            decode_vip_atod_battery_mv(&580u16.to_le_bytes()),
            Some(10_839)
        );
        // Invalid / out-of-range counts ignored
        assert_eq!(decode_vip_atod_battery_mv(&0u16.to_le_bytes()), None);
        assert_eq!(decode_vip_atod_battery_mv(&0xffffu16.to_le_bytes()), None);
        assert_eq!(decode_vip_atod_battery_mv(&[0x01]), None);

        let mut link = VipMenuLink::new();
        link.enqueue_startup_handshake();
        let mut saw_atod_req = false;
        let mut out = Vec::new();
        for _ in 0..16 {
            let (tx, sent) = link.next_tx_frame();
            if sent && u16::from_le_bytes([tx[0], tx[1]]) == VIP_MSG_ATOD_REQUEST_1 {
                assert_eq!(tx[2], 1);
                assert_eq!(tx[3], VIP_ATOD_BATTERY_CHANNEL);
                saw_atod_req = true;
            }
            link.on_rx_frame(&VIP_FRAME_ACK, sent, &mut out);
        }
        assert!(
            saw_atod_req,
            "startup handshake must queue VIP ATOD battery poll"
        );
        assert_eq!(link.last_battery_mv, None);

        let rx_low = encode_vip_frame(VIP_MSG_ATOD_RESPONSE_1, &580u16.to_le_bytes());
        link.on_rx_frame(&rx_low, false, &mut out);
        assert_eq!(link.last_battery_mv, Some(10_839));
    }

    #[test]
    fn pump_vip_burst_drains_20_frame_can_flood_and_commander_rotate_with_immediate_acks() {
        // Simulate a real stop-and-wait Renesas VIP MCU on Stock 3.0.35 (`VIP_IRQ` unexported ->
        // `irq == false`): VIP returns `VIP_FRAME_IDLE` while clocking in our `VIP_FRAME_ACK` and
        // ONLY advances its TX FIFO to the next queued frame AFTER receiving `VIP_FRAME_ACK`!
        let can_ids: [u16; 20] = [
            0x0100, 0x0107, 0x0118, 0x0119, 0x011a, 0x011b, 0x0123, 0x015b, 0x0100, 0x0107, 0x0119,
            0x011a, 0x011b, 0x0123, 0x015b, 0x0100, 0x0107, 0x0119, 0x011b, 0x0123,
        ];
        let mut vip_fifo: VecDeque<[u8; VIP_FRAME_LEN]> = can_ids
            .iter()
            .enumerate()
            .map(|(i, &id)| encode_vip_frame(id, &[0x01, i as u8, 0x00, 0x00]))
            .collect();
        vip_fifo.push_back(encode_vip_frame(0x0086, &[1])); // Trailing Commander RotateCw!

        let mut link = VipMenuLink::new();
        let mut out = Vec::new();
        let mut sleeps = Vec::new();
        let mut acks_seen_by_vip = 0usize;
        let mut awaiting_host_ack = false;

        let stats = pump_vip_burst(
            &mut link,
            &mut out,
            VIP_PUMP_MAX_BURST,
            false,
            |tx, rx, _cs| {
                if *tx == VIP_FRAME_ACK {
                    acks_seen_by_vip += 1;
                    if awaiting_host_ack {
                        let _ = vip_fifo.pop_front();
                        awaiting_host_ack = false;
                    }
                    // Realistic stop-and-wait VIP returns IDLE during host's ACK transfer!
                    *rx = VIP_FRAME_IDLE;
                    true
                } else if !awaiting_host_ack {
                    if let Some(&front) = vip_fifo.front() {
                        *rx = front;
                        awaiting_host_ack = true;
                    } else {
                        *rx = VIP_FRAME_IDLE;
                    }
                    true
                } else {
                    *rx = VIP_FRAME_IDLE;
                    true
                }
            },
            || false, // Stock 3.0.35 blind polling (`gpio42` unexported)
            |d| sleeps.push(d),
        );

        assert!(
            vip_fifo.is_empty(),
            "entire 21-frame VIP FIFO must drain in one burst"
        );
        assert_eq!(out, vec![MenuInput::RotateCw]);
        assert_eq!(
            acks_seen_by_vip, 21,
            "every received frame must be ACKed in-burst"
        );
        assert!(!link.has_pending_tx(), "ZERO un-ACKed exits permitted");
        assert_eq!(stats.non_idle_rx, 21);
        assert_eq!(stats.transfers, 43, "21 Data + 21 ACK + 1 final IDLE probe");
        assert!(!stats.hit_burst_cap);
        assert!(stats.is_busy());
        assert_eq!(sleeps.len(), 42);
        assert!(sleeps
            .iter()
            .all(|&d| d == Duration::from_millis(VIP_BLIND_POLL_INTER_FRAME_DELAY_MS)));

        // Idle follow-up poll exits in 1 transfer with 0 sleeps and `is_busy() == false`.
        let mut idle_sleeps = 0usize;
        let idle_stats = pump_vip_burst(
            &mut link,
            &mut out,
            VIP_PUMP_MAX_BURST,
            false,
            |_tx, rx, _cs| {
                *rx = VIP_FRAME_IDLE;
                true
            },
            || false,
            |_| idle_sleeps += 1,
        );
        assert_eq!(idle_stats.transfers, 1);
        assert_eq!(idle_stats.non_idle_rx, 0);
        assert!(!idle_stats.is_busy());
        assert_eq!(idle_sleeps, 0);

        // Hardware `VIP_IRQ` active drains multi-frame bursts with 0 blind-poll sleeps.
        let mut irq_fifo: VecDeque<[u8; VIP_FRAME_LEN]> = VecDeque::from([
            encode_vip_frame(0x0100, &[0x01, 0x02, 0x03, 0x04]),
            encode_vip_frame(0x0087, &[1]),
        ]);
        let irq_low = std::cell::Cell::new(!irq_fifo.is_empty());
        let mut irq_sleeps = 0usize;
        let mut irq_await_ack = false;
        out.clear();
        let irq_stats = pump_vip_burst(
            &mut link,
            &mut out,
            VIP_PUMP_MAX_BURST,
            true,
            |tx, rx, _cs| {
                if *tx == VIP_FRAME_ACK {
                    if irq_await_ack {
                        let _ = irq_fifo.pop_front();
                        irq_await_ack = false;
                    }
                    *rx = VIP_FRAME_IDLE;
                } else if let Some(&f) = irq_fifo.front() {
                    *rx = f;
                    irq_await_ack = true;
                } else {
                    *rx = VIP_FRAME_IDLE;
                }
                irq_low.set(!irq_fifo.is_empty());
                true
            },
            || irq_low.get(),
            |_| irq_sleeps += 1,
        );
        assert_eq!(out, vec![MenuInput::RotateCcw]);
        assert_eq!(irq_sleeps, 0);
        assert_eq!(irq_stats.non_idle_rx, 2);
        assert_eq!(
            irq_stats.transfers, 4,
            "2 Data + 2 ACK, 0 wasted blind probe"
        );
        assert!(!link.has_pending_tx());

        // Heavy 30-frame flood exceeding `VIP_PUMP_MAX_BURST` flushes the final ACK (zero un-ACKed
        // frames on exit!) and reports `hit_burst_cap == true` so caller skips idle sleep.
        let mut heavy_fifo: VecDeque<[u8; VIP_FRAME_LEN]> = (0..30u8)
            .map(|i| encode_vip_frame(0x0100, &[i, 0, 0, 0]))
            .collect();
        let mut heavy_await_ack = false;
        let mut heavy_link = VipMenuLink::new();
        let heavy_stats = pump_vip_burst(
            &mut heavy_link,
            &mut out,
            VIP_PUMP_MAX_BURST,
            false,
            |tx, rx, _cs| {
                if *tx == VIP_FRAME_ACK {
                    if heavy_await_ack {
                        let _ = heavy_fifo.pop_front();
                        heavy_await_ack = false;
                    }
                    *rx = VIP_FRAME_IDLE;
                } else if let Some(&f) = heavy_fifo.front() {
                    *rx = f;
                    heavy_await_ack = true;
                } else {
                    *rx = VIP_FRAME_IDLE;
                }
                true
            },
            || false,
            |_| {},
        );
        assert!(heavy_stats.hit_burst_cap);
        assert!(heavy_stats.is_busy());
        assert_eq!(
            heavy_link.tx_ctrl_kind, 0,
            "must never exit with un-ACKed frame"
        );
        assert!(!heavy_await_ack);

        // Noisy / disconnected 0xFF SPI bus is bounded to 4 transfers (never burns 48 x 2 ms).
        let mut noisy_link = VipMenuLink::new();
        let noisy_stats = pump_vip_burst(
            &mut noisy_link,
            &mut out,
            VIP_PUMP_MAX_BURST,
            false,
            |_tx, rx, _cs| {
                *rx = [0xff; VIP_FRAME_LEN];
                true
            },
            || false,
            |_| {},
        );
        assert_eq!(noisy_stats.transfers, 4);
    }

    #[test]
    fn vip_0x00e0_active_high_day_polarity_and_zero_0x0118_oscillation() {
        let mut link = VipMenuLink::new();
        let mut out = Vec::new();

        // 1. Real-car `0x00e0` polarity: bit 0 is active-high DAY mode (`0x01 = Day`, `0x00 = Night`).
        let f_day_00e0 = encode_vip_frame(VIP_MSG_CAN_DAY_MODE, &[0x01]);
        assert!(link.on_rx_frame(&f_day_00e0, false, &mut out));
        assert_eq!(
            link.desired_lvds_brightness,
            Some(LVDS_BRIGHTNESS_DAY),
            "0x00e0 [0x01] MUST decode as DAY (8000)"
        );

        // 2. Alternating `0x00e0 [0x01]` (Day) with `0x0118` (headlights=1, dimmer=28, cancel=0)
        //    MUST NEVER fight or oscillate brightness!
        let f_hec_hl_on = encode_vip_frame(
            VIP_MSG_HEC_ILLUMINATION_STATUS,
            &[0x1f, 0, 1, 1, 28, 0, 0, 0, 0, 0, 0],
        );
        let mut last_sent = LVDS_BRIGHTNESS_DAY;
        let mut uart_writes = 0usize;
        for _ in 0..8 {
            link.on_rx_frame(&f_hec_hl_on, false, &mut out);
            let lvl = link.desired_lvds_brightness.unwrap();
            assert_eq!(lvl, LVDS_BRIGHTNESS_DAY);
            if lvl.abs_diff(last_sent) >= 150 {
                uart_writes += 1;
                last_sent = lvl;
            }
            link.on_rx_frame(&f_day_00e0, false, &mut out);
            let lvl = link.desired_lvds_brightness.unwrap();
            assert_eq!(lvl, LVDS_BRIGHTNESS_DAY);
            if lvl.abs_diff(last_sent) >= 150 {
                uart_writes += 1;
                last_sent = lvl;
            }
        }
        assert_eq!(
            uart_writes, 0,
            "0x00e0 and 0x0118 must never oscillate brightness"
        );
        assert_eq!(link.last_dimmer_pct, 28);

        // 3. Night transition via 1-byte `0x00e0 [0x00]` MUST preserve cluster dimmer `28%`
        //    (never clamping <50% back up to 50%) so alternating 1-byte `0x00e0` + `0x0118`
        //    produces identical `LVDS_BRIGHTNESS_NIGHT_MIN` (`1800`) with 0 oscillation!
        let f_night_00e0 = encode_vip_frame(VIP_MSG_CAN_DAY_MODE, &[0x00]);
        link.on_rx_frame(&f_night_00e0, false, &mut out);
        assert_eq!(
            link.desired_lvds_brightness,
            Some(LVDS_BRIGHTNESS_NIGHT_MIN)
        );
        assert_eq!(link.last_dimmer_pct, 28);
        last_sent = LVDS_BRIGHTNESS_NIGHT_MIN;
        for _ in 0..8 {
            link.on_rx_frame(&f_hec_hl_on, false, &mut out);
            assert_eq!(
                link.desired_lvds_brightness,
                Some(LVDS_BRIGHTNESS_NIGHT_MIN)
            );
            assert!(link.desired_lvds_brightness.unwrap().abs_diff(last_sent) < 150);
            link.on_rx_frame(&f_night_00e0, false, &mut out);
            assert_eq!(
                link.desired_lvds_brightness,
                Some(LVDS_BRIGHTNESS_NIGHT_MIN)
            );
            assert!(link.desired_lvds_brightness.unwrap().abs_diff(last_sent) < 150);
        }

        // 4. Optional 2-byte `0x00e0 [0x00, 84]` updates `last_dimmer_pct` and matches `0x0118`.
        let f_night_84 = encode_vip_frame(VIP_MSG_CAN_DAY_MODE, &[0x00, 84]);
        link.on_rx_frame(&f_night_84, false, &mut out);
        let expected_84 = compute_lvds_brightness_level(true, 84);
        assert_eq!(link.last_dimmer_pct, 84);
        assert_eq!(link.desired_lvds_brightness, Some(expected_84));
        let f_hec_84 = encode_vip_frame(
            VIP_MSG_HEC_ILLUMINATION_STATUS,
            &[0x1f, 0, 1, 1, 84, 0, 0, 0, 0, 0, 0],
        );
        link.on_rx_frame(&f_hec_84, false, &mut out);
        assert_eq!(link.desired_lvds_brightness, Some(expected_84));
    }

    #[cfg(unix)]
    #[test]
    fn vip_irq_pin_cached_pread_handles_missing_active_low_and_aliases() {
        let base = std::env::temp_dir().join(format!(
            "mzd-boot-vip-irq-pin-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // 1. Missing gpio42 (Stock 3.0.35 unexported) -> closed fd, always false (0 syscalls).
        let missing = VipIrqPin::open_at(&base, VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
        assert!(!missing.is_open());
        assert!(!missing.is_asserted());

        // 2. Numeric gpio42 (Linux 7 active-low hardware, sysfs active_low=0): "0" = asserted.
        let g42 = base.join("gpio42");
        std::fs::create_dir_all(&g42).unwrap();
        std::fs::write(g42.join("direction"), "out\n").unwrap();
        std::fs::write(g42.join("active_low"), "0\n").unwrap();
        std::fs::write(g42.join("value"), "1\n").unwrap();
        let pin = VipIrqPin::open_at(&base, VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
        assert!(pin.is_open());
        assert_eq!(
            std::fs::read_to_string(g42.join("direction")).unwrap(),
            "in\n"
        );
        assert!(!pin.is_asserted());
        // Toggle underlying file in-place: cached `pread` fd observes updated value immediately!
        std::fs::write(g42.join("value"), "0\n").unwrap();
        assert!(pin.is_asserted());
        std::fs::write(g42.join("value"), "1\n").unwrap();
        assert!(!pin.is_asserted());

        // 3. Named alias with sysfs `active_low=1` (inverted): "1" = asserted, "0" = idle.
        let alias = base.join("VIP Interrupt");
        std::fs::create_dir_all(&alias).unwrap();
        std::fs::write(alias.join("active_low"), "1\n").unwrap();
        std::fs::write(alias.join("value"), "1\n").unwrap();
        let alias_pin = VipIrqPin::open_at(&base, VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
        assert!(alias_pin.is_open());
        assert!(alias_pin.is_asserted());
        std::fs::write(alias.join("value"), "0\n").unwrap();
        assert!(!alias_pin.is_asserted());

        // 4. Symlink `value` file is rejected fail-closed.
        let sym_root = base.join("sym-root");
        let sym_dir = sym_root.join("gpio42");
        std::fs::create_dir_all(&sym_dir).unwrap();
        let target = sym_root.join("real_val");
        std::fs::write(&target, "0\n").unwrap();
        std::os::unix::fs::symlink(&target, sym_dir.join("value")).unwrap();
        let sym_pin = VipIrqPin::open_at(&sym_root, VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
        assert!(!sym_pin.is_open());
        assert!(!sym_pin.is_asserted());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn non_blocking_job_try_take_never_stalls_and_cooperatively_cancels() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        // 1. Slow background job: `try_take()` returns None in << 5 ms without blocking,
        //    then yields the exact result once the worker finishes.
        let gate = Arc::new(AtomicBool::new(false));
        let gate_worker = Arc::clone(&gate);
        let mut job = NonBlockingJob::spawn("test-nb-ok", move |_cancel| {
            while !gate_worker.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(2));
            }
            42u32
        })
        .expect("spawn ok");
        let t0 = Instant::now();
        assert!(job.try_take().is_none());
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "try_take MUST be strictly non-blocking"
        );
        gate.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(2);
        let got = loop {
            if let Some(res) = job.try_take() {
                break res;
            }
            assert!(Instant::now() < deadline, "worker did not finish in time");
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(got.unwrap(), 42);

        // 2. Cooperative cancel via `join_with_keepalive(true, ...)` aborts long work quickly
        //    and invokes the keepalive callback while joining.
        let cancel_job = NonBlockingJob::spawn("test-nb-cancel", move |cancel| {
            let mut ticks = 0u32;
            while !cancel.load(Ordering::Relaxed) {
                ticks += 1;
                std::thread::sleep(Duration::from_millis(2));
                if ticks > 2000 {
                    return false;
                }
            }
            true
        })
        .expect("spawn cancel");
        let mut keepalives = 0u32;
        let saw_cancel = cancel_job
            .join_with_keepalive(true, Duration::from_millis(5), || {
                keepalives += 1;
            })
            .expect("join ok");
        assert!(saw_cancel);
        assert!(keepalives >= 1);

        // 3. `should_poll_scratch_scanner` gates LiveScratchScanner strictly to ConfirmUninstall!
        assert!(!should_poll_scratch_scanner(
            true,
            &crate::state::Screen::Main { focus: 0 }
        ));
        assert!(!should_poll_scratch_scanner(
            true,
            &crate::state::Screen::MainWithUsb { focus: 0 }
        ));
        assert!(!should_poll_scratch_scanner(
            true,
            &crate::state::Screen::ConfirmInstall {
                focus: 0,
                return_to: crate::state::ReturnScreen::MainWithUsb,
            }
        ));
        assert!(!should_poll_scratch_scanner(
            true,
            &crate::state::Screen::Recovery {
                focus: 0,
                countdown_s: 12,
                paused: false,
            }
        ));
        assert!(!should_poll_scratch_scanner(
            false,
            &crate::state::Screen::ConfirmUninstall {
                focus: 0,
                return_to: crate::state::ReturnScreen::Main,
            }
        ));
        assert!(should_poll_scratch_scanner(
            true,
            &crate::state::Screen::ConfirmUninstall {
                focus: 0,
                return_to: crate::state::ReturnScreen::Main,
            }
        ));

        // 4. Wave 17B / Wave 20D: LVDS sleep mode 6 command checksum, zero transient sub-second
        //    `"Restarting..."` / `"Starting <OS>..."` transition flash screens across ALL boot and
        //    restart exit actions, and stale LiveScratchScanner reset on leaving ConfirmUninstall!
        let sleep_sum: u8 = LVDS_SLEEP_MODE_CMD[..10]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        assert_eq!(sleep_sum, LVDS_SLEEP_MODE_CMD[10]);
        assert_eq!(LVDS_SLEEP_MODE_CMD[10], 0x87);

        let dummy_usb = UsbBundleInfo {
            bundle_dir: PathBuf::from("/tmp/usb"),
            id: Some("greenlight".to_string()),
            name: "Greenlight".to_string(),
            version: Some("2.0.0".to_string()),
            kernel_path: PathBuf::from("/tmp/usb/zImage"),
            kernel_sha256: "00".repeat(32),
            dtb_path: PathBuf::from("/tmp/usb/board.dtb"),
            dtb_sha256: "11".repeat(32),
            initramfs_path: None,
            initramfs_sha256: None,
            two_stage: None,
            rootfs_tar_sha256: None,
            cmdline: None,
            bundled_mzd_boot_sha256: None,
            bundled_mzd_boot_version: None,
            install_tips: Vec::new(),
        };
        assert_eq!(
            standalone_transition_title(&MenuAction::Restart, "Greenlight"),
            None,
            "Restart must blank LVDS dark immediately with zero 'Restarting...' flash!"
        );
        assert_eq!(
            standalone_transition_title(&MenuAction::BootStock, "Greenlight"),
            None
        );
        assert_eq!(
            standalone_transition_title(&MenuAction::BootInstalled, "Greenlight"),
            None,
            "BootInstalled must blank dark immediately with zero sub-second 'Starting...' flash!"
        );
        assert_eq!(
            standalone_transition_title(&MenuAction::TryUsb(Box::new(dummy_usb)), "Greenlight"),
            None,
            "TryUsb must blank dark immediately with zero sub-second 'Starting...' flash!"
        );

        let confirm_uninstall = crate::state::Screen::ConfirmUninstall {
            focus: 0,
            return_to: crate::state::ReturnScreen::Main,
        };
        let main_screen = crate::state::Screen::Main { focus: 0 };
        let progress_screen = crate::state::Screen::Progress {
            kind: crate::state::ProgressKind::Uninstalling,
            step_idx: 0,
            pct_override: None,
            eta_secs_override: None,
        };
        assert!(should_reset_scratch_on_transition(
            &confirm_uninstall,
            &main_screen,
            &MenuAction::None
        ));
        assert!(!should_reset_scratch_on_transition(
            &confirm_uninstall,
            &progress_screen,
            &MenuAction::UninstallStock
        ));
        assert!(!should_reset_scratch_on_transition(
            &main_screen,
            &confirm_uninstall,
            &MenuAction::None
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_scratch_scanner_reset_clears_cached_media_and_rejections() {
        let mut scanner = linux_hw::LiveScratchScanner::new();
        scanner.ready_dev = Some(("/dev/sdb1".to_string(), ScratchMedia::UsbDrive));
        scanner
            .rejected_devs
            .push(("/dev/sda1".to_string(), Some(ScratchIssue::ExfatSd)));
        scanner.busy_backoff.push((
            "/dev/sdc1".to_string(),
            Instant::now() + Duration::from_secs(2),
        ));
        scanner.last_issue = Some(ScratchIssue::ExfatSd);

        scanner.reset_on_leave_confirm_uninstall(|| {});
        assert!(scanner.ready_dev.is_none());
        assert!(scanner.rejected_devs.is_empty());
        assert!(scanner.busy_backoff.is_empty());
        assert!(scanner.last_issue.is_none());
    }
}
