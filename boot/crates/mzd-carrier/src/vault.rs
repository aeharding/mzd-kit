// SPDX-License-Identifier: GPL-3.0-or-later
//! `<8 KiB` RAM Vault Handoff ABI (`GLV1`, physical `0x37ff2000..0x37ff3fff`) (#45).
//!
//! Bridges Greenlight OS pairing secrets & runtime bootstrap metadata across the Stock 3.0.35 ->
//! Linux 7 soft-kexec boundary so Linux 7 `/init` launches `hostapd`, `bluetoothd`, and
//! `greenlight-carplay-rx` immediately at `T = 0.5 s` with **ZERO `/dev/sda4` USB wait**:
//!
//! - Physical address: `0x37ff_2000` (`8,192 B` = `0x2000`, inside Stock 3.0.35's `galcore`
//!   carveout right after `0x37ff_0000` trampoline & `0x37ff_1000` `"GLKX"`/`"GLK2"` header,
//!   and protected on Linux 7 via `/reserved-memory/greenlight-vault@37ff2000 { no-map; }`).
//! - Wire format (`GLV1`, little-endian, max `8,192 B`):
//!   - `[0..4]`   `magic`       = `0x3156_4c47` (`b"GLV1"`)
//!   - `[4..6]`   `version`     = `1u16`
//!   - `[6..8]`   `entry_count` = `u16` (`<= 128`)
//!   - `[8..12]`  `payload_len` = `u32` (`<= 8,176`)
//!   - `[12..16]` `crc32`       = `u32` (IEEE 802.3 CRC32 over `header[0..12] || payload`)
//!   - Followed by `entry_count` TLV records inside `payload[0..payload_len]`:
//!     - `[0]`     `kind: u8` (`1=WiFiPsk`, `2=BluezFile`, `3=CarPlayHomeKitFile`, `4=Timezone`, `5=LastBtMac`)
//!     - `[1]`     `flags: u8` (reserved `0`)
//!     - `[2..4]`  `mode: u16` (POSIX mode bits, clamped on unpack)
//!     - `[4..6]`  `path_len: u16`
//!     - `[6..8]`  `data_len: u16`
//!     - `path[path_len]` (UTF-8 relative path for kinds `2`/`3`; empty for `1`/`4`/`5`)
//!     - `data[data_len]` (raw payload bytes)
//!
//! Security & fail-closed invariants:
//! - Zero external crates (`std` + `libc` only).
//! - Secret buffers are scrubbed with `write_volatile` + `compiler_fence` on `Drop` and redacted
//!   in `Debug` (keys/passphrases are never logged).
//! - All unpacked paths are strictly validated via `validate_vault_rel_path` (allowing POSIX
//!   BlueZ MAC colons while rejecting traversal/symlinks/control chars) and written atomically
//!   using `O_NOFOLLOW | O_CLOEXEC` with owner-only `0600`/`0700` permissions for secrets.
//! - After unpacking into tmpfs, `vault-unpack --scrub` immediately zeroes `0x37ff2000..0x37ff3fff`
//!   so key material never lingers in DDR3.
//! - Note: Direct `"/dev/mem"` access is isolated strictly inside `platform.rs` (`AGENTS.md` #4).

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering, compiler_fence};

/// Physical base address of the 8 KiB RAM vault handoff slot inside Stock 3.0.35's `galcore`
/// carveout (`0x37ff_2000..0x37ff_4000`, right after trampoline `0x37ff_0000` & header `0x37ff_1000`).
pub const PHYS_VAULT: u64 = 0x37ff_2000;

/// Total reserved RAM size for the vault handoff region (8 KiB).
pub const MAX_VAULT_HANDOFF_BYTES: usize = 8 * 1024;

/// Fixed 16-byte `GLV1` binary header size.
pub const VAULT_HEADER_LEN: usize = 16;

/// Maximum TLV payload bytes following the 16-byte header (`8,176 B`).
pub const MAX_VAULT_PAYLOAD_BYTES: usize = MAX_VAULT_HANDOFF_BYTES - VAULT_HEADER_LEN;

/// Maximum TLV entries permitted in a single `GLV1` vault blob.
pub const MAX_VAULT_ENTRY_COUNT: usize = 128;

/// Maximum relative path byte length per TLV entry.
pub const MAX_VAULT_PATH_LEN: usize = 192;

/// Little-endian magic `"GLV1"` (`0x31564c47`).
pub const VAULT_MAGIC: u32 = u32::from_le_bytes(*b"GLV1");

/// `GLV1` schema version.
pub const VAULT_VERSION: u16 = 1;

/// Default filename for the pre-packed `<8 KiB` `GLV1` vault cache on FAT32 `CMUBOOT`.
pub const DEFAULT_VAULT_CACHE_FILENAME: &str = "mzd-vault.bin";

/// Legacy filename accepted read-only as a migration fallback when `mzd-vault.bin` is absent.
pub const LEGACY_VAULT_CACHE_FILENAME: &str = "greenlight-vault.bin";

/// Maximum size of a `GLP1` persisted vault/settings file read during `vault-pack` (512 KiB).
const MAX_SOURCE_GLP1_BYTES: u64 = 512 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Standard IEEE 802.3 CRC32 (matches `greenlight-persist`).
pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    crc32_update(0xffff_ffffu32, bytes) ^ 0xffff_ffffu32
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320u32 & mask);
        }
    }
    crc
}

/// Scrub a mutable byte slice in place with volatile writes so the compiler cannot elide it.
pub fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Typed TLV record kind inside a `GLV1` RAM vault handoff blob.
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum VaultEntryKind {
    /// Per-car WPA2-PSK passphrase (`8..=63` printable ASCII) -> `/run/greenlight/wifi-psk` (`0600`).
    WiFiPsk = 1,
    /// Relative file under `/var/lib/bluetooth` (`0600`/`0700`).
    BluezFile = 2,
    /// Relative file under `/var/lib/greenlight/carplay` (`0600`/`0700`).
    CarPlayHomeKitFile = 3,
    /// Validated POSIX TZ string -> `/run/greenlight/timezone` (`0644`).
    Timezone = 4,
    /// Last-paired iPhone Bluetooth MAC (`XX:XX:XX:XX:XX:XX`) -> `/run/greenlight/last-bt-mac`
    /// AND `/var/lib/greenlight/carplay/bt-last.txt` (`0644`).
    LastBtMac = 5,
}

impl VaultEntryKind {
    pub fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::WiFiPsk),
            2 => Some(Self::BluezFile),
            3 => Some(Self::CarPlayHomeKitFile),
            4 => Some(Self::Timezone),
            5 => Some(Self::LastBtMac),
            _ => None,
        }
    }

    pub fn requires_path(self) -> bool {
        matches!(self, Self::BluezFile | Self::CarPlayHomeKitFile)
    }

    pub fn is_secret(self) -> bool {
        matches!(
            self,
            Self::WiFiPsk | Self::BluezFile | Self::CarPlayHomeKitFile
        )
    }
}

/// Single validated record inside a [`VaultBundle`].
///
/// Redacts `data` in [`fmt::Debug`] and zeroes `data` on [`Drop`].
#[derive(Clone, PartialEq, Eq)]
pub struct VaultEntry {
    pub kind: VaultEntryKind,
    pub mode: u16,
    pub rel_path: String,
    pub data: Vec<u8>,
}

impl fmt::Debug for VaultEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultEntry")
            .field("kind", &self.kind)
            .field("mode", &format_args!("{:#o}", self.mode))
            .field("rel_path", &self.rel_path)
            .field("data", &format_args!("<redacted len={}>", self.data.len()))
            .finish()
    }
}

impl Drop for VaultEntry {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.data);
    }
}

/// Decoded or staged `GLV1` `<8 KiB` RAM vault handoff bundle.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct VaultBundle {
    pub entries: Vec<VaultEntry>,
}

impl fmt::Debug for VaultBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultBundle")
            .field("entry_count", &self.entries.len())
            .field("entries", &self.entries)
            .finish()
    }
}

/// Structured error for `GLV1` encode/decode/pack/unpack operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultHandoffError {
    EmptySlot,
    InvalidMagic(u32),
    UnsupportedVersion(u16),
    Truncated(String),
    CrcMismatch { expected: u32, actual: u32 },
    Overflow { needed: usize, max: usize },
    InvalidEntry(String),
    RefusedEmpty(String),
    RefusedClobber(String),
    Io(String),
}

impl fmt::Display for VaultHandoffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySlot => write!(f, "vault handoff slot is empty (all zeros)"),
            Self::InvalidMagic(m) => write!(
                f,
                "invalid vault handoff magic 0x{m:08x} (expected GLV1 0x{VAULT_MAGIC:08x})"
            ),
            Self::UnsupportedVersion(v) => {
                write!(
                    f,
                    "unsupported vault handoff version {v} (expected {VAULT_VERSION})"
                )
            }
            Self::Truncated(s) => write!(f, "truncated vault handoff buffer: {s}"),
            Self::CrcMismatch { expected, actual } => write!(
                f,
                "vault handoff CRC32 mismatch: expected 0x{expected:08x}, got 0x{actual:08x}"
            ),
            Self::Overflow { needed, max } => {
                write!(
                    f,
                    "vault handoff exceeds 8 KiB budget ({needed} > {max} bytes)"
                )
            }
            Self::InvalidEntry(s) => write!(f, "invalid vault entry: {s}"),
            Self::RefusedEmpty(s) => write!(f, "refusing to write empty vault: {s}"),
            Self::RefusedClobber(s) => write!(f, "refusing to clobber populated vault: {s}"),
            Self::Io(s) => write!(f, "vault I/O error: {s}"),
        }
    }
}

impl std::error::Error for VaultHandoffError {}

/// Validate a WPA2-PSK passphrase (`8..=63` printable non-whitespace ASCII).
pub fn validate_wifi_psk(psk: &str) -> Result<(), VaultHandoffError> {
    if !(8..=63).contains(&psk.len()) {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "wifi_psk length {} outside 8..=63",
            psk.len()
        )));
    }
    if !psk.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(VaultHandoffError::InvalidEntry(
            "wifi_psk contains non-printable or whitespace byte".to_string(),
        ));
    }
    Ok(())
}

/// Validate a POSIX TZ string (`1..=64` safe TZ characters, no path traversal or leading `/`).
pub fn validate_posix_tz(tz: &str) -> Result<(), VaultHandoffError> {
    if tz.is_empty() || tz.len() > 64 {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "timezone length {} outside 1..=64",
            tz.len()
        )));
    }
    if tz.starts_with('/') || tz.starts_with('-') || tz.contains("..") {
        return Err(VaultHandoffError::InvalidEntry(
            "timezone contains forbidden prefix or traversal".to_string(),
        ));
    }
    if !tz.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b',' | b'.' | b':' | b'/' | b'-')
    }) {
        return Err(VaultHandoffError::InvalidEntry(
            "timezone contains invalid character".to_string(),
        ));
    }
    Ok(())
}

/// Validate a Bluetooth MAC (`XX:XX:XX:XX:XX:XX`, non-zero, non-broadcast) and normalize uppercase.
pub fn validate_and_normalize_bt_mac(raw: &str) -> Result<String, VaultHandoffError> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() != 17 {
        return Err(VaultHandoffError::InvalidEntry(
            "bt_mac must be 17 chars (XX:XX:XX:XX:XX:XX)".to_string(),
        ));
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if idx % 3 == 2 {
            if b != b':' {
                return Err(VaultHandoffError::InvalidEntry(
                    "bt_mac missing colon separator".to_string(),
                ));
            }
        } else if !b.is_ascii_hexdigit() {
            return Err(VaultHandoffError::InvalidEntry(
                "bt_mac contains non-hex digit".to_string(),
            ));
        }
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper == "00:00:00:00:00:00" || upper == "FF:FF:FF:FF:FF:FF" {
        return Err(VaultHandoffError::InvalidEntry(
            "bt_mac must not be all-zero or broadcast".to_string(),
        ));
    }
    Ok(upper)
}

fn validate_entry(entry: &VaultEntry) -> Result<(), VaultHandoffError> {
    if entry.kind.requires_path() {
        if entry.rel_path.is_empty() || entry.rel_path.len() > MAX_VAULT_PATH_LEN {
            return Err(VaultHandoffError::InvalidEntry(format!(
                "{:?} rel_path length {} outside 1..={MAX_VAULT_PATH_LEN}",
                entry.kind,
                entry.rel_path.len()
            )));
        }
        validate_vault_rel_path(&entry.rel_path)?;
    } else if !entry.rel_path.is_empty() {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "{:?} must have empty rel_path",
            entry.kind
        )));
    }

    match entry.kind {
        VaultEntryKind::WiFiPsk => {
            let s = std::str::from_utf8(&entry.data).map_err(|_| {
                VaultHandoffError::InvalidEntry("wifi_psk is not UTF-8".to_string())
            })?;
            validate_wifi_psk(s)?;
        }
        VaultEntryKind::Timezone => {
            let s = std::str::from_utf8(&entry.data).map_err(|_| {
                VaultHandoffError::InvalidEntry("timezone is not UTF-8".to_string())
            })?;
            validate_posix_tz(s)?;
        }
        VaultEntryKind::LastBtMac => {
            let s = std::str::from_utf8(&entry.data).map_err(|_| {
                VaultHandoffError::InvalidEntry("last_bt_mac is not UTF-8".to_string())
            })?;
            let _ = validate_and_normalize_bt_mac(s)?;
        }
        VaultEntryKind::BluezFile | VaultEntryKind::CarPlayHomeKitFile => {
            if entry.data.len() > MAX_VAULT_PAYLOAD_BYTES {
                return Err(VaultHandoffError::Overflow {
                    needed: entry.data.len(),
                    max: MAX_VAULT_PAYLOAD_BYTES,
                });
            }
        }
    }
    Ok(())
}

impl VaultBundle {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Count `(bluez_files, carplay_files)` pairing entries in this bundle.
    pub fn pairing_file_counts(&self) -> (usize, usize) {
        let mut bluez = 0usize;
        let mut carplay = 0usize;
        for e in &self.entries {
            match e.kind {
                VaultEntryKind::BluezFile => bluez += 1,
                VaultEntryKind::CarPlayHomeKitFile => carplay += 1,
                _ => {}
            }
        }
        (bluez, carplay)
    }

    /// Return `true` iff this bundle carries a validated `WiFiPsk` entry.
    pub fn has_wifi_psk(&self) -> bool {
        self.entries
            .iter()
            .any(|e| e.kind == VaultEntryKind::WiFiPsk)
    }

    /// Encode this bundle into a bounded `GLV1` binary buffer (`<= 8,192 B`).
    pub fn encode(&self) -> Result<Vec<u8>, VaultHandoffError> {
        if self.entries.len() > MAX_VAULT_ENTRY_COUNT {
            return Err(VaultHandoffError::Overflow {
                needed: self.entries.len(),
                max: MAX_VAULT_ENTRY_COUNT,
            });
        }
        let mut payload = Vec::new();
        for entry in &self.entries {
            validate_entry(entry)?;
            let path_bytes = entry.rel_path.as_bytes();
            let path_len = u16::try_from(path_bytes.len()).map_err(|_| {
                VaultHandoffError::InvalidEntry("entry path exceeds u16".to_string())
            })?;
            let data_len =
                u16::try_from(entry.data.len()).map_err(|_| VaultHandoffError::Overflow {
                    needed: entry.data.len(),
                    max: MAX_VAULT_PAYLOAD_BYTES,
                })?;
            let needed = payload
                .len()
                .saturating_add(8)
                .saturating_add(path_bytes.len())
                .saturating_add(entry.data.len());
            if needed > MAX_VAULT_PAYLOAD_BYTES {
                zeroize_bytes(&mut payload);
                return Err(VaultHandoffError::Overflow {
                    needed: needed + VAULT_HEADER_LEN,
                    max: MAX_VAULT_HANDOFF_BYTES,
                });
            }
            payload.push(entry.kind as u8);
            payload.push(0u8); // flags
            payload.extend_from_slice(&(entry.mode & 0o777).to_le_bytes());
            payload.extend_from_slice(&path_len.to_le_bytes());
            payload.extend_from_slice(&data_len.to_le_bytes());
            payload.extend_from_slice(path_bytes);
            payload.extend_from_slice(&entry.data);
        }

        let total_len = VAULT_HEADER_LEN + payload.len();
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&VAULT_MAGIC.to_le_bytes());
        out.extend_from_slice(&VAULT_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        let crc = crc32_update(crc32_update(0xffff_ffffu32, &out[..12]), &payload) ^ 0xffff_ffffu32;
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&payload);
        zeroize_bytes(&mut payload);
        Ok(out)
    }

    /// Decode and strictly verify a `GLV1` binary buffer (e.g. read from physical `0x37ff2000`
    /// or `CMUBOOT/greenlight-vault.bin`).
    pub fn decode(raw: &[u8]) -> Result<Self, VaultHandoffError> {
        if raw.len() < VAULT_HEADER_LEN {
            return Err(VaultHandoffError::Truncated(format!(
                "buffer {} < {VAULT_HEADER_LEN} bytes",
                raw.len()
            )));
        }
        let magic = u32::from_le_bytes(raw[0..4].try_into().unwrap());
        if magic == 0 {
            return Err(VaultHandoffError::EmptySlot);
        }
        if magic != VAULT_MAGIC {
            return Err(VaultHandoffError::InvalidMagic(magic));
        }
        let version = u16::from_le_bytes(raw[4..6].try_into().unwrap());
        if version != VAULT_VERSION {
            return Err(VaultHandoffError::UnsupportedVersion(version));
        }
        let entry_count = u16::from_le_bytes(raw[6..8].try_into().unwrap()) as usize;
        if entry_count > MAX_VAULT_ENTRY_COUNT {
            return Err(VaultHandoffError::Overflow {
                needed: entry_count,
                max: MAX_VAULT_ENTRY_COUNT,
            });
        }
        let payload_len = u32::from_le_bytes(raw[8..12].try_into().unwrap()) as usize;
        if payload_len > MAX_VAULT_PAYLOAD_BYTES {
            return Err(VaultHandoffError::Overflow {
                needed: payload_len + VAULT_HEADER_LEN,
                max: MAX_VAULT_HANDOFF_BYTES,
            });
        }
        if raw.len() < VAULT_HEADER_LEN + payload_len {
            return Err(VaultHandoffError::Truncated(format!(
                "declared payload_len={payload_len}, buffer has {}",
                raw.len() - VAULT_HEADER_LEN
            )));
        }
        let expected_crc = u32::from_le_bytes(raw[12..16].try_into().unwrap());
        let payload = &raw[VAULT_HEADER_LEN..VAULT_HEADER_LEN + payload_len];
        let actual_crc =
            crc32_update(crc32_update(0xffff_ffffu32, &raw[..12]), payload) ^ 0xffff_ffffu32;
        if actual_crc != expected_crc {
            return Err(VaultHandoffError::CrcMismatch {
                expected: expected_crc,
                actual: actual_crc,
            });
        }

        let mut entries = Vec::with_capacity(entry_count);
        let mut pos = 0usize;
        for idx in 0..entry_count {
            if pos + 8 > payload.len() {
                return Err(VaultHandoffError::Truncated(format!(
                    "entry {idx} header truncated at offset {pos}"
                )));
            }
            let kind = VaultEntryKind::from_u8(payload[pos]).ok_or_else(|| {
                VaultHandoffError::InvalidEntry(format!(
                    "unknown entry kind {} at index {idx}",
                    payload[pos]
                ))
            })?;
            let flags = payload[pos + 1];
            if flags != 0 {
                return Err(VaultHandoffError::InvalidEntry(format!(
                    "unsupported entry flags 0x{flags:02x} at index {idx}"
                )));
            }
            let mode = u16::from_le_bytes(payload[pos + 2..pos + 4].try_into().unwrap()) & 0o777;
            let path_len =
                u16::from_le_bytes(payload[pos + 4..pos + 6].try_into().unwrap()) as usize;
            let data_len =
                u16::from_le_bytes(payload[pos + 6..pos + 8].try_into().unwrap()) as usize;
            pos += 8;
            if pos + path_len + data_len > payload.len() {
                return Err(VaultHandoffError::Truncated(format!(
                    "entry {idx} body exceeds payload_len"
                )));
            }
            let rel_path = std::str::from_utf8(&payload[pos..pos + path_len])
                .map_err(|_| {
                    VaultHandoffError::InvalidEntry(format!("entry {idx} path is not UTF-8"))
                })?
                .to_string();
            pos += path_len;
            let data = payload[pos..pos + data_len].to_vec();
            pos += data_len;
            let entry = VaultEntry {
                kind,
                mode,
                rel_path,
                data,
            };
            validate_entry(&entry)?;
            entries.push(entry);
        }
        if pos != payload.len() {
            return Err(VaultHandoffError::InvalidEntry(format!(
                "trailing {} unparsed bytes in vault payload",
                payload.len() - pos
            )));
        }

        Ok(Self { entries })
    }
}

/// Destination root paths used by [`unpack_bundle_to_roots`].
#[derive(Debug, Clone)]
pub struct VaultUnpackPaths {
    pub run_dir: PathBuf,
    pub bluez_dir: PathBuf,
    pub carplay_dir: PathBuf,
}

impl Default for VaultUnpackPaths {
    fn default() -> Self {
        Self {
            run_dir: PathBuf::from("/run/mzd-init"),
            bluez_dir: PathBuf::from("/var/lib/bluetooth"),
            carplay_dir: PathBuf::from("/var/lib/greenlight/carplay"),
        }
    }
}

/// Summary emitted after unpacking a validated `GLV1` bundle into tmpfs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VaultUnpackSummary {
    pub entries: usize,
    pub wifi_psk: bool,
    pub bluez_files: usize,
    pub carplay_files: usize,
    pub timezone: bool,
    pub last_bt_mac: bool,
}

/// Unpack a validated [`VaultBundle`] atomically into runtime tmpfs directories and create the
/// `/run/greenlight/vault-unpacked` readiness marker.
pub fn unpack_bundle_to_roots(
    bundle: &VaultBundle,
    roots: &VaultUnpackPaths,
) -> Result<VaultUnpackSummary, VaultHandoffError> {
    let mut summary = VaultUnpackSummary::default();

    for entry in &bundle.entries {
        validate_entry(entry)?;
        match entry.kind {
            VaultEntryKind::WiFiPsk => {
                ensure_dir_nofollow(&roots.run_dir, 0o755)?;
                let mut content = entry.data.clone();
                content.push(b'\n');
                let res = atomic_write_nofollow(&roots.run_dir.join("wifi-psk"), &content, 0o600);
                zeroize_bytes(&mut content);
                res?;
                summary.wifi_psk = true;
            }
            VaultEntryKind::BluezFile => {
                validate_vault_rel_path(&entry.rel_path)?;
                let mode = u32::from((entry.mode & 0o600) | 0o400);
                write_relative_secret_file(
                    &roots.bluez_dir,
                    &entry.rel_path,
                    &entry.data,
                    mode,
                    0o700,
                )?;
                summary.bluez_files += 1;
            }
            VaultEntryKind::CarPlayHomeKitFile => {
                validate_vault_rel_path(&entry.rel_path)?;
                let mode = u32::from((entry.mode & 0o600) | 0o400);
                write_relative_secret_file(
                    &roots.carplay_dir,
                    &entry.rel_path,
                    &entry.data,
                    mode,
                    0o700,
                )?;
                summary.carplay_files += 1;
            }
            VaultEntryKind::Timezone => {
                ensure_dir_nofollow(&roots.run_dir, 0o755)?;
                let mut content = entry.data.clone();
                content.push(b'\n');
                atomic_write_nofollow(&roots.run_dir.join("timezone"), &content, 0o644)?;
                summary.timezone = true;
            }
            VaultEntryKind::LastBtMac => {
                let norm = validate_and_normalize_bt_mac(
                    std::str::from_utf8(&entry.data).unwrap_or_default(),
                )?;
                let mut line = norm.into_bytes();
                line.push(b'\n');
                ensure_dir_nofollow(&roots.run_dir, 0o755)?;
                atomic_write_nofollow(&roots.run_dir.join("last-bt-mac"), &line, 0o644)?;
                ensure_dir_nofollow(&roots.carplay_dir, 0o700)?;
                atomic_write_nofollow(&roots.carplay_dir.join("bt-last.txt"), &line, 0o644)?;
                summary.last_bt_mac = true;
            }
        }
        summary.entries += 1;
    }

    ensure_dir_nofollow(&roots.run_dir, 0o755)?;
    let marker = format!(
        "entries={} wifi_psk={} bluez_files={} carplay_files={} timezone={} last_bt_mac={}\n",
        summary.entries,
        usize::from(summary.wifi_psk),
        summary.bluez_files,
        summary.carplay_files,
        usize::from(summary.timezone),
        usize::from(summary.last_bt_mac),
    );
    atomic_write_nofollow(
        &roots.run_dir.join("vault-unpacked"),
        marker.as_bytes(),
        0o644,
    )?;
    Ok(summary)
}

fn ensure_dir_nofollow(dir: &Path, mode: u32) -> Result<(), VaultHandoffError> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(VaultHandoffError::Io(format!(
                "refusing symlinked directory {}",
                dir.display()
            )));
        }
        if !meta.file_type().is_dir() {
            return Err(VaultHandoffError::Io(format!(
                "{} exists and is not a directory",
                dir.display()
            )));
        }
        return Ok(());
    }
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        ensure_dir_nofollow(parent, 0o755)?;
    }
    DirBuilder::new()
        .mode(mode)
        .create(dir)
        .map_err(|e| VaultHandoffError::Io(format!("mkdir {}: {e}", dir.display())))?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode));
    Ok(())
}

/// Strict relative POSIX path validator matching `greenlight-persist::validate_vault_rel_path`.
/// Permits colons (required for BlueZ `/var/lib/bluetooth/<ADAPTER>/<DEVICE>/info` MAC paths)
/// while rejecting empty paths, leading/trailing `/`, `\`, NUL/control bytes, `.`/`..`, and any
/// non-normal component.
fn validate_vault_rel_path(rel: &str) -> Result<(), VaultHandoffError> {
    if rel.is_empty()
        || rel.len() > MAX_VAULT_PATH_LEN
        || rel.starts_with('/')
        || rel.ends_with('/')
        || rel.contains('\\')
        || rel.contains('\0')
        || rel.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "unsafe rel_path {rel:?}: must be a clean relative POSIX path"
        )));
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(VaultHandoffError::InvalidEntry(format!(
                "unsafe rel_path {rel:?}: empty or traversal segment forbidden"
            )));
        }
    }
    for comp in Path::new(rel).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(VaultHandoffError::InvalidEntry(format!(
                "unsafe rel_path {rel:?}: non-normal path component"
            )));
        }
    }
    Ok(())
}

fn write_relative_secret_file(
    base_dir: &Path,
    rel: &str,
    data: &[u8],
    file_mode: u32,
    dir_mode: u32,
) -> Result<(), VaultHandoffError> {
    ensure_dir_nofollow(base_dir, dir_mode)?;
    let segments: Vec<&str> = rel.split('/').collect();
    let mut cur = base_dir.to_path_buf();
    for seg in &segments[..segments.len() - 1] {
        cur.push(seg);
        ensure_dir_nofollow(&cur, dir_mode)?;
    }
    cur.push(segments[segments.len() - 1]);
    atomic_write_nofollow(&cur, data, file_mode)
}

/// Atomically write `data` to `dest` via sibling temp file (`O_CREAT | O_EXCL | O_NOFOLLOW`) +
/// `chmod` + `fsync` + `rename` (refusing pre-existing symlink destinations).
pub fn atomic_write_nofollow(dest: &Path, data: &[u8], mode: u32) -> Result<(), VaultHandoffError> {
    if let Ok(meta) = fs::symlink_metadata(dest)
        && meta.file_type().is_symlink()
    {
        return Err(VaultHandoffError::Io(format!(
            "refusing to overwrite symlink {}",
            dest.display()
        )));
    }
    let parent = dest.parent().ok_or_else(|| {
        VaultHandoffError::Io(format!("{} has no parent directory", dest.display()))
    })?;
    let name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| VaultHandoffError::Io(format!("invalid filename {}", dest.display())))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{name}.glv.{}.{seq}.tmp", std::process::id()));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp_path)
        .map_err(|e| VaultHandoffError::Io(format!("create temp {}: {e}", tmp_path.display())))?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(data)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(VaultHandoffError::Io(format!(
            "write temp {}: {e}",
            tmp_path.display()
        )));
    }
    let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode));
    drop(file);

    if let Err(e) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(VaultHandoffError::Io(format!(
            "rename {} -> {}: {e}",
            tmp_path.display(),
            dest.display()
        )));
    }
    if let Ok(dir_f) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(parent)
    {
        let _ = unsafe { libc::fsync(dir_f.as_raw_fd()) };
    }
    Ok(())
}

/// Inputs for building a `<8 KiB` `GLV1` bundle from either a persisted `GL_DATA/greenlight-data`
/// directory (`GLP1` files) and/or live runtime directories/files.
#[derive(Debug, Default, Clone)]
pub struct VaultPackSources {
    /// Persisted `GL_DATA/greenlight-data` directory containing `settings.glp`,
    /// `carplay_pairings.glp`, `vaults/bluez.vault`, and `vaults/carplay-homekit.vault`.
    pub data_dir: Option<PathBuf>,
    /// Optional plain-text Wi-Fi PSK file (e.g. `/run/greenlight/wifi-psk`).
    pub wifi_psk_file: Option<PathBuf>,
    /// Optional live BlueZ directory (e.g. `/var/lib/bluetooth`).
    pub bluez_dir: Option<PathBuf>,
    /// Optional live CarPlay/HomeKit directory (e.g. `/var/lib/greenlight/carplay`).
    pub carplay_dir: Option<PathBuf>,
    /// Optional plain-text POSIX timezone file (e.g. `/run/greenlight/timezone`).
    pub timezone_file: Option<PathBuf>,
    /// Optional plain-text Bluetooth MAC file (e.g. `/run/greenlight/last-bt-mac`).
    pub last_bt_mac_file: Option<PathBuf>,
}

/// Collect vault material from persisted `GL_DATA` and/or live runtime sources into a bounded
/// `<8 KiB` [`VaultBundle`].
///
/// Priority order when fitting into `8,192 B`:
/// 1. `WiFiPsk`, `Timezone`, `LastBtMac` (tiny critical bootstrap metadata, `< 150 B`)
/// 2. `CarPlayHomeKitFile` (HomeKit accessory/controller keys, typically `~0.5–1.5 KiB`)
/// 3. `BluezFile` (BlueZ adapter & link keys, typically `~4.7 KiB`)
///
/// If adding an optional vault would overflow the strict `8 KiB` cap, it returns
/// [`VaultHandoffError::Overflow`] so callers can decide whether to fail (`vault-pack`) or skip
/// gracefully (`boot`, falling back to `/dev/sda4`).
pub fn collect_vault_bundle(sources: &VaultPackSources) -> Result<VaultBundle, VaultHandoffError> {
    let mut wifi_psk: Option<String> = None;
    let mut timezone: Option<String> = None;
    let mut last_bt_mac: Option<String> = None;
    let mut bluez_files: BTreeMap<String, (u16, Vec<u8>)> = BTreeMap::new();
    let mut carplay_files: BTreeMap<String, (u16, Vec<u8>)> = BTreeMap::new();

    if let Some(ref data_dir) = sources.data_dir {
        load_from_gl_data_dir(
            data_dir,
            &mut wifi_psk,
            &mut timezone,
            &mut last_bt_mac,
            &mut bluez_files,
            &mut carplay_files,
        )?;
    }

    if let Some(ref p) = sources.wifi_psk_file
        && let Some(raw) = read_optional_small_text(p, 128)?
    {
        let t = raw.trim();
        validate_wifi_psk(t)?;
        wifi_psk = Some(t.to_string());
    }
    if let Some(ref p) = sources.timezone_file
        && let Some(raw) = read_optional_small_text(p, 128)?
    {
        let t = raw.trim();
        validate_posix_tz(t)?;
        timezone = Some(t.to_string());
    }
    if let Some(ref p) = sources.last_bt_mac_file
        && let Some(raw) = read_optional_small_text(p, 64)?
    {
        last_bt_mac = Some(validate_and_normalize_bt_mac(&raw)?);
    }
    if let Some(ref dir) = sources.bluez_dir
        && dir.is_dir()
    {
        bluez_files.clear();
        collect_runtime_dir_files(dir, dir, 0, &mut bluez_files)?;
    }
    if let Some(ref dir) = sources.carplay_dir
        && dir.is_dir()
    {
        carplay_files.clear();
        collect_runtime_dir_files(dir, dir, 0, &mut carplay_files)?;
    }

    let mut entries = Vec::new();
    if let Some(mut psk) = wifi_psk {
        entries.push(VaultEntry {
            kind: VaultEntryKind::WiFiPsk,
            mode: 0o600,
            rel_path: String::new(),
            data: psk.as_bytes().to_vec(),
        });
        unsafe { zeroize_bytes(psk.as_bytes_mut()) };
    }
    if let Some(tz) = timezone {
        entries.push(VaultEntry {
            kind: VaultEntryKind::Timezone,
            mode: 0o644,
            rel_path: String::new(),
            data: tz.into_bytes(),
        });
    }
    if let Some(mac) = last_bt_mac {
        entries.push(VaultEntry {
            kind: VaultEntryKind::LastBtMac,
            mode: 0o644,
            rel_path: String::new(),
            data: mac.into_bytes(),
        });
    }
    for (rel_path, (mode, data)) in carplay_files {
        entries.push(VaultEntry {
            kind: VaultEntryKind::CarPlayHomeKitFile,
            mode,
            rel_path,
            data,
        });
    }
    for (rel_path, (mode, data)) in bluez_files {
        entries.push(VaultEntry {
            kind: VaultEntryKind::BluezFile,
            mode,
            rel_path,
            data,
        });
    }

    let bundle = VaultBundle { entries };
    // Verify it fits cleanly in 8 KiB right now.
    let mut encoded = bundle.encode()?;
    zeroize_bytes(&mut encoded);
    Ok(bundle)
}

/// Outcome of [`write_vault_cache_guarded`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultPackWriteOutcome {
    /// Atomically wrote a fresh or updated `GLV1` cache file (temp + `fsync` + `rename` + dir `fsync`).
    Written { bytes: usize, entries: usize },
    /// Existing file already contains the exact byte-for-byte `GLV1` payload (skipped FAT32 wear).
    Unchanged { bytes: usize, entries: usize },
}

/// Fail-closed, atomic writer for `CMUBOOT/mzd-vault.bin` (`P0-2`, `#45`):
/// - Rejects pre-existing symlink destinations (`O_NOFOLLOW`).
/// - Refuses to write a 0-entry vault unless `allow_empty == true` (never creates/clobbers with
///   empty state if `/mnt/data` wasn't mounted or was hijacked by an unrelated USB stick).
/// - If `out_path` already contains a valid `GLV1` vault:
///   - Returns `Unchanged` with zero disk writes when bytes are identical (zero SD wear).
///   - Refuses to overwrite a populated vault (carrying BlueZ/CarPlay pairing files, or Wi-Fi PSK
///     when the new bundle drops Wi-Fi PSK too) with an unpaired/degenerate bundle unless
///     `allow_empty == true` — preserving the existing `mzd-vault.bin` untouched!
/// - Commits via sibling temp file (`O_CREAT|O_EXCL|O_NOFOLLOW`) + `fsync` + `rename` + dir `fsync`.
pub fn write_vault_cache_guarded(
    out_path: &Path,
    bundle: &VaultBundle,
    allow_empty: bool,
) -> Result<VaultPackWriteOutcome, VaultHandoffError> {
    if let Ok(meta) = fs::symlink_metadata(out_path)
        && meta.file_type().is_symlink()
    {
        return Err(VaultHandoffError::Io(format!(
            "refusing to overwrite symlink {}",
            out_path.display()
        )));
    }

    if !allow_empty && bundle.entries.is_empty() {
        return Err(VaultHandoffError::RefusedEmpty(format!(
            "collected 0 vault entries for {} (pass --allow-empty to override)",
            out_path.display()
        )));
    }

    let encoded = ZeroizingRawBuf(bundle.encode()?);
    let byte_len = encoded.0.len();
    let entry_count = bundle.entries.len();

    if let Ok(existing_raw_vec) = load_vault_cache_file(out_path) {
        let existing_raw = ZeroizingRawBuf(existing_raw_vec);
        if existing_raw.0.as_slice() == encoded.0.as_slice() {
            return Ok(VaultPackWriteOutcome::Unchanged {
                bytes: byte_len,
                entries: entry_count,
            });
        }
        if !allow_empty && let Ok(prev) = VaultBundle::decode(&existing_raw.0) {
            let (prev_bz, prev_cp) = prev.pairing_file_counts();
            let (new_bz, new_cp) = bundle.pairing_file_counts();
            let drops_pairings = (prev_bz > 0 || prev_cp > 0) && new_bz == 0 && new_cp == 0;
            let drops_psk_to_unpaired =
                prev.has_wifi_psk() && !bundle.has_wifi_psk() && new_bz == 0 && new_cp == 0;
            if drops_pairings || drops_psk_to_unpaired {
                return Err(VaultHandoffError::RefusedClobber(format!(
                    "existing {} holds {} BlueZ + {} CarPlay pairing file(s) (wifi_psk={}); \
                     refusing overwrite with {} BlueZ + {} CarPlay file(s) (entries={entry_count}, wifi_psk={}; \
                     pass --allow-empty to override)",
                    out_path.display(),
                    prev_bz,
                    prev_cp,
                    prev.has_wifi_psk(),
                    new_bz,
                    new_cp,
                    bundle.has_wifi_psk(),
                )));
            }
        }
    }

    atomic_write_nofollow(out_path, &encoded.0, 0o600)?;
    Ok(VaultPackWriteOutcome::Written {
        bytes: byte_len,
        entries: entry_count,
    })
}

/// Load a pre-packed `<8 KiB` `GLV1` binary file from disk (`O_NOFOLLOW`, bounded to `8,192 B`).
pub fn load_vault_cache_file(path: &Path) -> Result<Vec<u8>, VaultHandoffError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| VaultHandoffError::Io(format!("open {}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| VaultHandoffError::Io(format!("fstat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(VaultHandoffError::Io(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if meta.len() as usize > MAX_VAULT_HANDOFF_BYTES {
        return Err(VaultHandoffError::Overflow {
            needed: meta.len() as usize,
            max: MAX_VAULT_HANDOFF_BYTES,
        });
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take((MAX_VAULT_HANDOFF_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| VaultHandoffError::Io(format!("read {}: {e}", path.display())))?;
    if buf.len() > MAX_VAULT_HANDOFF_BYTES {
        zeroize_bytes(&mut buf);
        return Err(VaultHandoffError::Overflow {
            needed: buf.len(),
            max: MAX_VAULT_HANDOFF_BYTES,
        });
    }
    // Validate magic + version + CRC32 + entry bounds before returning raw wire bytes.
    let _validated = VaultBundle::decode(&buf)?;
    Ok(buf)
}

fn read_optional_small_text(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<String>, VaultHandoffError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(VaultHandoffError::Io(format!(
                "open {}: {e}",
                path.display()
            )));
        }
    };
    let meta = file
        .metadata()
        .map_err(|e| VaultHandoffError::Io(format!("fstat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(VaultHandoffError::Io(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut s = String::new();
    file.take(max_bytes + 1)
        .read_to_string(&mut s)
        .map_err(|e| VaultHandoffError::Io(format!("read {}: {e}", path.display())))?;
    if s.len() as u64 > max_bytes {
        return Err(VaultHandoffError::Overflow {
            needed: s.len(),
            max: max_bytes as usize,
        });
    }
    Ok(Some(s))
}

fn collect_runtime_dir_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut BTreeMap<String, (u16, Vec<u8>)>,
) -> Result<(), VaultHandoffError> {
    if depth > 8 {
        return Err(VaultHandoffError::InvalidEntry(
            "runtime vault directory exceeds max recursion depth 8".to_string(),
        ));
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| VaultHandoffError::Io(format!("readdir {}: {e}", dir.display())))?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .collect();
    entries.sort();

    for path in entries {
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| VaultHandoffError::Io(format!("lstat {}: {e}", path.display())))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.file_type().is_dir() {
            collect_runtime_dir_files(root, &path, depth + 1, out)?;
        } else if meta.file_type().is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| VaultHandoffError::Io(e.to_string()))?
                .to_str()
                .ok_or_else(|| {
                    VaultHandoffError::InvalidEntry(format!("non-UTF-8 path {}", path.display()))
                })?
                .to_string();
            validate_vault_rel_path(&rel)?;
            let f = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)
                .map_err(|e| VaultHandoffError::Io(format!("open {}: {e}", path.display())))?;
            let mut data = Vec::new();
            f.take((MAX_VAULT_PAYLOAD_BYTES + 1) as u64)
                .read_to_end(&mut data)
                .map_err(|e| VaultHandoffError::Io(format!("read {}: {e}", path.display())))?;
            if data.len() > MAX_VAULT_PAYLOAD_BYTES {
                zeroize_bytes(&mut data);
                return Err(VaultHandoffError::Overflow {
                    needed: data.len(),
                    max: MAX_VAULT_PAYLOAD_BYTES,
                });
            }
            let mode = (meta.permissions().mode() as u16) & 0o777;
            out.insert(rel, (mode, data));
        }
    }
    Ok(())
}

// ── Zero-dep `GLP1` envelope verifier & targeted JSON extractor for `GL_DATA` ─

fn load_from_gl_data_dir(
    data_dir: &Path,
    wifi_psk: &mut Option<String>,
    timezone: &mut Option<String>,
    last_bt_mac: &mut Option<String>,
    bluez_files: &mut BTreeMap<String, (u16, Vec<u8>)>,
    carplay_files: &mut BTreeMap<String, (u16, Vec<u8>)>,
) -> Result<(), VaultHandoffError> {
    // Support passing either `/mnt/data` or `/mnt/data/greenlight-data`
    let base = if data_dir.join("greenlight-data").is_dir() {
        data_dir.join("greenlight-data")
    } else {
        data_dir.to_path_buf()
    };

    // 1. Plain-text fallbacks (`wifi_psk`, `timezone`, `last_paired_iphone_mac`) alongside GLP1 files
    if let Some(raw) = read_optional_small_text(&base.join("wifi_psk"), 128)? {
        let t = raw.trim();
        if validate_wifi_psk(t).is_ok() {
            *wifi_psk = Some(t.to_string());
        }
    }
    if let Some(raw) = read_optional_small_text(&base.join("timezone"), 128)? {
        let t = raw.trim();
        if validate_posix_tz(t).is_ok() {
            *timezone = Some(t.to_string());
        }
    }
    // Priority 1 (matches board/mazda-gen1/init/lib-runtime.sh:256-270): explicit plain-text MAC
    if let Some(raw) = read_optional_small_text(&base.join("last_paired_iphone_mac"), 64)?
        && let Ok(norm) = validate_and_normalize_bt_mac(raw.trim())
    {
        *last_bt_mac = Some(norm);
    }

    // 2. `settings.glp` (+ `.bak`) -> `"timezone"`
    if let Some(json) = load_glp1_double_buffered(&base.join("settings.glp"))?
        && let Some(tz) = extract_json_string_field(&json, "timezone")
        && validate_posix_tz(&tz).is_ok()
    {
        *timezone = Some(tz);
    }

    // 3. `carplay_pairings.glp` (+ `.bak`) -> `"wifi_wpa2_passphrase"` + most recently seen `"bt_mac"`
    //    (highest `last_seen_epoch_s`, matching `lib-runtime.sh:272-295`, unless overridden by
    //    priority-1 `last_paired_iphone_mac` above).
    if let Some(mut json) = load_glp1_double_buffered(&base.join("carplay_pairings.glp"))? {
        if let Some(psk) = extract_json_string_field(&json, "wifi_wpa2_passphrase")
            && validate_wifi_psk(&psk).is_ok()
        {
            *wifi_psk = Some(psk);
        }
        if last_bt_mac.is_none()
            && let Some(norm) = extract_most_recent_bt_mac(&json)
        {
            *last_bt_mac = Some(norm);
        }
        unsafe { zeroize_bytes(json.as_bytes_mut()) };
    }

    // 4. `vaults/bluez.vault` (+ `.bak`)
    let vaults_dir = base.join("vaults");
    if let Some(mut json) = load_glp1_double_buffered(&vaults_dir.join("bluez.vault"))? {
        parse_glp1_vault_snapshot_files(&json, bluez_files)?;
        unsafe { zeroize_bytes(json.as_bytes_mut()) };
    }

    // 5. `vaults/carplay-homekit.vault` (+ `.bak`)
    if let Some(mut json) = load_glp1_double_buffered(&vaults_dir.join("carplay-homekit.vault"))? {
        parse_glp1_vault_snapshot_files(&json, carplay_files)?;
        unsafe { zeroize_bytes(json.as_bytes_mut()) };
    }

    Ok(())
}

fn load_glp1_double_buffered(primary: &Path) -> Result<Option<String>, VaultHandoffError> {
    let bak = PathBuf::from(format!("{}.bak", primary.display()));
    match load_glp1_verified(primary) {
        Ok(Some(json)) => Ok(Some(json)),
        Ok(None) => load_glp1_verified(&bak),
        Err(_) => load_glp1_verified(&bak),
    }
}

/// RAII zeroizing byte buffer ensuring raw GLP1 secret payloads are scrubbed on EVERY exit path.
struct ZeroizingRawBuf(Vec<u8>);

impl Drop for ZeroizingRawBuf {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// Extract the valid `bt_mac` with the highest `last_seen_epoch_s` across JSON objects in
/// `carplay_pairings.glp` (parity with `board/mazda-gen1/init/lib-runtime.sh:272-295`).
fn extract_most_recent_bt_mac(json: &str) -> Option<String> {
    let bytes = json.as_bytes();
    let mut in_str = false;
    let mut esc = false;
    let mut stack: Vec<usize> = Vec::new();
    let mut best: Option<(u64, String)> = None;

    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => stack.push(i),
            b'}' => {
                if let Some(start) = stack.pop() {
                    // Only inspect leaf controller objects (depth >= 1 inside root object)
                    if !stack.is_empty() {
                        let obj = &json[start..=i];
                        if let Some(mac) = extract_json_string_field(obj, "bt_mac")
                            && let Ok(norm) = validate_and_normalize_bt_mac(&mac)
                        {
                            let ts = extract_json_u64_field(obj, "last_seen_epoch_s").unwrap_or(0);
                            let replace = match &best {
                                None => true,
                                Some((best_ts, _)) => ts > *best_ts,
                            };
                            if replace {
                                best = Some((ts, norm));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some((_, mac)) = best {
        return Some(mac);
    }
    extract_json_string_field(json, "bt_mac")
        .and_then(|mac| validate_and_normalize_bt_mac(&mac).ok())
}

/// Parse and verify a `GLP1` framed file (`greenlight-persist` format), returning the verified
/// UTF-8 JSON body.
fn load_glp1_verified(path: &Path) -> Result<Option<String>, VaultHandoffError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(VaultHandoffError::Io(format!(
                "open {}: {e}",
                path.display()
            )));
        }
    };
    let meta = file
        .metadata()
        .map_err(|e| VaultHandoffError::Io(format!("fstat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() || meta.len() > MAX_SOURCE_GLP1_BYTES {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "GLP1 file {} invalid or exceeds size cap",
            path.display()
        )));
    }
    let mut raw_guard = ZeroizingRawBuf(Vec::new());
    file.take(MAX_SOURCE_GLP1_BYTES + 1)
        .read_to_end(&mut raw_guard.0)
        .map_err(|e| VaultHandoffError::Io(format!("read {}: {e}", path.display())))?;
    let raw = raw_guard.0.as_slice();
    let Some(nl) = raw.iter().position(|&b| b == b'\n') else {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "GLP1 header missing newline in {}",
            path.display()
        )));
    };
    let hdr = std::str::from_utf8(&raw[..nl]).map_err(|_| {
        VaultHandoffError::InvalidEntry(format!("GLP1 header non-UTF-8 in {}", path.display()))
    })?;
    let body = &raw[nl + 1..];

    let mut tokens = hdr.split_whitespace();
    if tokens.next() != Some("GLP1") {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "missing GLP1 magic in {}",
            path.display()
        )));
    }
    let mut crc_hex: Option<&str> = None;
    let mut schema: Option<u32> = None;
    let mut generation: Option<u64> = None;
    let mut ts: Option<u64> = None;
    let mut len: Option<usize> = None;
    for tok in tokens {
        if let Some((k, v)) = tok.split_once('=') {
            match k {
                "crc32" => crc_hex = Some(v),
                "schema" => schema = v.parse().ok(),
                "gen" => generation = v.parse().ok(),
                "ts" => ts = v.parse().ok(),
                "len" => len = v.parse().ok(),
                _ => {}
            }
        }
    }
    let (Some(crc_s), Some(schema_v), Some(gen_v), Some(ts_v), Some(len_v)) =
        (crc_hex, schema, generation, ts, len)
    else {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "incomplete GLP1 header in {}",
            path.display()
        )));
    };
    let expected_crc = u32::from_str_radix(crc_s, 16).map_err(|_| {
        VaultHandoffError::InvalidEntry(format!("invalid GLP1 crc32 in {}", path.display()))
    })?;
    if body.len() != len_v {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "GLP1 body length mismatch in {}",
            path.display()
        )));
    }
    let canonical = format!("GLP1 schema={schema_v} gen={gen_v} ts={ts_v} len={len_v}\n");
    let actual_crc =
        crc32_update(crc32_update(0xffff_ffffu32, canonical.as_bytes()), body) ^ 0xffff_ffffu32;
    if actual_crc != expected_crc {
        return Err(VaultHandoffError::CrcMismatch {
            expected: expected_crc,
            actual: actual_crc,
        });
    }
    let body_str = String::from_utf8(body.to_vec()).map_err(|_| {
        VaultHandoffError::InvalidEntry(format!("GLP1 body non-UTF-8 in {}", path.display()))
    })?;
    Ok(Some(body_str))
}

fn parse_glp1_vault_snapshot_files(
    json: &str,
    out: &mut BTreeMap<String, (u16, Vec<u8>)>,
) -> Result<(), VaultHandoffError> {
    // Locate `"files"` array and parse each `{...}` VaultFileEntry object cleanly.
    let Some(files_key) = json.find("\"files\"") else {
        return Ok(());
    };
    let after = &json[files_key + 7..];
    let Some(arr_start) = after.find('[') else {
        return Ok(());
    };
    let bytes = after.as_bytes();
    let mut i = arr_start + 1;
    let mut in_str = false;
    let mut esc = false;
    let mut obj_depth = 0usize;
    let mut obj_start = None;

    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else {
            match b {
                b'"' => in_str = true,
                b'{' => {
                    if obj_depth == 0 {
                        obj_start = Some(i);
                    }
                    obj_depth += 1;
                }
                b'}' => {
                    if obj_depth > 0 {
                        obj_depth -= 1;
                        if obj_depth == 0
                            && let Some(start) = obj_start.take()
                        {
                            let obj = &after[start..=i];
                            if let (Some(rel_path), Some(mode), Some(expected_crc), Some(mut b64)) = (
                                extract_json_string_field(obj, "rel_path"),
                                extract_json_u64_field(obj, "mode"),
                                extract_json_u64_field(obj, "crc32"),
                                extract_json_string_field(obj, "data_b64"),
                            ) {
                                validate_vault_rel_path(&rel_path)?;
                                let mut decoded = b64_decode(&b64)?;
                                unsafe { zeroize_bytes(b64.as_bytes_mut()) };
                                let actual_crc = crc32_ieee(&decoded);
                                if actual_crc != expected_crc as u32 {
                                    zeroize_bytes(&mut decoded);
                                    return Err(VaultHandoffError::CrcMismatch {
                                        expected: expected_crc as u32,
                                        actual: actual_crc,
                                    });
                                }
                                out.insert(rel_path, ((mode as u16) & 0o777, decoded));
                            }
                        }
                    }
                }
                b']' if obj_depth == 0 => break,
                _ => {}
            }
        }
        i += 1;
    }
    Ok(())
}

fn extract_json_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut search_off = 0usize;
    while let Some(pos) = json[search_off..].find(&needle) {
        let mut idx = search_off + pos + needle.len();
        let bytes = json.as_bytes();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx < bytes.len() && bytes[idx] == b':' {
            idx += 1;
            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            if idx < bytes.len() && bytes[idx] == b'"' {
                return parse_json_string_at(json, idx).map(|(s, _)| s);
            }
        }
        search_off += pos + needle.len();
    }
    None
}

fn extract_json_u64_field(json: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\"");
    let mut search_off = 0usize;
    while let Some(pos) = json[search_off..].find(&needle) {
        let mut idx = search_off + pos + needle.len();
        let bytes = json.as_bytes();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx < bytes.len() && bytes[idx] == b':' {
            idx += 1;
            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            let start = idx;
            while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                idx += 1;
            }
            if idx > start {
                return json[start..idx].parse::<u64>().ok();
            }
        }
        search_off += pos + needle.len();
    }
    None
}

fn parse_json_string_at(s: &str, quote_idx: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(quote_idx) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = quote_idx + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((out, i + 1)),
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    return None;
                }
                match bytes[i] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if i + 4 >= bytes.len() {
                            return None;
                        }
                        let hex = std::str::from_utf8(&bytes[i + 1..i + 5]).ok()?;
                        let code = u32::from_str_radix(hex, 16).ok()?;
                        out.push(char::from_u32(code)?);
                        i += 4;
                    }
                    _ => return None,
                }
                i += 1;
            }
            _ => {
                let ch = s[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

fn b64_decode(input: &str) -> Result<Vec<u8>, VaultHandoffError> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(VaultHandoffError::InvalidEntry(
            "invalid base64 length".to_string(),
        ));
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.as_chunks::<4>().0 {
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &c) in chunk.iter().enumerate() {
            if c == b'=' {
                pad += 1;
                vals[i] = 0;
            } else {
                if pad > 0 {
                    return Err(VaultHandoffError::InvalidEntry(
                        "invalid base64 padding".to_string(),
                    ));
                }
                vals[i] = match c {
                    b'A'..=b'Z' => c - b'A',
                    b'a'..=b'z' => c - b'a' + 26,
                    b'0'..=b'9' => c - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => {
                        return Err(VaultHandoffError::InvalidEntry(
                            "invalid base64 character".to_string(),
                        ));
                    }
                };
            }
        }
        if pad > 2 {
            return Err(VaultHandoffError::InvalidEntry(
                "too many base64 padding bytes".to_string(),
            ));
        }
        let n = ((u32::from(vals[0])) << 18)
            | ((u32::from(vals[1])) << 12)
            | ((u32::from(vals[2])) << 6)
            | u32::from(vals[3]);
        out.push(((n >> 16) & 0xff) as u8);
        if pad < 2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if pad == 0 {
            out.push((n & 0xff) as u8);
        }
    }
    Ok(out)
}
