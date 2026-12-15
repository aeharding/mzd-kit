// SPDX-License-Identifier: GPL-3.0-or-later
//! Exhaustive offline tests for `option-a2-ffx00` against full 22.9 MiB (44,744-sector)
//! synthetic `/dev/ffx00` images (ZERO flash writes!).

use option_a2_ffx00::sha256::Sha256;
use option_a2_ffx00::{
    ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET, FDT_MAGIC_BE, FFX_ERASED_FILL_BYTE,
    FFX00_TOTAL_BYTES, FFX00_TOTAL_SECTORS, InstallOptions, LINUX7_CMDLINE_SECTOR,
    LINUX7_KERNEL_START_SECTOR, LINUX7_MAX_END_SECTOR_EXCL, LINUX7_MAX_KERNEL_BYTES,
    LINUX7_MAX_KERNEL_SECTORS, OptionA2Error, RevertOptions, SECTOR_SIZE,
    STOCK_PROTECTED_FIRST_SECTOR, STOCK_PROTECTED_LAST_SECTOR_INCL, TOOB_ENTRIES_OFFSET,
    TOOB_ENTRY_SIZE, TOOB_MAGIC, TOOB_TYPE_CMDLINE, TOOB_TYPE_INITRD, TOOB_TYPE_KERNEL,
    WriteSafetyAuth, build_cmdline_sector, build_option_a2_toob_sector, inspect_target,
    install_option_a2, parse_toob_sector, revert_to_factory, simulate_ibc_ffx_read_ok,
    validate_target_path, validate_zimage_dtb, verify_option_a2,
};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "option-a2-test-{label}-{}-{id}",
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

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Build a valid synthetic ARM32 `zImage-dtb` (`zImage` header + appended FDT header).
fn make_synthetic_zimage_dtb(zimage_len: usize, fdt_len: usize) -> Vec<u8> {
    assert!(zimage_len >= 64 && fdt_len >= 40);
    let mut buf = vec![0x5au8; zimage_len + fdt_len];
    buf[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    buf[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes()); // _start = 0
    buf[0x2c..0x30].copy_from_slice(&(zimage_len as u32).to_le_bytes()); // _end = zimage_len
    buf[zimage_len..zimage_len + 4].copy_from_slice(&FDT_MAGIC_BE);
    buf[zimage_len + 4..zimage_len + 8].copy_from_slice(&(fdt_len as u32).to_be_bytes());
    // Deterministic non-trivial bytes for strong SHA-256 verification
    for (i, b) in buf[0x40..zimage_len].iter_mut().enumerate() {
        *b = ((i * 37 + 13) & 0xff) as u8;
    }
    buf
}

/// Build a realistic 22,908,928-byte (44,744-sector) synthetic factory `/dev/ffx00` image
/// matching the exact Mazda 74.00.324A sector map (sectors 1..7,788 populated, 7,789..44,743 pure 0xfe).
fn make_synthetic_factory_ffx00() -> (Vec<u8>, [u8; SECTOR_SIZE]) {
    let mut img = vec![FFX_ERASED_FILL_BYTE; FFX00_TOTAL_BYTES as usize];
    let mut sec0 = [0u8; SECTOR_SIZE];
    sec0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
    sec0[4..8].copy_from_slice(&3u32.to_le_bytes());

    let write_e =
        |buf: &mut [u8; SECTOR_SIZE], idx: usize, kind: u32, pbytes: u32, start: u32, nsec: u32| {
            let off = TOOB_ENTRIES_OFFSET + idx * (TOOB_ENTRY_SIZE as usize);
            buf[off..off + 4].copy_from_slice(&kind.to_le_bytes());
            buf[off + 4..off + 8].copy_from_slice(&TOOB_ENTRY_SIZE.to_le_bytes());
            buf[off + 8..off + 12].copy_from_slice(&pbytes.to_le_bytes());
            buf[off + 12..off + 16].copy_from_slice(&start.to_le_bytes());
            buf[off + 16..off + 20].copy_from_slice(&nsec.to_le_bytes());
        };
    // Exact factory sector geometry: zImage 1..4698, cmdline 4698..4699, initrd 4699..7784
    write_e(&mut sec0, 0, TOOB_TYPE_KERNEL, 2_404_776, 1, 4_697);
    write_e(&mut sec0, 1, TOOB_TYPE_CMDLINE, 125, 4_698, 1);
    write_e(&mut sec0, 2, TOOB_TYPE_INITRD, 1_579_277, 4_699, 3_085);

    img[0..SECTOR_SIZE].copy_from_slice(&sec0);
    // Populate deterministic Stock bytes across sectors 1..=7,788
    let stock_start = (STOCK_PROTECTED_FIRST_SECTOR as usize) * SECTOR_SIZE;
    let stock_end = ((STOCK_PROTECTED_LAST_SECTOR_INCL + 1) as usize) * SECTOR_SIZE;
    for (i, b) in img[stock_start..stock_end].iter_mut().enumerate() {
        *b = ((i.wrapping_mul(17) ^ (i >> 8)) & 0xff) as u8;
    }
    (img, sec0)
}

#[test]
fn sha256_nist_vectors() {
    assert_eq!(
        Sha256::hash_bytes(b"").to_string(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        Sha256::hash_bytes(b"abc").to_string(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn ibc_0x00912af8_bulk_read_off_by_one_simulator_catches_oob_and_accepts_safe_window() {
    // 1. Exact device end (44,744) MUST FAIL due to IBC 0x00912af8 `mov r5, #1` +1-page OOB!
    let full_to_end = FFX00_TOTAL_SECTORS - LINUX7_KERNEL_START_SECTOR;
    assert!(matches!(
        simulate_ibc_ffx_read_ok(LINUX7_KERNEL_START_SECTOR, full_to_end, FFX00_TOTAL_SECTORS),
        Err(OptionA2Error::IbcReadBugRisk(_))
    ));
    // Exact spp=16 boundary (44,744 / 16 = 2,796 pages; 8,208 + 36,528 = 44,736 -> 513 + 2,283 + 1 = 2,797 > 2,796) MUST FAIL!
    assert!(matches!(
        simulate_ibc_ffx_read_ok(
            LINUX7_KERNEL_START_SECTOR,
            full_to_end - 8,
            FFX00_TOTAL_SECTORS
        ),
        Err(OptionA2Error::IbcReadBugRisk(_))
    ));

    // 2. Maximum Option A2 ceiling (36,472 sectors -> end 44,680, 64 sectors headroom) MUST PASS!
    assert!(
        simulate_ibc_ffx_read_ok(
            LINUX7_KERNEL_START_SECTOR,
            LINUX7_MAX_KERNEL_SECTORS,
            FFX00_TOTAL_SECTORS
        )
        .is_ok()
    );
    assert_eq!(
        LINUX7_KERNEL_START_SECTOR + LINUX7_MAX_KERNEL_SECTORS,
        LINUX7_MAX_END_SECTOR_EXCL
    );
    // 3. Current 16.95 MiB Phase 1.5 unified zImage-dtb (34,715 sectors) MUST PASS!
    assert!(
        simulate_ibc_ffx_read_ok(LINUX7_KERNEL_START_SECTOR, 34_715, FFX00_TOTAL_SECTORS).is_ok()
    );
    // 4. 1-sector cmdline @ 8,192 MUST PASS!
    assert!(simulate_ibc_ffx_read_ok(LINUX7_CMDLINE_SECTOR, 1, FFX00_TOTAL_SECTORS).is_ok());
}

#[test]
fn forbidden_targets_and_safety_interlocks_fail_closed() {
    for bad in [
        "/dev/mtd0",
        "/dev/mtd2",
        "/dev/mtdblock0",
        "/sys/bus/nvmem/devices/imx-ocotp0/nvmem",
        "/dev/mmcblk0",
        "/dev/spidev0.0",
        "/dev/kmem",
        "/dev/sda",
    ] {
        assert!(
            matches!(
                validate_target_path(Path::new(bad)),
                Err(OptionA2Error::ForbiddenTarget(_))
            ),
            "expected ForbiddenTarget for {bad}"
        );
    }
    assert!(validate_target_path(Path::new("/dev/ffx00")).is_ok());
    assert!(validate_target_path(Path::new("/tmp/mock-ffx00.bin")).is_ok());

    // zImage without appended DTB must fail closed!
    let mut raw_z = vec![0u8; 8192];
    raw_z[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4]
        .copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    raw_z[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    raw_z[0x2c..0x30].copy_from_slice(&8192u32.to_le_bytes());
    assert!(matches!(
        validate_zimage_dtb(&raw_z),
        Err(OptionA2Error::InvalidInput(_))
    ));

    // Oversized zImage-dtb (> 17.808 MiB) must fail closed!
    let oversized = make_synthetic_zimage_dtb(LINUX7_MAX_KERNEL_BYTES, 4096);
    assert!(matches!(
        validate_zimage_dtb(&oversized),
        Err(OptionA2Error::InvalidInput(_))
    ));

    // Empty cmdline must fail closed (prevents IBC strlen(NULL) trap)!
    assert!(matches!(
        build_cmdline_sector(""),
        Err(OptionA2Error::InvalidInput(_))
    ));
}

#[test]
fn offline_22_9_mib_mock_install_verify_and_byte_identical_factory_revert() {
    let dir = TempDir::new("full-22-9mib-roundtrip");
    let target_path = dir.path().join("mock-ffx00.bin");
    let factory_s0_path = dir.path().join("ffx00-sector0.bin");
    let zimage_path = dir.path().join("zImage-7.3.7-dtb");

    let (factory_img, factory_s0) = make_synthetic_factory_ffx00();
    let factory_full_sha = Sha256::hash_bytes(&factory_img);
    let factory_s0_sha = Sha256::hash_bytes(&factory_s0);
    let stock_start = (STOCK_PROTECTED_FIRST_SECTOR as usize) * SECTOR_SIZE;
    let stock_end = ((STOCK_PROTECTED_LAST_SECTOR_INCL + 1) as usize) * SECTOR_SIZE;
    let factory_stock_sha = Sha256::hash_bytes(&factory_img[stock_start..stock_end]);

    fs::write(&target_path, &factory_img).unwrap();
    fs::write(&factory_s0_path, factory_s0).unwrap();

    // Realistic multi-MiB synthetic pure-LZ4 Linux 7 zImage-dtb (16.95 MiB = 17,774,080 B -> 34,715 sectors!)
    let zimage_dtb = make_synthetic_zimage_dtb(17_733_120, 40_960);
    assert_eq!(zimage_dtb.len(), 17_774_080);
    let zimage_sha = Sha256::hash_bytes(&zimage_dtb);
    fs::write(&zimage_path, &zimage_dtb).unwrap();

    // 1. Read-only inspect on fresh factory mock
    let insp = inspect_target(&target_path).expect("inspect factory");
    assert_eq!(insp.size_bytes, FFX00_TOTAL_BYTES);
    assert_eq!(insp.sector0_sha256, factory_s0_sha);
    assert_eq!(insp.stock_protected_sha256, factory_stock_sha);
    assert!(insp.tail_is_erased_fe);
    assert!(insp.ibc_sim_all_ok);

    // 2. Refuse writing to regular file without --allow-regular-file!
    let refused = install_option_a2(
        &target_path,
        &zimage_path,
        &factory_s0_path,
        &InstallOptions {
            dry_run: false,
            auth: WriteSafetyAuth::default(),
            ..InstallOptions::default()
        },
    );
    assert!(matches!(refused, Err(OptionA2Error::SafetyInterlock(_))));

    // 3. Dry-run mutates 0 bytes!
    let dry = install_option_a2(
        &target_path,
        &zimage_path,
        &factory_s0_path,
        &InstallOptions {
            expected_stock_sha256: Some(factory_stock_sha),
            expected_zimage_sha256: Some(zimage_sha),
            dry_run: true,
            ..InstallOptions::default()
        },
    )
    .expect("dry run");
    assert!(dry.dry_run && !dry.sector0_flipped);
    assert_eq!(dry.zimage_sectors, 34_715);
    assert_eq!(dry.tail_margin_sectors, 1_821);
    assert_eq!(
        Sha256::hash_bytes(&fs::read(&target_path).unwrap()),
        factory_full_sha
    );

    // 4. Stage-A-only writes Linux 7 payload while sector 0 STILL boots Stock 3.0.35!
    let stage_a = install_option_a2(
        &target_path,
        &zimage_path,
        &factory_s0_path,
        &InstallOptions {
            expected_stock_sha256: Some(factory_stock_sha),
            expected_zimage_sha256: Some(zimage_sha),
            stage_a_only: true,
            dry_run: false,
            auth: WriteSafetyAuth {
                allow_regular_file: true,
                ..WriteSafetyAuth::default()
            },
            ..InstallOptions::default()
        },
    )
    .expect("stage-a-only");
    assert!(!stage_a.sector0_flipped);
    let after_a = fs::read(&target_path).unwrap();
    assert_eq!(&after_a[0..SECTOR_SIZE], &factory_s0);
    assert_eq!(
        Sha256::hash_bytes(&after_a[stock_start..stock_end]),
        factory_stock_sha
    );

    // 5. Full Stage A + Stage B install -> verify exact 2-entry TOOB & intact Stock sectors!
    let inst = install_option_a2(
        &target_path,
        &zimage_path,
        &factory_s0_path,
        &InstallOptions {
            cmdline: "greenlight.direct_ibc=1".to_string(),
            expected_stock_sha256: Some(factory_stock_sha),
            expected_zimage_sha256: Some(zimage_sha),
            stage_a_only: false,
            dry_run: false,
            auth: WriteSafetyAuth {
                allow_regular_file: true,
                ..WriteSafetyAuth::default()
            },
            ..InstallOptions::default()
        },
    )
    .expect("full option-a2 install");
    assert!(inst.sector0_flipped);
    assert_eq!(inst.stock_protected_sha256, factory_stock_sha);

    let installed_bytes = fs::read(&target_path).unwrap();
    let parsed_s0 = parse_toob_sector(&installed_bytes[0..SECTOR_SIZE]).unwrap();
    assert_eq!(parsed_s0.entries.len(), 2);
    assert_eq!(parsed_s0.entries[0].kind, TOOB_TYPE_KERNEL);
    assert_eq!(
        parsed_s0.entries[0].start_sector,
        LINUX7_KERNEL_START_SECTOR
    );
    assert_eq!(parsed_s0.entries[0].num_sectors, 34_715);
    assert_eq!(parsed_s0.entries[1].kind, TOOB_TYPE_CMDLINE);
    assert_eq!(parsed_s0.entries[1].start_sector, LINUX7_CMDLINE_SECTOR);
    assert_eq!(parsed_s0.entries[1].num_sectors, 1);

    let ver = verify_option_a2(&target_path, &zimage_path, Some(factory_stock_sha))
        .expect("verify installed Option A2");
    assert_eq!(ver.zimage_sha256, zimage_sha);
    assert_eq!(ver.stock_protected_sha256, factory_stock_sha);
    assert_eq!(ver.cmdline, "greenlight.direct_ibc=1");
    assert_eq!(ver.tail_margin_sectors, 1_821);

    // Tail headroom sectors (42,923..44,744) must still be untouched 0xfe!
    let tail_off = ((LINUX7_KERNEL_START_SECTOR + 34_715) as usize) * SECTOR_SIZE;
    assert!(
        installed_bytes[tail_off..]
            .iter()
            .all(|&b| b == FFX_ERASED_FILL_BYTE)
    );

    // 6. 1-command revert WITH --restore-erased-fill -> BYTE-IDENTICAL 22.9 MiB FACTORY SHA-256!!
    let rev = revert_to_factory(
        &target_path,
        &factory_s0_path,
        &RevertOptions {
            expected_stock_sha256: Some(factory_stock_sha),
            restore_erased_fill: true,
            dry_run: false,
            auth: WriteSafetyAuth {
                allow_regular_file: true,
                ..WriteSafetyAuth::default()
            },
            ..RevertOptions::default()
        },
    )
    .expect("byte-identical factory revert");
    assert!(rev.restored_erased_fill);
    assert_eq!(rev.factory_sector0_sha256, factory_s0_sha);
    assert_eq!(rev.stock_protected_sha256, factory_stock_sha);
    assert_eq!(
        rev.full_image_sha256, factory_full_sha,
        "Full 22,908,928-byte mock image MUST revert byte-for-byte identical to factory SHA-256!"
    );

    // 7. Symlink target must be rejected fail-closed
    let link_path = dir.path().join("sneaky-link.bin");
    symlink(&target_path, &link_path).unwrap();
    assert!(matches!(
        inspect_target(&link_path),
        Err(OptionA2Error::ForbiddenTarget(_))
    ));

    // 8. CLI E2E smoke (inspect -> install -> verify -> revert --restore-erased-fill)
    let bin = env!("CARGO_BIN_EXE_option-a2-ffx00");
    let run_cli = |args: &[&str]| {
        let out = Command::new(bin).args(args).output().expect("run cli");
        assert!(
            out.status.success(),
            "CLI {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let s_t = target_path.to_str().unwrap();
    let s_z = zimage_path.to_str().unwrap();
    let s_f = factory_s0_path.to_str().unwrap();
    let s_stk = factory_stock_sha.to_string();

    let out_ins = run_cli(&[
        "install",
        "--target",
        s_t,
        "--zimage-dtb",
        s_z,
        "--factory-sector0",
        s_f,
        "--expected-stock-sha256",
        &s_stk,
        "--allow-regular-file",
    ]);
    assert!(out_ins.contains("INSTALL_OK:") && out_ins.contains("sector0_flipped=1"));

    let out_ver = run_cli(&[
        "verify",
        "--target",
        s_t,
        "--zimage-dtb",
        s_z,
        "--expected-stock-sha256",
        &s_stk,
    ]);
    assert!(out_ver.contains("VERIFY_OK:"));

    let out_rev = run_cli(&[
        "revert",
        "--target",
        s_t,
        "--factory-sector0",
        s_f,
        "--expected-stock-sha256",
        &s_stk,
        "--restore-erased-fill",
        "--allow-regular-file",
    ]);
    assert!(out_rev.contains(&format!("full_image_sha256={factory_full_sha}")));

    // Verify helper self-check for build_option_a2_toob_sector
    let built = build_option_a2_toob_sector(zimage_dtb.len() as u32, 34_715, 24).unwrap();
    assert_eq!(parse_toob_sector(&built).unwrap().entries.len(), 2);
}

#[test]
fn p1_2_allow_upgrade_reverts_sector0_before_stage_a_and_pads_final_sector() {
    let dir = TempDir::new("p1-2-allow-upgrade");
    let target_path = dir.path().join("mock-ffx00.bin");
    let factory_s0_path = dir.path().join("ffx00-sector0.bin");
    let v1_path = dir.path().join("zImage-v1-dtb");
    let v2_path = dir.path().join("zImage-v2-dtb");

    let (factory_img, factory_s0) = make_synthetic_factory_ffx00();
    let factory_full_sha = Sha256::hash_bytes(&factory_img);
    let factory_s0_sha = Sha256::hash_bytes(&factory_s0);
    let stock_start = (STOCK_PROTECTED_FIRST_SECTOR as usize) * SECTOR_SIZE;
    let stock_end = ((STOCK_PROTECTED_LAST_SECTOR_INCL + 1) as usize) * SECTOR_SIZE;
    let factory_stock_sha = Sha256::hash_bytes(&factory_img[stock_start..stock_end]);

    fs::write(&target_path, &factory_img).unwrap();
    fs::write(&factory_s0_path, factory_s0).unwrap();

    // v1: non-512B-aligned size (65,536 + 137 B)
    let v1 = make_synthetic_zimage_dtb(65_536, 137);
    let v1_sha = Sha256::hash_bytes(&v1);
    fs::write(&v1_path, &v1).unwrap();

    // v2: different non-512B-aligned size (131,072 + 271 B) & distinct bytes
    let mut v2 = make_synthetic_zimage_dtb(131_072, 271);
    v2[0x80] ^= 0xff;
    let v2_sha = Sha256::hash_bytes(&v2);
    assert_ne!(v1_sha, v2_sha);
    fs::write(&v2_path, &v2).unwrap();

    let auth = WriteSafetyAuth {
        allow_regular_file: true,
        ..WriteSafetyAuth::default()
    };

    // 1. Install v1 cleanly
    let r1 = install_option_a2(
        &target_path,
        &v1_path,
        &factory_s0_path,
        &InstallOptions {
            cmdline: "greenlight.direct_ibc=1 ver=1".to_string(),
            expected_stock_sha256: Some(factory_stock_sha),
            expected_zimage_sha256: Some(v1_sha),
            dry_run: false,
            auth,
            ..InstallOptions::default()
        },
    )
    .expect("install v1");
    assert!(r1.sector0_flipped);
    assert_ne!(r1.new_sector0_sha256, factory_s0_sha);

    // 2. Without --allow-upgrade, installing v2 over live v1 MUST fail closed!
    let blocked = install_option_a2(
        &target_path,
        &v2_path,
        &factory_s0_path,
        &InstallOptions {
            expected_stock_sha256: Some(factory_stock_sha),
            allow_upgrade_from_option_a2: false,
            dry_run: false,
            auth,
            ..InstallOptions::default()
        },
    );
    assert!(matches!(blocked, Err(OptionA2Error::IntegrityMismatch(_))));

    // 3. --allow-upgrade --stage-a-only MUST revert sector 0 to factory_s0 BEFORE writing v2!
    let upg_a = install_option_a2(
        &target_path,
        &v2_path,
        &factory_s0_path,
        &InstallOptions {
            cmdline: "greenlight.direct_ibc=1 ver=2".to_string(),
            expected_stock_sha256: Some(factory_stock_sha),
            expected_zimage_sha256: Some(v2_sha),
            allow_upgrade_from_option_a2: true,
            stage_a_only: true,
            dry_run: false,
            auth,
        },
    )
    .expect("allow-upgrade stage-a-only");
    assert!(!upg_a.sector0_flipped);
    let after_upg_a = fs::read(&target_path).unwrap();
    assert_eq!(
        &after_upg_a[0..SECTOR_SIZE],
        &factory_s0,
        "P1-2: --allow-upgrade --stage-a-only MUST leave sector 0 safely reverted to factory Stock TOOB!"
    );
    assert_eq!(
        Sha256::hash_bytes(&after_upg_a[stock_start..stock_end]),
        factory_stock_sha
    );
    // Verify P2-1: final partial sector trailing bytes are strictly zero-padded on disk!
    let kern_off = (LINUX7_KERNEL_START_SECTOR as usize) * SECTOR_SIZE;
    assert_eq!(
        Sha256::hash_bytes(&after_upg_a[kern_off..kern_off + v2.len()]),
        v2_sha
    );
    let padded_end = kern_off + v2.len().div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
    assert!(
        after_upg_a[kern_off + v2.len()..padded_end]
            .iter()
            .all(|&b| b == 0)
    );

    // 4. Re-install v1, then execute FULL --allow-upgrade v1 -> v2 (Stage 0 -> Stage A -> Stage B)
    install_option_a2(
        &target_path,
        &v1_path,
        &factory_s0_path,
        &InstallOptions {
            expected_stock_sha256: Some(factory_stock_sha),
            dry_run: false,
            auth,
            ..InstallOptions::default()
        },
    )
    .expect("reinstall v1");

    let upg_full = install_option_a2(
        &target_path,
        &v2_path,
        &factory_s0_path,
        &InstallOptions {
            cmdline: "greenlight.direct_ibc=1 ver=2".to_string(),
            expected_stock_sha256: Some(factory_stock_sha),
            expected_zimage_sha256: Some(v2_sha),
            allow_upgrade_from_option_a2: true,
            stage_a_only: false,
            dry_run: false,
            auth,
        },
    )
    .expect("full allow-upgrade v1 -> v2");
    assert!(upg_full.sector0_flipped);
    assert_eq!(upg_full.stock_protected_sha256, factory_stock_sha);

    let ver2 =
        verify_option_a2(&target_path, &v2_path, Some(factory_stock_sha)).expect("verify v2");
    assert_eq!(ver2.zimage_sha256, v2_sha);
    assert_eq!(ver2.cmdline, "greenlight.direct_ibc=1 ver=2");

    // 5. Revert --restore-erased-fill STILL restores byte-identical 22.9 MiB factory SHA-256!
    let rev = revert_to_factory(
        &target_path,
        &factory_s0_path,
        &RevertOptions {
            expected_stock_sha256: Some(factory_stock_sha),
            restore_erased_fill: true,
            dry_run: false,
            auth,
            ..RevertOptions::default()
        },
    )
    .expect("revert after v1->v2 upgrade");
    assert_eq!(rev.full_image_sha256, factory_full_sha);
}

#[test]
fn stock_linux_3_0_35_128kib_stack_safety() {
    // Stock Mazda Linux 3.0.35 defaults to `ulimit -s 128` (128 KiB RLIMIT_STACK).
    // Verify inspect, install, verify, and revert (including 0xfe refill) all complete cleanly
    // inside a 128 KiB thread stack (and under real `ulimit -s 128` CLI execution on Linux).
    let dir = TempDir::new("stock-128kib-stack");
    let target_path = dir.path().join("mock-ffx00.bin");
    let factory_s0_path = dir.path().join("ffx00-sector0.bin");
    let zimage_path = dir.path().join("zImage-dtb");

    let (factory_img, factory_s0) = make_synthetic_factory_ffx00();
    let factory_full_sha = Sha256::hash_bytes(&factory_img);
    let stock_start = (STOCK_PROTECTED_FIRST_SECTOR as usize) * SECTOR_SIZE;
    let stock_end = ((STOCK_PROTECTED_LAST_SECTOR_INCL + 1) as usize) * SECTOR_SIZE;
    let factory_stock_sha = Sha256::hash_bytes(&factory_img[stock_start..stock_end]);

    fs::write(&target_path, &factory_img).unwrap();
    fs::write(&factory_s0_path, factory_s0).unwrap();
    let zimage_dtb = make_synthetic_zimage_dtb(131_072, 4096);
    let zimage_sha = Sha256::hash_bytes(&zimage_dtb);
    fs::write(&zimage_path, &zimage_dtb).unwrap();

    let t = target_path.clone();
    let z = zimage_path.clone();
    let f = factory_s0_path.clone();
    let handle = std::thread::Builder::new()
        .name("stock-128k-stack".to_string())
        .stack_size(128 * 1024)
        .spawn(move || {
            let insp = inspect_target(&t).expect("inspect under 128 KiB stack");
            assert_eq!(insp.stock_protected_sha256, factory_stock_sha);

            let auth = WriteSafetyAuth {
                allow_regular_file: true,
                ..WriteSafetyAuth::default()
            };
            let inst = install_option_a2(
                &t,
                &z,
                &f,
                &InstallOptions {
                    expected_stock_sha256: Some(factory_stock_sha),
                    expected_zimage_sha256: Some(zimage_sha),
                    dry_run: false,
                    auth,
                    ..InstallOptions::default()
                },
            )
            .expect("install under 128 KiB stack");
            assert!(inst.sector0_flipped);

            let ver = verify_option_a2(&t, &z, Some(factory_stock_sha))
                .expect("verify under 128 KiB stack");
            assert_eq!(ver.zimage_sha256, zimage_sha);

            let rev = revert_to_factory(
                &t,
                &f,
                &RevertOptions {
                    expected_stock_sha256: Some(factory_stock_sha),
                    restore_erased_fill: true,
                    dry_run: false,
                    auth,
                    ..RevertOptions::default()
                },
            )
            .expect("revert under 128 KiB stack");
            assert_eq!(rev.full_image_sha256, factory_full_sha);
        })
        .expect("spawn 128 KiB stack thread");
    handle.join().expect("128 KiB stack thread panicked");

    #[cfg(target_os = "linux")]
    {
        let bin = env!("CARGO_BIN_EXE_option-a2-ffx00");
        let s_t = target_path.to_str().unwrap();
        let s_z = zimage_path.to_str().unwrap();
        let s_f = factory_s0_path.to_str().unwrap();
        let s_stk = factory_stock_sha.to_string();

        let run_ulimit_128 = |args: &[&str]| {
            let out = Command::new("/bin/sh")
                .arg("-c")
                .arg("ulimit -s 128 && exec \"$@\"")
                .arg("--")
                .arg(bin)
                .args(args)
                .output()
                .expect("run cli under ulimit -s 128");
            assert!(
                out.status.success(),
                "CLI under ulimit -s 128 {:?} failed ({:?}): stdout={} stderr={}",
                args,
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        assert!(run_ulimit_128(&["inspect", "--target", s_t]).contains("INSPECT_OK:"));
        assert!(
            run_ulimit_128(&[
                "install",
                "--target",
                s_t,
                "--zimage-dtb",
                s_z,
                "--factory-sector0",
                s_f,
                "--expected-stock-sha256",
                &s_stk,
                "--allow-regular-file",
            ])
            .contains("INSTALL_OK:")
        );
        assert!(
            run_ulimit_128(&[
                "verify",
                "--target",
                s_t,
                "--zimage-dtb",
                s_z,
                "--expected-stock-sha256",
                &s_stk,
            ])
            .contains("VERIFY_OK:")
        );
        assert!(
            run_ulimit_128(&[
                "revert",
                "--target",
                s_t,
                "--factory-sector0",
                s_f,
                "--expected-stock-sha256",
                &s_stk,
                "--restore-erased-fill",
                "--allow-regular-file",
            ])
            .contains(&format!("full_image_sha256={factory_full_sha}"))
        );
    }
}

#[test]
fn phase2b_split_toob_install_stage0_upgrade_verify_and_byte_identical_revert() {
    use option_a2_ffx00::{
        SPLIT_INITRD_ALIGN_SECTORS, SPLIT_KERNEL_MAX_BYTES, STOCK_EMBED_BYTES, SplitInstallOptions,
        cpio, install_split_toob, verify_split_toob,
    };

    let dir = TempDir::new("phase2b-split-toob");
    let target_path = dir.path().join("mock-ffx00.bin");
    let factory_s0_path = dir.path().join("ffx00-sector0.bin");
    let backup_stock_path = dir.path().join("usb-ffx00-stock.bin");
    let kern_v1_path = dir.path().join("zImage-v1-dtb");
    let initrd_v1_path = dir.path().join("initramfs-v1.cpio.zst");
    let kern_v2_path = dir.path().join("zImage-v2-dtb");
    let initrd_v2_path = dir.path().join("initramfs-v2.cpio.zst");

    let (factory_img, factory_s0) = make_synthetic_factory_ffx00();
    let factory_full_sha = Sha256::hash_bytes(&factory_img);
    let stock_start = (STOCK_PROTECTED_FIRST_SECTOR as usize) * SECTOR_SIZE;
    let stock_end = ((STOCK_PROTECTED_LAST_SECTOR_INCL + 1) as usize) * SECTOR_SIZE;
    let factory_stock_sha = Sha256::hash_bytes(&factory_img[stock_start..stock_end]);
    let expected_stock_0_7783_sha = Sha256::hash_bytes(&factory_img[..STOCK_EMBED_BYTES]);

    fs::write(&target_path, &factory_img).unwrap();
    fs::write(&factory_s0_path, factory_s0).unwrap();

    // Realistic Phase 2B Split-TOOB sizes:
    //   kernel = 4.81 MiB (strictly < 7.968 MiB), initramfs = 8.81 MiB ZSTD (+3.80 MiB Stock = ~17.42 MiB <= 17.808 MiB!)
    let kern_v1 = make_synthetic_zimage_dtb(4_990_000, 40_960);
    let kern_v1_sha = Sha256::hash_bytes(&kern_v1);
    fs::write(&kern_v1_path, &kern_v1).unwrap();

    // Non-4-byte-aligned ZSTD length (exercises concat_pad_len 4-byte alignment!)
    let mut initrd_v1 = vec![0x33u8; 9_236_481];
    initrd_v1[..4].copy_from_slice(&[0x28, 0xb5, 0x2f, 0xfd]); // ZSTD magic
    for (i, b) in initrd_v1[4..4096].iter_mut().enumerate() {
        *b = ((i * 73 + 19) & 0xff) as u8;
    }
    let initrd_v1_sha = Sha256::hash_bytes(&initrd_v1);
    fs::write(&initrd_v1_path, &initrd_v1).unwrap();

    let auth = WriteSafetyAuth {
        allow_regular_file: true,
        ..WriteSafetyAuth::default()
    };

    // 1. Fresh Split-TOOB install with Layer-4 USB backup + embedded user Stock CPIO
    let rep = install_split_toob(
        &target_path,
        &kern_v1_path,
        &initrd_v1_path,
        &factory_s0_path,
        &SplitInstallOptions {
            cmdline: "greenlight.direct_ibc=1 greenlight.split=1".to_string(),
            expected_stock_sha256: Some(factory_stock_sha),
            expected_kernel_sha256: Some(kern_v1_sha),
            expected_initramfs_sha256: Some(initrd_v1_sha),
            embed_stock_cpio: true,
            backup_stock_out: Some(backup_stock_path.clone()),
            boot1_path: None,
            require_clean_canvas: true,
            allow_upgrade_from_option_a2: false,
            stage_a_only: false,
            dry_run: false,
            auth,
        },
    )
    .expect("fresh Split-TOOB install");
    assert!(rep.sector0_flipped);
    assert!(!rep.stage0_reverted_stock);
    assert!(rep.embedded_stock_cpio);
    assert_eq!(rep.initrd_start_sector % SPLIT_INITRD_ALIGN_SECTORS, 0);
    assert!(rep.tail_margin_sectors >= 64);
    assert_eq!(rep.stock_protected_sha256, factory_stock_sha);

    // Layer 4 USB backup must be bit-exact sectors 0..=7,783 (3,985,408 B)
    let backup_bytes = fs::read(&backup_stock_path).unwrap();
    assert_eq!(backup_bytes.len(), STOCK_EMBED_BYTES);
    assert_eq!(Sha256::hash_bytes(&backup_bytes), expected_stock_0_7783_sha);

    // Verify 3-entry Split-TOOB + bit-exact embedded /lib/stock/ffx00-stock.bin!
    let ver = verify_split_toob(
        &target_path,
        &kern_v1_path,
        &initrd_v1_path,
        Some(&factory_s0_path),
        Some(factory_stock_sha),
    )
    .expect("verify Split-TOOB");
    assert!(ver.embedded_stock_verified);
    assert_eq!(ver.kernel_sha256, kern_v1_sha);
    assert_eq!(ver.base_initramfs_sha256, initrd_v1_sha);
    assert_eq!(ver.cmdline, "greenlight.direct_ibc=1 greenlight.split=1");

    // 2. Stage-0 Safe Update (Split v1 -> Split v2):
    //    With --stage-a-only, sector 0 MUST revert to factory Stock BEFORE writing v2!
    let mut kern_v2 = make_synthetic_zimage_dtb(3_500_000, 40_960);
    kern_v2[0x100] ^= 0x55;
    let kern_v2_sha = Sha256::hash_bytes(&kern_v2);
    fs::write(&kern_v2_path, &kern_v2).unwrap();

    let mut initrd_v2 = vec![0x44u8; 4_194_307];
    initrd_v2[..4].copy_from_slice(&[0x28, 0xb5, 0x2f, 0xfd]);
    let initrd_v2_sha = Sha256::hash_bytes(&initrd_v2);
    fs::write(&initrd_v2_path, &initrd_v2).unwrap();

    let st0_a = install_split_toob(
        &target_path,
        &kern_v2_path,
        &initrd_v2_path,
        &factory_s0_path,
        &SplitInstallOptions {
            cmdline: "greenlight.direct_ibc=1 ver=2".to_string(),
            expected_stock_sha256: Some(factory_stock_sha),
            expected_kernel_sha256: Some(kern_v2_sha),
            expected_initramfs_sha256: Some(initrd_v2_sha),
            allow_upgrade_from_option_a2: true,
            stage_a_only: true,
            dry_run: false,
            auth,
            ..SplitInstallOptions::default()
        },
    )
    .expect("Stage-0 + Stage-A Split-TOOB upgrade");
    assert!(st0_a.stage0_reverted_stock);
    assert!(!st0_a.sector0_flipped);
    let mid_img = fs::read(&target_path).unwrap();
    assert_eq!(
        &mid_img[..SECTOR_SIZE],
        &factory_s0,
        "Stage-0 MUST revert sector 0 to Stock BEFORE Stage A!"
    );

    // Complete v2 commit (now sector 0 is factory_s0, tail is dirty so require_clean_canvas=false or re-install v1 first)
    let upg = install_split_toob(
        &target_path,
        &kern_v2_path,
        &initrd_v2_path,
        &factory_s0_path,
        &SplitInstallOptions {
            cmdline: "greenlight.direct_ibc=1 ver=2".to_string(),
            expected_stock_sha256: Some(factory_stock_sha),
            require_clean_canvas: false,
            allow_upgrade_from_option_a2: true,
            stage_a_only: false,
            dry_run: false,
            auth,
            ..SplitInstallOptions::default()
        },
    )
    .expect("commit Split-TOOB v2");
    assert!(upg.sector0_flipped);
    let ver2 = verify_split_toob(
        &target_path,
        &kern_v2_path,
        &initrd_v2_path,
        Some(&factory_s0_path),
        Some(factory_stock_sha),
    )
    .expect("verify Split-TOOB v2");
    assert!(ver2.embedded_stock_verified);
    assert_eq!(ver2.kernel_sha256, kern_v2_sha);

    // 3. Oversized Split-TOOB kernel (> 7.968 MiB) & overflowing total (> 44,680) MUST fail closed!
    let too_big_kern = dir.path().join("oversized-split-kern");
    fs::write(
        &too_big_kern,
        make_synthetic_zimage_dtb(SPLIT_KERNEL_MAX_BYTES, 4096),
    )
    .unwrap();
    assert!(matches!(
        install_split_toob(
            &target_path,
            &too_big_kern,
            &initrd_v2_path,
            &factory_s0_path,
            &SplitInstallOptions {
                allow_upgrade_from_option_a2: true,
                dry_run: true,
                ..SplitInstallOptions::default()
            }
        ),
        Err(OptionA2Error::InvalidInput(_))
    ));

    let too_big_initrd = dir.path().join("oversized-split-initrd");
    let mut big_i = vec![0x77u8; 12_000_000];
    big_i[..4].copy_from_slice(&[0x28, 0xb5, 0x2f, 0xfd]);
    fs::write(&too_big_initrd, &big_i).unwrap();
    assert!(matches!(
        install_split_toob(
            &target_path,
            &kern_v1_path,
            &too_big_initrd,
            &factory_s0_path,
            &SplitInstallOptions {
                allow_upgrade_from_option_a2: true,
                dry_run: true,
                ..SplitInstallOptions::default()
            }
        ),
        Err(OptionA2Error::IbcReadBugRisk(_))
    ));

    // 4. Byte-identical 22.9 MiB factory revert (cmp=0 against factory SHA-256!)
    let rev = revert_to_factory(
        &target_path,
        &factory_s0_path,
        &RevertOptions {
            expected_stock_sha256: Some(factory_stock_sha),
            restore_erased_fill: true,
            dry_run: false,
            auth,
            ..RevertOptions::default()
        },
    )
    .expect("revert Split-TOOB to factory");
    assert_eq!(rev.full_image_sha256, factory_full_sha);

    // Verify pure-Rust CPIO helper rejects path traversal
    assert!(cpio::build_stock_cpio_trailer(b"abc", "../etc/passwd").is_err());
    assert!(cpio::build_stock_cpio_trailer(b"abc", "/abs/path").is_err());
}

#[test]
fn phase2b_6layer_preflight_bootloader_allowlist_and_clean_canvas() {
    use option_a2_ffx00::preflight::{
        Boot1CanvasState, DEFAULT_GREENLIGHT_BOOT1_MAGICS, verify_boot1_clean_canvas,
        verify_bootloader_allowlist, verify_clean_canvas,
    };

    let dir = TempDir::new("phase2b-preflight");
    let mtd0 = dir.path().join("ro-mtd0.bin");
    let mtd1_ok = dir.path().join("ro-mtd1-ff.bin");
    let mtd1_bad = dir.path().join("ro-mtd1-00.bin");
    let mtd2 = dir.path().join("ro-mtd2.bin");
    let ffx = dir.path().join("mock-ffx00.bin");
    let boot1_zero = dir.path().join("boot1-zero.bin");
    let boot1_ff = dir.path().join("boot1-ff.bin");
    let boot1_gl = dir.path().join("boot1-glb1.bin");
    let boot1_dirty = dir.path().join("boot1-dirty.bin");
    let boot1_small = dir.path().join("boot1-small.bin");

    let m0_bytes = vec![0x11u8; 65_536];
    let m2_bytes = vec![0x22u8; 131_072];
    let m0_sha = Sha256::hash_bytes(&m0_bytes);
    let m2_sha = Sha256::hash_bytes(&m2_bytes);
    let wrong_sha = Sha256::hash_bytes(b"unknown-bootloader");
    fs::write(&mtd0, &m0_bytes).unwrap();
    fs::write(&mtd1_ok, vec![0xffu8; 65_536]).unwrap();
    fs::write(&mtd1_bad, vec![0x00u8; 65_536]).unwrap();
    fs::write(&mtd2, &m2_bytes).unwrap();

    // Layer 1 PASS with exact allowlists + mtd1[0] == 0xff
    let bl = verify_bootloader_allowlist(&mtd0, &mtd1_ok, &mtd2, &[m0_sha], &[m2_sha])
        .expect("Layer 1 PASS");
    assert_eq!(bl.mtd0_sha256, m0_sha);
    assert_eq!(bl.mtd1_first_byte, 0xff);
    assert_eq!(bl.mtd2_sha256, m2_sha);

    // Layer 1 FAIL-CLOSED cases
    assert!(matches!(
        verify_bootloader_allowlist(&mtd0, &mtd1_bad, &mtd2, &[m0_sha], &[m2_sha]),
        Err(OptionA2Error::SafetyInterlock(_))
    ));
    assert!(matches!(
        verify_bootloader_allowlist(&mtd0, &mtd1_ok, &mtd2, &[wrong_sha], &[m2_sha]),
        Err(OptionA2Error::SafetyInterlock(_))
    ));
    assert!(matches!(
        verify_bootloader_allowlist(&mtd0, &mtd1_ok, &mtd2, &[m0_sha], &[wrong_sha]),
        Err(OptionA2Error::SafetyInterlock(_))
    ));
    assert!(matches!(
        verify_bootloader_allowlist(&mtd0, &mtd1_ok, &mtd2, &[], &[m2_sha]),
        Err(OptionA2Error::SafetyInterlock(_))
    ));

    // Layer 2 boot1 + ffx00 clean-canvas tests
    let (mut factory_img, _) = make_synthetic_factory_ffx00();
    fs::write(&ffx, &factory_img).unwrap();
    fs::write(&boot1_zero, vec![0x00u8; 1_048_576]).unwrap();
    fs::write(&boot1_ff, vec![0xffu8; 524_288]).unwrap();
    let mut gl_b1 = vec![0x00u8; 1_048_576];
    gl_b1[..4].copy_from_slice(b"GLC1");
    fs::write(&boot1_gl, &gl_b1).unwrap();
    let mut dirty_b1 = vec![0x00u8; 1_048_576];
    dirty_b1[..4].copy_from_slice(b"NOPE");
    fs::write(&boot1_dirty, &dirty_b1).unwrap();
    fs::write(&boot1_small, vec![0x00u8; 262_144]).unwrap();

    assert_eq!(
        verify_boot1_clean_canvas(&boot1_zero, false, DEFAULT_GREENLIGHT_BOOT1_MAGICS).unwrap(),
        (1_048_576, Boot1CanvasState::BlankZero)
    );
    assert_eq!(
        verify_boot1_clean_canvas(&boot1_ff, false, DEFAULT_GREENLIGHT_BOOT1_MAGICS).unwrap(),
        (524_288, Boot1CanvasState::BlankFf)
    );
    // Existing Greenlight magic refused on fresh install, allowed on --allow-upgrade
    assert!(verify_boot1_clean_canvas(&boot1_gl, false, DEFAULT_GREENLIGHT_BOOT1_MAGICS).is_err());
    assert_eq!(
        verify_boot1_clean_canvas(&boot1_gl, true, DEFAULT_GREENLIGHT_BOOT1_MAGICS).unwrap(),
        (1_048_576, Boot1CanvasState::ExistingGreenlight(*b"GLC1"))
    );
    // Unknown non-blank data & <512 KiB boot1 always fail closed
    assert!(
        verify_boot1_clean_canvas(&boot1_dirty, true, DEFAULT_GREENLIGHT_BOOT1_MAGICS).is_err()
    );
    assert!(
        verify_boot1_clean_canvas(&boot1_small, false, DEFAULT_GREENLIGHT_BOOT1_MAGICS).is_err()
    );

    // Clean factory ffx00 + blank boot1 passes Layer 2
    let cc = verify_clean_canvas(
        &ffx,
        Some(&boot1_zero),
        false,
        DEFAULT_GREENLIGHT_BOOT1_MAGICS,
    )
    .expect("clean canvas");
    assert!(cc.ffx00_tail_erased_fe);
    assert_eq!(cc.boot1_state, Some(Boot1CanvasState::BlankZero));

    // CLI preflight E2E PASS
    let bin = env!("CARGO_BIN_EXE_option-a2-ffx00");
    let out = Command::new(bin)
        .args([
            "preflight",
            "--target",
            ffx.to_str().unwrap(),
            "--boot1",
            boot1_zero.to_str().unwrap(),
            "--mtd0",
            mtd0.to_str().unwrap(),
            "--mtd1",
            mtd1_ok.to_str().unwrap(),
            "--mtd2",
            mtd2.to_str().unwrap(),
            "--allow-mtd0-sha256",
            &m0_sha.to_string(),
            "--allow-mtd2-sha256",
            &m2_sha.to_string(),
        ])
        .output()
        .expect("run preflight CLI");
    assert!(
        out.status.success(),
        "preflight CLI failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("PREFLIGHT_OK:") && stdout.contains("bootloader_checked=1"));

    // Dirtying a single byte in ffx00 tail fails Layer 2 on non-Option-A2 device!
    factory_img[10_000 * SECTOR_SIZE] = 0x42;
    fs::write(&ffx, &factory_img).unwrap();
    assert!(matches!(
        verify_clean_canvas(
            &ffx,
            Some(&boot1_zero),
            false,
            DEFAULT_GREENLIGHT_BOOT1_MAGICS
        ),
        Err(OptionA2Error::SafetyInterlock(_))
    ));
}

#[test]
fn phase2b_pid1_flash_helper_update_and_uninstall_round_trip() {
    use option_a2_ffx00::pid1_helper::{FlashHelperConfig, parse_action_env, should_auto_run_pid1};
    use option_a2_ffx00::{SplitInstallOptions, install_split_toob, verify_split_toob};

    assert!(!should_auto_run_pid1(Some("option-a2-ffx00")));
    assert!(!should_auto_run_pid1(None));

    // Parser fail-closed checks
    assert!(parse_action_env("GL_FH_ACTION=bogus\n").is_err());
    assert!(parse_action_env("GL_FH_ACTION=uninstall\nUNKNOWN_KEY=1\n").is_err());
    assert!(parse_action_env("GL_FH_ACTION=update\n").is_err());
    assert!(matches!(
        parse_action_env("GL_FH_ACTION='uninstall'\nGL_FH_RESTORE_ERASED_FILL='1'\n").unwrap(),
        FlashHelperConfig::Uninstall {
            restore_erased_fill: true,
            ..
        }
    ));

    let dir = TempDir::new("pid1-flash-helper");
    let ffx = dir.path().join("mock-ffx00.bin");
    let factory_s0_path = dir.path().join("factory-sector0.bin");
    let k1_path = dir.path().join("kernel-v1.dtb");
    let ir1_path = dir.path().join("initramfs-v1.cpio.zst");
    let k2_path = dir.path().join("kernel-v2.dtb");
    let ir2_path = dir.path().join("initramfs-v2.cpio.zst");
    let env_update = dir.path().join("action-update.env");
    let env_uninstall = dir.path().join("action-uninstall.env");

    let (factory_img, factory_s0) = make_synthetic_factory_ffx00();
    let factory_full_sha = Sha256::hash_bytes(&factory_img);
    let stock_start = (STOCK_PROTECTED_FIRST_SECTOR as usize) * SECTOR_SIZE;
    let stock_end = ((STOCK_PROTECTED_LAST_SECTOR_INCL + 1) as usize) * SECTOR_SIZE;
    let factory_stock_sha = Sha256::hash_bytes(&factory_img[stock_start..stock_end]);

    fs::write(&ffx, &factory_img).unwrap();
    fs::write(&factory_s0_path, factory_s0).unwrap();

    let k1 = make_synthetic_zimage_dtb(98_304, 4096);
    let mut ir1 = vec![0x28, 0xb5, 0x2f, 0xfd]; // zstd magic
    ir1.extend((0..32_768).map(|i| (i as u8).wrapping_mul(13)));
    fs::write(&k1_path, &k1).unwrap();
    fs::write(&ir1_path, &ir1).unwrap();

    // Seed initial Split-TOOB v1 install
    let auth = WriteSafetyAuth {
        allow_regular_file: true,
        ..WriteSafetyAuth::default()
    };
    install_split_toob(
        &ffx,
        &k1_path,
        &ir1_path,
        &factory_s0_path,
        &SplitInstallOptions {
            expected_stock_sha256: Some(factory_stock_sha),
            dry_run: false,
            auth,
            ..SplitInstallOptions::default()
        },
    )
    .expect("seed Split-TOOB v1");

    // 1. Execute Stage-0 Safe Update v1 -> v2 via `flash-helper-exec` CLI
    let k2 = make_synthetic_zimage_dtb(114_688, 4096);
    let mut ir2 = vec![0x28, 0xb5, 0x2f, 0xfd];
    ir2.extend((0..40_960).map(|i| (i as u8).wrapping_mul(29).wrapping_add(7)));
    let k2_sha = Sha256::hash_bytes(&k2);
    let ir2_sha = Sha256::hash_bytes(&ir2);
    fs::write(&k2_path, &k2).unwrap();
    fs::write(&ir2_path, &ir2).unwrap();

    fs::write(
        &env_update,
        format!(
            "GL_FH_ACTION=update\n\
             GL_FH_FACTORY_SECTOR0={}\n\
             GL_FH_KERNEL_PATH={}\n\
             GL_FH_KERNEL_SHA256={k2_sha}\n\
             GL_FH_INITRAMFS_PATH={}\n\
             GL_FH_INITRAMFS_SHA256={ir2_sha}\n\
             GL_FH_CMDLINE=greenlight.direct_ibc=1 helper=v2\n\
             GL_FH_EXPECTED_STOCK_SHA256={factory_stock_sha}\n",
            factory_s0_path.display(),
            k2_path.display(),
            ir2_path.display(),
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_option-a2-ffx00");
    let out_upd = Command::new(bin)
        .args([
            "flash-helper-exec",
            "--target",
            ffx.to_str().unwrap(),
            "--action-env",
            env_update.to_str().unwrap(),
            "--allow-regular-file",
        ])
        .output()
        .expect("run flash-helper-exec update");
    assert!(
        out_upd.status.success(),
        "flash-helper-exec update failed: {}",
        String::from_utf8_lossy(&out_upd.stderr)
    );
    let upd_stdout = String::from_utf8_lossy(&out_upd.stdout);
    assert!(upd_stdout.contains("GL_FLASH_HELPER_OK: action=update layout=split-toob"));

    let ver = verify_split_toob(
        &ffx,
        &k2_path,
        &ir2_path,
        Some(&factory_s0_path),
        Some(factory_stock_sha),
    )
    .expect("verify Split-TOOB after helper update");
    assert_eq!(ver.kernel_sha256, k2_sha);
    assert_eq!(ver.cmdline, "greenlight.direct_ibc=1 helper=v2");
    assert!(ver.embedded_stock_verified);

    // 2. Execute Uninstall via `flash-helper-exec` CLI -> byte-identical 22.9 MiB factory image!
    fs::write(
        &env_uninstall,
        format!(
            "GL_FH_ACTION=uninstall\n\
             GL_FH_FACTORY_SECTOR0={}\n\
             GL_FH_RESTORE_ERASED_FILL=1\n\
             GL_FH_EXPECTED_STOCK_SHA256={factory_stock_sha}\n",
            factory_s0_path.display(),
        ),
    )
    .unwrap();

    let out_un = Command::new(bin)
        .args([
            "flash-helper-exec",
            "--target",
            ffx.to_str().unwrap(),
            "--action-env",
            env_uninstall.to_str().unwrap(),
            "--allow-regular-file",
        ])
        .output()
        .expect("run flash-helper-exec uninstall");
    assert!(
        out_un.status.success(),
        "flash-helper-exec uninstall failed: {}",
        String::from_utf8_lossy(&out_un.stderr)
    );
    let un_stdout = String::from_utf8_lossy(&out_un.stdout);
    assert!(un_stdout.contains("GL_FLASH_HELPER_OK: action=uninstall"));

    let restored_sha = Sha256::hash_bytes(&fs::read(&ffx).unwrap());
    assert_eq!(
        restored_sha, factory_full_sha,
        "flash-helper uninstall must restore byte-exact 22.9 MiB factory image (cmp=0)!"
    );

    // 3. [P1-2] Verify `backup-stock --out <SYMLINK>` fails closed and does NOT clobber target!
    let sentinel = dir.path().join("sentinel.bin");
    fs::write(&sentinel, b"DO-NOT-CLOBBER").unwrap();
    let sym_out = dir.path().join("symlink-backup.bin");
    std::os::unix::fs::symlink(&sentinel, &sym_out).unwrap();
    let bkp_sym = Command::new(bin)
        .args([
            "backup-stock",
            "--target",
            ffx.to_str().unwrap(),
            "--factory-sector0",
            factory_s0_path.to_str().unwrap(),
            "--out",
            sym_out.to_str().unwrap(),
        ])
        .output()
        .expect("run backup-stock onto symlink");
    assert!(
        !bkp_sym.status.success(),
        "backup-stock must refuse symlink --out!"
    );
    assert_eq!(fs::read(&sentinel).unwrap(), b"DO-NOT-CLOBBER");

    // Valid atomic backup-stock succeeds and verifies SHA-256 readback!
    let real_bkp = dir.path().join("stock-0-7783.bin");
    let bkp_ok = Command::new(bin)
        .args([
            "backup-stock",
            "--target",
            ffx.to_str().unwrap(),
            "--factory-sector0",
            factory_s0_path.to_str().unwrap(),
            "--out",
            real_bkp.to_str().unwrap(),
        ])
        .output()
        .expect("run backup-stock atomic");
    assert!(
        bkp_ok.status.success(),
        "backup-stock failed: {}",
        String::from_utf8_lossy(&bkp_ok.stderr)
    );
    assert!(String::from_utf8_lossy(&bkp_ok.stdout).contains("BACKUP_STOCK_OK: bytes=3985408"));

    // 4. [P2-1] Verify resolve_flashfx_module_paths fallback for -localversion & directory scan!
    use option_a2_ffx00::pid1_helper::{FLASHFX_MODULE_REL_PATHS, resolve_flashfx_module_paths};
    let mods_root = dir.path().join("lib-modules");
    for rel in FLASHFX_MODULE_REL_PATHS {
        let p = mods_root.join("3.0.35").join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"\x7fELF").unwrap();
    }
    let resolved_fallback = resolve_flashfx_module_paths(&mods_root, "3.0.35-mazda-dirty");
    assert_eq!(
        resolved_fallback[0],
        mods_root.join("3.0.35/kernel/datalight/ffxos/ffxos.ko")
    );
    let mods_alt = dir.path().join("lib-modules-alt");
    for rel in FLASHFX_MODULE_REL_PATHS {
        let p = mods_alt.join("3.0.35-eu-rev2").join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"\x7fELF").unwrap();
    }
    let resolved_scan = resolve_flashfx_module_paths(&mods_alt, "3.0.35-other");
    assert_eq!(
        resolved_scan[2],
        mods_alt.join("3.0.35-eu-rev2/kernel/datalight/ffxblk/ffxblk.ko")
    );
}

#[test]
fn phase2b_vip_keepalive_wire_protocol_spidev_guard_and_module_resolvers() {
    use option_a2_ffx00::pid1_helper::{
        FlashHelperConfig, RELFS_MODULE_REL_PATHS, SPIDEV_MODULE_REL_PATH, VIP_FRAME_ACK,
        VIP_FRAME_IDLE, VIP_FRAME_NACK, VIP_MSG_HB_REQ, VIP_MSG_HB_RESP, VIP_MSG_MAP_NORMAL_MODE,
        VIP_MSG_MAP_POWERDOWN_READY, VIP_MSG_POWER_HOLD, VIP_MSG_SPI_COMM_READY, VIP_MSG_SYS_HELLO,
        VIP_SPI_DEV, VipLinkMini, VipRxFrame, decode_vip_rx, encode_vip_frame,
        requires_vip_keepalive, resolve_relfs_module_paths, resolve_spidev_module_path,
        validate_vip_spi_dev,
    };
    use std::path::PathBuf;

    // 1. Strict SPI-NOR guard: ONLY /dev/spidev1.0 is permitted!
    assert!(validate_vip_spi_dev(VIP_SPI_DEV).is_ok());
    for forbidden in ["/dev/spidev0.0", "/dev/spidev0.1", "/dev/spidev3.0", ""] {
        assert!(
            matches!(
                validate_vip_spi_dev(forbidden),
                Err(OptionA2Error::ForbiddenTarget(_))
            ),
            "expected ForbiddenTarget for `{forbidden}`"
        );
    }

    // 2. Exact 20-byte Renesas VIP wire vectors (verified against vip.rs & live 2.6h soak)
    let hb = encode_vip_frame(VIP_MSG_HB_RESP, &[]);
    assert_eq!((hb[0], hb[1], hb[2], hb[19]), (0x30, 0x00, 0x00, 0x30));
    let pwr = encode_vip_frame(VIP_MSG_POWER_HOLD, b"1");
    assert_eq!(
        (pwr[0], pwr[1], pwr[2], pwr[3], pwr[19]),
        (0x43, 0x00, 0x01, 0x31, 0x75)
    );
    let norm = encode_vip_frame(VIP_MSG_MAP_NORMAL_MODE, b"1");
    assert_eq!(
        (norm[0], norm[1], norm[2], norm[3], norm[19]),
        (0x50, 0x00, 0x01, 0x31, 0x82)
    );
    let pd = encode_vip_frame(VIP_MSG_MAP_POWERDOWN_READY, b"0");
    assert_eq!(
        (pd[0], pd[1], pd[2], pd[3], pd[19]),
        (0x51, 0x00, 0x01, 0x30, 0x82)
    );
    let hello = encode_vip_frame(VIP_MSG_SYS_HELLO, &[]);
    assert_eq!(
        (hello[0], hello[1], hello[2], hello[19]),
        (0x02, 0x00, 0x00, 0x02)
    );
    let ready = encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]);
    assert_eq!(
        (ready[0], ready[1], ready[2], ready[19]),
        (0x60, 0x01, 0x00, 0x61)
    );
    assert_eq!(decode_vip_rx(&VIP_FRAME_IDLE), VipRxFrame::Idle);
    assert_eq!(decode_vip_rx(&VIP_FRAME_ACK), VipRxFrame::Ack);
    assert_eq!(decode_vip_rx(&VIP_FRAME_NACK), VipRxFrame::Nack);

    // 3. Stop-and-wait handshake, reactive HB_REQ / SYS_HELLO, and BadChecksum -> NACK
    let mut link = VipLinkMini::new();
    link.enqueue_startup_handshake();
    let expected_startup = [hb, pwr, norm, pd, hello, ready];
    for exp in expected_startup {
        let (tx, sd) = link.next_tx_frame();
        assert_eq!(tx, exp);
        assert!(sd);
        assert_eq!(link.on_rx_frame(&VIP_FRAME_IDLE, sd), VipRxFrame::Idle);
        let (tx_wait, sd_wait) = link.next_tx_frame();
        assert_eq!(tx_wait, VIP_FRAME_IDLE);
        assert!(!sd_wait);
        assert_eq!(link.on_rx_frame(&VIP_FRAME_ACK, sd_wait), VipRxFrame::Ack);
    }
    assert_eq!(link.rx_acks, 6);
    assert_eq!(link.cs_change, 0);

    // VIP sends MSG_HB_REQ (0x0031) -> we reply FRAME_ACK then MSG_HB_RESP (0x0030)!
    let hb_req = encode_vip_frame(VIP_MSG_HB_REQ, &[]);
    assert_eq!(
        link.on_rx_frame(&hb_req, false),
        VipRxFrame::Data {
            msg_id: VIP_MSG_HB_REQ,
            len: 0
        }
    );
    let (tx_ack, sd_ack) = link.next_tx_frame();
    assert_eq!(tx_ack, VIP_FRAME_ACK);
    assert!(!sd_ack);
    link.on_rx_frame(&VIP_FRAME_IDLE, sd_ack);
    let (tx_hb, sd_hb) = link.next_tx_frame();
    assert_eq!(tx_hb, hb);
    assert!(sd_hb);
    link.on_rx_frame(&VIP_FRAME_IDLE, sd_hb);
    let (tx_i, sd_i) = link.next_tx_frame();
    assert_eq!(tx_i, VIP_FRAME_IDLE);
    link.on_rx_frame(&VIP_FRAME_ACK, sd_i);

    // Bad checksum -> next TX is FRAME_NACK
    let mut corrupt = hb_req;
    corrupt[19] ^= 0xff;
    assert_eq!(link.on_rx_frame(&corrupt, false), VipRxFrame::BadChecksum);
    assert_eq!(link.rx_bad_csum, 1);
    let (tx_nack, sd_nack) = link.next_tx_frame();
    assert_eq!(tx_nack, VIP_FRAME_NACK);
    assert!(!sd_nack);

    // 4. Adaptive Stock 3.0.35 cs_change 0 -> 1 fallback after 12 unanswered transfers
    let mut dead_link = VipLinkMini::new();
    dead_link.enqueue_startup_handshake();
    assert_eq!(dead_link.cs_change, 0);
    for _ in 0..12 {
        let (_tx, sd) = dead_link.next_tx_frame();
        dead_link.on_rx_frame(&VIP_FRAME_IDLE, sd);
    }
    assert_eq!(dead_link.cs_change, 1);
    let (tx_rehandshake, sd_re) = dead_link.next_tx_frame();
    assert_eq!(tx_rehandshake, hb);
    assert!(sd_re);

    // 5. requires_vip_keepalive policy
    let dummy_sha = Sha256::hash_bytes(b"k");
    assert!(requires_vip_keepalive(&FlashHelperConfig::Update {
        factory_sector0_path: PathBuf::from("/gl-fh/factory-sector0.bin"),
        kernel_path: PathBuf::from("/gl-fh/kernel.dtb"),
        expected_kernel_sha256: dummy_sha,
        initramfs_path: None,
        expected_initramfs_sha256: None,
        cmdline: "greenlight.direct_ibc=1".to_string(),
        embed_stock_cpio: true,
        boot1_path: None,
        os_name: "Custom OS".to_string(),
        expected_stock_sha256: None,
    }));
    assert!(requires_vip_keepalive(&FlashHelperConfig::Uninstall {
        factory_sector0_path: PathBuf::from("/gl-fh/factory-sector0.bin"),
        restore_erased_fill: true,
        scrub_boot1: true,
        boot1_path: None,
        os_name: "Custom OS".to_string(),
        expected_stock_sha256: None,
    }));
    assert!(!requires_vip_keepalive(&FlashHelperConfig::Uninstall {
        factory_sector0_path: PathBuf::from("/gl-fh/factory-sector0.bin"),
        restore_erased_fill: false,
        scrub_boot1: false,
        boot1_path: None,
        os_name: "Custom OS".to_string(),
        expected_stock_sha256: None,
    }));

    // 6. relfs & spidev.ko module resolvers (including -localversion fallback & symlink refusal!)
    let dir = TempDir::new("pid1-vip-resolvers");
    let mods_root = dir.path().join("initrd-mods");
    for rel in RELFS_MODULE_REL_PATHS {
        let p = mods_root.join("3.0.35").join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"\x7fELF").unwrap();
    }
    let relfs = resolve_relfs_module_paths(&mods_root, "3.0.35-dirty");
    assert_eq!(
        relfs[2],
        mods_root.join("3.0.35/kernel/datalight/relfs/relfs.ko")
    );

    let rootfs = dir.path().join("newroot");
    let spidev_real = rootfs
        .join("lib/modules/3.0.35-custom")
        .join(SPIDEV_MODULE_REL_PATH);
    fs::create_dir_all(spidev_real.parent().unwrap()).unwrap();
    fs::write(&spidev_real, b"\x7fELF").unwrap();
    assert_eq!(
        resolve_spidev_module_path(&rootfs, "3.0.35-other"),
        Some(spidev_real.clone())
    );

    // Symlink spidev.ko must be rejected (returns None)!
    let bad_rootfs = dir.path().join("badroot");
    let sym_spidev = bad_rootfs
        .join("lib/modules/3.0.35")
        .join(SPIDEV_MODULE_REL_PATH);
    fs::create_dir_all(sym_spidev.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&spidev_real, &sym_spidev).unwrap();
    assert_eq!(resolve_spidev_module_path(&bad_rootfs, "3.0.35"), None);
}

#[test]
fn phase1_mzf1_anchor_roundtrip_os_overwrite_and_zero_byte_diff_scrub() {
    use option_a2_ffx00::mzf1::{
        FactorySector0Source, MZF1_RECORD_LEN, MZF1_SLOT_A_OFFSET, MZF1_SLOT_B_OFFSET, Mzf1Anchor,
        Mzf1AnchorOutcome, read_mzf1_anchor, resolve_factory_sector0_with_fallback,
        validate_boot1_target_path,
    };
    use option_a2_ffx00::pid1_helper::parse_action_env;
    use option_a2_ffx00::preflight::{
        Boot1CanvasState, DEFAULT_GREENLIGHT_BOOT1_MAGICS, verify_boot1_clean_canvas,
    };
    use option_a2_ffx00::{
        SplitInstallOptions, extract_stock_toob_image, install_split_toob,
        revert_to_factory_from_bytes,
    };

    // 1. Forbidden boot1 paths MUST fail closed!
    for bad in [
        "/dev/mmcblk0",
        "/dev/mmcblk0p1",
        "/dev/mmcblk0boot0",
        "/dev/mmcblk0rpmb",
        "/dev/mtd0",
        "/dev/mtdblock2",
        "/dev/spidev0.0",
        "/dev/mem",
        "/dev/ffx00",
    ] {
        assert!(
            matches!(
                validate_boot1_target_path(Path::new(bad), false),
                Err(OptionA2Error::ForbiddenTarget(_))
            ),
            "expected ForbiddenTarget for {bad}"
        );
        assert!(
            matches!(
                validate_boot1_target_path(Path::new(bad), true),
                Err(OptionA2Error::ForbiddenTarget(_))
            ),
            "expected ForbiddenTarget even with allow_regular_file for {bad}"
        );
    }
    assert!(validate_boot1_target_path(Path::new("/dev/mmcblk0boot1"), false).is_ok());

    // 2. GL_FH_EMBED_STOCK=0 MUST fail closed!
    assert!(matches!(
        parse_action_env(
            "GL_FH_ACTION=update\nGL_FH_KERNEL_PATH=/k\nGL_FH_KERNEL_SHA256=0000000000000000000000000000000000000000000000000000000000000000\nGL_FH_EMBED_STOCK=0\n"
        ),
        Err(OptionA2Error::SafetyInterlock(_))
    ));

    // 3. Full 0-byte-diff round-trip for BOTH 0x00 (MMC04G) and 0xFF blank factory boot1 fills:
    //    Pristine factory -> Install OS-A -> Simulate mzd-persist GLC1/GLB1 writes ->
    //    Overwrite OS-B (MZF1 preserved untouched!) -> Corrupt Slot A & verify self-heal ->
    //    Zero-USB Uninstall (--restore-erased-fill --scrub-boot1) -> 0 bytes differ on BOTH chips!
    for fill_byte in [0x00u8, 0xffu8] {
        let dir = TempDir::new(&format!("mzf1-roundtrip-{fill_byte:02x}"));
        let ffx_path = dir.path().join("mock-ffx00.bin");
        let boot1_path = dir.path().join("mock-boot1.bin");
        let factory_s0_path = dir.path().join("factory-sector0.bin");
        let stock_fallback_path = dir.path().join("ffx00-stock.bin");
        let k_a_path = dir.path().join("os-a-kernel");
        let ir_a_path = dir.path().join("os-a-initrd");
        let k_b_path = dir.path().join("os-b-kernel");
        let ir_b_path = dir.path().join("os-b-initrd");

        let (factory_img, factory_s0) = make_synthetic_factory_ffx00();
        let factory_ffx_sha = Sha256::hash_bytes(&factory_img);
        let factory_stock_sha = Sha256::hash_bytes(&factory_img[512..(7789 * 512)]);
        fs::write(&ffx_path, &factory_img).unwrap();
        fs::write(&factory_s0_path, factory_s0).unwrap();

        let boot1_init = vec![fill_byte; 1024 * 1024]; // 1 MiB mock mmcblk0boot1
        let factory_boot1_sha = Sha256::hash_bytes(&boot1_init);
        fs::write(&boot1_path, &boot1_init).unwrap();

        let k_a = make_synthetic_zimage_dtb(96 * 1024, 4096);
        let mut ir_a = vec![0x28, 0xb5, 0x2f, 0xfd];
        ir_a.extend((0..32_768).map(|i| (i as u8).wrapping_mul(13)));
        fs::write(&k_a_path, &k_a).unwrap();
        fs::write(&ir_a_path, &ir_a).unwrap();

        let k_b = make_synthetic_zimage_dtb(104 * 1024, 4096);
        let mut ir_b = vec![0x28, 0xb5, 0x2f, 0xfd];
        ir_b.extend((0..40_960).map(|i| (i as u8).wrapping_mul(31).wrapping_add(9)));
        fs::write(&k_b_path, &k_b).unwrap();
        fs::write(&ir_b_path, &ir_b).unwrap();

        let auth = WriteSafetyAuth {
            allow_regular_file: true,
            ..WriteSafetyAuth::default()
        };

        // 3a. Refusing embed_stock_cpio = false MUST fail closed!
        assert!(matches!(
            install_split_toob(
                &ffx_path,
                &k_a_path,
                &ir_a_path,
                &factory_s0_path,
                &SplitInstallOptions {
                    embed_stock_cpio: false,
                    boot1_path: Some(boot1_path.clone()),
                    dry_run: false,
                    auth,
                    ..SplitInstallOptions::default()
                }
            ),
            Err(OptionA2Error::SafetyInterlock(_))
        ));

        // 3b. Fresh install OS-A -> writes mirrored A/B MZF1 anchor with exact fill_byte!
        let rep_a = install_split_toob(
            &ffx_path,
            &k_a_path,
            &ir_a_path,
            &factory_s0_path,
            &SplitInstallOptions {
                expected_stock_sha256: Some(factory_stock_sha),
                boot1_path: Some(boot1_path.clone()),
                backup_stock_out: Some(stock_fallback_path.clone()),
                dry_run: false,
                auth,
                ..SplitInstallOptions::default()
            },
        )
        .expect("fresh OS-A Split-TOOB install with MZF1");
        assert_eq!(
            rep_a.mzf1_outcome,
            Some(Mzf1AnchorOutcome::WrittenFresh {
                boot1_factory_fill: fill_byte
            })
        );
        let loaded = read_mzf1_anchor(&boot1_path).unwrap().unwrap();
        assert!(loaded.slot_a_valid && loaded.slot_b_valid);
        assert_eq!(loaded.anchor.boot1_factory_fill, fill_byte);
        assert_eq!(loaded.anchor.factory_sector0, factory_s0);
        assert_eq!(loaded.anchor.stock_protected_sha256, factory_stock_sha);

        // Preflight recognizes MZF1-only boot1 on --allow-upgrade!
        let (_sz, st) =
            verify_boot1_clean_canvas(&boot1_path, true, DEFAULT_GREENLIGHT_BOOT1_MAGICS).unwrap();
        assert_eq!(st, Boot1CanvasState::ExistingGreenlight(*b"MZF1"));

        // 3c. Simulate runtime mzd-persist writing GLC1 (0x00000/0x00800) + GLB1 (0x01000) + GLM1 (0x21000)
        //     Verify ZERO overlap with MZF1 at 0x00400/0x00C00!
        {
            let mut raw = fs::read(&boot1_path).unwrap();
            raw[0x00000..0x00004].copy_from_slice(b"GLC1");
            raw[0x00800..0x00804].copy_from_slice(b"GLC1");
            raw[0x01000..0x01004].copy_from_slice(b"GLB1");
            raw[0x21000..0x21004].copy_from_slice(b"GLM1");
            // Also corrupt MZF1 Slot A to prove OS-B upgrade self-heals Slot A from Slot B!
            raw[MZF1_SLOT_A_OFFSET as usize + 100] ^= 0x55;
            fs::write(&boot1_path, raw).unwrap();
        }
        let torn = read_mzf1_anchor(&boot1_path).unwrap().unwrap();
        assert!(!torn.slot_a_valid && torn.slot_b_valid);

        // 3d. Overwrite OS-A -> OS-B: preserves MZF1 untouched & heals torn Slot A!
        let rep_b = install_split_toob(
            &ffx_path,
            &k_b_path,
            &ir_b_path,
            &factory_s0_path,
            &SplitInstallOptions {
                expected_stock_sha256: Some(factory_stock_sha),
                boot1_path: Some(boot1_path.clone()),
                allow_upgrade_from_option_a2: true,
                dry_run: false,
                auth,
                ..SplitInstallOptions::default()
            },
        )
        .expect("OS-A -> OS-B Split-TOOB overwrite");
        assert_eq!(
            rep_b.mzf1_outcome,
            Some(Mzf1AnchorOutcome::Preserved {
                boot1_factory_fill: fill_byte,
                healed_slot: true,
            })
        );
        let healed = read_mzf1_anchor(&boot1_path).unwrap().unwrap();
        assert!(healed.slot_a_valid && healed.slot_b_valid);
        assert_eq!(healed.anchor.boot1_factory_fill, fill_byte);

        // 3e. Resolve factory Sector 0 purely from MZF1 (Zero-USB!) and execute full 0-byte-diff revert!
        let resolved =
            resolve_factory_sector0_with_fallback(Some(&boot1_path), Some(&stock_fallback_path))
                .expect("resolve factory sector 0 from MZF1");
        assert_eq!(
            resolved.source,
            FactorySector0Source::Boot1Mzf1 {
                boot1_factory_fill: fill_byte
            }
        );

        let rev = revert_to_factory_from_bytes(
            &ffx_path,
            &resolved.factory_sector0,
            &RevertOptions {
                expected_stock_sha256: resolved.stock_protected_sha256,
                restore_erased_fill: true,
                boot1_path: Some(boot1_path.clone()),
                scrub_boot1: true,
                dry_run: false,
                auth,
            },
        )
        .expect("Zero-USB 0-byte-diff revert across ffx00 + boot1");
        assert_eq!(
            rev.full_image_sha256, factory_ffx_sha,
            "ffx00 MUST be 0-bytes-different from factory!"
        );
        let scrub = rev.boot1_scrub.expect("boot1 scrub report");
        assert_eq!(scrub.fill_byte, fill_byte);
        assert_eq!(
            scrub.full_boot1_sha256, factory_boot1_sha,
            "boot1 MUST be 0-bytes-different from factory fill 0x{fill_byte:02x}!"
        );
        assert_eq!(fs::read(&ffx_path).unwrap(), factory_img);
        assert_eq!(fs::read(&boot1_path).unwrap(), boot1_init);

        // 3f. Even if boot1 is completely wiped (all zeros), fallback to /lib/stock/ffx00-stock.bin[0..512]
        //     STILL resolves factory Sector 0 cleanly for Zero-USB Uninstall!
        let wiped_b1 = dir.path().join("wiped-boot1.bin");
        fs::write(&wiped_b1, vec![0u8; 512 * 1024]).unwrap();
        let fb = resolve_factory_sector0_with_fallback(Some(&wiped_b1), Some(&stock_fallback_path))
            .expect("fallback to stock TOOB when boot1 wiped");
        assert_eq!(fb.source, FactorySector0Source::StockToobFallback);
        assert_eq!(fb.factory_sector0, factory_s0);

        // 3g. MZF1 codec rejects bit flips & disagreed A/B slots fail-closed!
        let enc = Mzf1Anchor::new(factory_s0, factory_stock_sha, fill_byte)
            .unwrap()
            .encode();
        assert_eq!(enc.len(), MZF1_RECORD_LEN);
        let mut bad = enc;
        bad[MZF1_RECORD_LEN - 1] ^= 0x80;
        assert!(matches!(
            Mzf1Anchor::decode(&bad),
            Err(OptionA2Error::IntegrityMismatch(_))
        ));

        // Verify clean reinstall after uninstall works again (0 bytes leftover)!
        let (stock_again, _) = extract_stock_toob_image(&ffx_path, &factory_s0_path).unwrap();
        assert_eq!(&stock_again[..512], &factory_s0);
        let mut raw_ab = vec![fill_byte; 512 * 1024];
        let enc_00 = Mzf1Anchor::new(factory_s0, factory_stock_sha, 0x00)
            .unwrap()
            .encode();
        let enc_ff = Mzf1Anchor::new(factory_s0, factory_stock_sha, 0xff)
            .unwrap()
            .encode();
        raw_ab[MZF1_SLOT_A_OFFSET as usize..MZF1_SLOT_A_OFFSET as usize + MZF1_RECORD_LEN]
            .copy_from_slice(&enc_00);
        raw_ab[MZF1_SLOT_B_OFFSET as usize..MZF1_SLOT_B_OFFSET as usize + MZF1_RECORD_LEN]
            .copy_from_slice(&enc_ff);
        let disagree_b1 = dir.path().join("disagree-boot1.bin");
        fs::write(&disagree_b1, raw_ab).unwrap();
        assert!(matches!(
            read_mzf1_anchor(&disagree_b1),
            Err(OptionA2Error::IntegrityMismatch(_))
        ));
    }
}

#[test]
fn path_a_cli_install_ab_swap_and_0byte_uninstall_e2e() {
    use mzd_boot_layout::{
        FactoryMbrLayout, MBR_SIG_OFFSET, MBR_SIGNATURE, MBR_TABLE_OFFSET, MbrPartition,
    };

    let dir = TempDir::new("path_a_cli_e2e");
    let ffx = dir.path().join("ffx00.bin");
    let boot1 = dir.path().join("boot1.bin");
    let mbr = dir.path().join("mmcblk0.mbr");
    let p1_dir = dir.path().join("p1");
    let p3_dir = dir.path().join("p3");
    let scratch_dir = dir.path().join("scratch");
    let os_a_dir = dir.path().join("os-a");
    let os_b_dir = dir.path().join("os-b");
    let prog_json = dir.path().join("progress.json");

    fs::create_dir_all(p1_dir.join("jci/resources")).unwrap();
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&scratch_dir).unwrap();
    fs::create_dir_all(os_a_dir.join("sbin")).unwrap();
    fs::create_dir_all(os_b_dir.join("sbin")).unwrap();

    fs::write(p1_dir.join("jci/resources/map.dat"), vec![0x42u8; 32_768]).unwrap();
    fs::write(os_a_dir.join("sbin/init"), b"#!/bin/sh\necho os-a\n").unwrap();
    fs::write(os_b_dir.join("sbin/init"), b"#!/bin/sh\necho os-b\n").unwrap();

    let (ffx_bytes, _factory_s0) = make_synthetic_factory_ffx00();
    let factory_full_sha = Sha256::hash_bytes(&ffx_bytes);
    fs::write(&ffx, &ffx_bytes).unwrap();
    fs::write(&boot1, vec![0x00u8; 512 * 1024]).unwrap();

    let factory = FactoryMbrLayout::hardware_factory();
    let enc_part = |p: MbrPartition| -> [u8; 16] {
        let mut e = [0u8; 16];
        e[4] = p.partition_type;
        e[8..12].copy_from_slice(&(p.start_sector as u32).to_le_bytes());
        e[12..16].copy_from_slice(&(p.sector_count as u32).to_le_bytes());
        e
    };
    let mut factory_mbr = [0u8; 512];
    factory_mbr[MBR_TABLE_OFFSET..MBR_TABLE_OFFSET + 16].copy_from_slice(&enc_part(factory.p1));
    factory_mbr[MBR_TABLE_OFFSET + 16..MBR_TABLE_OFFSET + 32]
        .copy_from_slice(&enc_part(factory.p2));
    factory_mbr[MBR_SIG_OFFSET..512].copy_from_slice(&MBR_SIGNATURE);
    fs::write(&mbr, factory_mbr).unwrap();

    let mb_k = dir.path().join("mzd-boot-zImage.dtb");
    let mb_ir = dir.path().join("mzd-boot-initramfs.cpio.zst");
    fs::write(&mb_k, make_synthetic_zimage_dtb(98_304, 4096)).unwrap();
    let mut ir_bytes = vec![0x28, 0xb5, 0x2f, 0xfd];
    ir_bytes.extend((0..32_768).map(|i| (i as u8).wrapping_mul(17)));
    fs::write(&mb_ir, &ir_bytes).unwrap();

    let bin = env!("CARGO_BIN_EXE_option-a2-ffx00");

    // 1. First-time Path A install via CLI
    let out_inst = Command::new(bin)
        .args([
            "path-a-install",
            "--target",
            ffx.to_str().unwrap(),
            "--mbr-dev",
            mbr.to_str().unwrap(),
            "--p1-dir",
            p1_dir.to_str().unwrap(),
            "--p3-dir",
            p3_dir.to_str().unwrap(),
            "--scratch-dir",
            scratch_dir.to_str().unwrap(),
            "--rootfs-dir",
            os_a_dir.to_str().unwrap(),
            "--os-name",
            "Greenlight",
            "--os-version",
            "0.4.0",
            "--mzd-boot-kernel",
            mb_k.to_str().unwrap(),
            "--mzd-boot-initramfs",
            mb_ir.to_str().unwrap(),
            "--boot1",
            boot1.to_str().unwrap(),
            "--min-scratch-bytes",
            "1048576",
            "--progress-file",
            prog_json.to_str().unwrap(),
            "--allow-regular-file",
        ])
        .output()
        .expect("run path-a-install");
    assert!(
        out_inst.status.success(),
        "path-a-install failed: {}",
        String::from_utf8_lossy(&out_inst.stderr)
    );
    let inst_out = String::from_utf8_lossy(&out_inst.stdout);
    assert!(inst_out.contains("PATH_A_INSTALL_OK: resumed=none slot=a"));
    assert!(inst_out.contains("recovery_cleaned=1"));
    assert!(
        fs::read_to_string(&prog_json)
            .unwrap()
            .contains("\"pct\":100")
    );
    assert_ne!(fs::read(&mbr).unwrap(), factory_mbr.to_vec());

    // 2. Thrash-free A/B swap via CLI (identical mzd-boot -> skipped=1, Slot B pending!)
    let out_swap = Command::new(bin)
        .args([
            "path-a-swap",
            "--p3-dir",
            p3_dir.to_str().unwrap(),
            "--rootfs-dir",
            os_b_dir.to_str().unwrap(),
            "--os-name",
            "MyOS",
            "--os-version",
            "1.0",
            "--target",
            ffx.to_str().unwrap(),
            "--mzd-boot-kernel",
            mb_k.to_str().unwrap(),
            "--mzd-boot-initramfs",
            mb_ir.to_str().unwrap(),
            "--boot1",
            boot1.to_str().unwrap(),
            "--allow-regular-file",
        ])
        .output()
        .expect("run path-a-swap");
    assert!(
        out_swap.status.success(),
        "path-a-swap failed: {}",
        String::from_utf8_lossy(&out_swap.stderr)
    );
    let swap_out = String::from_utf8_lossy(&out_swap.stdout);
    assert!(
        swap_out.contains("PATH_A_SWAP_OK: prev_slot=a target_slot=b default_os=custom")
            && swap_out.contains("mzd_boot_skipped=1")
    );

    // 3. Full Option 2A Uninstall via CLI -> exact 512 B MBR + exact 22.9 MiB ffx00 + exact p1!
    let out_un = Command::new(bin)
        .args([
            "path-a-uninstall",
            "--target",
            ffx.to_str().unwrap(),
            "--mbr-dev",
            mbr.to_str().unwrap(),
            "--p1-dir",
            p1_dir.to_str().unwrap(),
            "--p3-dir",
            p3_dir.to_str().unwrap(),
            "--scratch-dir",
            scratch_dir.to_str().unwrap(),
            "--os-name",
            "MyOS 1.0",
            "--boot1",
            boot1.to_str().unwrap(),
            "--min-scratch-bytes",
            "1048576",
            "--allow-regular-file",
        ])
        .output()
        .expect("run path-a-uninstall");
    assert!(
        out_un.status.success(),
        "path-a-uninstall failed: {}",
        String::from_utf8_lossy(&out_un.stderr)
    );
    let un_out = String::from_utf8_lossy(&out_un.stdout);
    assert!(un_out.contains("PATH_A_UNINSTALL_OK: resumed=none"));
    assert!(un_out.contains("boot1_scrubbed=1 recovery_cleaned=1"));
    assert_eq!(fs::read(&mbr).unwrap(), factory_mbr.to_vec());
    assert_eq!(
        Sha256::hash_bytes(&fs::read(&ffx).unwrap()),
        factory_full_sha
    );
    assert_eq!(
        fs::read(p1_dir.join("jci/resources/map.dat")).unwrap(),
        vec![0x42u8; 32_768]
    );
}

#[test]
fn pid1_path_a_action_env_ext4_modules_and_elf_interp_parser() {
    use option_a2_ffx00::pid1_helper::{
        FlashHelperConfig, parse_action_env, parse_elf_pt_interp, requires_vip_keepalive,
        resolve_ext4_module_paths,
    };

    let ksha = "1".repeat(64);
    let irsha = "2".repeat(64);
    let raw_install = format!(
        "GL_FH_ACTION=path-a-install\n\
         GL_FH_FACTORY_SECTOR0=/gl-fh/factory-sector0.bin\n\
         GL_FH_KERNEL_PATH=/gl-fh/kernel.dtb\n\
         GL_FH_KERNEL_SHA256={ksha}\n\
         GL_FH_INITRAMFS_PATH=/gl-fh/initramfs.bin\n\
         GL_FH_INITRAMFS_SHA256={irsha}\n\
         GL_FH_CMDLINE=mzd.direct_ibc=1\n\
         GL_FH_ROOTFS_REL=boot/rootfs\n\
         GL_FH_OS_NAME=Greenlight\n\
         GL_FH_OS_VERSION=0.5.0\n\
         GL_FH_SCRATCH_DEV=/dev/sda1\n"
    );
    let cfg_i = parse_action_env(&raw_install).expect("parse path-a-install");
    assert!(requires_vip_keepalive(&cfg_i));
    match &cfg_i {
        FlashHelperConfig::PathAInstall {
            rootfs_rel,
            os_name,
            os_version,
            scratch_dev,
            ..
        } => {
            assert_eq!(rootfs_rel, "boot/rootfs");
            assert_eq!(os_name, "Greenlight");
            assert_eq!(os_version.as_deref(), Some("0.5.0"));
            assert_eq!(scratch_dev.as_deref(), Some("/dev/sda1"));
        }
        other => panic!("unexpected cfg: {other:?}"),
    }

    // Traversal rootfs_rel and non-removable scratch_dev MUST be rejected fail-closed!
    assert!(parse_action_env(&raw_install.replace("boot/rootfs", "../etc")).is_err());
    assert!(parse_action_env(&raw_install.replace("/dev/sda1", "/dev/mmcblk0p2")).is_err());

    let raw_uninstall = "GL_FH_ACTION=path-a-uninstall\nGL_FH_OS_NAME=Greenlight 0.5.0\nGL_FH_SCRATCH_DEV=/dev/sdb1\n";
    let cfg_u = parse_action_env(raw_uninstall).expect("parse path-a-uninstall");
    assert!(requires_vip_keepalive(&cfg_u));
    assert!(matches!(
        cfg_u,
        FlashHelperConfig::PathAUninstall {
            scratch_dev: Some(ref d),
            ..
        } if d == "/dev/sdb1"
    ));

    // P0-3: Verify Stock 3.0.35 ext4 module resolution order (`mbcache -> jbd2 -> ext4`)
    let tmp = TempDir::new("ext4-mods");
    let base = tmp.path().join("lib/modules/3.0.35");
    fs::create_dir_all(base.join("kernel/fs/jbd2")).unwrap();
    fs::create_dir_all(base.join("kernel/fs/ext4")).unwrap();
    fs::write(base.join("kernel/fs/mbcache.ko"), b"ko").unwrap();
    fs::write(base.join("kernel/fs/jbd2/jbd2.ko"), b"ko").unwrap();
    fs::write(base.join("kernel/fs/ext4/ext4.ko"), b"ko").unwrap();
    let mods = resolve_ext4_module_paths(tmp.path(), "3.0.35-mazda");
    assert_eq!(mods.len(), 3);
    assert!(mods[0].ends_with("kernel/fs/mbcache.ko"));
    assert!(mods[1].ends_with("kernel/fs/jbd2/jbd2.ko"));
    assert!(mods[2].ends_with("kernel/fs/ext4/ext4.ko"));

    // Verify 32-bit LE ELF PT_INTERP parser (dynamic vs static ELF)
    let mut elf = vec![0u8; 256];
    elf[0..4].copy_from_slice(b"\x7fELF");
    elf[4] = 1; // ELFCLASS32
    elf[5] = 1; // ELFDATA2LSB
    elf[28..32].copy_from_slice(&52u32.to_le_bytes()); // e_phoff
    elf[42..44].copy_from_slice(&32u16.to_le_bytes()); // e_phentsize
    elf[44..46].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
    // Program header 0: PT_INTERP (3), offset=128, filesz=24
    let interp = b"/lib/ld-linux-armhf.so.3\0";
    elf[52..56].copy_from_slice(&3u32.to_le_bytes());
    elf[56..60].copy_from_slice(&128u32.to_le_bytes());
    elf[68..72].copy_from_slice(&(interp.len() as u32).to_le_bytes());
    elf[128..128 + interp.len()].copy_from_slice(interp);
    assert_eq!(
        parse_elf_pt_interp(&elf).as_deref(),
        Some("/lib/ld-linux-armhf.so.3")
    );
    elf[52..56].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD (static)
    assert_eq!(parse_elf_pt_interp(&elf), None);

    // Verify Stock 3.0.35 modules.dep chain resolution (dependencies before target, traversal rejected)
    fs::create_dir_all(base.join("kernel/drivers/usb/storage")).unwrap();
    fs::create_dir_all(base.join("kernel/drivers/scsi")).unwrap();
    fs::write(base.join("kernel/drivers/scsi/scsi_wait_scan.ko"), b"ko").unwrap();
    fs::write(
        base.join("kernel/drivers/usb/storage/usb-storage.ko"),
        b"ko",
    )
    .unwrap();
    fs::write(
        base.join("modules.dep"),
        "kernel/drivers/usb/storage/usb-storage.ko: kernel/drivers/scsi/scsi_wait_scan.ko\nkernel/drivers/scsi/scsi_wait_scan.ko:\n../escape.ko:\n",
    )
    .unwrap();
    let chain = option_a2_ffx00::pid1_helper::resolve_modules_dep_chain(
        tmp.path(),
        "3.0.35-mazda",
        "usb-storage.ko",
    );
    assert_eq!(chain.len(), 2);
    assert!(chain[0].ends_with("kernel/drivers/scsi/scsi_wait_scan.ko"));
    assert!(chain[1].ends_with("kernel/drivers/usb/storage/usb-storage.ko"));
    assert!(
        option_a2_ffx00::pid1_helper::resolve_modules_dep_chain(
            tmp.path(),
            "3.0.35-mazda",
            "escape.ko",
        )
        .is_empty()
    );

    // P1-5: Verify bounded multi-hop symlink resolution under RO /newroot (direct, absolute,
    // relative, multi-hop, symlink loop rejected, and `..` escape rejected!)
    #[cfg(unix)]
    {
        use option_a2_ffx00::pid1_helper::resolve_under_root;
        use std::os::unix::fs::symlink;

        let rt = TempDir::new("resolve-under-root");
        fs::create_dir_all(rt.path().join("sbin")).unwrap();
        fs::create_dir_all(rt.path().join("lib")).unwrap();
        let real_mkfs = rt.path().join("sbin/mke2fs.e2fsprogs");
        fs::write(&real_mkfs, b"elf").unwrap();
        // Absolute Yocto update-alternatives symlink + multi-hop relative chain
        symlink("/sbin/mke2fs.e2fsprogs", rt.path().join("sbin/mke2fs")).unwrap();
        symlink("mke2fs", rt.path().join("sbin/mkfs.ext4")).unwrap();
        // Direct file
        assert_eq!(
            resolve_under_root(rt.path(), "/sbin/mke2fs.e2fsprogs"),
            Some(real_mkfs.clone())
        );
        // Single absolute symlink resolved inside root (not host /sbin!)
        assert_eq!(
            resolve_under_root(rt.path(), "/sbin/mke2fs"),
            Some(real_mkfs.clone())
        );
        // Multi-hop relative -> absolute symlink
        assert_eq!(
            resolve_under_root(rt.path(), "/sbin/mkfs.ext4"),
            Some(real_mkfs)
        );
        // Symlink loop MUST return None (bounded max 8 hops)
        symlink("/lib/loop_b", rt.path().join("lib/loop_a")).unwrap();
        symlink("/lib/loop_a", rt.path().join("lib/loop_b")).unwrap();
        assert_eq!(resolve_under_root(rt.path(), "/lib/loop_a"), None);
        // `..` traversal escaping above root MUST return None
        symlink("../../etc/passwd", rt.path().join("lib/escape")).unwrap();
        assert_eq!(resolve_under_root(rt.path(), "/lib/escape"), None);
    }

    // Stock 3.0.35 CONFIG_LBDAF=n compatibility: mkfs.ext4 MUST pass `-t ext4 -O ^huge_file`
    // and strictly refuse any target outside `/dev/mmcblk0p3`.
    let ext4_args = option_a2_ffx00::pid1_helper::build_mkfs_ext4_args("/dev/mmcblk0p3")
        .expect("build_mkfs_ext4_args for p3");
    assert_eq!(
        ext4_args,
        vec![
            "-t",
            "ext4",
            "-O",
            "^huge_file",
            "-F",
            "-L",
            "MZD_BOOT",
            "/dev/mmcblk0p3"
        ]
    );
    assert!(option_a2_ffx00::pid1_helper::build_mkfs_ext4_args("/dev/mmcblk0p1").is_err());
    assert!(option_a2_ffx00::pid1_helper::build_mkfs_ext4_args("/dev/mmcblk0p2").is_err());
    assert!(option_a2_ffx00::pid1_helper::build_mkfs_ext4_args("/dev/mmcblk0").is_err());

    // Stock 3.0.35 eMMC 4-module dependency stack (`mmc_core -> sdhci -> sdhci-platform -> mmc_block`)
    fs::create_dir_all(base.join("kernel/drivers/mmc/core")).unwrap();
    fs::create_dir_all(base.join("kernel/drivers/mmc/host")).unwrap();
    fs::create_dir_all(base.join("kernel/drivers/mmc/card")).unwrap();
    fs::write(base.join("kernel/drivers/mmc/core/mmc_core.ko"), b"ko").unwrap();
    fs::write(base.join("kernel/drivers/mmc/host/sdhci.ko"), b"ko").unwrap();
    fs::write(
        base.join("kernel/drivers/mmc/host/sdhci-platform.ko"),
        b"ko",
    )
    .unwrap();
    fs::write(base.join("kernel/drivers/mmc/card/mmc_block.ko"), b"ko").unwrap();
    let mmc_mods =
        option_a2_ffx00::pid1_helper::resolve_mmc_module_paths(tmp.path(), "3.0.35-mazda");
    assert_eq!(mmc_mods.len(), 4);
    assert!(mmc_mods[0].ends_with("kernel/drivers/mmc/core/mmc_core.ko"));
    assert!(mmc_mods[1].ends_with("kernel/drivers/mmc/host/sdhci.ko"));
    assert!(mmc_mods[2].ends_with("kernel/drivers/mmc/host/sdhci-platform.ko"));
    assert!(mmc_mods[3].ends_with("kernel/drivers/mmc/card/mmc_block.ko"));
    assert!(option_a2_ffx00::pid1_helper::needs_mmc_modules(&cfg_i));
    assert!(option_a2_ffx00::pid1_helper::needs_mmc_modules(&cfg_u));

    // Stock 3.0.35 pre-exported named sysfs GPIO aliases with spaces (`Watchdog Disable`,
    // `Watchdog Interrupt`, `LVDS Powerdown`, `DO_HOST1_PWR`, `DO_OTG_PWR`) are single-sourced
    // from `mzd-boot-menu::hw_linux` (zero duplicated resolver in `pid1_helper`)!
    let gpio_root = TempDir::new("sys-gpio-named");
    let wdi_named = gpio_root.path().join("Watchdog Interrupt");
    fs::create_dir_all(&wdi_named).unwrap();
    fs::write(wdi_named.join("value"), "0\n").unwrap();
    let resolved_wdi = option_a2_ffx00::pid1_helper::find_exported_sysfs_gpio_dir(
        gpio_root.path(),
        &option_a2_ffx00::pid1_helper::HW_WDI_ALIASES,
        option_a2_ffx00::pid1_helper::HW_WDI_GPIO,
    );
    assert_eq!(resolved_wdi.as_deref(), Some(wdi_named.as_path()));
    // Unexported gpio148 returns None until exported; primary Stock 3.0.35 alias is
    // "LVDS Powerdown" (with a space), single-sourced from mzd-boot-menu.
    assert_eq!(
        option_a2_ffx00::pid1_helper::LVDS_PWRDWN_ALIAS,
        "LVDS Powerdown"
    );
    assert_eq!(
        option_a2_ffx00::pid1_helper::LVDS_PWRDWN_ALIASES,
        ["LVDS Powerdown", "DO_LVDS_PWRDWN", "gpio148"]
    );
    assert_eq!(
        option_a2_ffx00::pid1_helper::find_exported_sysfs_gpio_dir(
            gpio_root.path(),
            &option_a2_ffx00::pid1_helper::LVDS_PWRDWN_ALIASES,
            option_a2_ffx00::pid1_helper::LVDS_PWRDWN_GPIO,
        ),
        None
    );

    // 37-byte write-only LVDS wake sequence checksum parity (4500 = 0x1194 -> 0x87+0x94+0x11 = 0x2c)
    let bright = option_a2_ffx00::pid1_helper::encode_lvds_brightness_cmd(
        option_a2_ffx00::pid1_helper::LVDS_BRIGHTNESS_WAKE_SAFE,
    );
    assert_eq!(
        bright,
        [
            0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, 0x94, 0x11, 0x2c
        ]
    );
    assert_eq!(
        option_a2_ffx00::pid1_helper::LVDS_SER_HDCP_OFF_CMD.len()
            + option_a2_ffx00::pid1_helper::LVDS_DESER_HDCP_OFF_CMD.len()
            + option_a2_ffx00::pid1_helper::LVDS_DESER_AUTO_RESET_CMD.len()
            + option_a2_ffx00::pid1_helper::LVDS_NORMAL_MODE_CMD.len()
            + bright.len(),
        37
    );

    // Wave 5/6: two-pass MAX9259/MAX9260 HDCP-off wake timing (100 ms GMSL settle + Pass 1 +
    // 150 ms + Pass 2; single-sourced from mzd_boot_menu::hw_linux::LVDS_GMSL_SETTLE_MS).
    assert_eq!(option_a2_ffx00::pid1_helper::LVDS_GMSL_SETTLE_MS, 100);
    assert_eq!(
        option_a2_ffx00::pid1_helper::LVDS_GMSL_SETTLE_MS,
        mzd_boot_menu::hw_linux::LVDS_GMSL_SETTLE_MS
    );
    assert_eq!(option_a2_ffx00::pid1_helper::LVDS_FRAME_GAP_MS, 10);
    assert_eq!(option_a2_ffx00::pid1_helper::LVDS_WAKE_RETRY_DELAY_MS, 150);
    assert_eq!(option_a2_ffx00::pid1_helper::LVDS_PWRDWN_RESET_PULSE_MS, 30);
    assert_eq!(option_a2_ffx00::pid1_helper::LVDS_WAKE_PASSES, 2);

    // Wave 6 cpufreq governor support check (exact token matching)
    assert!(option_a2_ffx00::pid1_helper::cpufreq_governor_supported(
        "interactive conservative ondemand userspace performance\n",
        "performance"
    ));
    assert!(!option_a2_ffx00::pid1_helper::cpufreq_governor_supported(
        "interactive userspace\n",
        "performance"
    ));
    assert!(!option_a2_ffx00::pid1_helper::cpufreq_governor_supported(
        "performance2\n",
        "performance"
    ));
    assert!(!option_a2_ffx00::pid1_helper::cpufreq_governor_supported(
        "",
        "performance"
    ));

    let mut sent_frames: Vec<Vec<u8>> = Vec::new();
    let mut sleeps: Vec<u64> = Vec::new();
    let ok = option_a2_ffx00::pid1_helper::run_lvds_wake_passes(
        option_a2_ffx00::pid1_helper::LVDS_BRIGHTNESS_WAKE_SAFE,
        |f| {
            sent_frames.push(f.to_vec());
            true
        },
        |ms| sleeps.push(ms),
    );
    assert!(ok);
    assert_eq!(sent_frames.len(), 10, "2 passes x 5 frames");
    let total_bytes: usize = sent_frames.iter().map(Vec::len).sum();
    assert_eq!(total_bytes, 74, "2 passes x 37 bytes");
    assert_eq!(sent_frames[0..5], sent_frames[5..10]);
    assert_eq!(
        sent_frames[0],
        option_a2_ffx00::pid1_helper::LVDS_SER_HDCP_OFF_CMD
    );
    assert_eq!(
        sent_frames[1],
        option_a2_ffx00::pid1_helper::LVDS_DESER_HDCP_OFF_CMD
    );
    assert_eq!(sent_frames[4], bright);
    assert_eq!(
        sleeps,
        vec![100, 10, 10, 10, 10, 10, 150, 10, 10, 10, 10, 10]
    );

    // Fail-fast on write error (aborts before Pass 2 150 ms sleep).
    let mut err_sleeps: Vec<u64> = Vec::new();
    let mut writes = 0usize;
    let failed = option_a2_ffx00::pid1_helper::run_lvds_wake_passes(
        option_a2_ffx00::pid1_helper::LVDS_BRIGHTNESS_WAKE_SAFE,
        |_| {
            writes += 1;
            writes < 2
        },
        |ms| err_sleeps.push(ms),
    );
    assert!(!failed);
    assert_eq!(writes, 2);
    assert_eq!(err_sleeps, vec![100, 10]);

    // Wave 5b P0: sync_scratch_media_device succeeds on regular file & fails closed on symlink/missing!
    {
        let sync_dir = TempDir::new("pid1-scratch-sync");
        let scratch_file = sync_dir.path().join("mock-usb-blk.img");
        fs::write(&scratch_file, b"USB-SCRATCH-SYNC-TEST").unwrap();
        assert!(
            option_a2_ffx00::pid1_helper::sync_scratch_media_device(Some(&scratch_file)).is_ok()
        );

        let sym_dev = sync_dir.path().join("mock-usb-symlink");
        std::os::unix::fs::symlink(&scratch_file, &sym_dev).unwrap();
        assert!(
            option_a2_ffx00::pid1_helper::sync_scratch_media_device(Some(&sym_dev)).is_err(),
            "sync_scratch_media_device must reject symlinked device path fail-closed"
        );
        assert!(
            option_a2_ffx00::pid1_helper::sync_scratch_media_device(Some(
                &sync_dir.path().join("does-not-exist-dev")
            ))
            .is_err(),
            "sync_scratch_media_device must fail closed on missing device path"
        );
    }
}

#[test]
fn cli_path_a_swap_and_pid1_env_support_fat32_rootfs_tar_with_sha256() {
    use mzd_boot_layout::boot_state::{
        BOOT_STATE_REL_PATH, BootState, SlotId, SlotMetadata, save_boot_state_atomic,
    };
    use option_a2_ffx00::pid1_helper::{FlashHelperConfig, parse_action_env};
    use option_a2_ffx00::tar_stream::{TarTreePolicy, archive_dir_to_tar_with_policy};

    let tmp = TempDir::new("cli-patha-rftar");
    let p3_dir = tmp.path().join("p3");
    let src_dir = tmp.path().join("os-src");
    fs::create_dir_all(src_dir.join("bin")).unwrap();
    fs::write(src_dir.join("init"), b"#!/bin/sh\necho ok\n").unwrap();
    fs::write(src_dir.join("bin/app"), b"BIN").unwrap();
    let tar_path = tmp.path().join("rootfs.tar");
    let rep =
        archive_dir_to_tar_with_policy(&src_dir, &tar_path, TarTreePolicy::OsRootfs, |_, _| {})
            .expect("archive rootfs.tar");

    let mut init_slot = SlotMetadata::empty(SlotId::A);
    init_slot.present = true;
    init_slot.os_name = "InitialOS".to_string();
    init_slot.rootfs_sha256 = Some("a".repeat(64));
    let mut bs = BootState::new_empty();
    bs.commit_slot_install(SlotId::A, init_slot, Some("b".repeat(64)))
        .unwrap();
    save_boot_state_atomic(&p3_dir.join(BOOT_STATE_REL_PATH), &bs).unwrap();

    // 1. CLI `path-a-swap --rootfs-tar` + matching `--rootfs-tar-sha256` succeeds!
    let bin = env!("CARGO_BIN_EXE_option-a2-ffx00");
    let out = Command::new(bin)
        .args([
            "path-a-swap",
            "--p3-dir",
            p3_dir.to_str().unwrap(),
            "--rootfs-tar",
            tar_path.to_str().unwrap(),
            "--rootfs-tar-sha256",
            &rep.tar_sha256.to_string(),
            "--os-name",
            "Fat32SwapOS",
            "--os-version",
            "2.0.0",
        ])
        .output()
        .expect("run path-a-swap --rootfs-tar");
    assert!(
        out.status.success(),
        "path-a-swap --rootfs-tar failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("PATH_A_SWAP_OK: prev_slot=a target_slot=b"));
    assert!(p3_dir.join("mzd-boot/slots/b/rootfs/init").is_file());

    // 2. CLI mutually exclusive `--rootfs-dir` + `--rootfs-tar` MUST fail closed!
    let bad_both = Command::new(bin)
        .args([
            "path-a-swap",
            "--p3-dir",
            p3_dir.to_str().unwrap(),
            "--rootfs-dir",
            src_dir.to_str().unwrap(),
            "--rootfs-tar",
            tar_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad_both.status.success());

    // 3. PID-1 action.env parses `GL_FH_OS_ID` + `GL_FH_ROOTFS_REL=rootfs.tar` + `GL_FH_ROOTFS_SHA256=...`
    let env_txt = format!(
        "GL_FH_ACTION=path-a-install\n\
         GL_FH_KERNEL_PATH=/gl-fh/kernel.dtb\n\
         GL_FH_KERNEL_SHA256={}\n\
         GL_FH_INITRAMFS_PATH=/gl-fh/initramfs.bin\n\
         GL_FH_INITRAMFS_SHA256={}\n\
         GL_FH_CMDLINE=mzd.direct_ibc=1\n\
         GL_FH_OS_ID=greenlight\n\
         GL_FH_ROOTFS_REL=rootfs.tar\n\
         GL_FH_ROOTFS_SHA256={}\n",
        "1".repeat(64),
        "2".repeat(64),
        rep.tar_sha256
    );
    let parsed = parse_action_env(&env_txt).expect("parse rootfs.tar action.env");
    assert!(matches!(
        parsed,
        FlashHelperConfig::PathAInstall {
            ref os_id,
            ref rootfs_rel,
            expected_rootfs_sha256: Some(d),
            ..
        } if os_id.as_deref() == Some("greenlight") && rootfs_rel == "rootfs.tar" && d == rep.tar_sha256
    ));
    // Invalid GL_FH_OS_ID MUST fail closed!
    assert!(
        parse_action_env(&env_txt.replace("GL_FH_OS_ID=greenlight", "GL_FH_OS_ID=Bad ID")).is_err()
    );

    // 4. VipLinkMini tracks edge-deduped Commander OK (`0x009e` and `0x00ab`) for Complete/Error confirm!
    {
        use option_a2_ffx00::pid1_helper::{VipLinkMini, encode_vip_frame};
        let mut link = VipLinkMini::new();
        assert_eq!(link.ok_presses, 0);
        // Press 0x009e twice without release -> counted ONCE
        link.on_rx_frame(&encode_vip_frame(0x009e, &[1]), false);
        link.on_rx_frame(&encode_vip_frame(0x009e, &[1]), false);
        assert_eq!(link.ok_presses, 1);
        // Release via 0x008a -> next press via 0x00ab increments to 2
        link.on_rx_frame(&encode_vip_frame(0x008a, &[]), false);
        link.on_rx_frame(&encode_vip_frame(0x00ab, &[1]), false);
        assert_eq!(link.ok_presses, 2);
        // Release via payload[0]=0 -> next press increments to 3
        link.on_rx_frame(&encode_vip_frame(0x00ab, &[0]), false);
        link.on_rx_frame(&encode_vip_frame(0x00ab, &[1]), false);
        assert_eq!(link.ok_presses, 3);
    }
}

#[test]
fn relfs_fastpath_uses_4k_blocks_trans_5020_and_forbids_ignoresync_or_trans_zero() {
    use mzd_boot_layout::{
        RELFS_BULK_RESTORE_MOUNT_OPTS, RELFS_LOGICAL_BLOCK_SIZE, build_mkfs_relfs_args,
        validate_relfs_mount_opts,
    };

    assert_eq!(RELFS_LOGICAL_BLOCK_SIZE, 4096);
    assert_eq!(
        build_mkfs_relfs_args("/dev/mmcblk0p1").unwrap(),
        vec!["/dev/mmcblk0p1", "-B:4096", "-V:3", "-NoConfirm"]
    );
    assert_eq!(RELFS_BULK_RESTORE_MOUNT_OPTS, "trans=5020");
    assert!(validate_relfs_mount_opts(RELFS_BULK_RESTORE_MOUNT_OPTS).is_ok());
    assert!(validate_relfs_mount_opts("ignoresync").is_err());
    assert!(validate_relfs_mount_opts("noatime,ignoresync").is_err());
    assert!(validate_relfs_mount_opts("trans=0").is_err());
    assert!(validate_relfs_mount_opts("noatime,trans=0").is_err());

    // Source-level negative guard: PID-1 helper and CLI must never pass `ignoresync` or `trans=0`.
    let pid1_src = include_str!("../src/pid1_helper.rs");
    let main_src = include_str!("../src/main.rs");
    for (name, src) in [("pid1_helper.rs", pid1_src), ("main.rs", main_src)] {
        assert!(
            !src.to_ascii_lowercase().contains("ignoresync"),
            "{name} must never reference forbidden relfs `ignoresync` option"
        );
        assert!(
            !src.to_ascii_lowercase().contains("trans=0"),
            "{name} must never reference forbidden relfs `trans=0` option"
        );
        assert!(
            src.contains("RELFS_BULK_RESTORE_MOUNT_OPTS")
                && src.contains("validate_relfs_mount_opts"),
            "{name} must mount RelFS bulk restore via validated RELFS_BULK_RESTORE_MOUNT_OPTS"
        );
    }
}

#[test]
fn mkfs_ext4_p4_uses_4m_journal_p3_keeps_small_default_and_forbids_p1_p2() {
    use option_a2_ffx00::pid1_helper::build_mkfs_ext4_args;

    let p4 = build_mkfs_ext4_args("/dev/mmcblk0p4").expect("p4 mkfs.ext4 args");
    assert!(p4.contains(&"-J".to_string()), "p4 must pass -J: {p4:?}");
    assert!(
        p4.contains(&"size=4".to_string()),
        "p4 must cap ext4 journal to 4 MiB for <100 ms post-powercut replay: {p4:?}"
    );
    assert!(p4.contains(&"MZD_OS".to_string()));
    assert_eq!(p4.last().map(String::as_str), Some("/dev/mmcblk0p4"));

    let p3 = build_mkfs_ext4_args("/dev/mmcblk0p3").expect("p3 mkfs.ext4 args");
    assert!(
        !p3.contains(&"-J".to_string()),
        "16 MiB p3 must not override default small journal: {p3:?}"
    );
    assert!(p3.contains(&"MZD_BOOT".to_string()));
    assert_eq!(p3.last().map(String::as_str), Some("/dev/mmcblk0p3"));

    for bad in [
        "/dev/mmcblk0",
        "/dev/mmcblk0p1",
        "/dev/mmcblk0p2",
        "/dev/sda1",
    ] {
        assert!(
            build_mkfs_ext4_args(bad).is_err(),
            "must refuse mkfs.ext4 on {bad}"
        );
    }
}
