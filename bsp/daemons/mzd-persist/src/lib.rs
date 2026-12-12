// SPDX-License-Identifier: GPL-3.0-or-later
//! `greenlight-persist` — Standalone Removable SD/USB Persistent State Store (Issue #14).
//!
//! Provides crash-safe persistence on removable SD/USB storage (`p4` Data partition per
//! `docs/boot-spec.md`, zero writes to internal CMU NOR/NAND/eMMC/eFuses):
//! - Versioned, header+body CRC32-framed, double-buffered `UserSettings` (FM/AM presets, Night Trim &
//!   Auto Screen-Off #1, Commander Home/Favorites mapping #2, audio & vehicle preferences)
//! - Structured `0600` HomeKit/CarPlay pairing key registry (`CarPlayPairingRegistry`) with
//!   redacted `Debug` and drop zeroization
//! - Atomic, permission-preserving directory snapshot vaults for BlueZ (`/var/lib/bluetooth`)
//!   and CarPlay/HomeKit runtime key trees (`vault`)
//! - Bounded ACC-OFF read-only quiesce (`quiesce_for_power_loss`, `quiesce_mounted_only`,
//!   `spawn_quiesce_mounted_only`) engineered for Mazda Gen-1's **0.41 s** switched-ACC USB/SD
//!   power-drop window (#4)
//! - Clean `InMemory` fallback for bench/simulator runs with no removable media attached

pub mod boot1;
pub mod integrity;
pub mod live_usb;
pub mod manager;
pub mod schema;
pub mod storage;
pub mod vault;

pub use boot1::{
    BOOT1_CTRL_A_OFFSET, BOOT1_CTRL_B_OFFSET, BOOT1_CTRL_REGION_LEN, BOOT1_SHADER_OFFSET,
    BOOT1_VAULT_A_OFFSET, BOOT1_VAULT_B_OFFSET, BOOT1_VAULT_SLOT_LEN, Boot1ControlBlock,
    Boot1ControlLoad, Boot1Error, Boot1Policy, Boot1RestoreSummary, Boot1ShaderHeader, Boot1Slot,
    Boot1Store, Boot1VaultBundle, Boot1VaultHeader, Boot1VaultLoad, DEFAULT_BOOT1_DEVICE,
    DEFAULT_MESA_BUILD_ID, DEFAULT_MESA_SHADER_CACHE_DIR, GLB1_BUNDLE_SCHEMA_V1, GLB1_HEADER_LEN,
    GLB1_MAGIC, GLB1_MAX_PAYLOAD_LEN, GLB1_VERSION, GLC1_FLAG_FIRST_BOOT_USB_NOTICE,
    GLC1_FLAG_REBOOT_STOCK_ONCE, GLC1_FLAG_UNINSTALL_ONCE, GLC1_FLAG_USB_UPDATE, GLC1_HEADER_LEN,
    GLC1_MAGIC, GLC1_VERSION, GLM1_HEADER_LEN, GLM1_MAGIC, GLM1_MAX_PAYLOAD_CAP, GLM1_VERSION,
    MAX_BOOT1_DEVICE_BYTES, MIN_BOOT1_DEVICE_BYTES, ShaderCacheOutcome, encode_shader_cache_dir,
    restore_shader_cache_archive, shader_build_id_hash, shader_payload_capacity,
    validate_boot1_device_path,
};

pub use integrity::{
    DoubleBufferLoad, FRAME_MAGIC, FrameHeader, IntegrityError, ZeroizingBytes, atomic_write_file,
    atomic_write_file_on_dev, b64_decode, b64_encode, compute_frame_crc32, crc32, decode_framed,
    encode_framed, load_double_buffered, load_double_buffered_validated, read_regular_bounded,
    save_double_buffered, save_double_buffered_on_dev, verify_dir_st_dev, zeroize_bytes,
    zeroize_string,
};
pub use live_usb::{
    ACC_OFF_USB_LOCK_TIMEOUT, DEFAULT_LIVE_USB_DEV_FILE, DEFAULT_LIVE_USB_MOUNT,
    DEFAULT_USB_FAT32_LOCK_FILE, DEFAULT_USB_LOCK_TIMEOUT, GLV1_HEADER_LEN, GLV1_MAGIC,
    GLV1_MAX_ENTRIES, GLV1_MAX_HANDOFF_BYTES, GLV1_MAX_PATH_LEN, GLV1_MAX_PAYLOAD_BYTES,
    GLV1_VERSION, LEGACY_LIVE_USB_BOOT_BIN_MARKER, LEGACY_LIVE_USB_VAULT_CACHE_FILENAME,
    LIVE_USB_BOOT_BIN_MARKER, LIVE_USB_LAST_BT_MAC_FILENAME, LIVE_USB_SHADER_CACHE_FILENAME,
    LIVE_USB_SHADER_CACHE_MAX_FILE_BYTES, LIVE_USB_TIMEZONE_FILENAME,
    LIVE_USB_VAULT_CACHE_FILENAME, LIVE_USB_WIFI_PSK_FILENAME, LiveUsbBurstOutcome,
    LiveUsbBurstRequest, LiveUsbError, LiveUsbLoadedState, LiveUsbPolicy, LiveUsbRestoreSummary,
    LiveUsbStore, LiveUsbVaultCacheOutcome, UsbFat32Lock, read_live_usb_device_file,
    validate_live_usb_device_path, verify_live_usb_markers,
};
pub use manager::{
    ACC_OFF_USB_POWER_CUT_WINDOW, CARPLAY_PAIRINGS_FILENAME, DEFAULT_ACC_OFF_QUIESCE_BUDGET,
    LoadStatus, MAX_PAIRINGS_BYTES, MAX_SETTINGS_BYTES, PersistConfig, PersistError,
    PersistManager, QUIESCE_SYNC_REMOUNT_HEADROOM, QuiesceReport, QuiesceState, SETTINGS_FILENAME,
    WriteOutcome,
};
pub use schema::{
    AM_MAX_KHZ, AM_MIN_KHZ, AudioSettings, AudioSource, AutoScreenOff, CARPLAY_PAIRINGS_SCHEMA_V1,
    CarPlayPairingRegistry, CommanderSettings, DEFAULT_TIMEZONE, DisplaySettings, FM_MAX_KHZ,
    FM_MIN_KHZ, FavoritesAction, HomeButtonMode, IlluminationMode, MAX_BACKLIGHT_LEVEL,
    MAX_PAIRED_CONTROLLERS, MAX_RADIO_PRESETS, MAX_TIMEZONE_LEN, MAX_VEHICLE_PREF_KEY_LEN,
    MAX_VEHICLE_PREFERENCES, PairedController, RadioPreset, SETTINGS_SCHEMA_V1, ScreenOffGate,
    TunerBand, TunerSettings, UserSettings, VehiclePreferences, VehicleSettingKey,
    VehicleSettingValue, WPA2_PSK_MAX_LEN, WPA2_PSK_MIN_LEN, generate_wpa2_passphrase,
    sanitize_timezone, validate_wpa2_passphrase,
};
pub use storage::{
    AccessMode, CMUBOOT_MARKER_FILE, DATA_SUBDIR_NAME, DEFAULT_DATA_MOUNT, DeviceSafety,
    DiscoveryConfig, MockStoragePlatform, MountEntry, PreservedMountFlags, StorageError,
    StorageMode, StorageOp, StoragePlatform, StoragePolicy, SysBlockInfo,
    VFAT_SECRET_MOUNT_OPTIONS, base_block_device, classify_device, discover_storage,
    find_mount_for_path, is_cmu_boot_partition, mount_options_for_fstype, native_storage_platform,
    parse_proc_mounts, verify_mount_boundary_stat, verify_removable_dir,
    verify_removable_dir_with_mode,
};
pub use vault::{
    DEFAULT_BLUEZ_RUNTIME_DIR, DEFAULT_CARPLAY_RUNTIME_DIR, DEFAULT_GUEST_RUNTIME_ROOT,
    DEFAULT_MAX_VAULT_RAW_BYTES, MAX_GUEST_ID_LEN, MAX_VAULT_ENCODED_BYTES, MAX_VAULT_ENTRIES,
    MAX_VAULT_RECURSION_DEPTH, VAULT_SCHEMA_V1, VAULTS_SUBDIR, VaultBinding, VaultError,
    VaultFileEntry, VaultKind, VaultRestoreOutcome, VaultSnapshot, VaultSyncOutcome,
    capture_runtime_dir, clamp_vault_file_mode, clear_vault_on_disk, clear_vault_on_disk_on_dev,
    guest_runtime_dir, restore_snapshot_to_runtime_dir, restore_vault_from_disk,
    restore_vault_from_disk_on_dev, sync_vault_to_disk, sync_vault_to_disk_on_dev,
    validate_guest_id, validate_vault_rel_path,
};
