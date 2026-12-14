// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency, `#![forbid(unsafe_code)]` atomic `MZB1` block-device I/O on
//! `/dev/mmcblk0boot1` sectors `1` (`0x0200`) and `5` (`0x0A00`).
//!
//! Shared by both Stage 2 (`option-a2-ffx00` `Mzb1BootControlStore` + Two-Stage Install/Swap)
//! and Linux 7 runtime (`mzd-boot mzb1 {read,settle,set-next-action}`).
//!
//! Zero-Brick safety locks:
//! - Strict allowlist: in hardware mode, ONLY exact `/dev/mmcblk0boot1` is permitted.
//! - Rejects symlinks (`lstat` + `O_NOFOLLOW | O_CLOEXEC` + `dev`/`ino` TOCTOU check).
//! - Unlocks `/sys/block/mmcblk0boot1/force_ro` ONLY for live block writes and unconditionally
//!   re-locks via RAII `Drop` guard.
//! - Alternating single-sector (`512 B`) writes (`1 <-> 5`) + `File::sync_all()` + exact
//!   readback verification. Never touches `GLC1` (`0`/`4`) or `MZF1` (`2..=3`/`6..=7`).

#![forbid(unsafe_code)]

use crate::mzb1::{
    Mzb1Arbitration, Mzb1ControlBlock, MZB1_OFFSET_A, MZB1_OFFSET_B, MZB1_SECTOR_A, MZB1_SECTOR_B,
    MZB1_SIZE,
};
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

/// Canonical Mazda Gen-1 eMMC hardware partition 2 (`boot1`) device path.
pub const DEFAULT_BOOT1_DEV: &str = "/dev/mmcblk0boot1";
/// Sysfs write-protect gate for `/dev/mmcblk0boot1`.
pub const BOOT1_FORCE_RO_SYSFS: &str = "/sys/block/mmcblk0boot1/force_ro";
/// Safe eMMC `boot1` size bounds (`512 KiB ..= 16 MiB`; Mazda `MMC04G` is `1,024 KiB`).
pub const MIN_BOOT1_BYTES: u64 = 512 * 1024;
pub const MAX_BOOT1_BYTES: u64 = 16 * 1024 * 1024;

// Verified OS open(2) flags (zero external crate deps, zero unsafe).
#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
const OS_O_NOFOLLOW: i32 = 1 << 15;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")
))]
const OS_O_NOFOLLOW: i32 = 1 << 17;
#[cfg(target_os = "macos")]
const OS_O_NOFOLLOW: i32 = 0x0100;

#[cfg(target_os = "linux")]
const OS_O_CLOEXEC: i32 = 1 << 19;
#[cfg(target_os = "macos")]
const OS_O_CLOEXEC: i32 = 0x0100_0000;

struct Boot1ForceRoGuard {
    should_relock: bool,
}

impl Boot1ForceRoGuard {
    fn unlock_if_needed(is_hw_boot1: bool) -> Result<Self, String> {
        if !is_hw_boot1 {
            return Ok(Self {
                should_relock: false,
            });
        }
        let sysfs = Path::new(BOOT1_FORCE_RO_SYSFS);
        match fs::read_to_string(sysfs) {
            Ok(raw) if raw.trim() == "1" => {
                fs::write(sysfs, b"0\n")
                    .map_err(|e| format!("unlock {BOOT1_FORCE_RO_SYSFS} failed: {e}"))?;
                Ok(Self {
                    should_relock: true,
                })
            }
            Ok(_) => Ok(Self {
                should_relock: false,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                should_relock: false,
            }),
            Err(e) => Err(format!("read {BOOT1_FORCE_RO_SYSFS} failed: {e}")),
        }
    }
}

impl Drop for Boot1ForceRoGuard {
    fn drop(&mut self) {
        if self.should_relock {
            if let Err(e) = fs::write(BOOT1_FORCE_RO_SYSFS, b"1\n") {
                eprintln!("MZB1_BOOT1_RELOCK_WARN: failed to relock {BOOT1_FORCE_RO_SYSFS}: {e}");
            }
        }
    }
}

/// Strictly validate `boot1_path` using a fail-closed allowlist:
/// - Hardware mode (`!allow_regular_file`): ONLY exact `/dev/mmcblk0boot1` is permitted.
/// - Offline test mode (`allow_regular_file == true`): permits non-`/dev/*` regular files OR
///   exact `/dev/mmcblk0boot1`.
pub fn validate_mzb1_boot1_path(boot1_path: &Path, allow_regular_file: bool) -> Result<(), String> {
    let raw = boot1_path.to_string_lossy();
    if raw.is_empty() {
        return Err("empty boot1 path".to_string());
    }
    if raw == DEFAULT_BOOT1_DEV {
        return Ok(());
    }
    if !allow_regular_file {
        return Err(format!(
            "hardware MZB1 I/O strictly permits ONLY `{DEFAULT_BOOT1_DEV}` (got `{raw}`)"
        ));
    }
    if raw.starts_with("/dev/") {
        return Err(format!(
            "refusing non-boot1 device path `{raw}` (only `{DEFAULT_BOOT1_DEV}` is permitted under /dev/)"
        ));
    }
    Ok(())
}

fn open_mzb1_target(
    boot1_path: &Path,
    writable: bool,
    allow_regular_file: bool,
) -> Result<(File, bool), String> {
    validate_mzb1_boot1_path(boot1_path, allow_regular_file)?;

    let sym = fs::symlink_metadata(boot1_path)
        .map_err(|e| format!("lstat {}: {e}", boot1_path.display()))?;
    if sym.file_type().is_symlink() {
        return Err(format!(
            "refusing symlink boot1 target: {}",
            boot1_path.display()
        ));
    }
    let is_block = sym.file_type().is_block_device();
    let is_file = sym.file_type().is_file();
    if !is_block && !is_file {
        return Err(format!(
            "boot1 target {} must be a block device or regular file",
            boot1_path.display()
        ));
    }
    if !is_block && !allow_regular_file {
        return Err(format!(
            "refusing non-block boot1 target {} without allow_regular_file",
            boot1_path.display()
        ));
    }
    if is_block && boot1_path.to_string_lossy() != DEFAULT_BOOT1_DEV {
        return Err(format!(
            "refusing non-boot1 block device {}",
            boot1_path.display()
        ));
    }

    let mut file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(OS_O_NOFOLLOW | OS_O_CLOEXEC)
        .open(boot1_path)
        .map_err(|e| {
            format!(
                "open {} ({}): {e}",
                boot1_path.display(),
                if writable { "rw" } else { "ro" }
            )
        })?;
    let fd_meta = file
        .metadata()
        .map_err(|e| format!("fstat {}: {e}", boot1_path.display()))?;
    if fd_meta.dev() != sym.dev() || fd_meta.ino() != sym.ino() {
        return Err(format!(
            "TOCTOU target identity changed for {}",
            boot1_path.display()
        ));
    }
    let size = if fd_meta.file_type().is_file() {
        fd_meta.len()
    } else {
        let end = file
            .seek(SeekFrom::End(0))
            .map_err(|e| format!("seek end {}: {e}", boot1_path.display()))?;
        let _ = file.seek(SeekFrom::Start(0));
        end
    };
    if !(MIN_BOOT1_BYTES..=MAX_BOOT1_BYTES).contains(&size) {
        return Err(format!(
            "boot1 target {} size {size} bytes outside safe bounds [{MIN_BOOT1_BYTES}, {MAX_BOOT1_BYTES}]",
            boot1_path.display()
        ));
    }
    Ok((file, is_block))
}

fn read_both_sectors(file: &File) -> Result<([u8; MZB1_SIZE], [u8; MZB1_SIZE]), String> {
    let mut a = [0u8; MZB1_SIZE];
    let mut b = [0u8; MZB1_SIZE];
    file.read_exact_at(&mut a, MZB1_OFFSET_A)
        .map_err(|e| format!("pread MZB1 sector {MZB1_SECTOR_A}: {e}"))?;
    file.read_exact_at(&mut b, MZB1_OFFSET_B)
        .map_err(|e| format!("pread MZB1 sector {MZB1_SECTOR_B}: {e}"))?;
    Ok((a, b))
}

fn write_and_verify_sector(file: &File, sector: u64, raw: &[u8; MZB1_SIZE]) -> Result<(), String> {
    if sector != MZB1_SECTOR_A && sector != MZB1_SECTOR_B {
        return Err(format!(
            "REFUSED: MZB1 write sector {sector} is neither {MZB1_SECTOR_A} nor {MZB1_SECTOR_B}"
        ));
    }
    let offset = sector * (MZB1_SIZE as u64);
    file.write_all_at(raw, offset)
        .map_err(|e| format!("pwrite MZB1 sector {sector}: {e}"))?;
    file.sync_all()
        .map_err(|e| format!("fsync MZB1 sector {sector}: {e}"))?;
    let mut verify = [0u8; MZB1_SIZE];
    file.read_exact_at(&mut verify, offset)
        .map_err(|e| format!("readback MZB1 sector {sector}: {e}"))?;
    if verify != *raw {
        return Err(format!("MZB1 sector {sector} readback byte mismatch"));
    }
    Mzb1ControlBlock::decode(&verify)
        .map_err(|e| format!("MZB1 sector {sector} readback decode failed: {e}"))?;
    Ok(())
}

/// Read and arbitrate `MZB1` Copy A (sector `1`) vs Copy B (sector `5`) strictly read-only.
/// Returns `Ok(None)` when neither sector holds a valid `MZB1` block (e.g. blank `boot1` or
/// pre-Two-Stage install), and `Err(...)` on I/O or path-policy errors.
pub fn read_mzb1_from_boot1(
    boot1_path: &Path,
    allow_regular_file: bool,
) -> Result<Option<Mzb1Arbitration>, String> {
    let (file, _) = open_mzb1_target(boot1_path, false, allow_regular_file)?;
    let (a, b) = read_both_sectors(&file)?;
    match Mzb1ControlBlock::arbitrate(&a, &b) {
        Ok(arb) => Ok(Some(arb)),
        Err(crate::mzb1::Mzb1Error::NoValidCopy) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Atomically write a validated `Mzb1ControlBlock` to `/dev/mmcblk0boot1`:
/// - If a valid `MZB1` already exists, increments `seq = active.seq + 1` and writes strictly to
///   the opposite sector (`1 <-> 5`) + `sync_all` + readback verify.
/// - If neither sector holds a valid `MZB1` yet (initial Two-Stage install), writes `block`
///   (`seq >= 1`) to BOTH Copy A (sector `1`) and Copy B (sector `5`) with readback verify so
///   both mirrored copies start valid.
pub fn write_mzb1_atomic_to_boot1(
    boot1_path: &Path,
    block: &Mzb1ControlBlock,
    allow_regular_file: bool,
) -> Result<Mzb1Arbitration, String> {
    block.validate().map_err(|e| e.to_string())?;
    let is_hw = boot1_path.to_string_lossy() == DEFAULT_BOOT1_DEV;
    let _ro_guard = Boot1ForceRoGuard::unlock_if_needed(is_hw)?;
    let (file, _is_block) = open_mzb1_target(boot1_path, true, allow_regular_file)?;
    let (cur_a, cur_b) = read_both_sectors(&file)?;

    match Mzb1ControlBlock::arbitrate(&cur_a, &cur_b) {
        Ok(arb) => {
            let (target_sector, encoded) = arb
                .prepare_next_write(block.clone())
                .map_err(|e| e.to_string())?;
            write_and_verify_sector(&file, target_sector, &encoded)?;
            let (new_a, new_b) = read_both_sectors(&file)?;
            Mzb1ControlBlock::arbitrate(&new_a, &new_b).map_err(|e| e.to_string())
        }
        Err(crate::mzb1::Mzb1Error::NoValidCopy) => {
            let mut init_blk = block.clone();
            if init_blk.seq == 0 {
                init_blk.seq = 1;
            }
            let encoded = init_blk.encode().map_err(|e| e.to_string())?;
            write_and_verify_sector(&file, MZB1_SECTOR_A, &encoded)?;
            write_and_verify_sector(&file, MZB1_SECTOR_B, &encoded)?;
            let (new_a, new_b) = read_both_sectors(&file)?;
            Mzb1ControlBlock::arbitrate(&new_a, &new_b).map_err(|e| e.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Atomically read-modify-write an existing valid `MZB1` block on `boot1`, alternating sectors
/// (`1 <-> 5`) and verifying readback. Fails closed if no valid `MZB1` exists.
pub fn update_mzb1_atomic_on_boot1<F>(
    boot1_path: &Path,
    allow_regular_file: bool,
    mutate: F,
) -> Result<Mzb1Arbitration, String>
where
    F: FnOnce(&Mzb1ControlBlock) -> Result<Mzb1ControlBlock, String>,
{
    let is_hw = boot1_path.to_string_lossy() == DEFAULT_BOOT1_DEV;
    let _ro_guard = Boot1ForceRoGuard::unlock_if_needed(is_hw)?;
    let (file, _is_block) = open_mzb1_target(boot1_path, true, allow_regular_file)?;
    let (cur_a, cur_b) = read_both_sectors(&file)?;
    let arb = Mzb1ControlBlock::arbitrate(&cur_a, &cur_b).map_err(|e| e.to_string())?;
    let updated = mutate(&arb.block)?;
    let (target_sector, encoded) = arb.prepare_next_write(updated).map_err(|e| e.to_string())?;
    write_and_verify_sector(&file, target_sector, &encoded)?;
    let (new_a, new_b) = read_both_sectors(&file)?;
    Mzb1ControlBlock::arbitrate(&new_a, &new_b).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boot_state::{DefaultOs, SlotId};
    use crate::mzb1::Mzb1NextAction;
    use std::path::PathBuf;

    struct TempBoot1(PathBuf);

    impl TempBoot1 {
        fn new(label: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "mzd-mzb1-io-{label}-{}-{}.img",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            fs::write(&p, vec![0x00u8; 1024 * 1024]).unwrap();
            Self(p)
        }
    }

    impl Drop for TempBoot1 {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    #[test]
    fn mzb1_boot1_io_initial_writes_both_then_alternates_and_preserves_siblings() {
        let img = TempBoot1::new("alt");
        // Seed sentinel bytes in sibling sectors 0 (GLC1), 2..3 (MZF1 A), 4 (GLC1 B), 6..7 (MZF1 B)
        {
            let f = OpenOptions::new().write(true).open(&img.0).unwrap();
            f.write_all_at(&[0x11u8; 512], 0).unwrap();
            f.write_all_at(&[0x22u8; 1024], 2 * 512).unwrap();
            f.write_all_at(&[0x44u8; 512], 4 * 512).unwrap();
            f.write_all_at(&[0x66u8; 1024], 6 * 512).unwrap();
        }

        // Blank boot1 -> Ok(None)
        assert!(read_mzb1_from_boot1(&img.0, true).unwrap().is_none());

        // Initial write populates BOTH sector 1 & sector 5 with seq=1
        let blk = Mzb1ControlBlock {
            p3_start_lba: 3_620_864,
            p3_sectors: 32_768,
            p4_start_lba: 3_653_632,
            p4_sectors: 4_030_464,
            ..Mzb1ControlBlock::default()
        };
        let arb1 = write_mzb1_atomic_to_boot1(&img.0, &blk, true).unwrap();
        assert_eq!(arb1.block.seq, 1);
        assert!(arb1.copy_a_valid && arb1.copy_b_valid);
        assert_eq!(arb1.active_sector, MZB1_SECTOR_A);
        assert_eq!(arb1.next_write_sector, MZB1_SECTOR_B);

        // Update #1 writes strictly to sector 5 (seq=2)
        let arb2 = update_mzb1_atomic_on_boot1(&img.0, true, |cur| {
            let mut nxt = cur.clone();
            nxt.default_os = DefaultOs::Stock;
            nxt.next_action = Mzb1NextAction::BootMenu;
            Ok(nxt)
        })
        .unwrap();
        assert_eq!(arb2.block.seq, 2);
        assert_eq!(arb2.active_sector, MZB1_SECTOR_B);
        assert_eq!(arb2.next_write_sector, MZB1_SECTOR_A);
        assert_eq!(arb2.block.default_os, DefaultOs::Stock);
        assert_eq!(arb2.block.next_action, Mzb1NextAction::BootMenu);

        // Update #2 writes strictly to sector 1 (seq=3)
        let arb3 = update_mzb1_atomic_on_boot1(&img.0, true, |cur| {
            let mut nxt = cur.clone();
            nxt.pending_slot = Some(SlotId::B);
            nxt.boot_attempts = 2;
            Ok(nxt)
        })
        .unwrap();
        assert_eq!(arb3.block.seq, 3);
        assert_eq!(arb3.active_sector, MZB1_SECTOR_A);
        assert_eq!(arb3.next_write_sector, MZB1_SECTOR_B);

        // Settle promotes pending_slot B -> active_slot B and clears boot_attempts=0 (seq=4 on sector 5)
        let arb4 = update_mzb1_atomic_on_boot1(&img.0, true, |cur| {
            cur.mark_boot_settled().map_err(|e| e.to_string())
        })
        .unwrap();
        assert_eq!(arb4.block.seq, 4);
        assert_eq!(arb4.active_sector, MZB1_SECTOR_B);
        assert_eq!(arb4.block.active_slot, SlotId::B);
        assert_eq!(arb4.block.pending_slot, None);
        assert_eq!(arb4.block.boot_attempts, 0);

        // Verify sibling GLC1/MZF1 sectors are 100% bit-exact untouched!
        let bytes = fs::read(&img.0).unwrap();
        assert!(bytes[0..512].iter().all(|&b| b == 0x11));
        assert!(bytes[2 * 512..4 * 512].iter().all(|&b| b == 0x22));
        assert!(bytes[4 * 512..5 * 512].iter().all(|&b| b == 0x44));
        assert!(bytes[6 * 512..8 * 512].iter().all(|&b| b == 0x66));

        // Hardware allowlist rejects non-boot1 paths fail-closed!
        assert!(validate_mzb1_boot1_path(Path::new("/dev/mmcblk0"), false).is_err());
        assert!(validate_mzb1_boot1_path(Path::new("/dev/mmcblk0p1"), false).is_err());
        assert!(validate_mzb1_boot1_path(Path::new("/dev/mmcblk0"), true).is_err());
        assert!(validate_mzb1_boot1_path(Path::new(DEFAULT_BOOT1_DEV), false).is_ok());
    }
}
