// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable Mirrored A/B `MZF1` Factory-Sector-0 Anchor on `/dev/mmcblk0boot1` (Phase 1).
//!
//! Stores the vehicle's own verified 512-byte factory `/dev/ffx00` Sector 0 (`TOOB`), the
//! `boot1` clean-canvas factory fill byte (`0x00` or `0xFF`), and the SHA-256 of protected
//! Stock `3.0.35` sectors `1..=7,788` in two mirrored A/B slots inside `mmcblk0boot1`'s
//! existing `0x00000..0x00FFF` control region with **zero overlap** against `GLC1`, `GLB1`,
//! or `GLM1`:
//!
//! ```text
//! Offset            Size     Region
//! ----------------------------------------------------------------------------
//! 0x00000..0x00017  24 B     GLC1 Control Block Copy A (mzd-persist)
//! 0x00400..0x0064F  592 B    MZF1 Factory Sector-0 Anchor Copy A (write-once)
//! 0x00800..0x00817  24 B     GLC1 Control Block Copy B (mzd-persist)
//! 0x00C00..0x00E4F  592 B    MZF1 Factory Sector-0 Anchor Copy B (write-once)
//! 0x01000..0x20FFF  128 KiB  GLB1 Atomic Vault Slots A/B (mzd-persist)
//! 0x21000..end      dynamic  GLM1 Mesa Warm Shader Cache (mzd-persist)
//! ```
//!
//! Safety guarantees:
//! - Written **once** on initial Fast-Boot install, **never overwritten** on OS-to-OS updates
//!   (existing `MZF1` is cross-checked against live Stock sectors `1..=7,788` and preserved).
//! - Read-only fallback to `/lib/stock/ffx00-stock.bin[0..512]` guarantees Zero-USB Uninstall
//!   still succeeds even if `mmcblk0boot1` was wiped or corrupted.
//! - Hardware mode ONLY permits non-symlink `/dev/mmcblk0boot1` (unconditionally rejecting
//!   `mmcblk0` user area, `mmcblk0p*`, `mmcblk0boot0`, `mmcblk0rpmb`, `mtd*`, `spidev*`,
//!   `ocotp`, `nvmem`, and `/dev/mem`), toggles `/sys/block/mmcblk0boot1/force_ro` with an
//!   unconditional RAII re-lock guard, and restores eMMC `PARTITION_ACCESS = 0` after scrub.

use crate::preflight::{MAX_BOOT1_BYTES, MIN_BOOT1_BYTES};
use crate::sha256::{Digest, Sha256};
use crate::{OptionA2Error, SECTOR_SIZE, validate_factory_sector0};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt};
use std::path::Path;

/// Magic header for mirrored factory Sector-0 anchor records.
pub const MZF1_MAGIC: [u8; 4] = *b"MZF1";
/// Wire format version for `MZF1`.
pub const MZF1_VERSION: u32 = 1;
/// Exact fixed record size in bytes (`4 + 4 + 1 + 3 + 32 + 32 + 512 + 4 = 592`).
pub const MZF1_RECORD_LEN: usize = 592;
/// Mirrored Copy A offset inside `mmcblk0boot1` control region (`0x00400..0x0064F`).
pub const MZF1_SLOT_A_OFFSET: u64 = 0x00400;
/// Mirrored Copy B offset inside `mmcblk0boot1` control region (`0x00C00..0x00E4F`).
pub const MZF1_SLOT_B_OFFSET: u64 = 0x00C00;
/// Canonical hardware eMMC boot1 device path on Mazda Gen-1 CMU.
pub const DEFAULT_BOOT1_DEVICE: &str = "/dev/mmcblk0boot1";
/// Canonical read-only embedded Stock 3.0.35 fallback image inside Split-TOOB initramfs.
pub const DEFAULT_STOCK_TOOB_FALLBACK: &str = "/lib/stock/ffx00-stock.bin";
/// Post-`switch_root` writable-`/run` copy of the embedded Stock 3.0.35 image (preserved across
/// Path A `mmcblk0p3` `switch_root` when the initramfs is freed).
pub const POST_SWITCH_ROOT_STOCK_TOOB_FALLBACK: &str = "/run/mzd-boot/ffx00-stock.bin";

/// Decoded and integrity-verified `MZF1` factory Sector-0 anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mzf1Anchor {
    pub boot1_factory_fill: u8,
    pub stock_protected_sha256: Digest,
    pub sector0_sha256: Digest,
    pub factory_sector0: [u8; SECTOR_SIZE],
}

/// Result of reading mirrored A/B `MZF1` slots from `boot1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mzf1AnchorLoad {
    pub anchor: Mzf1Anchor,
    pub slot_a_valid: bool,
    pub slot_b_valid: bool,
}

/// Result of [`ensure_mzf1_anchor`] during install or OS-to-OS overwrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mzf1AnchorOutcome {
    /// Freshly written to both Copy A (`0x00400`) and Copy B (`0x00C00`).
    WrittenFresh { boot1_factory_fill: u8 },
    /// Existing immutable anchor verified and preserved untouched (optional single-slot heal).
    Preserved {
        boot1_factory_fill: u8,
        healed_slot: bool,
    },
    /// Dry-run plan only; no writes performed.
    DryRun {
        already_present: bool,
        boot1_factory_fill: u8,
    },
}

/// Provenance of a resolved 512-byte factory Sector-0 `TOOB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactorySector0Source {
    /// Loaded from mirrored A/B `MZF1` anchor in `mmcblk0boot1`.
    Boot1Mzf1 { boot1_factory_fill: u8 },
    /// Loaded strictly read-only from embedded `/lib/stock/ffx00-stock.bin[0..512]`.
    StockToobFallback,
}

/// Resolved factory Sector-0 payload + provenance for Zero-USB Uninstall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFactorySector0 {
    pub factory_sector0: [u8; SECTOR_SIZE],
    pub sector0_sha256: Digest,
    pub stock_protected_sha256: Option<Digest>,
    pub source: FactorySector0Source,
}

/// Summary returned by [`scrub_boot1_to_factory_fill`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boot1ScrubReport {
    pub dry_run: bool,
    pub size_bytes: u64,
    pub fill_byte: u8,
    pub full_boot1_sha256: Digest,
}

/// Standard IEEE 802.3 CRC-32 (`0xEDB88320` reflected polynomial, pure safe Rust).
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320u32 & mask);
        }
    }
    !crc
}

impl Mzf1Anchor {
    /// Construct a validated `MZF1` anchor from factory Sector 0, Stock `1..=7,788` SHA-256,
    /// and clean-canvas `boot1` fill byte (`0x00` or `0xFF`).
    pub fn new(
        factory_sector0: [u8; SECTOR_SIZE],
        stock_protected_sha256: Digest,
        boot1_factory_fill: u8,
    ) -> Result<Self, OptionA2Error> {
        if boot1_factory_fill != 0x00 && boot1_factory_fill != 0xff {
            return Err(OptionA2Error::InvalidInput(format!(
                "MZF1 boot1_factory_fill must be 0x00 or 0xff (got 0x{boot1_factory_fill:02x})"
            )));
        }
        validate_factory_sector0(&factory_sector0)?;
        let sector0_sha256 = Sha256::hash_bytes(&factory_sector0);
        Ok(Self {
            boot1_factory_fill,
            stock_protected_sha256,
            sector0_sha256,
            factory_sector0,
        })
    }

    /// Encode this `MZF1` anchor into its exact 592-byte wire representation.
    pub fn encode(&self) -> [u8; MZF1_RECORD_LEN] {
        let mut out = [0u8; MZF1_RECORD_LEN];
        out[0..4].copy_from_slice(&MZF1_MAGIC);
        out[4..8].copy_from_slice(&MZF1_VERSION.to_le_bytes());
        out[8] = self.boot1_factory_fill;
        // out[9..12] = reserved zeros
        out[12..44].copy_from_slice(&self.stock_protected_sha256.0);
        out[44..76].copy_from_slice(&self.sector0_sha256.0);
        out[76..588].copy_from_slice(&self.factory_sector0);
        let crc = crc32_ieee(&out[0..588]);
        out[588..592].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// Decode and cryptographically verify a 592-byte `MZF1` wire record.
    pub fn decode(raw: &[u8; MZF1_RECORD_LEN]) -> Result<Self, OptionA2Error> {
        if raw[0..4] != MZF1_MAGIC {
            return Err(OptionA2Error::InvalidInput(
                "missing MZF1 magic".to_string(),
            ));
        }
        let ver = u32::from_le_bytes(raw[4..8].try_into().unwrap());
        if ver != MZF1_VERSION {
            return Err(OptionA2Error::InvalidInput(format!(
                "unsupported MZF1 version {ver} (expected {MZF1_VERSION})"
            )));
        }
        let fill = raw[8];
        if fill != 0x00 && fill != 0xff {
            return Err(OptionA2Error::InvalidInput(format!(
                "invalid MZF1 boot1_factory_fill 0x{fill:02x}"
            )));
        }
        if raw[9..12] != [0, 0, 0] {
            return Err(OptionA2Error::InvalidInput(
                "non-zero reserved bytes in MZF1 header".to_string(),
            ));
        }
        let stored_crc = u32::from_le_bytes(raw[588..592].try_into().unwrap());
        let calc_crc = crc32_ieee(&raw[0..588]);
        if stored_crc != calc_crc {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "MZF1 CRC-32 mismatch (stored=0x{stored_crc:08x}, calc=0x{calc_crc:08x})"
            )));
        }
        let mut stock_sha = [0u8; 32];
        stock_sha.copy_from_slice(&raw[12..44]);
        let mut sec0_sha = [0u8; 32];
        sec0_sha.copy_from_slice(&raw[44..76]);
        let mut sec0 = [0u8; SECTOR_SIZE];
        sec0.copy_from_slice(&raw[76..588]);

        let actual_sec0_sha = Sha256::hash_bytes(&sec0);
        if actual_sec0_sha.0 != sec0_sha {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "MZF1 sector0 SHA-256 mismatch (stored={}, actual={actual_sec0_sha})",
                Digest(sec0_sha)
            )));
        }
        validate_factory_sector0(&sec0)?;

        Ok(Self {
            boot1_factory_fill: fill,
            stock_protected_sha256: Digest(stock_sha),
            sector0_sha256: actual_sec0_sha,
            factory_sector0: sec0,
        })
    }
}

/// Strictly validate a `boot1` target path under Zero-Brick locks.
///
/// - When `allow_regular_file == false` (hardware CMU mode): ONLY exact `/dev/mmcblk0boot1` is
///   permitted. All other paths (`mmcblk0`, `mmcblk0p*`, `mmcblk0boot0`, `mmcblk0rpmb`, `mtd*`,
///   `spidev*`, `ocotp`, `nvmem`, `ffx*`, `/dev/mem`) are unconditionally rejected.
/// - When `allow_regular_file == true` (offline test image mode): still rejects any forbidden
///   hardware device path or symlink.
pub fn validate_boot1_target_path(
    path: &Path,
    allow_regular_file: bool,
) -> Result<(), OptionA2Error> {
    let raw = path.to_string_lossy();
    let lower = raw.to_ascii_lowercase();
    if lower.is_empty() {
        return Err(OptionA2Error::ForbiddenTarget(
            "empty boot1 target path".to_string(),
        ));
    }
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    for forbidden in [
        "spidev",
        "ocotp",
        "nvmem",
        "mtdblock",
        "mmcblk0boot0",
        "mmcblk0rpmb",
    ] {
        if lower.contains(forbidden) {
            return Err(OptionA2Error::ForbiddenTarget(format!(
                "refusing forbidden path `{raw}` for boot1 anchor/scrub"
            )));
        }
    }
    if fname.starts_with("mtd")
        || fname.starts_with("ffx")
        || fname == "mem"
        || fname == "kmem"
        || fname == "port"
        || fname == "mmcblk0"
        || fname.starts_with("mmcblk0p")
    {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing non-boot1 hardware path `{raw}` (only {DEFAULT_BOOT1_DEVICE} is permitted)"
        )));
    }
    if !allow_regular_file && raw != DEFAULT_BOOT1_DEVICE {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "hardware boot1 write/scrub ONLY permits `{DEFAULT_BOOT1_DEVICE}` (got `{raw}`)"
        )));
    }
    Ok(())
}

fn query_file_or_blkdev_size(file: &File, path: &Path) -> Result<u64, OptionA2Error> {
    let meta = file
        .metadata()
        .map_err(|e| OptionA2Error::Io(format!("fstat {}: {e}", path.display())))?;
    let ft = meta.file_type();
    if ft.is_file() {
        Ok(meta.len())
    } else if ft.is_block_device() {
        let mut f = file;
        let end = f
            .seek(SeekFrom::End(0))
            .map_err(|e| OptionA2Error::Io(format!("seek end {}: {e}", path.display())))?;
        let _ = f.seek(SeekFrom::Start(0));
        Ok(end)
    } else {
        Err(OptionA2Error::InvalidInput(format!(
            "{} must be a regular file or block device",
            path.display()
        )))
    }
}

fn open_boot1(
    path: &Path,
    writable: bool,
    allow_regular_file: bool,
) -> Result<(File, u64, bool), OptionA2Error> {
    validate_boot1_target_path(path, allow_regular_file)?;
    let sym = std::fs::symlink_metadata(path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", path.display())))?;
    if sym.file_type().is_symlink() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink boot1 target: {}",
            path.display()
        )));
    }
    let is_block = sym.file_type().is_block_device();
    if !is_block && !allow_regular_file {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing non-block boot1 target without allow_regular_file: {}",
            path.display()
        )));
    }
    if is_block && path.to_string_lossy() != DEFAULT_BOOT1_DEVICE {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing non-boot1 block device: {}",
            path.display()
        )));
    }

    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(path)
        .map_err(|e| {
            OptionA2Error::Io(format!(
                "open {} ({}): {e}",
                path.display(),
                if writable { "rw" } else { "ro" }
            ))
        })?;
    let size = query_file_or_blkdev_size(&file, path)?;
    if !(MIN_BOOT1_BYTES..=MAX_BOOT1_BYTES).contains(&size) {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "boot1 target {} size {size} bytes outside safe bounds [{MIN_BOOT1_BYTES}, {MAX_BOOT1_BYTES}]",
            path.display()
        )));
    }
    Ok((file, size, is_block))
}

fn read_exact_at(
    file: &File,
    buf: &mut [u8],
    offset: u64,
    path: &Path,
) -> Result<(), OptionA2Error> {
    let mut done = 0usize;
    while done < buf.len() {
        let n = file
            .read_at(&mut buf[done..], offset + done as u64)
            .map_err(|e| {
                OptionA2Error::Io(format!(
                    "pread {} @ 0x{:x}: {e}",
                    path.display(),
                    offset + done as u64
                ))
            })?;
        if n == 0 {
            return Err(OptionA2Error::Io(format!(
                "unexpected EOF reading {} @ 0x{:x}",
                path.display(),
                offset + done as u64
            )));
        }
        done += n;
    }
    Ok(())
}

fn write_all_at(file: &File, buf: &[u8], offset: u64, path: &Path) -> Result<(), OptionA2Error> {
    let mut done = 0usize;
    while done < buf.len() {
        let n = file
            .write_at(&buf[done..], offset + done as u64)
            .map_err(|e| {
                OptionA2Error::Io(format!(
                    "pwrite {} @ 0x{:x}: {e}",
                    path.display(),
                    offset + done as u64
                ))
            })?;
        if n == 0 {
            return Err(OptionA2Error::Io(format!(
                "zero-byte write on {} @ 0x{:x}",
                path.display(),
                offset + done as u64
            )));
        }
        done += n;
    }
    Ok(())
}

/// RAII guard temporarily unlocking `/sys/block/mmcblk0boot1/force_ro` on Linux hardware and
/// unconditionally re-locking `force_ro = 1` on drop.
struct Boot1ForceRoGuard {
    #[cfg(target_os = "linux")]
    unlocked: bool,
}

impl Boot1ForceRoGuard {
    fn acquire(is_hardware_block: bool) -> Result<Self, OptionA2Error> {
        #[cfg(target_os = "linux")]
        {
            if !is_hardware_block {
                return Ok(Self { unlocked: false });
            }
            const FORCE_RO: &str = "/sys/block/mmcblk0boot1/force_ro";
            let p = Path::new(FORCE_RO);
            if p.exists() {
                let sym = std::fs::symlink_metadata(p)
                    .map_err(|e| OptionA2Error::Io(format!("lstat {FORCE_RO}: {e}")))?;
                if sym.file_type().is_symlink() {
                    return Err(OptionA2Error::ForbiddenTarget(format!(
                        "refusing symlink {FORCE_RO}"
                    )));
                }
                let mut f = OpenOptions::new()
                    .write(true)
                    .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
                    .open(p)
                    .map_err(|e| OptionA2Error::Io(format!("open {FORCE_RO} rw: {e}")))?;
                std::io::Write::write_all(&mut f, b"0\n")
                    .map_err(|e| OptionA2Error::Io(format!("unlock {FORCE_RO}: {e}")))?;
                return Ok(Self { unlocked: true });
            }
            Ok(Self { unlocked: false })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = is_hardware_block;
            Ok(Self {})
        }
    }
}

impl Drop for Boot1ForceRoGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if self.unlocked {
            const FORCE_RO: &str = "/sys/block/mmcblk0boot1/force_ro";
            if let Ok(mut f) = OpenOptions::new()
                .write(true)
                .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
                .open(FORCE_RO)
            {
                let _ = std::io::Write::write_all(&mut f, b"1\n");
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn flush_blkdev_cache(file: &File, is_block: bool) {
    let _ = file.sync_all();
    if is_block {
        use std::os::unix::io::AsRawFd;
        const BLKFLSBUF: usize = 0x1261;
        unsafe extern "C" {
            fn ioctl(fd: std::ffi::c_int, request: usize, ...) -> std::ffi::c_int;
        }
        // SAFETY: Valid open block-device fd with no pointer argument for BLKFLSBUF.
        unsafe {
            let _ = ioctl(file.as_raw_fd(), BLKFLSBUF);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn flush_blkdev_cache(file: &File, _is_block: bool) {
    let _ = file.sync_all();
}

/// On Linux hardware, perform a strictly read-only 512-byte read from `/dev/mmcblk0` offset 0
/// so the kernel `mmc_block` driver switches `EXT_CSD[179]` `PARTITION_ACCESS` back to `0`
/// (User Data Area) before rebooting into Stock IBC/U-Boot.
#[cfg(target_os = "linux")]
fn switch_emmc_back_to_user_area_ro() {
    let p = Path::new("/dev/mmcblk0");
    if let Ok(sym) = std::fs::symlink_metadata(p)
        && !sym.file_type().is_symlink()
        && sym.file_type().is_block_device()
        && let Ok(mut f) = OpenOptions::new()
            .read(true)
            .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
            .open(p)
    {
        let mut sec0 = [0u8; SECTOR_SIZE];
        let _ = f.read_exact(&mut sec0);
    }
}

#[cfg(not(target_os = "linux"))]
fn switch_emmc_back_to_user_area_ro() {}

/// Read and verify the mirrored A/B `MZF1` anchor from `boot1_path` (strictly read-only).
///
/// - Returns `Ok(None)` when neither slot holds a valid `MZF1` record (e.g. blank `boot1`).
/// - Returns `Ok(Some(...))` when Slot A and/or Slot B decodes cleanly (self-healing if one
///   slot was torn by a power cut).
/// - Fails closed with `IntegrityMismatch` if BOTH slots decode validly but disagree!
pub fn read_mzf1_anchor(boot1_path: &Path) -> Result<Option<Mzf1AnchorLoad>, OptionA2Error> {
    let (file, _size, _is_block) = open_boot1(boot1_path, false, true)?;
    read_mzf1_anchor_from_file(&file, boot1_path)
}

fn read_mzf1_anchor_from_file(
    file: &File,
    path: &Path,
) -> Result<Option<Mzf1AnchorLoad>, OptionA2Error> {
    let mut raw_a = [0u8; MZF1_RECORD_LEN];
    let mut raw_b = [0u8; MZF1_RECORD_LEN];
    read_exact_at(file, &mut raw_a, MZF1_SLOT_A_OFFSET, path)?;
    read_exact_at(file, &mut raw_b, MZF1_SLOT_B_OFFSET, path)?;

    let a = Mzf1Anchor::decode(&raw_a).ok();
    let b = Mzf1Anchor::decode(&raw_b).ok();

    match (a, b) {
        (Some(aa), Some(bb)) => {
            if aa != bb {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "MZF1 Slot A and Slot B disagree on {} (A.s0={}, B.s0={})",
                    path.display(),
                    aa.sector0_sha256,
                    bb.sector0_sha256
                )));
            }
            Ok(Some(Mzf1AnchorLoad {
                anchor: aa,
                slot_a_valid: true,
                slot_b_valid: true,
            }))
        }
        (Some(aa), None) => Ok(Some(Mzf1AnchorLoad {
            anchor: aa,
            slot_a_valid: true,
            slot_b_valid: false,
        })),
        (None, Some(bb)) => Ok(Some(Mzf1AnchorLoad {
            anchor: bb,
            slot_a_valid: false,
            slot_b_valid: true,
        })),
        (None, None) => Ok(None),
    }
}

/// Detect the clean-canvas factory fill byte (`0x00` or `0xFF`) of a `boot1` image/device that
/// does not yet have an `MZF1` anchor.
fn detect_boot1_factory_fill(file: &File, size: u64, path: &Path) -> Result<u8, OptionA2Error> {
    // First check if the entire partition is clean-canvas 0x00 or 0xFF.
    let mut buf = vec![0u8; 65_536];
    let mut all_zero = true;
    let mut all_ff = true;
    let mut off = 0u64;
    while off < size {
        let take = ((size - off) as usize).min(buf.len());
        read_exact_at(file, &mut buf[..take], off, path)?;
        if all_zero && buf[..take].iter().any(|&b| b != 0x00) {
            all_zero = false;
        }
        if all_ff && buf[..take].iter().any(|&b| b != 0xff) {
            all_ff = false;
        }
        if !all_zero && !all_ff {
            break;
        }
        off += take as u64;
    }
    if all_zero {
        return Ok(0x00);
    }
    if all_ff {
        return Ok(0xff);
    }

    // Pre-MZF1 mzd-persist (`GLC1` @ 0) or Two-Stage Stage 1 (`MZB1` @ sectors 1/5):
    // verify unused MZF1 slots (0x00400/0x00C00) are pure 0x00 or 0xFF!
    let mut first4 = [0u8; 4];
    read_exact_at(file, &mut first4, 0, path)?;
    let has_valid_mzb1 = {
        let mut s1 = [0u8; mzd_boot_layout::mzb1::MZB1_SIZE];
        let mut s5 = [0u8; mzd_boot_layout::mzb1::MZB1_SIZE];
        read_exact_at(file, &mut s1, mzd_boot_layout::mzb1::MZB1_OFFSET_A, path).is_ok()
            && read_exact_at(file, &mut s5, mzd_boot_layout::mzb1::MZB1_OFFSET_B, path).is_ok()
            && (mzd_boot_layout::mzb1::Mzb1ControlBlock::arbitrate(&s1, &s5).is_ok()
                || mzd_boot_layout::mzb1::is_legacy_v1_sector(&s1)
                || mzd_boot_layout::mzb1::is_legacy_v1_sector(&s5))
    };
    if &first4 != b"GLC1" && !has_valid_mzb1 {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "refusing to write MZF1 onto unrecognized non-blank boot1 {} (first4={:02x?})",
            path.display(),
            first4
        )));
    }
    let mut slot_a = [0u8; MZF1_RECORD_LEN];
    let mut slot_b = [0u8; MZF1_RECORD_LEN];
    read_exact_at(file, &mut slot_a, MZF1_SLOT_A_OFFSET, path)?;
    read_exact_at(file, &mut slot_b, MZF1_SLOT_B_OFFSET, path)?;
    if slot_a.iter().all(|&b| b == 0x00) && slot_b.iter().all(|&b| b == 0x00) {
        return Ok(0x00);
    }
    if slot_a.iter().all(|&b| b == 0xff) && slot_b.iter().all(|&b| b == 0xff) {
        return Ok(0xff);
    }
    Err(OptionA2Error::SafetyInterlock(format!(
        "refusing to write MZF1 onto {} — control slack 0x00400/0x00C00 is not blank 0x00/0xFF",
        path.display()
    )))
}

/// Write-once / preserve-on-upgrade helper for mirrored A/B `MZF1` anchors in `mmcblk0boot1`.
///
/// - On first install: captures clean-canvas `boot1_factory_fill`, writes Copy A (`0x00400`)
///   + sync, writes Copy B (`0x00C00`) + sync, and verifies byte-exact readback of both copies.
/// - On OS-to-OS overwrite: verifies existing `MZF1` matches `factory_sector0` and
///   `stock_protected_sha256` and leaves it **untouched** (healing a damaged mirror copy if one
///   slot was torn by a prior power cut).
pub fn ensure_mzf1_anchor(
    boot1_path: &Path,
    factory_sector0: &[u8; SECTOR_SIZE],
    stock_protected_sha256: Digest,
    allow_regular_file: bool,
    dry_run: bool,
) -> Result<Mzf1AnchorOutcome, OptionA2Error> {
    validate_factory_sector0(factory_sector0)?;
    let (ro_file, size, is_block) = open_boot1(boot1_path, false, allow_regular_file)?;

    if let Some(existing) = read_mzf1_anchor_from_file(&ro_file, boot1_path)? {
        if existing.anchor.factory_sector0 != *factory_sector0 {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "existing MZF1 anchor factory_sector0 ({}) does not match supplied factory Sector 0 ({})",
                existing.anchor.sector0_sha256,
                Sha256::hash_bytes(factory_sector0)
            )));
        }
        if existing.anchor.stock_protected_sha256 != stock_protected_sha256 {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "existing MZF1 anchor stock_1_7788 ({}) does not match live Stock ({stock_protected_sha256})",
                existing.anchor.stock_protected_sha256
            )));
        }
        let fill = existing.anchor.boot1_factory_fill;
        if existing.slot_a_valid && existing.slot_b_valid {
            return Ok(if dry_run {
                Mzf1AnchorOutcome::DryRun {
                    already_present: true,
                    boot1_factory_fill: fill,
                }
            } else {
                Mzf1AnchorOutcome::Preserved {
                    boot1_factory_fill: fill,
                    healed_slot: false,
                }
            });
        }
        if dry_run {
            return Ok(Mzf1AnchorOutcome::DryRun {
                already_present: true,
                boot1_factory_fill: fill,
            });
        }
        drop(ro_file);
        let _ro_guard = Boot1ForceRoGuard::acquire(is_block)?;
        let (rw_file, _, _) = open_boot1(boot1_path, true, allow_regular_file)?;
        let encoded = existing.anchor.encode();
        let heal_off = if !existing.slot_a_valid {
            MZF1_SLOT_A_OFFSET
        } else {
            MZF1_SLOT_B_OFFSET
        };
        write_all_at(&rw_file, &encoded, heal_off, boot1_path)?;
        flush_blkdev_cache(&rw_file, is_block);
        let mut rb = [0u8; MZF1_RECORD_LEN];
        read_exact_at(&rw_file, &mut rb, heal_off, boot1_path)?;
        if rb != encoded {
            return Err(OptionA2Error::IntegrityMismatch(
                "MZF1 mirror-slot heal readback mismatch".to_string(),
            ));
        }
        drop(rw_file);
        drop(_ro_guard);
        if is_block {
            switch_emmc_back_to_user_area_ro();
        }
        return Ok(Mzf1AnchorOutcome::Preserved {
            boot1_factory_fill: fill,
            healed_slot: true,
        });
    }

    let fill = detect_boot1_factory_fill(&ro_file, size, boot1_path)?;
    let anchor = Mzf1Anchor::new(*factory_sector0, stock_protected_sha256, fill)?;
    if dry_run {
        return Ok(Mzf1AnchorOutcome::DryRun {
            already_present: false,
            boot1_factory_fill: fill,
        });
    }
    drop(ro_file);

    let encoded = anchor.encode();
    let _ro_guard = Boot1ForceRoGuard::acquire(is_block)?;
    let (rw_file, _, _) = open_boot1(boot1_path, true, allow_regular_file)?;

    write_all_at(&rw_file, &encoded, MZF1_SLOT_A_OFFSET, boot1_path)?;
    flush_blkdev_cache(&rw_file, is_block);
    write_all_at(&rw_file, &encoded, MZF1_SLOT_B_OFFSET, boot1_path)?;
    flush_blkdev_cache(&rw_file, is_block);

    let mut rb_a = [0u8; MZF1_RECORD_LEN];
    let mut rb_b = [0u8; MZF1_RECORD_LEN];
    read_exact_at(&rw_file, &mut rb_a, MZF1_SLOT_A_OFFSET, boot1_path)?;
    read_exact_at(&rw_file, &mut rb_b, MZF1_SLOT_B_OFFSET, boot1_path)?;
    if rb_a != encoded || rb_b != encoded {
        return Err(OptionA2Error::IntegrityMismatch(
            "MZF1 readback verification failed after writing Slots A/B".to_string(),
        ));
    }
    drop(rw_file);
    drop(_ro_guard);
    if is_block {
        switch_emmc_back_to_user_area_ro();
    }

    Ok(Mzf1AnchorOutcome::WrittenFresh {
        boot1_factory_fill: fill,
    })
}

/// Resolve the vehicle's 512-byte factory Sector 0 strictly read-only for Zero-USB Uninstall:
/// 1. Primary: mirrored A/B `MZF1` anchor in `boot1_path` (`0x00400` / `0x00C00`).
/// 2. Fallback: bytes `[0..512]` of read-only embedded `/lib/stock/ffx00-stock.bin` so even a
///    wiped or corrupted `mmcblk0boot1` NEVER breaks Zero-USB Uninstall.
pub fn resolve_factory_sector0_with_fallback(
    boot1_path: Option<&Path>,
    stock_toob_fallback: Option<&Path>,
) -> Result<ResolvedFactorySector0, OptionA2Error> {
    if let Some(b1) = boot1_path
        && let Ok(Some(loaded)) = read_mzf1_anchor(b1)
    {
        return Ok(ResolvedFactorySector0 {
            factory_sector0: loaded.anchor.factory_sector0,
            sector0_sha256: loaded.anchor.sector0_sha256,
            stock_protected_sha256: Some(loaded.anchor.stock_protected_sha256),
            source: FactorySector0Source::Boot1Mzf1 {
                boot1_factory_fill: loaded.anchor.boot1_factory_fill,
            },
        });
    }

    let resolved_stock_path = match stock_toob_fallback {
        Some(p) if p.exists() => Some(p),
        Some(p) if p == Path::new(DEFAULT_STOCK_TOOB_FALLBACK) => {
            let run_copy = Path::new(POST_SWITCH_ROOT_STOCK_TOOB_FALLBACK);
            if run_copy.exists() {
                Some(run_copy)
            } else {
                Some(p)
            }
        }
        other => other,
    };

    if let Some(stock_path) = resolved_stock_path {
        let sym = std::fs::symlink_metadata(stock_path)
            .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", stock_path.display())))?;
        if sym.file_type().is_symlink() || !sym.file_type().is_file() {
            return Err(OptionA2Error::InvalidInput(format!(
                "stock TOOB fallback {} must be a regular non-symlink file",
                stock_path.display()
            )));
        }
        let mut f = OpenOptions::new()
            .read(true)
            .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
            .open(stock_path)
            .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", stock_path.display())))?;
        let mut sec0 = [0u8; SECTOR_SIZE];
        f.read_exact(&mut sec0).map_err(|e| {
            OptionA2Error::Io(format!(
                "read 512 B sector 0 from {}: {e}",
                stock_path.display()
            ))
        })?;
        validate_factory_sector0(&sec0)?;
        let sha = Sha256::hash_bytes(&sec0);
        return Ok(ResolvedFactorySector0 {
            factory_sector0: sec0,
            sector0_sha256: sha,
            stock_protected_sha256: None,
            source: FactorySector0Source::StockToobFallback,
        });
    }

    Err(OptionA2Error::SafetyInterlock(
        "no valid MZF1 anchor in boot1 and no valid stock TOOB fallback available".to_string(),
    ))
}

/// Scrub `mmcblk0boot1` (or an offline mock image) completely back to its factory fill byte
/// (`MZF1.boot1_factory_fill` if present, else `fill_override`, else `0x00`), verifying full
/// readback equality and restoring `force_ro = 1` + eMMC `PARTITION_ACCESS = 0`.
pub fn scrub_boot1_to_factory_fill(
    boot1_path: &Path,
    fill_override: Option<u8>,
    allow_regular_file: bool,
    dry_run: bool,
) -> Result<Boot1ScrubReport, OptionA2Error> {
    let (ro_file, size, is_block) = open_boot1(boot1_path, false, allow_regular_file)?;
    let detected_fill = read_mzf1_anchor_from_file(&ro_file, boot1_path)
        .ok()
        .flatten()
        .map(|l| l.anchor.boot1_factory_fill);
    let fill_byte = fill_override.or(detected_fill).unwrap_or(0x00);
    if fill_byte != 0x00 && fill_byte != 0xff {
        return Err(OptionA2Error::InvalidInput(format!(
            "boot1 scrub fill byte must be 0x00 or 0xff (got 0x{fill_byte:02x})"
        )));
    }

    if dry_run {
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 65_536];
        let mut off = 0u64;
        while off < size {
            let take = ((size - off) as usize).min(buf.len());
            read_exact_at(&ro_file, &mut buf[..take], off, boot1_path)?;
            hasher.update(&buf[..take]);
            off += take as u64;
        }
        return Ok(Boot1ScrubReport {
            dry_run: true,
            size_bytes: size,
            fill_byte,
            full_boot1_sha256: hasher.finalize(),
        });
    }
    drop(ro_file);

    let _ro_guard = Boot1ForceRoGuard::acquire(is_block)?;
    let (rw_file, rw_size, _) = open_boot1(boot1_path, true, allow_regular_file)?;
    if rw_size != size {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "boot1 size changed unexpectedly ({size} -> {rw_size})"
        )));
    }

    // Heap-allocated 64 KiB buffer stays safely inside Stock 3.0.35's 128 KiB RLIMIT_STACK.
    let chunk_buf = vec![fill_byte; 65_536];
    let mut off = 0u64;
    while off < size {
        let take = ((size - off) as usize).min(chunk_buf.len());
        write_all_at(&rw_file, &chunk_buf[..take], off, boot1_path)?;
        off += take as u64;
    }
    flush_blkdev_cache(&rw_file, is_block);

    // Full readback verification proving 0 bytes differ from factory fill!
    let mut rb = vec![0u8; 65_536];
    let mut hasher = Sha256::new();
    let mut voff = 0u64;
    while voff < size {
        let take = ((size - voff) as usize).min(rb.len());
        read_exact_at(&rw_file, &mut rb[..take], voff, boot1_path)?;
        if rb[..take].iter().any(|&b| b != fill_byte) {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "boot1 scrub readback mismatch on {} around offset 0x{voff:x} (expected 0x{fill_byte:02x})",
                boot1_path.display()
            )));
        }
        hasher.update(&rb[..take]);
        voff += take as u64;
    }

    drop(rw_file);
    drop(_ro_guard);
    if is_block {
        switch_emmc_back_to_user_area_ro();
    }

    Ok(Boot1ScrubReport {
        dry_run: false,
        size_bytes: size,
        fill_byte,
        full_boot1_sha256: hasher.finalize(),
    })
}
