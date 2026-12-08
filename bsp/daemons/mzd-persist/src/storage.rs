// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-brick removable SD/USB storage discovery, internal-flash guard, and
//! testable OS storage platform (`StoragePlatform`).
//!
//! Enforces Greenlight OS's non-negotiable hardware safety rule:
//! - NEVER write to internal NOR (`ecspi1`/`2008000`), NAND (`gpmi`/`00112000`/`112000.nand`/`mtd*`/`ubi*`/`ffx*`),
//!   eMMC (`usdhc3`/`2198000.mmc`, `usdhc4`/`219c000`, `device/type == "MMC"`), or eFuses (`ocotp`/`21bc000`).
//! - NEVER mutate `CMUBOOT` (`cmu-boot.toml`) boot partitions.
//! - Prefer removable SD/USB `p4` Data partition (`sda4` / `sdb4`, `ext4` `noatime,sync`
//!   per `docs/boot-spec.md`), falling back cleanly to mounted removable USB storage or
//!   pure `InMemory` mode on bench/simulator hosts.

use crate::integrity::open_dir_nofollow;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Preferred mountpoint for the `p4` Data partition (`docs/boot-spec.md`).
pub const DEFAULT_DATA_MOUNT: &str = "/mnt/data";

/// Subdirectory inside a shared removable mount (e.g., `/mnt/usb`) holding persistent data.
pub const DATA_SUBDIR_NAME: &str = "greenlight-data";

/// Marker filename identifying a `CMUBOOT` boot partition (`docs/boot-spec.md`), which
/// persistence MUST never mutate.
pub const CMUBOOT_MARKER_FILE: &str = "cmu-boot.toml";

/// Default `vfat` mount options enforcing owner-only `0600` files and `0700` directories
/// so secret pairing keys are never world-readable on FAT32 USB/SD drives.
pub const VFAT_SECRET_MOUNT_OPTIONS: &str = "fmask=0177,dmask=0077,shortname=mixed,utf8";

static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Policy controlling which storage backends are permitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoragePolicy {
    /// Production CMU mode: ONLY verified removable SD/USB block devices are allowed.
    /// Internal flash/eMMC/NAND/NOR and volatile tmpfs are rejected (falling back to InMemory).
    RemovableOnly,
    /// Desktop / integration test mode: allow writing to an explicitly configured directory
    /// without Linux `/proc/mounts` removable-block verification.
    ExplicitDirectory,
}

/// Access mode governing whether discovery may mutate/mount storage or must remain zero-write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AccessMode {
    /// Normal read/write operation: requires a writable mount and probes writability.
    #[default]
    ReadWrite,
    /// Read-only inspection or cold-boot restore: accepts RO removable mounts with ZERO writes
    /// (never calls `create_dir`, `probe_writable`, or auto-mount).
    ReadOnly,
    /// Fast ACC-OFF quiesce path: accepts ONLY already-mounted RW removable mounts with ZERO
    /// auto-mount, ZERO `probe_writable`, and ZERO directory creation.
    QuiesceFast,
}

/// Active storage mode reported by the persistence manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageMode {
    /// Persisting to a verified directory (removable SD/USB on CMU, or explicit test dir).
    Persistent {
        data_dir: PathBuf,
        mount_point: Option<PathBuf>,
        backing_device: Option<String>,
        fstype: Option<String>,
        read_only: bool,
        expected_st_dev: Option<u64>,
    },
    /// Running purely in RAM (no safe removable storage mounted, or bench/simulator mode).
    InMemory { reason: String },
}

impl StorageMode {
    pub fn is_persistent(&self) -> bool {
        matches!(self, Self::Persistent { .. })
    }

    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            Self::Persistent {
                read_only: true,
                ..
            }
        )
    }

    pub fn data_dir(&self) -> Option<&Path> {
        match self {
            Self::Persistent { data_dir, .. } => Some(data_dir.as_path()),
            Self::InMemory { .. } => None,
        }
    }

    pub fn mount_point(&self) -> Option<&Path> {
        match self {
            Self::Persistent { mount_point, .. } => mount_point.as_deref(),
            Self::InMemory { .. } => None,
        }
    }

    pub fn expected_st_dev(&self) -> Option<u64> {
        match self {
            Self::Persistent {
                expected_st_dev, ..
            } => *expected_st_dev,
            Self::InMemory { .. } => None,
        }
    }
}

/// Safety classification of a backing block device or filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceSafety {
    /// Verified removable USB/SD block device safe for Greenlight persistence.
    SafeRemovable,
    /// Internal CMU flash (NOR/NAND/eMMC/MTD/UBI/FlashFX/OCOTP) — STRICTLY FORBIDDEN!
    ForbiddenInternalFlash(String),
    /// Volatile RAM/pseudo filesystem (`tmpfs`, `ramfs`, `rootfs`, `squashfs`, `overlay`).
    VolatileRam(String),
    /// Cannot prove device is removable — fail closed under `StoragePolicy::RemovableOnly`.
    Unverified(String),
}

/// Parsed line from `/proc/mounts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    pub device: String,
    pub mount_point: PathBuf,
    pub fstype: String,
    pub read_only: bool,
    pub options: String,
}

/// Metadata read from `/sys/block/<base>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SysBlockInfo {
    pub removable: Option<bool>,
    pub sysfs_target: Option<String>,
    /// Value of `/sys/block/<base>/device/type` (e.g. `"SD"` vs `"MMC"` for eMMC).
    pub device_type: Option<String>,
}

/// Mount flags preserved across `MS_REMOUNT` transitions (both RO and RW).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreservedMountFlags {
    pub noatime: bool,
    pub nodiratime: bool,
    pub relatime: bool,
    pub synchronous: bool,
    pub nosuid: bool,
    pub nodev: bool,
    pub noexec: bool,
}

impl PreservedMountFlags {
    /// Parse preserved mount flags from a `/proc/mounts` comma-separated options field.
    pub fn from_proc_options(opts: &str) -> Self {
        let mut flags = Self::default();
        for tok in opts.split(',') {
            match tok {
                "noatime" => flags.noatime = true,
                "nodiratime" => flags.nodiratime = true,
                "relatime" => flags.relatime = true,
                "sync" => flags.synchronous = true,
                "nosuid" => flags.nosuid = true,
                "nodev" => flags.nodev = true,
                "noexec" => flags.noexec = true,
                _ => {}
            }
        }
        flags
    }

    /// Merge two flag sets (union).
    pub fn merge(self, other: Self) -> Self {
        Self {
            noatime: self.noatime || other.noatime,
            nodiratime: self.nodiratime || other.nodiratime,
            relatime: self.relatime || other.relatime,
            synchronous: self.synchronous || other.synchronous,
            nosuid: self.nosuid || other.nosuid,
            nodev: self.nodev || other.nodev,
            noexec: self.noexec || other.noexec,
        }
    }

    /// Extract preserved flags from Linux `statvfs::f_flag`.
    #[cfg(target_os = "linux")]
    pub fn from_statvfs_flags(f_flag: libc::c_ulong) -> Self {
        Self {
            noatime: (f_flag & libc::MS_NOATIME) != 0,
            nodiratime: (f_flag & libc::MS_NODIRATIME) != 0,
            relatime: (f_flag & libc::MS_RELATIME) != 0,
            synchronous: (f_flag & libc::MS_SYNCHRONOUS) != 0,
            nosuid: (f_flag & libc::MS_NOSUID) != 0,
            nodev: (f_flag & libc::MS_NODEV) != 0,
            noexec: (f_flag & libc::MS_NOEXEC) != 0,
        }
    }

    /// Convert to Linux `mount(2)` bitmask.
    #[cfg(target_os = "linux")]
    pub fn to_linux_flags(self) -> libc::c_ulong {
        let mut out: libc::c_ulong = 0;
        if self.noatime {
            out |= libc::MS_NOATIME;
        }
        if self.nodiratime {
            out |= libc::MS_NODIRATIME;
        }
        if self.relatime && !self.noatime {
            out |= libc::MS_RELATIME;
        }
        if self.synchronous {
            out |= libc::MS_SYNCHRONOUS;
        }
        if self.nosuid {
            out |= libc::MS_NOSUID;
        }
        if self.nodev {
            out |= libc::MS_NODEV;
        }
        if self.noexec {
            out |= libc::MS_NOEXEC;
        }
        out
    }
}

/// Return filesystem-specific mount data string (`vfat` gets owner-only `0600`/`0700` masks).
pub fn mount_options_for_fstype(fstype: &str) -> Option<&'static str> {
    if fstype.eq_ignore_ascii_case("vfat") {
        Some(VFAT_SECRET_MOUNT_OPTIONS)
    } else {
        None
    }
}

/// Storage / mount / quiesce errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageError {
    ForbiddenDevice(String),
    MountFailed(String),
    SyncFailed(String),
    RemountFailed(String),
    Io(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForbiddenDevice(s) => write!(f, "forbidden internal/unsafe device: {s}"),
            Self::MountFailed(s) => write!(f, "mount failed: {s}"),
            Self::SyncFailed(s) => write!(f, "filesystem sync failed: {s}"),
            Self::RemountFailed(s) => write!(f, "remount failed: {s}"),
            Self::Io(s) => write!(f, "storage I/O error: {s}"),
        }
    }
}

impl std::error::Error for StorageError {}

/// Testable OS abstraction for mount discovery, `/sys/block` inspection, `syncfs`, and remounting.
pub trait StoragePlatform: Send {
    fn read_proc_mounts(&self) -> io::Result<String>;
    fn inspect_sys_block(&self, base_dev: &str) -> SysBlockInfo;
    fn device_exists(&self, dev_path: &Path) -> bool;

    /// Canonicalize a `/dev/...` device node path (resolves `/dev/disk/by-*` symlinks on Linux).
    fn resolve_device_path(&self, dev_path: &Path) -> PathBuf {
        dev_path.to_path_buf()
    }

    /// Verify that `mount_point` is an active mountpoint boundary (`stat(mp).st_dev != stat(mp/..).st_dev` on Linux).
    fn verify_mount_boundary(&self, mount_point: &Path) -> Result<(), StorageError>;

    fn mount_removable(
        &mut self,
        dev_path: &Path,
        mount_point: &Path,
        fstype: &str,
    ) -> Result<(), StorageError>;
    fn mount_removable_ro(
        &mut self,
        dev_path: &Path,
        mount_point: &Path,
        fstype: &str,
    ) -> Result<(), StorageError>;
    fn umount(&mut self, mount_point: &Path) -> Result<(), StorageError>;
    fn sync_filesystem(&mut self, dir: &Path) -> Result<(), StorageError>;
    fn remount_read_only(&mut self, mount_point: &Path) -> Result<(), StorageError>;
    fn remount_read_write(&mut self, mount_point: &Path) -> Result<(), StorageError>;
}

/// Parse `/proc/mounts` contents into structured entries (unescaping `\040`, `\011`, `\012`, `\134`).
pub fn parse_proc_mounts(content: &str) -> Vec<MountEntry> {
    let mut out = Vec::new();
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        let Some(dev) = fields.next() else { continue };
        let Some(mp) = fields.next() else { continue };
        let Some(fs) = fields.next() else { continue };
        let Some(opts) = fields.next() else { continue };
        let read_only = opts.split(',').any(|o| o == "ro");
        out.push(MountEntry {
            device: unescape_mount_field(dev),
            mount_point: PathBuf::from(unescape_mount_field(mp)),
            fstype: fs.to_string(),
            read_only,
            options: opts.to_string(),
        });
    }
    out
}

fn unescape_mount_field(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            match &bytes[i + 1..i + 4] {
                b"040" => {
                    out.push(' ');
                    i += 4;
                    continue;
                }
                b"011" => {
                    out.push('\t');
                    i += 4;
                    continue;
                }
                b"012" => {
                    out.push('\n');
                    i += 4;
                    continue;
                }
                b"134" => {
                    out.push('\\');
                    i += 4;
                    continue;
                }
                _ => {}
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Find the active mount entry owning `path` (deepest mountpoint wins; later shadowed entry wins).
pub fn find_mount_for_path<'a>(mounts: &'a [MountEntry], path: &Path) -> Option<&'a MountEntry> {
    let mut best: Option<(usize, &'a MountEntry)> = None;
    for m in mounts {
        if path == m.mount_point || path.starts_with(&m.mount_point) {
            let depth = m.mount_point.components().count();
            match best {
                Some((best_depth, _)) if depth < best_depth => {}
                _ => best = Some((depth, m)),
            }
        }
    }
    best.map(|(_, entry)| entry)
}

#[cfg(target_os = "linux")]
fn find_mount_for_canonical_path<'a>(
    mounts: &'a [MountEntry],
    canon_path: &Path,
) -> Option<&'a MountEntry> {
    find_mount_for_path(mounts, canon_path)
}

#[cfg(not(target_os = "linux"))]
fn find_mount_for_canonical_path<'a>(
    mounts: &'a [MountEntry],
    canon_path: &Path,
) -> Option<&'a MountEntry> {
    if let Some(m) = find_mount_for_path(mounts, canon_path) {
        return Some(m);
    }
    // On macOS test hosts, `TempDir` lives under `/var/folders/...` which canonicalizes to
    // `/private/var/folders/...`; normalize trusted mock mountpoints for lookup only.
    let mut best: Option<(usize, &'a MountEntry)> = None;
    for m in mounts {
        let cmp_mp = fs::canonicalize(&m.mount_point).unwrap_or_else(|_| m.mount_point.clone());
        if canon_path == cmp_mp || canon_path.starts_with(&cmp_mp) {
            let depth = cmp_mp.components().count();
            match best {
                Some((best_depth, _)) if depth < best_depth => {}
                _ => best = Some((depth, m)),
            }
        }
    }
    best.map(|(_, entry)| entry)
}

/// Derive the Linux `/sys/block/<base>` device name from `/dev/sda4`, `/dev/mmcblk0p4`, etc.
pub fn base_block_device(device: &str) -> Option<String> {
    let name = device.strip_prefix("/dev/").unwrap_or(device);
    if name.is_empty() || name.contains('/') {
        return None;
    }
    if name.starts_with("mmcblk") || name.starts_with("nvme") {
        // e.g. mmcblk0p4 -> mmcblk0
        if let Some(pos) = name.rfind('p') {
            let suffix = &name[pos + 1..];
            if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
                return Some(name[..pos].to_string());
            }
        }
        return Some(name.to_string());
    }
    let trimmed = name.trim_end_matches(|c: char| c.is_ascii_digit());
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Strictly classify whether `(device, fstype, sys_info)` is safe removable storage.
///
/// Enforces Mazda Gen-1 zero-brick locks:
/// - Internal NOR (`ecspi1`/`2008000`), NAND (`gpmi`/`00112000`/`112000.nand`/`112000.gpmi`/`mtd`/`ubi`/`ffx`),
///   eMMC (`usdhc3`/`2198000.mmc`, `usdhc4`/`219c000`, `device/type == "MMC"`), and eFuses (`ocotp`)
///   are unconditionally forbidden.
/// - `sys.sysfs_target` MUST be `Some(...)` before returning `SafeRemovable` (fail closed!).
/// - `mmcblk*` is allowed ONLY if `removable == Some(true)`, `device_type == Some("SD")`, and
///   `sysfs_target` excludes forbidden controllers.
pub fn classify_device(device: &str, fstype: &str, sys: &SysBlockInfo) -> DeviceSafety {
    let fs_lower = fstype.to_ascii_lowercase();
    if matches!(
        fs_lower.as_str(),
        "tmpfs"
            | "ramfs"
            | "rootfs"
            | "devtmpfs"
            | "proc"
            | "sysfs"
            | "debugfs"
            | "overlay"
            | "squashfs"
            | "cgroup"
            | "cgroup2"
    ) || matches!(device, "none" | "tmpfs" | "rootfs" | "ramfs" | "devtmpfs")
    {
        return DeviceSafety::VolatileRam(format!("{device} ({fstype})"));
    }

    let dev_name = device.strip_prefix("/dev/").unwrap_or(device);
    let dev_lower = dev_name.to_ascii_lowercase();

    // Hard blocklist for internal flash, MTD, NAND, UBI, FlashFX, eMMC boot/RPMB partitions.
    for forbidden in ["mtd", "ubi", "ffx", "loop", "zram", "ram"] {
        if dev_lower.starts_with(forbidden) {
            return DeviceSafety::ForbiddenInternalFlash(format!(
                "device `{device}` matches internal/forbidden class `{forbidden}*`"
            ));
        }
    }
    if dev_lower.contains("boot0") || dev_lower.contains("boot1") || dev_lower.contains("rpmb") {
        return DeviceSafety::ForbiddenInternalFlash(format!(
            "device `{device}` is an eMMC hardware boot/RPMB partition"
        ));
    }

    // Hard blocklist on sysfs controller paths matching Mazda Gen-1 internal flash controllers.
    if let Some(ref target) = sys.sysfs_target {
        let t_low = target.to_ascii_lowercase();
        for forbidden_ctrl in [
            "2198000", // i.MX6 usdhc3 internal MMC04G eMMC
            "usdhc3",
            "219c000", // i.MX6 usdhc4
            "usdhc4",
            "00112000",    // i.MX6 gpmi NAND (legacy DT address)
            "112000.nand", // mainline Linux i.MX6Q DT `112000.nand-controller`
            "112000.gpmi",
            "gpmi",
            "2008000", // i.MX6 ecspi1 NOR flash
            "ecspi1",
            "21bc000", // i.MX6 ocotp eFuses
            "ocotp",
        ] {
            if t_low.contains(forbidden_ctrl) {
                return DeviceSafety::ForbiddenInternalFlash(format!(
                    "device `{device}` resolves to forbidden internal controller ({target})"
                ));
            }
        }
    }

    let Some(ref sysfs_target) = sys.sysfs_target else {
        // Fail closed when sysfs controller path cannot be resolved!
        if dev_lower.starts_with("mmcblk") && sys.removable != Some(true) {
            return DeviceSafety::ForbiddenInternalFlash(format!(
                "non-removable MMC device `{device}` treated as internal eMMC"
            ));
        }
        return DeviceSafety::Unverified(format!(
            "device `{device}` has no verified /sys/block controller path"
        ));
    };

    let is_usb_bus = sysfs_target.to_ascii_lowercase().contains("/usb");

    // Removable USB mass-storage / USB SD card reader (Mazda Gen-1 usbh1 0424:4040 -> /dev/sd*).
    if dev_lower.starts_with("sd") {
        if sys.removable == Some(true) || is_usb_bus {
            return DeviceSafety::SafeRemovable;
        }
        return DeviceSafety::Unverified(format!(
            "SCSI device `{device}` is neither flagged removable nor on a USB bus"
        ));
    }

    // External SD card on mmcblk (ONLY if explicitly removable, device/type == "SD", and outside usdhc3/4).
    if dev_lower.starts_with("mmcblk") {
        if sys.removable != Some(true) {
            return DeviceSafety::ForbiddenInternalFlash(format!(
                "non-removable MMC device `{device}` treated as internal eMMC"
            ));
        }
        match sys.device_type.as_deref() {
            Some("SD") => return DeviceSafety::SafeRemovable,
            Some("MMC") => {
                return DeviceSafety::ForbiddenInternalFlash(format!(
                    "MMC/eMMC card type (`device/type == MMC`) rejected on `{device}`"
                ));
            }
            Some(other) => {
                return DeviceSafety::Unverified(format!(
                    "MMC device `{device}` has unexpected device/type `{other}` (expected `SD`)"
                ));
            }
            None => {
                return DeviceSafety::Unverified(format!(
                    "MMC device `{device}` missing /sys/block/<dev>/device/type (`SD` required)"
                ));
            }
        }
    }

    DeviceSafety::Unverified(format!("unrecognized device `{device}` ({fstype})"))
}

/// Configuration for automatic removable data partition discovery.
#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    pub policy: StoragePolicy,
    pub access_mode: AccessMode,
    /// Optional explicit directory (e.g. from `--data-dir` or `GREENLIGHT_DATA_DIR`).
    pub explicit_dir: Option<PathBuf>,
    /// Existing mountpoints checked in priority order under `RemovableOnly`.
    pub candidate_mounts: Vec<PathBuf>,
    /// Legacy auto-mount flag retained strictly for API compatibility (always ignored; Greenlight
    /// mounts removable storage explicitly via `LiveUsbStore` / `Boot1Store` only).
    pub allow_auto_mount: bool,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            policy: StoragePolicy::RemovableOnly,
            access_mode: AccessMode::ReadWrite,
            explicit_dir: None,
            candidate_mounts: vec![PathBuf::from(DEFAULT_DATA_MOUNT)],
            allow_auto_mount: false,
        }
    }
}

/// Returns `true` if `mount_point` appears to be a `CMUBOOT` boot partition (contains `cmu-boot.toml`).
pub fn is_cmu_boot_partition(mount_point: &Path) -> bool {
    fs::symlink_metadata(mount_point.join(CMUBOOT_MARKER_FILE)).is_ok()
}

/// Verify on-disk mountpoint boundary via `stat(mp).st_dev != stat(mp/..).st_dev` (rejecting symlinks and `/`).
pub fn verify_mount_boundary_stat(mount_point: &Path) -> Result<u64, StorageError> {
    let mp_meta = fs::symlink_metadata(mount_point).map_err(|e| {
        StorageError::MountFailed(format!("stat mountpoint {}: {e}", mount_point.display()))
    })?;
    if mp_meta.file_type().is_symlink() {
        return Err(StorageError::ForbiddenDevice(format!(
            "mountpoint {} is a symlink",
            mount_point.display()
        )));
    }
    if !mp_meta.file_type().is_dir() {
        return Err(StorageError::MountFailed(format!(
            "mountpoint {} is not a directory",
            mount_point.display()
        )));
    }
    if mount_point == Path::new("/") {
        return Err(StorageError::ForbiddenDevice(
            "root filesystem `/` is never a valid removable mountpoint".to_string(),
        ));
    }
    let Some(parent) = mount_point.parent() else {
        return Err(StorageError::ForbiddenDevice(format!(
            "mountpoint {} has no parent directory",
            mount_point.display()
        )));
    };
    let parent_meta = fs::metadata(parent).map_err(|e| {
        StorageError::MountFailed(format!("stat parent of {}: {e}", mount_point.display()))
    })?;
    if mp_meta.dev() == parent_meta.dev() {
        return Err(StorageError::MountFailed(format!(
            "{} is not an active mountpoint (st_dev {} == parent st_dev)",
            mount_point.display(),
            mp_meta.dev()
        )));
    }
    Ok(mp_meta.dev())
}

struct SafePathResolution {
    ancestor: PathBuf,
    canon_ancestor: PathBuf,
    suffix: Vec<OsString>,
}

/// Resolve `dir` safely without falling back to raw un-canonicalized paths:
/// - Rejects any `Component::ParentDir` (`..`).
/// - Walks up via `symlink_metadata` (never `exists()`, so dangling symlinks are caught and rejected!).
/// - Rejects any symlink or non-directory component at the deepest existing ancestor.
/// - Canonicalizes the deepest existing ancestor (fail closed on error).
fn resolve_deepest_safe_ancestor(dir: &Path) -> Result<SafePathResolution, StorageError> {
    if dir.as_os_str().is_empty() {
        return Err(StorageError::ForbiddenDevice(
            "empty storage directory path".to_string(),
        ));
    }
    for comp in dir.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(StorageError::ForbiddenDevice(format!(
                "path traversal `..` rejected in {}",
                dir.display()
            )));
        }
    }

    let mut cur = dir.to_path_buf();
    let mut rev_suffix: Vec<OsString> = Vec::new();
    let ancestor = loop {
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "symlink rejected at {}",
                        cur.display()
                    )));
                }
                if !meta.file_type().is_dir() {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "non-directory path component at {}",
                        cur.display()
                    )));
                }
                break cur;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name() else {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "no existing ancestor found for {}",
                        dir.display()
                    )));
                };
                if name == "." || name == ".." {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "traversal segment rejected in {}",
                        dir.display()
                    )));
                }
                rev_suffix.push(name.to_os_string());
                let Some(parent) = cur.parent() else {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "no existing parent for {}",
                        cur.display()
                    )));
                };
                cur = if parent.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    parent.to_path_buf()
                };
            }
            Err(e) => {
                return Err(StorageError::ForbiddenDevice(format!(
                    "cannot inspect path {}: {e}",
                    cur.display()
                )));
            }
        }
    };

    let canon_ancestor = fs::canonicalize(&ancestor).map_err(|e| {
        StorageError::ForbiddenDevice(format!(
            "failed to canonicalize {}: {e}",
            ancestor.display()
        ))
    })?;
    rev_suffix.reverse();

    Ok(SafePathResolution {
        ancestor,
        canon_ancestor,
        suffix: rev_suffix,
    })
}

/// Verify that every directory component between `base` and `target` (inclusive) is a real
/// non-symlink directory residing on `expected_st_dev`.
fn verify_no_symlinks_or_submounts(
    base: &Path,
    target: &Path,
    expected_st_dev: u64,
) -> Result<(), StorageError> {
    let Ok(rel) = target.strip_prefix(base) else {
        return Err(StorageError::ForbiddenDevice(format!(
            "path {} escapes mount root {}",
            target.display(),
            base.display()
        )));
    };
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                let meta = fs::symlink_metadata(&cur).map_err(|e| {
                    StorageError::ForbiddenDevice(format!("cannot inspect {}: {e}", cur.display()))
                })?;
                if meta.file_type().is_symlink() {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "symlink rejected along mount path at {}",
                        cur.display()
                    )));
                }
                if !meta.file_type().is_dir() {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "non-directory component at {}",
                        cur.display()
                    )));
                }
                if meta.dev() != expected_st_dev {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "sub-mount/device change detected at {} (st_dev {} != mount {})",
                        cur.display(),
                        meta.dev(),
                        expected_st_dev
                    )));
                }
            }
            Component::CurDir => {}
            _ => {
                return Err(StorageError::ForbiddenDevice(format!(
                    "unsafe path component in {}",
                    target.display()
                )));
            }
        }
    }
    Ok(())
}

struct VerifiedMount {
    entry: MountEntry,
    resolved_device: String,
    mount_st_dev: u64,
    resolution: SafePathResolution,
}

fn verify_removable_dir_internal(
    dir: &Path,
    access_mode: AccessMode,
    platform: &dyn StoragePlatform,
) -> Result<VerifiedMount, StorageError> {
    let resolution = resolve_deepest_safe_ancestor(dir)?;

    let raw_mounts = platform
        .read_proc_mounts()
        .map_err(|e| StorageError::Io(format!("failed reading /proc/mounts: {e}")))?;
    let mounts = parse_proc_mounts(&raw_mounts);

    let Some(entry) = find_mount_for_canonical_path(&mounts, &resolution.canon_ancestor) else {
        return Err(StorageError::ForbiddenDevice(format!(
            "no mount entry found for {}",
            resolution.canon_ancestor.display()
        )));
    };

    platform.verify_mount_boundary(&entry.mount_point)?;
    let (_, mount_st_dev) = open_dir_nofollow(&entry.mount_point, None)
        .map_err(|e| StorageError::ForbiddenDevice(e.to_string()))?;

    let canon_mp = fs::canonicalize(&entry.mount_point).map_err(|e| {
        StorageError::ForbiddenDevice(format!(
            "cannot canonicalize mountpoint {}: {e}",
            entry.mount_point.display()
        ))
    })?;

    verify_no_symlinks_or_submounts(&canon_mp, &resolution.canon_ancestor, mount_st_dev)?;
    if resolution.ancestor.starts_with(&entry.mount_point) {
        verify_no_symlinks_or_submounts(&entry.mount_point, &resolution.ancestor, mount_st_dev)?;
    }

    if is_cmu_boot_partition(&entry.mount_point) {
        return Err(StorageError::ForbiddenDevice(format!(
            "mountpoint {} contains {CMUBOOT_MARKER_FILE} (CMUBOOT boot partition is off-limits)",
            entry.mount_point.display()
        )));
    }

    let resolved_dev_path = platform.resolve_device_path(Path::new(&entry.device));
    let resolved_device = resolved_dev_path.to_string_lossy().to_string();
    let sys = base_block_device(&resolved_device)
        .map(|b| platform.inspect_sys_block(&b))
        .unwrap_or_default();

    match classify_device(&resolved_device, &entry.fstype, &sys) {
        DeviceSafety::SafeRemovable => {
            if access_mode == AccessMode::ReadWrite && entry.read_only {
                return Err(StorageError::MountFailed(format!(
                    "{} ({}) is mounted read-only",
                    entry.mount_point.display(),
                    resolved_device
                )));
            }
            Ok(VerifiedMount {
                entry: entry.clone(),
                resolved_device,
                mount_st_dev,
                resolution,
            })
        }
        DeviceSafety::ForbiddenInternalFlash(reason) => Err(StorageError::ForbiddenDevice(reason)),
        DeviceSafety::VolatileRam(reason) => Err(StorageError::ForbiddenDevice(format!(
            "volatile RAM filesystem rejected for persistence: {reason}"
        ))),
        DeviceSafety::Unverified(reason) => Err(StorageError::ForbiddenDevice(reason)),
    }
}

/// Verify whether `dir` resides on a safe writable removable device according to `/proc/mounts`.
pub fn verify_removable_dir(
    dir: &Path,
    platform: &dyn StoragePlatform,
) -> Result<MountEntry, StorageError> {
    verify_removable_dir_with_mode(dir, AccessMode::ReadWrite, platform)
}

/// Verify whether `dir` resides on a safe removable device under `access_mode`
/// (`AccessMode::ReadOnly` permits RO mounts; `ReadWrite`/`QuiesceFast` require RW).
pub fn verify_removable_dir_with_mode(
    dir: &Path,
    access_mode: AccessMode,
    platform: &dyn StoragePlatform,
) -> Result<MountEntry, StorageError> {
    verify_removable_dir_internal(dir, access_mode, platform).map(|v| v.entry)
}

/// Create remaining non-existent `suffix` segments one-by-one under `base`, verifying
/// `O_DIRECTORY | O_NOFOLLOW` and `expected_st_dev` at every single step (never crosses an
/// unmounted mountpoint!).
fn create_suffix_on_dev(
    base: &Path,
    suffix: &[OsString],
    expected_st_dev: Option<u64>,
) -> Result<(PathBuf, u64), StorageError> {
    let (_, mut cur_dev) =
        open_dir_nofollow(base, expected_st_dev).map_err(|e| StorageError::Io(e.to_string()))?;
    let expected = Some(expected_st_dev.unwrap_or(cur_dev));

    let mut cur = base.to_path_buf();
    for seg in suffix {
        let _ = open_dir_nofollow(&cur, expected).map_err(|e| StorageError::Io(e.to_string()))?;
        cur.push(seg);
        match fs::create_dir(&cur) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(StorageError::Io(format!(
                    "create_dir {} failed: {e}",
                    cur.display()
                )));
            }
        }
        let (_, dev) =
            open_dir_nofollow(&cur, expected).map_err(|e| StorageError::Io(e.to_string()))?;
        cur_dev = dev;
    }
    Ok((cur, cur_dev))
}

/// Prepare `<mount_point>/greenlight-data` safely on `mount_st_dev` (rejecting symlinks & sub-mounts).
fn ensure_data_subdir_on_mount(
    mount_point: &Path,
    mount_st_dev: u64,
    access_mode: AccessMode,
) -> Result<Option<PathBuf>, StorageError> {
    let data_dir = mount_point.join(DATA_SUBDIR_NAME);
    match fs::symlink_metadata(&data_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(StorageError::ForbiddenDevice(format!(
                    "symlink rejected at {}",
                    data_dir.display()
                )));
            }
            if !meta.file_type().is_dir() {
                return Err(StorageError::ForbiddenDevice(format!(
                    "non-directory at {}",
                    data_dir.display()
                )));
            }
            let _ = open_dir_nofollow(&data_dir, Some(mount_st_dev))
                .map_err(|e| StorageError::ForbiddenDevice(e.to_string()))?;
            Ok(Some(data_dir))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => match access_mode {
            AccessMode::ReadOnly | AccessMode::QuiesceFast => Ok(None),
            AccessMode::ReadWrite => {
                let (created, _) = create_suffix_on_dev(
                    mount_point,
                    &[OsString::from(DATA_SUBDIR_NAME)],
                    Some(mount_st_dev),
                )?;
                Ok(Some(created))
            }
        },
        Err(e) => Err(StorageError::Io(format!(
            "stat {} failed: {e}",
            data_dir.display()
        ))),
    }
}

/// Discover and validate the active storage backend (gracefully falling back to `InMemory`).
pub fn discover_storage(cfg: &DiscoveryConfig, platform: &mut dyn StoragePlatform) -> StorageMode {
    if let Some(ref explicit) = cfg.explicit_dir {
        match cfg.policy {
            StoragePolicy::ExplicitDirectory => {
                return discover_explicit_dir(explicit, cfg.access_mode);
            }
            StoragePolicy::RemovableOnly => {
                return discover_removable_explicit(explicit, cfg.access_mode, platform);
            }
        }
    }

    // Check already-mounted removable candidates first.
    let raw_mounts = match platform.read_proc_mounts() {
        Ok(s) => s,
        Err(e) => {
            return StorageMode::InMemory {
                reason: format!("cannot inspect /proc/mounts ({e}); using in-memory fallback"),
            };
        }
    };
    let mounts = parse_proc_mounts(&raw_mounts);

    let mut already_ro_fallback: Option<StorageMode> = None;
    let mut quiesce_rejection_reason: Option<String> = None;

    for mp in &cfg.candidate_mounts {
        let Some(entry) = find_mount_for_path(&mounts, mp) else {
            continue;
        };
        if entry.mount_point != *mp {
            continue;
        }
        if cfg.access_mode == AccessMode::ReadWrite && entry.read_only {
            continue;
        }
        if let Err(e) = platform.verify_mount_boundary(&entry.mount_point) {
            if cfg.access_mode == AccessMode::QuiesceFast && quiesce_rejection_reason.is_none() {
                quiesce_rejection_reason = Some(format!(
                    "removable mount {} ({}, {}) skipped before quiesce: {e}",
                    entry.mount_point.display(),
                    entry.device,
                    entry.fstype
                ));
            }
            continue;
        }
        if is_cmu_boot_partition(&entry.mount_point) {
            continue;
        }
        let mp_dev = match open_dir_nofollow(&entry.mount_point, None) {
            Ok((_, dev)) => dev,
            Err(e) => {
                if cfg.access_mode == AccessMode::QuiesceFast && quiesce_rejection_reason.is_none()
                {
                    quiesce_rejection_reason = Some(format!(
                        "removable mount {} ({}, {}) already inaccessible before quiesce (USB/SD likely disconnected by ACC power cut; prior rw,sync commits durable): {e}",
                        entry.mount_point.display(),
                        entry.device,
                        entry.fstype
                    ));
                }
                continue;
            }
        };

        let resolved_dev = platform
            .resolve_device_path(Path::new(&entry.device))
            .to_string_lossy()
            .to_string();
        let base_dev = base_block_device(&resolved_dev);
        let sys = base_dev
            .as_deref()
            .map(|b| platform.inspect_sys_block(b))
            .unwrap_or_default();
        match classify_device(&resolved_dev, &entry.fstype, &sys) {
            DeviceSafety::SafeRemovable => {}
            DeviceSafety::Unverified(reason) => {
                if cfg.access_mode == AccessMode::QuiesceFast && quiesce_rejection_reason.is_none()
                {
                    let detail = match base_dev.as_deref() {
                        Some(base) if base.starts_with("sd") && sys.sysfs_target.is_none() => {
                            format!(
                                "removable mount {} ({}, {}) already disconnected before quiesce (sysfs /sys/block/{base} gone after ACC power cut; prior rw,sync commits durable)",
                                entry.mount_point.display(),
                                resolved_dev,
                                entry.fstype
                            )
                        }
                        _ => format!(
                            "removable mount {} ({}, {}) skipped before quiesce: {reason}",
                            entry.mount_point.display(),
                            resolved_dev,
                            entry.fstype
                        ),
                    };
                    quiesce_rejection_reason = Some(detail);
                }
                continue;
            }
            DeviceSafety::ForbiddenInternalFlash(_) | DeviceSafety::VolatileRam(_) => {
                continue;
            }
        }

        let data_dir_res = ensure_data_subdir_on_mount(&entry.mount_point, mp_dev, cfg.access_mode);
        let candidate_mode = match data_dir_res {
            Ok(Some(data_dir)) => {
                if cfg.access_mode == AccessMode::ReadWrite
                    && !probe_writable(&data_dir, Some(mp_dev))
                {
                    continue;
                }
                StorageMode::Persistent {
                    data_dir,
                    mount_point: Some(entry.mount_point.clone()),
                    backing_device: Some(resolved_dev),
                    fstype: Some(entry.fstype.clone()),
                    read_only: cfg.access_mode == AccessMode::ReadOnly || entry.read_only,
                    expected_st_dev: Some(mp_dev),
                }
            }
            Ok(None) => {
                // ReadOnly or QuiesceFast: zero-write mode; mountpoint is valid even if
                // `greenlight-data` hasn't been created yet.
                StorageMode::Persistent {
                    data_dir: entry.mount_point.join(DATA_SUBDIR_NAME),
                    mount_point: Some(entry.mount_point.clone()),
                    backing_device: Some(resolved_dev),
                    fstype: Some(entry.fstype.clone()),
                    read_only: cfg.access_mode == AccessMode::ReadOnly || entry.read_only,
                    expected_st_dev: Some(mp_dev),
                }
            }
            Err(e) => {
                if cfg.access_mode == AccessMode::QuiesceFast && quiesce_rejection_reason.is_none()
                {
                    quiesce_rejection_reason = Some(format!(
                        "removable mount {} ({}, {}) data dir inaccessible before quiesce: {e}",
                        entry.mount_point.display(),
                        resolved_dev,
                        entry.fstype
                    ));
                }
                continue;
            }
        };

        // In QuiesceFast, prefer an active RW removable mount over an already-RO mount so a
        // write-protected/already-quiesced mount never shadows a secondary RW removable mount.
        if cfg.access_mode == AccessMode::QuiesceFast && entry.read_only {
            if already_ro_fallback.is_none() {
                already_ro_fallback = Some(candidate_mode);
            }
            continue;
        }
        return candidate_mode;
    }

    if let Some(ro_mode) = already_ro_fallback {
        return ro_mode;
    }

    StorageMode::InMemory {
        reason: match cfg.access_mode {
            AccessMode::ReadOnly => "no readable removable SD/USB data partition mounted".into(),
            AccessMode::QuiesceFast => quiesce_rejection_reason.unwrap_or_else(|| {
                "no already-mounted writable removable SD/USB partition to quiesce".into()
            }),
            AccessMode::ReadWrite => "no writable removable SD/USB data partition mounted".into(),
        },
    }
}

fn discover_explicit_dir(explicit: &Path, access_mode: AccessMode) -> StorageMode {
    let res = match resolve_deepest_safe_ancestor(explicit) {
        Ok(r) => r,
        Err(e) => {
            return StorageMode::InMemory {
                reason: format!("explicit directory {} rejected: {e}", explicit.display()),
            };
        }
    };

    match access_mode {
        AccessMode::ReadOnly => {
            if !res.suffix.is_empty() {
                return StorageMode::InMemory {
                    reason: format!(
                        "explicit directory {} does not exist (read-only mode)",
                        explicit.display()
                    ),
                };
            }
            match open_dir_nofollow(explicit, None) {
                Ok((_, dev)) => StorageMode::Persistent {
                    data_dir: explicit.to_path_buf(),
                    mount_point: None,
                    backing_device: Some("explicit-dir".to_string()),
                    fstype: None,
                    read_only: true,
                    expected_st_dev: Some(dev),
                },
                Err(e) => StorageMode::InMemory {
                    reason: format!("explicit directory {} unreadable: {e}", explicit.display()),
                },
            }
        }
        AccessMode::QuiesceFast => {
            if !res.suffix.is_empty() {
                return StorageMode::InMemory {
                    reason: format!(
                        "explicit directory {} does not exist (quiesce-fast mode)",
                        explicit.display()
                    ),
                };
            }
            match open_dir_nofollow(explicit, None) {
                Ok((_, dev)) => StorageMode::Persistent {
                    data_dir: explicit.to_path_buf(),
                    mount_point: None,
                    backing_device: Some("explicit-dir".to_string()),
                    fstype: None,
                    read_only: false,
                    expected_st_dev: Some(dev),
                },
                Err(e) => StorageMode::InMemory {
                    reason: format!(
                        "explicit directory {} inaccessible: {e}",
                        explicit.display()
                    ),
                },
            }
        }
        AccessMode::ReadWrite => {
            let (target, dev) = match create_suffix_on_dev(&res.ancestor, &res.suffix, None) {
                Ok(v) => v,
                Err(e) => {
                    return StorageMode::InMemory {
                        reason: format!(
                            "explicit directory {} could not be prepared: {e}",
                            explicit.display()
                        ),
                    };
                }
            };
            if probe_writable(&target, Some(dev)) {
                StorageMode::Persistent {
                    data_dir: explicit.to_path_buf(),
                    mount_point: None,
                    backing_device: Some("explicit-dir".to_string()),
                    fstype: None,
                    read_only: false,
                    expected_st_dev: Some(dev),
                }
            } else {
                StorageMode::InMemory {
                    reason: format!("explicit directory {} is not writable", explicit.display()),
                }
            }
        }
    }
}

fn discover_removable_explicit(
    explicit: &Path,
    access_mode: AccessMode,
    platform: &dyn StoragePlatform,
) -> StorageMode {
    let verified = match verify_removable_dir_internal(explicit, access_mode, platform) {
        Ok(v) => v,
        Err(e) => {
            return StorageMode::InMemory {
                reason: format!(
                    "explicit path {} rejected by zero-brick guard: {e}",
                    explicit.display()
                ),
            };
        }
    };

    let target_dir = verified.resolution.suffix.iter().fold(
        verified.resolution.canon_ancestor.clone(),
        |mut p, seg| {
            p.push(seg);
            p
        },
    );

    match access_mode {
        AccessMode::ReadOnly => StorageMode::Persistent {
            data_dir: target_dir,
            mount_point: Some(verified.entry.mount_point),
            backing_device: Some(verified.resolved_device),
            fstype: Some(verified.entry.fstype),
            read_only: true,
            expected_st_dev: Some(verified.mount_st_dev),
        },
        AccessMode::QuiesceFast => StorageMode::Persistent {
            data_dir: target_dir,
            mount_point: Some(verified.entry.mount_point),
            backing_device: Some(verified.resolved_device),
            fstype: Some(verified.entry.fstype),
            read_only: verified.entry.read_only,
            expected_st_dev: Some(verified.mount_st_dev),
        },
        AccessMode::ReadWrite => {
            let created = match create_suffix_on_dev(
                &verified.resolution.canon_ancestor,
                &verified.resolution.suffix,
                Some(verified.mount_st_dev),
            ) {
                Ok((p, _)) => p,
                Err(e) => {
                    return StorageMode::InMemory {
                        reason: format!(
                            "removable directory {} could not be prepared: {e}",
                            explicit.display()
                        ),
                    };
                }
            };
            if probe_writable(&created, Some(verified.mount_st_dev)) {
                StorageMode::Persistent {
                    data_dir: created,
                    mount_point: Some(verified.entry.mount_point),
                    backing_device: Some(verified.resolved_device),
                    fstype: Some(verified.entry.fstype),
                    read_only: false,
                    expected_st_dev: Some(verified.mount_st_dev),
                }
            } else {
                StorageMode::InMemory {
                    reason: format!("removable directory {} is not writable", explicit.display()),
                }
            }
        }
    }
}

/// Probe directory writability using a unique filename opened with `O_CREAT | O_EXCL | O_NOFOLLOW`
/// and verified against `expected_st_dev` (never truncates a pre-existing symlink).
fn probe_writable(dir: &Path, expected_st_dev: Option<u64>) -> bool {
    let Ok((_, dir_dev)) = open_dir_nofollow(dir, expected_st_dev) else {
        return false;
    };
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".gl_write_probe.{}.{seq}", std::process::id()));
    let opened = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&probe);
    match opened {
        Ok(file) => {
            let dev_ok = file.metadata().map(|m| m.dev() == dir_dev).unwrap_or(false);
            drop(file);
            let _ = fs::remove_file(&probe);
            dev_ok
        }
        Err(_) => false,
    }
}

// ── Real Linux Implementation ────────────────────────────────────────────────

#[cfg(target_os = "linux")]
fn path_to_cstring(
    path: &Path,
    make_err: fn(String) -> StorageError,
) -> Result<std::ffi::CString, StorageError> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| make_err(format!("NUL byte in path {}", path.display())))
}

#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
pub struct LinuxStoragePlatform;

#[cfg(target_os = "linux")]
impl StoragePlatform for LinuxStoragePlatform {
    fn read_proc_mounts(&self) -> io::Result<String> {
        fs::read_to_string("/proc/mounts")
    }

    fn inspect_sys_block(&self, base_dev: &str) -> SysBlockInfo {
        let rem_path = format!("/sys/block/{base_dev}/removable");
        let removable = fs::read_to_string(&rem_path)
            .ok()
            .and_then(|s| match s.trim() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            });
        // Canonicalize `/sys/block/{base_dev}` so full controller path is resolved cleanly.
        let sysfs_target = fs::canonicalize(format!("/sys/block/{base_dev}"))
            .ok()
            .map(|p| p.to_string_lossy().to_string());
        let device_type = fs::read_to_string(format!("/sys/block/{base_dev}/device/type"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        SysBlockInfo {
            removable,
            sysfs_target,
            device_type,
        }
    }

    fn device_exists(&self, dev_path: &Path) -> bool {
        dev_path.exists()
    }

    fn resolve_device_path(&self, dev_path: &Path) -> PathBuf {
        if dev_path.starts_with("/dev") {
            fs::canonicalize(dev_path).unwrap_or_else(|_| dev_path.to_path_buf())
        } else {
            dev_path.to_path_buf()
        }
    }

    fn verify_mount_boundary(&self, mount_point: &Path) -> Result<(), StorageError> {
        verify_mount_boundary_stat(mount_point).map(|_| ())
    }

    fn mount_removable(
        &mut self,
        dev_path: &Path,
        mount_point: &Path,
        fstype: &str,
    ) -> Result<(), StorageError> {
        mount_removable_linux(dev_path, mount_point, fstype, false)
    }

    fn mount_removable_ro(
        &mut self,
        dev_path: &Path,
        mount_point: &Path,
        fstype: &str,
    ) -> Result<(), StorageError> {
        mount_removable_linux(dev_path, mount_point, fstype, true)
    }

    fn umount(&mut self, mount_point: &Path) -> Result<(), StorageError> {
        let c_mp = path_to_cstring(mount_point, StorageError::MountFailed)?;
        let rc = unsafe { libc::umount2(c_mp.as_ptr(), 0) };
        if rc == 0 {
            Ok(())
        } else {
            let err = io::Error::last_os_error();
            Err(StorageError::MountFailed(format!(
                "umount2({}) failed: {err}",
                mount_point.display()
            )))
        }
    }

    fn sync_filesystem(&mut self, dir: &Path) -> Result<(), StorageError> {
        use std::os::fd::AsRawFd;

        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(dir)
            .map_err(|e| StorageError::SyncFailed(format!("open {}: {e}", dir.display())))?;
        let rc = unsafe { libc::syncfs(f.as_raw_fd()) };
        if rc == 0 {
            Ok(())
        } else {
            let err = io::Error::last_os_error();
            // P2-2: Never fall back to unbounded global `libc::sync()` during a 250 ms ACC-OFF window!
            Err(StorageError::SyncFailed(format!(
                "syncfs({}) failed: {err}",
                dir.display()
            )))
        }
    }

    fn remount_read_only(&mut self, mount_point: &Path) -> Result<(), StorageError> {
        remount_linux(mount_point, true)
    }

    fn remount_read_write(&mut self, mount_point: &Path) -> Result<(), StorageError> {
        remount_linux(mount_point, false)
    }
}

#[cfg(target_os = "linux")]
fn mount_removable_linux(
    dev_path: &Path,
    mount_point: &Path,
    fstype: &str,
    read_only: bool,
) -> Result<(), StorageError> {
    use std::ffi::CString;

    let c_dev = path_to_cstring(dev_path, StorageError::MountFailed)?;
    let c_mp = path_to_cstring(mount_point, StorageError::MountFailed)?;
    let c_fs =
        CString::new(fstype).map_err(|_| StorageError::MountFailed("NUL in fstype".into()))?;
    let c_data = mount_options_for_fstype(fstype)
        .map(|opts| CString::new(opts).expect("static mount options contain no NUL"));
    let data_ptr = c_data
        .as_ref()
        .map_or(std::ptr::null(), |s| s.as_ptr() as *const libc::c_void);

    // Mount `noatime,nosuid,nodev,noexec` + `MS_RDONLY` for RO bursts or `MS_SYNCHRONOUS` for RW bursts.
    let mut flags = libc::MS_NOATIME | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    if read_only {
        flags |= libc::MS_RDONLY;
    } else {
        flags |= libc::MS_SYNCHRONOUS;
    }
    let rc = unsafe {
        libc::mount(
            c_dev.as_ptr(),
            c_mp.as_ptr(),
            c_fs.as_ptr(),
            flags,
            data_ptr,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        let err = io::Error::last_os_error();
        Err(StorageError::MountFailed(format!(
            "mount({}, {}, {fstype}, ro={read_only}) failed: {err}",
            dev_path.display(),
            mount_point.display()
        )))
    }
}

#[cfg(target_os = "linux")]
fn remount_linux(mount_point: &Path, read_only: bool) -> Result<(), StorageError> {
    let c_mp = path_to_cstring(mount_point, StorageError::RemountFailed)?;

    let mut preserved = PreservedMountFlags::default();
    if let Ok(raw_mounts) = fs::read_to_string("/proc/mounts") {
        let mounts = parse_proc_mounts(&raw_mounts);
        if let Some(entry) = find_mount_for_path(&mounts, mount_point)
            && entry.mount_point == mount_point
        {
            preserved = preserved.merge(PreservedMountFlags::from_proc_options(&entry.options));
        }
    }

    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_mp.as_ptr(), &mut st) } == 0 {
        preserved = preserved.merge(PreservedMountFlags::from_statvfs_flags(st.f_flag));
    }

    let mut flags: libc::c_ulong = libc::MS_REMOUNT | preserved.to_linux_flags();
    if read_only {
        flags |= libc::MS_RDONLY;
    } else {
        flags &= !libc::MS_RDONLY;
    }

    let rc = unsafe {
        libc::mount(
            std::ptr::null(),
            c_mp.as_ptr(),
            std::ptr::null(),
            flags,
            std::ptr::null(),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        let err = io::Error::last_os_error();
        Err(StorageError::RemountFailed(format!(
            "remount({}, ro={read_only}, flags={flags:#x}) failed: {err}",
            mount_point.display()
        )))
    }
}

// ── Non-Linux Desktop/Host Stub ──────────────────────────────────────────────

#[cfg(not(target_os = "linux"))]
#[derive(Debug, Default)]
pub struct HostStoragePlatform;

#[cfg(not(target_os = "linux"))]
impl StoragePlatform for HostStoragePlatform {
    fn read_proc_mounts(&self) -> io::Result<String> {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "/proc/mounts unavailable on non-Linux host",
        ))
    }

    fn inspect_sys_block(&self, _base_dev: &str) -> SysBlockInfo {
        SysBlockInfo::default()
    }

    fn device_exists(&self, _dev_path: &Path) -> bool {
        false
    }

    fn verify_mount_boundary(&self, mount_point: &Path) -> Result<(), StorageError> {
        verify_mount_boundary_stat(mount_point).map(|_| ())
    }

    fn mount_removable(
        &mut self,
        _dev_path: &Path,
        _mount_point: &Path,
        _fstype: &str,
    ) -> Result<(), StorageError> {
        Err(StorageError::MountFailed(
            "auto-mounting requires Linux".to_string(),
        ))
    }

    fn mount_removable_ro(
        &mut self,
        _dev_path: &Path,
        _mount_point: &Path,
        _fstype: &str,
    ) -> Result<(), StorageError> {
        Err(StorageError::MountFailed(
            "auto-mounting requires Linux".to_string(),
        ))
    }

    fn umount(&mut self, _mount_point: &Path) -> Result<(), StorageError> {
        Err(StorageError::MountFailed(
            "unmounting requires Linux".to_string(),
        ))
    }

    fn sync_filesystem(&mut self, dir: &Path) -> Result<(), StorageError> {
        crate::integrity::fsync_dir(dir)
            .map_err(|e| StorageError::SyncFailed(format!("fsync {}: {e}", dir.display())))
    }

    fn remount_read_only(&mut self, _mount_point: &Path) -> Result<(), StorageError> {
        // Explicit directory mode on macOS has no mountpoint to remount; safe no-op.
        Ok(())
    }

    fn remount_read_write(&mut self, _mount_point: &Path) -> Result<(), StorageError> {
        Ok(())
    }
}

/// Construct the native `StoragePlatform` for the current OS.
pub fn native_storage_platform() -> Box<dyn StoragePlatform> {
    #[cfg(target_os = "linux")]
    {
        Box::new(LinuxStoragePlatform)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Box::new(HostStoragePlatform)
    }
}

// ── Deterministic Mock for Unit & Integration Tests ──────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageOp {
    MountRemovable {
        dev: PathBuf,
        mount_point: PathBuf,
        fstype: String,
    },
    MountRemovableRo {
        dev: PathBuf,
        mount_point: PathBuf,
        fstype: String,
    },
    Umount(PathBuf),
    SyncFilesystem(PathBuf),
    RemountReadOnly(PathBuf),
    RemountReadWrite(PathBuf),
}

/// Deterministic mock platform for testing zero-brick device guards and ACC-OFF quiesce.
#[derive(Debug, Default)]
pub struct MockStoragePlatform {
    pub proc_mounts: String,
    pub sys_blocks: BTreeMap<String, SysBlockInfo>,
    pub existing_devices: Vec<PathBuf>,
    /// Optional `/dev/...` symlink resolutions for testing canonicalized device classification.
    pub device_symlinks: BTreeMap<PathBuf, PathBuf>,
    /// Mountpoints to treat as unmounted (`st_dev == parent.st_dev`) in `verify_mount_boundary`.
    pub unmounted_mount_points: BTreeSet<PathBuf>,
    pub mount_result: Option<Result<(), StorageError>>,
    pub umount_result: Option<Result<(), StorageError>>,
    pub sync_result: Option<Result<(), StorageError>>,
    pub remount_ro_result: Option<Result<(), StorageError>>,
    pub remount_rw_result: Option<Result<(), StorageError>>,
    /// Optional sequence of results for `remount_read_only` (popped from front; falls back to `remount_ro_result`).
    pub remount_ro_queue: std::collections::VecDeque<Result<(), StorageError>>,
    /// Optional sequence of results for `sync_filesystem` (popped from front; falls back to `sync_result`).
    pub sync_queue: std::collections::VecDeque<Result<(), StorageError>>,
    pub ops: Vec<StorageOp>,
}

impl StoragePlatform for MockStoragePlatform {
    fn read_proc_mounts(&self) -> io::Result<String> {
        Ok(self.proc_mounts.clone())
    }

    fn inspect_sys_block(&self, base_dev: &str) -> SysBlockInfo {
        self.sys_blocks.get(base_dev).cloned().unwrap_or_default()
    }

    fn device_exists(&self, dev_path: &Path) -> bool {
        self.existing_devices.iter().any(|p| p == dev_path)
    }

    fn resolve_device_path(&self, dev_path: &Path) -> PathBuf {
        self.device_symlinks
            .get(dev_path)
            .cloned()
            .unwrap_or_else(|| dev_path.to_path_buf())
    }

    fn verify_mount_boundary(&self, mount_point: &Path) -> Result<(), StorageError> {
        if self.unmounted_mount_points.contains(mount_point) {
            return Err(StorageError::MountFailed(format!(
                "{} is not an active mountpoint",
                mount_point.display()
            )));
        }
        Ok(())
    }

    fn mount_removable(
        &mut self,
        dev_path: &Path,
        mount_point: &Path,
        fstype: &str,
    ) -> Result<(), StorageError> {
        self.ops.push(StorageOp::MountRemovable {
            dev: dev_path.to_path_buf(),
            mount_point: mount_point.to_path_buf(),
            fstype: fstype.to_string(),
        });
        self.mount_result.clone().unwrap_or(Ok(()))
    }

    fn mount_removable_ro(
        &mut self,
        dev_path: &Path,
        mount_point: &Path,
        fstype: &str,
    ) -> Result<(), StorageError> {
        self.ops.push(StorageOp::MountRemovableRo {
            dev: dev_path.to_path_buf(),
            mount_point: mount_point.to_path_buf(),
            fstype: fstype.to_string(),
        });
        self.mount_result.clone().unwrap_or(Ok(()))
    }

    fn umount(&mut self, mount_point: &Path) -> Result<(), StorageError> {
        self.ops.push(StorageOp::Umount(mount_point.to_path_buf()));
        self.umount_result.clone().unwrap_or(Ok(()))
    }

    fn sync_filesystem(&mut self, dir: &Path) -> Result<(), StorageError> {
        self.ops.push(StorageOp::SyncFilesystem(dir.to_path_buf()));
        if let Some(res) = self.sync_queue.pop_front() {
            res
        } else {
            self.sync_result.clone().unwrap_or(Ok(()))
        }
    }

    fn remount_read_only(&mut self, mount_point: &Path) -> Result<(), StorageError> {
        self.ops
            .push(StorageOp::RemountReadOnly(mount_point.to_path_buf()));
        if let Some(res) = self.remount_ro_queue.pop_front() {
            res
        } else {
            self.remount_ro_result.clone().unwrap_or(Ok(()))
        }
    }

    fn remount_read_write(&mut self, mount_point: &Path) -> Result<(), StorageError> {
        self.ops
            .push(StorageOp::RemountReadWrite(mount_point.to_path_buf()));
        self.remount_rw_result.clone().unwrap_or(Ok(()))
    }
}
