// SPDX-License-Identifier: GPL-3.0-or-later
//! Exhaustive offline tests for `option-a2-ffx00` against full 22.9 MiB (44,744-sector)
//! synthetic `/dev/ffx00` images (ZERO flash writes!).

use option_a2_ffx00::sha256::Sha256;
use option_a2_ffx00::{
    FFX_ERASED_FILL_BYTE, FFX00_TOTAL_BYTES, FFX00_TOTAL_SECTORS, LINUX7_CMDLINE_SECTOR,
    LINUX7_KERNEL_START_SECTOR, LINUX7_MAX_END_SECTOR_EXCL, LINUX7_MAX_KERNEL_SECTORS,
    OptionA2Error, RevertOptions, SECTOR_SIZE, STOCK_PROTECTED_FIRST_SECTOR,
    STOCK_PROTECTED_LAST_SECTOR_INCL, Stage1InstallOptions, TOOB_ENTRIES_OFFSET, TOOB_ENTRY_SIZE,
    TOOB_MAGIC, TOOB_TYPE_CMDLINE, TOOB_TYPE_INITRD, TOOB_TYPE_KERNEL, WriteSafetyAuth,
    build_cmdline_sector, build_option_a2_toob_sector, inspect_installed_stage1_mzd1,
    inspect_target, install_stage1_toob, parse_toob_sector, revert_to_factory,
    simulate_ibc_ffx_read_ok, validate_target_path,
};
use std::fs;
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

    // Empty cmdline must fail closed (prevents IBC strlen(NULL) trap)!
    assert!(matches!(
        build_cmdline_sector(""),
        Err(OptionA2Error::InvalidInput(_))
    ));

    // Verify helper self-check for 2-entry Stage 1 TOOB builder
    let built = build_option_a2_toob_sector(76 * 1024, 152, 24).unwrap();
    assert_eq!(parse_toob_sector(&built).unwrap().entries.len(), 2);
}

#[test]
fn stock_linux_3_0_35_128kib_stack_safety() {
    // Stock Mazda Linux 3.0.35 defaults to `ulimit -s 128` (128 KiB RLIMIT_STACK).
    // Verify inspect, Stage 1 install, MZD1 inspect, and revert (including 0xfe refill) all
    // complete cleanly inside a 128 KiB thread stack (and under real `ulimit -s 128` CLI on Linux).
    let dir = TempDir::new("stock-128kib-stack");
    let target_path = dir.path().join("mock-ffx00.bin");
    let factory_s0_path = dir.path().join("ffx00-sector0.bin");
    let stage1_path = dir.path().join("mzd-stage1.bin");

    let (factory_img, factory_s0) = make_synthetic_factory_ffx00();
    let factory_full_sha = Sha256::hash_bytes(&factory_img);
    let stock_start = (STOCK_PROTECTED_FIRST_SECTOR as usize) * SECTOR_SIZE;
    let stock_end = ((STOCK_PROTECTED_LAST_SECTOR_INCL + 1) as usize) * SECTOR_SIZE;
    let factory_stock_sha = Sha256::hash_bytes(&factory_img[stock_start..stock_end]);

    fs::write(&target_path, &factory_img).unwrap();
    fs::write(&factory_s0_path, factory_s0).unwrap();
    let stage1_img =
        mzd_boot_layout::mzd1::build_synthetic_mzd1_image(1, 0, 0, 1, &vec![0x5au8; 76 * 1024]);
    let stage1_sha = Sha256::hash_bytes(&stage1_img);
    fs::write(&stage1_path, &stage1_img).unwrap();

    let t = target_path.clone();
    let s1 = stage1_path.clone();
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
            let inst = install_stage1_toob(
                &t,
                &s1,
                &factory_s0,
                &Stage1InstallOptions {
                    expected_stock_sha256: Some(factory_stock_sha),
                    expected_stage1_sha256: Some(stage1_sha),
                    dry_run: false,
                    auth,
                    ..Stage1InstallOptions::default()
                },
            )
            .expect("install Stage 1 under 128 KiB stack");
            assert!(inst.sector0_flipped);

            let ver = inspect_installed_stage1_mzd1(&t)
                .expect("inspect installed MZD1 under 128 KiB stack")
                .expect("installed MZD1 present");
            assert_eq!(ver.sha256, stage1_sha);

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
        let s_s1 = stage1_path.to_str().unwrap();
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
                "install-stage1",
                "--target",
                s_t,
                "--stage1-bin",
                s_s1,
                "--factory-sector0",
                s_f,
                "--expected-stock-sha256",
                &s_stk,
                "--allow-regular-file",
            ])
            .contains("STAGE1_INSTALL_OK:")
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
fn phase2b_pid1_flash_helper_uninstall_and_backup_stock_round_trip() {
    use option_a2_ffx00::pid1_helper::{FlashHelperConfig, parse_action_env, should_auto_run_pid1};

    assert!(!should_auto_run_pid1(Some("option-a2-ffx00")));
    assert!(!should_auto_run_pid1(None));

    // Parser fail-closed checks (retired Split-TOOB `update` & 3-part `path-a-install` MUST fail closed!)
    assert!(parse_action_env("GL_FH_ACTION=bogus\n").is_err());
    assert!(parse_action_env("GL_FH_ACTION=uninstall\nUNKNOWN_KEY=1\n").is_err());
    assert!(parse_action_env("GL_FH_ACTION=update\n").is_err());
    assert!(parse_action_env("GL_FH_ACTION=path-a-install\n").is_err());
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
    let s1_path = dir.path().join("mzd-stage1.bin");
    let env_uninstall = dir.path().join("action-uninstall.env");

    let (factory_img, factory_s0) = make_synthetic_factory_ffx00();
    let factory_full_sha = Sha256::hash_bytes(&factory_img);
    let stock_start = (STOCK_PROTECTED_FIRST_SECTOR as usize) * SECTOR_SIZE;
    let stock_end = ((STOCK_PROTECTED_LAST_SECTOR_INCL + 1) as usize) * SECTOR_SIZE;
    let factory_stock_sha = Sha256::hash_bytes(&factory_img[stock_start..stock_end]);

    fs::write(&ffx, &factory_img).unwrap();
    fs::write(&factory_s0_path, factory_s0).unwrap();

    let s1 =
        mzd_boot_layout::mzd1::build_synthetic_mzd1_image(1, 0, 0, 1, &vec![0xaau8; 76 * 1024]);
    fs::write(&s1_path, &s1).unwrap();

    // Seed initial Stage 1 install via install_stage1_toob
    let auth = WriteSafetyAuth {
        allow_regular_file: true,
        ..WriteSafetyAuth::default()
    };
    install_stage1_toob(
        &ffx,
        &s1_path,
        &factory_s0,
        &Stage1InstallOptions {
            expected_stock_sha256: Some(factory_stock_sha),
            dry_run: false,
            auth,
            ..Stage1InstallOptions::default()
        },
    )
    .expect("seed Stage 1 MZD1");

    // 1. Execute Uninstall via `flash-helper-exec` CLI -> byte-identical 22.9 MiB factory image!
    let bin = env!("CARGO_BIN_EXE_option-a2-ffx00");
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

    // 2. [P1-2] Verify `backup-stock --out <SYMLINK>` fails closed and does NOT clobber target!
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
    assert!(requires_vip_keepalive(&FlashHelperConfig::Stage2Menu {
        initial_screen: option_a2_ffx00::stage2_menu::Stage2InitialScreen::Menu,
        factory_sector0_path: None,
        boot1_path: None,
        expected_stock_sha256: None,
        carrier_bin_path: None,
        kexec_module_path: None,
        bench_stdin: false,
        cancel_exits_to_stock: false,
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
    use option_a2_ffx00::preflight::{
        Boot1CanvasState, DEFAULT_GREENLIGHT_BOOT1_MAGICS, verify_boot1_clean_canvas,
    };
    use option_a2_ffx00::{extract_stock_toob_image, revert_to_factory_from_bytes};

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

    // 2. Full 0-byte-diff round-trip for BOTH 0x00 (MMC04G) and 0xFF blank factory boot1 fills:
    //    Pristine factory -> Install Stage 1 v1 -> Simulate MZB1 + corrupt Slot A ->
    //    Upgrade Stage 1 v2 (MZF1 preserved untouched & Slot A self-healed!) ->
    //    Zero-USB Uninstall (--restore-erased-fill --scrub-boot1) -> 0 bytes differ on BOTH chips!
    for fill_byte in [0x00u8, 0xffu8] {
        let dir = TempDir::new(&format!("mzf1-roundtrip-{fill_byte:02x}"));
        let ffx_path = dir.path().join("mock-ffx00.bin");
        let boot1_path = dir.path().join("mock-boot1.bin");
        let factory_s0_path = dir.path().join("factory-sector0.bin");
        let stock_fallback_path = dir.path().join("ffx00-stock.bin");
        let s1_a_path = dir.path().join("stage1-v1.bin");
        let s1_b_path = dir.path().join("stage1-v2.bin");

        let (factory_img, factory_s0) = make_synthetic_factory_ffx00();
        let factory_ffx_sha = Sha256::hash_bytes(&factory_img);
        let factory_stock_sha = Sha256::hash_bytes(&factory_img[512..(7789 * 512)]);
        fs::write(&ffx_path, &factory_img).unwrap();
        fs::write(&factory_s0_path, factory_s0).unwrap();
        let (stock_bytes, _) = extract_stock_toob_image(&ffx_path, &factory_s0_path).unwrap();
        fs::write(&stock_fallback_path, &stock_bytes).unwrap();

        let boot1_init = vec![fill_byte; 1024 * 1024]; // 1 MiB mock mmcblk0boot1
        let factory_boot1_sha = Sha256::hash_bytes(&boot1_init);
        fs::write(&boot1_path, &boot1_init).unwrap();

        let s1_a =
            mzd_boot_layout::mzd1::build_synthetic_mzd1_image(1, 0, 0, 1, &vec![0x11u8; 76 * 1024]);
        let s1_b =
            mzd_boot_layout::mzd1::build_synthetic_mzd1_image(1, 0, 1, 1, &vec![0x22u8; 76 * 1024]);
        fs::write(&s1_a_path, &s1_a).unwrap();
        fs::write(&s1_b_path, &s1_b).unwrap();

        let auth = WriteSafetyAuth {
            allow_regular_file: true,
            ..WriteSafetyAuth::default()
        };

        // 2a. Fresh install Stage 1 v1 -> writes mirrored A/B MZF1 anchor with exact fill_byte!
        let rep_a = install_stage1_toob(
            &ffx_path,
            &s1_a_path,
            &factory_s0,
            &Stage1InstallOptions {
                expected_stock_sha256: Some(factory_stock_sha),
                boot1_path: Some(boot1_path.clone()),
                dry_run: false,
                auth,
                ..Stage1InstallOptions::default()
            },
        )
        .expect("fresh Stage 1 install with MZF1");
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

        // 2b. Write MZB1 at sectors 1/5 (0x200 / 0xA00) and corrupt MZF1 Slot A to prove
        //     ZERO overlap with MZF1 (0x400 / 0xC00) and Stage 1 upgrade self-heals Slot A!
        mzd_boot_layout::mzb1_io::write_mzb1_atomic_to_boot1(
            &boot1_path,
            &mzd_boot_layout::mzb1::Mzb1ControlBlock::default(),
            true,
        )
        .unwrap();
        {
            let mut raw = fs::read(&boot1_path).unwrap();
            raw[MZF1_SLOT_A_OFFSET as usize + 100] ^= 0x55;
            fs::write(&boot1_path, raw).unwrap();
        }
        let torn = read_mzf1_anchor(&boot1_path).unwrap().unwrap();
        assert!(!torn.slot_a_valid && torn.slot_b_valid);

        // 2c. Upgrade Stage 1 v1 -> v2: preserves MZF1 untouched & heals torn Slot A!
        let rep_b = install_stage1_toob(
            &ffx_path,
            &s1_b_path,
            &factory_s0,
            &Stage1InstallOptions {
                expected_stock_sha256: Some(factory_stock_sha),
                boot1_path: Some(boot1_path.clone()),
                allow_upgrade_from_option_a2: true,
                dry_run: false,
                auth,
                ..Stage1InstallOptions::default()
            },
        )
        .expect("Stage 1 v1 -> v2 upgrade");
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

        // 2d. Resolve factory Sector 0 purely from MZF1 (Zero-USB!) and execute full 0-byte-diff revert!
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

        // 2e. Even if boot1 is completely wiped (all zeros), fallback to stock TOOB STILL resolves factory Sector 0!
        let wiped_b1 = dir.path().join("wiped-boot1.bin");
        fs::write(&wiped_b1, vec![0u8; 512 * 1024]).unwrap();
        let fb = resolve_factory_sector0_with_fallback(Some(&wiped_b1), Some(&stock_fallback_path))
            .expect("fallback to stock TOOB when boot1 wiped");
        assert_eq!(fb.source, FactorySector0Source::StockToobFallback);
        assert_eq!(fb.factory_sector0, factory_s0);

        // 2f. MZF1 codec rejects bit flips & disagreed A/B slots fail-closed!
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
fn pid1_path_a_action_env_ext4_modules_and_elf_interp_parser() {
    use option_a2_ffx00::pid1_helper::{
        FlashHelperConfig, parse_action_env, parse_elf_pt_interp, requires_vip_keepalive,
        resolve_ext4_module_paths,
    };

    // Retired legacy `path-a-install` and `update` actions MUST fail closed!
    assert!(parse_action_env("GL_FH_ACTION=path-a-install\n").is_err());
    assert!(parse_action_env("GL_FH_ACTION=update\n").is_err());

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
    // Non-removable scratch_dev MUST be rejected fail-closed!
    assert!(parse_action_env(&raw_uninstall.replace("/dev/sdb1", "/dev/mmcblk0p2")).is_err());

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

    // Wave 15B cpufreq helper: `performance` preferred; Stock 3.0.35 `userspace` sets max kHz!
    {
        let dir_perf = TempDir::new("cpufreq-perf");
        fs::write(
            dir_perf.path().join("scaling_available_governors"),
            "ondemand userspace performance\n",
        )
        .unwrap();
        let st = option_a2_ffx00::pid1_helper::configure_cpufreq_at(dir_perf.path());
        assert_eq!(st, "performance");
        assert_eq!(
            fs::read_to_string(dir_perf.path().join("scaling_governor")).unwrap(),
            "performance\n"
        );

        let dir_user = TempDir::new("cpufreq-stock-userspace");
        fs::write(
            dir_user.path().join("scaling_available_governors"),
            "userspace\n",
        )
        .unwrap();
        fs::write(dir_user.path().join("scaling_governor"), "userspace\n").unwrap();
        fs::write(dir_user.path().join("scaling_max_freq"), "996000\n").unwrap();
        let st = option_a2_ffx00::pid1_helper::configure_cpufreq_at(dir_user.path());
        assert_eq!(st, "userspace (setspeed=996000 kHz)");
        assert_eq!(
            fs::read_to_string(dir_user.path().join("scaling_setspeed")).unwrap(),
            "996000\n"
        );

        // Fallback to `cpuinfo_max_freq` when `scaling_max_freq` is absent, and select `userspace`
        // governor when currently on another governor.
        let dir_fb = TempDir::new("cpufreq-userspace-cpuinfo-fb");
        fs::write(
            dir_fb.path().join("scaling_available_governors"),
            "interactive userspace\n",
        )
        .unwrap();
        fs::write(dir_fb.path().join("scaling_governor"), "interactive\n").unwrap();
        fs::write(dir_fb.path().join("cpuinfo_max_freq"), "792000\n").unwrap();
        let st = option_a2_ffx00::pid1_helper::configure_cpufreq_at(dir_fb.path());
        assert_eq!(st, "userspace (setspeed=792000 kHz)");
        assert_eq!(
            fs::read_to_string(dir_fb.path().join("scaling_governor")).unwrap(),
            "userspace\n"
        );
        assert_eq!(
            fs::read_to_string(dir_fb.path().join("scaling_setspeed")).unwrap(),
            "792000\n"
        );

        // Neither `performance` nor `userspace` supported -> loud diagnostic without overwriting.
        let dir_none = TempDir::new("cpufreq-unsupported");
        fs::write(
            dir_none.path().join("scaling_available_governors"),
            "conservative\n",
        )
        .unwrap();
        let st = option_a2_ffx00::pid1_helper::configure_cpufreq_at(dir_none.path());
        assert_eq!(st, "none (unsupported; available=conservative)");
    }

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
fn pid1_vip_link_mini_edge_dedupes_commander_ok() {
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
