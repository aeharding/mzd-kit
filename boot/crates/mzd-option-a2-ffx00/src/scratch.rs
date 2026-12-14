// SPDX-License-Identifier: GPL-3.0-or-later
//! Auto-detection & write-probe for removable USB drive / dash SD card scratch media (`>= 3 GiB`
//! free) used by Path A First-Time Install and Option 2A Uninstall (`MZD_RECOVERY/`).
//!
//! Safety guarantees:
//! - Strictly scans ONLY removable `/sys/block/sd*` devices (never internal `mmcblk*` or `ffx*`).
//! - Automatically ignores read-only Mazda OEM Nav SD cards (`/sys/block/<dev>/ro == 1` or
//!   read-only mount / failed write-test).
//! - Classifies USB flash drive vs dash SD card from sysfs model/vendor strings so the UI shows
//!   `"USB drive ready"` or `"SD card ready"`.
//! - Never modifies or deletes any existing user files on the drive — write-test creates, fsyncs,
//!   and immediately unlinks a private `.mzd-boot-probe.<pid>` temp file.

use crate::OptionA2Error;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Minimum required free space on scratch media (`3 GiB`, safely covering EU's 2.4 GiB `p1`).
pub const MIN_SCRATCH_FREE_BYTES: u64 = 3 * 1024 * 1024 * 1024;

/// Removable scratch medium type for honest UI copy (`USB drive ready` vs `SD card ready`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScratchMediaKind {
    UsbDrive,
    SdCard,
}

impl ScratchMediaKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UsbDrive => "usb",
            Self::SdCard => "sd",
        }
    }

    pub const fn ready_banner(self) -> &'static str {
        match self {
            Self::UsbDrive => "USB drive ready (will not erase your files)",
            Self::SdCard => "SD card ready (will not erase your files)",
        }
    }
}

/// Verified writable removable scratch mount ready for `MZD_RECOVERY/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScratchMediaInfo {
    pub kind: ScratchMediaKind,
    pub device_path: Option<PathBuf>,
    pub mount_dir: PathBuf,
    pub free_bytes: u64,
    pub has_existing_recovery: bool,
}

/// Classify a `/sys/block/sdX` device as `SdCard` vs `UsbDrive` using vendor/model strings
/// (on Mazda Gen-1 CMU, the dash SD card reader attaches via USB Mass Storage as `/dev/sd*`).
pub fn classify_removable_sd_kind(vendor: &str, model: &str) -> ScratchMediaKind {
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
        ScratchMediaKind::SdCard
    } else {
        ScratchMediaKind::UsbDrive
    }
}

/// Return free available bytes on the filesystem containing `dir` via POSIX `statvfs(2)`.
pub fn available_free_bytes(dir: &Path) -> Result<u64, OptionA2Error> {
    #[cfg(unix)]
    {
        unix_sys::statvfs_avail_bytes(dir)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Err(OptionA2Error::Io("statvfs requires unix".to_string()))
    }
}

/// Verify that `dir` is an existing non-symlink directory with `>= min_free_bytes` available AND
/// passes a real create -> write 4 KiB -> `sync_all` -> unlink probe without touching user files.
pub fn probe_scratch_directory(
    dir: &Path,
    kind: ScratchMediaKind,
    device_path: Option<PathBuf>,
    min_free_bytes: u64,
) -> Result<ScratchMediaInfo, OptionA2Error> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", dir.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(OptionA2Error::InvalidInput(format!(
            "scratch path {} is not a non-symlink directory",
            dir.display()
        )));
    }
    let free_bytes = available_free_bytes(dir)?;
    if free_bytes < min_free_bytes {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "scratch {} has only {} MiB free (< {} MiB required)",
            dir.display(),
            free_bytes / (1024 * 1024),
            min_free_bytes / (1024 * 1024),
        )));
    }

    // Real write-test (catches read-only FAT32 remounts and write-protected OEM Nav SD cards!)
    let probe_path = dir.join(format!(".mzd-boot-write-probe.{}", std::process::id()));
    let _ = fs::remove_file(&probe_path);
    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe_path)?;
        let pattern = [0xA5u8; 4096];
        f.write_all(&pattern)?;
        f.sync_all()?;
        Ok(())
    })();
    let _ = fs::remove_file(&probe_path);
    write_res.map_err(|e| {
        OptionA2Error::SafetyInterlock(format!(
            "scratch {} failed write-test (read-only media?): {e}",
            dir.display()
        ))
    })?;

    let has_existing_recovery = dir
        .join(mzd_boot_layout::recovery::RECOVERY_DIR_NAME)
        .join(mzd_boot_layout::recovery::RECOVERY_JOURNAL_FILE)
        .is_file();

    Ok(ScratchMediaInfo {
        kind,
        device_path,
        mount_dir: dir.to_path_buf(),
        free_bytes,
        has_existing_recovery,
    })
}

/// Candidate removable `/dev/sd*` partition discovered from `/sys/block`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovableBlockCandidate {
    pub disk_name: String,
    pub part_dev: PathBuf,
    pub kind: ScratchMediaKind,
    pub read_only: bool,
}

/// Enumerate removable `/sys/block/sd*` partitions (ignoring internal `mmcblk*`/`ffx*` and
/// skipping any device whose `/sys/block/<disk>/ro` is `"1"` — e.g. RO Mazda OEM Nav SD cards).
pub fn discover_writable_removable_candidates(
    sys_block: &Path,
    dev_dir: &Path,
) -> Vec<RemovableBlockCandidate> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(sys_block) else {
        return out;
    };
    let mut disks: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("sd") && n.len() <= 4)
        .collect();
    disks.sort();

    for disk in disks {
        let base = sys_block.join(&disk);
        let removable = fs::read_to_string(base.join("removable"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        if !removable {
            continue;
        }
        let read_only = fs::read_to_string(base.join("ro"))
            .map(|s| s.trim() == "1")
            .unwrap_or(true);
        if read_only {
            // Skip RO Mazda OEM Navigation SD card or physically write-protected media!
            continue;
        }
        // Skip empty card-reader slots where `/sys/block/<disk>/size` explicitly reports `0`.
        if let Ok(sz_raw) = fs::read_to_string(base.join("size"))
            && sz_raw.trim() == "0"
        {
            continue;
        }
        let vendor = fs::read_to_string(base.join("device/vendor")).unwrap_or_default();
        let model = fs::read_to_string(base.join("device/model")).unwrap_or_default();
        let kind = classify_removable_sd_kind(&vendor, &model);

        let mut found_part = false;
        for p in 1..=4u8 {
            let p_name = format!("{disk}{p}");
            let p_sys = base.join(&p_name);
            let p_ro = fs::read_to_string(p_sys.join("ro"))
                .map(|s| s.trim() == "1")
                .unwrap_or(false);
            let p_dev = dev_dir.join(&p_name);
            if !p_ro && (p_sys.is_dir() || p_dev.exists()) {
                out.push(RemovableBlockCandidate {
                    disk_name: disk.clone(),
                    part_dev: p_dev,
                    kind,
                    read_only: false,
                });
                found_part = true;
            }
        }
        if !found_part {
            let whole = dev_dir.join(&disk);
            if whole.exists() {
                out.push(RemovableBlockCandidate {
                    disk_name: disk,
                    part_dev: whole,
                    kind,
                    read_only: false,
                });
            }
        }
    }
    out
}

#[cfg(unix)]
mod unix_sys {
    use crate::OptionA2Error;
    use std::ffi::{CString, c_char, c_int, c_ulong};
    use std::path::Path;

    // Platform-accurate `struct statvfs` bindings (zero external `libc` crate!).
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[repr(C)]
    struct Statvfs {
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

    #[cfg(all(target_os = "linux", target_pointer_width = "32"))]
    #[repr(C)]
    struct Statvfs64 {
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

    #[cfg(target_os = "macos")]
    #[repr(C)]
    struct Statvfs {
        f_bsize: c_ulong,
        f_frsize: c_ulong,
        f_blocks: u32,
        f_bfree: u32,
        f_bavail: u32,
        f_files: u32,
        f_ffree: u32,
        f_favail: u32,
        f_fsid: c_ulong,
        f_flag: c_ulong,
        f_namemax: c_ulong,
    }

    unsafe extern "C" {
        #[cfg(not(all(
            target_os = "linux",
            target_pointer_width = "32",
            not(target_env = "musl")
        )))]
        fn statvfs(path: *const c_char, buf: *mut std::ffi::c_void) -> c_int;
        #[cfg(all(
            target_os = "linux",
            target_pointer_width = "32",
            not(target_env = "musl")
        ))]
        fn statvfs64(path: *const c_char, buf: *mut std::ffi::c_void) -> c_int;
    }

    pub(super) fn statvfs_avail_bytes(dir: &Path) -> Result<u64, OptionA2Error> {
        let cpath = CString::new(dir.as_os_str().as_encoded_bytes())
            .map_err(|_| OptionA2Error::InvalidInput("NUL byte in scratch path".to_string()))?;

        #[cfg(all(target_os = "linux", target_pointer_width = "32"))]
        {
            // SAFETY: Zeroed `Statvfs64` matches 64-bit-fsblkcnt Linux ARMv7 glibc/musl ABI.
            let mut st: Statvfs64 = unsafe { std::mem::zeroed() };
            #[cfg(target_env = "musl")]
            let rc = unsafe { statvfs(cpath.as_ptr(), (&mut st as *mut Statvfs64).cast()) };
            #[cfg(not(target_env = "musl"))]
            let rc = unsafe { statvfs64(cpath.as_ptr(), (&mut st as *mut Statvfs64).cast()) };
            if rc != 0 {
                return Err(OptionA2Error::Io(format!(
                    "statvfs({}) failed: {}",
                    dir.display(),
                    std::io::Error::last_os_error()
                )));
            }
            let unit = if st.f_frsize > 0 {
                st.f_frsize as u64
            } else {
                st.f_bsize as u64
            };
            Ok(st.f_bavail.saturating_mul(unit))
        }

        #[cfg(not(all(target_os = "linux", target_pointer_width = "32")))]
        {
            // SAFETY: Zeroed `Statvfs` matches platform ABI.
            let mut st: Statvfs = unsafe { std::mem::zeroed() };
            let rc = unsafe { statvfs(cpath.as_ptr(), (&mut st as *mut Statvfs).cast()) };
            if rc != 0 {
                return Err(OptionA2Error::Io(format!(
                    "statvfs({}) failed: {}",
                    dir.display(),
                    std::io::Error::last_os_error()
                )));
            }
            let unit = if st.f_frsize > 0 {
                st.f_frsize as u64
            } else {
                st.f_bsize as u64
            };
            #[allow(clippy::unnecessary_cast)]
            let avail = st.f_bavail as u64;
            Ok(avail.saturating_mul(unit))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_usb_vs_sd_and_skips_ro_oem_nav_sd() {
        assert_eq!(
            classify_removable_sd_kind("Generic", "USB Flash Disk"),
            ScratchMediaKind::UsbDrive
        );
        assert_eq!(
            classify_removable_sd_kind("Generic", "SD/MMC Card Reader"),
            ScratchMediaKind::SdCard
        );
        assert_eq!(
            classify_removable_sd_kind("Generic", "Ultra HS-COMBO"),
            ScratchMediaKind::SdCard
        );

        let root = std::env::temp_dir().join(format!("mzd-scratch-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sys = root.join("sys_block");
        let dev = root.join("dev");
        fs::create_dir_all(&dev).unwrap();

        // sda: RO Mazda OEM Nav SD card -> MUST be skipped!
        fs::create_dir_all(sys.join("sda/device")).unwrap();
        fs::create_dir_all(sys.join("sda/sda1")).unwrap();
        fs::write(sys.join("sda/removable"), "1\n").unwrap();
        fs::write(sys.join("sda/ro"), "1\n").unwrap();
        fs::write(sys.join("sda/device/model"), "SD Card Reader\n").unwrap();

        // sdb: Writable USB stick -> included as UsbDrive
        fs::create_dir_all(sys.join("sdb/device")).unwrap();
        fs::create_dir_all(sys.join("sdb/sdb1")).unwrap();
        fs::write(sys.join("sdb/removable"), "1\n").unwrap();
        fs::write(sys.join("sdb/ro"), "0\n").unwrap();
        fs::write(sys.join("sdb/device/vendor"), "SanDisk\n").unwrap();
        fs::write(sys.join("sdb/device/model"), "Ultra Fit\n").unwrap();

        // mmcblk0: internal eMMC -> NEVER scanned!
        fs::create_dir_all(sys.join("mmcblk0")).unwrap();
        fs::write(sys.join("mmcblk0/removable"), "0\n").unwrap();
        fs::write(sys.join("mmcblk0/ro"), "0\n").unwrap();

        let cands = discover_writable_removable_candidates(&sys, &dev);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].disk_name, "sdb");
        assert_eq!(cands[0].kind, ScratchMediaKind::UsbDrive);

        // Probe real temp dir with 1 MiB threshold (passes on any host disk!)
        let scratch_dir = root.join("mnt_usb");
        fs::create_dir_all(&scratch_dir).unwrap();
        let info = probe_scratch_directory(
            &scratch_dir,
            ScratchMediaKind::UsbDrive,
            Some(PathBuf::from("/dev/sdb1")),
            1024 * 1024,
        )
        .unwrap();
        assert_eq!(info.kind, ScratchMediaKind::UsbDrive);
        assert!(info.free_bytes >= 1024 * 1024);
        assert!(!info.has_existing_recovery);

        // Unreasonably huge threshold (100 TiB) MUST fail closed!
        assert!(
            probe_scratch_directory(
                &scratch_dir,
                ScratchMediaKind::UsbDrive,
                None,
                100 * 1024 * 1024 * 1024 * 1024,
            )
            .is_err()
        );

        let _ = fs::remove_dir_all(&root);
    }
}
