// SPDX-License-Identifier: GPL-3.0-or-later
//! `/run/mzd/state.shm` — 64-byte `MZDS` atomic seqlock snapshot (`< 50 ns` zero-syscall read).
//!
//! Layout is byte-for-byte identical to `struct mzd_state_shm` in `sdk/include/mzd.h` with
//! zero implicit padding on 32-bit ARMv7 AAPCS and 64-bit ARM64/x86_64.

use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{align_of, offset_of, size_of};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{fence, AtomicU32, Ordering};

pub const MZD_STATE_MAGIC: [u8; 4] = *b"MZDS";
pub const MZD_STATE_VERSION: u16 = 1;
pub const MZD_STATE_SIZE: u16 = 64;

/// Bitmask constants for [`StateSnapshot::flags`].
pub struct MzdFlags;

impl MzdFlags {
    pub const REVERSE_GPIO: u32 = 1 << 0;
    pub const REVERSE_VIP: u32 = 1 << 1;
    pub const REVERSE_ACTIVE: u32 = 1 << 2;
    pub const ACC_ON: u32 = 1 << 3;
    pub const STEALTH_DARK: u32 = 1 << 4;
    pub const NIGHT_MODE: u32 = 1 << 5;
    pub const SCREEN_OFF: u32 = 1 << 6;
    pub const MUTED: u32 = 1 << 7;
    pub const BOSE_AMP: u32 = 1 << 8;
    pub const DRM_FAILOVER: u32 = 1 << 9;
    pub const PREWAKE_ACTIVE: u32 = 1 << 10;
    pub const QUIESCING: u32 = 1 << 11;
    pub const HAL_READY: u32 = 1 << 12;
    pub const PARKING_BRAKE: u32 = 1 << 13;
    pub const DUCKED: u32 = 1 << 14;
    pub const CAMERA_LOCKED: u32 = 1 << 15;
    /// Active Guest sent `CmdGuestReady` and `/run/mzd/healthy` is armed.
    pub const GUEST_READY: u32 = 1 << 16;
    /// Bluetooth pairing window is active (radio coex forced to `bt_coex_state=1`).
    pub const BT_PAIRING_ACTIVE: u32 = 1 << 17;
    /// Crash-loop recovery banner is displayed via `mzdd` DRM failover.
    pub const CRASH_RECOVERY: u32 = 1 << 18;
    /// Layer 1 is currently asserting hardware `POWER_HOLD` (`0x0043`).
    pub const POWER_HOLD_ACTIVE: u32 = 1 << 19;
    /// `battery_mv` was observed within `BATTERY_FRESH_TTL_MS` (valid & fresh).
    pub const BATTERY_FRESH: u32 = 1 << 20;
    /// Booted in Live-USB `Try` mode (`mzd_boot.live_usb=1` in `/proc/cmdline`).
    pub const LIVE_USB: u32 = 1 << 21;
}

/// Exact 64-byte shared-memory C-ABI layout (`struct mzd_state_shm`).
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MzdStateShm {
    pub magic: [u8; 4],
    pub version: u16,
    pub size_bytes: u16,
    pub seq: u32,
    pub flags: u32,
    pub mono_ms: u64,
    pub battery_mv: u16,
    pub speed_kph_x10: u16,
    pub steering_deg_x10: i16,
    pub backlight_pct: u8,
    pub scrim_alpha: u8,
    pub volume: u8,
    pub max_volume: u8,
    pub active_stream: u8,
    pub gear: u8,
    pub ignition: u8,
    pub camera_sig_state: u8,
    pub boot_phase: u8,
    pub power_phase: u8,
    pub _reserved: [u8; 24],
}

// Compile-time ABI proofs matching `sdk/include/mzd.h` byte-for-byte.
const _: () = {
    assert!(size_of::<MzdStateShm>() == 64);
    assert!(align_of::<MzdStateShm>() == 64);
    assert!(offset_of!(MzdStateShm, magic) == 0);
    assert!(offset_of!(MzdStateShm, version) == 4);
    assert!(offset_of!(MzdStateShm, size_bytes) == 6);
    assert!(offset_of!(MzdStateShm, seq) == 8);
    assert!(offset_of!(MzdStateShm, flags) == 12);
    assert!(offset_of!(MzdStateShm, mono_ms) == 16);
    assert!(offset_of!(MzdStateShm, battery_mv) == 24);
    assert!(offset_of!(MzdStateShm, speed_kph_x10) == 26);
    assert!(offset_of!(MzdStateShm, steering_deg_x10) == 28);
    assert!(offset_of!(MzdStateShm, backlight_pct) == 30);
    assert!(offset_of!(MzdStateShm, scrim_alpha) == 31);
    assert!(offset_of!(MzdStateShm, volume) == 32);
    assert!(offset_of!(MzdStateShm, max_volume) == 33);
    assert!(offset_of!(MzdStateShm, active_stream) == 34);
    assert!(offset_of!(MzdStateShm, gear) == 35);
    assert!(offset_of!(MzdStateShm, ignition) == 36);
    assert!(offset_of!(MzdStateShm, camera_sig_state) == 37);
    assert!(offset_of!(MzdStateShm, boot_phase) == 38);
    assert!(offset_of!(MzdStateShm, power_phase) == 39);
    assert!(offset_of!(MzdStateShm, _reserved) == 40);
};

impl Default for MzdStateShm {
    fn default() -> Self {
        Self {
            magic: MZD_STATE_MAGIC,
            version: MZD_STATE_VERSION,
            size_bytes: MZD_STATE_SIZE,
            seq: 0,
            flags: 0,
            mono_ms: 0,
            battery_mv: 0,
            speed_kph_x10: 0,
            steering_deg_x10: 0,
            backlight_pct: 0,
            scrim_alpha: 0,
            volume: 0,
            max_volume: crate::AMP_MAX_VOLUME_STANDARD,
            active_stream: 0,
            gear: 0,
            ignition: 0,
            camera_sig_state: 0,
            boot_phase: 0,
            power_phase: 0,
            _reserved: [0; 24],
        }
    }
}

/// Safe owned snapshot read atomically from `/run/mzd/state.shm`.
pub type StateSnapshot = MzdStateShm;

impl MzdStateShm {
    #[inline]
    pub fn is_valid_header(&self) -> bool {
        self.magic == MZD_STATE_MAGIC
            && self.version == MZD_STATE_VERSION
            && self.size_bytes == MZD_STATE_SIZE
    }

    #[inline]
    pub fn has_flag(&self, bit: u32) -> bool {
        (self.flags & bit) != 0
    }

    #[inline]
    pub fn is_reverse(&self) -> bool {
        self.has_flag(MzdFlags::REVERSE_ACTIVE)
    }

    #[inline]
    pub fn is_drm_failover(&self) -> bool {
        self.has_flag(MzdFlags::DRM_FAILOVER)
    }

    #[inline]
    pub fn is_hal_ready(&self) -> bool {
        self.has_flag(MzdFlags::HAL_READY)
    }

    #[inline]
    pub fn is_acc_on(&self) -> bool {
        self.has_flag(MzdFlags::ACC_ON)
    }

    #[inline]
    pub fn is_night_mode(&self) -> bool {
        self.has_flag(MzdFlags::NIGHT_MODE)
    }

    #[inline]
    pub fn is_muted(&self) -> bool {
        self.has_flag(MzdFlags::MUTED)
    }

    #[inline]
    pub fn is_bose_amp(&self) -> bool {
        self.has_flag(MzdFlags::BOSE_AMP)
    }

    #[inline]
    pub fn is_guest_ready(&self) -> bool {
        self.has_flag(MzdFlags::GUEST_READY)
    }

    #[inline]
    pub fn is_bt_pairing_active(&self) -> bool {
        self.has_flag(MzdFlags::BT_PAIRING_ACTIVE)
    }

    #[inline]
    pub fn is_crash_recovery(&self) -> bool {
        self.has_flag(MzdFlags::CRASH_RECOVERY)
    }

    #[inline]
    pub fn is_power_hold_active(&self) -> bool {
        self.has_flag(MzdFlags::POWER_HOLD_ACTIVE)
    }

    #[inline]
    pub fn is_battery_fresh(&self) -> bool {
        self.has_flag(MzdFlags::BATTERY_FRESH)
    }

    #[inline]
    pub fn is_live_usb(&self) -> bool {
        self.has_flag(MzdFlags::LIVE_USB)
    }

    #[inline]
    pub fn speed_kph(&self) -> f32 {
        f32::from(self.speed_kph_x10) * 0.1
    }

    #[inline]
    pub fn steering_deg(&self) -> f32 {
        f32::from(self.steering_deg_x10) * 0.1
    }

    #[inline]
    pub fn battery_mv_opt(&self) -> Option<u16> {
        (self.battery_mv > 0 && self.battery_mv <= crate::MAX_PLAUSIBLE_BATTERY_MV)
            .then_some(self.battery_mv)
    }

    /// Encode this snapshot into 16 native-endian `u32` words for UB-free atomic transport.
    #[inline]
    pub fn to_words(&self) -> [u32; 16] {
        #[cfg(target_endian = "little")]
        {
            // SAFETY: `MzdStateShm` is `#[repr(C, align(64))]`, exactly 64 bytes with zero
            // implicit padding (proven by compile-time `size_of` + `offset_of!` assertions above),
            // and every field is a primitive integer/byte array valid for any bit pattern.
            // On little-endian targets its in-memory representation equals `[u32; 16]` verbatim.
            unsafe { std::mem::transmute::<Self, [u32; 16]>(*self) }
        }
        #[cfg(not(target_endian = "little"))]
        {
            let mut bytes = [0u8; 64];
            bytes[0..4].copy_from_slice(&self.magic);
            bytes[4..6].copy_from_slice(&self.version.to_le_bytes());
            bytes[6..8].copy_from_slice(&self.size_bytes.to_le_bytes());
            bytes[8..12].copy_from_slice(&self.seq.to_le_bytes());
            bytes[12..16].copy_from_slice(&self.flags.to_le_bytes());
            bytes[16..24].copy_from_slice(&self.mono_ms.to_le_bytes());
            bytes[24..26].copy_from_slice(&self.battery_mv.to_le_bytes());
            bytes[26..28].copy_from_slice(&self.speed_kph_x10.to_le_bytes());
            bytes[28..30].copy_from_slice(&self.steering_deg_x10.to_le_bytes());
            bytes[30] = self.backlight_pct;
            bytes[31] = self.scrim_alpha;
            bytes[32] = self.volume;
            bytes[33] = self.max_volume;
            bytes[34] = self.active_stream;
            bytes[35] = self.gear;
            bytes[36] = self.ignition;
            bytes[37] = self.camera_sig_state;
            bytes[38] = self.boot_phase;
            bytes[39] = self.power_phase;
            bytes[40..64].copy_from_slice(&self._reserved);
            let mut words = [0u32; 16];
            for (i, chunk) in bytes.chunks_exact(4).enumerate() {
                words[i] = u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            }
            words
        }
    }

    /// Decode 16 native-endian `u32` words copied from shared memory with zero stack copies.
    #[inline]
    pub fn from_words(words: &[u32; 16]) -> Self {
        #[cfg(target_endian = "little")]
        {
            // SAFETY: `MzdStateShm` is `#[repr(C, align(64))]`, exactly 64 bytes with zero
            // implicit padding (proven by compile-time `size_of` + `offset_of!` assertions above),
            // and every field accepts all bit patterns.
            unsafe { std::mem::transmute::<[u32; 16], Self>(*words) }
        }
        #[cfg(not(target_endian = "little"))]
        {
            let mut bytes = [0u8; 64];
            for (i, w) in words.iter().enumerate() {
                bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_ne_bytes());
            }
            let mut reserved = [0u8; 24];
            reserved.copy_from_slice(&bytes[40..64]);
            Self {
                magic: [bytes[0], bytes[1], bytes[2], bytes[3]],
                version: u16::from_le_bytes([bytes[4], bytes[5]]),
                size_bytes: u16::from_le_bytes([bytes[6], bytes[7]]),
                seq: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
                flags: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
                mono_ms: u64::from_le_bytes([
                    bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22],
                    bytes[23],
                ]),
                battery_mv: u16::from_le_bytes([bytes[24], bytes[25]]),
                speed_kph_x10: u16::from_le_bytes([bytes[26], bytes[27]]),
                steering_deg_x10: i16::from_le_bytes([bytes[28], bytes[29]]),
                backlight_pct: bytes[30],
                scrim_alpha: bytes[31],
                volume: bytes[32],
                max_volume: bytes[33],
                active_stream: bytes[34],
                gear: bytes[35],
                ignition: bytes[36],
                camera_sig_state: bytes[37],
                boot_phase: bytes[38],
                power_phase: bytes[39],
                _reserved: reserved,
            }
        }
    }
}

/// Lock-free read-only seqlock reader for `/run/mzd/state.shm` (`< 50 ns` per read).
pub struct StateShmReader {
    ptr: *const AtomicU32,
    _file: File,
}

unsafe impl Send for StateShmReader {}
unsafe impl Sync for StateShmReader {}

impl StateShmReader {
    /// Open `$MZD_RUN_DIR/state.shm` (default `/run/mzd/state.shm`) read-only.
    pub fn open_default() -> io::Result<Self> {
        Self::open(&crate::default_state_shm_path())
    }

    /// Open a specific `state.shm` path read-only (`O_NOFOLLOW`) and map the 64-byte seqlock page.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let len = file.metadata()?.len();
        if len < usize::from(MZD_STATE_SIZE) as u64 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("state.shm too small ({len} < {MZD_STATE_SIZE})"),
            ));
        }
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                usize::from(MZD_STATE_SIZE),
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            ptr: mapped as *const AtomicU32,
            _file: file,
        })
    }

    /// Read a consistent 64-byte snapshot with zero syscalls (`< 50 ns` host / `< 200 ns` ARMv7).
    /// Returns `None` only if the header is invalid or the writer remained contended across 64 spins.
    #[inline]
    pub fn try_read(&self) -> Option<StateSnapshot> {
        const EXPECTED_W0: u32 = u32::from_ne_bytes(MZD_STATE_MAGIC);
        const EXPECTED_W1: u32 = u32::from_ne_bytes([
            MZD_STATE_VERSION as u8,
            (MZD_STATE_VERSION >> 8) as u8,
            MZD_STATE_SIZE as u8,
            (MZD_STATE_SIZE >> 8) as u8,
        ]);

        let words: &[AtomicU32; 16] = unsafe { &*(self.ptr as *const [AtomicU32; 16]) };
        for _ in 0..64 {
            let s1 = words[2].load(Ordering::Acquire);
            if (s1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            // Explicit unrolled word loads avoid loop + intermediate `[u8; 64]` stack-copy
            // overhead under workspace `opt-level = "z"` (critical on 1 GHz ARMv7 Cortex-A9).
            let w0 = words[0].load(Ordering::Relaxed);
            let w1 = words[1].load(Ordering::Relaxed);
            let w3 = words[3].load(Ordering::Relaxed);
            let w4 = words[4].load(Ordering::Relaxed);
            let w5 = words[5].load(Ordering::Relaxed);
            let w6 = words[6].load(Ordering::Relaxed);
            let w7 = words[7].load(Ordering::Relaxed);
            let w8 = words[8].load(Ordering::Relaxed);
            let w9 = words[9].load(Ordering::Relaxed);
            let w10 = words[10].load(Ordering::Relaxed);
            let w11 = words[11].load(Ordering::Relaxed);
            let w12 = words[12].load(Ordering::Relaxed);
            let w13 = words[13].load(Ordering::Relaxed);
            let w14 = words[14].load(Ordering::Relaxed);
            let w15 = words[15].load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            let s2 = words[2].load(Ordering::Relaxed);
            if s1 == s2 {
                if w0 != EXPECTED_W0 || w1 != EXPECTED_W1 {
                    return None;
                }
                return Some(MzdStateShm::from_words(&[
                    w0, w1, s1, w3, w4, w5, w6, w7, w8, w9, w10, w11, w12, w13, w14, w15,
                ]));
            }
        }
        None
    }

    /// Read a consistent snapshot, falling back to `MzdStateShm::default()` if uninitialized.
    #[inline]
    pub fn read(&self) -> StateSnapshot {
        self.try_read().unwrap_or_default()
    }
}

impl Drop for StateShmReader {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::munmap(self.ptr as *mut libc::c_void, usize::from(MZD_STATE_SIZE));
        }
    }
}

/// Single-writer seqlock publisher used by `mzdd` and `mzdd-sim`.
pub struct StateShmWriter {
    ptr: *const AtomicU32,
    seq: u32,
    _file: File,
}

unsafe impl Send for StateShmWriter {}

impl StateShmWriter {
    /// Create or reuse `path` (64 bytes, `O_NOFOLLOW`, `0640`, never `O_TRUNC`), initialize the
    /// `MZDS` header, and map RW.
    ///
    /// Reusing an existing file without `O_TRUNC` prevents `SIGBUS` in live `mmap`ed Guests when
    /// `mzdd` restarts, and advances `seq` past the previous writer's counter so readers observe
    /// updates seamlessly.
    pub fn create(path: &Path, initial: &StateSnapshot) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o640)
            .open(path)?;
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o640) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let existing_len = file.metadata()?.len();
        if existing_len < u64::from(MZD_STATE_SIZE) {
            file.set_len(u64::from(MZD_STATE_SIZE))?;
        }
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                usize::from(MZD_STATE_SIZE),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let seed_seq = if existing_len >= u64::from(MZD_STATE_SIZE) {
            let words: &[AtomicU32; 16] = unsafe { &*(mapped as *const [AtomicU32; 16]) };
            let existing_seq = words[2].load(Ordering::Acquire);
            (existing_seq & !1).wrapping_add(2)
        } else {
            0
        };
        let mut writer = Self {
            ptr: mapped as *const AtomicU32,
            seq: seed_seq,
            _file: file,
        };
        writer.publish(initial);
        Ok(writer)
    }

    /// Atomically publish a new 64-byte snapshot via the seqlock protocol.
    pub fn publish(&mut self, state: &StateSnapshot) {
        let mut normalized = *state;
        normalized.magic = MZD_STATE_MAGIC;
        normalized.version = MZD_STATE_VERSION;
        normalized.size_bytes = MZD_STATE_SIZE;

        let words: &[AtomicU32; 16] = unsafe { &*(self.ptr as *const [AtomicU32; 16]) };
        let odd_seq = self.seq.wrapping_add(1) | 1;
        let even_seq = odd_seq.wrapping_add(1);
        normalized.seq = even_seq;
        let payload = normalized.to_words();

        // 1. Mark writer active (odd seq) with Release fence before mutating payload words.
        words[2].store(odd_seq, Ordering::Relaxed);
        fence(Ordering::Release);

        // 2. Store all non-seq payload words.
        for (i, &w) in payload.iter().enumerate() {
            if i != 2 {
                words[i].store(w, Ordering::Relaxed);
            }
        }

        // 3. Publish consistent even seq with Release ordering.
        words[2].store(even_seq, Ordering::Release);
        self.seq = even_seq;
    }
}

impl Drop for StateShmWriter {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::munmap(self.ptr as *mut libc::c_void, usize::from(MZD_STATE_SIZE));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn seqlock_roundtrip_and_concurrent_tear_free_reads() {
        let dir = std::env::temp_dir().join(format!("mzd-shm-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.shm");

        let init = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
            mono_ms: 1234,
            battery_mv: 13_920,
            speed_kph_x10: 540,
            steering_deg_x10: -125,
            backlight_pct: 70,
            scrim_alpha: 16,
            volume: 24,
            max_volume: 63,
            active_stream: 0,
            gear: 4,
            ignition: 2,
            camera_sig_state: 2,
            boot_phase: 2,
            ..Default::default()
        };
        let mut writer = StateShmWriter::create(&path, &init).unwrap();
        let reader = StateShmReader::open(&path).unwrap();

        let snap = reader.try_read().expect("valid initial snapshot");
        assert_eq!(snap.magic, *b"MZDS");
        assert_eq!(snap.version, 1);
        assert_eq!(snap.size_bytes, 64);
        assert_eq!(snap.mono_ms, 1234);
        assert_eq!(snap.battery_mv_opt(), Some(13_920));
        assert!((snap.speed_kph() - 54.0).abs() < 0.01);
        assert!((snap.steering_deg() - (-12.5)).abs() < 0.01);
        assert_eq!(snap.backlight_pct, 70);
        assert_eq!(snap.scrim_alpha, 16);
        assert_eq!(snap.volume, 24);
        assert_eq!(snap.max_volume, 63);
        assert!(snap.is_acc_on());
        assert!(snap.is_hal_ready());
        assert!(!snap.is_reverse());

        // Concurrent writer/reader stress test: publish an invariant-satisfying seed (0, 0, 0)
        // BEFORE spawning the reader so the reader never observes the non-stress `init` snapshot
        // (`mono_ms = 1234`, `speed_kph_x10 = 540`) if scheduled ahead of `i = 1`.
        writer.publish(&StateSnapshot {
            flags: MzdFlags::ACC_ON,
            mono_ms: 0,
            speed_kph_x10: 0,
            volume: 0,
            max_volume: 63,
            ..Default::default()
        });
        let started = Arc::new(AtomicBool::new(false));
        let started_r = Arc::clone(&started);
        let done = Arc::new(AtomicBool::new(false));
        let done_r = Arc::clone(&done);
        let reader_thread = thread::spawn(move || {
            started_r.store(true, Ordering::Release);
            let mut reads = 0u64;
            while !done_r.load(Ordering::Relaxed) || reads == 0 {
                if let Some(s) = reader.try_read() {
                    // Writer sets speed_kph_x10 == (mono_ms % 1000) and volume == (mono_ms % 64)
                    assert_eq!(u64::from(s.speed_kph_x10), s.mono_ms % 1000);
                    assert_eq!(u64::from(s.volume), s.mono_ms % 64);
                    reads += 1;
                }
            }
            reads
        });
        while !started.load(Ordering::Acquire) {
            thread::yield_now();
        }

        for i in 1u64..=10_000 {
            let st = StateSnapshot {
                flags: MzdFlags::ACC_ON
                    | if i % 2 == 0 {
                        MzdFlags::REVERSE_ACTIVE
                    } else {
                        0
                    },
                mono_ms: i,
                speed_kph_x10: (i % 1000) as u16,
                volume: (i % 64) as u8,
                max_volume: 63,
                ..Default::default()
            };
            writer.publish(&st);
        }
        done.store(true, Ordering::Relaxed);
        let total_reads = reader_thread.join().unwrap();
        assert!(total_reads > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_restart_is_sigbus_free_preserves_monotonic_seq_sets_0640_and_rejects_symlink() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = std::env::temp_dir().join(format!("mzd-shm-restart-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.shm");

        let init1 = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
            mono_ms: 100,
            volume: 15,
            max_volume: 63,
            ..Default::default()
        };
        let writer1 = StateShmWriter::create(&path, &init1).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "state.shm must have explicit 0640 permissions");

        // Keep live reader mapped across writer drop + recreate (simulated mzdd restart).
        let reader = StateShmReader::open(&path).unwrap();
        let snap1 = reader.try_read().expect("initial read");
        assert_eq!(snap1.mono_ms, 100);
        assert_eq!(snap1.volume, 15);
        drop(writer1);

        let init2 = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::REVERSE_ACTIVE | MzdFlags::HAL_READY,
            mono_ms: 250,
            volume: 42,
            max_volume: 63,
            ..Default::default()
        };
        let _writer2 = StateShmWriter::create(&path, &init2).unwrap();
        let snap2 = reader.try_read().expect("live read after writer restart");
        assert_eq!(snap2.mono_ms, 250);
        assert_eq!(snap2.volume, 42);
        assert!(snap2.is_reverse());
        assert!(
            snap2.seq > snap1.seq,
            "seq must advance past pre-restart value ({} > {})",
            snap2.seq,
            snap1.seq
        );

        // Symlink rejection (O_NOFOLLOW) on both open and create.
        let link_path = dir.join("state-link.shm");
        symlink(&path, &link_path).unwrap();
        assert!(
            StateShmReader::open(&link_path).is_err(),
            "StateShmReader::open must reject symlinks"
        );
        assert!(
            StateShmWriter::create(&link_path, &init2).is_err(),
            "StateShmWriter::create must reject symlinks"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn words_roundtrip_matches_exact_c_abi_byte_offsets() {
        let mut snap = StateSnapshot {
            seq: 0x0102_0304,
            flags: 0xAABB_CCDD,
            mono_ms: 0x1122_3344_5566_7788,
            battery_mv: 13_796,
            speed_kph_x10: 650,
            steering_deg_x10: -450,
            backlight_pct: 80,
            scrim_alpha: 12,
            volume: 33,
            max_volume: 63,
            active_stream: 2,
            gear: 4,
            ignition: 2,
            camera_sig_state: 2,
            boot_phase: 3,
            power_phase: 2,
            ..Default::default()
        };
        snap._reserved[0] = 0x5A;
        snap._reserved[23] = 0xA5;

        let words = snap.to_words();
        assert_eq!(words[0].to_ne_bytes(), *b"MZDS");
        assert_eq!(words[1].to_ne_bytes(), [1, 0, 64, 0]);
        assert_eq!(words[2].to_ne_bytes(), 0x0102_0304u32.to_le_bytes());
        assert_eq!(words[3].to_ne_bytes(), 0xAABB_CCDDu32.to_le_bytes());
        assert_eq!(MzdStateShm::from_words(&words), snap);
    }

    #[test]
    fn state_shm_flag_helpers_cover_muted_and_bose_amp() {
        let mut snap = StateSnapshot::default();
        assert!(!snap.is_muted());
        assert!(!snap.is_bose_amp());

        snap.flags |= MzdFlags::MUTED;
        assert!(snap.is_muted());
        assert!(!snap.is_bose_amp());

        snap.flags = MzdFlags::BOSE_AMP;
        assert!(!snap.is_muted());
        assert!(snap.is_bose_amp());

        snap.flags = MzdFlags::MUTED | MzdFlags::BOSE_AMP;
        assert!(snap.is_muted());
        assert!(snap.is_bose_amp());
    }
}
