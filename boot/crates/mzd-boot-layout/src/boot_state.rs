// SPDX-License-Identifier: GPL-3.0-or-later
//! Atomic `boot-state.toml` schema, parser, serializer, and A/B slot / `★` Default OS
//! state machine for Path A (`mmcblk0p3` `ext4` internal OS storage).
//!
//! Layout on `mmcblk0p3` (`ext4`):
//! ```text
//! /mzd-boot/
//! ├── boot-state.toml           # Atomic A/B active slot, 3x rollback counter, default_os (★)
//! ├── factory/
//! │   ├── mbr-factory.bin       # Exact 512 B factory mmcblk0 MBR
//! │   └── ffx00-sector0.bin     # Exact 512 B factory /dev/ffx00 Sector 0
//! ├── slots/
//! │   ├── a/                    # Slot A rootfs (switch_root) or boot/ (kexec)
//! │   └── b/                    # Slot B rootfs (switch_root) or boot/ (kexec)
//! └── persist/                  # Shared persistent OS state
//! ```

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path};

/// Supported `boot-state.toml` schema version.
pub const BOOT_STATE_SCHEMA: u32 = 1;
/// Maximum bounded size of `boot-state.toml` (`32 KiB`).
pub const MAX_BOOT_STATE_BYTES: u64 = 32 * 1024;
/// Default unsettle attempt limit before automatic A/B rollback or Recovery menu.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;
/// Canonical relative path of `boot-state.toml` inside mounted `mmcblk0p3`.
pub const BOOT_STATE_REL_PATH: &str = "mzd-boot/boot-state.toml";
/// Canonical relative path of backed-up 512 B factory MBR inside mounted `mmcblk0p3`.
pub const FACTORY_MBR_REL_PATH: &str = "mzd-boot/factory/mbr-factory.bin";
/// Canonical relative path of backed-up 512 B factory `/dev/ffx00` Sector 0 inside mounted `mmcblk0p3`.
pub const FACTORY_SECTOR0_REL_PATH: &str = "mzd-boot/factory/ffx00-sector0.bin";
/// Default fallback display label when an OS omits `name`.
pub const DEFAULT_UNNAMED_OS: &str = "<unnamed>";

/// Symmetric A/B OS slot identifier inside `mmcblk0p3:/mzd-boot/slots/{a,b}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotId {
    A,
    B,
}

impl SlotId {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "a" | "A" => Some(Self::A),
            "b" | "B" => Some(Self::B),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }

    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    pub const fn default_rootfs_relpath(self) -> &'static str {
        match self {
            Self::A => "mzd-boot/slots/a/rootfs",
            Self::B => "mzd-boot/slots/b/rootfs",
        }
    }
}

/// Power-on default OS selection toggled via the Mazda physical `★` Favorites button (`VIP 0x00b6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultOs {
    /// Boot the installed custom OS on `mmcblk0p3` automatically (always set on install/overwrite).
    Custom,
    /// Boot preserved factory Mazda Connect automatically (warm `kexec` from `mzd-boot`).
    Stock,
}

impl DefaultOs {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "custom" => Some(Self::Custom),
            "stock" => Some(Self::Stock),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Custom => "custom",
            Self::Stock => "stock",
        }
    }
}

/// How `mzd-boot` hands off execution into an installed OS slot on `mmcblk0p3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotBootMode {
    /// Same-kernel OS: bind/mount `ro` `mmcblk0p3` slot rootfs and `switch_root` (~2.0 s cold boot).
    SwitchRoot,
    /// Third-party OS bringing its own distinct kernel: warm `kexec` from `mmcblk0p3` slot files.
    Kexec,
}

impl SlotBootMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "switch_root" => Some(Self::SwitchRoot),
            "kexec" => Some(Self::Kexec),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SwitchRoot => "switch_root",
            Self::Kexec => "kexec",
        }
    }
}

/// Maximum permitted `os_id` length (`[a-z0-9][a-z0-9_-]{0,47}`).
pub const MAX_OS_ID_BYTES: usize = 48;

/// Validate an optional stable machine OS identifier (`[a-z0-9][a-z0-9_-]{0,47}`).
pub fn is_valid_os_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_OS_ID_BYTES {
        return false;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

/// Per-slot OS metadata stored in `boot-state.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotMetadata {
    pub present: bool,
    pub os_id: Option<String>,
    pub os_name: String,
    pub os_version: Option<String>,
    pub boot_mode: SlotBootMode,
    pub rootfs_dir: String,
    pub kernel_relpath: Option<String>,
    pub dtb_relpath: Option<String>,
    pub initramfs_relpath: Option<String>,
    pub cmdline: Option<String>,
    pub kernel_sha256: Option<String>,
    pub rootfs_sha256: Option<String>,
    pub rootfs_tar_sha256: Option<String>,
}

impl SlotMetadata {
    pub fn empty(slot: SlotId) -> Self {
        Self {
            present: false,
            os_id: None,
            os_name: DEFAULT_UNNAMED_OS.to_string(),
            os_version: None,
            boot_mode: SlotBootMode::SwitchRoot,
            rootfs_dir: slot.default_rootfs_relpath().to_string(),
            kernel_relpath: None,
            dtb_relpath: None,
            initramfs_relpath: None,
            cmdline: None,
            kernel_sha256: None,
            rootfs_sha256: None,
            rootfs_tar_sha256: None,
        }
    }

    /// Format `<Name> <Version>` when version is present, else `<Name>` (`<unnamed>` fallback).
    pub fn display_label(&self) -> String {
        let base = self.os_name.trim();
        let base = if base.is_empty() {
            DEFAULT_UNNAMED_OS
        } else {
            base
        };
        match self
            .os_version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            Some(ver) if !base.contains(ver) => format!("{base} {ver}"),
            _ => base.to_string(),
        }
    }
}

/// Complete persistent Path A boot state (`mmcblk0p3:/mzd-boot/boot-state.toml`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootState {
    pub schema: u32,
    pub active_slot: SlotId,
    pub pending_slot: Option<SlotId>,
    pub boot_attempts: u32,
    pub max_attempts: u32,
    pub default_os: DefaultOs,
    pub mzd_boot_sha256: Option<String>,
    pub slot_a: SlotMetadata,
    pub slot_b: SlotMetadata,
}

/// Decision produced by [`BootState::plan_boot_selection`] at early boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootSelection {
    /// User set Mazda Connect as `★` default (`default_os = "stock"`).
    StockDefault,
    /// Boot the target slot cleanly (attempt count incremented and must be persisted before exec).
    BootSlot {
        slot: SlotId,
        attempt: u32,
        max_attempts: u32,
        meta: SlotMetadata,
    },
    /// Pending slot exceeded `max_attempts`: automatically rolled back to previous healthy slot!
    RolledBackToSlot {
        failed_slot: SlotId,
        fallback_slot: SlotId,
        meta: SlotMetadata,
    },
    /// No bootable healthy slot remains after `max_attempts` -> launch Recovery Menu (12 s -> Stock).
    RecoveryMenu { failed_slot: SlotId },
}

/// Fail-closed parsing, validation, or atomic persistence error for `boot-state.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootStateError(pub String);

impl fmt::Display for BootStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BootStateError {}

impl BootState {
    /// Create a fresh initial state for a newly formatted `mmcblk0p3` before committing Slot A.
    pub fn new_empty() -> Self {
        Self {
            schema: BOOT_STATE_SCHEMA,
            active_slot: SlotId::A,
            pending_slot: None,
            boot_attempts: 0,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            default_os: DefaultOs::Custom,
            mzd_boot_sha256: None,
            slot_a: SlotMetadata::empty(SlotId::A),
            slot_b: SlotMetadata::empty(SlotId::B),
        }
    }

    pub fn slot(&self, id: SlotId) -> &SlotMetadata {
        match id {
            SlotId::A => &self.slot_a,
            SlotId::B => &self.slot_b,
        }
    }

    pub fn slot_mut(&mut self, id: SlotId) -> &mut SlotMetadata {
        match id {
            SlotId::A => &mut self.slot_a,
            SlotId::B => &mut self.slot_b,
        }
    }

    /// Return the currently effective target slot (`pending_slot` if mid-update, else `active_slot`).
    pub fn effective_slot(&self) -> SlotId {
        self.pending_slot.unwrap_or(self.active_slot)
    }

    /// Return the inactive slot to target for a thrash-free A/B OS swap or update.
    pub fn inactive_slot(&self) -> SlotId {
        self.active_slot.other()
    }

    /// Return the human display label (`<Name>` or `<Name> <Version>`) of the active/effective OS.
    pub fn active_display_label(&self) -> String {
        let meta = self.slot(self.effective_slot());
        if meta.present {
            meta.display_label()
        } else {
            DEFAULT_UNNAMED_OS.to_string()
        }
    }

    /// Commit a freshly verified OS install or A/B swap into `target_slot`.
    ///
    /// - On first-time install (when the other slot is not present), promotes `target_slot`
    ///   directly to `active_slot` with `pending_slot = None`.
    /// - On A/B OS swap/update (when `active_slot` is healthy & present and `target_slot != active_slot`),
    ///   sets `pending_slot = Some(target_slot)` so 3 failed boots automatically roll back to
    ///   `active_slot`!
    /// - ALWAYS sets `default_os = DefaultOs::Custom` (locked Path A rule).
    pub fn commit_slot_install(
        &mut self,
        target_slot: SlotId,
        mut meta: SlotMetadata,
        mzd_boot_sha256: Option<String>,
    ) -> Result<(), BootStateError> {
        meta.present = true;
        validate_slot_metadata(&meta, target_slot)?;
        if let Some(ref sha) = mzd_boot_sha256 {
            validate_sha256_hex(sha, "mzd_boot_sha256")?;
        }

        let other_present = self.slot(target_slot.other()).present;
        *self.slot_mut(target_slot) = meta;

        if other_present && target_slot != self.active_slot {
            self.pending_slot = Some(target_slot);
        } else {
            self.active_slot = target_slot;
            self.pending_slot = None;
        }
        self.boot_attempts = 0;
        self.default_os = DefaultOs::Custom;
        if let Some(sha) = mzd_boot_sha256 {
            self.mzd_boot_sha256 = Some(sha.to_ascii_lowercase());
        }
        self.validate()
    }

    /// Toggle the power-on default OS (`★` Favorites button).
    pub fn set_default_os(&mut self, target: DefaultOs) {
        self.default_os = target;
    }

    /// Execute early-boot slot selection, updating `boot_attempts` or executing A/B rollback.
    pub fn plan_boot_selection(&mut self) -> BootSelection {
        self.plan_boot_selection_with_override(false)
    }

    /// Execute early-boot slot selection, optionally ignoring `default_os = Stock` when the user
    /// explicitly chose `Boot <Installed OS>` inside the early-boot menu (`--force-custom`).
    pub fn plan_boot_selection_with_override(&mut self, force_custom: bool) -> BootSelection {
        if !force_custom && self.default_os == DefaultOs::Stock {
            return BootSelection::StockDefault;
        }

        let limit = self.max_attempts.clamp(1, 5);
        if let Some(pending) = self.pending_slot {
            let pending_meta = self.slot(pending).clone();
            if !pending_meta.present || self.boot_attempts >= limit {
                // Pending slot failed 3x (or missing): auto-rollback to previous active_slot!
                self.pending_slot = None;
                self.boot_attempts = 0;
                let fallback = self.active_slot;
                let fb_meta = self.slot(fallback).clone();
                if fb_meta.present {
                    self.boot_attempts = 1;
                    return BootSelection::RolledBackToSlot {
                        failed_slot: pending,
                        fallback_slot: fallback,
                        meta: fb_meta,
                    };
                }
                return BootSelection::RecoveryMenu {
                    failed_slot: pending,
                };
            }
            self.boot_attempts = self.boot_attempts.saturating_add(1);
            return BootSelection::BootSlot {
                slot: pending,
                attempt: self.boot_attempts,
                max_attempts: limit,
                meta: pending_meta,
            };
        }

        let active = self.active_slot;
        let active_meta = self.slot(active).clone();
        if !active_meta.present || self.boot_attempts >= limit {
            return BootSelection::RecoveryMenu {
                failed_slot: active,
            };
        }
        self.boot_attempts = self.boot_attempts.saturating_add(1);
        BootSelection::BootSlot {
            slot: active,
            attempt: self.boot_attempts,
            max_attempts: limit,
            meta: active_meta,
        }
    }

    /// Mark the current boot healthy: promotes any `pending_slot` to `active_slot` and resets
    /// `boot_attempts = 0`.
    pub fn mark_settled(&mut self) {
        if let Some(pending) = self.pending_slot.take() {
            if self.slot(pending).present {
                self.active_slot = pending;
            }
        }
        self.boot_attempts = 0;
    }

    /// Fail-closed validation of all fields.
    pub fn validate(&self) -> Result<(), BootStateError> {
        if self.schema != BOOT_STATE_SCHEMA {
            return Err(BootStateError(format!(
                "unsupported boot-state schema {} (expected {BOOT_STATE_SCHEMA})",
                self.schema
            )));
        }
        if self.max_attempts == 0 || self.max_attempts > 5 {
            return Err(BootStateError(format!(
                "invalid max_attempts {} (expected 1..=5)",
                self.max_attempts
            )));
        }
        if let Some(ref sha) = self.mzd_boot_sha256 {
            validate_sha256_hex(sha, "mzd_boot_sha256")?;
        }
        validate_slot_metadata(&self.slot_a, SlotId::A)?;
        validate_slot_metadata(&self.slot_b, SlotId::B)?;
        Ok(())
    }

    /// Deterministic TOML serializer for atomic persistence.
    pub fn to_toml_string(&self) -> String {
        let mut out = String::with_capacity(1024);
        out.push_str("# mzd-boot Path A boot state (atomic tmp -> fsync -> rename)\n");
        out.push_str(&format!("schema = {}\n", self.schema));
        out.push_str(&format!(
            "active_slot = \"{}\"\n",
            self.active_slot.as_str()
        ));
        if let Some(p) = self.pending_slot {
            out.push_str(&format!("pending_slot = \"{}\"\n", p.as_str()));
        }
        out.push_str(&format!("boot_attempts = {}\n", self.boot_attempts));
        out.push_str(&format!("max_attempts = {}\n", self.max_attempts));
        out.push_str(&format!("default_os = \"{}\"\n", self.default_os.as_str()));
        if let Some(ref sha) = self.mzd_boot_sha256 {
            out.push_str(&format!("mzd_boot_sha256 = \"{}\"\n", escape_toml(sha)));
        }
        for (sec, meta) in [("slot_a", &self.slot_a), ("slot_b", &self.slot_b)] {
            out.push_str(&format!("\n[{sec}]\n"));
            out.push_str(&format!("present = {}\n", meta.present));
            if let Some(ref id) = meta.os_id {
                out.push_str(&format!("os_id = \"{}\"\n", escape_toml(id)));
            }
            out.push_str(&format!("os_name = \"{}\"\n", escape_toml(&meta.os_name)));
            if let Some(ref ver) = meta.os_version {
                out.push_str(&format!("os_version = \"{}\"\n", escape_toml(ver)));
            }
            out.push_str(&format!("boot_mode = \"{}\"\n", meta.boot_mode.as_str()));
            out.push_str(&format!(
                "rootfs_dir = \"{}\"\n",
                escape_toml(&meta.rootfs_dir)
            ));
            if let Some(ref k) = meta.kernel_relpath {
                out.push_str(&format!("kernel = \"{}\"\n", escape_toml(k)));
            }
            if let Some(ref d) = meta.dtb_relpath {
                out.push_str(&format!("dtb = \"{}\"\n", escape_toml(d)));
            }
            if let Some(ref ir) = meta.initramfs_relpath {
                out.push_str(&format!("initramfs = \"{}\"\n", escape_toml(ir)));
            }
            if let Some(ref cl) = meta.cmdline {
                out.push_str(&format!("cmdline = \"{}\"\n", escape_toml(cl)));
            }
            if let Some(ref sha) = meta.kernel_sha256 {
                out.push_str(&format!("kernel_sha256 = \"{}\"\n", escape_toml(sha)));
            }
            if let Some(ref sha) = meta.rootfs_sha256 {
                out.push_str(&format!("rootfs_sha256 = \"{}\"\n", escape_toml(sha)));
            }
            if let Some(ref sha) = meta.rootfs_tar_sha256 {
                out.push_str(&format!("rootfs_tar_sha256 = \"{}\"\n", escape_toml(sha)));
            }
        }
        out
    }

    /// Strict fail-closed TOML parser for `boot-state.toml`.
    pub fn parse_toml(text: &str) -> Result<Self, BootStateError> {
        if text.len() as u64 > MAX_BOOT_STATE_BYTES {
            return Err(BootStateError(format!(
                "boot-state.toml exceeds maximum {MAX_BOOT_STATE_BYTES} bytes"
            )));
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Sec {
            Root,
            SlotA,
            SlotB,
        }

        let mut sec = Sec::Root;
        let mut seen: HashSet<(u8, String)> = HashSet::new();
        let mut state = Self::new_empty();
        let mut got_schema = false;

        for (idx, raw_line) in text.lines().enumerate() {
            let line_no = idx + 1;
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                let s = line[1..line.len() - 1].trim();
                sec = match s {
                    "slot_a" => Sec::SlotA,
                    "slot_b" => Sec::SlotB,
                    other => {
                        return Err(BootStateError(format!(
                            "line {line_no}: unknown section [{other}]"
                        )));
                    }
                };
                continue;
            }
            let (k_raw, v_raw) = line
                .split_once('=')
                .ok_or_else(|| BootStateError(format!("line {line_no}: expected `key = value`")))?;
            let key = k_raw.trim();
            let val = v_raw.trim();
            let sec_id = match sec {
                Sec::Root => 0u8,
                Sec::SlotA => 1u8,
                Sec::SlotB => 2u8,
            };
            if !seen.insert((sec_id, key.to_string())) {
                return Err(BootStateError(format!(
                    "line {line_no}: duplicate key `{key}`"
                )));
            }

            match sec {
                Sec::Root => match key {
                    "schema" => {
                        state.schema = parse_u32(val, line_no, key)?;
                        got_schema = true;
                    }
                    "active_slot" => {
                        let s = parse_quoted(val, line_no, key)?;
                        state.active_slot = SlotId::parse(&s).ok_or_else(|| {
                            BootStateError(format!("line {line_no}: invalid active_slot `{s}`"))
                        })?;
                    }
                    "pending_slot" => {
                        let s = parse_quoted(val, line_no, key)?;
                        if !s.is_empty() {
                            state.pending_slot = Some(SlotId::parse(&s).ok_or_else(|| {
                                BootStateError(format!(
                                    "line {line_no}: invalid pending_slot `{s}`"
                                ))
                            })?);
                        }
                    }
                    "boot_attempts" => state.boot_attempts = parse_u32(val, line_no, key)?,
                    "max_attempts" => state.max_attempts = parse_u32(val, line_no, key)?,
                    "default_os" => {
                        let s = parse_quoted(val, line_no, key)?;
                        state.default_os = DefaultOs::parse(&s).ok_or_else(|| {
                            BootStateError(format!("line {line_no}: invalid default_os `{s}`"))
                        })?;
                    }
                    "mzd_boot_sha256" => {
                        let s = parse_quoted(val, line_no, key)?;
                        if !s.is_empty() {
                            state.mzd_boot_sha256 = Some(s.to_ascii_lowercase());
                        }
                    }
                    other => {
                        return Err(BootStateError(format!(
                            "line {line_no}: unknown key `{other}`"
                        )));
                    }
                },
                Sec::SlotA | Sec::SlotB => {
                    let slot = if sec == Sec::SlotA {
                        &mut state.slot_a
                    } else {
                        &mut state.slot_b
                    };
                    match key {
                        "present" => slot.present = parse_bool(val, line_no, key)?,
                        "os_id" => {
                            let s = parse_quoted(val, line_no, key)?;
                            slot.os_id = if s.trim().is_empty() {
                                None
                            } else {
                                Some(s.trim().to_string())
                            };
                        }
                        "os_name" => slot.os_name = parse_quoted(val, line_no, key)?,
                        "os_version" => {
                            let s = parse_quoted(val, line_no, key)?;
                            slot.os_version = if s.trim().is_empty() { None } else { Some(s) };
                        }
                        "boot_mode" => {
                            let s = parse_quoted(val, line_no, key)?;
                            slot.boot_mode = SlotBootMode::parse(&s).ok_or_else(|| {
                                BootStateError(format!("line {line_no}: invalid boot_mode `{s}`"))
                            })?;
                        }
                        "rootfs_dir" => slot.rootfs_dir = parse_quoted(val, line_no, key)?,
                        "kernel" => {
                            let s = parse_quoted(val, line_no, key)?;
                            slot.kernel_relpath = if s.is_empty() { None } else { Some(s) };
                        }
                        "dtb" => {
                            let s = parse_quoted(val, line_no, key)?;
                            slot.dtb_relpath = if s.is_empty() { None } else { Some(s) };
                        }
                        "initramfs" => {
                            let s = parse_quoted(val, line_no, key)?;
                            slot.initramfs_relpath = if s.is_empty() { None } else { Some(s) };
                        }
                        "cmdline" => {
                            let s = parse_quoted(val, line_no, key)?;
                            slot.cmdline = if s.is_empty() { None } else { Some(s) };
                        }
                        "kernel_sha256" => {
                            let s = parse_quoted(val, line_no, key)?;
                            slot.kernel_sha256 = if s.is_empty() {
                                None
                            } else {
                                Some(s.to_ascii_lowercase())
                            };
                        }
                        "rootfs_sha256" => {
                            let s = parse_quoted(val, line_no, key)?;
                            slot.rootfs_sha256 = if s.is_empty() {
                                None
                            } else {
                                Some(s.to_ascii_lowercase())
                            };
                        }
                        "rootfs_tar_sha256" => {
                            let s = parse_quoted(val, line_no, key)?;
                            slot.rootfs_tar_sha256 = if s.is_empty() {
                                None
                            } else {
                                Some(s.to_ascii_lowercase())
                            };
                        }
                        other => {
                            return Err(BootStateError(format!(
                                "line {line_no}: unknown slot key `{other}`"
                            )));
                        }
                    }
                }
            }
        }

        if !got_schema {
            return Err(BootStateError(
                "boot-state.toml missing required `schema` key".to_string(),
            ));
        }
        state.validate()?;
        Ok(state)
    }
}

/// Read and validate `boot-state.toml` from disk (rejects symlinks & oversized files).
pub fn load_boot_state(path: &Path) -> Result<BootState, BootStateError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| BootStateError(format!("lstat {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(BootStateError(format!(
            "boot-state path {} must be a regular non-symlink file",
            path.display()
        )));
    }
    if meta.len() > MAX_BOOT_STATE_BYTES {
        return Err(BootStateError(format!(
            "boot-state {} exceeds {MAX_BOOT_STATE_BYTES} bytes",
            path.display()
        )));
    }
    let text = fs::read_to_string(path)
        .map_err(|e| BootStateError(format!("read {}: {e}", path.display())))?;
    BootState::parse_toml(&text)
}

/// Atomically persist `boot-state.toml` via `tmp -> write_all -> sync_all -> rename -> dir sync`.
pub fn save_boot_state_atomic(path: &Path, state: &BootState) -> Result<(), BootStateError> {
    state.validate()?;
    let parent = path.parent().ok_or_else(|| {
        BootStateError(format!("boot-state path {} has no parent", path.display()))
    })?;
    fs::create_dir_all(parent)
        .map_err(|e| BootStateError(format!("create_dir_all {}: {e}", parent.display())))?;
    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("boot-state.toml"),
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    let _ = fs::remove_file(&tmp_path);
    let serialized = state.to_toml_string();
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| BootStateError(format!("create {}: {e}", tmp_path.display())))?;
        f.write_all(serialized.as_bytes())
            .map_err(|e| BootStateError(format!("write {}: {e}", tmp_path.display())))?;
        f.sync_all()
            .map_err(|e| BootStateError(format!("fsync {}: {e}", tmp_path.display())))?;
    }
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        BootStateError(format!(
            "rename {} -> {}: {e}",
            tmp_path.display(),
            path.display()
        ))
    })?;
    if let Ok(dir_f) = File::open(parent) {
        let _ = dir_f.sync_all();
    }
    Ok(())
}

pub(crate) fn validate_sha256_hex(raw: &str, field: &str) -> Result<(), BootStateError> {
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(BootStateError(format!(
            "invalid 64-hex SHA-256 for `{field}`"
        )));
    }
    Ok(())
}

pub(crate) fn validate_clean_relpath(raw: &str, field: &str) -> Result<(), BootStateError> {
    if raw.is_empty() || raw.len() > 256 || raw.starts_with('/') || raw.contains('\\') {
        return Err(BootStateError(format!(
            "`{field}` must be a clean relative POSIX path"
        )));
    }
    let mut count = 0usize;
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| BootStateError(format!("non-UTF-8 component in `{field}`")))?;
                if s.is_empty() || s == "." || s == ".." {
                    return Err(BootStateError(format!("traversal forbidden in `{field}`")));
                }
                count += 1;
            }
            _ => {
                return Err(BootStateError(format!(
                    "traversal or root component forbidden in `{field}`"
                )));
            }
        }
    }
    if count == 0 {
        return Err(BootStateError(format!("empty path in `{field}`")));
    }
    Ok(())
}

fn validate_slot_metadata(meta: &SlotMetadata, slot: SlotId) -> Result<(), BootStateError> {
    let prefix = format!("slot_{}", slot.as_str());
    if let Some(ref id) = meta.os_id {
        if !is_valid_os_id(id) {
            return Err(BootStateError(format!(
                "{prefix}.os_id `{id}` must match [a-z0-9][a-z0-9_-]{{0,{}}}",
                MAX_OS_ID_BYTES - 1
            )));
        }
    }
    if meta.os_name.len() > 64 || !meta.os_name.is_ascii() {
        return Err(BootStateError(format!(
            "{prefix}.os_name must be printable ASCII <= 64 bytes"
        )));
    }
    if let Some(ref ver) = meta.os_version {
        if ver.len() > 24 || !ver.is_ascii() {
            return Err(BootStateError(format!(
                "{prefix}.os_version must be printable ASCII <= 24 bytes"
            )));
        }
    }
    validate_clean_relpath(&meta.rootfs_dir, &format!("{prefix}.rootfs_dir"))?;
    if let Some(ref k) = meta.kernel_relpath {
        validate_clean_relpath(k, &format!("{prefix}.kernel"))?;
    }
    if let Some(ref d) = meta.dtb_relpath {
        validate_clean_relpath(d, &format!("{prefix}.dtb"))?;
    }
    if let Some(ref ir) = meta.initramfs_relpath {
        validate_clean_relpath(ir, &format!("{prefix}.initramfs"))?;
    }
    if let Some(ref cl) = meta.cmdline {
        if cl.len() > 512 || !cl.is_ascii() {
            return Err(BootStateError(format!(
                "{prefix}.cmdline must be ASCII <= 512 bytes"
            )));
        }
    }
    if let Some(ref sha) = meta.kernel_sha256 {
        validate_sha256_hex(sha, &format!("{prefix}.kernel_sha256"))?;
    }
    if let Some(ref sha) = meta.rootfs_sha256 {
        validate_sha256_hex(sha, &format!("{prefix}.rootfs_sha256"))?;
    }
    if let Some(ref sha) = meta.rootfs_tar_sha256 {
        validate_sha256_hex(sha, &format!("{prefix}.rootfs_tar_sha256"))?;
    }
    if meta.present
        && meta.boot_mode == SlotBootMode::Kexec
        && (meta.kernel_relpath.is_none() || meta.dtb_relpath.is_none())
    {
        return Err(BootStateError(format!(
            "{prefix} in kexec mode requires both `kernel` and `dtb`"
        )));
    }
    Ok(())
}

pub(crate) fn escape_toml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if (c as u32) >= 0x20 && c as u32 != 0x7f => out.push(c),
            _ => {}
        }
    }
    out
}

pub(crate) fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

pub(crate) fn parse_quoted(val: &str, line_no: usize, key: &str) -> Result<String, BootStateError> {
    let t = val.trim();
    if t.len() < 2 || !t.starts_with('"') || !t.ends_with('"') {
        return Err(BootStateError(format!(
            "line {line_no}: expected quoted string for `{key}`"
        )));
    }
    let inner = &t[1..t.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    return Err(BootStateError(format!(
                        "line {line_no}: unsupported escape '\\{other}' in `{key}`"
                    )));
                }
                None => {
                    return Err(BootStateError(format!(
                        "line {line_no}: trailing backslash in `{key}`"
                    )));
                }
            }
        } else if (ch as u32) < 0x20 || ch as u32 == 0x7f {
            return Err(BootStateError(format!(
                "line {line_no}: control char forbidden in `{key}`"
            )));
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

pub(crate) fn parse_u32(val: &str, line_no: usize, key: &str) -> Result<u32, BootStateError> {
    val.trim()
        .parse::<u32>()
        .map_err(|_| BootStateError(format!("line {line_no}: invalid u32 for `{key}`")))
}

pub(crate) fn parse_u64(val: &str, line_no: usize, key: &str) -> Result<u64, BootStateError> {
    val.trim()
        .parse::<u64>()
        .map_err(|_| BootStateError(format!("line {line_no}: invalid u64 for `{key}`")))
}

pub(crate) fn parse_bool(val: &str, line_no: usize, key: &str) -> Result<bool, BootStateError> {
    match val.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(BootStateError(format!(
            "line {line_no}: invalid bool `{other}` for `{key}`"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot_meta(name: &str, ver: Option<&str>, mode: SlotBootMode, slot: SlotId) -> SlotMetadata {
        let mut m = SlotMetadata::empty(slot);
        m.present = true;
        m.os_name = name.to_string();
        m.os_version = ver.map(str::to_string);
        m.boot_mode = mode;
        if mode == SlotBootMode::Kexec {
            m.kernel_relpath = Some(format!("mzd-boot/slots/{}/boot/zImage", slot.as_str()));
            m.dtb_relpath = Some(format!(
                "mzd-boot/slots/{}/boot/imx6q-mazda-cmu.dtb",
                slot.as_str()
            ));
        }
        m.rootfs_sha256 = Some("aa".repeat(32));
        m
    }

    #[test]
    fn ab_slot_install_three_strikes_rollback_and_settle() {
        let mut st = BootState::new_empty();
        // First install into Slot A
        st.commit_slot_install(
            SlotId::A,
            slot_meta(
                "Greenlight",
                Some("0.4.0"),
                SlotBootMode::SwitchRoot,
                SlotId::A,
            ),
            Some("11".repeat(32)),
        )
        .unwrap();
        assert_eq!(st.active_slot, SlotId::A);
        assert_eq!(st.pending_slot, None);
        assert_eq!(st.default_os, DefaultOs::Custom);
        assert_eq!(st.active_display_label(), "Greenlight 0.4.0");

        // User toggles ★ Favorites to Stock default
        st.set_default_os(DefaultOs::Stock);
        assert_eq!(st.plan_boot_selection(), BootSelection::StockDefault);

        // OS swap into inactive Slot B ALWAYS resets default_os = Custom!
        assert_eq!(st.inactive_slot(), SlotId::B);
        st.commit_slot_install(
            SlotId::B,
            slot_meta("MyOS", Some("1.0"), SlotBootMode::Kexec, SlotId::B),
            None,
        )
        .unwrap();
        assert_eq!(st.default_os, DefaultOs::Custom);
        assert_eq!(st.active_slot, SlotId::A);
        assert_eq!(st.pending_slot, Some(SlotId::B));

        // 3 unsettled boot attempts on Slot B -> 4th boot automatically rolls back to Slot A!
        for expected in 1..=3 {
            match st.plan_boot_selection() {
                BootSelection::BootSlot { slot, attempt, .. } => {
                    assert_eq!(slot, SlotId::B);
                    assert_eq!(attempt, expected);
                }
                other => panic!("expected BootSlot B attempt {expected}, got {other:?}"),
            }
        }
        match st.plan_boot_selection() {
            BootSelection::RolledBackToSlot {
                failed_slot,
                fallback_slot,
                meta,
            } => {
                assert_eq!(failed_slot, SlotId::B);
                assert_eq!(fallback_slot, SlotId::A);
                assert_eq!(meta.display_label(), "Greenlight 0.4.0");
            }
            other => panic!("expected RolledBackToSlot A, got {other:?}"),
        }
        assert_eq!(st.pending_slot, None);
        assert_eq!(st.active_slot, SlotId::A);
        st.mark_settled();
        assert_eq!(st.boot_attempts, 0);

        // Round-trip TOML + atomic disk save/load
        let dir = std::env::temp_dir().join(format!("mzd-boot-state-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let p = dir.join("mzd-boot/boot-state.toml");
        save_boot_state_atomic(&p, &st).unwrap();
        let loaded = load_boot_state(&p).unwrap();
        assert_eq!(loaded, st);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_slot_three_failures_with_no_fallback_enters_recovery_menu() {
        let mut st = BootState::new_empty();
        st.commit_slot_install(
            SlotId::A,
            slot_meta("BrokenOS", None, SlotBootMode::SwitchRoot, SlotId::A),
            None,
        )
        .unwrap();
        for _ in 0..3 {
            assert!(matches!(
                st.plan_boot_selection(),
                BootSelection::BootSlot {
                    slot: SlotId::A,
                    ..
                }
            ));
        }
        assert_eq!(
            st.plan_boot_selection(),
            BootSelection::RecoveryMenu {
                failed_slot: SlotId::A
            }
        );
    }

    #[test]
    fn slot_os_id_and_rootfs_tar_sha256_roundtrip_and_validation() {
        assert!(is_valid_os_id("greenlight"));
        assert!(is_valid_os_id("my_os-2"));
        assert!(!is_valid_os_id(""));
        assert!(!is_valid_os_id("-bad"));
        assert!(!is_valid_os_id("BadCase"));
        assert!(!is_valid_os_id("has space"));
        assert!(!is_valid_os_id(&"a".repeat(MAX_OS_ID_BYTES + 1)));

        let tar_sha = "d".repeat(64);
        let mut meta = slot_meta(
            "Greenlight",
            Some("0.5.0"),
            SlotBootMode::SwitchRoot,
            SlotId::A,
        );
        meta.os_id = Some("greenlight".to_string());
        meta.rootfs_tar_sha256 = Some(tar_sha.clone());

        let mut st = BootState::new_empty();
        st.commit_slot_install(SlotId::A, meta, None).unwrap();
        let toml = st.to_toml_string();
        assert!(toml.contains("os_id = \"greenlight\""));
        assert!(toml.contains(&format!("rootfs_tar_sha256 = \"{tar_sha}\"")));

        let reparsed = BootState::parse_toml(&toml).expect("roundtrip os_id + rootfs_tar_sha256");
        assert_eq!(reparsed.slot_a.os_id.as_deref(), Some("greenlight"));
        assert_eq!(
            reparsed.slot_a.rootfs_tar_sha256.as_deref(),
            Some(tar_sha.as_str())
        );

        // Invalid os_id or invalid rootfs_tar_sha256 MUST fail closed!
        let bad_id = toml.replace("os_id = \"greenlight\"", "os_id = \"Bad ID\"");
        assert!(BootState::parse_toml(&bad_id).is_err());
        let bad_sha = toml.replace(&tar_sha, "not-hex");
        assert!(BootState::parse_toml(&bad_sha).is_err());
    }
}
