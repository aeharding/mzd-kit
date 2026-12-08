// SPDX-License-Identifier: GPL-3.0-or-later
//! Exhaustive unit & integration tests for `greenlight-persist` (Issue #14).
//!
//! Covers:
//! - IEEE 802.3 CRC32 & RFC 4648 base64 codec vectors & strict rejection
//! - GLP1 header+body CRC32 framing, header-tamper/duplicate-key/short-hex detection, forward-compat
//! - Double-buffered atomic persistence + `.bak` recovery (including semantic validation fallback)
//! - Write-side `max_bytes` enforcement before `.bak` rotation
//! - FM presets, Night Trim / Auto Screen-Off (#1), Commander mapping (#2), VehiclePreferences caps, CarPlay keys
//! - Redacted `Debug` & volatile zeroization for secret keys & vault buffers
//! - Zero-brick removable storage guard (rejects Mazda eMMC usdhc3/2198000, usdhc4/219c000,
//!   112000.nand-controller, gpmi/mtd/ubi/ffx, ecspi1, ocotp, tmpfs, missing sysfs, eMMC device/type,
//!   traversal/symlinks, unmounted mountpoints, CMUBOOT partitions, leaked auto-mounts)
//! - Atomic BlueZ & CarPlay/HomeKit vault capture/sync/restore/clear, depth cap, 0700/0600 clamping,
//!   path-prefix conflict rejection, symlink/TOCTOU rejection
//! - 0.41 s ACC-OFF quiesce sequence, fast mounted-only quiesce, headroom reservation,
//!   honest `QuiescedPartial` retry, remount flag preservation, and isolated worker thread
//! - `AccessMode::ReadOnly` zero-write CLI commands (`status`, `restore`, `settings show`)
//! - Pure InMemory bench/simulator fallback & end-to-end CLI integration

use mzd_persist::{
    ACC_OFF_USB_POWER_CUT_WINDOW, AccessMode, AudioSource, AutoScreenOff, CMUBOOT_MARKER_FILE,
    CarPlayPairingRegistry, DATA_SUBDIR_NAME, DEFAULT_ACC_OFF_QUIESCE_BUDGET, DeviceSafety,
    DiscoveryConfig, FavoritesAction, HomeButtonMode, IntegrityError, LoadStatus,
    MAX_BACKLIGHT_LEVEL, MAX_RADIO_PRESETS, MAX_VAULT_RECURSION_DEPTH, MAX_VEHICLE_PREF_KEY_LEN,
    MAX_VEHICLE_PREFERENCES, MockStoragePlatform, PairedController, PersistConfig, PersistError,
    PersistManager, PreservedMountFlags, QUIESCE_SYNC_REMOUNT_HEADROOM, QuiesceState,
    SETTINGS_FILENAME, SETTINGS_SCHEMA_V1, ScreenOffGate, StorageError, StorageMode, StoragePolicy,
    SysBlockInfo, UserSettings, VAULT_SCHEMA_V1, VAULTS_SUBDIR, VFAT_SECRET_MOUNT_OPTIONS,
    VaultBinding, VaultError, VaultFileEntry, VaultKind, VaultRestoreOutcome, VaultSnapshot,
    VaultSyncOutcome, WriteOutcome, atomic_write_file, atomic_write_file_on_dev, b64_decode,
    b64_encode, base_block_device, clamp_vault_file_mode, classify_device, compute_frame_crc32,
    crc32, decode_framed, discover_storage, encode_framed, find_mount_for_path,
    mount_options_for_fstype, parse_proc_mounts, read_regular_bounded, restore_vault_from_disk,
    save_double_buffered, save_double_buffered_on_dev, sync_vault_to_disk, validate_vault_rel_path,
    verify_mount_boundary_stat, verify_removable_dir, zeroize_bytes, zeroize_string,
};
use mzd_persist::{TunerBand, VehicleSettingKey, VehicleSettingValue};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static TEST_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "greenlight-persist-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Restore write bit on dirs in case a read-only test chmodded them 0555.
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o755));
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn usb_sd_sys() -> SysBlockInfo {
    SysBlockInfo {
        removable: Some(true),
        sysfs_target: Some(
            "/sys/devices/soc0/soc/2100000.bus/2184200.usb/ci_hdrc.1/usb2/2-1/2-1.1/host0/block/sda"
                .into(),
        ),
        device_type: None,
    }
}

// ── 1. CRC32, Base64 & GLP1 Framing Tests (incl. P1-3) ───────────────────────

#[test]
fn crc32_and_base64_match_standard_vectors() {
    assert_eq!(crc32(b""), 0x0000_0000);
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);

    // RFC 4648 §10 test vectors
    let vectors = [
        (b"".as_slice(), ""),
        (b"f", "Zg=="),
        (b"fo", "Zm8="),
        (b"foo", "Zm9v"),
        (b"foob", "Zm9vYg=="),
        (b"fooba", "Zm9vYmE="),
        (b"foobar", "Zm9vYmFy"),
    ];
    for (raw, enc) in vectors {
        assert_eq!(b64_encode(raw), enc);
        assert_eq!(b64_decode(enc).unwrap(), raw);
    }

    // Strict canonical base64 rejection
    assert!(b64_decode("abc").is_err());
    assert!(b64_decode("Z===").is_err());
    assert!(b64_decode("Zh==").is_err());
    assert!(b64_decode("Zm9!").is_err());
}

#[test]
fn glp1_frame_protects_header_and_body_and_rejects_malformed_headers() {
    let settings = UserSettings::default();
    let (hdr, encoded) = encode_framed(SETTINGS_SCHEMA_V1, 7, 1_764_988_800, &settings).unwrap();
    let p = Path::new("settings.glp");

    let (dec_hdr, dec_val): (_, UserSettings) =
        decode_framed(p, SETTINGS_SCHEMA_V1, &encoded).unwrap();
    assert_eq!(dec_hdr, hdr);
    assert_eq!(dec_val, settings);

    // Flip 1 byte in JSON payload -> CRC32 caught BEFORE JSON parse!
    let mut flipped = encoded.clone();
    let last = flipped.len() - 2;
    flipped[last] ^= 0x01;
    assert!(matches!(
        decode_framed::<UserSettings>(p, SETTINGS_SCHEMA_V1, &flipped),
        Err(IntegrityError::CrcMismatch { .. })
    ));

    // P1-3: Tampering header metadata (`gen=` or `ts=`) MUST be caught by CRC32!
    let text = String::from_utf8(encoded.clone()).unwrap();
    let tampered_gen = text.replacen("gen=7", "gen=8", 1);
    assert!(matches!(
        decode_framed::<UserSettings>(p, SETTINGS_SCHEMA_V1, tampered_gen.as_bytes()),
        Err(IntegrityError::CrcMismatch { .. })
    ));
    let tampered_ts = text.replacen("ts=1764988800", "ts=1764988801", 1);
    assert!(matches!(
        decode_framed::<UserSettings>(p, SETTINGS_SCHEMA_V1, tampered_ts.as_bytes()),
        Err(IntegrityError::CrcMismatch { .. })
    ));

    // P1-3: Reject duplicate header keys and non-8-digit / signed crc32!
    let nl = text.find('\n').unwrap();
    let body = &text[nl + 1..];
    let dup_key = format!(
        "GLP1 crc32={:08x} schema=1 gen=7 gen=8 ts=1764988800 len={}\n{body}",
        hdr.crc32,
        body.len()
    );
    assert!(matches!(
        decode_framed::<UserSettings>(p, SETTINGS_SCHEMA_V1, dup_key.as_bytes()),
        Err(IntegrityError::InvalidFrame { .. })
    ));
    let signed_crc = format!(
        "GLP1 crc32=+1234567 schema=1 gen=7 ts=1764988800 len={}\n{body}",
        body.len()
    );
    assert!(matches!(
        decode_framed::<UserSettings>(p, SETTINGS_SCHEMA_V1, signed_crc.as_bytes()),
        Err(IntegrityError::InvalidFrame { .. })
    ));
    let short_crc = format!(
        "GLP1 crc32=1234 schema=1 gen=7 ts=1764988800 len={}\n{body}",
        body.len()
    );
    assert!(matches!(
        decode_framed::<UserSettings>(p, SETTINGS_SCHEMA_V1, short_crc.as_bytes()),
        Err(IntegrityError::InvalidFrame { .. })
    ));

    // Truncated write (simulated power drop) -> CRC32 caught!
    let truncated = &encoded[..encoded.len() - 10];
    assert!(matches!(
        decode_framed::<UserSettings>(p, SETTINGS_SCHEMA_V1, truncated),
        Err(IntegrityError::CrcMismatch { .. })
    ));

    // Schema version mismatch rejected
    assert!(matches!(
        decode_framed::<UserSettings>(p, 2, &encoded),
        Err(IntegrityError::UnsupportedSchema {
            got: 1,
            expected: 2,
            ..
        })
    ));

    // Forward compatibility: minimal older JSON with missing fields verifies canonical CRC & loads defaults!
    let old_body = br#"{"tuner":{"last_freq_khz":91500}}
"#;
    let old_crc = compute_frame_crc32(1, 1, 100, old_body);
    let mut old_raw = format!(
        "GLP1 crc32={old_crc:08x} schema=1 gen=1 ts=100 len={}\n",
        old_body.len()
    )
    .into_bytes();
    old_raw.extend_from_slice(old_body);
    let (_, upgraded): (_, UserSettings) = decode_framed(p, SETTINGS_SCHEMA_V1, &old_raw).unwrap();
    assert_eq!(upgraded.tuner.last_freq_khz, 91_500);
    assert_eq!(upgraded.display, UserSettings::default().display);
    assert_eq!(upgraded.commander, UserSettings::default().commander);
}

// ── 2. Schema Domain Rules (#1 Night Trim, #2 Commander, FM Presets, Keys, P2-4) ──

#[test]
fn settings_schema_sanitizes_fm_presets_night_trim_commander_and_vehicle() {
    let mut s = UserSettings::default();

    assert!(
        s.tuner
            .set_preset(0, TunerBand::Fm, 89_900, Some("  WORT  ".into()))
    );
    assert!(
        s.tuner
            .set_preset(1, TunerBand::Fm, 200_000, Some("Clamped".into()))
    );
    assert!(s.tuner.set_preset(2, TunerBand::Am, 100, None));
    assert!(
        !s.tuner
            .set_preset(MAX_RADIO_PRESETS as u8, TunerBand::Fm, 99_500, None)
    );

    assert_eq!(s.tuner.preset(0).unwrap().label.as_deref(), Some("WORT"));
    assert_eq!(s.tuner.preset(1).unwrap().freq_khz, 108_000);
    assert_eq!(s.tuner.preset(2).unwrap().freq_khz, 530);
    assert!(s.tuner.remove_preset(2));
    assert!(s.tuner.preset(2).is_none());

    // Verify Stock Mazda 74.00.324A DP0 (5000) / NP0 (150) defaults before mutation!
    assert_eq!(s.display.day_brightness, 5_000);
    assert_eq!(s.display.night_brightness, 150);

    s.display.day_brightness = 12_345;
    s.display.night_brightness = 1200;
    s.display.night_trim_offset = -400;
    s.display.auto_screen_off = AutoScreenOff::Sec30;
    s.display.auto_screen_off_gate = ScreenOffGate::NightOnly;
    s.display.backlight_ramp_ms = 50;
    assert_eq!(s.display.auto_screen_off.timeout_secs(), Some(30));

    s.commander.home_button_mode = HomeButtonMode::StockMazda;
    s.commander.favorites_action = FavoritesAction::ToggleCarPlayHome;
    s.commander.long_press_ms = 5000;

    s.audio.media_volume = 99;
    s.audio.last_source = AudioSource::FmRadio;
    s.vehicle.set(
        VehicleSettingKey::WalkAwayLock,
        VehicleSettingValue::Bool(true),
    );
    s.vehicle
        .set(VehicleSettingKey::HudHeight, VehicleSettingValue::Int(2));

    // P2-4: VehiclePreferences caps entry count, trims/truncates key lengths, drops control chars
    s.vehicle
        .entries
        .insert("bad\x07key".into(), VehicleSettingValue::Bool(true));
    s.vehicle
        .entries
        .insert("   ".into(), VehicleSettingValue::Bool(false));
    let long_key = "k".repeat(MAX_VEHICLE_PREF_KEY_LEN + 20);
    s.vehicle
        .entries
        .insert(long_key, VehicleSettingValue::Int(7));
    for i in 0..(MAX_VEHICLE_PREFERENCES + 10) {
        s.vehicle
            .entries
            .insert(format!("extra_{i:03}"), VehicleSettingValue::Int(i as i32));
    }

    s.sanitize();
    assert_eq!(s.display.day_brightness, MAX_BACKLIGHT_LEVEL);
    assert_eq!(s.display.effective_night_brightness(), 800);
    assert_eq!(s.display.backlight_ramp_ms, 100);
    assert_eq!(s.commander.long_press_ms, 1500);
    assert_eq!(s.audio.media_volume, 63);
    assert!(s.vehicle.entries.len() <= MAX_VEHICLE_PREFERENCES);
    assert!(
        s.vehicle
            .entries
            .keys()
            .all(|k| !k.is_empty() && k.len() <= MAX_VEHICLE_PREF_KEY_LEN && !k.contains('\x07'))
    );
}

#[test]
fn carplay_pairing_registry_validates_hex_keys_rejects_duplicates_and_normalizes() {
    let mut reg = CarPlayPairingRegistry {
        accessory_id: Some("AA:BB:CC:DD:EE:FF".into()),
        accessory_ltsk_hex: Some("AB".repeat(32)),
        accessory_ltpk_hex: Some("CD".repeat(32)),
        wifi_wpa2_passphrase: None,
        controllers: Vec::new(),
    };
    assert!(reg.validate().is_ok());
    reg.normalize();
    assert_eq!(
        reg.accessory_ltsk_hex.as_deref(),
        Some("ab".repeat(32).as_str())
    );
    assert_eq!(
        reg.accessory_ltpk_hex.as_deref(),
        Some("cd".repeat(32).as_str())
    );

    reg.upsert_controller(PairedController {
        controller_id: "iphone-se-01".into(),
        ltpk_hex: "AB".repeat(32),
        device_name: Some("Alex's iPhone".into()),
        bt_mac: Some("11:22:33:44:55:66".into()),
        is_admin: true,
        paired_epoch_s: 1_764_988_000,
        last_seen_epoch_s: 1_764_988_500,
    })
    .unwrap();
    assert_eq!(
        reg.find_controller("iphone-se-01").unwrap().ltpk_hex,
        "ab".repeat(32)
    );

    // P2-4: Duplicate controller_id rejected by validate()!
    let mut dup_reg = reg.clone();
    dup_reg.controllers.push(PairedController {
        controller_id: "iphone-se-01".into(),
        ltpk_hex: "ef".repeat(32),
        device_name: None,
        bt_mac: None,
        is_admin: false,
        paired_epoch_s: 0,
        last_seen_epoch_s: 0,
    });
    assert!(dup_reg.validate().is_err());

    // Reject bad key length
    assert!(
        reg.upsert_controller(PairedController {
            controller_id: "bad-key".into(),
            ltpk_hex: "deadbeef".into(),
            device_name: None,
            bt_mac: None,
            is_admin: false,
            paired_epoch_s: 0,
            last_seen_epoch_s: 0,
        })
        .is_err()
    );

    assert!(reg.remove_controller("iphone-se-01"));
    assert!(reg.find_controller("iphone-se-01").is_none());
}

// ── 3. Double-Buffered Corruption Recovery, P0-5, P1-1, P1-2, P1-6 ───────────

#[test]
fn double_buffered_settings_recovers_from_corrupt_primary_and_falls_back_on_double_corrupt() {
    let dir = TempDir::new("double-buf");

    {
        let mut mgr = PersistManager::open(
            PersistConfig::for_explicit_dir(dir.path()),
            Box::new(MockStoragePlatform::default()),
        );
        assert_eq!(mgr.settings_load_status(), &LoadStatus::FreshDefaults);

        let w1 = mgr
            .update_settings(|s| {
                s.tuner
                    .set_preset(0, TunerBand::Fm, 89_900, Some("WORT".into()));
                s.display.auto_screen_off = AutoScreenOff::Sec30;
            })
            .unwrap();
        assert_eq!(w1, WriteOutcome::Persisted { generation: 1 });

        let w2 = mgr
            .update_settings(|s| {
                s.display.auto_screen_off = AutoScreenOff::Sec60;
                s.display.night_trim_offset = -250;
            })
            .unwrap();
        assert_eq!(w2, WriteOutcome::Persisted { generation: 2 });
    }

    assert!(dir.path().join(SETTINGS_FILENAME).is_file());
    assert!(
        dir.path()
            .join(format!("{SETTINGS_FILENAME}.bak"))
            .is_file()
    );

    // Corrupt primary -> MUST recover gen 1 from `.bak`!
    fs::write(
        dir.path().join(SETTINGS_FILENAME),
        b"CORRUPTED-ZEROED-SECTOR",
    )
    .unwrap();
    {
        let mgr = PersistManager::open(
            PersistConfig::for_explicit_dir(dir.path()),
            Box::new(MockStoragePlatform::default()),
        );
        assert!(matches!(
            mgr.settings_load_status(),
            LoadStatus::RecoveredFromBackup { generation: 1, .. }
        ));
        assert_eq!(mgr.settings().display.auto_screen_off, AutoScreenOff::Sec30);
        assert_eq!(mgr.settings().tuner.preset(0).unwrap().freq_khz, 89_900);
    }

    // Corrupt BOTH primary and `.bak` -> MUST fail safe to clean defaults!
    fs::write(
        dir.path().join(format!("{SETTINGS_FILENAME}.bak")),
        b"ALSO-CORRUPT",
    )
    .unwrap();
    {
        let mgr = PersistManager::open(
            PersistConfig::for_explicit_dir(dir.path()),
            Box::new(MockStoragePlatform::default()),
        );
        assert!(matches!(
            mgr.settings_load_status(),
            LoadStatus::FallbackToDefaults { .. }
        ));
        assert_eq!(mgr.settings(), &UserSettings::default());
    }
}

#[test]
fn p0_5_save_double_buffered_rejects_oversized_payload_before_rotating_bak() {
    let dir = TempDir::new("p0-5-max-bytes");
    let small = UserSettings::default();
    save_double_buffered(
        dir.path(),
        SETTINGS_FILENAME,
        SETTINGS_SCHEMA_V1,
        1,
        &small,
        0o644,
        4096,
    )
    .unwrap();
    let orig_primary = fs::read(dir.path().join(SETTINGS_FILENAME)).unwrap();
    assert!(!dir.path().join(format!("{SETTINGS_FILENAME}.bak")).exists());

    // Attempt to save payload exceeding `max_bytes = 64` -> MUST fail BEFORE rotating `.bak`!
    let err = save_double_buffered(
        dir.path(),
        SETTINGS_FILENAME,
        SETTINGS_SCHEMA_V1,
        2,
        &small,
        0o644,
        64,
    )
    .unwrap_err();
    assert!(matches!(err, IntegrityError::TooLarge { limit: 64, .. }));
    assert_eq!(
        fs::read(dir.path().join(SETTINGS_FILENAME)).unwrap(),
        orig_primary
    );
    assert!(
        !dir.path().join(format!("{SETTINGS_FILENAME}.bak")).exists(),
        ".bak must NOT be created when oversized save is rejected"
    );
}

#[test]
fn p1_1_debug_redacts_secrets_and_zeroize_wipes_buffers() {
    let ltsk = "deadbeef01234567".repeat(4);
    let reg = CarPlayPairingRegistry {
        accessory_id: Some("AA:BB:CC:DD:EE:FF".into()),
        accessory_ltsk_hex: Some(ltsk.clone()),
        accessory_ltpk_hex: Some("11".repeat(32)),
        wifi_wpa2_passphrase: Some("PerCarSecretPsk99".into()),
        controllers: Vec::new(),
    };
    let dbg = format!("{reg:?}");
    assert!(!dbg.contains(&ltsk), "LTSK leaked in Debug: {dbg}");
    assert!(
        !dbg.contains("PerCarSecretPsk99"),
        "Wi-Fi PSK leaked in Debug: {dbg}"
    );
    assert!(dbg.contains("<redacted>"));

    let secret_b64 = b64_encode(b"TOP-SECRET-BLUEZ-LINK-KEY");
    let entry = VaultFileEntry {
        rel_path: "info".into(),
        mode: 0o600,
        size_bytes: 25,
        crc32: crc32(b"TOP-SECRET-BLUEZ-LINK-KEY"),
        data_b64: secret_b64.clone(),
    };
    let snap = VaultSnapshot {
        vault_name: "bluez".into(),
        content_crc32: 0x1234_5678,
        total_raw_bytes: 25,
        files: vec![entry.clone()],
    };
    let entry_dbg = format!("{entry:?}");
    let snap_dbg = format!("{snap:?}");
    assert!(
        !entry_dbg.contains(&secret_b64),
        "data_b64 leaked in Debug: {entry_dbg}"
    );
    assert!(
        !snap_dbg.contains(&secret_b64),
        "data_b64 leaked in Snapshot Debug: {snap_dbg}"
    );
    assert!(entry_dbg.contains("<redacted"));

    let mut bytes = vec![0xAAu8; 32];
    zeroize_bytes(&mut bytes);
    assert!(bytes.iter().all(|&b| b == 0));

    let mut s = String::from("super-secret-key-material");
    zeroize_string(&mut s);
    assert!(s.is_empty());
}

#[test]
fn p1_2_semantic_validation_errors_recover_from_bak_and_vault_checks_metadata_and_prefix_conflicts()
{
    // Part A: CarPlayPairingRegistry primary passes CRC32+JSON but fails semantic validate() -> recovers from .bak!
    let dir = TempDir::new("p1-2-pairings-bak");
    {
        let mut mgr = PersistManager::open(
            PersistConfig::for_explicit_dir(dir.path()),
            Box::new(MockStoragePlatform::default()),
        );
        mgr.update_carplay_pairings(|reg| {
            reg.accessory_id = Some("11:22:33:44:55:66".into());
            reg.accessory_ltsk_hex = Some("aa".repeat(32));
            reg.accessory_ltpk_hex = Some("bb".repeat(32));
            Ok(())
        })
        .unwrap();
    }
    // Overwrite primary with CRC32-valid GLP1 whose semantic validation fails (bad key length),
    // while rotating gen 1 into `.bak`!
    let bad_reg = CarPlayPairingRegistry {
        accessory_id: Some("11:22:33:44:55:66".into()),
        accessory_ltsk_hex: Some("not-64-hex".into()),
        accessory_ltpk_hex: None,
        wifi_wpa2_passphrase: None,
        controllers: Vec::new(),
    };
    save_double_buffered(
        dir.path(),
        mzd_persist::CARPLAY_PAIRINGS_FILENAME,
        mzd_persist::CARPLAY_PAIRINGS_SCHEMA_V1,
        2,
        &bad_reg,
        0o600,
        mzd_persist::MAX_PAIRINGS_BYTES,
    )
    .unwrap();

    let reopened = PersistManager::open(
        PersistConfig::for_explicit_dir(dir.path()),
        Box::new(MockStoragePlatform::default()),
    );
    assert!(matches!(
        reopened.pairings_load_status(),
        LoadStatus::RecoveredFromBackup { generation: 1, .. }
    ));
    assert_eq!(
        reopened.carplay_pairings().accessory_id.as_deref(),
        Some("11:22:33:44:55:66")
    );

    // Part B: Vault primary has valid outer CRC32 but tampered vault_name/content_crc32/prefix conflict -> recovers from .bak!
    let vdata = TempDir::new("p1-2-vault-bak");
    let live = TempDir::new("p1-2-vault-live");
    fs::write(live.path().join("key"), b"good-v1-key").unwrap();
    sync_vault_to_disk(vdata.path(), &VaultBinding::bluez(live.path())).unwrap();

    // Write a CRC-valid primary with a path-prefix conflict ("a" and "a/b") -> rotates valid v1 to .bak
    let vaults_dir = vdata.path().join(VAULTS_SUBDIR);
    let conflicting_snap = VaultSnapshot {
        vault_name: "bluez".into(),
        content_crc32: 0,
        total_raw_bytes: 2,
        files: vec![
            VaultFileEntry {
                rel_path: "a".into(),
                mode: 0o600,
                size_bytes: 1,
                crc32: crc32(b"x"),
                data_b64: b64_encode(b"x"),
            },
            VaultFileEntry {
                rel_path: "a/b".into(),
                mode: 0o600,
                size_bytes: 1,
                crc32: crc32(b"y"),
                data_b64: b64_encode(b"y"),
            },
        ],
    };
    save_double_buffered(
        &vaults_dir,
        "bluez.vault",
        VAULT_SCHEMA_V1,
        2,
        &conflicting_snap,
        0o600,
        mzd_persist::MAX_VAULT_ENCODED_BYTES,
    )
    .unwrap();

    let dst = TempDir::new("p1-2-vault-dst");
    let res = restore_vault_from_disk(vdata.path(), &VaultBinding::bluez(dst.path())).unwrap();
    assert_eq!(
        res,
        VaultRestoreOutcome::Restored {
            vault: VaultKind::Bluez,
            file_count: 1,
            raw_bytes: b"good-v1-key".len() as u64,
            recovered_from_backup: true,
        }
    );
    assert_eq!(fs::read(dst.path().join("key")).unwrap(), b"good-v1-key");

    // Part C: Without `.bak`, path-prefix conflict / mismatched vault_name fails BEFORE creating runtime_dir!
    fs::remove_file(vaults_dir.join("bluez.vault.bak")).unwrap();
    let untouched_parent = TempDir::new("p1-2-untouched");
    let nonexistent_runtime = untouched_parent.path().join("must-not-be-created");
    let err = restore_vault_from_disk(vdata.path(), &VaultBinding::bluez(&nonexistent_runtime))
        .unwrap_err();
    assert!(matches!(err, VaultError::CorruptEntry { .. }));
    assert!(
        !nonexistent_runtime.exists(),
        "runtime_dir must NOT be created when snapshot validation fails"
    );
}

#[test]
fn p1_6_flush_carplay_pairings_skips_when_clean_and_failed_write_leaves_no_tmp() {
    let dir = TempDir::new("p1-6-clean-skip");
    let mut mgr = PersistManager::open(
        PersistConfig::for_explicit_dir(dir.path()),
        Box::new(MockStoragePlatform::default()),
    );
    let w1 = mgr
        .update_carplay_pairings(|reg| {
            reg.accessory_id = Some("AA:BB:CC:DD:EE:FF".into());
            Ok(())
        })
        .unwrap();
    assert_eq!(w1, WriteOutcome::Persisted { generation: 1 });

    // Second flush with no dirty changes MUST skip writing and preserve generation 1!
    let w2 = mgr.flush_carplay_pairings().unwrap();
    assert_eq!(w2, WriteOutcome::Persisted { generation: 1 });
    assert_eq!(mgr.pairings_generation(), 1);

    // Plant a symlink at target filename so atomic_write_file fails cleanly and leaves zero `.tmp` files!
    let target_link = dir.path().join("blocked.glp");
    std::os::unix::fs::symlink(dir.path().join("does-not-exist"), &target_link).unwrap();
    let err = atomic_write_file(dir.path(), "blocked.glp", b"payload", 0o600).unwrap_err();
    assert!(matches!(err, IntegrityError::SymlinkRejected { .. }));
    let leftover_tmps: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(
        leftover_tmps.is_empty(),
        "leaked tmp files: {leftover_tmps:?}"
    );
}

// ── 4. Zero-Brick Removable Storage Guard Tests (incl. P0-1, P0-2, P1-4, P2-3) ──

#[test]
fn zero_brick_device_classifier_allows_removable_sd_usb_and_forbids_all_internal_flash() {
    // SAFE: Mazda Gen-1 USB SD card reader (usbh1 0424:4040 -> /dev/sda4, even if removable=0 on USB hub)
    assert_eq!(
        classify_device(
            "/dev/sda4",
            "ext4",
            &SysBlockInfo {
                removable: Some(false),
                sysfs_target: Some(
                    "/sys/devices/soc0/soc/2100000.bus/2184200.usb/ci_hdrc.1/usb2/2-1/2-1.1/host0/block/sda"
                        .into()
                ),
                device_type: None,
            }
        ),
        DeviceSafety::SafeRemovable
    );
    // SAFE: Removable USB flash drive WITH verified sysfs_target
    assert_eq!(
        classify_device(
            "/dev/sdb1",
            "vfat",
            &SysBlockInfo {
                removable: Some(true),
                sysfs_target: Some("/sys/devices/soc0/usb2/block/sdb".into()),
                device_type: None,
            }
        ),
        DeviceSafety::SafeRemovable
    );
    // SAFE: External removable SD card on non-usdhc3/4 mmcblk WITH device/type == "SD"
    assert_eq!(
        classify_device(
            "/dev/mmcblk0p4",
            "ext4",
            &SysBlockInfo {
                removable: Some(true),
                sysfs_target: Some(
                    "/sys/devices/soc0/2190000.mmc/mmc_host/mmc0/block/mmcblk0".into()
                ),
                device_type: Some("SD".into()),
            }
        ),
        DeviceSafety::SafeRemovable
    );

    // P0-2: Missing sysfs_target MUST fail closed even when removable == Some(true)!
    assert!(matches!(
        classify_device(
            "/dev/sdb1",
            "vfat",
            &SysBlockInfo {
                removable: Some(true),
                sysfs_target: None,
                device_type: None,
            }
        ),
        DeviceSafety::Unverified(_)
    ));
    assert!(matches!(
        classify_device(
            "/dev/mmcblk0p4",
            "ext4",
            &SysBlockInfo {
                removable: Some(true),
                sysfs_target: None,
                device_type: Some("SD".into()),
            }
        ),
        DeviceSafety::Unverified(_)
    ));

    // P0-2: mmcblk* with device/type == "MMC" (eMMC) or missing device/type MUST be rejected even if removable=true!
    assert!(matches!(
        classify_device(
            "/dev/mmcblk0p4",
            "ext4",
            &SysBlockInfo {
                removable: Some(true),
                sysfs_target: Some(
                    "/sys/devices/soc0/2190000.mmc/mmc_host/mmc0/block/mmcblk0".into()
                ),
                device_type: Some("MMC".into()),
            }
        ),
        DeviceSafety::ForbiddenInternalFlash(_)
    ));
    assert!(matches!(
        classify_device(
            "/dev/mmcblk0p4",
            "ext4",
            &SysBlockInfo {
                removable: Some(true),
                sysfs_target: Some(
                    "/sys/devices/soc0/2190000.mmc/mmc_host/mmc0/block/mmcblk0".into()
                ),
                device_type: None,
            }
        ),
        DeviceSafety::Unverified(_)
    ));

    // FORBIDDEN: Mazda Gen-1 internal eMMC (usdhc3 @ 2198000.mmc) & usdhc4 @ 219c000 — EVEN IF removable & SD!
    for ctrl in [
        "/sys/devices/soc0/2198000.mmc/block/mmcblk1",
        "/sys/devices/soc0/usdhc3/block/mmcblk1",
        "/sys/devices/soc0/219c000.mmc/block/mmcblk1",
        "/sys/devices/soc0/usdhc4/block/mmcblk1",
    ] {
        assert!(
            matches!(
                classify_device(
                    "/dev/mmcblk1p5",
                    "ext4",
                    &SysBlockInfo {
                        removable: Some(true),
                        sysfs_target: Some(ctrl.into()),
                        device_type: Some("SD".into()),
                    }
                ),
                DeviceSafety::ForbiddenInternalFlash(_)
            ),
            "expected ForbiddenInternalFlash for controller {ctrl}"
        );
    }

    // P0-2: Mainline Linux DT `112000.nand-controller` & `112000.gpmi` MUST be forbidden!
    for ctrl in [
        "/sys/devices/soc0/soc/112000.nand-controller/mtd/mtd0",
        "/sys/devices/soc0/soc/112000.gpmi/mtd0",
        "/sys/devices/soc0/00112000.gpmi/mtd0",
        "/sys/devices/soc0/2008000.ecspi/ecspi1/spi0.0",
        "/sys/devices/soc0/21bc000.ocotp",
    ] {
        assert!(
            matches!(
                classify_device(
                    "/dev/sda1",
                    "ext4",
                    &SysBlockInfo {
                        removable: Some(true),
                        sysfs_target: Some(ctrl.into()),
                        device_type: None,
                    }
                ),
                DeviceSafety::ForbiddenInternalFlash(_)
            ),
            "expected ForbiddenInternalFlash for {ctrl}"
        );
    }

    // FORBIDDEN: Non-removable eMMC, boot/RPMB, MTD/UBI/FlashFX
    assert!(matches!(
        classify_device(
            "/dev/mmcblk2p1",
            "ext4",
            &SysBlockInfo {
                removable: Some(false),
                sysfs_target: None,
                device_type: None,
            }
        ),
        DeviceSafety::ForbiddenInternalFlash(_)
    ));
    assert!(matches!(
        classify_device("/dev/mmcblk0boot0", "raw", &SysBlockInfo::default()),
        DeviceSafety::ForbiddenInternalFlash(_)
    ));
    for dev in ["/dev/mtdblock0", "/dev/mtd0", "/dev/ubi0_0", "/dev/ffx01p1"] {
        assert!(
            matches!(
                classify_device(dev, "ext4", &SysBlockInfo::default()),
                DeviceSafety::ForbiddenInternalFlash(_)
            ),
            "expected ForbiddenInternalFlash for {dev}"
        );
    }

    // VOLATILE RAM
    assert!(matches!(
        classify_device("tmpfs", "tmpfs", &SysBlockInfo::default()),
        DeviceSafety::VolatileRam(_)
    ));
    assert!(matches!(
        classify_device("rootfs", "rootfs", &SysBlockInfo::default()),
        DeviceSafety::VolatileRam(_)
    ));

    assert_eq!(base_block_device("/dev/sda4").as_deref(), Some("sda"));
    assert_eq!(
        base_block_device("/dev/mmcblk0p4").as_deref(),
        Some("mmcblk0")
    );
}

#[test]
fn p0_1_zero_brick_guard_rejects_traversal_symlinks_unmounted_mp_and_st_dev_mismatch() {
    let mnt = TempDir::new("p0-1-mnt");
    let outside = TempDir::new("p0-1-outside");
    let mnt_str = mnt.path().to_str().unwrap();

    let mut plat = MockStoragePlatform {
        proc_mounts: format!(
            "rootfs / rootfs rw 0 0\n/dev/sda4 {mnt_str} ext4 rw,noatime,sync 0 0\n"
        ),
        ..MockStoragePlatform::default()
    };
    plat.sys_blocks.insert("sda".into(), usb_sd_sys());

    // 1. Non-existent `..` traversal path MUST be rejected (never falls back to raw syntactic starts_with)!
    let traversal = mnt.path().join("../etc/nonexistent");
    assert!(verify_removable_dir(&traversal, &plat).is_err());

    // 2. Non-existent leaf behind a symlink pointing outside the removable mount MUST be rejected!
    let evil_link = mnt.path().join("evil_link");
    std::os::unix::fs::symlink(outside.path(), &evil_link).unwrap();
    assert!(verify_removable_dir(&evil_link.join("new_sub"), &plat).is_err());
    assert!(verify_removable_dir(&evil_link, &plat).is_err());

    // 3. Dangling symlink MUST be caught by symlink_metadata and rejected!
    let dangling = mnt.path().join("dangling_link");
    std::os::unix::fs::symlink(outside.path().join("does-not-exist"), &dangling).unwrap();
    assert!(verify_removable_dir(&dangling.join("sub"), &plat).is_err());

    // 4. Symlinked `greenlight-data` inside removable mount MUST be rejected by discover_storage!
    std::os::unix::fs::symlink(outside.path(), mnt.path().join(DATA_SUBDIR_NAME)).unwrap();
    let cfg = DiscoveryConfig {
        policy: StoragePolicy::RemovableOnly,
        access_mode: AccessMode::ReadWrite,
        explicit_dir: None,
        candidate_mounts: vec![mnt.path().to_path_buf()],
        allow_auto_mount: false,
    };
    let mode = discover_storage(&cfg, &mut plat);
    assert!(
        !mode.is_persistent(),
        "symlinked greenlight-data must NOT be accepted for persistence"
    );
    assert!(
        fs::read_dir(outside.path()).unwrap().next().is_none(),
        "outside target must stay completely untouched"
    );
    fs::remove_file(mnt.path().join(DATA_SUBDIR_NAME)).unwrap();

    // 5. Unmounted mountpoint (`st_dev == parent.st_dev`) MUST be rejected!
    assert!(
        verify_mount_boundary_stat(mnt.path()).is_err(),
        "regular non-mount dir must fail stat(mp).st_dev != stat(mp/..).st_dev"
    );
    plat.unmounted_mount_points.insert(mnt.path().to_path_buf());
    assert!(verify_removable_dir(&mnt.path().join(DATA_SUBDIR_NAME), &plat).is_err());
    plat.unmounted_mount_points.clear();

    // 6. Post-open unmount / st_dev change MUST abort writes (never recreate vanished dir)!
    let real_dev = fs::metadata(mnt.path()).unwrap().dev();
    let wrong_dev = real_dev.wrapping_add(1);
    let err = atomic_write_file_on_dev(mnt.path(), "settings.glp", b"abc", 0o644, Some(wrong_dev))
        .unwrap_err();
    assert!(matches!(err, IntegrityError::MountBoundaryViolation { .. }));

    let vanished = mnt.path().join("vanished_mount");
    let err2 = save_double_buffered_on_dev(
        &vanished,
        SETTINGS_FILENAME,
        SETTINGS_SCHEMA_V1,
        1,
        &UserSettings::default(),
        0o644,
        4096,
        Some(real_dev),
    )
    .unwrap_err();
    assert!(matches!(err2, IntegrityError::Io { .. }));
    assert!(
        !vanished.exists(),
        "atomic write must NEVER recreate a vanished mountpoint via create_dir_all"
    );

    // 7. Pre-planted `.gl_write_probe` symlink is NEVER truncated or followed!
    let canary = outside.path().join("canary.txt");
    fs::write(&canary, b"INTACT-CANARY").unwrap();
    let data_dir = mnt.path().join(DATA_SUBDIR_NAME);
    fs::create_dir(&data_dir).unwrap();
    std::os::unix::fs::symlink(&canary, data_dir.join(".gl_write_probe")).unwrap();
    let mode_ok = discover_storage(&cfg, &mut plat);
    assert!(mode_ok.is_persistent());
    assert_eq!(fs::read(&canary).unwrap(), b"INTACT-CANARY");
}

#[test]
fn p0_2_device_symlink_canonicalization_cmuboot_skip_and_automount_umount_cleanup() {
    // Case A: `/dev/disk/by-id/emmc` -> `/dev/mmcblk1p5` canonicalized and rejected!
    let mnt = TempDir::new("p0-2-symlink-dev");
    let mnt_str = mnt.path().to_str().unwrap();
    let mut plat = MockStoragePlatform {
        proc_mounts: format!("/dev/disk/by-id/emmc {mnt_str} ext4 rw,noatime 0 0\n"),
        ..MockStoragePlatform::default()
    };
    plat.device_symlinks.insert(
        PathBuf::from("/dev/disk/by-id/emmc"),
        PathBuf::from("/dev/mmcblk1p5"),
    );
    plat.sys_blocks.insert(
        "mmcblk1".into(),
        SysBlockInfo {
            removable: Some(false),
            sysfs_target: Some("/sys/devices/soc0/2198000.mmc/block/mmcblk1".into()),
            device_type: Some("MMC".into()),
        },
    );
    assert!(verify_removable_dir(mnt.path(), &plat).is_err());

    // Case B: Already-mounted CMUBOOT partition (contains cmu-boot.toml) MUST be skipped!
    let boot_mnt = TempDir::new("p0-2-cmuboot-mounted");
    fs::write(
        boot_mnt.path().join(CMUBOOT_MARKER_FILE),
        b"kernel = 'zImage'\n",
    )
    .unwrap();
    let boot_str = boot_mnt.path().to_str().unwrap();
    let mut plat_boot = MockStoragePlatform {
        proc_mounts: format!("/dev/sda1 {boot_str} vfat rw,noatime 0 0\n"),
        ..MockStoragePlatform::default()
    };
    plat_boot.sys_blocks.insert("sda".into(), usb_sd_sys());
    let cfg_boot = DiscoveryConfig {
        policy: StoragePolicy::RemovableOnly,
        access_mode: AccessMode::ReadWrite,
        explicit_dir: None,
        candidate_mounts: vec![boot_mnt.path().to_path_buf()],
        allow_auto_mount: false,
    };
    assert!(!discover_storage(&cfg_boot, &mut plat_boot).is_persistent());
    assert!(!boot_mnt.path().join(DATA_SUBDIR_NAME).exists());
}

#[test]
fn discovery_rejects_internal_emmc_prefers_p4_removable_and_falls_back_to_in_memory() {
    let fake_mnt = TempDir::new("fake-p4-mnt");
    let mnt_str = fake_mnt.path().to_str().unwrap();

    // Case A: Mountpoint backed by internal eMMC (usdhc3) -> REJECTED -> InMemory fallback!
    let mut plat_emmc = MockStoragePlatform {
        proc_mounts: format!("/dev/mmcblk1p5 {mnt_str} ext4 rw,relatime 0 0\n"),
        ..MockStoragePlatform::default()
    };
    plat_emmc.sys_blocks.insert(
        "mmcblk1".into(),
        SysBlockInfo {
            removable: Some(false),
            sysfs_target: Some("/sys/devices/soc0/2198000.mmc/block/mmcblk1".into()),
            device_type: Some("MMC".into()),
        },
    );
    let cfg_emmc = DiscoveryConfig {
        policy: StoragePolicy::RemovableOnly,
        access_mode: AccessMode::ReadWrite,
        explicit_dir: None,
        candidate_mounts: vec![fake_mnt.path().to_path_buf()],
        allow_auto_mount: false,
    };
    let mode_emmc = discover_storage(&cfg_emmc, &mut plat_emmc);
    assert!(!mode_emmc.is_persistent());

    // Case B: Mountpoint backed by removable USB media -> ACCEPTED!
    let mut plat_sd = MockStoragePlatform {
        proc_mounts: format!(
            "rootfs / rootfs rw 0 0\n/dev/sda4 {mnt_str} ext4 rw,noatime,sync 0 0\n"
        ),
        ..MockStoragePlatform::default()
    };
    plat_sd.sys_blocks.insert("sda".into(), usb_sd_sys());
    let mode_sd = discover_storage(&cfg_emmc, &mut plat_sd);
    assert!(matches!(
        mode_sd,
        StorageMode::Persistent {
            ref backing_device,
            ref mount_point,
            read_only: false,
            expected_st_dev: Some(_),
            ..
        } if backing_device.as_deref() == Some("/dev/sda4")
            && mount_point.as_deref() == Some(fake_mnt.path())
    ));

    // Default DiscoveryConfig must never auto-mount or include `/mnt/usb`!
    let def_cfg = DiscoveryConfig::default();
    assert!(!def_cfg.allow_auto_mount);
    assert!(
        !def_cfg
            .candidate_mounts
            .iter()
            .any(|p| p == Path::new("/mnt/usb"))
    );

    // P2-3: Mount path lookup & `/proc/mounts` unescaping (spaces, tabs, newlines, backslashes)
    let parsed = parse_proc_mounts(
        "rootfs / rootfs rw 0 0\n/dev/sda1 /mnt/my\\040usb vfat rw 0 0\n/dev/sda4 /mnt/my\\040usb/data\\012line\\134040 ext4 rw,noatime,sync 0 0\n",
    );
    let m = find_mount_for_path(
        &parsed,
        Path::new("/mnt/my usb/data\nline\\040/settings.glp"),
    )
    .unwrap();
    assert_eq!(m.device, "/dev/sda4");
    assert_eq!(m.options, "rw,noatime,sync");
}

#[test]
fn p1_4_read_only_access_mode_accepts_ro_mount_with_zero_writes() {
    let ro_mnt = TempDir::new("p1-4-ro-mnt");
    let data_dir = ro_mnt.path().join(DATA_SUBDIR_NAME);
    fs::create_dir(&data_dir).unwrap();

    // Pre-populate settings + bluez vault while writable
    let bt_src = TempDir::new("p1-4-bt-src");
    fs::write(bt_src.path().join("link.key"), b"ro-link-key").unwrap();
    {
        let mut wmgr = PersistManager::open(
            PersistConfig::for_explicit_dir(&data_dir)
                .with_vault(VaultBinding::bluez(bt_src.path())),
            Box::new(MockStoragePlatform::default()),
        );
        wmgr.update_settings(|s| s.display.day_brightness = 3333)
            .unwrap();
        wmgr.sync_all_vaults().unwrap();
    }

    // Lock directory read-only (`0555`) AND mark mount `ro` in `/proc/mounts`!
    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let mnt_str = ro_mnt.path().to_str().unwrap();
    let mut plat = MockStoragePlatform {
        proc_mounts: format!("/dev/sda4 {mnt_str} ext4 ro,noatime 0 0\n"),
        ..MockStoragePlatform::default()
    };
    plat.sys_blocks.insert("sda".into(), usb_sd_sys());

    let bt_dst = TempDir::new("p1-4-bt-dst");
    let cfg = PersistConfig {
        discovery: DiscoveryConfig {
            policy: StoragePolicy::RemovableOnly,
            access_mode: AccessMode::ReadOnly,
            explicit_dir: None,
            candidate_mounts: vec![ro_mnt.path().to_path_buf()],
            allow_auto_mount: false,
        },
        vaults: vec![VaultBinding::bluez(bt_dst.path())],
    };

    let mut mgr = PersistManager::open(cfg, Box::new(plat));
    assert!(mgr.storage_mode().is_persistent());
    assert!(mgr.storage_mode().is_read_only());
    assert_eq!(mgr.settings().display.day_brightness, 3333);

    // Restoring vaults from RO mount MUST succeed with ZERO writes to SD card!
    let restored = mgr.restore_all_vaults().unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(
        fs::read(bt_dst.path().join("link.key")).unwrap(),
        b"ro-link-key"
    );

    // Any attempted write in ReadOnly mode MUST fail cleanly!
    assert!(mgr.update_settings(|s| s.audio.muted = true).is_err());
    assert!(mgr.sync_all_vaults().is_err());

    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o755)).unwrap();
}

// ── 5. BlueZ & CarPlay/HomeKit Atomic Key Vault Tests (incl. P0-3, P1-5, P2-4) ──

#[test]
fn atomic_bluez_and_carplay_vaults_sync_dedup_preserve_0600_and_recover_from_backup() {
    let data = TempDir::new("vault-data");
    let bt_live = TempDir::new("bt-live");
    let bt_restored = TempDir::new("bt-restored");

    let dev_dir = bt_live.path().join("AA:BB:CC:DD:EE:01/11:22:33:44:55:66");
    fs::create_dir_all(&dev_dir).unwrap();
    let info_path = dev_dir.join("info");
    let info_v1 =
        b"[General]\nName=Alex iPhone\nTrusted=true\n[LinkKey]\nKey=0123456789ABCDEF0123456789ABCDEF\n";
    fs::write(&info_path, info_v1).unwrap();
    fs::set_permissions(&info_path, fs::Permissions::from_mode(0o600)).unwrap();

    let binding = VaultBinding::bluez(bt_live.path());

    // Sync #1 -> Persisted (gen 1) AND `vaults/` created with exact `0700` mode!
    let r1 = sync_vault_to_disk(data.path(), &binding).unwrap();
    assert!(matches!(
        r1,
        VaultSyncOutcome::Synced {
            vault: VaultKind::Bluez,
            file_count: 1,
            generation: 1,
            ..
        }
    ));
    let vaults_mode = fs::metadata(data.path().join(VAULTS_SUBDIR))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(vaults_mode, 0o700, "vaults/ dir MUST be created 0700");

    // Sync #2 with zero changes -> Unchanged (0 writes to SD!)
    let r2 = sync_vault_to_disk(data.path(), &binding).unwrap();
    assert_eq!(
        r2,
        VaultSyncOutcome::Unchanged {
            vault: VaultKind::Bluez,
            file_count: 1
        }
    );

    // Update pairing key -> Sync #3 rotates gen 1 into `.bak` and writes gen 2!
    let info_v2 =
        b"[General]\nName=Alex iPhone\nTrusted=true\n[LinkKey]\nKey=FEDCBA9876543210FEDCBA9876543210\n";
    fs::write(&info_path, info_v2).unwrap();
    let r3 = sync_vault_to_disk(data.path(), &binding).unwrap();
    assert!(matches!(r3, VaultSyncOutcome::Synced { generation: 2, .. }));

    // Restore into clean cold-boot tmpfs dir -> exact bytes + exact 0600 file / 0700 dir mode!
    let restore_binding = VaultBinding::bluez(bt_restored.path());
    let res = restore_vault_from_disk(data.path(), &restore_binding).unwrap();
    assert_eq!(
        res,
        VaultRestoreOutcome::Restored {
            vault: VaultKind::Bluez,
            file_count: 1,
            raw_bytes: info_v2.len() as u64,
            recovered_from_backup: false,
        }
    );
    let restored_info = bt_restored
        .path()
        .join("AA:BB:CC:DD:EE:01/11:22:33:44:55:66/info");
    assert_eq!(fs::read(&restored_info).unwrap(), info_v2);
    assert_eq!(
        fs::metadata(&restored_info).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(bt_restored.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    // Corrupt primary bluez.vault -> restore automatically recovers gen 1 from bluez.vault.bak!
    let primary_vault = data.path().join(VAULTS_SUBDIR).join("bluez.vault");
    fs::write(&primary_vault, b"TRUNCATED-VAULT").unwrap();
    let bt_recovered = TempDir::new("bt-recovered");
    let rec_res =
        restore_vault_from_disk(data.path(), &VaultBinding::bluez(bt_recovered.path())).unwrap();
    assert_eq!(
        rec_res,
        VaultRestoreOutcome::Restored {
            vault: VaultKind::Bluez,
            file_count: 1,
            raw_bytes: info_v1.len() as u64,
            recovered_from_backup: true,
        }
    );
    assert_eq!(
        fs::read(
            bt_recovered
                .path()
                .join("AA:BB:CC:DD:EE:01/11:22:33:44:55:66/info")
        )
        .unwrap(),
        info_v1
    );
}

#[test]
fn p0_3_atomic_write_and_vault_harden_symlinks_permissions_and_vfat_mount_options() {
    // 1. Pre-planted `{filename}.tmp` symlink MUST NOT be followed or clobbered!
    let dir = TempDir::new("p0-3-tmp-symlink");
    let outside = TempDir::new("p0-3-outside");
    let victim = outside.path().join("victim.txt");
    fs::write(&victim, b"DO-NOT-TOUCH").unwrap();
    std::os::unix::fs::symlink(&victim, dir.path().join("settings.glp.tmp")).unwrap();

    atomic_write_file(dir.path(), "settings.glp", b"fresh-data", 0o600).unwrap();
    assert_eq!(fs::read(&victim).unwrap(), b"DO-NOT-TOUCH");
    assert_eq!(
        fs::read(dir.path().join("settings.glp")).unwrap(),
        b"fresh-data"
    );
    assert_eq!(
        fs::metadata(dir.path().join("settings.glp"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // 2. Symlinked target directory rejected by atomic_write_file!
    let sym_dir = outside.path().join("sym_dir");
    std::os::unix::fs::symlink(dir.path(), &sym_dir).unwrap();
    assert!(matches!(
        atomic_write_file(&sym_dir, "test.glp", b"x", 0o600),
        Err(IntegrityError::SymlinkRejected { .. })
    ));

    // 3. read_regular_bounded rejects symlinks via O_NOFOLLOW!
    let sym_file = dir.path().join("sym.glp");
    std::os::unix::fs::symlink(&victim, &sym_file).unwrap();
    assert!(matches!(
        read_regular_bounded(&sym_file, 1024),
        Err(IntegrityError::SymlinkRejected { .. })
    ));

    // 4. restore_vault_from_disk rejects symlinked `runtime_dir`, symlinked parent, and symlinked `vaults/`!
    let vdata = TempDir::new("p0-3-vault-data");
    let live = TempDir::new("p0-3-vault-live");
    let perm_file = live.path().join("wide.key");
    fs::write(&perm_file, b"secret-777").unwrap();
    fs::set_permissions(&perm_file, fs::Permissions::from_mode(0o777)).unwrap();
    sync_vault_to_disk(vdata.path(), &VaultBinding::carplay_homekit(live.path())).unwrap();

    let real_dst = TempDir::new("p0-3-real-dst");
    let link_runtime = outside.path().join("runtime_link");
    std::os::unix::fs::symlink(real_dst.path(), &link_runtime).unwrap();
    assert!(matches!(
        restore_vault_from_disk(vdata.path(), &VaultBinding::carplay_homekit(&link_runtime)),
        Err(VaultError::SymlinkRejected(_))
    ));
    assert!(matches!(
        restore_vault_from_disk(
            vdata.path(),
            &VaultBinding::carplay_homekit(link_runtime.join("nested"))
        ),
        Err(VaultError::SymlinkRejected(_))
    ));

    // 5. Restored file mode clamped to owner-only `(mode & 0o600) | 0o400`!
    assert_eq!(clamp_vault_file_mode(0o777), 0o600);
    assert_eq!(clamp_vault_file_mode(0o644), 0o600);
    assert_eq!(clamp_vault_file_mode(0o600), 0o600);
    assert_eq!(clamp_vault_file_mode(0o400), 0o400);
    assert_eq!(clamp_vault_file_mode(0o000), 0o400);

    let clamped_dst = TempDir::new("p0-3-clamped-dst");
    restore_vault_from_disk(
        vdata.path(),
        &VaultBinding::carplay_homekit(clamped_dst.path()),
    )
    .unwrap();
    let restored_mode = fs::metadata(clamped_dst.path().join("wide.key"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        restored_mode, 0o600,
        "0777 vault entry MUST be clamped to 0600 on restore"
    );

    // 6. Symlinked `vaults/` directory rejected!
    let sym_vdata = TempDir::new("p0-3-sym-vdata");
    std::os::unix::fs::symlink(
        vdata.path().join(VAULTS_SUBDIR),
        sym_vdata.path().join(VAULTS_SUBDIR),
    )
    .unwrap();
    assert!(matches!(
        restore_vault_from_disk(
            sym_vdata.path(),
            &VaultBinding::carplay_homekit(real_dst.path())
        ),
        Err(VaultError::SymlinkRejected(_))
    ));

    // 7. vfat mount options enforce owner-only 0600 files & 0700 dirs!
    assert_eq!(
        mount_options_for_fstype("vfat"),
        Some(VFAT_SECRET_MOUNT_OPTIONS)
    );
    assert!(VFAT_SECRET_MOUNT_OPTIONS.contains("fmask=0177"));
    assert!(VFAT_SECRET_MOUNT_OPTIONS.contains("dmask=0077"));
    assert_eq!(mount_options_for_fstype("ext4"), None);
}

#[test]
fn vault_rejects_path_traversal_symlinks_size_caps_depth_cap_and_fat32_names() {
    for bad in [
        "",
        "/etc/passwd",
        "../secret",
        "a/../b",
        "a/./b",
        "a\\b",
        "a//b",
    ] {
        assert!(
            matches!(
                validate_vault_rel_path(bad),
                Err(VaultError::InvalidEntryPath { .. })
            ),
            "expected InvalidEntryPath for {bad:?}"
        );
    }

    // P2-4: Reject FAT32 reserved device names in VaultKind::validate()
    for reserved in ["con", "aux", "nul", "prn", "com1", "com9", "lpt1", "lpt9"] {
        assert!(
            matches!(
                VaultKind::Custom(reserved.into()).validate(),
                Err(VaultError::InvalidName(_))
            ),
            "expected InvalidName for FAT32 reserved name {reserved:?}"
        );
    }

    // Reject symlink inside runtime dir during capture
    let data = TempDir::new("vault-sym-data");
    let live = TempDir::new("vault-sym-live");
    let outside = TempDir::new("vault-sym-outside");
    let secret = outside.path().join("passwd");
    fs::write(&secret, b"root:x:0:0").unwrap();
    std::os::unix::fs::symlink(&secret, live.path().join("leak")).unwrap();

    let err =
        sync_vault_to_disk(data.path(), &VaultBinding::carplay_homekit(live.path())).unwrap_err();
    assert!(matches!(err, VaultError::SymlinkRejected(_)));

    // Enforce size cap
    let data_cap = TempDir::new("vault-cap-data");
    let live_cap = TempDir::new("vault-cap-live");
    fs::write(live_cap.path().join("huge.bin"), vec![0x55u8; 2048]).unwrap();
    let mut binding = VaultBinding::carplay_homekit(live_cap.path());
    binding.max_raw_bytes = 1024;
    let err = sync_vault_to_disk(data_cap.path(), &binding).unwrap_err();
    assert!(matches!(err, VaultError::SizeLimitExceeded { limit: 1024 }));

    // P1-5: Enforce MAX_VAULT_RECURSION_DEPTH (16)
    let deep_data = TempDir::new("vault-depth-data");
    let deep_live = TempDir::new("vault-depth-live");
    let mut cur = deep_live.path().to_path_buf();
    for i in 0..=(MAX_VAULT_RECURSION_DEPTH + 1) {
        cur.push(format!("d{i}"));
    }
    fs::create_dir_all(&cur).unwrap();
    fs::write(cur.join("leaf"), b"too-deep").unwrap();
    let err =
        sync_vault_to_disk(deep_data.path(), &VaultBinding::bluez(deep_live.path())).unwrap_err();
    assert!(matches!(
        err,
        VaultError::DepthLimitExceeded {
            limit: MAX_VAULT_RECURSION_DEPTH
        }
    ));
}

#[test]
fn p1_5_clear_vault_persists_empty_snapshot_so_unpaired_devices_do_not_resurrect() {
    let data = TempDir::new("p1-5-clear-data");
    let bt_live = TempDir::new("p1-5-clear-live");
    fs::write(bt_live.path().join("device.info"), b"paired-phone").unwrap();

    let mut mgr = PersistManager::open(
        PersistConfig::for_explicit_dir(data.path())
            .with_vault(VaultBinding::bluez(bt_live.path())),
        Box::new(MockStoragePlatform::default()),
    );
    let synced = mgr.sync_all_vaults().unwrap();
    assert!(matches!(
        synced[0],
        VaultSyncOutcome::Synced {
            file_count: 1,
            generation: 1,
            ..
        }
    ));

    // User unpairs last Bluetooth phone -> remove file and explicitly clear vault!
    fs::remove_file(bt_live.path().join("device.info")).unwrap();
    let cleared = mgr.clear_vault(&VaultKind::Bluez).unwrap();
    assert_eq!(
        cleared,
        VaultSyncOutcome::Cleared {
            vault: VaultKind::Bluez,
            generation: 2
        }
    );

    // Cold boot restore MUST restore 0 files (NOT resurrect `device.info` from `.bak`!)
    let bt_cold = TempDir::new("p1-5-clear-cold");
    let res = restore_vault_from_disk(data.path(), &VaultBinding::bluez(bt_cold.path())).unwrap();
    assert_eq!(
        res,
        VaultRestoreOutcome::Restored {
            vault: VaultKind::Bluez,
            file_count: 0,
            raw_bytes: 0,
            recovered_from_backup: false,
        }
    );
    assert!(!bt_cold.path().join("device.info").exists());
}

// ── 6. 0.41 s ACC-OFF Power-Drop Quiesce & In-Memory Fallback Tests (incl. P0-4) ──

#[test]
fn acc_off_quiesce_flushes_dirty_state_syncs_fs_remounts_ro_and_defers_later_writes() {
    let mnt = TempDir::new("quiesce-mnt");
    let bt_live = TempDir::new("quiesce-bt");
    let mnt_str = mnt.path().to_str().unwrap();

    fs::write(
        bt_live.path().join("settings"),
        b"[General]\nPowered=true\n",
    )
    .unwrap();

    let mut plat = MockStoragePlatform {
        proc_mounts: format!("/dev/sda4 {mnt_str} ext4 rw,noatime,sync 0 0\n"),
        ..MockStoragePlatform::default()
    };
    plat.sys_blocks.insert("sda".into(), usb_sd_sys());

    let cfg = PersistConfig {
        discovery: DiscoveryConfig {
            policy: StoragePolicy::RemovableOnly,
            access_mode: AccessMode::ReadWrite,
            explicit_dir: None,
            candidate_mounts: vec![mnt.path().to_path_buf()],
            allow_auto_mount: false,
        },
        vaults: vec![VaultBinding::bluez(bt_live.path())],
    };

    let mut mgr = PersistManager::open(cfg, Box::new(plat));
    assert!(mgr.storage_mode().is_persistent());
    let data_dir = mgr.storage_mode().data_dir().unwrap().to_path_buf();

    mgr.mutate_settings_deferred(|s| {
        s.display.auto_screen_off = AutoScreenOff::Sec15;
        s.display.night_trim_offset = -300;
    });
    assert!(mgr.settings_dirty());

    let report = mgr.quiesce_for_power_loss(DEFAULT_ACC_OFF_QUIESCE_BUDGET);
    assert!(report.within_power_cut_window);
    assert!(report.elapsed < ACC_OFF_USB_POWER_CUT_WINDOW);
    assert!(report.flushed_settings);
    assert_eq!(report.synced_vaults, vec![VaultKind::Bluez]);
    assert!(report.filesystem_synced);
    assert!(report.remounted_read_only);
    assert!(report.warnings.is_empty());
    assert_eq!(mgr.quiesce_state(), QuiesceState::ReadOnlyQuiesced);
    assert!(!mgr.settings_dirty());

    // Subsequent mutations while quiesced stay in RAM
    let deferred = mgr
        .update_settings(|s| {
            s.audio.media_volume = 10;
        })
        .unwrap();
    assert_eq!(deferred, WriteOutcome::DeferredQuiesced);
    assert_eq!(mgr.settings().audio.media_volume, 10);

    // Second quiesce is a true idempotent no-op
    let rep2 = mgr.quiesce_for_power_loss(DEFAULT_ACC_OFF_QUIESCE_BUDGET);
    assert!(!rep2.flushed_settings);
    assert!(rep2.synced_vaults.is_empty());
    assert!(rep2.filesystem_synced);
    assert!(rep2.remounted_read_only);

    // ACC turned back ON before VIP deep sleep -> resume_writable() remounts RW and flushes!
    mgr.resume_writable().unwrap();
    assert_eq!(mgr.quiesce_state(), QuiesceState::Active);
    let flushed_after_resume = mgr.flush_settings().unwrap();
    assert_eq!(
        flushed_after_resume,
        WriteOutcome::Persisted { generation: 2 }
    );

    let reloaded = PersistManager::open(
        PersistConfig::for_explicit_dir(&data_dir),
        Box::new(MockStoragePlatform::default()),
    );
    assert_eq!(
        reloaded.settings().display.auto_screen_off,
        AutoScreenOff::Sec15
    );
    assert_eq!(reloaded.settings().display.night_trim_offset, -300);
    assert_eq!(reloaded.settings().audio.media_volume, 10);
}

#[test]
fn quiesce_with_tight_budget_reserves_headroom_for_syncfs_and_remount_ro() {
    let mnt = TempDir::new("quiesce-headroom");
    let mnt_str = mnt.path().to_str().unwrap();

    let mut plat = MockStoragePlatform {
        proc_mounts: format!("/dev/sda4 {mnt_str} ext4 rw,noatime,sync 0 0\n"),
        ..MockStoragePlatform::default()
    };
    plat.sys_blocks.insert("sda".into(), usb_sd_sys());

    let cfg = PersistConfig {
        discovery: DiscoveryConfig {
            policy: StoragePolicy::RemovableOnly,
            access_mode: AccessMode::ReadWrite,
            explicit_dir: None,
            candidate_mounts: vec![mnt.path().to_path_buf()],
            allow_auto_mount: false,
        },
        vaults: Vec::new(),
    };

    let mut mgr = PersistManager::open(cfg, Box::new(plat));
    mgr.mutate_settings_deferred(|s| s.audio.muted = true);

    // P0-4: Budget <= QUIESCE_SYNC_REMOUNT_HEADROOM (e.g. 50 ms < 60 ms) skips optional writes
    // so syncfs + remount_ro are guaranteed headroom inside the 410 ms rail-hold window!
    let report = mgr.quiesce_for_power_loss(QUIESCE_SYNC_REMOUNT_HEADROOM);
    assert!(report.skipped_due_to_budget);
    assert!(!report.flushed_settings);
    assert!(report.filesystem_synced);
    assert!(report.remounted_read_only);
    assert_eq!(mgr.quiesce_state(), QuiesceState::ReadOnlyQuiesced);
}

#[test]
fn p0_4_quiesce_partial_state_honestly_retries_ebusy_and_preserves_mount_flags() {
    // 1. Remount flag preservation parser covers noatime, sync, nosuid, nodev, noexec
    let parsed = PreservedMountFlags::from_proc_options("ro,noatime,sync,nosuid,nodev,noexec");
    assert!(parsed.noatime);
    assert!(parsed.synchronous);
    assert!(parsed.nosuid);
    assert!(parsed.nodev);
    assert!(parsed.noexec);

    // 2. First quiesce encounters EBUSY on remount_ro -> records QuiescedPartial (NEVER lies!);
    //    second quiesce retries ONLY remount_ro and succeeds into ReadOnlyQuiesced!
    let mnt = TempDir::new("quiesce-ebusy-retry");
    let mnt_str = mnt.path().to_str().unwrap();

    let mut plat = MockStoragePlatform {
        proc_mounts: format!("/dev/sda4 {mnt_str} ext4 rw,noatime,sync 0 0\n"),
        ..MockStoragePlatform::default()
    };
    plat.sys_blocks.insert("sda".into(), usb_sd_sys());
    plat.remount_ro_queue
        .push_back(Err(StorageError::RemountFailed("EBUSY".into())));
    plat.remount_ro_queue.push_back(Ok(()));

    let cfg = PersistConfig {
        discovery: DiscoveryConfig {
            policy: StoragePolicy::RemovableOnly,
            access_mode: AccessMode::ReadWrite,
            explicit_dir: None,
            candidate_mounts: vec![mnt.path().to_path_buf()],
            allow_auto_mount: false,
        },
        vaults: Vec::new(),
    };

    let mut mgr = PersistManager::open(cfg, Box::new(plat));
    let rep1 = mgr.quiesce_for_power_loss(DEFAULT_ACC_OFF_QUIESCE_BUDGET);
    assert!(rep1.filesystem_synced);
    assert!(!rep1.remounted_read_only);
    assert!(!rep1.warnings.is_empty());
    assert_eq!(
        mgr.quiesce_state(),
        QuiesceState::QuiescedPartial {
            filesystem_synced: true,
            remounted_read_only: false,
        }
    );

    // Retry once EBUSY clears -> MUST retry remount_ro (and NOT re-run syncfs) and reach ReadOnlyQuiesced!
    let rep2 = mgr.quiesce_for_power_loss(DEFAULT_ACC_OFF_QUIESCE_BUDGET);
    assert!(rep2.filesystem_synced);
    assert!(rep2.remounted_read_only);
    assert!(rep2.warnings.is_empty());
    assert_eq!(mgr.quiesce_state(), QuiesceState::ReadOnlyQuiesced);
}

#[test]
fn p0_4_quiesce_mounted_only_never_automounts_or_creates_data_dir() {
    // Unmounted partition -> InMemory no-op; already-mounted RW partition -> syncs + remounts RO
    // without creating `greenlight-data`!
    let auto_mp = TempDir::new("p0-4-no-automount");
    let mut plat = MockStoragePlatform {
        proc_mounts: "rootfs / rootfs rw 0 0\n".into(),
        existing_devices: vec![PathBuf::from("/dev/sda4")],
        ..MockStoragePlatform::default()
    };
    plat.sys_blocks.insert("sda".into(), usb_sd_sys());

    let cfg = PersistConfig {
        discovery: DiscoveryConfig {
            policy: StoragePolicy::RemovableOnly,
            access_mode: AccessMode::ReadWrite,
            explicit_dir: None,
            candidate_mounts: vec![auto_mp.path().to_path_buf()],
            allow_auto_mount: true,
        },
        vaults: Vec::new(),
    };

    let rep = PersistManager::quiesce_mounted_only(
        cfg,
        Box::new(plat),
        Instant::now(),
        DEFAULT_ACC_OFF_QUIESCE_BUDGET,
    );
    assert!(!rep.storage_was_persistent);
    assert!(rep.within_power_cut_window);
    assert!(!auto_mp.path().join(DATA_SUBDIR_NAME).exists());

    let mounted = TempDir::new("p0-4-mounted-only");
    let mounted_str = mounted.path().to_str().unwrap();
    let mut plat_mounted = MockStoragePlatform {
        proc_mounts: format!("/dev/sda4 {mounted_str} ext4 rw,noatime,sync 0 0\n"),
        ..MockStoragePlatform::default()
    };
    plat_mounted.sys_blocks.insert("sda".into(), usb_sd_sys());
    let cfg_mounted = PersistConfig {
        discovery: DiscoveryConfig {
            policy: StoragePolicy::RemovableOnly,
            access_mode: AccessMode::QuiesceFast,
            explicit_dir: None,
            candidate_mounts: vec![mounted.path().to_path_buf()],
            allow_auto_mount: false,
        },
        vaults: Vec::new(),
    };
    let wrep = PersistManager::quiesce_mounted_only(
        cfg_mounted,
        Box::new(plat_mounted),
        Instant::now(),
        DEFAULT_ACC_OFF_QUIESCE_BUDGET,
    );
    assert!(wrep.storage_was_persistent);
    assert!(wrep.filesystem_synced);
    assert!(wrep.remounted_read_only);
    assert!(wrep.within_power_cut_window);
    assert!(!mounted.path().join(DATA_SUBDIR_NAME).exists());
}

#[test]
fn in_memory_fallback_works_cleanly_for_bench_and_simulator() {
    let mut mgr = PersistManager::open(
        PersistConfig::in_memory(),
        Box::new(MockStoragePlatform::default()),
    );
    assert!(!mgr.storage_mode().is_persistent());
    assert_eq!(mgr.settings_load_status(), &LoadStatus::InMemoryDefaults);

    let out = mgr
        .update_settings(|s| {
            s.commander.favorites_action = FavoritesAction::ToggleScreenOff;
            s.tuner
                .set_preset(0, TunerBand::Fm, 93_100, Some("WXRT".into()));
        })
        .unwrap();
    assert_eq!(out, WriteOutcome::InMemoryOnly);
    assert_eq!(mgr.settings().tuner.preset(0).unwrap().freq_khz, 93_100);

    let cp_out = mgr
        .update_carplay_pairings(|reg| {
            reg.accessory_id = Some("00:11:22:33:44:55".into());
            reg.accessory_ltpk_hex = Some("a".repeat(64));
            Ok(())
        })
        .unwrap();
    assert_eq!(cp_out, WriteOutcome::InMemoryOnly);

    let bad = mgr.update_carplay_pairings(|reg| {
        reg.accessory_ltsk_hex = Some("not-64-hex".into());
        Ok(())
    });
    assert!(matches!(bad, Err(PersistError::Validation(_))));

    let rep = mgr.quiesce_for_power_loss(DEFAULT_ACC_OFF_QUIESCE_BUDGET);
    assert!(!rep.storage_was_persistent);
    assert!(rep.within_power_cut_window);
}

// ── 7. End-to-End CLI Integration Tests ──────────────────────────────────────

#[test]
fn cli_end_to_end_status_sync_restore_settings_ro_and_quiesce() {
    let bin = env!("CARGO_BIN_EXE_mzd-persist");
    let data = TempDir::new("cli-data");
    let bt_src = TempDir::new("cli-bt-src");
    let bt_dst = TempDir::new("cli-bt-dst");
    let cp_src = TempDir::new("cli-cp-src");
    let cp_dst = TempDir::new("cli-cp-dst");

    fs::create_dir_all(bt_src.path().join("AA:BB:CC:DD:EE:FF")).unwrap();
    fs::write(
        bt_src.path().join("AA:BB:CC:DD:EE:FF/settings"),
        b"[General]\nDiscoverable=false\n",
    )
    .unwrap();
    fs::write(cp_src.path().join("accessory.key"), b"ed25519-key-material").unwrap();

    // 1. status (zero writes, reports read_only: true)
    let st = Command::new(bin)
        .args([
            "status",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--explicit-dir",
        ])
        .output()
        .unwrap();
    assert!(st.status.success());
    let st_out = String::from_utf8_lossy(&st.stdout);
    assert!(st_out.contains("STORAGE_MODE: Persistent"));
    assert!(st_out.contains("read_only:      true"));

    // 2. sync both BlueZ + CarPlay vaults
    let sync = Command::new(bin)
        .args([
            "sync",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--explicit-dir",
            "--bluez-dir",
            bt_src.path().to_str().unwrap(),
            "--carplay-dir",
            cp_src.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(sync.status.success());
    let sync_out = String::from_utf8_lossy(&sync.stdout);
    assert!(sync_out.contains("SYNC_OK [bluez]"));
    assert!(sync_out.contains("SYNC_OK [carplay-homekit]"));

    // 3. settings reset while writable
    let reset = Command::new(bin)
        .args([
            "settings",
            "reset",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--explicit-dir",
        ])
        .output()
        .unwrap();
    assert!(reset.status.success());

    // 4. Lock data_dir read-only (0555) and verify `status`, `restore`, and `settings show` all succeed with ZERO writes!
    fs::set_permissions(data.path(), fs::Permissions::from_mode(0o555)).unwrap();

    let st_ro = Command::new(bin)
        .args([
            "status",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--explicit-dir",
        ])
        .output()
        .unwrap();
    assert!(st_ro.status.success());

    let rest = Command::new(bin)
        .args([
            "restore",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--explicit-dir",
            "--bluez-dir",
            bt_dst.path().to_str().unwrap(),
            "--carplay-dir",
            cp_dst.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(rest.status.success());
    assert_eq!(
        fs::read(bt_dst.path().join("AA:BB:CC:DD:EE:FF/settings")).unwrap(),
        b"[General]\nDiscoverable=false\n"
    );
    assert_eq!(
        fs::read(cp_dst.path().join("accessory.key")).unwrap(),
        b"ed25519-key-material"
    );

    let show = Command::new(bin)
        .args([
            "settings",
            "show",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--explicit-dir",
        ])
        .output()
        .unwrap();
    assert!(show.status.success());
    assert!(String::from_utf8_lossy(&show.stdout).contains("StockMazda"));

    fs::set_permissions(data.path(), fs::Permissions::from_mode(0o755)).unwrap();

    // 5. quiesce (fast path, starts timer at entry)
    let q = Command::new(bin)
        .args([
            "quiesce",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--explicit-dir",
            "--bluez-dir",
            bt_src.path().to_str().unwrap(),
            "--carplay-dir",
            cp_src.path().to_str().unwrap(),
            "--budget-ms",
            "250",
        ])
        .output()
        .unwrap();
    assert!(q.status.success());
    assert!(String::from_utf8_lossy(&q.stdout).contains("within_410ms=true"));

    // 6. wifi-psk --out writes 0600 CSPRNG passphrase, persists across runs, and never leaks PSK to stdout
    let psk_out = data.path().join("run-wifi-psk");
    let w1 = Command::new(bin)
        .args([
            "wifi-psk",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--explicit-dir",
            "--out",
            psk_out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        w1.status.success(),
        "wifi-psk failed: {:?}",
        String::from_utf8_lossy(&w1.stderr)
    );
    let psk1 = fs::read_to_string(&psk_out).unwrap();
    assert_ne!(psk1, "greenlight2026");
    assert!(mzd_persist::validate_wpa2_passphrase(&psk1).is_ok());
    let w1_stdout = String::from_utf8_lossy(&w1.stdout);
    assert!(w1_stdout.contains("WIFI_PSK_OK"));
    assert!(
        !w1_stdout.contains(&psk1),
        "PSK must never be printed to stdout when --out is used!"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&psk_out).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Re-running wifi-psk returns the EXACT same persisted per-car passphrase
    let psk_out2 = data.path().join("run-wifi-psk-2");
    let w2 = Command::new(bin)
        .args([
            "wifi-psk",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--explicit-dir",
            "--out",
            psk_out2.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(w2.status.success());
    assert_eq!(fs::read_to_string(&psk_out2).unwrap(), psk1);
}

#[test]
fn issue27_display_settings_timezone_wpa2_psk_and_quiesce_resume() {
    use mzd_persist::{
        DEFAULT_TIMEZONE, IlluminationMode, generate_wpa2_passphrase, sanitize_timezone,
        validate_wpa2_passphrase,
    };

    // Timezone sanitization blocks injection & control characters
    assert_eq!(sanitize_timezone("America/Chicago"), "America/Chicago");
    assert_eq!(
        sanitize_timezone("CST6CDT,M3.2.0,M11.1.0"),
        "CST6CDT,M3.2.0,M11.1.0"
    );
    assert_eq!(sanitize_timezone("bad; rm -rf /"), DEFAULT_TIMEZONE);
    assert_eq!(sanitize_timezone("UTC\nFOO=bar"), DEFAULT_TIMEZONE);
    assert_eq!(sanitize_timezone(""), DEFAULT_TIMEZONE);

    // WPA2 passphrase validation rejects hostapd.conf newline/space injection and invalid lengths
    assert!(validate_wpa2_passphrase("short").is_err());
    assert!(validate_wpa2_passphrase(&"a".repeat(64)).is_err());
    assert!(validate_wpa2_passphrase("goodpass\nssid=evil").is_err());
    assert!(validate_wpa2_passphrase("has space 123").is_err());
    let psk_a = generate_wpa2_passphrase().unwrap();
    let psk_b = generate_wpa2_passphrase().unwrap();
    assert_ne!(psk_a, psk_b, "CSPRNG passphrases must be unique per car");
    assert_ne!(psk_a, "greenlight2026");

    // Legacy v1 DisplaySettings JSON missing new fields (and older vaults containing removed
    // `"reverse_guides"` key) deserialize cleanly with safe defaults!
    let legacy_json = r#"{"day_brightness":4000,"night_brightness":1200}"#;
    let ds: mzd_persist::DisplaySettings = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(ds.illumination_mode, IlluminationMode::Auto);
    assert!(!ds.time_format_24h);
    assert_eq!(ds.timezone, DEFAULT_TIMEZONE);

    let legacy_with_rev_guides = r#"{"day_brightness":4000,"night_brightness":1200,"reverse_guides":false,"time_format_24h":true}"#;
    let ds_compat: mzd_persist::DisplaySettings =
        serde_json::from_str(legacy_with_rev_guides).unwrap();
    assert_eq!(ds_compat.day_brightness, 4000);
    assert_eq!(ds_compat.night_brightness, 1200);
    assert!(ds_compat.time_format_24h);
    assert_eq!(ds_compat.timezone, DEFAULT_TIMEZONE);

    // Deferred dirty settings flush inside quiesce_for_power_loss -> resume_writable
    let dir = TempDir::new("issue27-quiesce");
    let mut mgr = PersistManager::open(
        PersistConfig::for_explicit_dir(dir.path()),
        Box::new(MockStoragePlatform::default()),
    );
    mgr.mutate_settings_deferred(|s| {
        s.display.illumination_mode = IlluminationMode::Day;
        s.display.time_format_24h = true;
        s.display.timezone = "PST8PDT,M3.2.0,M11.1.0".into();
    });
    let rep = mgr.quiesce_for_power_loss(DEFAULT_ACC_OFF_QUIESCE_BUDGET);
    assert!(rep.flushed_settings);
    assert!(rep.within_power_cut_window);
    assert_eq!(mgr.quiesce_state(), QuiesceState::ReadOnlyQuiesced);
    mgr.resume_writable().unwrap();
    assert_eq!(mgr.quiesce_state(), QuiesceState::Active);

    // Reopen and verify pending dirty settings survived the ACC-OFF quiesce!
    let reopened = PersistManager::open(
        PersistConfig::for_explicit_dir(dir.path()),
        Box::new(MockStoragePlatform::default()),
    );
    assert_eq!(
        reopened.settings().display.illumination_mode,
        IlluminationMode::Day
    );
    assert!(reopened.settings().display.time_format_24h);
    assert_eq!(
        reopened.settings().display.timezone,
        "PST8PDT,M3.2.0,M11.1.0"
    );
}

#[test]
fn issue27_audit_regressions_tz_sanitization_resume_ro_and_psk_lock() {
    use mzd_persist::DEFAULT_TIMEZONE;

    // 1. P2-4: `sanitize_timezone` rejects leading `/` and `..` traversal segments
    let mut s = UserSettings::default();
    s.display.timezone = "/etc/passwd".into();
    s.sanitize();
    assert_eq!(s.display.timezone, DEFAULT_TIMEZONE);
    s.display.timezone = "America/../UTC".into();
    s.sanitize();
    assert_eq!(s.display.timezone, DEFAULT_TIMEZONE);
    s.display.timezone = "America/Chicago".into();
    s.sanitize();
    assert_eq!(s.display.timezone, "America/Chicago");

    // 2. Quiesce RO -> resume_writable restores Active cleanly
    let mnt_ro = TempDir::new("issue27-p03-proc-ro");
    let mnt_ro_str = mnt_ro.path().to_str().unwrap();
    let mut plat_ro = MockStoragePlatform {
        proc_mounts: format!("/dev/sda4 {mnt_ro_str} ext4 rw,noatime 0 0\n"),
        ..MockStoragePlatform::default()
    };
    plat_ro.sys_blocks.insert("sda".into(), usb_sd_sys());
    let mut mgr_ro = PersistManager::open(
        PersistConfig {
            discovery: DiscoveryConfig {
                policy: StoragePolicy::RemovableOnly,
                access_mode: AccessMode::ReadWrite,
                explicit_dir: None,
                candidate_mounts: vec![mnt_ro.path().to_path_buf()],
                allow_auto_mount: false,
            },
            vaults: Vec::new(),
        },
        Box::new(plat_ro),
    );
    let _ = mgr_ro.quiesce_for_power_loss(DEFAULT_ACC_OFF_QUIESCE_BUDGET);
    mgr_ro.resume_writable().unwrap();
    assert_eq!(mgr_ro.quiesce_state(), QuiesceState::Active);

    // 3. P1-1: Concurrent `ensure_carplay_wifi_passphrase()` across two managers on same `data_dir`
    //    converges on the exact same passphrase (no PSK_A vs PSK_B first-boot race)!
    let dir_psk = TempDir::new("issue27-p11-psk-lock");
    let mut m1 = PersistManager::open(
        PersistConfig::for_explicit_dir(dir_psk.path()),
        Box::new(MockStoragePlatform::default()),
    );
    let mut m2 = PersistManager::open(
        PersistConfig::for_explicit_dir(dir_psk.path()),
        Box::new(MockStoragePlatform::default()),
    );
    let (p1, _) = m1.ensure_carplay_wifi_passphrase().unwrap();
    let (p2, _) = m2.ensure_carplay_wifi_passphrase().unwrap();
    assert_eq!(
        p1, p2,
        "second process opening empty dir before first wrote must reload disk PSK under flock"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_storage_platform_reads_proc_mounts_syncs_and_falls_back_in_memory_without_removable_sd() {
    use mzd_persist::StoragePlatform;
    use mzd_persist::storage::LinuxStoragePlatform;

    let mut plat = LinuxStoragePlatform;
    let mounts = plat.read_proc_mounts().expect("read /proc/mounts on Linux");
    assert!(!mounts.is_empty());

    // syncfs on a real temp directory succeeds cleanly on Linux
    let dir = TempDir::new("linux-syncfs");
    plat.sync_filesystem(dir.path())
        .expect("syncfs on temp dir");

    // Non-mount temp directory MUST fail real stat(mp).st_dev != stat(mp/..).st_dev check!
    assert!(plat.verify_mount_boundary(dir.path()).is_err());

    // Under RemovableOnly, an unverified container overlay/rootfs path MUST fall back to InMemory
    let cfg = PersistConfig {
        discovery: DiscoveryConfig {
            policy: StoragePolicy::RemovableOnly,
            access_mode: AccessMode::ReadWrite,
            explicit_dir: Some(dir.path().to_path_buf()),
            allow_auto_mount: false,
            ..DiscoveryConfig::default()
        },
        vaults: Vec::new(),
    };
    let mgr = PersistManager::open(cfg, Box::new(LinuxStoragePlatform));
    assert!(
        !mgr.storage_mode().is_persistent(),
        "non-removable Linux rootfs/tmpfs must cleanly fall back to InMemory"
    );
}

#[test]
fn real_silicon_acc_off_usb_disconnect_emits_clear_quiesce_diagnostic_and_handles_already_ro() {
    // Case 1: Real Mazda Gen-1 ACC cut (T+130 ms USB hub collapse -> /sys/block/sda vanished
    // before VIP 0x0044 arrived at T+1032 ms). `/mnt/data` is still listed in /proc/mounts,
    // while `inspect_sys_block("sda")` returns empty SysBlockInfo.
    let mnt = TempDir::new("acc-usb-disconnected");
    let mnt_str = mnt.path().to_str().unwrap();
    let plat_gone = MockStoragePlatform {
        proc_mounts: format!("/dev/sda4 {mnt_str} ext4 rw,sync,noatime 0 0\n"),
        // Intentionally empty `sys_blocks` — simulates kernel removing /sys/block/sda on USB drop!
        ..MockStoragePlatform::default()
    };
    let cfg_gone = PersistConfig {
        discovery: DiscoveryConfig {
            policy: StoragePolicy::RemovableOnly,
            access_mode: AccessMode::ReadWrite,
            explicit_dir: None,
            candidate_mounts: vec![mnt.path().to_path_buf()],
            allow_auto_mount: false,
        },
        vaults: Vec::new(),
    };
    let rep_gone = PersistManager::quiesce_mounted_only(
        cfg_gone,
        Box::new(plat_gone),
        Instant::now(),
        DEFAULT_ACC_OFF_QUIESCE_BUDGET,
    );
    assert!(!rep_gone.storage_was_persistent);
    assert_eq!(rep_gone.warnings.len(), 1);
    assert!(
        rep_gone.warnings[0].contains("already disconnected before quiesce")
            && rep_gone.warnings[0].contains("/sys/block/sda")
            && rep_gone.warnings[0].contains("prior rw,sync commits durable"),
        "unexpected disconnect warning: {:?}",
        rep_gone.warnings
    );

    // Pure bench/simulator InMemory with NO candidate mount present must keep warnings empty!
    let rep_empty = PersistManager::quiesce_mounted_only(
        PersistConfig::in_memory(),
        Box::new(MockStoragePlatform::default()),
        Instant::now(),
        DEFAULT_ACC_OFF_QUIESCE_BUDGET,
    );
    assert!(!rep_empty.storage_was_persistent);
    assert!(rep_empty.warnings.is_empty());

    // Case 2: Already-RO verified removable mount during QuiesceFast -> reports persistent=true,
    // remounted_read_only=true, warnings empty, ZERO disk writes or remounts!
    let ro_mnt = TempDir::new("acc-already-ro");
    let ro_str = ro_mnt.path().to_str().unwrap();
    let mut plat_ro = MockStoragePlatform {
        proc_mounts: format!("/dev/sda4 {ro_str} ext4 ro,noatime,sync 0 0\n"),
        ..MockStoragePlatform::default()
    };
    plat_ro.sys_blocks.insert("sda".into(), usb_sd_sys());
    let cfg_ro = PersistConfig {
        discovery: DiscoveryConfig {
            policy: StoragePolicy::RemovableOnly,
            access_mode: AccessMode::QuiesceFast,
            explicit_dir: None,
            candidate_mounts: vec![ro_mnt.path().to_path_buf()],
            allow_auto_mount: false,
        },
        vaults: Vec::new(),
    };
    let rep_ro = PersistManager::quiesce_mounted_only(
        cfg_ro,
        Box::new(plat_ro),
        Instant::now(),
        DEFAULT_ACC_OFF_QUIESCE_BUDGET,
    );
    assert!(rep_ro.storage_was_persistent);
    assert!(rep_ro.remounted_read_only);
    assert!(!rep_ro.filesystem_synced);
    assert!(rep_ro.warnings.is_empty());

    // Case 3: Already-RO primary mount paired with active RW secondary removable mount ->
    // QuiesceFast MUST prefer and quiesce the active RW mount!
    let rw_secondary = TempDir::new("acc-rw-secondary");
    let rw_sec_str = rw_secondary.path().to_str().unwrap();
    let mut plat_mixed = MockStoragePlatform {
        proc_mounts: format!(
            "/dev/sda4 {ro_str} ext4 ro,noatime 0 0\n/dev/sdb1 {rw_sec_str} vfat rw,noatime 0 0\n"
        ),
        ..MockStoragePlatform::default()
    };
    plat_mixed.sys_blocks.insert("sda".into(), usb_sd_sys());
    plat_mixed.sys_blocks.insert("sdb".into(), usb_sd_sys());
    let cfg_mixed = PersistConfig {
        discovery: DiscoveryConfig {
            policy: StoragePolicy::RemovableOnly,
            access_mode: AccessMode::QuiesceFast,
            explicit_dir: None,
            candidate_mounts: vec![
                ro_mnt.path().to_path_buf(),
                rw_secondary.path().to_path_buf(),
            ],
            allow_auto_mount: false,
        },
        vaults: Vec::new(),
    };
    let rep_mixed = PersistManager::quiesce_mounted_only(
        cfg_mixed,
        Box::new(plat_mixed),
        Instant::now(),
        DEFAULT_ACC_OFF_QUIESCE_BUDGET,
    );
    assert!(rep_mixed.storage_was_persistent);
    assert!(rep_mixed.filesystem_synced);
    assert!(rep_mixed.remounted_read_only);
    assert!(rep_mixed.warnings.is_empty());

    // Case 4: RemovableOnly + explicit_dir on an already-RO mount under QuiesceFast!
    let ro_data = ro_mnt.path().join(DATA_SUBDIR_NAME);
    fs::create_dir_all(&ro_data).unwrap();
    let mut plat_explicit_ro = MockStoragePlatform {
        proc_mounts: format!("/dev/sda4 {ro_str} ext4 ro,noatime 0 0\n"),
        ..MockStoragePlatform::default()
    };
    plat_explicit_ro
        .sys_blocks
        .insert("sda".into(), usb_sd_sys());
    let cfg_explicit_ro = PersistConfig {
        discovery: DiscoveryConfig {
            policy: StoragePolicy::RemovableOnly,
            access_mode: AccessMode::QuiesceFast,
            explicit_dir: Some(ro_data),
            allow_auto_mount: false,
            ..DiscoveryConfig::default()
        },
        vaults: Vec::new(),
    };
    let rep_exp_ro = PersistManager::quiesce_mounted_only(
        cfg_explicit_ro,
        Box::new(plat_explicit_ro),
        Instant::now(),
        DEFAULT_ACC_OFF_QUIESCE_BUDGET,
    );
    assert!(rep_exp_ro.storage_was_persistent);
    assert!(rep_exp_ro.remounted_read_only);
    assert!(rep_exp_ro.warnings.is_empty());
}

#[test]
fn phase2b_boot1_cli_sync_restore_status_and_wifi_psk_roundtrip() {
    use mzd_persist::{Boot1Policy, Boot1Store, Boot1VaultBundle};
    let bin = env!("CARGO_BIN_EXE_mzd-persist");
    let root = TempDir::new("p2b-boot1-cli");
    let img = root.path().join("boot1-512k.img");
    fs::write(&img, vec![0xFFu8; 512 * 1024]).unwrap();

    let bt_src = root.path().join("bt-src");
    let cp_src = root.path().join("cp-src");
    let shader_src = root.path().join("shader-src");
    fs::create_dir_all(bt_src.join("AA:BB:CC:DD:EE:FF")).unwrap();
    fs::write(
        bt_src.join("AA:BB:CC:DD:EE:FF/info"),
        b"[LinkKey]\nKey=DEADBEEF\n",
    )
    .unwrap();
    fs::create_dir_all(&cp_src).unwrap();
    fs::write(cp_src.join("ltpk.bin"), b"HOMEKIT_LTPK_V1").unwrap();
    fs::create_dir_all(shader_src.join("c0")).unwrap();
    fs::write(shader_src.join("c0/prog.bin"), b"MESA_GC2000_SHADER_BLOB").unwrap();

    // 1. Seed a Wi-Fi PSK + settings in boot1, then run `sync --boot1-image` to capture vaults + shaders.
    {
        let store = Boot1Store::open(&img, Boot1Policy::ExplicitImageFile).unwrap();
        let mut bundle = Boot1VaultBundle::default();
        bundle.settings.display.timezone = "America/Denver".to_string();
        bundle.wifi_psk = Some("ZeroSdBoot1PerCarPsk2026".to_string());
        store.save_vault(&bundle, 0).unwrap();
    }

    let sync_out = std::process::Command::new(bin)
        .args([
            "sync",
            "--boot1-image",
            img.to_str().unwrap(),
            "--bluez-dir",
            bt_src.to_str().unwrap(),
            "--carplay-dir",
            cp_src.to_str().unwrap(),
            "--shader-dir",
            shader_src.to_str().unwrap(),
        ])
        .output()
        .expect("run greenlight-persist sync --boot1-image");
    assert!(
        sync_out.status.success(),
        "boot1 sync failed: {}",
        String::from_utf8_lossy(&sync_out.stderr)
    );
    let sync_stdout = String::from_utf8_lossy(&sync_out.stdout);
    assert!(sync_stdout.contains("BOOT1_SYNC_OK"));

    // 2. `status --boot1-image` reports dynamic size, active slot, and shaders cleanly.
    let status_out = std::process::Command::new(bin)
        .args(["status", "--boot1-image", img.to_str().unwrap()])
        .output()
        .expect("run greenlight-persist status --boot1-image");
    assert!(status_out.status.success());
    let status_stdout = String::from_utf8_lossy(&status_out.stdout);
    assert!(status_stdout.contains("STORAGE_MODE: InternalPersistent (mmcblk0boot1)"));
    assert!(status_stdout.contains("524288"));

    // 3. `restore --boot1-image` restores BlueZ, CarPlay, 0600 Wi-Fi PSK, timezone, & Mesa shaders!
    let bt_dst = root.path().join("bt-dst");
    let cp_dst = root.path().join("cp-dst");
    let shader_dst = root.path().join("shader-dst");
    let psk_dst = root.path().join("run-wifi-psk");
    let tz_dst = root.path().join("run-tz");
    let restore_out = std::process::Command::new(bin)
        .args([
            "restore",
            "--boot1-image",
            img.to_str().unwrap(),
            "--bluez-dir",
            bt_dst.to_str().unwrap(),
            "--carplay-dir",
            cp_dst.to_str().unwrap(),
            "--shader-dir",
            shader_dst.to_str().unwrap(),
            "--wifi-psk-out",
            psk_dst.to_str().unwrap(),
            "--timezone-out",
            tz_dst.to_str().unwrap(),
        ])
        .output()
        .expect("run greenlight-persist restore --boot1-image");
    assert!(
        restore_out.status.success(),
        "boot1 restore failed: {}",
        String::from_utf8_lossy(&restore_out.stderr)
    );
    assert!(String::from_utf8_lossy(&restore_out.stdout).contains("BOOT1_RESTORE_OK"));
    assert_eq!(
        fs::read(bt_dst.join("AA:BB:CC:DD:EE:FF/info")).unwrap(),
        b"[LinkKey]\nKey=DEADBEEF\n"
    );
    assert_eq!(
        fs::read(cp_dst.join("ltpk.bin")).unwrap(),
        b"HOMEKIT_LTPK_V1"
    );
    assert_eq!(
        fs::read(shader_dst.join("c0/prog.bin")).unwrap(),
        b"MESA_GC2000_SHADER_BLOB"
    );
    assert_eq!(
        fs::read_to_string(&psk_dst).unwrap().trim(),
        "ZeroSdBoot1PerCarPsk2026"
    );
    assert_eq!(
        fs::read_to_string(&tz_dst).unwrap().trim(),
        "America/Denver"
    );

    // 4. `wifi-psk --boot1-image` prints the persisted passphrase cleanly.
    let psk_cmd = std::process::Command::new(bin)
        .args(["wifi-psk", "--boot1-image", img.to_str().unwrap()])
        .output()
        .expect("run greenlight-persist wifi-psk --boot1-image");
    assert!(psk_cmd.status.success());
    assert_eq!(
        String::from_utf8_lossy(&psk_cmd.stdout).trim(),
        "ZeroSdBoot1PerCarPsk2026"
    );

    // 5. Production `--boot1 /dev/mmcblk0` MUST be rejected fail-closed!
    let bad_dev = std::process::Command::new(bin)
        .args(["status", "--boot1", "/dev/mmcblk0"])
        .output()
        .expect("run mzd-persist status --boot1 /dev/mmcblk0");
    assert!(
        !bad_dev.status.success(),
        "--boot1 /dev/mmcblk0 must fail closed"
    );
}

#[test]
fn guest_state_vault_id_validation_and_cli_roundtrip() {
    use mzd_persist::{
        DEFAULT_GUEST_RUNTIME_ROOT, MAX_GUEST_ID_LEN, guest_runtime_dir, validate_guest_id,
    };

    assert_eq!(DEFAULT_GUEST_RUNTIME_ROOT, "/var/lib/mzd/guest");
    assert!(validate_guest_id("greenlight").is_ok());
    assert!(validate_guest_id("obd-gauges_01").is_ok());
    assert!(validate_guest_id(&"a".repeat(MAX_GUEST_ID_LEN)).is_ok());

    for bad in [
        "",
        ".",
        "..",
        "../escape",
        "foo/bar",
        "FooBar",
        "-leading-dash",
        "_leading_underscore",
        "con",
        "nul",
        "com1",
        &"a".repeat(MAX_GUEST_ID_LEN + 1),
    ] {
        assert!(
            validate_guest_id(bad).is_err(),
            "guest id `{bad}` must be rejected fail-closed"
        );
    }

    let tmp = TempDir::new("guest-state");
    let data_dir = tmp.path().join("data");
    let guest_root = tmp.path().join("guest-root");
    let bluez_dir = tmp.path().join("bluez");
    let carplay_dir = tmp.path().join("carplay");
    let app_dir = guest_runtime_dir(&guest_root, "my-gauges").unwrap();
    fs::create_dir_all(&app_dir).unwrap();
    fs::write(app_dir.join("prefs.json"), br#"{"unit":"metric"}"#).unwrap();

    let bin = env!("CARGO_BIN_EXE_mzd-persist");
    let sync_out = std::process::Command::new(bin)
        .args([
            "sync",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--explicit-dir",
            "--bluez-dir",
            bluez_dir.to_str().unwrap(),
            "--carplay-dir",
            carplay_dir.to_str().unwrap(),
            "--guest-root",
            guest_root.to_str().unwrap(),
            "--guest-id",
            "my-gauges",
        ])
        .output()
        .expect("run mzd-persist sync --guest-id");
    assert!(
        sync_out.status.success(),
        "guest sync failed: {}",
        String::from_utf8_lossy(&sync_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&sync_out.stdout).contains("SYNC_OK [guest-my-gauges]"),
        "expected guest vault sync output, got: {}",
        String::from_utf8_lossy(&sync_out.stdout)
    );

    // Wipe runtime guest dir and restore from persisted vault
    fs::remove_dir_all(&app_dir).unwrap();
    assert!(!app_dir.exists());

    let restore_out = std::process::Command::new(bin)
        .args([
            "restore",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--explicit-dir",
            "--bluez-dir",
            bluez_dir.to_str().unwrap(),
            "--carplay-dir",
            carplay_dir.to_str().unwrap(),
            "--guest-root",
            guest_root.to_str().unwrap(),
            "--guest-id",
            "my-gauges",
        ])
        .output()
        .expect("run mzd-persist restore --guest-id");
    assert!(
        restore_out.status.success(),
        "guest restore failed: {}",
        String::from_utf8_lossy(&restore_out.stderr)
    );
    assert_eq!(
        fs::read_to_string(app_dir.join("prefs.json")).unwrap(),
        r#"{"unit":"metric"}"#
    );

    // Invalid guest ID on CLI must fail closed with non-zero exit
    let bad_cli = std::process::Command::new(bin)
        .args([
            "sync",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--explicit-dir",
            "--guest-id",
            "../evil",
        ])
        .output()
        .expect("run mzd-persist sync --guest-id ../evil");
    assert!(
        !bad_cli.status.success(),
        "traversal --guest-id must fail closed"
    );
}
