// SPDX-License-Identifier: GPL-3.0-or-later
//! On-Demand ACC-OFF-Safe FAT32 Live-USB Persistence (`LiveUsbStore`).
//!
//! Enables a plain 1-partition FAT32 Live USB stick ("Live CD" try-it-out mode, zero
//! repartitioning required) to persist Wi-Fi PSK, BlueZ pairings, CarPlay/HomeKit keys,
//! and user settings across ignition cycles without EVER leaving FAT32 mounted read-write:
//!
//! 1. **Zero-Brick Hardware Guards:**
//!    - Under [`LiveUsbPolicy::HardwareLiveUsbOnly`], ONLY verified removable `/dev/sd*` USB
//!      block devices (`classify_device(..., "vfat", &sys) == SafeRemovable`) containing BOTH
//!      regular non-symlink boot markers (`cmu-boot.toml` AND `mzd-carrier`, or legacy
//!      `greenlight-boot`) are accepted.
//!    - Internal NOR (`ecspi1`), NAND (`gpmi`/`mtd*`/`ubi*`/`ffx*`), eMMC (`usdhc3`/`mmcblk*`/
//!      `boot0`/`boot1`/`rpmb`), and eFuses (`ocotp`) are strictly rejected fail-closed.
//!    - Writes are strictly confined to `<usb>/greenlight-data/` and `<usb>/mzd-vault.bin`;
//!      `zImage`, `boot/`, `mzd-carrier`, `cmu-boot.toml`, and user media files are NEVER touched.
//! 2. **99.99% Unmounted (ACC-OFF `+0.41 s` Power-Cut Safe):**
//!    - Every read or coalesced write burst executes under a shared cross-process kernel
//!      `flock(2)` lock (`/run/mzd-init/usb-fat32.lock`) coordinated across `/init`,
//!      `mzd-persist`, `mzdd`, `settle-boot.sh`, and `drive-diag.sh`.
//!    - Mounts (`ro` for boot restore; `rw,sync,noatime,nosuid,nodev,noexec,fmask=0177,dmask=0077`)
//!      at dedicated mountpoint `/mnt/liveusb`, performs atomic `.tmp -> fsync -> rename` updates,
//!      runs `syncfs`, remounts RO, and unconditionally unmounts via an RAII Drop guard so the
//!      FAT32 dirty bit is cleared after every save.
//! 3. **Pure-Rust `GLV1` Stage-1 RAM Vault Refresh:**
//!    - Keeps `<usb>/mzd-vault.bin` (`<8 KiB` `GLV1` binary format byte-identical to
//!      `mzd-carrier vault-pack`) synchronized on every burst so Stock 3.0.35 stages keys
//!      straight into `0x37ff2000` at `T = 0` on the next ignition cycle.
//!    - Guards against accidental empty-boot clobber while allowing explicit pairing shrink
//!      (`allow_vault_shrink = true`) on **Forget** / **Clear All Pairings** so forgotten iPhones
//!      never resurrect on reboot.

use crate::integrity::{
    DoubleBufferLoad, IntegrityError, ZeroizingBytes, atomic_write_file, atomic_write_file_on_dev,
    b64_decode, crc32, is_non_posix_chmod_error, load_double_buffered_validated, open_dir_nofollow,
    read_regular_bounded, save_double_buffered_on_dev, zeroize_bytes, zeroize_string,
};
use crate::manager::{
    CARPLAY_PAIRINGS_FILENAME, LoadStatus, MAX_PAIRINGS_BYTES, MAX_SETTINGS_BYTES,
    SETTINGS_FILENAME,
};
use crate::schema::{
    CARPLAY_PAIRINGS_SCHEMA_V1, CarPlayPairingRegistry, SETTINGS_SCHEMA_V1, UserSettings,
    generate_wpa2_passphrase, sanitize_timezone, validate_wpa2_passphrase,
};
use crate::shader_archive::{
    GLM1_HEADER_LEN, GLM1_MAX_PAYLOAD_CAP, GLM1_VERSION, ShaderArchiveHeader, ShaderCacheOutcome,
    encode_shader_cache_dir, restore_shader_cache_archive, shader_build_id_hash,
};
use crate::storage::{
    CMUBOOT_MARKER_FILE, DATA_SUBDIR_NAME, DeviceSafety, StorageError, StoragePlatform,
    base_block_device, classify_device,
};
use crate::vault::{
    MAX_VAULT_ENCODED_BYTES, VAULT_SCHEMA_V1, VAULTS_SUBDIR, VaultBinding, VaultError, VaultKind,
    VaultRestoreOutcome, VaultSnapshot, VaultSyncOutcome, clear_vault_on_disk_on_dev,
    restore_vault_from_disk_on_dev, sync_vault_to_disk_on_dev, validate_vault_rel_path,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

/// Runtime file written by `/init` with the verified removable FAT32 Live-USB device (e.g. `/dev/sda1`).
pub const DEFAULT_LIVE_USB_DEV_FILE: &str = "/run/mzd-init/live-usb-dev";

/// Dedicated transient mountpoint for on-demand FAT32 Live-USB persistence bursts.
pub const DEFAULT_LIVE_USB_MOUNT: &str = "/mnt/liveusb";

/// Shared cross-process `flock(2)` file serializing ALL mounts/unmounts of the FAT32 Live-USB.
pub const DEFAULT_USB_FAT32_LOCK_FILE: &str = "/run/mzd-init/usb-fat32.lock";

/// Secondary Live-USB boot marker required alongside `cmu-boot.toml` (fail-closed against user media).
pub const LIVE_USB_BOOT_BIN_MARKER: &str = "mzd-carrier";

/// Legacy secondary Live-USB boot marker accepted read-only for pre-migration media.
pub const LEGACY_LIVE_USB_BOOT_BIN_MARKER: &str = "greenlight-boot";

/// Filename of the pre-packed `<8 KiB` `GLV1` Stage-1 RAM vault cache at the FAT32 root.
pub const LIVE_USB_VAULT_CACHE_FILENAME: &str = "mzd-vault.bin";

/// Legacy Stage-1 RAM vault cache filename accepted read-only for pre-migration media.
pub const LEGACY_LIVE_USB_VAULT_CACHE_FILENAME: &str = "greenlight-vault.bin";

/// Plain-text Wi-Fi PSK mirror inside `<usb>/greenlight-data/`.
pub const LIVE_USB_WIFI_PSK_FILENAME: &str = "wifi_psk";

/// Plain-text POSIX timezone mirror inside `<usb>/greenlight-data/`.
pub const LIVE_USB_TIMEZONE_FILENAME: &str = "timezone";

/// Plain-text most-recently-paired iPhone Bluetooth MAC mirror inside `<usb>/greenlight-data/`.
pub const LIVE_USB_LAST_BT_MAC_FILENAME: &str = "last_paired_iphone_mac";

/// Bounded `GLM1` Mesa 24.0.9 `etnaviv` warm shader cache archive inside `<usb>/greenlight-data/`.
pub const LIVE_USB_SHADER_CACHE_FILENAME: &str = "mesa-shader-cache.glm1";

/// Maximum permitted on-disk size of `<usb>/greenlight-data/mesa-shader-cache.glm1` (`512 KiB + 32 B`).
pub const LIVE_USB_SHADER_CACHE_MAX_FILE_BYTES: u64 =
    (GLM1_HEADER_LEN + GLM1_MAX_PAYLOAD_CAP) as u64;

/// Default lock acquisition timeout for normal runtime/boot operations.
pub const DEFAULT_USB_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounded lock acquisition timeout during Mazda Gen-1's `0.41 s` ACC-OFF power-cut window.
pub const ACC_OFF_USB_LOCK_TIMEOUT: Duration = Duration::from_millis(180);

/// Wire format constants matching `boot/crates/mzd-carrier/src/vault.rs` (`GLV1`, 8 KiB max).
pub const GLV1_MAGIC: [u8; 4] = *b"GLV1";
pub const GLV1_VERSION: u16 = 1;
pub const GLV1_HEADER_LEN: usize = 16;
pub const GLV1_MAX_HANDOFF_BYTES: usize = 8 * 1024;
pub const GLV1_MAX_PAYLOAD_BYTES: usize = GLV1_MAX_HANDOFF_BYTES - GLV1_HEADER_LEN;
pub const GLV1_MAX_ENTRIES: usize = 128;
pub const GLV1_MAX_PATH_LEN: usize = 192;

const GLV1_KIND_WIFI_PSK: u8 = 1;
const GLV1_KIND_BLUEZ_FILE: u8 = 2;
const GLV1_KIND_CARPLAY_FILE: u8 = 3;
const GLV1_KIND_TIMEZONE: u8 = 4;
const GLV1_KIND_LAST_BT_MAC: u8 = 5;

/// Policy governing how [`LiveUsbStore`] accesses the FAT32 Live-USB root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveUsbPolicy {
    /// Production CMU mode: strictly validates removable `/dev/sd*` via `StoragePlatform`
    /// (`SafeRemovable`), mounts transient RO/RW at `mount_point`, verifies mount boundary and
    /// Live-USB markers (`cmu-boot.toml` + `mzd-carrier`), and unconditionally unmounts.
    HardwareLiveUsbOnly,
    /// Unit / integration test mode: operates directly on an explicitly supplied mock FAT32 root
    /// directory while STILL acquiring `UsbFat32Lock`, verifying Live-USB markers (`cmu-boot.toml`
    /// + `mzd-carrier`), and preserving all zero-clobber & atomic write invariants!
    ExplicitRootDir,
}

/// Errors produced by [`LiveUsbStore`] and [`UsbFat32Lock`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveUsbError {
    ForbiddenDevice(String),
    MissingBootMarkers(String),
    LockTimeout { path: PathBuf, timeout_ms: u64 },
    SymlinkRejected(PathBuf),
    Storage(StorageError),
    Integrity(IntegrityError),
    Vault(VaultError),
    Validation(String),
    Io { path: PathBuf, source: String },
}

impl fmt::Display for LiveUsbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForbiddenDevice(s) => write!(f, "forbidden/non-removable live-USB device: {s}"),
            Self::MissingBootMarkers(s) => write!(f, "live-USB boot markers missing/invalid: {s}"),
            Self::LockTimeout { path, timeout_ms } => write!(
                f,
                "timed out after {timeout_ms} ms waiting for shared FAT32 lock {}",
                path.display()
            ),
            Self::SymlinkRejected(p) => write!(f, "symlink rejected at {}", p.display()),
            Self::Storage(e) => write!(f, "{e}"),
            Self::Integrity(e) => write!(f, "{e}"),
            Self::Vault(e) => write!(f, "{e}"),
            Self::Validation(s) => write!(f, "validation error: {s}"),
            Self::Io { path, source } => write!(f, "I/O error at {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for LiveUsbError {}

impl From<StorageError> for LiveUsbError {
    fn from(e: StorageError) -> Self {
        Self::Storage(e)
    }
}

impl From<IntegrityError> for LiveUsbError {
    fn from(e: IntegrityError) -> Self {
        Self::Integrity(e)
    }
}

impl From<VaultError> for LiveUsbError {
    fn from(e: VaultError) -> Self {
        Self::Vault(e)
    }
}

// ── Shared Cross-Process Kernel `flock(2)` Lock ──────────────────────────────

/// Exclusive cross-process kernel `flock(2)` guard on `/run/mzd-init/usb-fat32.lock`.
///
/// Released automatically by the kernel on `Drop` or process crash (`SIGKILL`).
pub struct UsbFat32Lock {
    _file: File,
}

impl UsbFat32Lock {
    /// Acquire an exclusive advisory `flock(2)` lock on `lock_path` within `timeout`.
    /// Rejects symlinks and non-regular files at `lock_path`.
    pub fn acquire(lock_path: &Path, timeout: Duration) -> Result<Self, LiveUsbError> {
        if lock_path.as_os_str().is_empty() {
            return Err(LiveUsbError::Validation("empty lock file path".to_string()));
        }
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            if let Ok(meta) = fs::symlink_metadata(parent) {
                if meta.file_type().is_symlink() {
                    return Err(LiveUsbError::SymlinkRejected(parent.to_path_buf()));
                }
            } else {
                fs::create_dir_all(parent).map_err(|e| LiveUsbError::Io {
                    path: parent.to_path_buf(),
                    source: e.to_string(),
                })?;
            }
        }

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(lock_path)
            .map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    LiveUsbError::SymlinkRejected(lock_path.to_path_buf())
                } else {
                    LiveUsbError::Io {
                        path: lock_path.to_path_buf(),
                        source: e.to_string(),
                    }
                }
            })?;
        let meta = file.metadata().map_err(|e| LiveUsbError::Io {
            path: lock_path.to_path_buf(),
            source: e.to_string(),
        })?;
        if !meta.file_type().is_file() {
            return Err(LiveUsbError::Validation(format!(
                "lock path {} is not a regular file",
                lock_path.display()
            )));
        }

        let fd = file.as_raw_fd();
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: `fd` is a valid open file descriptor owned by `file`.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Self { _file: file });
            }
            let err = io::Error::last_os_error();
            #[allow(unreachable_patterns)]
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EWOULDBLOCK) | Some(libc::EAGAIN) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(LiveUsbError::LockTimeout {
                            path: lock_path.to_path_buf(),
                            timeout_ms: timeout.as_millis() as u64,
                        });
                    }
                    let rem = deadline.saturating_duration_since(now);
                    thread::sleep(rem.min(Duration::from_millis(15)));
                }
                _ => {
                    return Err(LiveUsbError::Io {
                        path: lock_path.to_path_buf(),
                        source: format!("flock(LOCK_EX) failed: {err}"),
                    });
                }
            }
        }
    }
}

// ── Device Path Validation ───────────────────────────────────────────────────

/// Strictly validate that `dev_path` names a removable SCSI/USB disk or partition
/// (`/dev/sd[a-z]` or `/dev/sd[a-z][0-9]+`).
///
/// Unconditionally rejects internal flash/eMMC/MTD/UBI/FlashFX/NVMe/loop/RAM devices,
/// relative paths, traversal segments, and unexpected characters.
pub fn validate_live_usb_device_path(dev_path: &Path) -> Result<String, LiveUsbError> {
    let raw = dev_path.to_str().ok_or_else(|| {
        LiveUsbError::ForbiddenDevice("non-UTF-8 device path rejected".to_string())
    })?;
    let mut comps = dev_path.components();
    match (comps.next(), comps.next(), comps.next(), comps.next()) {
        (
            Some(Component::RootDir),
            Some(Component::Normal(dev_dir)),
            Some(Component::Normal(leaf)),
            None,
        ) if dev_dir == "dev" => {
            let name = leaf.to_str().ok_or_else(|| {
                LiveUsbError::ForbiddenDevice(format!("non-UTF-8 device leaf `{raw}`"))
            })?;
            let bytes = name.as_bytes();
            let valid_sd = bytes.len() >= 3
                && bytes.len() <= 8
                && bytes[0] == b's'
                && bytes[1] == b'd'
                && bytes[2].is_ascii_lowercase()
                && bytes[3..].iter().all(|b| b.is_ascii_digit());
            if !valid_sd {
                return Err(LiveUsbError::ForbiddenDevice(format!(
                    "device `{raw}` is not a removable /dev/sd* USB block device"
                )));
            }
            Ok(raw.to_string())
        }
        _ => Err(LiveUsbError::ForbiddenDevice(format!(
            "device `{raw}` must be a direct canonical /dev/sd* node"
        ))),
    }
}

/// Safely read and validate the removable FAT32 Live-USB device path published by `/init`
/// in `/run/mzd-init/live-usb-dev` (rejects symlinks, FIFOs, oversized files, and internal flash).
pub fn read_live_usb_device_file(dev_file: &Path) -> Result<Option<PathBuf>, LiveUsbError> {
    let Some(raw) = read_regular_bounded(dev_file, 128)? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&raw).map_err(|_| {
        LiveUsbError::Validation(format!(
            "non-UTF-8 content in live-USB device file {}",
            dev_file.display()
        ))
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(trimmed);
    let _ = validate_live_usb_device_path(&path)?;
    Ok(Some(path))
}

// ── Live-USB Mount Guard & Marker Verification ───────────────────────────────

struct LiveUsbMountGuard<'a> {
    platform: &'a mut dyn StoragePlatform,
    mount_point: PathBuf,
    read_write: bool,
    synced: bool,
    mounted: bool,
    _lock: UsbFat32Lock,
}

impl<'a> LiveUsbMountGuard<'a> {
    fn sync_now(&mut self) -> Result<(), StorageError> {
        if self.read_write && self.mounted {
            self.platform.sync_filesystem(&self.mount_point)?;
            self.synced = true;
        }
        Ok(())
    }
}

impl Drop for LiveUsbMountGuard<'_> {
    fn drop(&mut self) {
        if !self.mounted {
            return;
        }
        if self.read_write {
            if !self.synced {
                let _ = self.platform.sync_filesystem(&self.mount_point);
            }
            let _ = self.platform.remount_read_only(&self.mount_point);
        }
        if self.platform.umount(&self.mount_point).is_err() {
            thread::sleep(Duration::from_millis(20));
            let _ = self.platform.umount(&self.mount_point);
        }
        self.mounted = false;
    }
}

fn verify_single_regular_marker(
    root_dir: &Path,
    marker: &str,
    expected_st_dev: u64,
) -> Result<(), LiveUsbError> {
    let p = root_dir.join(marker);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&p)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                LiveUsbError::SymlinkRejected(p.clone())
            } else {
                LiveUsbError::MissingBootMarkers(format!(
                    "required marker {} unavailable: {e}",
                    p.display()
                ))
            }
        })?;
    let meta = file.metadata().map_err(|e| LiveUsbError::Io {
        path: p.clone(),
        source: e.to_string(),
    })?;
    if !meta.file_type().is_file() {
        return Err(LiveUsbError::MissingBootMarkers(format!(
            "marker {} is not a regular file",
            p.display()
        )));
    }
    if meta.dev() != expected_st_dev {
        return Err(LiveUsbError::MissingBootMarkers(format!(
            "marker {} crossed mount boundary (expected st_dev={expected_st_dev}, got {})",
            p.display(),
            meta.dev()
        )));
    }
    Ok(())
}

/// Verify that `root_dir` contains BOTH regular non-symlink Live-USB boot markers
/// (`cmu-boot.toml` AND `mzd-carrier`, with read fallback to legacy `greenlight-boot`)
/// residing on `expected_st_dev`.
pub fn verify_live_usb_markers(root_dir: &Path, expected_st_dev: u64) -> Result<(), LiveUsbError> {
    verify_single_regular_marker(root_dir, CMUBOOT_MARKER_FILE, expected_st_dev)?;
    match verify_single_regular_marker(root_dir, LIVE_USB_BOOT_BIN_MARKER, expected_st_dev) {
        Ok(()) => Ok(()),
        Err(LiveUsbError::SymlinkRejected(p)) => Err(LiveUsbError::SymlinkRejected(p)),
        Err(primary_err) => {
            match verify_single_regular_marker(
                root_dir,
                LEGACY_LIVE_USB_BOOT_BIN_MARKER,
                expected_st_dev,
            ) {
                Ok(()) => Ok(()),
                Err(LiveUsbError::SymlinkRejected(p)) => Err(LiveUsbError::SymlinkRejected(p)),
                Err(_) => Err(primary_err),
            }
        }
    }
}

fn resolve_existing_vault_cache_path(root: &Path) -> Option<PathBuf> {
    for name in [
        LIVE_USB_VAULT_CACHE_FILENAME,
        LEGACY_LIVE_USB_VAULT_CACHE_FILENAME,
    ] {
        let p = root.join(name);
        if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) {
            return Some(p);
        }
    }
    None
}

fn ensure_mount_point_dir(mount_point: &Path) -> Result<(), LiveUsbError> {
    match fs::symlink_metadata(mount_point) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(LiveUsbError::SymlinkRejected(mount_point.to_path_buf()));
            }
            if !meta.file_type().is_dir() {
                return Err(LiveUsbError::Validation(format!(
                    "mount point {} is not a directory",
                    mount_point.display()
                )));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(mount_point).map_err(|e| LiveUsbError::Io {
                path: mount_point.to_path_buf(),
                source: e.to_string(),
            })?;
        }
        Err(e) => {
            return Err(LiveUsbError::Io {
                path: mount_point.to_path_buf(),
                source: e.to_string(),
            });
        }
    }
    let _ = open_dir_nofollow(mount_point, None)?;
    Ok(())
}

fn ensure_data_subdir(root_dir: &Path, root_st_dev: u64) -> Result<PathBuf, LiveUsbError> {
    let data_dir = root_dir.join(DATA_SUBDIR_NAME);
    match fs::symlink_metadata(&data_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(LiveUsbError::SymlinkRejected(data_dir));
            }
            if !meta.file_type().is_dir() {
                return Err(LiveUsbError::Validation(format!(
                    "{} exists and is not a directory",
                    data_dir.display()
                )));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .mode(0o700)
                .create(&data_dir)
                .map_err(|e| LiveUsbError::Io {
                    path: data_dir.clone(),
                    source: e.to_string(),
                })?;
        }
        Err(e) => {
            return Err(LiveUsbError::Io {
                path: data_dir,
                source: e.to_string(),
            });
        }
    }
    let (dir_fd, _) = open_dir_nofollow(&data_dir, Some(root_st_dev))?;
    if let Err(e) = dir_fd.set_permissions(fs::Permissions::from_mode(0o700))
        && !is_non_posix_chmod_error(&e)
    {
        return Err(LiveUsbError::Io {
            path: data_dir,
            source: format!("fchmod(0700) failed: {e}"),
        });
    }
    Ok(data_dir)
}

// ── Pure-Rust `GLV1` Binary Codec (Byte-Identical to `mzd_carrier::vault`) ──

/// Outcome of refreshing `<usb>/mzd-vault.bin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveUsbVaultCacheOutcome {
    Written { bytes: usize, entries: usize },
    Unchanged { bytes: usize, entries: usize },
    Removed,
    SkippedEmpty,
    RefusedClobber,
}

#[derive(Clone)]
struct Glv1Entry {
    kind: u8,
    mode: u16,
    rel_path: String,
    data: Vec<u8>,
}

impl Drop for Glv1Entry {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.data);
    }
}

struct Glv1Decoded {
    entries: Vec<Glv1Entry>,
}

impl Glv1Decoded {
    fn pairing_file_counts(&self) -> (usize, usize) {
        let bz = self
            .entries
            .iter()
            .filter(|e| e.kind == GLV1_KIND_BLUEZ_FILE)
            .count();
        let cp = self
            .entries
            .iter()
            .filter(|e| e.kind == GLV1_KIND_CARPLAY_FILE)
            .count();
        (bz, cp)
    }

    fn has_wifi_psk(&self) -> bool {
        self.entries.iter().any(|e| e.kind == GLV1_KIND_WIFI_PSK)
    }
}

fn encode_glv1_entries(entries: &[Glv1Entry]) -> Result<ZeroizingBytes, LiveUsbError> {
    if entries.len() > GLV1_MAX_ENTRIES {
        return Err(LiveUsbError::Validation(format!(
            "GLV1 entry count {} exceeds max {GLV1_MAX_ENTRIES}",
            entries.len()
        )));
    }
    let mut payload = ZeroizingBytes::with_capacity(256);
    for entry in entries {
        let path_bytes = entry.rel_path.as_bytes();
        if path_bytes.len() > GLV1_MAX_PATH_LEN {
            return Err(LiveUsbError::Validation(format!(
                "GLV1 entry path len {} exceeds {GLV1_MAX_PATH_LEN}",
                path_bytes.len()
            )));
        }
        let path_len = u16::try_from(path_bytes.len())
            .map_err(|_| LiveUsbError::Validation("GLV1 path_len overflow".to_string()))?;
        let data_len = u16::try_from(entry.data.len())
            .map_err(|_| LiveUsbError::Validation("GLV1 data_len overflow".to_string()))?;
        let needed = payload
            .len()
            .saturating_add(8)
            .saturating_add(path_bytes.len())
            .saturating_add(entry.data.len());
        if needed > GLV1_MAX_PAYLOAD_BYTES {
            return Err(LiveUsbError::Validation(format!(
                "GLV1 payload {} exceeds max {GLV1_MAX_PAYLOAD_BYTES}",
                needed
            )));
        }
        let p = payload.as_mut_vec();
        p.push(entry.kind);
        p.push(0u8); // reserved flags
        p.extend_from_slice(&(entry.mode & 0o777).to_le_bytes());
        p.extend_from_slice(&path_len.to_le_bytes());
        p.extend_from_slice(&data_len.to_le_bytes());
        p.extend_from_slice(path_bytes);
        p.extend_from_slice(&entry.data);
    }

    let mut crc_input = ZeroizingBytes::with_capacity(12 + payload.len());
    {
        let ci = crc_input.as_mut_vec();
        ci.extend_from_slice(&GLV1_MAGIC);
        ci.extend_from_slice(&GLV1_VERSION.to_le_bytes());
        ci.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        ci.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        ci.extend_from_slice(&payload);
    }
    let checksum = crc32(&crc_input);

    let mut out = ZeroizingBytes::with_capacity(GLV1_HEADER_LEN + payload.len());
    {
        let o = out.as_mut_vec();
        o.extend_from_slice(&crc_input[..12]);
        o.extend_from_slice(&checksum.to_le_bytes());
        o.extend_from_slice(&payload);
    }
    Ok(out)
}

fn decode_glv1_bytes(raw: &[u8]) -> Result<Glv1Decoded, LiveUsbError> {
    if raw.len() < GLV1_HEADER_LEN || raw.len() > GLV1_MAX_HANDOFF_BYTES {
        return Err(LiveUsbError::Validation(format!(
            "invalid GLV1 length {}",
            raw.len()
        )));
    }
    if raw[0..4] != GLV1_MAGIC {
        return Err(LiveUsbError::Validation("bad GLV1 magic".to_string()));
    }
    let version = u16::from_le_bytes(raw[4..6].try_into().unwrap());
    if version != GLV1_VERSION {
        return Err(LiveUsbError::Validation(format!(
            "unsupported GLV1 version {version}"
        )));
    }
    let entry_count = u16::from_le_bytes(raw[6..8].try_into().unwrap()) as usize;
    if entry_count > GLV1_MAX_ENTRIES {
        return Err(LiveUsbError::Validation(format!(
            "GLV1 entry_count {entry_count} exceeds max {GLV1_MAX_ENTRIES}"
        )));
    }
    let payload_len = u32::from_le_bytes(raw[8..12].try_into().unwrap()) as usize;
    if payload_len > GLV1_MAX_PAYLOAD_BYTES || raw.len() < GLV1_HEADER_LEN + payload_len {
        return Err(LiveUsbError::Validation(format!(
            "truncated/oversized GLV1 payload_len={payload_len}"
        )));
    }
    let expected_crc = u32::from_le_bytes(raw[12..16].try_into().unwrap());
    let payload = &raw[GLV1_HEADER_LEN..GLV1_HEADER_LEN + payload_len];
    let mut crc_input = ZeroizingBytes::with_capacity(12 + payload.len());
    crc_input.as_mut_vec().extend_from_slice(&raw[..12]);
    crc_input.as_mut_vec().extend_from_slice(payload);
    let actual_crc = crc32(&crc_input);
    if actual_crc != expected_crc {
        return Err(LiveUsbError::Validation(format!(
            "GLV1 CRC mismatch: expected {expected_crc:08x}, got {actual_crc:08x}"
        )));
    }

    let mut entries = Vec::with_capacity(entry_count);
    let mut pos = 0usize;
    for _ in 0..entry_count {
        if pos + 8 > payload.len() {
            return Err(LiveUsbError::Validation(
                "truncated GLV1 entry header".to_string(),
            ));
        }
        let kind = payload[pos];
        let flags = payload[pos + 1];
        if flags != 0 {
            return Err(LiveUsbError::Validation(format!(
                "unsupported GLV1 flags 0x{flags:02x}"
            )));
        }
        let mode = u16::from_le_bytes(payload[pos + 2..pos + 4].try_into().unwrap()) & 0o777;
        let path_len = u16::from_le_bytes(payload[pos + 4..pos + 6].try_into().unwrap()) as usize;
        let data_len = u16::from_le_bytes(payload[pos + 6..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        if pos + path_len + data_len > payload.len() {
            return Err(LiveUsbError::Validation(
                "truncated GLV1 entry body".to_string(),
            ));
        }
        let rel_path = std::str::from_utf8(&payload[pos..pos + path_len])
            .map_err(|_| LiveUsbError::Validation("non-UTF-8 GLV1 rel_path".to_string()))?
            .to_string();
        pos += path_len;
        let data = payload[pos..pos + data_len].to_vec();
        pos += data_len;
        match kind {
            GLV1_KIND_WIFI_PSK | GLV1_KIND_TIMEZONE | GLV1_KIND_LAST_BT_MAC => {
                if !rel_path.is_empty() {
                    return Err(LiveUsbError::Validation(
                        "scalar GLV1 entry must have empty rel_path".to_string(),
                    ));
                }
            }
            GLV1_KIND_BLUEZ_FILE | GLV1_KIND_CARPLAY_FILE => {
                validate_vault_rel_path(&rel_path)?;
            }
            other => {
                return Err(LiveUsbError::Validation(format!(
                    "unknown GLV1 entry kind {other}"
                )));
            }
        }
        entries.push(Glv1Entry {
            kind,
            mode,
            rel_path,
            data,
        });
    }
    if pos != payload.len() {
        return Err(LiveUsbError::Validation(
            "trailing bytes inside GLV1 payload".to_string(),
        ));
    }
    Ok(Glv1Decoded { entries })
}

fn validate_and_normalize_bt_mac(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 17 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if idx % 3 == 2 {
            if b != b':' {
                return None;
            }
        } else if !b.is_ascii_hexdigit() {
            return None;
        }
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper == "00:00:00:00:00:00" || upper == "FF:FF:FF:FF:FF:FF" {
        return None;
    }
    Some(upper)
}

fn validate_posix_tz_for_vault(raw: &str) -> Option<String> {
    let tz = sanitize_timezone(raw);
    if tz.is_empty()
        || tz.len() > 64
        || tz.starts_with('/')
        || tz.starts_with('-')
        || tz.contains("..")
        || !tz.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b',' | b'.' | b':' | b'/' | b'-')
        })
    {
        return None;
    }
    Some(tz)
}

fn most_recent_bt_mac(pairings: &CarPlayPairingRegistry) -> Option<String> {
    pairings
        .controllers
        .iter()
        .filter_map(|c| {
            c.bt_mac
                .as_deref()
                .and_then(validate_and_normalize_bt_mac)
                .map(|m| (c.last_seen_epoch_s, m))
        })
        .max_by(|(ts_a, mac_a), (ts_b, mac_b)| ts_a.cmp(ts_b).then_with(|| mac_a.cmp(mac_b)))
        .map(|(_, mac)| mac)
}

fn read_small_plain_text(path: &Path, max_bytes: u64) -> Option<String> {
    let raw = read_regular_bounded(path, max_bytes).ok()??;
    let mut z = ZeroizingBytes::from_vec(raw);
    let s = std::str::from_utf8(&z).ok()?.trim().to_string();
    zeroize_bytes(&mut z);
    if s.is_empty() { None } else { Some(s) }
}

fn load_vault_files_map(vaults_dir: &Path, kind: &VaultKind) -> BTreeMap<String, (u16, Vec<u8>)> {
    let mut out = BTreeMap::new();
    let Ok(
        DoubleBufferLoad::Primary { value, .. }
        | DoubleBufferLoad::RecoveredFromBackup { value, .. },
    ) = load_double_buffered_validated::<VaultSnapshot, _>(
        vaults_dir,
        &kind.filename(),
        VAULT_SCHEMA_V1,
        MAX_VAULT_ENCODED_BYTES,
        |_| Ok(()),
    )
    else {
        return out;
    };
    for entry in &value.files {
        if validate_vault_rel_path(&entry.rel_path).is_err() {
            continue;
        }
        if let Ok(raw) = b64_decode(&entry.data_b64)
            && raw.len() as u64 == entry.size_bytes
            && crc32(&raw) == entry.crc32
        {
            out.insert(entry.rel_path.clone(), ((entry.mode as u16) & 0o777, raw));
        }
    }
    out
}

fn refresh_glv1_vault_cache_on_dev(
    root_dir: &Path,
    data_dir: &Path,
    root_st_dev: u64,
    allow_shrink: bool,
) -> Result<LiveUsbVaultCacheOutcome, LiveUsbError> {
    let mut wifi_psk: Option<String> =
        read_small_plain_text(&data_dir.join(LIVE_USB_WIFI_PSK_FILENAME), 128)
            .filter(|p| validate_wpa2_passphrase(p).is_ok());

    let mut timezone: Option<String> =
        read_small_plain_text(&data_dir.join(LIVE_USB_TIMEZONE_FILENAME), 128)
            .and_then(|t| validate_posix_tz_for_vault(&t));

    let mut last_bt_mac: Option<String> =
        read_small_plain_text(&data_dir.join(LIVE_USB_LAST_BT_MAC_FILENAME), 64)
            .and_then(|m| validate_and_normalize_bt_mac(&m));

    if let Ok(
        DoubleBufferLoad::Primary { value, .. }
        | DoubleBufferLoad::RecoveredFromBackup { value, .. },
    ) = load_double_buffered_validated::<UserSettings, _>(
        data_dir,
        SETTINGS_FILENAME,
        SETTINGS_SCHEMA_V1,
        MAX_SETTINGS_BYTES,
        |_| Ok(()),
    ) && let Some(tz) = validate_posix_tz_for_vault(&value.display.timezone)
    {
        timezone = Some(tz);
    }

    if let Ok(
        DoubleBufferLoad::Primary { mut value, .. }
        | DoubleBufferLoad::RecoveredFromBackup { mut value, .. },
    ) = load_double_buffered_validated::<CarPlayPairingRegistry, _>(
        data_dir,
        CARPLAY_PAIRINGS_FILENAME,
        CARPLAY_PAIRINGS_SCHEMA_V1,
        MAX_PAIRINGS_BYTES,
        |r| r.validate(),
    ) {
        value.normalize();
        if let Some(ref psk) = value.wifi_wpa2_passphrase
            && validate_wpa2_passphrase(psk).is_ok()
        {
            wifi_psk = Some(psk.clone());
        }
        if value.controllers.is_empty() {
            last_bt_mac = None;
        } else if last_bt_mac.is_none() {
            last_bt_mac = most_recent_bt_mac(&value);
        }
    }

    let vaults_dir = data_dir.join(VAULTS_SUBDIR);
    let carplay_files = if vaults_dir.is_dir()
        && !fs::symlink_metadata(&vaults_dir).is_ok_and(|m| m.file_type().is_symlink())
    {
        load_vault_files_map(&vaults_dir, &VaultKind::CarPlayHomeKit)
    } else {
        BTreeMap::new()
    };
    let bluez_files = if vaults_dir.is_dir()
        && !fs::symlink_metadata(&vaults_dir).is_ok_and(|m| m.file_type().is_symlink())
    {
        load_vault_files_map(&vaults_dir, &VaultKind::Bluez)
    } else {
        BTreeMap::new()
    };

    let mut base_entries: Vec<Glv1Entry> = Vec::new();
    if let Some(mut psk) = wifi_psk {
        base_entries.push(Glv1Entry {
            kind: GLV1_KIND_WIFI_PSK,
            mode: 0o600,
            rel_path: String::new(),
            data: psk.as_bytes().to_vec(),
        });
        zeroize_string(&mut psk);
    }
    if let Some(tz) = timezone {
        base_entries.push(Glv1Entry {
            kind: GLV1_KIND_TIMEZONE,
            mode: 0o644,
            rel_path: String::new(),
            data: tz.into_bytes(),
        });
    }
    if let Some(mac) = last_bt_mac {
        base_entries.push(Glv1Entry {
            kind: GLV1_KIND_LAST_BT_MAC,
            mode: 0o644,
            rel_path: String::new(),
            data: mac.into_bytes(),
        });
    }
    let mut full_entries = base_entries.clone();
    for (rel_path, (mode, data)) in &carplay_files {
        full_entries.push(Glv1Entry {
            kind: GLV1_KIND_CARPLAY_FILE,
            mode: *mode,
            rel_path: rel_path.clone(),
            data: data.clone(),
        });
    }
    let mut with_carplay_only = full_entries.clone();
    for (rel_path, (mode, data)) in &bluez_files {
        full_entries.push(Glv1Entry {
            kind: GLV1_KIND_BLUEZ_FILE,
            mode: *mode,
            rel_path: rel_path.clone(),
            data: data.clone(),
        });
    }

    let dest_path = root_dir.join(LIVE_USB_VAULT_CACHE_FILENAME);
    let legacy_dest_path = root_dir.join(LEGACY_LIVE_USB_VAULT_CACHE_FILENAME);
    if let Ok(meta) = fs::symlink_metadata(&dest_path)
        && meta.file_type().is_symlink()
    {
        return Err(LiveUsbError::SymlinkRejected(dest_path));
    }

    if full_entries.is_empty() {
        if allow_shrink {
            let mut removed = false;
            if dest_path.exists() {
                let _ = fs::remove_file(&dest_path);
                removed = true;
            }
            if fs::symlink_metadata(&legacy_dest_path).is_ok_and(|m| m.file_type().is_file()) {
                let _ = fs::remove_file(&legacy_dest_path);
                removed = true;
            }
            if removed {
                return Ok(LiveUsbVaultCacheOutcome::Removed);
            }
            return Ok(LiveUsbVaultCacheOutcome::SkippedEmpty);
        }
        return Ok(LiveUsbVaultCacheOutcome::SkippedEmpty);
    }

    // Fit within strict 8 KiB Stage-1 RAM vault handoff cap; degrade gracefully to
    // metadata+CarPlay or metadata-only if >8 KiB (full .vault files remain on greenlight-data/).
    let (chosen_entries, encoded) = match encode_glv1_entries(&full_entries) {
        Ok(enc) => (full_entries, enc),
        Err(_) => match encode_glv1_entries(&with_carplay_only) {
            Ok(enc) => {
                // Keep with_carplay_only intact for counts
                let moved = std::mem::take(&mut with_carplay_only);
                (moved, enc)
            }
            Err(_) => {
                let enc = encode_glv1_entries(&base_entries)?;
                (base_entries, enc)
            }
        },
    };

    let new_bz = chosen_entries
        .iter()
        .filter(|e| e.kind == GLV1_KIND_BLUEZ_FILE)
        .count();
    let new_cp = chosen_entries
        .iter()
        .filter(|e| e.kind == GLV1_KIND_CARPLAY_FILE)
        .count();
    let new_has_psk = chosen_entries.iter().any(|e| e.kind == GLV1_KIND_WIFI_PSK);

    if let Ok(Some(existing_vec)) = read_regular_bounded(&dest_path, GLV1_MAX_HANDOFF_BYTES as u64)
    {
        let existing = ZeroizingBytes::from_vec(existing_vec);
        if existing.as_ref() == encoded.as_ref() {
            return Ok(LiveUsbVaultCacheOutcome::Unchanged {
                bytes: encoded.len(),
                entries: chosen_entries.len(),
            });
        }
        if !allow_shrink && let Ok(prev) = decode_glv1_bytes(&existing) {
            let (prev_bz, prev_cp) = prev.pairing_file_counts();
            let drops_pairings = (prev_bz > 0 || prev_cp > 0) && new_bz == 0 && new_cp == 0;
            let drops_psk_to_unpaired =
                prev.has_wifi_psk() && !new_has_psk && new_bz == 0 && new_cp == 0;
            if drops_pairings || drops_psk_to_unpaired {
                return Ok(LiveUsbVaultCacheOutcome::RefusedClobber);
            }
        }
    } else if !allow_shrink
        && let Ok(Some(legacy_vec)) =
            read_regular_bounded(&legacy_dest_path, GLV1_MAX_HANDOFF_BYTES as u64)
    {
        let existing = ZeroizingBytes::from_vec(legacy_vec);
        if let Ok(prev) = decode_glv1_bytes(&existing) {
            let (prev_bz, prev_cp) = prev.pairing_file_counts();
            let drops_pairings = (prev_bz > 0 || prev_cp > 0) && new_bz == 0 && new_cp == 0;
            let drops_psk_to_unpaired =
                prev.has_wifi_psk() && !new_has_psk && new_bz == 0 && new_cp == 0;
            if drops_pairings || drops_psk_to_unpaired {
                return Ok(LiveUsbVaultCacheOutcome::RefusedClobber);
            }
        }
    }

    atomic_write_file_on_dev(
        root_dir,
        LIVE_USB_VAULT_CACHE_FILENAME,
        &encoded,
        0o600,
        Some(root_st_dev),
    )?;
    Ok(LiveUsbVaultCacheOutcome::Written {
        bytes: encoded.len(),
        entries: chosen_entries.len(),
    })
}

// ── Public Request / Summary Types ───────────────────────────────────────────

/// State loaded from a read-only burst of `<usb>/greenlight-data/`.
#[derive(Debug, Clone)]
pub struct LiveUsbLoadedState {
    pub settings: UserSettings,
    pub settings_gen: u64,
    pub settings_status: LoadStatus,
    pub pairings: CarPlayPairingRegistry,
    pub pairings_gen: u64,
    pub pairings_status: LoadStatus,
    pub wifi_psk: Option<String>,
    pub timezone: Option<String>,
    pub last_bt_mac: Option<String>,
    pub has_vault_cache: bool,
}

/// Summary returned by [`LiveUsbStore::restore_runtime_ro`].
#[derive(Debug, Clone)]
pub struct LiveUsbRestoreSummary {
    pub vault_outcomes: Vec<VaultRestoreOutcome>,
    pub wifi_psk_restored: bool,
    pub timezone_restored: Option<String>,
    pub last_bt_mac_restored: Option<String>,
    pub used_vault_cache_fallback: bool,
    pub shader_cache: ShaderCacheOutcome,
}

/// Coalesced set of mutations executed in a SINGLE on-demand FAT32 mount -> write -> syncfs -> umount burst.
#[derive(Debug, Clone)]
pub struct LiveUsbBurstRequest {
    pub settings: Option<(UserSettings, u64)>,
    pub pairings: Option<(CarPlayPairingRegistry, u64)>,
    pub ensure_wifi_psk: bool,
    pub vaults_to_clear: Vec<VaultKind>,
    pub vaults_to_sync: Vec<VaultBinding>,
    /// Optional `(shader_dir, mesa_build_id)` to persist into `<usb>/greenlight-data/mesa-shader-cache.glm1`
    /// (bounded to `512 KiB`, skipped with zero FAT32 wear when intact & unchanged).
    pub shader_cache: Option<(PathBuf, String)>,
    /// Set `true` on explicit **Forget** / **Clear All Pairings** so `mzd-vault.bin`
    /// cleanly shrinks/drops removed keys while accidental empty boots remain protected!
    pub allow_vault_shrink: bool,
    pub lock_timeout: Duration,
}

impl Default for LiveUsbBurstRequest {
    fn default() -> Self {
        Self {
            settings: None,
            pairings: None,
            ensure_wifi_psk: false,
            vaults_to_clear: Vec::new(),
            vaults_to_sync: Vec::new(),
            shader_cache: None,
            allow_vault_shrink: false,
            lock_timeout: DEFAULT_USB_LOCK_TIMEOUT,
        }
    }
}

/// Result of a single [`LiveUsbStore::commit_burst_rw`] cycle.
#[derive(Debug, Clone)]
pub struct LiveUsbBurstOutcome {
    pub settings_gen: Option<u64>,
    pub pairings_gen: Option<u64>,
    pub wifi_psk: Option<String>,
    pub wifi_psk_generated: bool,
    pub cleared_vaults: Vec<VaultKind>,
    pub synced_vaults: Vec<VaultSyncOutcome>,
    pub vault_cache: LiveUsbVaultCacheOutcome,
    pub shader_cache: ShaderCacheOutcome,
}

// ── LiveUsbStore ─────────────────────────────────────────────────────────────

/// On-demand FAT32 Live-USB persistence coordinator.
///
/// Never holds a FAT32 mount open between calls: every operation acquires [`UsbFat32Lock`],
/// verifies removable device safety + Live-USB boot markers, mounts briefly, executes strictly
/// under `<usb>/greenlight-data/` and `<usb>/mzd-vault.bin`, flushes, and unmounts on Drop.
#[derive(Debug, Clone)]
pub struct LiveUsbStore {
    target: PathBuf,
    mount_point: PathBuf,
    lock_file: PathBuf,
    policy: LiveUsbPolicy,
}

impl LiveUsbStore {
    /// Construct a validated handle for a Live-USB persistence target (performs ZERO mount/disk I/O).
    ///
    /// - Under [`LiveUsbPolicy::HardwareLiveUsbOnly`]: `target` MUST be a canonical `/dev/sd*` node.
    /// - Under [`LiveUsbPolicy::ExplicitRootDir`]: `target` is the mock FAT32 root directory.
    pub fn open(
        target: impl Into<PathBuf>,
        mount_point: impl Into<PathBuf>,
        lock_file: impl Into<PathBuf>,
        policy: LiveUsbPolicy,
    ) -> Result<Self, LiveUsbError> {
        let target = target.into();
        let mount_point = mount_point.into();
        let lock_file = lock_file.into();
        match policy {
            LiveUsbPolicy::HardwareLiveUsbOnly => {
                let _ = validate_live_usb_device_path(&target)?;
                if mount_point.as_os_str().is_empty() {
                    return Err(LiveUsbError::Validation(
                        "live-USB mount point must not be empty".to_string(),
                    ));
                }
            }
            LiveUsbPolicy::ExplicitRootDir => {
                if target.as_os_str().is_empty() {
                    return Err(LiveUsbError::Validation(
                        "explicit live-USB root dir must not be empty".to_string(),
                    ));
                }
            }
        }
        Ok(Self {
            target,
            mount_point,
            lock_file,
            policy,
        })
    }

    pub fn target(&self) -> &Path {
        &self.target
    }

    pub fn mount_point(&self) -> &Path {
        &self.mount_point
    }

    pub fn lock_file(&self) -> &Path {
        &self.lock_file
    }

    pub fn policy(&self) -> LiveUsbPolicy {
        self.policy
    }

    /// Execute a closure with the FAT32 Live-USB mounted (RO or RW) under `UsbFat32Lock`,
    /// guaranteeing unmount + lock release on EVERY return path.
    fn with_mounted<T, F>(
        &self,
        platform: &mut dyn StoragePlatform,
        read_write: bool,
        lock_timeout: Duration,
        f: F,
    ) -> Result<T, LiveUsbError>
    where
        F: FnOnce(&Path, u64) -> Result<T, LiveUsbError>,
    {
        let lock = UsbFat32Lock::acquire(&self.lock_file, lock_timeout)?;

        match self.policy {
            LiveUsbPolicy::ExplicitRootDir => {
                let (_, root_dev) = open_dir_nofollow(&self.target, None)?;
                verify_live_usb_markers(&self.target, root_dev)?;
                let out = f(&self.target, root_dev)?;
                if read_write {
                    let _ = platform.sync_filesystem(&self.target);
                }
                drop(lock);
                Ok(out)
            }
            LiveUsbPolicy::HardwareLiveUsbOnly => {
                // Reject symlinks on the device path itself before resolving.
                if let Ok(meta) = fs::symlink_metadata(&self.target)
                    && meta.file_type().is_symlink()
                {
                    return Err(LiveUsbError::SymlinkRejected(self.target.clone()));
                }
                let resolved = platform.resolve_device_path(&self.target);
                let resolved_str = validate_live_usb_device_path(&resolved)?;
                if !platform.device_exists(&resolved) {
                    return Err(LiveUsbError::Storage(StorageError::MountFailed(format!(
                        "live-USB device {} is not present",
                        resolved.display()
                    ))));
                }
                let base = base_block_device(&resolved_str).ok_or_else(|| {
                    LiveUsbError::ForbiddenDevice(format!(
                        "unable to derive base block device for `{resolved_str}`"
                    ))
                })?;
                let sys = platform.inspect_sys_block(&base);
                match classify_device(&resolved_str, "vfat", &sys) {
                    DeviceSafety::SafeRemovable => {}
                    DeviceSafety::ForbiddenInternalFlash(reason)
                    | DeviceSafety::VolatileRam(reason)
                    | DeviceSafety::Unverified(reason) => {
                        return Err(LiveUsbError::ForbiddenDevice(reason));
                    }
                }

                ensure_mount_point_dir(&self.mount_point)?;
                if read_write {
                    platform.mount_removable(&resolved, &self.mount_point, "vfat")?;
                } else {
                    platform.mount_removable_ro(&resolved, &self.mount_point, "vfat")?;
                }

                // Arm RAII guard IMMEDIATELY after mount succeeds so every error path unmounts cleanly!
                let mut guard = LiveUsbMountGuard {
                    platform,
                    mount_point: self.mount_point.clone(),
                    read_write,
                    synced: false,
                    mounted: true,
                    _lock: lock,
                };

                guard.platform.verify_mount_boundary(&guard.mount_point)?;
                let (_, root_dev) = open_dir_nofollow(&guard.mount_point, None)?;
                verify_live_usb_markers(&guard.mount_point, root_dev)?;

                let result = f(&guard.mount_point, root_dev)?;
                if read_write {
                    guard.sync_now()?;
                }
                drop(guard);
                Ok(result)
            }
        }
    }

    /// Read settings, pairings, Wi-Fi PSK, timezone, and last BT MAC in a single RO burst (`<20 ms`).
    pub fn load_state_ro(
        &self,
        platform: &mut dyn StoragePlatform,
    ) -> Result<LiveUsbLoadedState, LiveUsbError> {
        self.load_state_and_shaders_ro(platform, None)
            .map(|(state, _)| state)
    }

    /// Read settings, pairings, Wi-Fi PSK, timezone, and last BT MAC — and optionally restore
    /// `<usb>/greenlight-data/mesa-shader-cache.glm1` — in ONE single strictly-RO burst (`<20 ms`,
    /// zero RW mount, zero extra mount cycles on steady-state paired Drive #2+ when `vault_complete=1`).
    pub fn load_state_and_shaders_ro(
        &self,
        platform: &mut dyn StoragePlatform,
        shader_cache: Option<(&Path, &str)>,
    ) -> Result<(LiveUsbLoadedState, ShaderCacheOutcome), LiveUsbError> {
        self.with_mounted(
            platform,
            false,
            DEFAULT_USB_LOCK_TIMEOUT,
            |root, root_dev| {
                let vault_cache_path = resolve_existing_vault_cache_path(root);
                let has_vault_cache = vault_cache_path.is_some();
                let data_dir = root.join(DATA_SUBDIR_NAME);
                let data_exists = match fs::symlink_metadata(&data_dir) {
                    Ok(m) if m.file_type().is_symlink() => {
                        return Err(LiveUsbError::SymlinkRejected(data_dir));
                    }
                    Ok(m) if m.file_type().is_dir() => {
                        let _ = open_dir_nofollow(&data_dir, Some(root_dev))?;
                        true
                    }
                    _ => false,
                };

                if !data_exists {
                    let mut wifi_psk = None;
                    let mut timezone = None;
                    let mut last_bt_mac = None;
                    if let Some(ref vc_path) = vault_cache_path
                        && let Ok(Some(raw)) =
                            read_regular_bounded(vc_path, GLV1_MAX_HANDOFF_BYTES as u64)
                        && let Ok(dec) = decode_glv1_bytes(&raw)
                    {
                        extract_scalar_fields_from_glv1(
                            &dec,
                            &mut wifi_psk,
                            &mut timezone,
                            &mut last_bt_mac,
                        );
                    }
                    let mut pairings = CarPlayPairingRegistry::default();
                    pairings.wifi_wpa2_passphrase = wifi_psk.clone();
                    return Ok((
                        LiveUsbLoadedState {
                            settings: UserSettings::default(),
                            settings_gen: 0,
                            settings_status: LoadStatus::FreshDefaults,
                            pairings,
                            pairings_gen: 0,
                            pairings_status: LoadStatus::FreshDefaults,
                            wifi_psk,
                            timezone,
                            last_bt_mac,
                            has_vault_cache,
                        },
                        ShaderCacheOutcome::Empty,
                    ));
                }

                let (mut settings, settings_gen, settings_status) =
                    match load_double_buffered_validated::<UserSettings, _>(
                        &data_dir,
                        SETTINGS_FILENAME,
                        SETTINGS_SCHEMA_V1,
                        MAX_SETTINGS_BYTES,
                        |_| Ok(()),
                    ) {
                        Ok(DoubleBufferLoad::Primary { header, value }) => (
                            value,
                            header.generation,
                            LoadStatus::LoadedPrimary {
                                generation: header.generation,
                            },
                        ),
                        Ok(DoubleBufferLoad::RecoveredFromBackup {
                            header,
                            value,
                            primary_error,
                        }) => (
                            value,
                            header.generation,
                            LoadStatus::RecoveredFromBackup {
                                generation: header.generation,
                                primary_error,
                            },
                        ),
                        Ok(DoubleBufferLoad::NotFound) => {
                            (UserSettings::default(), 0, LoadStatus::FreshDefaults)
                        }
                        Err(e) => (
                            UserSettings::default(),
                            0,
                            LoadStatus::FallbackToDefaults {
                                reason: e.to_string(),
                            },
                        ),
                    };
                settings.sanitize();

                let (mut pairings, pairings_gen, pairings_status) =
                    match load_double_buffered_validated::<CarPlayPairingRegistry, _>(
                        &data_dir,
                        CARPLAY_PAIRINGS_FILENAME,
                        CARPLAY_PAIRINGS_SCHEMA_V1,
                        MAX_PAIRINGS_BYTES,
                        |reg| reg.validate(),
                    ) {
                        Ok(DoubleBufferLoad::Primary { header, value }) => (
                            value,
                            header.generation,
                            LoadStatus::LoadedPrimary {
                                generation: header.generation,
                            },
                        ),
                        Ok(DoubleBufferLoad::RecoveredFromBackup {
                            header,
                            value,
                            primary_error,
                        }) => (
                            value,
                            header.generation,
                            LoadStatus::RecoveredFromBackup {
                                generation: header.generation,
                                primary_error,
                            },
                        ),
                        Ok(DoubleBufferLoad::NotFound) => (
                            CarPlayPairingRegistry::default(),
                            0,
                            LoadStatus::FreshDefaults,
                        ),
                        Err(e) => (
                            CarPlayPairingRegistry::default(),
                            0,
                            LoadStatus::FallbackToDefaults {
                                reason: e.to_string(),
                            },
                        ),
                    };
                pairings.normalize();

                let plain_psk =
                    read_small_plain_text(&data_dir.join(LIVE_USB_WIFI_PSK_FILENAME), 128)
                        .filter(|p| validate_wpa2_passphrase(p).is_ok());
                let wifi_psk = pairings
                    .wifi_wpa2_passphrase
                    .clone()
                    .filter(|p| validate_wpa2_passphrase(p).is_ok())
                    .or(plain_psk);
                if pairings.wifi_wpa2_passphrase.is_none() {
                    pairings.wifi_wpa2_passphrase = wifi_psk.clone();
                }

                let plain_tz =
                    read_small_plain_text(&data_dir.join(LIVE_USB_TIMEZONE_FILENAME), 128)
                        .and_then(|t| validate_posix_tz_for_vault(&t));
                let timezone = if settings_gen > 0 {
                    validate_posix_tz_for_vault(&settings.display.timezone).or(plain_tz)
                } else {
                    plain_tz
                };

                let plain_mac =
                    read_small_plain_text(&data_dir.join(LIVE_USB_LAST_BT_MAC_FILENAME), 64)
                        .and_then(|m| validate_and_normalize_bt_mac(&m));
                let last_bt_mac = if pairings_gen > 0 && pairings.controllers.is_empty() {
                    None
                } else {
                    most_recent_bt_mac(&pairings).or(plain_mac)
                };

                let shader_outcome = if let Some((shader_dir, mesa_build_id)) = shader_cache {
                    restore_live_usb_shader_cache(&data_dir, shader_dir, mesa_build_id)
                } else {
                    ShaderCacheOutcome::Empty
                };

                Ok((
                    LiveUsbLoadedState {
                        settings,
                        settings_gen,
                        settings_status,
                        pairings,
                        pairings_gen,
                        pairings_status,
                        wifi_psk,
                        timezone,
                        last_bt_mac,
                        has_vault_cache,
                    },
                    shader_outcome,
                ))
            },
        )
    }

    /// Boot-time RO restore (`<20 ms`): mounts Live-USB RO, restores `vaults/bluez.vault` &
    /// `vaults/carplay-homekit.vault` into volatile RAM runtime dirs (falling back to
    /// `mzd-vault.bin` (or legacy `greenlight-vault.bin`) if `greenlight-data/` is absent), writes optional `wifi_psk` /
    /// `timezone` / `last_bt_mac` files into RAM, and immediately unmounts!
    pub fn restore_runtime_ro(
        &self,
        platform: &mut dyn StoragePlatform,
        vaults: &[VaultBinding],
        wifi_psk_out: Option<&Path>,
        timezone_out: Option<&Path>,
        last_bt_mac_out: Option<&Path>,
        shader_cache: Option<(&Path, &str)>,
    ) -> Result<LiveUsbRestoreSummary, LiveUsbError> {
        let mut restored_psk: Option<String> = None;
        let mut restored_tz: Option<String> = None;
        let mut restored_mac: Option<String> = None;
        let mut used_vault_cache_fallback = false;
        let mut shader_outcome = ShaderCacheOutcome::Empty;

        let vault_outcomes = self.with_mounted(
            platform,
            false,
            DEFAULT_USB_LOCK_TIMEOUT,
            |root, root_dev| {
                let data_dir = root.join(DATA_SUBDIR_NAME);
                let mut outcomes = Vec::with_capacity(vaults.len());
                let data_exists = match fs::symlink_metadata(&data_dir) {
                    Ok(m) if m.file_type().is_symlink() => {
                        return Err(LiveUsbError::SymlinkRejected(data_dir));
                    }
                    Ok(m) if m.file_type().is_dir() => {
                        let _ = open_dir_nofollow(&data_dir, Some(root_dev))?;
                        true
                    }
                    _ => false,
                };

                if data_exists {
                    for binding in vaults {
                        outcomes.push(restore_vault_from_disk_on_dev(
                            &data_dir,
                            binding,
                            Some(root_dev),
                        )?);
                    }
                    restored_psk =
                        read_small_plain_text(&data_dir.join(LIVE_USB_WIFI_PSK_FILENAME), 128)
                            .filter(|p| validate_wpa2_passphrase(p).is_ok());
                    restored_tz =
                        read_small_plain_text(&data_dir.join(LIVE_USB_TIMEZONE_FILENAME), 128)
                            .and_then(|t| validate_posix_tz_for_vault(&t));
                    restored_mac =
                        read_small_plain_text(&data_dir.join(LIVE_USB_LAST_BT_MAC_FILENAME), 64)
                            .and_then(|m| validate_and_normalize_bt_mac(&m));

                    if let Ok(
                        DoubleBufferLoad::Primary { value, .. }
                        | DoubleBufferLoad::RecoveredFromBackup { value, .. },
                    ) = load_double_buffered_validated::<UserSettings, _>(
                        &data_dir,
                        SETTINGS_FILENAME,
                        SETTINGS_SCHEMA_V1,
                        MAX_SETTINGS_BYTES,
                        |_| Ok(()),
                    ) && let Some(tz) = validate_posix_tz_for_vault(&value.display.timezone)
                    {
                        restored_tz = Some(tz);
                    }

                    if let Ok(
                        DoubleBufferLoad::Primary { mut value, .. }
                        | DoubleBufferLoad::RecoveredFromBackup { mut value, .. },
                    ) = load_double_buffered_validated::<CarPlayPairingRegistry, _>(
                        &data_dir,
                        CARPLAY_PAIRINGS_FILENAME,
                        CARPLAY_PAIRINGS_SCHEMA_V1,
                        MAX_PAIRINGS_BYTES,
                        |reg| reg.validate(),
                    ) {
                        value.normalize();
                        if let Some(ref psk) = value.wifi_wpa2_passphrase
                            && validate_wpa2_passphrase(psk).is_ok()
                        {
                            restored_psk = Some(psk.clone());
                        }
                        if value.controllers.is_empty() {
                            restored_mac = None;
                        } else if let Some(mac) = most_recent_bt_mac(&value) {
                            restored_mac = Some(mac);
                        }
                    }
                    if let Some((shader_dir, mesa_build_id)) = shader_cache {
                        shader_outcome =
                            restore_live_usb_shader_cache(&data_dir, shader_dir, mesa_build_id);
                    }
                } else {
                    for binding in vaults {
                        outcomes.push(VaultRestoreOutcome::NoPersistedVault {
                            vault: binding.kind.clone(),
                        });
                    }
                }

                // Fallback to `<root>/mzd-vault.bin` (or legacy `greenlight-vault.bin`) ONLY if
                // `greenlight-data/` had no vaults or lacked scalar fields (never overrides an
                // intentionally cleared empty `.vault`!).
                if (!data_exists || restored_psk.is_none())
                    && let Some(vault_cache_path) = resolve_existing_vault_cache_path(root)
                    && let Ok(Some(raw)) =
                        read_regular_bounded(&vault_cache_path, GLV1_MAX_HANDOFF_BYTES as u64)
                    && let Ok(dec) = decode_glv1_bytes(&raw)
                {
                    if restored_psk.is_none() || restored_tz.is_none() || restored_mac.is_none() {
                        extract_scalar_fields_from_glv1(
                            &dec,
                            &mut restored_psk,
                            &mut restored_tz,
                            &mut restored_mac,
                        );
                    }
                    if !data_exists {
                        let restored_any = restore_vault_files_from_glv1(&dec, vaults)?;
                        if restored_any {
                            used_vault_cache_fallback = true;
                        }
                    }
                }

                Ok(outcomes)
            },
        )?;

        let wifi_psk_restored =
            if let (Some(out_path), Some(mut psk)) = (wifi_psk_out, restored_psk) {
                let ok = write_ram_file_atomic(out_path, psk.as_bytes(), 0o600).is_ok();
                zeroize_string(&mut psk);
                ok
            } else {
                false
            };
        if let (Some(out_path), Some(tz)) = (timezone_out, &restored_tz) {
            let _ = write_ram_file_atomic(out_path, format!("{tz}\n").as_bytes(), 0o644);
        }
        if let (Some(out_path), Some(mac)) = (last_bt_mac_out, &restored_mac) {
            let _ = write_ram_file_atomic(out_path, format!("{mac}\n").as_bytes(), 0o644);
        }

        Ok(LiveUsbRestoreSummary {
            vault_outcomes,
            wifi_psk_restored,
            timezone_restored: restored_tz,
            last_bt_mac_restored: restored_mac,
            used_vault_cache_fallback,
            shader_cache: shader_outcome,
        })
    }

    /// Ensure a persistent per-car CSPRNG Wi-Fi WPA2-PSK exists on the Live-USB:
    /// - Fast RO check first (ZERO FAT32 RW mounts on Boot #2+ when PSK & vault cache exist!).
    /// - On Boot #1 (absent PSK), executes ONE brief RW burst to persist `greenlight-data/wifi_psk`,
    ///   `greenlight-data/carplay_pairings.glp`, and `mzd-vault.bin`, then immediately unmounts!
    pub fn ensure_wifi_psk(
        &self,
        platform: &mut dyn StoragePlatform,
    ) -> Result<(String, bool), LiveUsbError> {
        let ro = self.load_state_ro(platform)?;
        if let Some(psk) = ro.wifi_psk
            && ro.has_vault_cache
        {
            return Ok((psk, false));
        }
        let burst = self.commit_burst_rw(
            platform,
            &LiveUsbBurstRequest {
                ensure_wifi_psk: true,
                ..LiveUsbBurstRequest::default()
            },
        )?;
        let psk = burst.wifi_psk.ok_or_else(|| {
            LiveUsbError::Validation("ensure_wifi_psk burst returned no passphrase".to_string())
        })?;
        Ok((psk, burst.wifi_psk_generated))
    }

    /// Execute a single coalesced on-demand RW burst:
    /// `flock` -> verify removable `vfat` + boot markers -> mount `rw,sync` -> atomic CRC32 A/B
    /// writes under `greenlight-data/` -> atomic `mzd-vault.bin` refresh -> `syncfs` ->
    /// `remount,ro` -> `umount` -> release `flock`!
    pub fn commit_burst_rw(
        &self,
        platform: &mut dyn StoragePlatform,
        req: &LiveUsbBurstRequest,
    ) -> Result<LiveUsbBurstOutcome, LiveUsbError> {
        // Pre-encode any requested Mesa shader cache in RAM BEFORE mounting FAT32 so we hold the
        // USB mount for minimum time and skip RW mounting completely when unchanged or empty!
        let preencoded_shader = if let Some((ref sdir, ref build_id)) = req.shader_cache {
            match encode_shader_cache_dir(sdir, GLM1_MAX_PAYLOAD_CAP) {
                Ok((archive, file_count, truncated)) if file_count > 0 => Some(PreencodedShader {
                    archive,
                    file_count,
                    truncated,
                    build_id_hash: shader_build_id_hash(build_id),
                }),
                Ok(_) => None,
                Err(e) => {
                    return Err(LiveUsbError::Validation(format!(
                        "shader cache encode failed: {e}"
                    )));
                }
            }
        } else {
            None
        };
        let is_shader_only = req.shader_cache.is_some()
            && req.settings.is_none()
            && req.pairings.is_none()
            && !req.ensure_wifi_psk
            && req.vaults_to_clear.is_empty()
            && req.vaults_to_sync.is_empty();
        if is_shader_only {
            let Some(ref pre) = preencoded_shader else {
                return Ok(LiveUsbBurstOutcome {
                    settings_gen: None,
                    pairings_gen: None,
                    wifi_psk: None,
                    wifi_psk_generated: false,
                    cleared_vaults: Vec::new(),
                    synced_vaults: Vec::new(),
                    vault_cache: LiveUsbVaultCacheOutcome::Unchanged {
                        bytes: 0,
                        entries: 0,
                    },
                    shader_cache: ShaderCacheOutcome::Empty,
                });
            };
            // Fast RO probe: if `<usb>/greenlight-data/mesa-shader-cache.glm1` is already intact
            // and matches `(build_id_hash, len, crc32)`, skip RW mount & FAT32 dirty bit entirely!
            let ro_unchanged =
                self.with_mounted(platform, false, req.lock_timeout, |root, root_dev| {
                    let data_dir = root.join(DATA_SUBDIR_NAME);
                    match fs::symlink_metadata(&data_dir) {
                        Ok(m) if m.file_type().is_dir() => {
                            let _ = open_dir_nofollow(&data_dir, Some(root_dev))?;
                            Ok(check_existing_live_usb_shader_match(&data_dir, pre))
                        }
                        _ => Ok(None),
                    }
                })?;
            if let Some(seq) = ro_unchanged {
                return Ok(LiveUsbBurstOutcome {
                    settings_gen: None,
                    pairings_gen: None,
                    wifi_psk: None,
                    wifi_psk_generated: false,
                    cleared_vaults: Vec::new(),
                    synced_vaults: Vec::new(),
                    vault_cache: LiveUsbVaultCacheOutcome::Unchanged {
                        bytes: 0,
                        entries: 0,
                    },
                    shader_cache: ShaderCacheOutcome::Unchanged {
                        seq,
                        archive_bytes: pre.archive.len(),
                    },
                });
            }
        }

        self.with_mounted(platform, true, req.lock_timeout, |root, root_dev| {
            let data_dir = ensure_data_subdir(root, root_dev)?;

            let mut settings_gen = None;
            let mut pairings_gen = None;
            let mut wifi_psk = None;
            let mut wifi_psk_generated = false;
            let mut cleared_vaults = Vec::new();
            let mut synced_vaults = Vec::new();

            // 1. User settings (`settings.glp` + `.bak` + `timezone` mirror)
            if let Some((mut settings, base_gen)) = req.settings.clone() {
                settings.sanitize();
                let disk_gen = load_current_gen::<UserSettings>(
                    &data_dir,
                    SETTINGS_FILENAME,
                    SETTINGS_SCHEMA_V1,
                    MAX_SETTINGS_BYTES,
                );
                let next_gen = base_gen.max(disk_gen).saturating_add(1);
                let hdr = save_double_buffered_on_dev(
                    &data_dir,
                    SETTINGS_FILENAME,
                    SETTINGS_SCHEMA_V1,
                    next_gen,
                    &settings,
                    0o600,
                    MAX_SETTINGS_BYTES,
                    Some(root_dev),
                )?;
                settings_gen = Some(hdr.generation);
                if let Some(tz) = validate_posix_tz_for_vault(&settings.display.timezone) {
                    atomic_write_file_on_dev(
                        &data_dir,
                        LIVE_USB_TIMEZONE_FILENAME,
                        format!("{tz}\n").as_bytes(),
                        0o644,
                        Some(root_dev),
                    )?;
                }
            }

            // 2. CarPlay pairings + Wi-Fi PSK (`carplay_pairings.glp` + `.bak` + `wifi_psk` + `last_paired_iphone_mac`)
            if req.pairings.is_some() || req.ensure_wifi_psk {
                let (disk_reg, disk_gen) = load_pairings_on_disk(&data_dir);
                let disk_plain_psk =
                    read_small_plain_text(&data_dir.join(LIVE_USB_WIFI_PSK_FILENAME), 128)
                        .filter(|p| validate_wpa2_passphrase(p).is_ok());
                let existing_disk_psk = disk_reg
                    .wifi_wpa2_passphrase
                    .clone()
                    .filter(|p| validate_wpa2_passphrase(p).is_ok())
                    .or(disk_plain_psk);

                let (mut reg, base_gen, mut needs_write) = match req.pairings.clone() {
                    Some((mut p, bgen)) => {
                        p.normalize();
                        if p.wifi_wpa2_passphrase.is_none() {
                            p.wifi_wpa2_passphrase = existing_disk_psk.clone();
                        }
                        (p, bgen, true)
                    }
                    None => (disk_reg, disk_gen, false),
                };

                if req.ensure_wifi_psk {
                    if let Some(existing) = reg
                        .wifi_wpa2_passphrase
                        .clone()
                        .filter(|p| validate_wpa2_passphrase(p).is_ok())
                        .or(existing_disk_psk)
                    {
                        if reg.wifi_wpa2_passphrase.as_deref() != Some(existing.as_str()) {
                            reg.wifi_wpa2_passphrase = Some(existing.clone());
                            needs_write = true;
                        }
                        wifi_psk = Some(existing);
                    } else {
                        let fresh = generate_wpa2_passphrase().map_err(LiveUsbError::Validation)?;
                        reg.wifi_wpa2_passphrase = Some(fresh.clone());
                        wifi_psk = Some(fresh);
                        wifi_psk_generated = true;
                        needs_write = true;
                    }
                } else {
                    wifi_psk = reg.wifi_wpa2_passphrase.clone();
                }

                if let Some(ref psk) = wifi_psk {
                    // Always keep plain `wifi_psk` file synced when missing or changed.
                    let plain_path = data_dir.join(LIVE_USB_WIFI_PSK_FILENAME);
                    let plain_matches =
                        read_small_plain_text(&plain_path, 128).as_deref() == Some(psk.as_str());
                    if !plain_matches {
                        atomic_write_file_on_dev(
                            &data_dir,
                            LIVE_USB_WIFI_PSK_FILENAME,
                            format!("{psk}\n").as_bytes(),
                            0o600,
                            Some(root_dev),
                        )?;
                    }
                }

                if needs_write {
                    reg.validate().map_err(LiveUsbError::Validation)?;
                    let next_gen = base_gen.max(disk_gen).saturating_add(1);
                    let hdr = save_double_buffered_on_dev(
                        &data_dir,
                        CARPLAY_PAIRINGS_FILENAME,
                        CARPLAY_PAIRINGS_SCHEMA_V1,
                        next_gen,
                        &reg,
                        0o600,
                        MAX_PAIRINGS_BYTES,
                        Some(root_dev),
                    )?;
                    pairings_gen = Some(hdr.generation);

                    let mac_path = data_dir.join(LIVE_USB_LAST_BT_MAC_FILENAME);
                    if let Some(mac) = most_recent_bt_mac(&reg) {
                        atomic_write_file_on_dev(
                            &data_dir,
                            LIVE_USB_LAST_BT_MAC_FILENAME,
                            format!("{mac}\n").as_bytes(),
                            0o644,
                            Some(root_dev),
                        )?;
                    } else if let Ok(meta) = fs::symlink_metadata(&mac_path)
                        && meta.file_type().is_file()
                    {
                        let _ = fs::remove_file(&mac_path);
                    }
                }
            }

            // 3. Explicit vault clears (Forget / Clear All) — MUST run before vault syncs!
            let mut cleared_set: BTreeSet<VaultKind> = BTreeSet::new();
            for kind in &req.vaults_to_clear {
                let _ = clear_vault_on_disk_on_dev(&data_dir, kind, Some(root_dev))?;
                cleared_set.insert(kind.clone());
                cleared_vaults.push(kind.clone());
            }

            // 4. Sync changed runtime vaults (skipping any vault explicitly cleared in this burst!)
            for binding in &req.vaults_to_sync {
                if cleared_set.contains(&binding.kind) {
                    continue;
                }
                let out = sync_vault_to_disk_on_dev(&data_dir, binding, Some(root_dev))?;
                synced_vaults.push(out);
            }

            // 4b. Atomic zero-wear `GLM1` Mesa 24.0.9 warm shader cache save (<= 512 KiB)
            let shader_cache = if let Some(ref pre) = preencoded_shader {
                save_live_usb_shader_cache_on_dev(&data_dir, root_dev, pre)?
            } else {
                ShaderCacheOutcome::Empty
            };

            // 5. Atomically refresh `<usb>/mzd-vault.bin` (`GLV1` Stage-1 RAM handoff cache)
            let vault_cache = if is_shader_only {
                LiveUsbVaultCacheOutcome::Unchanged {
                    bytes: 0,
                    entries: 0,
                }
            } else {
                let allow_shrink = req.allow_vault_shrink || !cleared_vaults.is_empty();
                refresh_glv1_vault_cache_on_dev(root, &data_dir, root_dev, allow_shrink)?
            };

            Ok(LiveUsbBurstOutcome {
                settings_gen,
                pairings_gen,
                wifi_psk,
                wifi_psk_generated,
                cleared_vaults,
                synced_vaults,
                vault_cache,
                shader_cache,
            })
        })
    }
}

struct PreencodedShader {
    archive: Vec<u8>,
    file_count: usize,
    truncated: bool,
    build_id_hash: u32,
}

impl PreencodedShader {
    fn payload_crc32(&self) -> u32 {
        crc32(&self.archive)
    }
}

/// Inspect `<data_dir>/mesa-shader-cache.glm1` and return its decoded header ONLY when the full
/// on-disk file is intact (non-symlink, exact length, valid header CRC, valid payload CRC).
fn read_valid_live_usb_shader_header(data_dir: &Path) -> Option<ShaderArchiveHeader> {
    let path = data_dir.join(LIVE_USB_SHADER_CACHE_FILENAME);
    let raw = read_regular_bounded(&path, LIVE_USB_SHADER_CACHE_MAX_FILE_BYTES)
        .ok()
        .flatten()?;
    if raw.len() < GLM1_HEADER_LEN {
        return None;
    }
    let hdr = ShaderArchiveHeader::decode(&raw[..GLM1_HEADER_LEN], GLM1_MAX_PAYLOAD_CAP).ok()?;
    if raw.len() != GLM1_HEADER_LEN + hdr.payload_len as usize {
        return None;
    }
    if crc32(&raw[GLM1_HEADER_LEN..]) != hdr.payload_crc32 {
        return None;
    }
    Some(hdr)
}

fn check_existing_live_usb_shader_match(data_dir: &Path, pre: &PreencodedShader) -> Option<u64> {
    let hdr = read_valid_live_usb_shader_header(data_dir)?;
    let matches = hdr.build_id_hash == pre.build_id_hash
        && hdr.payload_len as usize == pre.archive.len()
        && hdr.payload_crc32 == pre.payload_crc32();
    matches.then_some(hdr.seq)
}

fn save_live_usb_shader_cache_on_dev(
    data_dir: &Path,
    root_dev: u64,
    pre: &PreencodedShader,
) -> Result<ShaderCacheOutcome, LiveUsbError> {
    let prev_hdr = read_valid_live_usb_shader_header(data_dir);
    let payload_crc = pre.payload_crc32();
    if let Some(hdr) = prev_hdr
        && hdr.build_id_hash == pre.build_id_hash
        && hdr.payload_len as usize == pre.archive.len()
        && hdr.payload_crc32 == payload_crc
    {
        return Ok(ShaderCacheOutcome::Unchanged {
            seq: hdr.seq,
            archive_bytes: pre.archive.len(),
        });
    }
    let next_seq = prev_hdr
        .map(|h| h.seq)
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| LiveUsbError::Validation("GLM1 shader sequence overflow".to_string()))?;
    let hdr = ShaderArchiveHeader {
        version: GLM1_VERSION,
        payload_len: pre.archive.len() as u32,
        payload_crc32: payload_crc,
        build_id_hash: pre.build_id_hash,
        seq: next_seq,
    };
    let mut blob = Vec::with_capacity(GLM1_HEADER_LEN + pre.archive.len());
    blob.extend_from_slice(&hdr.encode());
    blob.extend_from_slice(&pre.archive);
    atomic_write_file_on_dev(
        data_dir,
        LIVE_USB_SHADER_CACHE_FILENAME,
        &blob,
        0o644,
        Some(root_dev),
    )?;
    Ok(ShaderCacheOutcome::Saved {
        seq: next_seq,
        file_count: pre.file_count,
        archive_bytes: pre.archive.len(),
        truncated_to_budget: pre.truncated,
    })
}

/// Strictly fail-open read-only restore of `<data_dir>/mesa-shader-cache.glm1` into `shader_dir`.
/// Rejects symlinks, oversized files, CRC mismatches, stale Mesa build IDs, and path traversal
/// without ever failing boot restoration of settings or pairing vaults.
fn restore_live_usb_shader_cache(
    data_dir: &Path,
    shader_dir: &Path,
    expected_build_id: &str,
) -> ShaderCacheOutcome {
    let path = data_dir.join(LIVE_USB_SHADER_CACHE_FILENAME);
    let raw = match read_regular_bounded(&path, LIVE_USB_SHADER_CACHE_MAX_FILE_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return ShaderCacheOutcome::Empty,
        Err(e) => return ShaderCacheOutcome::CorruptIgnored(e.to_string()),
    };
    if raw.len() < GLM1_HEADER_LEN {
        return ShaderCacheOutcome::CorruptIgnored("GLM1 file shorter than header".to_string());
    }
    let hdr = match ShaderArchiveHeader::decode(&raw[..GLM1_HEADER_LEN], GLM1_MAX_PAYLOAD_CAP) {
        Ok(h) => h,
        Err(e) => return ShaderCacheOutcome::CorruptIgnored(e.to_string()),
    };
    if raw.len() != GLM1_HEADER_LEN + hdr.payload_len as usize {
        return ShaderCacheOutcome::CorruptIgnored(format!(
            "GLM1 file length {} != header+payload {}",
            raw.len(),
            GLM1_HEADER_LEN + hdr.payload_len as usize
        ));
    }
    let expected_hash = shader_build_id_hash(expected_build_id);
    if hdr.build_id_hash != expected_hash {
        return ShaderCacheOutcome::BuildIdMismatch {
            stored_hash: hdr.build_id_hash,
            expected_hash,
        };
    }
    let payload = &raw[GLM1_HEADER_LEN..];
    let calc_crc = crc32(payload);
    if calc_crc != hdr.payload_crc32 {
        return ShaderCacheOutcome::CorruptIgnored(format!(
            "GLM1 payload crc mismatch (stored=0x{:08x} calc=0x{calc_crc:08x})",
            hdr.payload_crc32
        ));
    }
    match restore_shader_cache_archive(payload, shader_dir) {
        Ok((file_count, raw_bytes)) => ShaderCacheOutcome::Restored {
            seq: hdr.seq,
            file_count,
            raw_bytes,
        },
        Err(e) => ShaderCacheOutcome::CorruptIgnored(e.to_string()),
    }
}

fn load_current_gen<T: serde::de::DeserializeOwned>(
    data_dir: &Path,
    filename: &str,
    schema: u32,
    max_bytes: u64,
) -> u64 {
    match load_double_buffered_validated::<T, _>(data_dir, filename, schema, max_bytes, |_| Ok(()))
    {
        Ok(DoubleBufferLoad::Primary { header, .. })
        | Ok(DoubleBufferLoad::RecoveredFromBackup { header, .. }) => header.generation,
        _ => 0,
    }
}

fn load_pairings_on_disk(data_dir: &Path) -> (CarPlayPairingRegistry, u64) {
    match load_double_buffered_validated::<CarPlayPairingRegistry, _>(
        data_dir,
        CARPLAY_PAIRINGS_FILENAME,
        CARPLAY_PAIRINGS_SCHEMA_V1,
        MAX_PAIRINGS_BYTES,
        |r| r.validate(),
    ) {
        Ok(DoubleBufferLoad::Primary { header, mut value })
        | Ok(DoubleBufferLoad::RecoveredFromBackup {
            header, mut value, ..
        }) => {
            value.normalize();
            (value, header.generation)
        }
        _ => (CarPlayPairingRegistry::default(), 0),
    }
}

fn extract_scalar_fields_from_glv1(
    dec: &Glv1Decoded,
    wifi_psk: &mut Option<String>,
    timezone: &mut Option<String>,
    last_bt_mac: &mut Option<String>,
) {
    for entry in &dec.entries {
        match entry.kind {
            GLV1_KIND_WIFI_PSK if wifi_psk.is_none() => {
                if let Ok(s) = std::str::from_utf8(&entry.data) {
                    let t = s.trim();
                    if validate_wpa2_passphrase(t).is_ok() {
                        *wifi_psk = Some(t.to_string());
                    }
                }
            }
            GLV1_KIND_TIMEZONE if timezone.is_none() => {
                if let Ok(s) = std::str::from_utf8(&entry.data)
                    && let Some(tz) = validate_posix_tz_for_vault(s)
                {
                    *timezone = Some(tz);
                }
            }
            GLV1_KIND_LAST_BT_MAC if last_bt_mac.is_none() => {
                if let Ok(s) = std::str::from_utf8(&entry.data)
                    && let Some(mac) = validate_and_normalize_bt_mac(s)
                {
                    *last_bt_mac = Some(mac);
                }
            }
            _ => {}
        }
    }
}

fn restore_vault_files_from_glv1(
    dec: &Glv1Decoded,
    vaults: &[VaultBinding],
) -> Result<bool, LiveUsbError> {
    let mut restored_any = false;
    for entry in &dec.entries {
        let target_kind = match entry.kind {
            GLV1_KIND_BLUEZ_FILE => VaultKind::Bluez,
            GLV1_KIND_CARPLAY_FILE => VaultKind::CarPlayHomeKit,
            _ => continue,
        };
        let Some(binding) = vaults.iter().find(|v| v.kind == target_kind) else {
            continue;
        };
        validate_vault_rel_path(&entry.rel_path)?;
        let dest = binding.runtime_dir.join(&entry.rel_path);
        let Some(parent) = dest.parent() else {
            continue;
        };
        let Some(fname) = dest.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        fs::create_dir_all(parent).map_err(|e| LiveUsbError::Io {
            path: parent.to_path_buf(),
            source: e.to_string(),
        })?;
        let mode = crate::vault::clamp_vault_file_mode(u32::from(entry.mode));
        atomic_write_file(parent, fname, &entry.data, mode)?;
        restored_any = true;
    }
    Ok(restored_any)
}

fn write_ram_file_atomic(out_path: &Path, bytes: &[u8], mode: u32) -> Result<(), LiveUsbError> {
    let fname = out_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| {
            LiveUsbError::Validation(format!("invalid output file path {}", out_path.display()))
        })?;
    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| LiveUsbError::Io {
        path: parent.to_path_buf(),
        source: e.to_string(),
    })?;
    atomic_write_file(parent, fname, bytes, mode)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::PairedController;
    use crate::storage::{MockStoragePlatform, StorageOp, SysBlockInfo};
    use std::sync::atomic::{AtomicU64, Ordering};

    static LIVE_USB_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(label: &str) -> Self {
            let n = LIVE_USB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "gl-liveusb-test-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn seed_live_usb_root(root: &Path) {
        fs::write(root.join(CMUBOOT_MARKER_FILE), b"active_slot = \"a\"\n").unwrap();
        fs::write(root.join(LIVE_USB_BOOT_BIN_MARKER), b"\x7fELFmock-boot").unwrap();
        // Also seed an unrelated user media file to prove we NEVER touch it!
        fs::write(root.join("USER_MUSIC.MP3"), b"ID3-keep-me-untouched").unwrap();
    }

    fn usb_sys_block() -> SysBlockInfo {
        SysBlockInfo {
            removable: Some(true),
            sysfs_target: Some(
                "/sys/devices/soc0/soc/2100000.bus/2184200.usb/ci_hdrc.1/usb1/1-1/1-1:1.0/host0/target0:0:0/0:0:0:0/block/sda".to_string(),
            ),
            device_type: None,
        }
    }

    fn mock_usb_platform(dev: &str) -> MockStoragePlatform {
        let mut p = MockStoragePlatform::default();
        p.existing_devices.push(PathBuf::from(dev));
        p.sys_blocks.insert("sda".to_string(), usb_sys_block());
        p
    }

    #[test]
    fn rejects_all_forbidden_internal_flash_devices() {
        let tmp = TestDir::new("forbidden");
        let mnt = tmp.path().join("mnt");
        let lock = tmp.path().join("usb.lock");

        for bad in [
            "/dev/mmcblk0",
            "/dev/mmcblk0p1",
            "/dev/mmcblk0boot0",
            "/dev/mmcblk0boot1",
            "/dev/mmcblk0rpmb",
            "/dev/mtd0",
            "/dev/mtdblock2",
            "/dev/ubi0_0",
            "/dev/ffx00",
            "/dev/nvme0n1p1",
            "/dev/loop0",
            "/dev/sda1/../mmcblk0boot1",
            "sda1",
        ] {
            let err = LiveUsbStore::open(bad, &mnt, &lock, LiveUsbPolicy::HardwareLiveUsbOnly)
                .unwrap_err();
            assert!(
                matches!(err, LiveUsbError::ForbiddenDevice(_)),
                "expected ForbiddenDevice for {bad}, got {err:?}"
            );
        }

        // Also reject /dev/sda1 if sysfs says internal eMMC controller (usdhc3 / 2198000) or non-removable!
        fs::create_dir_all(&mnt).unwrap();
        seed_live_usb_root(&mnt);
        let store =
            LiveUsbStore::open("/dev/sda1", &mnt, &lock, LiveUsbPolicy::HardwareLiveUsbOnly)
                .unwrap();

        let mut internal_ctrl_plat = MockStoragePlatform::default();
        internal_ctrl_plat
            .existing_devices
            .push(PathBuf::from("/dev/sda1"));
        internal_ctrl_plat.sys_blocks.insert(
            "sda".to_string(),
            SysBlockInfo {
                removable: Some(true),
                sysfs_target: Some(
                    "/sys/devices/soc0/soc/2100000.bus/2198000.mmc/block/sda".into(),
                ),
                device_type: None,
            },
        );
        let err = store.load_state_ro(&mut internal_ctrl_plat).unwrap_err();
        assert!(matches!(err, LiveUsbError::ForbiddenDevice(_)));
        assert!(
            internal_ctrl_plat.ops.is_empty(),
            "forbidden device must never be mounted!"
        );

        let mut non_removable_plat = MockStoragePlatform::default();
        non_removable_plat
            .existing_devices
            .push(PathBuf::from("/dev/sda1"));
        non_removable_plat.sys_blocks.insert(
            "sda".to_string(),
            SysBlockInfo {
                removable: Some(false),
                sysfs_target: Some("/sys/devices/pci0000:00/ata1/block/sda".into()),
                device_type: None,
            },
        );
        let err = store.load_state_ro(&mut non_removable_plat).unwrap_err();
        assert!(matches!(err, LiveUsbError::ForbiddenDevice(_)));
        assert!(non_removable_plat.ops.is_empty());
    }

    #[test]
    fn rejects_usb_missing_boot_markers_and_unmounts_cleanly() {
        let tmp = TestDir::new("missing-markers");
        let mnt = tmp.path().join("mnt");
        let lock = tmp.path().join("usb.lock");
        fs::create_dir_all(&mnt).unwrap();
        // Plain music USB stick with NO cmu-boot.toml or mzd-carrier!
        fs::write(mnt.join("song.mp3"), b"music").unwrap();

        let store =
            LiveUsbStore::open("/dev/sda1", &mnt, &lock, LiveUsbPolicy::HardwareLiveUsbOnly)
                .unwrap();
        let mut plat = mock_usb_platform("/dev/sda1");
        let err = store.load_state_ro(&mut plat).unwrap_err();
        assert!(matches!(err, LiveUsbError::MissingBootMarkers(_)));
        // Must have mounted RO and immediately unmounted on drop!
        assert_eq!(
            plat.ops,
            vec![
                StorageOp::MountRemovableRo {
                    dev: PathBuf::from("/dev/sda1"),
                    mount_point: mnt.clone(),
                    fstype: "vfat".to_string(),
                },
                StorageOp::Umount(mnt.clone()),
            ]
        );
        // Never wrote anything to the music USB stick!
        assert!(!mnt.join("greenlight-data").exists());
        assert!(!mnt.join(LIVE_USB_VAULT_CACHE_FILENAME).exists());
    }

    #[test]
    fn mock_hardware_mount_burst_mounts_syncs_remounts_ro_and_unmounts_every_time() {
        let tmp = TestDir::new("hw-burst");
        let mnt = tmp.path().join("mnt");
        let lock = tmp.path().join("usb.lock");
        fs::create_dir_all(&mnt).unwrap();
        seed_live_usb_root(&mnt);

        let store =
            LiveUsbStore::open("/dev/sda1", &mnt, &lock, LiveUsbPolicy::HardwareLiveUsbOnly)
                .unwrap();
        let mut plat = mock_usb_platform("/dev/sda1");

        // 1. First-boot PSK generation: RO probe (unmounted) -> RW burst (mounted -> write -> syncfs -> remount RO -> umount)
        let (psk, generated) = store.ensure_wifi_psk(&mut plat).unwrap();
        assert!(generated);
        assert!(validate_wpa2_passphrase(&psk).is_ok());
        assert!(mnt.join("greenlight-data/wifi_psk").is_file());
        assert!(mnt.join("greenlight-data/carplay_pairings.glp").is_file());
        assert!(mnt.join(LIVE_USB_VAULT_CACHE_FILENAME).is_file());

        // Exact op sequence: RO check -> umount -> RW mount -> syncfs -> remount RO -> umount
        assert_eq!(
            plat.ops,
            vec![
                StorageOp::MountRemovableRo {
                    dev: PathBuf::from("/dev/sda1"),
                    mount_point: mnt.clone(),
                    fstype: "vfat".to_string(),
                },
                StorageOp::Umount(mnt.clone()),
                StorageOp::MountRemovable {
                    dev: PathBuf::from("/dev/sda1"),
                    mount_point: mnt.clone(),
                    fstype: "vfat".to_string(),
                },
                StorageOp::SyncFilesystem(mnt.clone()),
                StorageOp::RemountReadOnly(mnt.clone()),
                StorageOp::Umount(mnt.clone()),
            ]
        );

        // 2. Second boot ensure_wifi_psk MUST be strictly RO (zero RW mounts!)
        plat.ops.clear();
        let (psk2, generated2) = store.ensure_wifi_psk(&mut plat).unwrap();
        assert!(!generated2);
        assert_eq!(psk2, psk);
        assert_eq!(
            plat.ops,
            vec![
                StorageOp::MountRemovableRo {
                    dev: PathBuf::from("/dev/sda1"),
                    mount_point: mnt.clone(),
                    fstype: "vfat".to_string(),
                },
                StorageOp::Umount(mnt.clone()),
            ]
        );

        // Boot markers & user media files remained 100% bit-identical!
        assert_eq!(
            fs::read(mnt.join(CMUBOOT_MARKER_FILE)).unwrap(),
            b"active_slot = \"a\"\n"
        );
        assert_eq!(
            fs::read(mnt.join(LIVE_USB_BOOT_BIN_MARKER)).unwrap(),
            b"\x7fELFmock-boot"
        );
        assert_eq!(
            fs::read(mnt.join("USER_MUSIC.MP3")).unwrap(),
            b"ID3-keep-me-untouched"
        );
    }

    #[test]
    fn pair_reboot_restore_and_explicit_forget_never_resurrects() {
        let tmp = TestDir::new("lifecycle");
        let usb = tmp.path().join("usb");
        let lock = tmp.path().join("usb.lock");
        let bz_rt1 = tmp.path().join("bluez-boot1");
        let cp_rt1 = tmp.path().join("carplay-boot1");
        fs::create_dir_all(&usb).unwrap();
        seed_live_usb_root(&usb);

        // Seed live BlueZ & CarPlay keys from Drive #1 pairing
        fs::create_dir_all(bz_rt1.join("AA:BB:CC:DD:EE:01/11:22:33:44:55:66")).unwrap();
        fs::write(
            bz_rt1.join("AA:BB:CC:DD:EE:01/11:22:33:44:55:66/info"),
            b"[LinkKey]\nKey=0123456789ABCDEF0123456789ABCDEF\n",
        )
        .unwrap();
        fs::create_dir_all(&cp_rt1).unwrap();
        fs::write(cp_rt1.join("homekit.bin"), b"HAP-LTPK-SECRET-BYTES").unwrap();

        let store = LiveUsbStore::open(&usb, &usb, &lock, LiveUsbPolicy::ExplicitRootDir).unwrap();
        let mut plat = MockStoragePlatform::default();

        // Drive #1: First-boot PSK + settings + iPhone pairing burst
        let mut settings = UserSettings::default();
        settings.display.timezone = "America/Chicago".to_string();
        settings.audio.media_volume = 37;
        let mut pairings = CarPlayPairingRegistry::default();
        pairings
            .upsert_controller(PairedController {
                controller_id: "iphone-17-pro".to_string(),
                ltpk_hex: "aa".repeat(32),
                device_name: Some("Alex iPhone".to_string()),
                bt_mac: Some("11:22:33:44:55:66".to_string()),
                is_admin: true,
                paired_epoch_s: 1_765_000_000,
                last_seen_epoch_s: 1_765_000_500,
            })
            .unwrap();

        let burst = store
            .commit_burst_rw(
                &mut plat,
                &LiveUsbBurstRequest {
                    settings: Some((settings.clone(), 0)),
                    pairings: Some((pairings.clone(), 0)),
                    ensure_wifi_psk: true,
                    vaults_to_clear: Vec::new(),
                    vaults_to_sync: vec![
                        VaultBinding::bluez(&bz_rt1),
                        VaultBinding::carplay_homekit(&cp_rt1),
                    ],
                    shader_cache: None,
                    allow_vault_shrink: false,
                    lock_timeout: DEFAULT_USB_LOCK_TIMEOUT,
                },
            )
            .unwrap();
        let psk = burst.wifi_psk.clone().unwrap();
        assert!(burst.wifi_psk_generated);
        assert!(matches!(
            burst.vault_cache,
            LiveUsbVaultCacheOutcome::Written { entries: 5, .. }
        ));

        // Verify GLV1 mzd-vault.bin decodes cleanly with all 5 entries!
        let glv1_raw = fs::read(usb.join(LIVE_USB_VAULT_CACHE_FILENAME)).unwrap();
        let dec = decode_glv1_bytes(&glv1_raw).unwrap();
        assert_eq!(dec.pairing_file_counts(), (1, 1));
        assert!(dec.has_wifi_psk());

        // Simulated Reboot #2: fresh empty RAM runtime dirs -> RO restore!
        let bz_rt2 = tmp.path().join("bluez-boot2");
        let cp_rt2 = tmp.path().join("carplay-boot2");
        let psk_out2 = tmp.path().join("run2/wifi-psk");
        let tz_out2 = tmp.path().join("run2/timezone");
        let mac_out2 = tmp.path().join("run2/last-bt-mac");

        let restored = store
            .restore_runtime_ro(
                &mut plat,
                &[
                    VaultBinding::bluez(&bz_rt2),
                    VaultBinding::carplay_homekit(&cp_rt2),
                ],
                Some(&psk_out2),
                Some(&tz_out2),
                Some(&mac_out2),
                None,
            )
            .unwrap();
        assert!(restored.wifi_psk_restored);
        assert_eq!(fs::read_to_string(&psk_out2).unwrap(), psk);
        assert_eq!(
            fs::read_to_string(&tz_out2).unwrap().trim(),
            "America/Chicago"
        );
        assert_eq!(
            fs::read_to_string(&mac_out2).unwrap().trim(),
            "11:22:33:44:55:66"
        );
        assert_eq!(
            fs::read(cp_rt2.join("homekit.bin")).unwrap(),
            b"HAP-LTPK-SECRET-BYTES"
        );
        assert!(
            bz_rt2
                .join("AA:BB:CC:DD:EE:01/11:22:33:44:55:66/info")
                .is_file()
        );

        let loaded = store.load_state_ro(&mut plat).unwrap();
        assert_eq!(loaded.settings.audio.media_volume, 37);
        assert_eq!(loaded.pairings.controllers.len(), 1);
        assert_eq!(loaded.wifi_psk.as_deref(), Some(psk.as_str()));

        // Accidental empty boot sync (NO explicit clear) MUST NOT clobber persisted vaults or GLV1!
        let bz_empty = tmp.path().join("bluez-empty");
        let cp_empty = tmp.path().join("carplay-empty");
        fs::create_dir_all(&bz_empty).unwrap();
        fs::create_dir_all(&cp_empty).unwrap();
        let _ = store
            .commit_burst_rw(
                &mut plat,
                &LiveUsbBurstRequest {
                    vaults_to_sync: vec![
                        VaultBinding::bluez(&bz_empty),
                        VaultBinding::carplay_homekit(&cp_empty),
                    ],
                    allow_vault_shrink: false,
                    ..LiveUsbBurstRequest::default()
                },
            )
            .unwrap();
        let dec_after_accidental =
            decode_glv1_bytes(&fs::read(usb.join(LIVE_USB_VAULT_CACHE_FILENAME)).unwrap()).unwrap();
        assert_eq!(dec_after_accidental.pairing_file_counts(), (1, 1));

        // Explicit Forget / Clear All Pairings -> MUST clear vaults AND shrink mzd-vault.bin!
        let mut cleared_pairings = loaded.pairings.clone();
        cleared_pairings.controllers.clear();
        let clear_out = store
            .commit_burst_rw(
                &mut plat,
                &LiveUsbBurstRequest {
                    pairings: Some((cleared_pairings, loaded.pairings_gen)),
                    vaults_to_clear: vec![VaultKind::Bluez, VaultKind::CarPlayHomeKit],
                    vaults_to_sync: vec![
                        VaultBinding::bluez(&bz_rt2),
                        VaultBinding::carplay_homekit(&cp_rt2),
                    ],
                    allow_vault_shrink: true,
                    ..LiveUsbBurstRequest::default()
                },
            )
            .unwrap();
        assert_eq!(clear_out.cleared_vaults.len(), 2);
        assert!(matches!(
            clear_out.vault_cache,
            LiveUsbVaultCacheOutcome::Written { entries: 2, .. }
        ));

        // Verify GLV1 vault cache now holds ONLY WiFiPsk + Timezone (0 BlueZ, 0 CarPlay, 0 LastBtMac!)
        let dec_cleared =
            decode_glv1_bytes(&fs::read(usb.join(LIVE_USB_VAULT_CACHE_FILENAME)).unwrap()).unwrap();
        assert_eq!(dec_cleared.pairing_file_counts(), (0, 0));
        assert!(dec_cleared.has_wifi_psk());
        assert!(!usb.join("greenlight-data/last_paired_iphone_mac").exists());

        // Simulated Reboot #3: forgotten iPhone MUST NOT resurrect!
        let bz_rt3 = tmp.path().join("bluez-boot3");
        let cp_rt3 = tmp.path().join("carplay-boot3");
        let psk_out3 = tmp.path().join("run3/wifi-psk");
        let mac_out3 = tmp.path().join("run3/last-bt-mac");
        let restored3 = store
            .restore_runtime_ro(
                &mut plat,
                &[
                    VaultBinding::bluez(&bz_rt3),
                    VaultBinding::carplay_homekit(&cp_rt3),
                ],
                Some(&psk_out3),
                None,
                Some(&mac_out3),
                None,
            )
            .unwrap();
        assert!(restored3.wifi_psk_restored);
        assert_eq!(fs::read_to_string(&psk_out3).unwrap(), psk);
        assert!(!mac_out3.exists());
        assert!(!cp_rt3.join("homekit.bin").exists());
        assert!(
            !bz_rt3
                .join("AA:BB:CC:DD:EE:01/11:22:33:44:55:66/info")
                .exists()
        );
    }

    #[test]
    fn shared_flock_blocks_concurrent_holder_until_released() {
        let tmp = TestDir::new("flock");
        let lock_path = tmp.path().join("usb-fat32.lock");

        let guard = UsbFat32Lock::acquire(&lock_path, Duration::from_secs(1)).unwrap();
        let err = UsbFat32Lock::acquire(&lock_path, Duration::from_millis(60))
            .err()
            .expect("second lock must time out while first holder holds flock");
        assert!(matches!(err, LiveUsbError::LockTimeout { .. }));

        drop(guard);
        let _guard2 = UsbFat32Lock::acquire(&lock_path, Duration::from_millis(200)).unwrap();
    }

    #[test]
    fn device_file_rejects_symlinks_and_internal_flash() {
        let tmp = TestDir::new("devfile");
        let good = tmp.path().join("live-usb-dev");
        fs::write(&good, b"/dev/sda1\n").unwrap();
        assert_eq!(
            read_live_usb_device_file(&good).unwrap(),
            Some(PathBuf::from("/dev/sda1"))
        );

        let bad = tmp.path().join("bad-dev");
        fs::write(&bad, b"/dev/mmcblk0p1\n").unwrap();
        assert!(matches!(
            read_live_usb_device_file(&bad).unwrap_err(),
            LiveUsbError::ForbiddenDevice(_)
        ));

        let link = tmp.path().join("link-dev");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        assert!(matches!(
            read_live_usb_device_file(&link).unwrap_err(),
            LiveUsbError::Integrity(IntegrityError::SymlinkRejected { .. })
        ));
    }

    #[test]
    fn live_usb_mesa_shader_cache_roundtrip_zero_wear_build_id_and_corruption_healing() {
        use crate::shader_archive::DEFAULT_MESA_BUILD_ID;
        use crate::storage::{MockStoragePlatform, StorageOp};

        let tmp = TestDir::new("liveusb-shaders");
        let usb = tmp.path().join("usb");
        fs::create_dir_all(&usb).unwrap();
        fs::write(usb.join(CMUBOOT_MARKER_FILE), b"version = 1\n").unwrap();
        fs::write(usb.join(LIVE_USB_BOOT_BIN_MARKER), b"\x7fELF").unwrap();

        let store = LiveUsbStore::open(
            &usb,
            tmp.path().join("mnt"),
            tmp.path().join("usb-fat32.lock"),
            LiveUsbPolicy::ExplicitRootDir,
        )
        .unwrap();
        let mut plat = MockStoragePlatform::default();

        // 1. Empty shader dir: shader-only burst skips mounting USB completely!
        let empty_src = tmp.path().join("shaders-empty");
        fs::create_dir_all(&empty_src).unwrap();
        let out_empty = store
            .commit_burst_rw(
                &mut plat,
                &LiveUsbBurstRequest {
                    shader_cache: Some((empty_src, DEFAULT_MESA_BUILD_ID.to_string())),
                    ..LiveUsbBurstRequest::default()
                },
            )
            .unwrap();
        assert_eq!(out_empty.shader_cache, ShaderCacheOutcome::Empty);
        assert!(
            plat.ops.is_empty(),
            "empty shader cache must perform 0 mounts"
        );

        // 2. Populated warm Mesa 24.0.9 etnaviv cache -> atomic GLM1 save under greenlight-data/
        let src = tmp.path().join("shaders-src");
        fs::create_dir_all(src.join("ab")).unwrap();
        fs::write(src.join("ab/0123456789abcdef"), b"GC2000-NIR-ISA-SHADER-01").unwrap();
        fs::write(src.join("index"), b"MESA-INDEX-BYTES").unwrap();

        let out1 = store
            .commit_burst_rw(
                &mut plat,
                &LiveUsbBurstRequest {
                    shader_cache: Some((src.clone(), DEFAULT_MESA_BUILD_ID.to_string())),
                    ..LiveUsbBurstRequest::default()
                },
            )
            .unwrap();
        assert!(matches!(
            out1.shader_cache,
            ShaderCacheOutcome::Saved {
                seq: 1,
                file_count: 2,
                truncated_to_budget: false,
                ..
            }
        ));
        let glm1_path = usb
            .join("greenlight-data")
            .join(LIVE_USB_SHADER_CACHE_FILENAME);
        assert!(glm1_path.is_file());

        // 3. Steady-state Drive #2+: identical shader cache MUST return Unchanged with ZERO RW writes!
        let mtime_before = fs::metadata(&glm1_path).unwrap().modified().unwrap();
        plat.ops.clear();
        let out2 = store
            .commit_burst_rw(
                &mut plat,
                &LiveUsbBurstRequest {
                    shader_cache: Some((src.clone(), DEFAULT_MESA_BUILD_ID.to_string())),
                    ..LiveUsbBurstRequest::default()
                },
            )
            .unwrap();
        assert!(matches!(
            out2.shader_cache,
            ShaderCacheOutcome::Unchanged { seq: 1, .. }
        ));
        assert_eq!(
            fs::metadata(&glm1_path).unwrap().modified().unwrap(),
            mtime_before
        );
        assert!(
            !plat.ops.iter().any(|op| matches!(
                op,
                StorageOp::MountRemovable { .. } | StorageOp::SyncFilesystem(_)
            )),
            "unchanged steady-state shader check must never mount FAT32 read-write"
        );

        // 4. RO boot restore unpacks every shader file byte-exact into tmpfs dir
        let dst_ok = tmp.path().join("shaders-restored");
        let rep = store
            .restore_runtime_ro(
                &mut plat,
                &[],
                None,
                None,
                None,
                Some((&dst_ok, DEFAULT_MESA_BUILD_ID)),
            )
            .unwrap();
        assert!(matches!(
            rep.shader_cache,
            ShaderCacheOutcome::Restored {
                seq: 1,
                file_count: 2,
                ..
            }
        ));
        assert_eq!(
            fs::read(dst_ok.join("ab/0123456789abcdef")).unwrap(),
            b"GC2000-NIR-ISA-SHADER-01"
        );
        assert_eq!(fs::read(dst_ok.join("index")).unwrap(), b"MESA-INDEX-BYTES");

        // 5. Mesa upgrade (build-id mismatch) safely ignores stale cache & cleanly overwrites on save
        let dst_mismatch = tmp.path().join("shaders-mismatch");
        let rep_mis = store
            .restore_runtime_ro(
                &mut plat,
                &[],
                None,
                None,
                None,
                Some((&dst_mismatch, "mesa-25.0.0-etnaviv")),
            )
            .unwrap();
        assert!(matches!(
            rep_mis.shader_cache,
            ShaderCacheOutcome::BuildIdMismatch { .. }
        ));
        assert!(!dst_mismatch.exists());

        let out_upgrade = store
            .commit_burst_rw(
                &mut plat,
                &LiveUsbBurstRequest {
                    shader_cache: Some((src.clone(), "mesa-25.0.0-etnaviv".to_string())),
                    ..LiveUsbBurstRequest::default()
                },
            )
            .unwrap();
        assert!(matches!(
            out_upgrade.shader_cache,
            ShaderCacheOutcome::Saved { seq: 2, .. }
        ));

        // 6. Bit-rot / corrupt payload on USB is gracefully ignored at boot AND auto-healed on save!
        let mut corrupt = fs::read(&glm1_path).unwrap();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xFF;
        fs::write(&glm1_path, &corrupt).unwrap();

        let dst_corrupt = tmp.path().join("shaders-corrupt");
        let rep_corrupt = store
            .restore_runtime_ro(
                &mut plat,
                &[],
                None,
                None,
                None,
                Some((&dst_corrupt, "mesa-25.0.0-etnaviv")),
            )
            .unwrap();
        assert!(matches!(
            rep_corrupt.shader_cache,
            ShaderCacheOutcome::CorruptIgnored(_)
        ));

        let out_heal = store
            .commit_burst_rw(
                &mut plat,
                &LiveUsbBurstRequest {
                    shader_cache: Some((src, "mesa-25.0.0-etnaviv".to_string())),
                    ..LiveUsbBurstRequest::default()
                },
            )
            .unwrap();
        assert!(matches!(
            out_heal.shader_cache,
            ShaderCacheOutcome::Saved { seq: 1, .. }
        ));
    }

    #[test]
    fn legacy_marker_and_vault_fallback_restore_cleanly() {
        use crate::storage::MockStoragePlatform;

        let tmp = TestDir::new("liveusb-legacy-fallback");
        let usb = tmp.path().join("usb");
        fs::create_dir_all(&usb).unwrap();
        fs::write(usb.join(CMUBOOT_MARKER_FILE), b"schema = 1\n").unwrap();
        fs::write(usb.join(LEGACY_LIVE_USB_BOOT_BIN_MARKER), b"\x7fELFlegacy").unwrap();

        let encoded = encode_glv1_entries(&[Glv1Entry {
            kind: GLV1_KIND_WIFI_PSK,
            mode: 0o600,
            rel_path: String::new(),
            data: b"LegacyFallbackPsk12345!".to_vec(),
        }])
        .unwrap();
        fs::write(usb.join(LEGACY_LIVE_USB_VAULT_CACHE_FILENAME), &*encoded).unwrap();

        let store = LiveUsbStore::open(
            &usb,
            tmp.path().join("mnt"),
            tmp.path().join("usb-fat32.lock"),
            LiveUsbPolicy::ExplicitRootDir,
        )
        .unwrap();
        let mut plat = MockStoragePlatform::default();
        let psk_out = tmp.path().join("run/wifi-psk");
        let restored = store
            .restore_runtime_ro(&mut plat, &[], Some(&psk_out), None, None, None)
            .unwrap();
        assert!(restored.wifi_psk_restored);
        assert_eq!(
            fs::read_to_string(&psk_out).unwrap(),
            "LegacyFallbackPsk12345!"
        );
    }
}
