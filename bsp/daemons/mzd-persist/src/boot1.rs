// SPDX-License-Identifier: GPL-3.0-or-later
//! Crash-Safe Raw Fixed-Offset A/B Persistence on `/dev/mmcblk0boot1` (Issue #54).
//!
//! Designed for Zero-SD Direct-IBC operation with zero `ext4` mount overhead, `< 30 ms`
//! boot-time restore (`T ~ 0.15 s`), and 100% 12V-yank atomicity:
//!
//! ```text
//! Offset          Size                 Region
//! ----------------------------------------------------------------------------
//! 0x00000..0x00FFF  4 KiB (2x2 KiB A/B) GLC1 Control Block (flags, seq, CRC32)
//! 0x01000..0x10FFF  64 KiB              GLB1 Atomic Vault Slot A (seq++, CRC32)
//! 0x11000..0x20FFF  64 KiB              GLB1 Atomic Vault Slot B (seq++, CRC32)
//! 0x21000..end      dynamic >= 380 KiB  GLM1 Mesa 24.0.9 Warm Shader Cache
//! ```
//!
//! **Hardware Safety Invariants:**
//! - Under [`Boot1Policy::HardwareBoot1Only`], ONLY non-symlink `/dev/mmcblk0boot1` is permitted;
//!   `mmcblk0` user area, `mmcblk0p*`, `mmcblk0boot0`, `mmcblk0rpmb`, `mtd*`, `ubi*`, `ffx*`,
//!   and arbitrary removable/host paths are rejected fail-closed.
//! - Queries device size dynamically (`>= 512 KiB`; never hardcodes `1 MiB`).
//! - Commits payload bytes + `fsync()` BEFORE writing the 32-byte CRC32 header + `fsync()`,
//!   always targeting the inactive A/B slot so a 12V power cut at any byte cleanly falls back
//!   to the untouched previous slot.

use crate::integrity::{
    atomic_write_file, crc32, open_dir_nofollow, zeroize_bytes, zeroize_string,
};
use crate::schema::{
    CarPlayPairingRegistry, UserSettings, sanitize_timezone, validate_wpa2_passphrase,
};
use crate::vault::{
    VaultBinding, VaultSnapshot, capture_runtime_dir, restore_snapshot_to_runtime_dir,
    validate_vault_rel_path,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Canonical hardware eMMC boot1 device path on Mazda Gen-1 CMU (`MMC04G` / generic eMMC).
pub const DEFAULT_BOOT1_DEVICE: &str = "/dev/mmcblk0boot1";

/// Default Mesa 24.0.9 RAM shader cache directory restored at early boot.
pub const DEFAULT_MESA_SHADER_CACHE_DIR: &str = "/var/cache/mesa-shader-cache";

/// Default Mesa build-id fingerprint hashed into `GLM1.build_id_hash`.
pub const DEFAULT_MESA_BUILD_ID: &str = "mesa-24.0.9-etnaviv-gc2000";

/// Minimum supported `mmcblk0boot1` partition size (`512 KiB`, never hardcoded to `1 MiB`).
pub const MIN_BOOT1_DEVICE_BYTES: u64 = 512 * 1024;

/// Sanity upper cap on `mmcblk0boot1` size (`64 MiB`).
pub const MAX_BOOT1_DEVICE_BYTES: u64 = 64 * 1024 * 1024;

/// `GLC1` Control Block offset & mirrored A/B slot geometry (`0x00000..0x00FFF`).
pub const BOOT1_CTRL_A_OFFSET: u64 = 0x00000;
pub const BOOT1_CTRL_B_OFFSET: u64 = 0x00800;
pub const BOOT1_CTRL_REGION_LEN: u64 = 0x01000;
pub const GLC1_MAGIC: [u8; 4] = *b"GLC1";
pub const GLC1_VERSION: u32 = 1;
pub const GLC1_HEADER_LEN: usize = 24;

/// `GLC1` control flags (shared across `/init`, `greenlight-persist`, and `greenlight-daemon`).
pub const GLC1_FLAG_UNINSTALL_ONCE: u32 = 1 << 0;
pub const GLC1_FLAG_REBOOT_STOCK_ONCE: u32 = 1 << 1;
pub const GLC1_FLAG_USB_UPDATE: u32 = 1 << 2;
pub const GLC1_FLAG_FIRST_BOOT_USB_NOTICE: u32 = 1 << 3;

/// `GLB1` Atomic Vault Slots A & B (`0x01000..0x10FFF` and `0x11000..0x20FFF`, `64 KiB` each).
pub const BOOT1_VAULT_A_OFFSET: u64 = 0x01000;
pub const BOOT1_VAULT_B_OFFSET: u64 = 0x11000;
pub const BOOT1_VAULT_SLOT_LEN: usize = 64 * 1024;
pub const GLB1_MAGIC: [u8; 4] = *b"GLB1";
pub const GLB1_VERSION: u32 = 1;
pub const GLB1_HEADER_LEN: usize = 32;
pub const GLB1_MAX_PAYLOAD_LEN: usize = BOOT1_VAULT_SLOT_LEN - GLB1_HEADER_LEN; // 65,504 B
pub const GLB1_BUNDLE_SCHEMA_V1: u32 = 1;

/// `GLM1` Mesa 24.0.9 Warm Shader Cache region (`0x21000..end`, payload capped at `512 KiB`).
pub const BOOT1_SHADER_OFFSET: u64 = 0x21000;
pub const GLM1_MAGIC: [u8; 4] = *b"GLM1";
pub const GLM1_VERSION: u32 = 1;
pub const GLM1_HEADER_LEN: usize = 32;
pub const GLM1_MAX_PAYLOAD_CAP: usize = 512 * 1024;
pub const GLM1_MAX_FILES: usize = 1024;
pub const GLM1_MAX_DEPTH: usize = 8;

/// Policy governing which backing paths [`Boot1Store`] will open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boot1Policy {
    /// Production CMU mode: ONLY non-symlink `/dev/mmcblk0boot1` block device is permitted.
    HardwareBoot1Only,
    /// Unit / integration test mode: allow an explicitly provided regular image file.
    ExplicitImageFile,
}

/// Which of the two atomic A/B slots (`A` or `B`) holds a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boot1Slot {
    A,
    B,
}

impl Boot1Slot {
    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    pub const fn vault_offset(self) -> u64 {
        match self {
            Self::A => BOOT1_VAULT_A_OFFSET,
            Self::B => BOOT1_VAULT_B_OFFSET,
        }
    }

    pub const fn ctrl_offset(self) -> u64 {
        match self {
            Self::A => BOOT1_CTRL_A_OFFSET,
            Self::B => BOOT1_CTRL_B_OFFSET,
        }
    }
}

/// Errors produced by raw `/dev/mmcblk0boot1` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Boot1Error {
    ForbiddenDevice(String),
    SymlinkRejected(PathBuf),
    DeviceTooSmall { actual: u64, min: u64 },
    DeviceTooLarge { actual: u64, max: u64 },
    PayloadTooLarge { actual: usize, max: usize },
    SequenceOverflow,
    CorruptHeader(String),
    CorruptPayload(String),
    InvalidBundle(String),
    Io { path: PathBuf, source: String },
}

impl fmt::Display for Boot1Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForbiddenDevice(msg) => write!(f, "forbidden boot1 device: {msg}"),
            Self::SymlinkRejected(p) => write!(f, "refusing symlink path: {}", p.display()),
            Self::DeviceTooSmall { actual, min } => {
                write!(f, "boot1 device too small ({actual} B < required {min} B)")
            }
            Self::DeviceTooLarge { actual, max } => {
                write!(f, "boot1 device exceeds safety cap ({actual} B > {max} B)")
            }
            Self::PayloadTooLarge { actual, max } => {
                write!(f, "boot1 payload too large ({actual} B > max {max} B)")
            }
            Self::SequenceOverflow => write!(f, "boot1 monotonic sequence overflow"),
            Self::CorruptHeader(msg) => write!(f, "corrupt boot1 header: {msg}"),
            Self::CorruptPayload(msg) => write!(f, "corrupt boot1 payload: {msg}"),
            Self::InvalidBundle(msg) => write!(f, "invalid boot1 bundle: {msg}"),
            Self::Io { path, source } => {
                write!(f, "boot1 I/O error at {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for Boot1Error {}

/// Decoded `GLC1` 24-byte control block header (`0x00000` / `0x00800`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boot1ControlBlock {
    pub version: u32,
    pub flags: u32,
    pub seq: u32,
    pub reserved: u32,
}

impl Boot1ControlBlock {
    pub const fn new(flags: u32, seq: u32) -> Self {
        Self {
            version: GLC1_VERSION,
            flags,
            seq,
            reserved: 0,
        }
    }

    pub const fn first_boot_usb_notice_pending(&self) -> bool {
        (self.flags & GLC1_FLAG_FIRST_BOOT_USB_NOTICE) != 0
    }

    pub fn encode(&self) -> [u8; GLC1_HEADER_LEN] {
        let mut out = [0u8; GLC1_HEADER_LEN];
        out[0..4].copy_from_slice(&GLC1_MAGIC);
        out[4..8].copy_from_slice(&self.version.to_le_bytes());
        out[8..12].copy_from_slice(&self.flags.to_le_bytes());
        out[12..16].copy_from_slice(&self.seq.to_le_bytes());
        out[16..20].copy_from_slice(&self.reserved.to_le_bytes());
        let csum = crc32(&out[0..20]);
        out[20..24].copy_from_slice(&csum.to_le_bytes());
        out
    }

    pub fn decode(raw: &[u8]) -> Result<Self, Boot1Error> {
        if raw.len() < GLC1_HEADER_LEN {
            return Err(Boot1Error::CorruptHeader("GLC1 truncated".to_string()));
        }
        if raw[0..4] != GLC1_MAGIC {
            return Err(Boot1Error::CorruptHeader("GLC1 bad magic".to_string()));
        }
        let stored_crc = u32::from_le_bytes([raw[20], raw[21], raw[22], raw[23]]);
        let calc_crc = crc32(&raw[0..20]);
        if stored_crc != calc_crc {
            return Err(Boot1Error::CorruptHeader(format!(
                "GLC1 crc mismatch (stored=0x{stored_crc:08x} calc=0x{calc_crc:08x})"
            )));
        }
        let version = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        if version != GLC1_VERSION {
            return Err(Boot1Error::CorruptHeader(format!(
                "GLC1 unsupported version {version}"
            )));
        }
        let flags = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        let seq = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]);
        let reserved = u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]);
        if seq == 0 {
            return Err(Boot1Error::CorruptHeader("GLC1 seq==0".to_string()));
        }
        Ok(Self {
            version,
            flags,
            seq,
            reserved,
        })
    }
}

/// Decoded `GLB1` 32-byte vault slot header (`0x01000` / `0x11000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boot1VaultHeader {
    pub version: u32,
    pub seq: u64,
    pub payload_len: u32,
    pub payload_crc32: u32,
    pub flags: u32,
}

impl Boot1VaultHeader {
    pub fn encode(&self) -> [u8; GLB1_HEADER_LEN] {
        let mut out = [0u8; GLB1_HEADER_LEN];
        out[0..4].copy_from_slice(&GLB1_MAGIC);
        out[4..8].copy_from_slice(&self.version.to_le_bytes());
        out[8..16].copy_from_slice(&self.seq.to_le_bytes());
        out[16..20].copy_from_slice(&self.payload_len.to_le_bytes());
        out[20..24].copy_from_slice(&self.payload_crc32.to_le_bytes());
        out[24..28].copy_from_slice(&self.flags.to_le_bytes());
        let hdr_crc = crc32(&out[0..28]);
        out[28..32].copy_from_slice(&hdr_crc.to_le_bytes());
        out
    }

    pub fn decode(raw: &[u8]) -> Result<Self, Boot1Error> {
        if raw.len() < GLB1_HEADER_LEN {
            return Err(Boot1Error::CorruptHeader("GLB1 truncated".to_string()));
        }
        if raw[0..4] != GLB1_MAGIC {
            return Err(Boot1Error::CorruptHeader("GLB1 bad magic".to_string()));
        }
        let stored_crc = u32::from_le_bytes([raw[28], raw[29], raw[30], raw[31]]);
        let calc_crc = crc32(&raw[0..28]);
        if stored_crc != calc_crc {
            return Err(Boot1Error::CorruptHeader(format!(
                "GLB1 header crc mismatch (stored=0x{stored_crc:08x} calc=0x{calc_crc:08x})"
            )));
        }
        let version = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        if version != GLB1_VERSION {
            return Err(Boot1Error::CorruptHeader(format!(
                "GLB1 unsupported version {version}"
            )));
        }
        let seq = u64::from_le_bytes([
            raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
        ]);
        if seq == 0 {
            return Err(Boot1Error::CorruptHeader("GLB1 seq==0".to_string()));
        }
        let payload_len = u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]);
        if payload_len == 0 || (payload_len as usize) > GLB1_MAX_PAYLOAD_LEN {
            return Err(Boot1Error::CorruptHeader(format!(
                "GLB1 payload_len {payload_len} out of bounds (1..={GLB1_MAX_PAYLOAD_LEN})"
            )));
        }
        let payload_crc32 = u32::from_le_bytes([raw[20], raw[21], raw[22], raw[23]]);
        let flags = u32::from_le_bytes([raw[24], raw[25], raw[26], raw[27]]);
        Ok(Self {
            version,
            seq,
            payload_len,
            payload_crc32,
            flags,
        })
    }
}

/// Decoded `GLM1` 32-byte Mesa shader cache header (`0x21000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boot1ShaderHeader {
    pub version: u32,
    pub payload_len: u32,
    pub payload_crc32: u32,
    pub build_id_hash: u32,
    pub seq: u64,
}

impl Boot1ShaderHeader {
    pub fn encode(&self) -> [u8; GLM1_HEADER_LEN] {
        let mut out = [0u8; GLM1_HEADER_LEN];
        out[0..4].copy_from_slice(&GLM1_MAGIC);
        out[4..8].copy_from_slice(&self.version.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out[12..16].copy_from_slice(&self.payload_crc32.to_le_bytes());
        out[16..20].copy_from_slice(&self.build_id_hash.to_le_bytes());
        out[20..28].copy_from_slice(&self.seq.to_le_bytes());
        let hdr_crc = crc32(&out[0..28]);
        out[28..32].copy_from_slice(&hdr_crc.to_le_bytes());
        out
    }

    pub fn decode(raw: &[u8], max_payload_len: usize) -> Result<Self, Boot1Error> {
        if raw.len() < GLM1_HEADER_LEN {
            return Err(Boot1Error::CorruptHeader("GLM1 truncated".to_string()));
        }
        if raw[0..4] != GLM1_MAGIC {
            return Err(Boot1Error::CorruptHeader("GLM1 bad magic".to_string()));
        }
        let stored_crc = u32::from_le_bytes([raw[28], raw[29], raw[30], raw[31]]);
        let calc_crc = crc32(&raw[0..28]);
        if stored_crc != calc_crc {
            return Err(Boot1Error::CorruptHeader(format!(
                "GLM1 header crc mismatch (stored=0x{stored_crc:08x} calc=0x{calc_crc:08x})"
            )));
        }
        let version = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        if version != GLM1_VERSION {
            return Err(Boot1Error::CorruptHeader(format!(
                "GLM1 unsupported version {version}"
            )));
        }
        let payload_len = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        if payload_len == 0 || (payload_len as usize) > max_payload_len {
            return Err(Boot1Error::CorruptHeader(format!(
                "GLM1 payload_len {payload_len} out of bounds (1..={max_payload_len})"
            )));
        }
        let payload_crc32 = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]);
        let build_id_hash = u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]);
        let seq = u64::from_le_bytes([
            raw[20], raw[21], raw[22], raw[23], raw[24], raw[25], raw[26], raw[27],
        ]);
        if seq == 0 {
            return Err(Boot1Error::CorruptHeader("GLM1 seq==0".to_string()));
        }
        Ok(Self {
            version,
            payload_len,
            payload_crc32,
            build_id_hash,
            seq,
        })
    }
}

/// Deterministic `GLM1` build-id hash for Mesa driver cache invalidation across upgrades.
pub fn shader_build_id_hash(build_id: &str) -> u32 {
    crc32(build_id.as_bytes())
}

/// Unified persistent state payload stored atomically inside each 64 KiB `GLB1` A/B slot.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Boot1VaultBundle {
    pub schema: u32,
    #[serde(default)]
    pub settings: UserSettings,
    #[serde(default)]
    pub pairings: CarPlayPairingRegistry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi_psk: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bluez_vault: Option<VaultSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carplay_vault: Option<VaultSnapshot>,
}

impl Default for Boot1VaultBundle {
    fn default() -> Self {
        Self {
            schema: GLB1_BUNDLE_SCHEMA_V1,
            settings: UserSettings::default(),
            pairings: CarPlayPairingRegistry::default(),
            wifi_psk: None,
            bluez_vault: None,
            carplay_vault: None,
        }
    }
}

impl fmt::Debug for Boot1VaultBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Boot1VaultBundle")
            .field("schema", &self.schema)
            .field("settings", &self.settings)
            .field("pairings", &self.pairings)
            .field("wifi_psk", &self.wifi_psk.as_ref().map(|_| "<redacted>"))
            .field(
                "bluez_vault_files",
                &self.bluez_vault.as_ref().map(|v| v.files.len()),
            )
            .field(
                "carplay_vault_files",
                &self.carplay_vault.as_ref().map(|v| v.files.len()),
            )
            .finish()
    }
}

impl Drop for Boot1VaultBundle {
    fn drop(&mut self) {
        if let Some(ref mut psk) = self.wifi_psk {
            zeroize_string(psk);
        }
    }
}

impl Boot1VaultBundle {
    pub fn validate(&self) -> Result<(), Boot1Error> {
        if self.schema != GLB1_BUNDLE_SCHEMA_V1 {
            return Err(Boot1Error::InvalidBundle(format!(
                "unsupported GLB1 bundle schema {}",
                self.schema
            )));
        }
        self.pairings
            .validate()
            .map_err(|e| Boot1Error::InvalidBundle(format!("pairings invalid: {e}")))?;
        if let Some(ref psk) = self.wifi_psk {
            validate_wpa2_passphrase(psk)
                .map_err(|e| Boot1Error::InvalidBundle(format!("wifi_psk invalid: {e}")))?;
        }
        Ok(())
    }

    pub fn sanitize(&mut self) {
        self.settings.sanitize();
        self.pairings.normalize();
    }
}

/// Outcome of loading the A/B `GLB1` vault slots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boot1VaultLoad {
    pub active_slot: Option<Boot1Slot>,
    pub seq: u64,
    pub flags: u32,
    pub bundle: Boot1VaultBundle,
    /// `true` if one of the two A/B slots had a torn/corrupt record and we recovered from the other.
    pub recovered_from_fallback: bool,
    pub warning: Option<String>,
}

/// Outcome of loading the `GLC1` mirrored control block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boot1ControlLoad {
    pub active_slot: Option<Boot1Slot>,
    pub block: Boot1ControlBlock,
    pub initialized: bool,
    pub recovered_from_fallback: bool,
}

/// Outcome of saving or restoring the `GLM1` Mesa 24.0.9 shader cache region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShaderCacheOutcome {
    Restored {
        seq: u64,
        file_count: usize,
        raw_bytes: usize,
    },
    Saved {
        seq: u64,
        file_count: usize,
        archive_bytes: usize,
        truncated_to_budget: bool,
    },
    Unchanged {
        seq: u64,
        archive_bytes: usize,
    },
    Empty,
    BuildIdMismatch {
        stored_hash: u32,
        expected_hash: u32,
    },
    CorruptIgnored(String),
}

/// Summary produced by a full boot-time zero-write `/dev/mmcblk0boot1` restore (`T ~ 0.15 s`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boot1RestoreSummary {
    pub device_bytes: u64,
    pub vault_slot: Option<Boot1Slot>,
    pub vault_seq: u64,
    pub vault_recovered_from_fallback: bool,
    pub control_flags: u32,
    pub bluez_files_restored: usize,
    pub carplay_files_restored: usize,
    pub wifi_psk_restored: bool,
    pub timezone_restored: Option<String>,
    pub shader_cache: ShaderCacheOutcome,
}

/// Validate a candidate path against Greenlight's strict internal-flash boundary:
/// under [`Boot1Policy::HardwareBoot1Only`], ONLY exact `/dev/mmcblk0boot1` is permitted.
pub fn validate_boot1_device_path(path: &Path, policy: Boot1Policy) -> Result<(), Boot1Error> {
    let meta = fs::symlink_metadata(path).map_err(|e| Boot1Error::Io {
        path: path.to_path_buf(),
        source: e.to_string(),
    })?;
    if meta.file_type().is_symlink() {
        return Err(Boot1Error::SymlinkRejected(path.to_path_buf()));
    }

    match policy {
        Boot1Policy::HardwareBoot1Only => {
            if path != Path::new(DEFAULT_BOOT1_DEVICE) {
                return Err(Boot1Error::ForbiddenDevice(format!(
                    "only {DEFAULT_BOOT1_DEVICE} is permitted under HardwareBoot1Only (refused {})",
                    path.display()
                )));
            }
            if !meta.file_type().is_block_device() {
                return Err(Boot1Error::ForbiddenDevice(format!(
                    "{} is not a block device",
                    path.display()
                )));
            }
            Ok(())
        }
        Boot1Policy::ExplicitImageFile => {
            if !meta.file_type().is_file() {
                return Err(Boot1Error::ForbiddenDevice(format!(
                    "{} must be a regular image file under ExplicitImageFile",
                    path.display()
                )));
            }
            Ok(())
        }
    }
}

/// Compute dynamic `GLM1` shader payload capacity for a given `mmcblk0boot1` device size.
pub fn shader_payload_capacity(device_bytes: u64) -> Result<usize, Boot1Error> {
    if device_bytes < MIN_BOOT1_DEVICE_BYTES {
        return Err(Boot1Error::DeviceTooSmall {
            actual: device_bytes,
            min: MIN_BOOT1_DEVICE_BYTES,
        });
    }
    if device_bytes > MAX_BOOT1_DEVICE_BYTES {
        return Err(Boot1Error::DeviceTooLarge {
            actual: device_bytes,
            max: MAX_BOOT1_DEVICE_BYTES,
        });
    }
    let region = device_bytes
        .saturating_sub(BOOT1_SHADER_OFFSET)
        .saturating_sub(GLM1_HEADER_LEN as u64);
    Ok((region as usize).min(GLM1_MAX_PAYLOAD_CAP))
}

fn query_device_bytes(file: &mut File, path: &Path) -> Result<u64, Boot1Error> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        // Linux `BLKGETSIZE64` = `_IOR(0x12, 114, size_t)` = `0x80081272` on 64-bit / `0x80041272` on 32-bit ARM.
        #[cfg(target_pointer_width = "64")]
        const BLKGETSIZE64: libc::c_ulong = 0x8008_1272;
        #[cfg(target_pointer_width = "32")]
        const BLKGETSIZE64: libc::c_ulong = 0x8004_1272;

        let mut size: u64 = 0;
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKGETSIZE64 as _, &mut size) };
        if rc == 0 && size > 0 {
            return Ok(size);
        }
    }
    file.seek(SeekFrom::End(0)).map_err(|e| Boot1Error::Io {
        path: path.to_path_buf(),
        source: e.to_string(),
    })
}

/// Unlock `/sys/block/mmcblk0boot1/force_ro` ONLY when writing to `/dev/mmcblk0boot1`.
/// Never touches `force_ro` for `mmcblk0`, `mmcblk0boot0`, or any other block device.
#[cfg(target_os = "linux")]
fn ensure_boot1_force_ro_unlocked(policy: Boot1Policy, path: &Path) -> Result<(), Boot1Error> {
    if policy != Boot1Policy::HardwareBoot1Only || path != Path::new(DEFAULT_BOOT1_DEVICE) {
        return Ok(());
    }
    let force_ro = Path::new("/sys/block/mmcblk0boot1/force_ro");
    if let Ok(cur) = fs::read_to_string(force_ro)
        && cur.trim() == "1"
    {
        fs::write(force_ro, "0\n").map_err(|e| Boot1Error::Io {
            path: force_ro.to_path_buf(),
            source: format!("failed to clear mmcblk0boot1 force_ro: {e}"),
        })?;
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn ensure_boot1_force_ro_unlocked(_policy: Boot1Policy, _path: &Path) -> Result<(), Boot1Error> {
    Ok(())
}

/// Raw fixed-offset A/B persistence handle over `/dev/mmcblk0boot1` (or explicit test image).
#[derive(Debug, Clone)]
pub struct Boot1Store {
    path: PathBuf,
    policy: Boot1Policy,
    device_bytes: u64,
}

#[cfg(target_os = "linux")]
fn verify_linux_boot1_rdev(path: &Path, meta: &fs::Metadata) -> Result<(), Boot1Error> {
    let sys_dev = Path::new("/sys/block/mmcblk0boot1/dev");
    let raw = fs::read_to_string(sys_dev).map_err(|e| {
        Boot1Error::ForbiddenDevice(format!(
            "cannot verify {} against {}: {e}",
            path.display(),
            sys_dev.display()
        ))
    })?;
    let (maj_s, min_s) = raw.trim().split_once(':').ok_or_else(|| {
        Boot1Error::ForbiddenDevice(format!(
            "malformed {} content `{}`",
            sys_dev.display(),
            raw.trim()
        ))
    })?;
    let exp_maj: u32 = maj_s.parse().map_err(|_| {
        Boot1Error::ForbiddenDevice(format!("invalid major in {}", sys_dev.display()))
    })?;
    let exp_min: u32 = min_s.parse().map_err(|_| {
        Boot1Error::ForbiddenDevice(format!("invalid minor in {}", sys_dev.display()))
    })?;
    let rdev = meta.rdev();
    let act_maj = libc::major(rdev) as u32;
    let act_min = libc::minor(rdev) as u32;
    if act_maj != exp_maj || act_min != exp_min {
        return Err(Boot1Error::ForbiddenDevice(format!(
            "rdev mismatch on {} (got {act_maj}:{act_min}, expected /sys/block/mmcblk0boot1/dev {exp_maj}:{exp_min})",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn verify_linux_boot1_rdev(_path: &Path, _meta: &fs::Metadata) -> Result<(), Boot1Error> {
    Ok(())
}

fn verify_opened_fd_for(policy: Boot1Policy, path: &Path, file: &File) -> Result<(), Boot1Error> {
    let meta = file.metadata().map_err(|e| Boot1Error::Io {
        path: path.to_path_buf(),
        source: e.to_string(),
    })?;
    match policy {
        Boot1Policy::HardwareBoot1Only => {
            if !meta.file_type().is_block_device() {
                return Err(Boot1Error::ForbiddenDevice(format!(
                    "opened fd for {} is not a block device",
                    path.display()
                )));
            }
            verify_linux_boot1_rdev(path, &meta)?;
        }
        Boot1Policy::ExplicitImageFile => {
            if !meta.file_type().is_file() {
                return Err(Boot1Error::ForbiddenDevice(format!(
                    "opened fd for {} is not a regular file",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

impl Boot1Store {
    /// Open and validate a `mmcblk0boot1` store strictly read-only (zero writes, never touches `force_ro`).
    pub fn open(path: impl Into<PathBuf>, policy: Boot1Policy) -> Result<Self, Boot1Error> {
        let path = path.into();
        validate_boot1_device_path(&path, policy)?;
        let mut f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
            .map_err(|e| Boot1Error::Io {
                path: path.clone(),
                source: e.to_string(),
            })?;
        verify_opened_fd_for(policy, &path, &f)?;
        let device_bytes = query_device_bytes(&mut f, &path)?;
        let _ = shader_payload_capacity(device_bytes)?;
        Ok(Self {
            path,
            policy,
            device_bytes,
        })
    }

    pub fn open_hardware_default() -> Result<Self, Boot1Error> {
        Self::open(DEFAULT_BOOT1_DEVICE, Boot1Policy::HardwareBoot1Only)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn policy(&self) -> Boot1Policy {
        self.policy
    }

    pub fn device_bytes(&self) -> u64 {
        self.device_bytes
    }

    pub fn shader_capacity(&self) -> usize {
        shader_payload_capacity(self.device_bytes).unwrap_or(0)
    }

    fn verify_opened_fd(&self, file: &File) -> Result<(), Boot1Error> {
        verify_opened_fd_for(self.policy, &self.path, file)
    }

    fn open_ro(&self) -> Result<File, Boot1Error> {
        validate_boot1_device_path(&self.path, self.policy)?;
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.path)
            .map_err(|e| Boot1Error::Io {
                path: self.path.clone(),
                source: e.to_string(),
            })?;
        self.verify_opened_fd(&f)?;
        Ok(f)
    }

    fn open_rw(&self) -> Result<File, Boot1Error> {
        validate_boot1_device_path(&self.path, self.policy)?;
        ensure_boot1_force_ro_unlocked(self.policy, &self.path)?;
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.path)
            .map_err(|e| Boot1Error::Io {
                path: self.path.clone(),
                source: e.to_string(),
            })?;
        self.verify_opened_fd(&f)?;
        Ok(f)
    }

    fn read_at(&self, file: &mut File, offset: u64, buf: &mut [u8]) -> Result<(), Boot1Error> {
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| Boot1Error::Io {
                path: self.path.clone(),
                source: e.to_string(),
            })?;
        file.read_exact(buf).map_err(|e| Boot1Error::Io {
            path: self.path.clone(),
            source: e.to_string(),
        })
    }

    fn write_at_sync(&self, file: &mut File, offset: u64, data: &[u8]) -> Result<(), Boot1Error> {
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| Boot1Error::Io {
                path: self.path.clone(),
                source: e.to_string(),
            })?;
        file.write_all(data).map_err(|e| Boot1Error::Io {
            path: self.path.clone(),
            source: e.to_string(),
        })?;
        file.sync_data().map_err(|e| Boot1Error::Io {
            path: self.path.clone(),
            source: e.to_string(),
        })
    }

    /// Read the mirrored A/B `GLC1` control block (`0x00000` & `0x00800`), strictly read-only.
    pub fn load_control(&self) -> Result<Boot1ControlLoad, Boot1Error> {
        let mut f = self.open_ro()?;
        let mut raw_a = [0u8; GLC1_HEADER_LEN];
        let mut raw_b = [0u8; GLC1_HEADER_LEN];
        self.read_at(&mut f, BOOT1_CTRL_A_OFFSET, &mut raw_a)?;
        self.read_at(&mut f, BOOT1_CTRL_B_OFFSET, &mut raw_b)?;

        let a = Boot1ControlBlock::decode(&raw_a);
        let b = Boot1ControlBlock::decode(&raw_b);
        match (a, b) {
            (Ok(ba), Ok(bb)) => {
                if bb.seq > ba.seq {
                    Ok(Boot1ControlLoad {
                        active_slot: Some(Boot1Slot::B),
                        block: bb,
                        initialized: true,
                        recovered_from_fallback: false,
                    })
                } else {
                    Ok(Boot1ControlLoad {
                        active_slot: Some(Boot1Slot::A),
                        block: ba,
                        initialized: true,
                        recovered_from_fallback: false,
                    })
                }
            }
            (Ok(ba), Err(_)) => Ok(Boot1ControlLoad {
                active_slot: Some(Boot1Slot::A),
                block: ba,
                initialized: true,
                recovered_from_fallback: !is_blank_bytes(&raw_b),
            }),
            (Err(_), Ok(bb)) => Ok(Boot1ControlLoad {
                active_slot: Some(Boot1Slot::B),
                block: bb,
                initialized: true,
                recovered_from_fallback: !is_blank_bytes(&raw_a),
            }),
            (Err(_), Err(_)) => Ok(Boot1ControlLoad {
                active_slot: None,
                block: Boot1ControlBlock::new(0, 0),
                initialized: false,
                recovered_from_fallback: false,
            }),
        }
    }

    /// Atomically update `GLC1` control flags in the inactive mirrored slot (`0x00000` / `0x00800`).
    /// When initializing from blank, writes Slot A (`0x00000`) FIRST so offset 0 carries `"GLC1"`.
    pub fn save_control_flags(
        &self,
        flags: u32,
    ) -> Result<(Boot1Slot, Boot1ControlBlock), Boot1Error> {
        let cur = self.load_control()?;
        let target = match cur.active_slot {
            None => Boot1Slot::A,
            Some(s) => s.other(),
        };
        let next_seq = cur
            .block
            .seq
            .checked_add(1)
            .ok_or(Boot1Error::SequenceOverflow)?;
        let blk = Boot1ControlBlock::new(flags, next_seq);
        let encoded = blk.encode();
        let mut f = self.open_rw()?;
        self.write_at_sync(&mut f, target.ctrl_offset(), &encoded)?;
        // Keep offset 0 stamped with valid "GLC1" magic if Slot A was still blank/uninitialized.
        if target == Boot1Slot::B && !cur.initialized {
            self.write_at_sync(&mut f, BOOT1_CTRL_A_OFFSET, &encoded)?;
        }
        Ok((target, blk))
    }

    /// Ensure offset `0x00000` has a valid `GLC1` control header (no-op if already initialized).
    pub fn ensure_control_initialized(
        &self,
        default_flags: u32,
    ) -> Result<Boot1ControlBlock, Boot1Error> {
        let cur = self.load_control()?;
        if cur.initialized {
            return Ok(cur.block);
        }
        let (_, blk) = self.save_control_flags(default_flags)?;
        Ok(blk)
    }

    fn read_vault_slot(
        &self,
        file: &mut File,
        slot: Boot1Slot,
    ) -> Result<(Boot1VaultHeader, Boot1VaultBundle), (bool, Boot1Error)> {
        let mut hdr_raw = [0u8; GLB1_HEADER_LEN];
        if let Err(e) = self.read_at(file, slot.vault_offset(), &mut hdr_raw) {
            return Err((false, e));
        }
        let blank = is_blank_bytes(&hdr_raw);
        let hdr = Boot1VaultHeader::decode(&hdr_raw).map_err(|e| (blank, e))?;
        let mut payload = vec![0u8; hdr.payload_len as usize];
        if let Err(e) = self.read_at(
            file,
            slot.vault_offset() + GLB1_HEADER_LEN as u64,
            &mut payload,
        ) {
            zeroize_bytes(&mut payload);
            return Err((false, e));
        }
        let calc_crc = crc32(&payload);
        if calc_crc != hdr.payload_crc32 {
            zeroize_bytes(&mut payload);
            return Err((
                false,
                Boot1Error::CorruptPayload(format!(
                    "GLB1 slot {:?} payload crc mismatch (stored=0x{:08x} calc=0x{calc_crc:08x})",
                    slot, hdr.payload_crc32
                )),
            ));
        }
        let parsed = serde_json::from_slice::<Boot1VaultBundle>(&payload);
        zeroize_bytes(&mut payload);
        let mut bundle = parsed.map_err(|e| {
            (
                false,
                Boot1Error::InvalidBundle(format!("GLB1 slot {:?} json decode: {e}", slot)),
            )
        })?;
        bundle.sanitize();
        bundle.validate().map_err(|e| (false, e))?;
        Ok((hdr, bundle))
    }

    /// Load the latest valid A/B `GLB1` vault slot (`0x01000` vs `0x11000`), strictly read-only.
    /// Automatically recovers from the untouched valid slot if the other slot was torn mid-write.
    pub fn load_vault(&self) -> Result<Boot1VaultLoad, Boot1Error> {
        let mut f = self.open_ro()?;
        let a = self.read_vault_slot(&mut f, Boot1Slot::A);
        let b = self.read_vault_slot(&mut f, Boot1Slot::B);

        match (a, b) {
            (Ok((ha, ba)), Ok((hb, bb))) => {
                if hb.seq > ha.seq {
                    Ok(Boot1VaultLoad {
                        active_slot: Some(Boot1Slot::B),
                        seq: hb.seq,
                        flags: hb.flags,
                        bundle: bb,
                        recovered_from_fallback: false,
                        warning: None,
                    })
                } else {
                    Ok(Boot1VaultLoad {
                        active_slot: Some(Boot1Slot::A),
                        seq: ha.seq,
                        flags: ha.flags,
                        bundle: ba,
                        recovered_from_fallback: false,
                        warning: None,
                    })
                }
            }
            (Ok((ha, ba)), Err((b_blank, b_err))) => Ok(Boot1VaultLoad {
                active_slot: Some(Boot1Slot::A),
                seq: ha.seq,
                flags: ha.flags,
                bundle: ba,
                recovered_from_fallback: !b_blank,
                warning: (!b_blank)
                    .then(|| format!("recovered Slot A after Slot B fault: {b_err}")),
            }),
            (Err((a_blank, a_err)), Ok((hb, bb))) => Ok(Boot1VaultLoad {
                active_slot: Some(Boot1Slot::B),
                seq: hb.seq,
                flags: hb.flags,
                bundle: bb,
                recovered_from_fallback: !a_blank,
                warning: (!a_blank)
                    .then(|| format!("recovered Slot B after Slot A fault: {a_err}")),
            }),
            (Err((a_blank, a_err)), Err((b_blank, b_err))) => Ok(Boot1VaultLoad {
                active_slot: None,
                seq: 0,
                flags: 0,
                bundle: Boot1VaultBundle::default(),
                recovered_from_fallback: false,
                warning: if a_blank && b_blank {
                    None
                } else {
                    Some(format!(
                        "both GLB1 slots unreadable (A: {a_err}; B: {b_err}); fell back to defaults"
                    ))
                },
            }),
        }
    }

    /// Atomically commit `bundle` to the INACTIVE `GLB1` A/B slot (`seq++`, payload-before-header
    /// + double `fsync()`). Guarantees zero corruption of the active slot on 12V power cut.
    pub fn save_vault(
        &self,
        bundle: &Boot1VaultBundle,
        flags: u32,
    ) -> Result<(Boot1Slot, u64), Boot1Error> {
        bundle.validate()?;
        let mut payload = serde_json::to_vec(bundle)
            .map_err(|e| Boot1Error::InvalidBundle(format!("serialize GLB1 bundle: {e}")))?;
        if payload.is_empty() || payload.len() > GLB1_MAX_PAYLOAD_LEN {
            let actual = payload.len();
            zeroize_bytes(&mut payload);
            return Err(Boot1Error::PayloadTooLarge {
                actual,
                max: GLB1_MAX_PAYLOAD_LEN,
            });
        }

        let cur = self.load_vault()?;
        let target = match cur.active_slot {
            None => Boot1Slot::A,
            Some(s) => s.other(),
        };
        let next_seq = cur.seq.checked_add(1).ok_or_else(|| {
            zeroize_bytes(&mut payload);
            Boot1Error::SequenceOverflow
        })?;
        let hdr = Boot1VaultHeader {
            version: GLB1_VERSION,
            seq: next_seq,
            payload_len: payload.len() as u32,
            payload_crc32: crc32(&payload),
            flags,
        };
        let hdr_bytes = hdr.encode();

        let mut f = match self.open_rw() {
            Ok(f) => f,
            Err(e) => {
                zeroize_bytes(&mut payload);
                return Err(e);
            }
        };

        // 1. Write payload FIRST + fsync() so a 12V yank mid-payload never makes a bogus header valid.
        let write_res = self
            .write_at_sync(
                &mut f,
                target.vault_offset() + GLB1_HEADER_LEN as u64,
                &payload,
            )
            .and_then(|()| {
                // 2. Commit 32-byte CRC32 header + fsync() to atomically publish the new slot!
                self.write_at_sync(&mut f, target.vault_offset(), &hdr_bytes)
            });
        zeroize_bytes(&mut payload);
        write_res?;

        // Ensure offset 0 carries valid "GLC1" magic for Layer-2 clean-canvas inspection.
        let _ = self.ensure_control_initialized(0)?;
        Ok((target, next_seq))
    }

    /// Save the warm Mesa shader cache directory (`shader_dir`) into the `GLM1` dynamic tail
    /// (`0x21000..end`, bounded to `min(512 KiB, boot1_size - 0x21000 - 32)`).
    pub fn save_shader_cache(
        &self,
        shader_dir: &Path,
        build_id: &str,
    ) -> Result<ShaderCacheOutcome, Boot1Error> {
        let cap = shader_payload_capacity(self.device_bytes)?;
        let (archive, file_count, truncated) = encode_shader_cache_dir(shader_dir, cap)?;
        if file_count == 0 {
            return Ok(ShaderCacheOutcome::Empty);
        }

        let prev_seq = self
            .read_shader_header_only()
            .ok()
            .map(|h| h.seq)
            .unwrap_or(0);
        let next_seq = prev_seq
            .checked_add(1)
            .ok_or(Boot1Error::SequenceOverflow)?;
        let hdr = Boot1ShaderHeader {
            version: GLM1_VERSION,
            payload_len: archive.len() as u32,
            payload_crc32: crc32(&archive),
            build_id_hash: shader_build_id_hash(build_id),
            seq: next_seq,
        };
        let hdr_bytes = hdr.encode();

        let mut f = self.open_rw()?;
        self.write_at_sync(
            &mut f,
            BOOT1_SHADER_OFFSET + GLM1_HEADER_LEN as u64,
            &archive,
        )?;
        self.write_at_sync(&mut f, BOOT1_SHADER_OFFSET, &hdr_bytes)?;
        let _ = self.ensure_control_initialized(0)?;
        Ok(ShaderCacheOutcome::Saved {
            seq: next_seq,
            file_count,
            archive_bytes: archive.len(),
            truncated_to_budget: truncated,
        })
    }

    fn read_shader_header_only(&self) -> Result<Boot1ShaderHeader, Boot1Error> {
        let cap = shader_payload_capacity(self.device_bytes)?;
        let mut f = self.open_ro()?;
        let mut hdr_raw = [0u8; GLM1_HEADER_LEN];
        self.read_at(&mut f, BOOT1_SHADER_OFFSET, &mut hdr_raw)?;
        Boot1ShaderHeader::decode(&hdr_raw, cap)
    }

    /// Restore the `GLM1` warm Mesa shader cache into `shader_dir`, strictly read-only on boot1.
    /// Rejects stale caches whose `build_id_hash` does not match `expected_build_id`, and ignores
    /// blank or corrupt shader regions gracefully (Mesa will recompile cleanly).
    pub fn restore_shader_cache(
        &self,
        shader_dir: &Path,
        expected_build_id: &str,
    ) -> Result<ShaderCacheOutcome, Boot1Error> {
        let cap = shader_payload_capacity(self.device_bytes)?;
        let mut f = self.open_ro()?;
        let mut hdr_raw = [0u8; GLM1_HEADER_LEN];
        self.read_at(&mut f, BOOT1_SHADER_OFFSET, &mut hdr_raw)?;
        if is_blank_bytes(&hdr_raw) {
            return Ok(ShaderCacheOutcome::Empty);
        }
        let hdr = match Boot1ShaderHeader::decode(&hdr_raw, cap) {
            Ok(h) => h,
            Err(e) => return Ok(ShaderCacheOutcome::CorruptIgnored(e.to_string())),
        };
        let expected_hash = shader_build_id_hash(expected_build_id);
        if hdr.build_id_hash != expected_hash {
            return Ok(ShaderCacheOutcome::BuildIdMismatch {
                stored_hash: hdr.build_id_hash,
                expected_hash,
            });
        }
        let mut payload = vec![0u8; hdr.payload_len as usize];
        self.read_at(
            &mut f,
            BOOT1_SHADER_OFFSET + GLM1_HEADER_LEN as u64,
            &mut payload,
        )?;
        let calc_crc = crc32(&payload);
        if calc_crc != hdr.payload_crc32 {
            return Ok(ShaderCacheOutcome::CorruptIgnored(format!(
                "GLM1 payload crc mismatch (stored=0x{:08x} calc=0x{calc_crc:08x})",
                hdr.payload_crc32
            )));
        }
        match restore_shader_cache_archive(&payload, shader_dir) {
            Ok((file_count, raw_bytes)) => Ok(ShaderCacheOutcome::Restored {
                seq: hdr.seq,
                file_count,
                raw_bytes,
            }),
            Err(e) => Ok(ShaderCacheOutcome::CorruptIgnored(e.to_string())),
        }
    }

    /// Execute a single fast, zero-write boot restore from `/dev/mmcblk0boot1`:
    /// restores BlueZ vault, CarPlay/HomeKit vault, `0600` Wi-Fi PSK, sanitized timezone,
    /// and `GLM1` Mesa 24.0.9 warm shader cache.
    #[allow(clippy::too_many_arguments)]
    pub fn restore_runtime(
        &self,
        bluez_dir: Option<&Path>,
        carplay_dir: Option<&Path>,
        wifi_psk_out: Option<&Path>,
        timezone_out: Option<&Path>,
        shader_dir: Option<&Path>,
        mesa_build_id: &str,
    ) -> Result<Boot1RestoreSummary, Boot1Error> {
        let ctrl = self.load_control()?;
        let vault = self.load_vault()?;

        let mut bluez_files_restored = 0usize;
        if let (Some(dir), Some(snap)) = (bluez_dir, vault.bundle.bluez_vault.as_ref()) {
            let binding = VaultBinding::bluez(dir);
            if let Ok((cnt, _)) = restore_snapshot_to_runtime_dir(snap, &binding) {
                bluez_files_restored = cnt;
            }
        }

        let mut carplay_files_restored = 0usize;
        if let (Some(dir), Some(snap)) = (carplay_dir, vault.bundle.carplay_vault.as_ref()) {
            let binding = VaultBinding::carplay_homekit(dir);
            if let Ok((cnt, _)) = restore_snapshot_to_runtime_dir(snap, &binding) {
                carplay_files_restored = cnt;
            }
        }

        let mut wifi_psk_restored = false;
        let effective_wifi_psk = vault.bundle.wifi_psk.as_deref().or(vault
            .bundle
            .pairings
            .wifi_wpa2_passphrase
            .as_deref());
        if let (Some(out), Some(psk)) = (wifi_psk_out, effective_wifi_psk)
            && validate_wpa2_passphrase(psk).is_ok()
            && let (Some(parent), Some(fname)) =
                (out.parent(), out.file_name().and_then(|s| s.to_str()))
        {
            let _ = fs::create_dir_all(parent);
            let mut line = format!("{psk}\n").into_bytes();
            let write_ok = atomic_write_file(parent, fname, &line, 0o600).is_ok();
            zeroize_bytes(&mut line);
            wifi_psk_restored = write_ok;
        }

        let mut timezone_restored = None;
        if let Some(tz_out) = timezone_out {
            let tz = sanitize_timezone(&vault.bundle.settings.display.timezone);
            if !tz.is_empty()
                && let (Some(parent), Some(fname)) =
                    (tz_out.parent(), tz_out.file_name().and_then(|s| s.to_str()))
            {
                let _ = fs::create_dir_all(parent);
                let line = format!("{tz}\n");
                if atomic_write_file(parent, fname, line.as_bytes(), 0o644).is_ok() {
                    timezone_restored = Some(tz);
                }
            }
        }

        let shader_cache = if let Some(sdir) = shader_dir {
            self.restore_shader_cache(sdir, mesa_build_id)?
        } else {
            ShaderCacheOutcome::Empty
        };

        Ok(Boot1RestoreSummary {
            device_bytes: self.device_bytes,
            vault_slot: vault.active_slot,
            vault_seq: vault.seq,
            vault_recovered_from_fallback: vault.recovered_from_fallback,
            control_flags: ctrl.block.flags,
            bluez_files_restored,
            carplay_files_restored,
            wifi_psk_restored,
            timezone_restored,
            shader_cache,
        })
    }

    /// Capture live runtime BlueZ/CarPlay vaults, merge into the current `GLB1` bundle
    /// (preserving settings/pairings/wifi_psk), and commit atomically to the inactive A/B slot.
    pub fn sync_runtime_vaults(
        &self,
        bluez_dir: Option<&Path>,
        carplay_dir: Option<&Path>,
        wifi_psk_override: Option<String>,
    ) -> Result<(Boot1Slot, u64), Boot1Error> {
        let mut cur = self.load_vault()?;
        if let Some(dir) = bluez_dir {
            let binding = VaultBinding::bluez(dir);
            if let Ok(Some(snap)) =
                capture_runtime_dir(&binding.kind, &binding.runtime_dir, binding.max_raw_bytes)
            {
                cur.bundle.bluez_vault = Some(snap);
            }
        }
        if let Some(dir) = carplay_dir {
            let binding = VaultBinding::carplay_homekit(dir);
            if let Ok(Some(snap)) =
                capture_runtime_dir(&binding.kind, &binding.runtime_dir, binding.max_raw_bytes)
            {
                cur.bundle.carplay_vault = Some(snap);
            }
        }
        if let Some(psk) = wifi_psk_override {
            validate_wpa2_passphrase(&psk)
                .map_err(|e| Boot1Error::InvalidBundle(format!("wifi_psk invalid: {e}")))?;
            cur.bundle.wifi_psk = Some(psk);
        }
        self.save_vault(&cur.bundle, cur.flags)
    }
}

fn is_blank_bytes(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b == 0x00) || bytes.iter().all(|&b| b == 0xff)
}

// ── Compact Zero-Dependency Mesa Shader Cache Archive (`GLM1`) ──────────────

fn collect_shader_files(
    root: &Path,
    rel_prefix: &str,
    depth: usize,
    out: &mut Vec<(String, u32, Vec<u8>)>,
    max_archive_bytes: usize,
    used_bytes: &mut usize,
    truncated: &mut bool,
) -> Result<(), Boot1Error> {
    if depth > GLM1_MAX_DEPTH {
        return Ok(());
    }
    let dir = if rel_prefix.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel_prefix)
    };
    let Ok(meta) = fs::symlink_metadata(&dir) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Ok(());
    }
    let Ok(rd) = fs::read_dir(&dir) else {
        return Ok(());
    };

    let mut names = Vec::new();
    for entry in rd.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    names.sort();

    for name in names {
        if out.len() >= GLM1_MAX_FILES {
            *truncated = true;
            return Ok(());
        }
        let rel = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };
        if validate_vault_rel_path(&rel).is_err() {
            continue;
        }
        let full = dir.join(&name);
        let Ok(emeta) = fs::symlink_metadata(&full) else {
            continue;
        };
        if emeta.file_type().is_symlink() {
            continue;
        }
        if emeta.file_type().is_dir() {
            collect_shader_files(
                root,
                &rel,
                depth + 1,
                out,
                max_archive_bytes,
                used_bytes,
                truncated,
            )?;
            continue;
        }
        if !emeta.file_type().is_file() {
            continue;
        }
        let rec_overhead = 2 + 4 + 4 + rel.len();
        let remaining = max_archive_bytes.saturating_sub(*used_bytes);
        if emeta.len() as usize + rec_overhead > remaining {
            *truncated = true;
            continue;
        }
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&full)
        else {
            continue;
        };
        let Ok(fmeta) = file.metadata() else {
            continue;
        };
        if !fmeta.file_type().is_file() {
            continue;
        }
        let max_file = remaining.saturating_sub(rec_overhead) as u64;
        let mut data = Vec::with_capacity((fmeta.len().min(max_file)) as usize);
        if file
            .take(max_file.saturating_add(1))
            .read_to_end(&mut data)
            .is_err()
        {
            continue;
        }
        if data.len() + rec_overhead > remaining {
            *truncated = true;
            continue;
        }
        let mode = (fmeta.mode() & 0o644) | 0o600;
        *used_bytes += rec_overhead + data.len();
        out.push((rel, mode, data));
    }
    Ok(())
}

/// Encode `shader_dir` into a bounded, deterministic, zero-external-dep binary archive.
pub fn encode_shader_cache_dir(
    shader_dir: &Path,
    max_archive_bytes: usize,
) -> Result<(Vec<u8>, usize, bool), Boot1Error> {
    if max_archive_bytes < 4 {
        return Err(Boot1Error::PayloadTooLarge {
            actual: 4,
            max: max_archive_bytes,
        });
    }
    let mut entries = Vec::new();
    let mut used = 4usize; // entry_count: u32
    let mut truncated = false;
    collect_shader_files(
        shader_dir,
        "",
        0,
        &mut entries,
        max_archive_bytes,
        &mut used,
        &mut truncated,
    )?;
    if entries.is_empty() {
        return Ok((Vec::new(), 0, false));
    }

    let mut buf = Vec::with_capacity(used);
    buf.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (rel, mode, data) in &entries {
        let path_bytes = rel.as_bytes();
        buf.extend_from_slice(&(path_bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(&mode.to_le_bytes());
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(path_bytes);
        buf.extend_from_slice(data);
    }
    Ok((buf, entries.len(), truncated))
}

/// Validate and unpack a `GLM1` shader cache archive into `shader_dir`, rejecting symlinks,
/// duplicate/colliding paths, and path traversal before writing any file.
pub fn restore_shader_cache_archive(
    archive: &[u8],
    shader_dir: &Path,
) -> Result<(usize, usize), Boot1Error> {
    if archive.len() < 4 {
        return Err(Boot1Error::CorruptPayload(
            "GLM1 archive < 4 bytes".to_string(),
        ));
    }
    let count = u32::from_le_bytes([archive[0], archive[1], archive[2], archive[3]]) as usize;
    if count == 0 || count > GLM1_MAX_FILES {
        return Err(Boot1Error::CorruptPayload(format!(
            "GLM1 archive entry count {count} out of bounds"
        )));
    }

    let mut pos = 4usize;
    let mut seen = BTreeSet::new();
    let mut decoded: Vec<(&str, u32, &[u8])> = Vec::with_capacity(count);
    let mut total_raw = 0usize;

    for _ in 0..count {
        if pos + 10 > archive.len() {
            return Err(Boot1Error::CorruptPayload(
                "GLM1 archive truncated at record header".to_string(),
            ));
        }
        let path_len = u16::from_le_bytes([archive[pos], archive[pos + 1]]) as usize;
        let mode = u32::from_le_bytes([
            archive[pos + 2],
            archive[pos + 3],
            archive[pos + 4],
            archive[pos + 5],
        ]);
        let data_len = u32::from_le_bytes([
            archive[pos + 6],
            archive[pos + 7],
            archive[pos + 8],
            archive[pos + 9],
        ]) as usize;
        pos += 10;

        let path_end = pos
            .checked_add(path_len)
            .ok_or_else(|| Boot1Error::CorruptPayload("GLM1 path_len overflow".to_string()))?;
        let data_end = path_end
            .checked_add(data_len)
            .ok_or_else(|| Boot1Error::CorruptPayload("GLM1 data_len overflow".to_string()))?;
        if data_end > archive.len() {
            return Err(Boot1Error::CorruptPayload(
                "GLM1 archive truncated inside record".to_string(),
            ));
        }
        let rel = std::str::from_utf8(&archive[pos..path_end])
            .map_err(|_| Boot1Error::CorruptPayload("GLM1 non-UTF8 path".to_string()))?;
        validate_vault_rel_path(rel)
            .map_err(|e| Boot1Error::CorruptPayload(format!("GLM1 invalid path `{rel}`: {e}")))?;
        if !seen.insert(rel.to_string()) {
            return Err(Boot1Error::CorruptPayload(format!(
                "GLM1 duplicate path `{rel}`"
            )));
        }
        let data = &archive[path_end..data_end];
        total_raw = total_raw.saturating_add(data.len());
        decoded.push((rel, (mode & 0o644) | 0o600, data));
        pos = data_end;
    }

    if pos != archive.len() {
        return Err(Boot1Error::CorruptPayload(format!(
            "GLM1 trailing bytes ({} unread)",
            archive.len() - pos
        )));
    }

    // Ensure root shader_dir exists and is not a symlink.
    match fs::symlink_metadata(shader_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(Boot1Error::SymlinkRejected(shader_dir.to_path_buf()));
            }
            if !meta.file_type().is_dir() {
                return Err(Boot1Error::Io {
                    path: shader_dir.to_path_buf(),
                    source: "shader_dir is not a directory".to_string(),
                });
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(shader_dir).map_err(|e| Boot1Error::Io {
                path: shader_dir.to_path_buf(),
                source: e.to_string(),
            })?;
        }
        Err(e) => {
            return Err(Boot1Error::Io {
                path: shader_dir.to_path_buf(),
                source: e.to_string(),
            });
        }
    }
    let _ = open_dir_nofollow(shader_dir, None).map_err(|e| Boot1Error::Io {
        path: shader_dir.to_path_buf(),
        source: e.to_string(),
    })?;

    for (rel, mode, data) in decoded {
        let mut target = shader_dir.to_path_buf();
        let segs: Vec<&str> = rel.split('/').collect();
        for dir_seg in &segs[..segs.len() - 1] {
            target.push(dir_seg);
            match fs::symlink_metadata(&target) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(Boot1Error::SymlinkRejected(target));
                    }
                    if !meta.file_type().is_dir() {
                        return Err(Boot1Error::Io {
                            path: target,
                            source: "shader cache parent is not a directory".to_string(),
                        });
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    DirBuilder::new()
                        .mode(0o755)
                        .create(&target)
                        .map_err(|e| Boot1Error::Io {
                            path: target.clone(),
                            source: e.to_string(),
                        })?;
                }
                Err(e) => {
                    return Err(Boot1Error::Io {
                        path: target,
                        source: e.to_string(),
                    });
                }
            }
        }
        let fname = segs[segs.len() - 1];
        let full = target.join(fname);
        if let Ok(meta) = fs::symlink_metadata(&full)
            && meta.file_type().is_symlink()
        {
            return Err(Boot1Error::SymlinkRejected(full));
        }
        atomic_write_file(&target, fname, data, mode).map_err(|e| Boot1Error::Io {
            path: full,
            source: e.to_string(),
        })?;
    }

    Ok((count, total_raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::PairedController;
    use std::os::unix::fs::symlink;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gl-boot1-test-{tag}-{}-{}",
            std::process::id(),
            crc32(tag.as_bytes())
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_blank_image(path: &Path, size: usize, fill: u8) {
        fs::write(path, vec![fill; size]).unwrap();
    }

    #[test]
    fn dynamic_sizing_supports_512k_1m_2m_and_rejects_under_512k() {
        let dir = temp_dir("sizing");
        let small = dir.join("small.img");
        make_blank_image(&small, 511 * 1024, 0x00);
        assert!(matches!(
            Boot1Store::open(&small, Boot1Policy::ExplicitImageFile),
            Err(Boot1Error::DeviceTooSmall { .. })
        ));

        for (name, sz, expected_shader_cap) in [
            ("512k.img", 512 * 1024, 512 * 1024 - 0x21000 - 32),
            ("1m.img", 1024 * 1024, GLM1_MAX_PAYLOAD_CAP),
            ("2m.img", 2 * 1024 * 1024, GLM1_MAX_PAYLOAD_CAP),
        ] {
            let p = dir.join(name);
            make_blank_image(&p, sz, 0x00);
            let store = Boot1Store::open(&p, Boot1Policy::ExplicitImageFile).unwrap();
            assert_eq!(store.device_bytes(), sz as u64);
            assert_eq!(store.shader_capacity(), expected_shader_cap);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hardware_policy_rejects_every_non_boot1_path_and_symlinks() {
        let dir = temp_dir("dev-guard");
        let img = dir.join("mmcblk0boot1");
        make_blank_image(&img, 1024 * 1024, 0x00);
        let link = dir.join("link-boot1");
        symlink(&img, &link).unwrap();

        // HardwareBoot1Only rejects regular files, symlinks, and every non-boot1 internal device.
        assert!(matches!(
            validate_boot1_device_path(&img, Boot1Policy::HardwareBoot1Only),
            Err(Boot1Error::ForbiddenDevice(_))
        ));
        assert!(matches!(
            validate_boot1_device_path(&link, Boot1Policy::HardwareBoot1Only),
            Err(Boot1Error::SymlinkRejected(_))
        ));
        assert!(matches!(
            validate_boot1_device_path(&link, Boot1Policy::ExplicitImageFile),
            Err(Boot1Error::SymlinkRejected(_))
        ));
        for forbidden in [
            "/dev/mmcblk0",
            "/dev/mmcblk0p1",
            "/dev/mmcblk0boot0",
            "/dev/mmcblk0rpmb",
            "/dev/mtd0",
            "/dev/ffx00",
            "/dev/sda4",
        ] {
            let res =
                validate_boot1_device_path(Path::new(forbidden), Boot1Policy::HardwareBoot1Only);
            assert!(res.is_err(), "{forbidden} MUST be rejected");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ab_atomic_vault_commits_alternate_slots_and_recovers_from_12v_torn_writes() {
        let dir = temp_dir("torn-write");
        let img = dir.join("boot1.img");
        make_blank_image(&img, 1024 * 1024, 0x00);
        let store = Boot1Store::open(&img, Boot1Policy::ExplicitImageFile).unwrap();

        // Blank image loads clean defaults with active_slot = None and zero warnings.
        let init = store.load_vault().unwrap();
        assert_eq!(init.active_slot, None);
        assert_eq!(init.seq, 0);
        assert!(!init.recovered_from_fallback);
        assert!(init.warning.is_none());

        // Commit #1 -> Slot A (seq 1) + stamps GLC1 at offset 0x00000.
        let mut b1 = Boot1VaultBundle::default();
        b1.settings.audio.media_volume = 33;
        b1.settings.display.timezone = "CST6CDT,M3.2.0,M11.1.0".to_string();
        b1.wifi_psk = Some("GreenlightTestPassphrase123!".to_string());
        b1.pairings
            .upsert_controller(PairedController {
                controller_id: "AA:BB:CC:DD:EE:01".to_string(),
                ltpk_hex: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                    .to_string(),
                device_name: Some("Driver iPhone".to_string()),
                bt_mac: Some("AA:BB:CC:DD:EE:01".to_string()),
                is_admin: true,
                paired_epoch_s: 1_700_000_000,
                last_seen_epoch_s: 1_700_000_000,
            })
            .unwrap();
        let (s1, seq1) = store.save_vault(&b1, 0).unwrap();
        assert_eq!(s1, Boot1Slot::A);
        assert_eq!(seq1, 1);

        // Verify offset 0x00000 carries exact "GLC1" magic for Layer-2 clean-canvas check!
        let mut magic0 = [0u8; 4];
        File::open(&img).unwrap().read_exact(&mut magic0).unwrap();
        assert_eq!(magic0, GLC1_MAGIC);

        // Commit #2 -> Slot B (seq 2).
        let mut b2 = b1.clone();
        b2.settings.audio.media_volume = 48;
        let (s2, seq2) = store
            .save_vault(&b2, GLC1_FLAG_FIRST_BOOT_USB_NOTICE)
            .unwrap();
        assert_eq!(s2, Boot1Slot::B);
        assert_eq!(seq2, 2);

        let loaded2 = store.load_vault().unwrap();
        assert_eq!(loaded2.active_slot, Some(Boot1Slot::B));
        assert_eq!(loaded2.seq, 2);
        assert_eq!(loaded2.bundle.settings.audio.media_volume, 48);
        assert!(!loaded2.recovered_from_fallback);

        // Fault Injection 1: Simulate 12V power cut mid-payload write to Slot B (flip 1 payload bit).
        {
            let mut raw = fs::read(&img).unwrap();
            raw[BOOT1_VAULT_B_OFFSET as usize + GLB1_HEADER_LEN + 10] ^= 0x80;
            fs::write(&img, raw).unwrap();
        }
        let rec1 = store.load_vault().unwrap();
        assert_eq!(rec1.active_slot, Some(Boot1Slot::A));
        assert_eq!(rec1.seq, 1);
        assert_eq!(rec1.bundle.settings.audio.media_volume, 33);
        assert!(rec1.recovered_from_fallback);

        // Fault Injection 2: Simulate torn header (zero half of Slot B header).
        {
            let mut raw = fs::read(&img).unwrap();
            for byte in
                &mut raw[BOOT1_VAULT_B_OFFSET as usize + 16..BOOT1_VAULT_B_OFFSET as usize + 32]
            {
                *byte = 0x00;
            }
            fs::write(&img, raw).unwrap();
        }
        let rec2 = store.load_vault().unwrap();
        assert_eq!(rec2.active_slot, Some(Boot1Slot::A));
        assert_eq!(rec2.seq, 1);
        assert!(rec2.recovered_from_fallback);

        // Next save overwrites torn Slot B with seq=2 cleanly!
        let mut b3 = b1.clone();
        b3.settings.audio.media_volume = 55;
        let (s3, seq3) = store.save_vault(&b3, 0).unwrap();
        assert_eq!(s3, Boot1Slot::B);
        assert_eq!(seq3, 2);
        let rec3 = store.load_vault().unwrap();
        assert_eq!(rec3.active_slot, Some(Boot1Slot::B));
        assert_eq!(rec3.bundle.settings.audio.media_volume, 55);
        assert!(!rec3.recovered_from_fallback);

        // Fault Injection 3: Corrupt BOTH slots -> graceful fallback to defaults without panic.
        {
            let mut raw = fs::read(&img).unwrap();
            raw[BOOT1_VAULT_A_OFFSET as usize + 31] ^= 0xff;
            raw[BOOT1_VAULT_B_OFFSET as usize + 31] ^= 0xff;
            fs::write(&img, raw).unwrap();
        }
        let both_bad = store.load_vault().unwrap();
        assert_eq!(both_bad.active_slot, None);
        assert!(both_bad.warning.is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn control_block_ab_mirror_and_shader_cache_roundtrip_and_build_id_invalidation() {
        let dir = temp_dir("ctrl-shader");
        let img = dir.join("boot1.img");
        make_blank_image(&img, 512 * 1024, 0xff); // 512 KiB minimum dynamic size!
        let store = Boot1Store::open(&img, Boot1Policy::ExplicitImageFile).unwrap();

        let (cs1, cb1) = store
            .save_control_flags(GLC1_FLAG_FIRST_BOOT_USB_NOTICE)
            .unwrap();
        assert_eq!(cs1, Boot1Slot::A);
        assert!(cb1.first_boot_usb_notice_pending());

        let (cs2, cb2) = store.save_control_flags(0).unwrap();
        assert_eq!(cs2, Boot1Slot::B);
        assert!(!cb2.first_boot_usb_notice_pending());

        // Corrupt control Slot B -> falls back to Slot A cleanly!
        {
            let mut raw = fs::read(&img).unwrap();
            raw[BOOT1_CTRL_B_OFFSET as usize + 23] ^= 0x01;
            fs::write(&img, raw).unwrap();
        }
        let ctrl_rec = store.load_control().unwrap();
        assert_eq!(ctrl_rec.active_slot, Some(Boot1Slot::A));
        assert!(ctrl_rec.block.first_boot_usb_notice_pending());
        assert!(ctrl_rec.recovered_from_fallback);

        // Mesa shader cache round-trip + symlink exclusion + build-id mismatch invalidation.
        let src_shaders = dir.join("mesa-src");
        fs::create_dir_all(src_shaders.join("ab")).unwrap();
        fs::write(src_shaders.join("ab/shader1.bin"), b"GC2000_SHADER_BLOB_1").unwrap();
        fs::write(src_shaders.join("index"), b"MESA_INDEX_DATA").unwrap();
        symlink("/etc/passwd", src_shaders.join("evil-link")).unwrap();

        let saved = store
            .save_shader_cache(&src_shaders, DEFAULT_MESA_BUILD_ID)
            .unwrap();
        assert!(matches!(
            saved,
            ShaderCacheOutcome::Saved {
                seq: 1,
                file_count: 2,
                truncated_to_budget: false,
                ..
            }
        ));

        // Different Mesa build ID rejects stale shader cache cleanly.
        let dst_mismatch = dir.join("mesa-dst-mismatch");
        assert!(matches!(
            store
                .restore_shader_cache(&dst_mismatch, "mesa-25.0.0-etnaviv")
                .unwrap(),
            ShaderCacheOutcome::BuildIdMismatch { .. }
        ));
        assert!(!dst_mismatch.exists());

        // Matching Mesa build ID restores exact files without symlinks!
        let dst_ok = dir.join("mesa-dst-ok");
        assert!(matches!(
            store
                .restore_shader_cache(&dst_ok, DEFAULT_MESA_BUILD_ID)
                .unwrap(),
            ShaderCacheOutcome::Restored {
                seq: 1,
                file_count: 2,
                ..
            }
        ));
        assert_eq!(
            fs::read(dst_ok.join("ab/shader1.bin")).unwrap(),
            b"GC2000_SHADER_BLOB_1"
        );
        assert_eq!(fs::read(dst_ok.join("index")).unwrap(), b"MESA_INDEX_DATA");
        assert!(!dst_ok.join("evil-link").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_boot1_runtime_sync_and_zero_write_restore_preserves_vaults_psk_tz_and_shaders() {
        let dir = temp_dir("runtime-e2e");
        let img = dir.join("boot1.img");
        make_blank_image(&img, 1024 * 1024, 0x00);
        let store = Boot1Store::open(&img, Boot1Policy::ExplicitImageFile).unwrap();

        let src_bt = dir.join("src-bt");
        fs::create_dir_all(src_bt.join("AA:BB:CC:DD:EE:FF/11:22:33:44:55:66")).unwrap();
        fs::write(
            src_bt.join("AA:BB:CC:DD:EE:FF/11:22:33:44:55:66/info"),
            b"[LinkKey]\nKey=0123456789ABCDEF\n",
        )
        .unwrap();
        let src_cp = dir.join("src-cp");
        fs::create_dir_all(&src_cp).unwrap();
        fs::write(src_cp.join("homekit.bin"), b"HAP_ACCESSORY_KEYS").unwrap();
        let src_sh = dir.join("src-shaders");
        fs::create_dir_all(&src_sh).unwrap();
        fs::write(src_sh.join("f0.bin"), b"SHDR").unwrap();

        let _ = store
            .sync_runtime_vaults(
                Some(&src_bt),
                Some(&src_cp),
                Some("CarPlayZeroSdKey98765!".to_string()),
            )
            .unwrap();
        let _ = store
            .save_shader_cache(&src_sh, DEFAULT_MESA_BUILD_ID)
            .unwrap();

        // Restore into brand-new clean runtime dirs (simulating cold T=0.15s tmpfs boot).
        let dst_bt = dir.join("dst-bt");
        let dst_cp = dir.join("dst-cp");
        let dst_psk = dir.join("run/wifi-psk");
        let dst_tz = dir.join("run/timezone");
        let dst_sh = dir.join("dst-shaders");

        let summary = store
            .restore_runtime(
                Some(&dst_bt),
                Some(&dst_cp),
                Some(&dst_psk),
                Some(&dst_tz),
                Some(&dst_sh),
                DEFAULT_MESA_BUILD_ID,
            )
            .unwrap();
        assert_eq!(summary.vault_slot, Some(Boot1Slot::A));
        assert_eq!(summary.vault_seq, 1);
        assert_eq!(summary.bluez_files_restored, 1);
        assert_eq!(summary.carplay_files_restored, 1);
        assert!(summary.wifi_psk_restored);
        assert!(summary.timezone_restored.is_some());
        assert!(matches!(
            summary.shader_cache,
            ShaderCacheOutcome::Restored { file_count: 1, .. }
        ));
        assert_eq!(
            fs::read_to_string(&dst_psk).unwrap().trim(),
            "CarPlayZeroSdKey98765!"
        );
        assert_eq!(
            fs::read(dst_cp.join("homekit.bin")).unwrap(),
            b"HAP_ACCESSORY_KEYS"
        );
        assert_eq!(fs::read(dst_sh.join("f0.bin")).unwrap(), b"SHDR");

        // P2-2: restore_runtime falls back to pairings.wifi_wpa2_passphrase when bundle.wifi_psk is None.
        let mut fallback_bundle = Boot1VaultBundle::default();
        fallback_bundle.wifi_psk = None;
        fallback_bundle.pairings.wifi_wpa2_passphrase =
            Some("FallbackPairingsPsk2026!".to_string());
        store.save_vault(&fallback_bundle, 0).unwrap();
        let dst_psk_fb = dir.join("dst_psk_fallback");
        let fb_summary = store
            .restore_runtime(
                None,
                None,
                Some(&dst_psk_fb),
                None,
                None,
                DEFAULT_MESA_BUILD_ID,
            )
            .unwrap();
        assert!(fb_summary.wifi_psk_restored);
        assert_eq!(
            fs::read_to_string(&dst_psk_fb).unwrap().trim(),
            "FallbackPairingsPsk2026!"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shader_archive_rejects_traversal_and_duplicate_paths_fail_closed() {
        let dir = temp_dir("shader-adv");
        let dst = dir.join("out");
        let mut bad = Vec::new();
        bad.extend_from_slice(&1u32.to_le_bytes());
        let rel = b"../escape";
        bad.extend_from_slice(&(rel.len() as u16).to_le_bytes());
        bad.extend_from_slice(&0o600u32.to_le_bytes());
        bad.extend_from_slice(&3u32.to_le_bytes());
        bad.extend_from_slice(rel);
        bad.extend_from_slice(b"abc");
        assert!(restore_shader_cache_archive(&bad, &dst).is_err());
        assert!(!dst.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
