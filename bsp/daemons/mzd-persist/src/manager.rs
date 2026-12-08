// SPDX-License-Identifier: GPL-3.0-or-later
//! Top-level persistent state store & 0.41 s ACC-OFF power-loss quiesce controller.
//!
//! Coordinates:
//! - Versioned, CRC32-framed, double-buffered `UserSettings` (`settings.glp` + `.bak`)
//! - Versioned, `0600` CRC32-framed `CarPlayPairingRegistry` (`carplay_pairings.glp` + `.bak`)
//! - Atomic snapshot vaults for BlueZ BT pairings & CarPlay/HomeKit key directories
//! - Clean in-memory fallback when no safe removable SD/USB partition is mounted (bench/sim)
//! - Bounded ACC-OFF quiesce (`quiesce_for_power_loss`, `quiesce_mounted_only`, and non-blocking
//!   `spawn_quiesce_mounted_only`) engineered for Mazda Gen-1's measured **0.41 s** switched-ACC
//!   USB/SD power-cut window (#4) without ever stalling `DO_WDI` or FMVSS 111 Reverse.

use crate::integrity::{
    DoubleBufferLoad, IntegrityError, load_double_buffered, load_double_buffered_validated,
    open_dir_nofollow, save_double_buffered_on_dev, verify_dir_st_dev,
};
use crate::schema::{
    CARPLAY_PAIRINGS_SCHEMA_V1, CarPlayPairingRegistry, SETTINGS_SCHEMA_V1, UserSettings,
    generate_wpa2_passphrase, validate_wpa2_passphrase,
};
use crate::storage::{
    AccessMode, DiscoveryConfig, StorageError, StorageMode, StoragePlatform, StoragePolicy,
    discover_storage, find_mount_for_path, parse_proc_mounts,
};
use crate::vault::{
    VaultBinding, VaultError, VaultKind, VaultRestoreOutcome, VaultSyncOutcome,
    clear_vault_on_disk_on_dev, restore_vault_from_disk_on_dev, sync_vault_to_disk_on_dev,
};
use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Filename for double-buffered user settings (`settings.glp` + `settings.glp.bak`).
pub const SETTINGS_FILENAME: &str = "settings.glp";

/// Filename for double-buffered CarPlay/HomeKit pairings (`carplay_pairings.glp` + `.bak`).
pub const CARPLAY_PAIRINGS_FILENAME: &str = "carplay_pairings.glp";

/// Maximum file size accepted for `settings.glp` (256 KiB).
pub const MAX_SETTINGS_BYTES: u64 = 256 * 1024;

/// Maximum file size accepted for `carplay_pairings.glp` (512 KiB).
pub const MAX_PAIRINGS_BYTES: u64 = 512 * 1024;

/// Measured Mazda Gen-1 switched-ACC USB hub / SD card power-cut window (Issue #4).
pub const ACC_OFF_USB_POWER_CUT_WINDOW: Duration = Duration::from_millis(410);

/// Default quiesce flush budget leaving ~160 ms safety margin before rail collapse at 410 ms.
pub const DEFAULT_ACC_OFF_QUIESCE_BUDGET: Duration = Duration::from_millis(250);

/// Explicit headroom reserved at the tail of `budget` for `syncfs` + `MS_REMOUNT | MS_RDONLY`
/// so starting a late multi-fsync write never starves final filesystem quiesce.
pub const QUIESCE_SYNC_REMOUNT_HEADROOM: Duration = Duration::from_millis(60);

/// How an initial state file was loaded on startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadStatus {
    /// Loaded cleanly from primary file.
    LoadedPrimary { generation: u64 },
    /// Primary was corrupt/missing/invalid; recovered automatically from `.bak`.
    RecoveredFromBackup {
        generation: u64,
        primary_error: String,
    },
    /// No file existed yet; initialized clean defaults.
    FreshDefaults,
    /// Primary and backup were both unreadable/corrupt; fell back cleanly to safe defaults.
    FallbackToDefaults { reason: String },
    /// Store opened in pure InMemory mode (no removable storage mounted).
    InMemoryDefaults,
}

/// Write lifecycle status for ACC-OFF power-cut protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuiesceState {
    /// Normal ACC-ON driving operation; writes to removable storage allowed.
    Active,
    /// ACC-OFF quiesce in progress; new writes deferred to RAM.
    Quiescing,
    /// Quiesce ran, but `syncfs` and/or `remount_read_only` failed (e.g. `EBUSY`);
    /// new writes remain blocked in RAM, and a retry of `quiesce_for_power_loss` will
    /// re-attempt whichever step(s) have not yet succeeded.
    QuiescedPartial {
        filesystem_synced: bool,
        remounted_read_only: bool,
    },
    /// Removable storage fully flushed and remounted RO (or InMemory/no mountpoint);
    /// reads/mutations continue in RAM safely.
    ReadOnlyQuiesced,
}

/// Result of saving settings or pairings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    /// Atomically committed + fsync'd to removable storage.
    Persisted { generation: u64 },
    /// Updated in memory only (no removable storage mounted — bench/sim fallback).
    InMemoryOnly,
    /// Updated in memory only because storage is quiesced read-only for ACC-OFF.
    DeferredQuiesced,
}

/// Summary produced by [`PersistManager::quiesce_for_power_loss`] or [`PersistManager::quiesce_mounted_only`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuiesceReport {
    pub elapsed: Duration,
    /// True if total quiesce duration finished inside Mazda's 410 ms ACC-OFF power-cut window.
    pub within_power_cut_window: bool,
    pub storage_was_persistent: bool,
    pub flushed_settings: bool,
    pub flushed_pairings: bool,
    pub synced_vaults: Vec<VaultKind>,
    pub skipped_due_to_budget: bool,
    pub filesystem_synced: bool,
    pub remounted_read_only: bool,
    pub warnings: Vec<String>,
}

/// Top-level persistence errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersistError {
    Validation(String),
    Integrity(IntegrityError),
    Storage(StorageError),
    Vault(VaultError),
}

impl fmt::Display for PersistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation(s) => write!(f, "validation error: {s}"),
            Self::Integrity(e) => write!(f, "{e}"),
            Self::Storage(e) => write!(f, "{e}"),
            Self::Vault(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for PersistError {}

impl From<IntegrityError> for PersistError {
    fn from(e: IntegrityError) -> Self {
        Self::Integrity(e)
    }
}

impl From<StorageError> for PersistError {
    fn from(e: StorageError) -> Self {
        Self::Storage(e)
    }
}

impl From<VaultError> for PersistError {
    fn from(e: VaultError) -> Self {
        Self::Vault(e)
    }
}

/// Configuration for opening a [`PersistManager`].
#[derive(Debug, Clone, Default)]
pub struct PersistConfig {
    pub discovery: DiscoveryConfig,
    pub vaults: Vec<VaultBinding>,
}

impl PersistConfig {
    /// Configure for an explicit directory (ideal for desktop, simulator, and tests).
    pub fn for_explicit_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            discovery: DiscoveryConfig {
                policy: StoragePolicy::ExplicitDirectory,
                access_mode: AccessMode::ReadWrite,
                explicit_dir: Some(dir.into()),
                allow_auto_mount: false,
                ..DiscoveryConfig::default()
            },
            vaults: Vec::new(),
        }
    }

    /// Configure for read-only inspection/restore of an explicit directory (zero disk writes).
    pub fn for_explicit_dir_read_only(dir: impl Into<PathBuf>) -> Self {
        Self {
            discovery: DiscoveryConfig {
                policy: StoragePolicy::ExplicitDirectory,
                access_mode: AccessMode::ReadOnly,
                explicit_dir: Some(dir.into()),
                allow_auto_mount: false,
                ..DiscoveryConfig::default()
            },
            vaults: Vec::new(),
        }
    }

    /// Configure for pure in-memory operation (zero disk I/O).
    pub fn in_memory() -> Self {
        Self {
            discovery: DiscoveryConfig {
                policy: StoragePolicy::RemovableOnly,
                access_mode: AccessMode::ReadWrite,
                explicit_dir: None,
                candidate_mounts: Vec::new(),
                allow_auto_mount: false,
            },
            vaults: Vec::new(),
        }
    }

    pub fn with_vault(mut self, binding: VaultBinding) -> Self {
        self.vaults.push(binding);
        self
    }
}

/// Crash-safe persistent state store for Greenlight OS.
pub struct PersistManager {
    platform: Box<dyn StoragePlatform>,
    mode: StorageMode,
    quiesce_state: QuiesceState,
    settings: UserSettings,
    settings_gen: u64,
    settings_dirty: bool,
    settings_load_status: LoadStatus,
    pairings: CarPlayPairingRegistry,
    pairings_gen: u64,
    pairings_dirty: bool,
    pairings_load_status: LoadStatus,
    vaults: Vec<VaultBinding>,
}

impl PersistManager {
    /// Open the persistence manager using `cfg` and `platform`.
    ///
    /// Never fails on missing storage or corrupted files: missing removable storage
    /// gracefully activates `StorageMode::InMemory`, and corrupted or semantically invalid
    /// primary files fall back to `.bak` or safe defaults while recording [`LoadStatus`].
    pub fn open(cfg: PersistConfig, mut platform: Box<dyn StoragePlatform>) -> Self {
        let mode = discover_storage(&cfg.discovery, platform.as_mut());

        let (mut settings, settings_gen, settings_load_status) = match mode.data_dir() {
            None => (UserSettings::default(), 0, LoadStatus::InMemoryDefaults),
            Some(dir) => match load_double_buffered::<UserSettings>(
                dir,
                SETTINGS_FILENAME,
                SETTINGS_SCHEMA_V1,
                MAX_SETTINGS_BYTES,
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
            },
        };
        settings.sanitize();

        // P1-2: Validate semantically inside double-buffer loader so a primary that passes CRC32
        // + JSON but fails `CarPlayPairingRegistry::validate()` cleanly recovers from `.bak`!
        let (mut pairings, pairings_gen, pairings_load_status) = match mode.data_dir() {
            None => (
                CarPlayPairingRegistry::default(),
                0,
                LoadStatus::InMemoryDefaults,
            ),
            Some(dir) => match load_double_buffered_validated::<CarPlayPairingRegistry, _>(
                dir,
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
            },
        };
        pairings.normalize();

        Self {
            platform,
            mode,
            quiesce_state: QuiesceState::Active,
            settings,
            settings_gen,
            settings_dirty: false,
            settings_load_status,
            pairings,
            pairings_gen,
            pairings_dirty: false,
            pairings_load_status,
            vaults: cfg.vaults,
        }
    }

    /// Fast-path ACC-OFF quiesce for CLI/one-shot invocations (`greenlight-persist quiesce`):
    /// - Starts from caller-provided `started` timestamp (measured from process/command entry).
    /// - Uses `AccessMode::QuiesceFast` (ZERO auto-mount, ZERO `probe_writable`, ZERO JSON load,
    ///   ZERO directory creation).
    /// - Only quiesces an already-mounted RW removable partition (or existing explicit dir).
    /// - Reserves [`QUIESCE_SYNC_REMOUNT_HEADROOM`] before starting optional vault writes.
    pub fn quiesce_mounted_only(
        mut cfg: PersistConfig,
        mut platform: Box<dyn StoragePlatform>,
        started: Instant,
        budget: Duration,
    ) -> QuiesceReport {
        cfg.discovery.allow_auto_mount = false;
        cfg.discovery.access_mode = AccessMode::QuiesceFast;

        let mode = discover_storage(&cfg.discovery, platform.as_mut());
        let mut mgr = Self {
            platform,
            mode,
            quiesce_state: QuiesceState::Active,
            settings: UserSettings::default(),
            settings_gen: 0,
            settings_dirty: false,
            settings_load_status: LoadStatus::InMemoryDefaults,
            pairings: CarPlayPairingRegistry::default(),
            pairings_gen: 0,
            pairings_dirty: false,
            pairings_load_status: LoadStatus::InMemoryDefaults,
            vaults: cfg.vaults,
        };
        mgr.quiesce_with_start(started, budget)
    }

    pub fn storage_mode(&self) -> &StorageMode {
        &self.mode
    }

    pub fn quiesce_state(&self) -> QuiesceState {
        self.quiesce_state
    }

    pub fn settings(&self) -> &UserSettings {
        &self.settings
    }

    pub fn settings_generation(&self) -> u64 {
        self.settings_gen
    }

    pub fn settings_dirty(&self) -> bool {
        self.settings_dirty
    }

    pub fn settings_load_status(&self) -> &LoadStatus {
        &self.settings_load_status
    }

    pub fn carplay_pairings(&self) -> &CarPlayPairingRegistry {
        &self.pairings
    }

    pub fn pairings_generation(&self) -> u64 {
        self.pairings_gen
    }

    pub fn pairings_load_status(&self) -> &LoadStatus {
        &self.pairings_load_status
    }

    pub fn vaults(&self) -> &[VaultBinding] {
        &self.vaults
    }

    /// Mutate user settings in memory (sanitized immediately) without hitting disk yet.
    ///
    /// Use this for high-frequency knob scrubs (volume / Night Trim brightness), then call
    /// [`Self::flush_settings`] after debounce or automatically during [`Self::quiesce_for_power_loss`].
    pub fn mutate_settings_deferred<F: FnOnce(&mut UserSettings)>(&mut self, f: F) {
        f(&mut self.settings);
        self.settings.sanitize();
        self.settings_dirty = true;
    }

    /// Mutate user settings and immediately commit atomically to removable storage.
    pub fn update_settings<F: FnOnce(&mut UserSettings)>(
        &mut self,
        f: F,
    ) -> Result<WriteOutcome, PersistError> {
        self.mutate_settings_deferred(f);
        self.flush_settings()
    }

    /// Reset user settings to clean defaults and persist immediately.
    pub fn reset_settings(&mut self) -> Result<WriteOutcome, PersistError> {
        self.settings = UserSettings::default();
        self.settings_dirty = true;
        self.flush_settings()
    }

    /// Flush dirty user settings atomically (`tmp -> fsync -> rename -> fsync(dir)` with `.bak`).
    pub fn flush_settings(&mut self) -> Result<WriteOutcome, PersistError> {
        if self.quiesce_state != QuiesceState::Active {
            return Ok(WriteOutcome::DeferredQuiesced);
        }
        if self.mode.is_read_only() {
            return Err(PersistError::Storage(StorageError::MountFailed(
                "cannot persist settings: storage opened read-only".to_string(),
            )));
        }
        let Some(dir) = self.mode.data_dir().map(PathBuf::from) else {
            self.settings_dirty = false;
            return Ok(WriteOutcome::InMemoryOnly);
        };
        if !self.settings_dirty && self.settings_gen > 0 {
            return Ok(WriteOutcome::Persisted {
                generation: self.settings_gen,
            });
        }
        let next_gen = self.settings_gen.saturating_add(1);
        let hdr = save_double_buffered_on_dev(
            &dir,
            SETTINGS_FILENAME,
            SETTINGS_SCHEMA_V1,
            next_gen,
            &self.settings,
            0o644,
            MAX_SETTINGS_BYTES,
            self.mode.expected_st_dev(),
        )?;
        self.settings_gen = hdr.generation;
        self.settings_dirty = false;
        Ok(WriteOutcome::Persisted {
            generation: hdr.generation,
        })
    }

    /// Mutate structured CarPlay/HomeKit pairings, validate keys, normalize hex casing, and commit atomically (`0600`).
    pub fn update_carplay_pairings<F>(&mut self, f: F) -> Result<WriteOutcome, PersistError>
    where
        F: FnOnce(&mut CarPlayPairingRegistry) -> Result<(), String>,
    {
        let mut candidate = self.pairings.clone();
        f(&mut candidate).map_err(PersistError::Validation)?;
        candidate.validate().map_err(PersistError::Validation)?;
        candidate.normalize();
        self.pairings = candidate;
        self.pairings_dirty = true;
        self.flush_carplay_pairings()
    }

    /// Ensure a valid per-car CSPRNG CarPlay Wi-Fi WPA2-PSK passphrase exists in
    /// `CarPlayPairingRegistry`, generating and atomically persisting (`0600`) one on first boot
    /// (replacing hardcoded `greenlight2026`). On read-only or `InMemory` mounts, returns any
    /// already-persisted passphrase or generates a fresh ephemeral CSPRNG passphrase in memory.
    ///
    /// On writable persistent mounts, serializes first-boot creation across processes (`/init`'s
    /// `greenlight-persist wifi-psk` vs `greenlightd`) via an exclusive advisory `flock` on
    /// `<data_dir>/.wifi-psk.lock` and re-reads `carplay_pairings.glp` under the lock so both
    /// processes always converge on the exact same passphrase (P1-1).
    pub fn ensure_carplay_wifi_passphrase(
        &mut self,
    ) -> Result<(String, WriteOutcome), PersistError> {
        if let Some(ref existing) = self.pairings.wifi_wpa2_passphrase
            && validate_wpa2_passphrase(existing).is_ok()
        {
            let outcome = if self.mode.is_persistent() {
                WriteOutcome::Persisted {
                    generation: self.pairings_gen,
                }
            } else {
                WriteOutcome::InMemoryOnly
            };
            return Ok((existing.clone(), outcome));
        }

        // Hold an exclusive advisory lock on writable persistent storage and re-read
        // `carplay_pairings.glp` before generating a new CSPRNG passphrase, eliminating any
        // first-boot cross-process race between `/init` and `greenlightd`.
        let _lock = match self.mode.data_dir() {
            Some(dir)
                if !self.mode.is_read_only() && self.quiesce_state == QuiesceState::Active =>
            {
                acquire_wifi_psk_lock(dir, self.mode.expected_st_dev())
            }
            _ => None,
        };

        if let Some(dir) = self.mode.data_dir() {
            let reloaded = load_double_buffered_validated::<CarPlayPairingRegistry, _>(
                dir,
                CARPLAY_PAIRINGS_FILENAME,
                CARPLAY_PAIRINGS_SCHEMA_V1,
                MAX_PAIRINGS_BYTES,
                |reg| reg.validate(),
            );
            if let Ok(
                DoubleBufferLoad::Primary { header, value }
                | DoubleBufferLoad::RecoveredFromBackup { header, value, .. },
            ) = reloaded
            {
                let mut disk_reg = value;
                disk_reg.normalize();
                if let Some(disk_psk) = disk_reg.wifi_wpa2_passphrase.clone()
                    && validate_wpa2_passphrase(&disk_psk).is_ok()
                {
                    if !self.pairings_dirty && header.generation >= self.pairings_gen {
                        self.pairings = disk_reg;
                        self.pairings_gen = header.generation;
                    } else {
                        self.pairings.wifi_wpa2_passphrase = Some(disk_psk.clone());
                        self.pairings_gen = self.pairings_gen.max(header.generation);
                    }
                    return Ok((
                        disk_psk,
                        WriteOutcome::Persisted {
                            generation: self.pairings_gen,
                        },
                    ));
                }
            }
        }

        let fresh = generate_wpa2_passphrase().map_err(PersistError::Validation)?;
        self.pairings.wifi_wpa2_passphrase = Some(fresh.clone());
        self.pairings_dirty = true;
        if self.mode.is_read_only() {
            return Ok((fresh, WriteOutcome::InMemoryOnly));
        }
        let outcome = self.flush_carplay_pairings()?;
        Ok((fresh, outcome))
    }

    /// Flush dirty CarPlay/HomeKit pairings atomically (`0600` + `.bak`).
    pub fn flush_carplay_pairings(&mut self) -> Result<WriteOutcome, PersistError> {
        if self.quiesce_state != QuiesceState::Active {
            return Ok(WriteOutcome::DeferredQuiesced);
        }
        if self.mode.is_read_only() {
            return Err(PersistError::Storage(StorageError::MountFailed(
                "cannot persist pairings: storage opened read-only".to_string(),
            )));
        }
        let Some(dir) = self.mode.data_dir().map(PathBuf::from) else {
            self.pairings_dirty = false;
            return Ok(WriteOutcome::InMemoryOnly);
        };
        if !self.pairings_dirty && self.pairings_gen > 0 {
            return Ok(WriteOutcome::Persisted {
                generation: self.pairings_gen,
            });
        }
        let next_gen = self.pairings_gen.saturating_add(1);
        let hdr = save_double_buffered_on_dev(
            &dir,
            CARPLAY_PAIRINGS_FILENAME,
            CARPLAY_PAIRINGS_SCHEMA_V1,
            next_gen,
            &self.pairings,
            0o600,
            MAX_PAIRINGS_BYTES,
            self.mode.expected_st_dev(),
        )?;
        self.pairings_gen = hdr.generation;
        self.pairings_dirty = false;
        Ok(WriteOutcome::Persisted {
            generation: hdr.generation,
        })
    }

    /// Register a runtime key/pairing vault binding (e.g. BlueZ or CarPlay/HomeKit).
    pub fn register_vault(&mut self, binding: VaultBinding) {
        if let Some(existing) = self.vaults.iter_mut().find(|v| v.kind == binding.kind) {
            *existing = binding;
        } else {
            self.vaults.push(binding);
        }
    }

    /// Restore all registered key vaults from removable storage into volatile runtime dirs.
    ///
    /// Intended to be invoked during early boot BEFORE `bluetoothd` and CarPlay start.
    /// Works cleanly even on read-only removable mounts (zero writes to SD/USB).
    /// In `InMemory` mode, returns `NoPersistedVault` cleanly without touching disk.
    pub fn restore_all_vaults(&self) -> Result<Vec<VaultRestoreOutcome>, PersistError> {
        let Some(dir) = self.mode.data_dir() else {
            return Ok(self
                .vaults
                .iter()
                .map(|b| VaultRestoreOutcome::NoPersistedVault {
                    vault: b.kind.clone(),
                })
                .collect());
        };
        let expected_dev = self.mode.expected_st_dev();
        let mut results = Vec::with_capacity(self.vaults.len());
        for b in &self.vaults {
            results.push(restore_vault_from_disk_on_dev(dir, b, expected_dev)?);
        }
        Ok(results)
    }

    /// Atomically sync all registered runtime key vaults to removable storage.
    pub fn sync_all_vaults(&self) -> Result<Vec<VaultSyncOutcome>, PersistError> {
        if self.quiesce_state != QuiesceState::Active {
            return Ok(Vec::new());
        }
        if self.mode.is_read_only() {
            return Err(PersistError::Storage(StorageError::MountFailed(
                "cannot sync vaults: storage opened read-only".to_string(),
            )));
        }
        let Some(dir) = self.mode.data_dir() else {
            return Ok(Vec::new());
        };
        let expected_dev = self.mode.expected_st_dev();
        let mut results = Vec::with_capacity(self.vaults.len());
        for b in &self.vaults {
            results.push(sync_vault_to_disk_on_dev(dir, b, expected_dev)?);
        }
        Ok(results)
    }

    /// Explicitly persist an intentional empty vault snapshot (e.g. after unpairing the last
    /// Bluetooth or CarPlay device) so removed pairings are never resurrected on next boot.
    pub fn clear_vault(&mut self, kind: &VaultKind) -> Result<VaultSyncOutcome, PersistError> {
        kind.validate()?;
        if self.quiesce_state != QuiesceState::Active {
            return Ok(VaultSyncOutcome::RuntimeEmpty {
                vault: kind.clone(),
            });
        }
        if self.mode.is_read_only() {
            return Err(PersistError::Storage(StorageError::MountFailed(
                "cannot clear vault: storage opened read-only".to_string(),
            )));
        }
        let Some(dir) = self.mode.data_dir().map(PathBuf::from) else {
            return Ok(VaultSyncOutcome::Cleared {
                vault: kind.clone(),
                generation: 0,
            });
        };
        Ok(clear_vault_on_disk_on_dev(
            &dir,
            kind,
            self.mode.expected_st_dev(),
        )?)
    }

    /// Execute the bounded ACC-OFF read-only quiesce sequence for Mazda Gen-1's
    /// **0.41 s** switched-ACC USB/SD power-cut window (Issue #4).
    ///
    /// Order of operations:
    /// 1. Transition to `Quiescing` (blocks new disk writes).
    /// 2. While within `budget.saturating_sub(QUIESCE_SYNC_REMOUNT_HEADROOM)`: flush dirty
    ///    settings, dirty CarPlay pairings, and changed runtime vaults (BlueZ / CarPlay keys).
    /// 3. Verify `expected_st_dev` and call `sync_filesystem` (`syncfs`).
    /// 4. Call `remount_read_only(mount_point)` (`MS_REMOUNT | MS_RDONLY`) if mount-backed.
    /// 5. Transition to `ReadOnlyQuiesced` ONLY if all required sync/remount steps succeeded;
    ///    otherwise transition to `QuiescedPartial` so a subsequent retry re-attempts the failed step(s).
    pub fn quiesce_for_power_loss(&mut self, budget: Duration) -> QuiesceReport {
        self.quiesce_with_start(Instant::now(), budget)
    }

    fn quiesce_with_start(&mut self, started: Instant, budget: Duration) -> QuiesceReport {
        let mut warnings = Vec::new();
        let mut flushed_settings = false;
        let mut flushed_pairings = false;
        let mut synced_vaults = Vec::new();
        let mut skipped_due_to_budget = false;

        // True idempotency ONLY when prior quiesce completely succeeded!
        if self.quiesce_state == QuiesceState::ReadOnlyQuiesced {
            let elapsed = started.elapsed();
            return QuiesceReport {
                elapsed,
                within_power_cut_window: elapsed <= ACC_OFF_USB_POWER_CUT_WINDOW,
                storage_was_persistent: self.mode.is_persistent(),
                flushed_settings: false,
                flushed_pairings: false,
                synced_vaults,
                skipped_due_to_budget: false,
                filesystem_synced: self.mode.is_persistent() && !self.mode.is_read_only(),
                remounted_read_only: self.mode.mount_point().is_some(),
                warnings,
            };
        }

        let prev_partial = match self.quiesce_state {
            QuiesceState::QuiescedPartial {
                filesystem_synced,
                remounted_read_only,
            } => Some((filesystem_synced, remounted_read_only)),
            _ => None,
        };

        self.quiesce_state = QuiesceState::Quiescing;

        let Some(data_dir) = self.mode.data_dir().map(PathBuf::from) else {
            // Surface candidate-mount disconnect/rejection diagnostics (e.g., ACC-fed USB/SD hub
            // collapsed and removed /sys/block/sd* before VIP 0x0044 arrived) without adding noise
            // to pure bench/simulator InMemory runs where no candidate mount was present.
            if let StorageMode::InMemory { ref reason } = self.mode
                && reason.starts_with("removable mount ")
            {
                warnings.push(reason.clone());
            }
            self.quiesce_state = QuiesceState::ReadOnlyQuiesced;
            let elapsed = started.elapsed();
            return QuiesceReport {
                elapsed,
                within_power_cut_window: elapsed <= ACC_OFF_USB_POWER_CUT_WINDOW,
                storage_was_persistent: false,
                flushed_settings: false,
                flushed_pairings: false,
                synced_vaults,
                skipped_due_to_budget: false,
                filesystem_synced: false,
                remounted_read_only: false,
                warnings,
            };
        };

        if self.mode.is_read_only() {
            self.quiesce_state = QuiesceState::ReadOnlyQuiesced;
            let elapsed = started.elapsed();
            return QuiesceReport {
                elapsed,
                within_power_cut_window: elapsed <= ACC_OFF_USB_POWER_CUT_WINDOW,
                storage_was_persistent: true,
                flushed_settings: false,
                flushed_pairings: false,
                synced_vaults,
                skipped_due_to_budget: false,
                filesystem_synced: false,
                remounted_read_only: self.mode.mount_point().is_some(),
                warnings,
            };
        }

        let expected_dev = self.mode.expected_st_dev();
        let mount_point = self.mode.mount_point().map(PathBuf::from);
        let write_deadline = budget.saturating_sub(QUIESCE_SYNC_REMOUNT_HEADROOM);

        // Only perform optional dirty/vault writes on the initial Active -> Quiescing transition;
        // on a QuiescedPartial retry, focus directly on completing syncfs + remount_ro.
        // Never create new directories on ACC-OFF (`data_dir_ready` verifies existing dir on expected_dev).
        if prev_partial.is_none() {
            let data_dir_ready = expected_dev
                .map(|dev| verify_dir_st_dev(&data_dir, dev).is_ok())
                .unwrap_or_else(|| data_dir.is_dir());

            // 1. Flush dirty settings while write headroom remains.
            if self.settings_dirty && data_dir_ready {
                if started.elapsed() < write_deadline {
                    let next_gen = self.settings_gen.saturating_add(1);
                    match save_double_buffered_on_dev(
                        &data_dir,
                        SETTINGS_FILENAME,
                        SETTINGS_SCHEMA_V1,
                        next_gen,
                        &self.settings,
                        0o644,
                        MAX_SETTINGS_BYTES,
                        expected_dev,
                    ) {
                        Ok(hdr) => {
                            self.settings_gen = hdr.generation;
                            self.settings_dirty = false;
                            flushed_settings = true;
                        }
                        Err(e) => warnings.push(format!("settings flush failed: {e}")),
                    }
                } else {
                    skipped_due_to_budget = true;
                    warnings.push(
                        "skipped dirty settings flush: quiesce write headroom exhausted"
                            .to_string(),
                    );
                }
            }

            // 2. Flush dirty CarPlay pairings while write headroom remains.
            if self.pairings_dirty && data_dir_ready {
                if started.elapsed() < write_deadline {
                    let next_gen = self.pairings_gen.saturating_add(1);
                    match save_double_buffered_on_dev(
                        &data_dir,
                        CARPLAY_PAIRINGS_FILENAME,
                        CARPLAY_PAIRINGS_SCHEMA_V1,
                        next_gen,
                        &self.pairings,
                        0o600,
                        MAX_PAIRINGS_BYTES,
                        expected_dev,
                    ) {
                        Ok(hdr) => {
                            self.pairings_gen = hdr.generation;
                            self.pairings_dirty = false;
                            flushed_pairings = true;
                        }
                        Err(e) => warnings.push(format!("pairings flush failed: {e}")),
                    }
                } else {
                    skipped_due_to_budget = true;
                    warnings.push(
                        "skipped dirty pairings flush: quiesce write headroom exhausted"
                            .to_string(),
                    );
                }
            }

            // 3. Sync changed runtime vaults while write headroom remains and data_dir exists.
            if data_dir_ready {
                for binding in &self.vaults {
                    if started.elapsed() >= write_deadline {
                        skipped_due_to_budget = true;
                        warnings.push(format!(
                            "skipped vault `{}` sync: quiesce write headroom exhausted",
                            binding.kind
                        ));
                        continue;
                    }
                    match sync_vault_to_disk_on_dev(&data_dir, binding, expected_dev) {
                        Ok(VaultSyncOutcome::Synced { vault, .. }) => synced_vaults.push(vault),
                        Ok(VaultSyncOutcome::Unchanged { .. })
                        | Ok(VaultSyncOutcome::RuntimeEmpty { .. })
                        | Ok(VaultSyncOutcome::Cleared { .. }) => {}
                        Err(e) => {
                            warnings.push(format!("vault `{}` sync failed: {e}", binding.kind))
                        }
                    }
                }
            }
        }

        // 4. Verify device boundary and flush filesystem page cache (`syncfs`) BEFORE remounting RO.
        let sync_target = if data_dir.exists() {
            data_dir.clone()
        } else if let Some(ref mp) = mount_point {
            mp.clone()
        } else {
            data_dir.clone()
        };

        let filesystem_synced = if prev_partial.is_some_and(|(synced, _)| synced) {
            true
        } else {
            let boundary_ok = match expected_dev {
                Some(dev) => match verify_dir_st_dev(&sync_target, dev) {
                    Ok(()) => true,
                    Err(e) => {
                        warnings.push(format!("refusing syncfs after mount boundary change: {e}"));
                        false
                    }
                },
                None => true,
            };
            if boundary_ok {
                match self.platform.sync_filesystem(&sync_target) {
                    Ok(()) => true,
                    Err(e) => {
                        warnings.push(format!("syncfs failed: {e}"));
                        false
                    }
                }
            } else {
                false
            }
        };

        // 5. Remount backing removable mountpoint read-only (`MS_REMOUNT | MS_RDONLY`).
        let remounted_read_only = match mount_point.as_ref() {
            Some(mp) => {
                if prev_partial.is_some_and(|(_, ro)| ro) {
                    true
                } else {
                    match self.platform.remount_read_only(mp) {
                        Ok(()) => true,
                        Err(e) => {
                            warnings.push(format!("remount RO failed for {}: {e}", mp.display()));
                            false
                        }
                    }
                }
            }
            None => false,
        };

        // 6. Honestly record completion vs partial quiesce so retries work!
        let fully_quiesced = filesystem_synced && (mount_point.is_none() || remounted_read_only);
        self.quiesce_state = if fully_quiesced {
            QuiesceState::ReadOnlyQuiesced
        } else {
            QuiesceState::QuiescedPartial {
                filesystem_synced,
                remounted_read_only,
            }
        };

        let elapsed = started.elapsed();
        QuiesceReport {
            elapsed,
            within_power_cut_window: elapsed <= ACC_OFF_USB_POWER_CUT_WINDOW,
            storage_was_persistent: true,
            flushed_settings,
            flushed_pairings,
            synced_vaults,
            skipped_due_to_budget,
            filesystem_synced,
            remounted_read_only,
            warnings,
        }
    }

    /// Re-enable writable persistence (e.g., if driver switches ACC back ON before VIP sleep).
    /// Also checks `/proc/mounts` so an externally-remounted RO mount can NEVER be stranded `ro`!
    pub fn resume_writable(&mut self) -> Result<(), PersistError> {
        if self.mode.is_read_only() {
            return Err(PersistError::Storage(StorageError::MountFailed(
                "cannot resume writable: storage opened read-only".to_string(),
            )));
        }
        let mp_opt = self.mode.mount_point().map(PathBuf::from);
        let mount_currently_ro = mp_opt.as_ref().is_some_and(|mp| {
            self.platform
                .read_proc_mounts()
                .ok()
                .and_then(|raw| {
                    let mounts = parse_proc_mounts(&raw);
                    find_mount_for_path(&mounts, mp)
                        .filter(|e| e.mount_point == *mp)
                        .map(|e| e.read_only)
                })
                .unwrap_or(false)
        });
        if self.quiesce_state == QuiesceState::Active && !mount_currently_ro {
            return Ok(());
        }
        let was_remounted_ro = matches!(
            self.quiesce_state,
            QuiesceState::ReadOnlyQuiesced
                | QuiesceState::QuiescedPartial {
                    remounted_read_only: true,
                    ..
                }
        );
        if (was_remounted_ro || mount_currently_ro)
            && let Some(mp) = mp_opt
        {
            self.platform.remount_read_write(&mp)?;
        }
        self.quiesce_state = QuiesceState::Active;
        Ok(())
    }

    /// Access underlying platform (useful in tests to inspect recorded storage ops).
    pub fn platform(&self) -> &dyn StoragePlatform {
        self.platform.as_ref()
    }
}

/// Exclusive advisory `flock` guard on `<data_dir>/.wifi-psk.lock` used to serialize
/// first-boot CSPRNG CarPlay Wi-Fi WPA2-PSK generation across `/init` and `greenlightd` (P1-1).
struct FileLockGuard {
    fd: libc::c_int,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::flock(self.fd, libc::LOCK_UN);
            let _ = libc::close(self.fd);
        }
    }
}

fn acquire_wifi_psk_lock(
    dir: &std::path::Path,
    expected_dev: Option<u64>,
) -> Option<FileLockGuard> {
    use std::os::unix::io::AsRawFd;

    let (dir_file, actual_dev) = open_dir_nofollow(dir, expected_dev).ok()?;
    let lock_name = b".wifi-psk.lock\0";
    let fd = unsafe {
        libc::openat(
            dir_file.as_raw_fd(),
            lock_name.as_ptr().cast::<libc::c_char>(),
            libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return None;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let stat_ok = unsafe { libc::fstat(fd, &mut st) } == 0
        && (st.st_mode & libc::S_IFMT) == libc::S_IFREG
        && (st.st_dev as u64) == actual_dev;
    if !stat_ok {
        unsafe {
            let _ = libc::close(fd);
        }
        return None;
    }
    loop {
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc == 0 {
            return Some(FileLockGuard { fd });
        }
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        unsafe {
            let _ = libc::close(fd);
        }
        return None;
    }
}
