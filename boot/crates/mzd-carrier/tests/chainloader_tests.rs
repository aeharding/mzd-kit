// SPDX-License-Identifier: GPL-3.0-or-later
//! Exhaustive unit & end-to-end integration tests for `mzd-carrier` v1.
//!
//! Covers:
//! - FIPS 180-4 / RFC 6234 SHA-256 test vectors & arbitrary chunk-boundary streaming
//! - Schema v1 TOML parsing, strict validation, path traversal & unknown-key rejection
//! - Streaming integrity verification (bad hash on each payload, missing file, symlink escape, directory)
//! - Anti-bootloop state machine (decrement-before-kexec ordering, exhaustion -> stock, corrupt state -> fail-closed, settle reset, manifest update reset)
//! - Safety interlocks (FMVSS 111 defer_on_reverse, Reverse probe error fail-closed, hold-back escape hatch, storage quiesce error, kexec error, zero-TOCTOU kexec bytes)
//! - End-to-end `pack` + `verify` + `dry-run` + `boot` + `settle` + CLI binary execution

use mzd_carrier::manifest::{
    BootManifest, DEFAULT_MANIFEST_FILENAME, EscapeHatch, KexecMode, MAX_UNSETTLED_BOOTS_LIMIT,
    ManifestError, PayloadKind, SafeRelPath, SafetyPolicy,
};
use mzd_carrier::pack::{PackOptions, discover_artifacts, pack_boot_dir};
use mzd_carrier::platform::{
    MockPlatform, MountState, PlatformError, PlatformEvent, parse_gpio_value,
    parse_proc_mounts_state,
};
use mzd_carrier::sha256::{Digest, Sha256};
use mzd_carrier::stager::{GLK2_MAGIC, MAX_STAGED_JUMP_MODULE_BYTES, ZIMAGE_MAGIC, align_up_32};
use mzd_carrier::state::{
    BootState, BootStatus, StateError, load_state, plan_next_attempt, save_state_atomic,
    settle_boot, state_file_path,
};
use mzd_carrier::verify::{
    ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET, ELF_MAGIC, FDT_MAGIC, MAX_DTB_BYTES,
    UIMAGE_MAGIC_BE, VerifyError, verify_all_streaming,
};
use mzd_carrier::{BootOutcome, DryRunOutcome, FallthroughReason, dry_run, execute_boot};
use std::collections::VecDeque;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("mzd-carrier-test-{prefix}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn synthetic_kexec_bytes(tag: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&ELF_MAGIC);
    v.extend_from_slice(&[1, 1, 1, 0]); // ELF32 LE v1 SYSV
    v.extend_from_slice(&tag.repeat(256));
    v
}

fn synthetic_zimage_bytes(tag: &[u8]) -> Vec<u8> {
    let mut v = vec![0x00; ARM_ZIMAGE_MAGIC_OFFSET];
    v.extend_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    v.extend_from_slice(&tag.repeat(512));
    v
}

fn synthetic_dtb_bytes(_tag: &[u8]) -> Vec<u8> {
    build_synthetic_fdt_v17(false, false, false)
}

fn synthetic_initramfs_bytes(tag: &[u8]) -> Vec<u8> {
    let mut v = vec![0x1f, 0x8b, 0x08, 0x00];
    v.extend_from_slice(&tag.repeat(384));
    v
}

struct Fixture {
    dir: TempDir,
    manifest_path: PathBuf,
    kexec_bytes: Vec<u8>,
}

impl Fixture {
    fn create(prefix: &str, safety: SafetyPolicy) -> Self {
        let dir = TempDir::new(prefix);
        let src = TempDir::new(&format!("{prefix}-src"));

        // Synthetic payloads large enough to span multiple SHA-256 blocks with valid binary headers
        let kexec_bytes = synthetic_kexec_bytes(b"OC-KEXEC-TRAMPOLINE-PAYLOAD");
        let kernel_bytes = synthetic_zimage_bytes(b"ARM-ZIMAGE-7.3.7-GREENLIGHT");
        let dtb_bytes = synthetic_dtb_bytes(b"IMX6Q-MAZDA-CMU-DTB");
        let initramfs_bytes = synthetic_initramfs_bytes(b"INITRAMFS-CPIO-GZ");

        let kexec_src = src.path().join("oc_kexec_greenlight-hw11.ko");
        let kernel_src = src.path().join("zImage-7.3.7-greenlight");
        let dtb_src = src.path().join("imx6q-mazda-cmu.dtb");
        let initramfs_src = src.path().join("initramfs-hw11.cpio.gz");

        fs::write(&kexec_src, &kexec_bytes).unwrap();
        fs::write(&kernel_src, &kernel_bytes).unwrap();
        fs::write(&dtb_src, &dtb_bytes).unwrap();
        fs::write(&initramfs_src, &initramfs_bytes).unwrap();

        let packed = pack_boot_dir(&PackOptions {
            out_dir: dir.path().to_path_buf(),
            name: "Greenlight OS 0.1.0".to_string(),
            board: "mazda-gen1-imx6q".to_string(),
            cmdline: Some("console=ttymxc1,115200 quiet loglevel=4 root=/dev/sda2 ro".to_string()),
            kexec_mode: None,
            safety,
            kexec_module_src: kexec_src,
            kernel_src,
            dtb_src,
            initramfs_src,
            boot_subdir: "boot".to_string(),
            in_place: false,
        })
        .expect("pack valid fixture");

        // Remove initial settled state when testing fresh boot behavior unless caller wants it
        let _ = fs::remove_file(state_file_path(dir.path()));

        Self {
            dir,
            manifest_path: packed.manifest_path,
            kexec_bytes,
        }
    }

    fn boot_dir(&self) -> &Path {
        self.dir.path()
    }
}

// ── 1. SHA-256 FIPS 180-4 / RFC 6234 & Streaming Tests ───────────────────────

#[test]
fn sha256_nist_fips_180_4_vectors() {
    assert_eq!(
        Sha256::hash_bytes(b"").to_hex(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        Sha256::hash_bytes(b"abc").to_hex(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        Sha256::hash_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq").to_hex(),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    assert_eq!(
        Sha256::hash_bytes(
            b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
        )
        .to_hex(),
        "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
    );
    // 1,000,000 repetitions of 'a' (NIST vector)
    let mut h = Sha256::new();
    let chunk = [b'a'; 1000];
    for _ in 0..1000 {
        h.update(&chunk);
    }
    assert_eq!(
        h.finalize().to_hex(),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
}

#[test]
fn sha256_streaming_matches_across_arbitrary_chunk_boundaries() {
    // Exercise 55/56/63/64/65-byte block padding edges plus multi-buffer 150 KiB stream.
    let data: Vec<u8> = (0..150_000u32)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 3)) & 0xff) as u8)
        .collect();
    let expected = Sha256::hash_bytes(&data);

    for chunk_size in [1usize, 7, 55, 56, 63, 64, 65, 127, 4096] {
        let mut h = Sha256::new();
        for c in data.chunks(chunk_size) {
            h.update(c);
        }
        assert_eq!(
            h.finalize(),
            expected,
            "mismatch at chunk_size={chunk_size}"
        );
    }

    let mut cur = Cursor::new(&data);
    let (stream_digest, len) = Sha256::hash_reader(&mut cur).unwrap();
    assert_eq!(len, data.len() as u64);
    assert_eq!(stream_digest, expected);
}

#[test]
fn digest_hex_validation() {
    let upper = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD";
    let d = Digest::from_hex(upper).unwrap();
    assert_eq!(d.to_hex(), upper.to_ascii_lowercase());
    assert!(d.ct_eq(&Sha256::hash_bytes(b"abc")));
    assert!(!d.ct_eq(&Sha256::hash_bytes(b"abd")));

    assert!(Digest::from_hex("short").is_err());
    assert!(Digest::from_hex(&"g".repeat(64)).is_err());
    assert!(Digest::from_hex(&format!(" {} ", "a".repeat(62))).is_err());
}

// ── 2. cmu-boot.toml Schema v1 Parser & Strict Validator Tests ───────────────

#[test]
fn manifest_parses_boot_spec_example_and_round_trips() {
    let h1 = "1".repeat(64);
    let h2 = "2".repeat(64);
    let h3 = "3".repeat(64);
    let h4 = "4".repeat(64);
    let doc = format!(
        "\
schema = 1 # schema v1
name = \"Greenlight OS 0.1.0\"
board = 'mazda-gen1-imx6q'

# Files relative to the boot partition root
kexec_module = \"boot/oc_kexec.ko\"
kernel = \"boot/zImage-7.3.7-greenlight\"
dtb = \"boot/imx6q-mazda-cmu.dtb\"
initramfs = \"boot/initramfs.cpio.gz\"

cmdline = \"console=ttymxc1,115200 quiet loglevel=4 root=/dev/sda2 ro # not a comment\"

[sha256]
kexec_module = \"{h1}\"
kernel = \"{h2}\"
dtb = \"{h3}\"
initramfs = \"{h4}\"

[safety]
max_unsettled_boots = 2
defer_on_reverse = true
escape_hatch = \"hold-back\"
"
    );

    // Also test CRLF line endings + UTF-8 BOM (Windows-edited FAT32 SD card!)
    let crlf_bom = format!("\u{feff}{}", doc.replace('\n', "\r\n"));
    let parsed = BootManifest::parse(&crlf_bom).expect("parse spec example");
    assert_eq!(parsed.schema, 1);
    assert_eq!(parsed.name, "Greenlight OS 0.1.0");
    assert_eq!(parsed.board, "mazda-gen1-imx6q");
    assert_eq!(
        parsed.cmdline.as_deref(),
        Some("console=ttymxc1,115200 quiet loglevel=4 root=/dev/sda2 ro # not a comment")
    );
    assert_eq!(parsed.safety.max_unsettled_boots, 2);
    assert!(parsed.safety.defer_on_reverse);
    assert_eq!(parsed.safety.escape_hatch, EscapeHatch::HoldBack);

    let serialized = parsed.to_toml_string();
    let reparsed = BootManifest::parse(&serialized).expect("round-trip parse");
    assert_eq!(parsed, reparsed);
}

#[test]
fn manifest_rejects_path_traversal_and_absolute_paths() {
    let bad_paths = [
        "",
        "/boot/zImage",
        "/etc/passwd",
        "../evil.ko",
        "boot/../evil.ko",
        "boot/../../etc/passwd",
        "./boot/zImage",
        "boot/./zImage",
        "boot//zImage",
        "boot/zImage/",
        "boot\\zImage",
        "C:boot/zImage",
        "boot/z\0Image",
    ];
    for p in bad_paths {
        assert!(
            matches!(
                SafeRelPath::parse(p),
                Err(ManifestError::InvalidPath { .. })
            ),
            "expected InvalidPath for {p:?}"
        );
    }

    assert!(SafeRelPath::parse("oc_kexec.ko").is_ok());
    assert!(SafeRelPath::parse("boot/zImage-7.3.7-greenlight").is_ok());
    assert!(SafeRelPath::parse("a/b/c/initramfs.cpio.gz").is_ok());
}

#[test]
fn manifest_rejects_bad_schema_missing_sha256_unknown_keys_and_invalid_safety() {
    let h = "a".repeat(64);
    let base = format!(
        "\
schema = 1
name = \"Greenlight\"
board = \"mazda-gen1-imx6q\"
kexec_module = \"boot/oc_kexec.ko\"
kernel = \"boot/zImage\"
dtb = \"boot/cmu.dtb\"
initramfs = \"boot/initramfs.cpio.gz\"
[sha256]
kexec_module = \"{h}\"
kernel = \"{h}\"
dtb = \"{h}\"
initramfs = \"{h}\"
"
    );
    assert!(BootManifest::parse(&base).is_ok());

    // Wrong schema version
    let bad_schema = base.replace("schema = 1", "schema = 2");
    assert!(matches!(
        BootManifest::parse(&bad_schema),
        Err(ManifestError::UnsupportedSchema {
            got: 2,
            expected: 1
        })
    ));

    // Missing one of the 4 required SHA-256 entries
    let missing_dtb_sha = base.replace(&format!("dtb = \"{h}\"\n"), "");
    assert!(matches!(
        BootManifest::parse(&missing_dtb_sha),
        Err(ManifestError::MissingField("sha256.dtb"))
    ));

    // Unknown table
    let unknown_table = format!("{base}\n[extra]\nfoo = \"bar\"\n");
    assert!(matches!(
        BootManifest::parse(&unknown_table),
        Err(ManifestError::UnknownTable { .. })
    ));

    // Unknown key
    let unknown_key = format!("{base}\nextra_key = \"nope\"\n");
    assert!(matches!(
        BootManifest::parse(&unknown_key),
        Err(ManifestError::UnknownKey { .. })
    ));

    // Duplicate key
    let dup_key = format!("schema = 1\n{base}");
    assert!(matches!(
        BootManifest::parse(&dup_key),
        Err(ManifestError::DuplicateKey { .. })
    ));

    // Path traversal inside manifest
    let trav = base.replace("boot/oc_kexec.ko", "boot/../../tmp/evil.ko");
    assert!(matches!(
        BootManifest::parse(&trav),
        Err(ManifestError::InvalidPath { .. })
    ));

    // Zero max_unsettled_boots rejected
    let zero_attempts = format!("{base}\n[safety]\nmax_unsettled_boots = 0\n");
    assert!(matches!(
        BootManifest::parse(&zero_attempts),
        Err(ManifestError::InvalidValue { .. })
    ));

    // Unknown escape_hatch rejected
    let bad_hatch = format!("{base}\n[safety]\nescape_hatch = \"magic-button\"\n");
    assert!(matches!(
        BootManifest::parse(&bad_hatch),
        Err(ManifestError::InvalidValue { .. })
    ));
}

// ── 3. Streaming Integrity Verifier Failure Modes ────────────────────────────

#[test]
fn verifier_detects_bad_hash_on_every_payload() {
    for kind in PayloadKind::ALL {
        let fix = Fixture::create(
            &format!("bad-hash-{}", kind.as_key()),
            SafetyPolicy::default(),
        );
        let manifest = BootManifest::from_file(&fix.manifest_path).unwrap();
        let rel = match kind {
            PayloadKind::KexecModule => &manifest.kexec_module,
            PayloadKind::Kernel => &manifest.kernel,
            PayloadKind::Dtb => &manifest.dtb,
            PayloadKind::Initramfs => manifest
                .initramfs
                .as_ref()
                .expect("embedded fixture includes initramfs"),
            PayloadKind::MzdBootInitramfs => manifest
                .mzd_boot_initramfs
                .as_ref()
                .expect("fixture includes mzd_boot_initramfs"),
            PayloadKind::Stage1Bin => manifest
                .stage1_bin
                .as_ref()
                .expect("fixture includes stage1_bin"),
            PayloadKind::Stage2Overlay => manifest
                .stage2_overlay
                .as_ref()
                .expect("fixture includes stage2_overlay"),
            PayloadKind::SlotInitramfs => manifest
                .slot_initramfs
                .as_ref()
                .expect("fixture includes slot_initramfs"),
        };
        let target = rel.join_under(fix.boot_dir());
        let mut bytes = fs::read(&target).unwrap();
        bytes[0] ^= 0xff; // flip 1 byte
        fs::write(&target, bytes).unwrap();

        let err = verify_all_streaming(fix.boot_dir(), &manifest).unwrap_err();
        assert!(
            matches!(err, VerifyError::HashMismatch { kind: k, .. } if k == kind),
            "expected HashMismatch for {kind}, got {err:?}"
        );

        // Both `dry_run` AND `execute_boot` MUST fail closed on every payload (all 4, incl. initramfs)!
        let mut mock = MockPlatform::with_state_inspection(fix.boot_dir());
        let dry = dry_run(fix.boot_dir(), &fix.manifest_path, &mut mock);
        assert!(matches!(
            dry,
            DryRunOutcome::WouldFallthrough {
                reason: FallthroughReason::Integrity(VerifyError::HashMismatch { kind: k, .. }),
                ..
            } if k == kind
        ));

        let mut mock_boot = MockPlatform::with_state_inspection(fix.boot_dir());
        let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_boot);
        assert!(matches!(
            out,
            BootOutcome::FallthroughToStock {
                reason: FallthroughReason::Integrity(VerifyError::HashMismatch { kind: k, .. })
            } if k == kind
        ));
        assert!(
            !state_file_path(fix.boot_dir()).exists(),
            "bad hash must NOT burn an anti-bootloop attempt"
        );
        assert!(!mock_boot.events.iter().any(|e| matches!(
            e,
            PlatformEvent::QuiesceStorage | PlatformEvent::KexecLoadModule { .. }
        )));
    }
}

#[test]
fn verifier_rejects_missing_file_symlink_and_directory() {
    // Missing file
    let fix = Fixture::create("missing-file", SafetyPolicy::default());
    let manifest = BootManifest::from_file(&fix.manifest_path).unwrap();
    fs::remove_file(manifest.kernel.join_under(fix.boot_dir())).unwrap();
    assert!(matches!(
        verify_all_streaming(fix.boot_dir(), &manifest),
        Err(VerifyError::Missing {
            kind: PayloadKind::Kernel,
            ..
        })
    ));

    // Directory masquerading as payload
    fs::create_dir(manifest.kernel.join_under(fix.boot_dir())).unwrap();
    assert!(matches!(
        verify_all_streaming(fix.boot_dir(), &manifest),
        Err(VerifyError::NotRegularFile {
            kind: PayloadKind::Kernel,
            ..
        })
    ));

    // Symlink escaping boot_dir
    #[cfg(unix)]
    {
        let fix_sym = Fixture::create("symlink-escape", SafetyPolicy::default());
        let outside = TempDir::new("outside-secret");
        let outside_file = outside.path().join("fake.dtb");
        let manifest_sym = BootManifest::from_file(&fix_sym.manifest_path).unwrap();
        let dtb_path = manifest_sym.dtb.join_under(fix_sym.boot_dir());
        fs::copy(&dtb_path, &outside_file).unwrap();
        fs::remove_file(&dtb_path).unwrap();
        std::os::unix::fs::symlink(&outside_file, &dtb_path).unwrap();

        assert!(matches!(
            verify_all_streaming(fix_sym.boot_dir(), &manifest_sym),
            Err(VerifyError::SymlinkRejected {
                kind: PayloadKind::Dtb,
                ..
            })
        ));
    }
}

// ── 4. Anti-Bootloop State Machine & Ordering Guarantees ─────────────────────

#[test]
fn anti_bootloop_decrements_before_quiesce_and_kexec_and_exhausts_safely() {
    let fix = Fixture::create(
        "bootloop",
        SafetyPolicy {
            max_unsettled_boots: 2,
            defer_on_reverse: true,
            escape_hatch: EscapeHatch::HoldBack,
        },
    );

    // --- Boot #1: fresh -> decrements 2 -> 1 BEFORE quiesce & kexec ---
    let mut mock1 = MockPlatform::with_state_inspection(fix.boot_dir());
    let out1 = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock1);
    assert!(matches!(
        out1,
        BootOutcome::Chainloaded {
            ref persisted_state,
            ..
        } if persisted_state.status == BootStatus::Unsettled
            && persisted_state.remaining_attempts == 1
            && persisted_state.boot_count == 1
    ));

    // Assert exact platform event ordering (including post-hash, GLK2 staging & pre-kexec FMVSS 111 Reverse re-checks)!
    let expected_kexec_sha = Sha256::hash_bytes(&fix.kexec_bytes);
    assert_eq!(mock1.events.len(), 8);
    assert_eq!(mock1.events[0], PlatformEvent::CheckReverse);
    assert_eq!(
        mock1.events[1],
        PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack)
    );
    assert_eq!(mock1.events[2], PlatformEvent::CheckReverse);
    assert_eq!(
        mock1.events[3],
        PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack)
    );
    assert_eq!(mock1.events[4], PlatformEvent::QuiesceStorage);
    assert!(matches!(
        mock1.events[5],
        PlatformEvent::StageKernelCachedV2 { .. }
    ));
    assert_eq!(mock1.events[6], PlatformEvent::CheckReverse);
    assert_eq!(
        mock1.events[7],
        PlatformEvent::KexecLoadModule {
            module_len: fix.kexec_bytes.len(),
            module_sha256: expected_kexec_sha,
        }
    );

    // Assert zero-TOCTOU exact module bytes delivered to SYS_init_module!
    assert_eq!(
        mock1.last_kexec_bytes.as_deref(),
        Some(fix.kexec_bytes.as_slice())
    );

    // Assert decremented state was ALREADY persisted & fsync'd on disk BEFORE quiesce AND BEFORE kexec!
    let snap_q = BootState::parse(
        mock1
            .state_snapshot_at_quiesce
            .as_deref()
            .expect("state must exist on disk before quiesce_storage"),
    )
    .unwrap();
    assert_eq!(snap_q.status, BootStatus::Unsettled);
    assert_eq!(snap_q.remaining_attempts, 1);

    let snap_k = BootState::parse(
        mock1
            .state_snapshot_at_kexec
            .as_deref()
            .expect("state must exist on disk before kexec_load_module"),
    )
    .unwrap();
    assert_eq!(snap_k.status, BootStatus::Unsettled);
    assert_eq!(snap_k.remaining_attempts, 1);

    // --- Simulate Boot #1 crashing before settle -> Boot #2: decrements 1 -> 0 ---
    let mut mock2 = MockPlatform::with_state_inspection(fix.boot_dir());
    let out2 = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock2);
    assert!(matches!(
        out2,
        BootOutcome::Chainloaded {
            ref persisted_state,
            ..
        } if persisted_state.remaining_attempts == 0 && persisted_state.boot_count == 2
    ));
    let snap_k2 = BootState::parse(mock2.state_snapshot_at_kexec.as_deref().unwrap()).unwrap();
    assert_eq!(snap_k2.remaining_attempts, 0);

    // --- Simulate Boot #2 crashing before settle -> Boot #3: EXHAUSTED! Must fall through! ---
    let mut mock3 = MockPlatform::with_state_inspection(fix.boot_dir());
    let out3 = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock3);
    assert!(matches!(
        out3,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::AttemptsExhausted {
                max_attempts: 2,
                boot_count: 2
            }
        }
    ));
    assert_eq!(
        mock3.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
        ],
        "exhausted boot must NEVER call quiesce_storage or kexec_load_module"
    );

    // --- Now settle resets the counter -> next boot succeeds again with remaining = 1 ---
    let manifest = BootManifest::from_file(&fix.manifest_path).unwrap();
    let settled = settle_boot(fix.boot_dir(), &manifest).unwrap();
    assert_eq!(settled.status, BootStatus::Settled);
    assert_eq!(settled.remaining_attempts, 2);
    assert_eq!(settled.boot_count, 2);

    let mut mock4 = MockPlatform::with_state_inspection(fix.boot_dir());
    let out4 = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock4);
    assert!(matches!(
        out4,
        BootOutcome::Chainloaded {
            ref persisted_state,
            ..
        } if persisted_state.remaining_attempts == 1 && persisted_state.boot_count == 3
    ));
}

#[test]
fn corrupt_state_file_fails_closed_never_kexecs() {
    let fix = Fixture::create("corrupt-state", SafetyPolicy::default());
    fs::write(state_file_path(fix.boot_dir()), "garbage=corrupt\n!!!").unwrap();

    let mut mock = MockPlatform::default();
    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::CorruptState(_)
        }
    ));
    assert!(!mock.events.iter().any(|e| matches!(
        e,
        PlatformEvent::QuiesceStorage | PlatformEvent::KexecLoadModule { .. }
    )));
}

#[test]
fn newly_packed_manifest_resets_exhausted_counter_from_prior_broken_build() {
    let fix = Fixture::create("new-manifest-reset", SafetyPolicy::default());
    let old_manifest = BootManifest::from_file(&fix.manifest_path).unwrap();

    // Exhaust old manifest (remaining = 0)
    save_state_atomic(
        fix.boot_dir(),
        &BootState {
            schema: 1,
            status: BootStatus::Unsettled,
            remaining_attempts: 0,
            max_attempts: 2,
            boot_count: 2,
            manifest_sha256: Some(old_manifest.fingerprint()),
            skip_next_boot: false,
        },
    )
    .unwrap();

    // Verify old manifest is indeed blocked
    let mut m_old = MockPlatform::default();
    assert!(matches!(
        execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut m_old),
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::AttemptsExhausted { .. }
        }
    ));

    // User updates kernel + cmu-boot.toml with a fixed kernel (without deleting state file)
    let mut new_manifest = old_manifest;
    let kernel_path = new_manifest.kernel.join_under(fix.boot_dir());
    let new_kernel_bytes = synthetic_zimage_bytes(b"FIXED-ZIMAGE-7.3.7-GREENLIGHT");
    fs::write(&kernel_path, &new_kernel_bytes).unwrap();
    new_manifest.sha256.kernel = Sha256::hash_bytes(&new_kernel_bytes);
    fs::write(&fix.manifest_path, new_manifest.to_toml_string()).unwrap();

    let mut m_new = MockPlatform::with_state_inspection(fix.boot_dir());
    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut m_new);
    assert!(matches!(
        out,
        BootOutcome::Chainloaded {
            ref persisted_state,
            ..
        } if persisted_state.remaining_attempts == 1 && persisted_state.boot_count == 3
    ));
}

// ── 5. Safety Interlock Tests (FMVSS 111 Reverse, Hold-Back, Quiesce, Kexec) ─

#[test]
fn reverse_engaged_defers_kexec_without_burning_attempt() {
    let fix = Fixture::create("reverse-engaged", SafetyPolicy::default());
    let mut mock = MockPlatform {
        reverse_result: Ok(true),
        ..MockPlatform::default()
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));
    assert_eq!(mock.events, vec![PlatformEvent::CheckReverse]);
    assert!(
        load_state(fix.boot_dir()).unwrap().is_none(),
        "deferring on Reverse must NOT decrement attempt counter"
    );
}

#[test]
fn reverse_probe_error_fails_closed_for_fmvss_111() {
    let fix = Fixture::create("reverse-probe-err", SafetyPolicy::default());
    let mut mock = MockPlatform {
        reverse_result: Err(PlatformError::ReverseProbe("sysfs missing".into())),
        ..MockPlatform::default()
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseProbeFailed(_)
        }
    ));
    assert!(load_state(fix.boot_dir()).unwrap().is_none());
}

#[test]
fn defer_on_reverse_false_allows_boot_even_when_reverse_is_high() {
    let fix = Fixture::create(
        "reverse-disabled",
        SafetyPolicy {
            max_unsettled_boots: 2,
            defer_on_reverse: false,
            escape_hatch: EscapeHatch::HoldBack,
        },
    );
    let mut mock = MockPlatform {
        reverse_result: Ok(true),
        ..MockPlatform::default()
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(out, BootOutcome::Chainloaded { .. }));
    assert!(!mock.events.contains(&PlatformEvent::CheckReverse));
}

#[test]
fn hold_back_escape_hatch_skips_kexec_without_burning_attempt() {
    let fix = Fixture::create("hold-back", SafetyPolicy::default());
    let mut mock = MockPlatform {
        escape_result: Ok(true),
        ..MockPlatform::default()
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::EscapeHatchTriggered(EscapeHatch::HoldBack)
        }
    ));
    assert_eq!(
        mock.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
        ]
    );
    assert!(
        load_state(fix.boot_dir()).unwrap().is_none(),
        "hold-back escape hatch must NOT burn an anti-bootloop attempt"
    );
}

#[test]
fn escape_hatch_none_skips_hold_back_check() {
    let fix = Fixture::create(
        "escape-none",
        SafetyPolicy {
            max_unsettled_boots: 2,
            defer_on_reverse: true,
            escape_hatch: EscapeHatch::None,
        },
    );
    let mut mock = MockPlatform {
        escape_result: Ok(true),
        ..MockPlatform::default()
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(out, BootOutcome::Chainloaded { .. }));
    assert!(
        !mock
            .events
            .iter()
            .any(|e| matches!(e, PlatformEvent::CheckEscapeHatch(_)))
    );
}

#[test]
fn storage_quiesce_failure_aborts_before_kexec() {
    let fix = Fixture::create("quiesce-fail", SafetyPolicy::default());
    let mut mock = MockPlatform {
        quiesce_result: Err(PlatformError::StorageQuiesce("EBUSY".into())),
        ..MockPlatform::with_state_inspection(fix.boot_dir())
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::StorageQuiesceFailed(_)
        }
    ));
    assert_eq!(
        mock.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
            PlatformEvent::QuiesceStorage,
        ]
    );
    assert!(mock.last_kexec_bytes.is_none());
}

#[test]
fn kexec_failure_returns_fallthrough_restores_storage_and_keeps_decremented_counter() {
    let fix = Fixture::create("kexec-fail", SafetyPolicy::default());
    let mut mock = MockPlatform {
        kexec_result: Err(PlatformError::KexecFailed("EINVAL".into())),
        ..MockPlatform::with_state_inspection(fix.boot_dir())
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KexecFailed(_)
        }
    ));
    let expected_kexec_sha = Sha256::hash_bytes(&fix.kexec_bytes);
    assert_eq!(mock.events.len(), 10);
    assert_eq!(mock.events[4], PlatformEvent::QuiesceStorage);
    assert!(matches!(
        mock.events[5],
        PlatformEvent::StageKernelCachedV2 { .. }
    ));
    assert_eq!(mock.events[6], PlatformEvent::CheckReverse);
    assert_eq!(
        mock.events[7],
        PlatformEvent::KexecLoadModule {
            module_len: fix.kexec_bytes.len(),
            module_sha256: expected_kexec_sha,
        }
    );
    assert_eq!(mock.events[8], PlatformEvent::ClearStagedKernel);
    assert_eq!(mock.events[9], PlatformEvent::RestoreStorage);
    let persisted = load_state(fix.boot_dir()).unwrap().unwrap();
    assert_eq!(persisted.status, BootStatus::Unsettled);
    assert_eq!(persisted.remaining_attempts, 1);
}

#[test]
fn gpio_polarity_and_proc_mounts_parsers() {
    // Active-low (Mazda Gen-1 default: 1 = idle, 0 = Reverse asserted)
    assert_eq!(parse_gpio_value("1\n", true), Ok(false));
    assert_eq!(parse_gpio_value("0\n", true), Ok(true));
    // Active-high
    assert_eq!(parse_gpio_value("1\n", false), Ok(true));
    assert_eq!(parse_gpio_value("0\n", false), Ok(false));
    assert!(parse_gpio_value("2\n", true).is_err());

    let mounts = "\
rootfs / rootfs rw 0 0
/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 rw,relatime,data=ordered 0 0
/dev/sda1 /tmp/mnt/sd_nav vfat rw,noatime 0 0
";
    assert_eq!(
        parse_proc_mounts_state(mounts, "/tmp/mnt/data_persist"),
        MountState::MountedReadWrite
    );
    assert_eq!(
        parse_proc_mounts_state(mounts, "/tmp/mnt/missing"),
        MountState::NotMounted
    );

    let mounts_ro = format!("{mounts}/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 ro,relatime 0 0\n");
    assert_eq!(
        parse_proc_mounts_state(&mounts_ro, "/tmp/mnt/data_persist"),
        MountState::MountedReadOnly
    );
}

// ── 6. End-to-End Pack + Verify + Dry-Run + CLI Tests ────────────────────────

#[test]
fn dry_run_has_zero_side_effects_on_disk() {
    let fix = Fixture::create("dry-run", SafetyPolicy::default());
    let mut mock = MockPlatform::default();

    let outcome = dry_run(fix.boot_dir(), &fix.manifest_path, &mut mock);
    assert!(matches!(
        outcome,
        DryRunOutcome::WouldChainload {
            ref planned_state,
            ..
        } if planned_state.remaining_attempts == 1 && planned_state.boot_count == 1
    ));
    assert!(
        !state_file_path(fix.boot_dir()).exists(),
        "dry-run must NOT create or mutate cmu-boot.state"
    );
    assert_eq!(
        mock.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
        ],
        "dry-run must NEVER call quiesce_storage or kexec_load_module"
    );
}

#[test]
fn end_to_end_cli_pack_verify_dry_run_settle_and_tamper_detection() {
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let artifacts = TempDir::new("cli-artifacts");
    let sd_card = TempDir::new("cli-cmuboot");

    fs::write(
        artifacts.path().join("oc_kexec_greenlight-hw11.ko"),
        synthetic_kexec_bytes(b"KEXEC-BINARY-CONTENT"),
    )
    .unwrap();
    fs::write(
        artifacts.path().join("zImage-7.3.7-greenlight-hw11"),
        synthetic_zimage_bytes(b"ZIMAGE-CONTENT"),
    )
    .unwrap();
    fs::write(
        artifacts.path().join("imx6q-mazda-cmu.dtb"),
        synthetic_dtb_bytes(b"DTB-CONTENT"),
    )
    .unwrap();
    fs::write(
        artifacts.path().join("initramfs-hw11.cpio.gz"),
        synthetic_initramfs_bytes(b"INITRAMFS-CONTENT"),
    )
    .unwrap();

    // Auto-discovery helper picks all 4 cleanly
    let discovered = discover_artifacts(artifacts.path(), None, None, None, None).unwrap();
    assert!(
        discovered
            .kexec_module
            .ends_with("oc_kexec_greenlight-hw11.ko")
    );
    assert!(discovered.kernel.ends_with("zImage-7.3.7-greenlight-hw11"));
    assert!(discovered.dtb.ends_with("imx6q-mazda-cmu.dtb"));
    assert!(discovered.initramfs.ends_with("initramfs-hw11.cpio.gz"));

    // 1. CLI `pack`
    let pack_out = Command::new(bin)
        .args([
            "pack",
            "--artifact-dir",
            artifacts.path().to_str().unwrap(),
            "--out-dir",
            sd_card.path().to_str().unwrap(),
            "--name",
            "Greenlight OS 0.1.0 Test",
            "--max-unsettled-boots",
            "3",
        ])
        .output()
        .expect("run mzd-carrier pack");
    assert!(
        pack_out.status.success(),
        "pack failed: {}",
        String::from_utf8_lossy(&pack_out.stderr)
    );
    assert!(sd_card.path().join(DEFAULT_MANIFEST_FILENAME).is_file());

    // 2. CLI `verify`
    let verify_out = Command::new(bin)
        .args(["verify", "--boot-dir", sd_card.path().to_str().unwrap()])
        .output()
        .expect("run mzd-carrier verify");
    assert!(
        verify_out.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&verify_out.stderr)
    );
    assert!(String::from_utf8_lossy(&verify_out.stdout).contains("VERIFY_OK"));

    // 3. CLI `dry-run` with explicit idle Reverse GPIO file (active-low: '1' = idle)
    let rev_gpio = sd_card.path().join("sim-reverse-gpio");
    fs::write(&rev_gpio, "1\n").unwrap();
    let dry_ok = Command::new(bin)
        .args([
            "dry-run",
            "--boot-dir",
            sd_card.path().to_str().unwrap(),
            "--reverse-gpio",
            rev_gpio.to_str().unwrap(),
        ])
        .output()
        .expect("run mzd-carrier dry-run");
    assert!(
        dry_ok.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry_ok.stderr)
    );
    assert!(String::from_utf8_lossy(&dry_ok.stdout).contains("WOULD_CHAINLOAD"));

    // 4. CLI `dry-run` with Reverse asserted ('0' = engaged) -> exit code 13!
    fs::write(&rev_gpio, "0\n").unwrap();
    let dry_rev = Command::new(bin)
        .args([
            "dry-run",
            "--boot-dir",
            sd_card.path().to_str().unwrap(),
            "--reverse-gpio",
            rev_gpio.to_str().unwrap(),
        ])
        .output()
        .expect("run dry-run reverse");
    assert_eq!(dry_rev.status.code(), Some(13));
    assert!(String::from_utf8_lossy(&dry_rev.stderr).contains("REVERSE_ENGAGED"));

    // 5. CLI `dry-run` with escape flag present -> exit code 14!
    fs::write(&rev_gpio, "1\n").unwrap();
    let esc_flag = sd_card.path().join("sim-escape-flag");
    fs::write(&esc_flag, "1").unwrap();
    let dry_esc = Command::new(bin)
        .args([
            "dry-run",
            "--boot-dir",
            sd_card.path().to_str().unwrap(),
            "--reverse-gpio",
            rev_gpio.to_str().unwrap(),
            "--escape-flag",
            esc_flag.to_str().unwrap(),
        ])
        .output()
        .expect("run dry-run escape");
    assert_eq!(dry_esc.status.code(), Some(14));
    assert!(String::from_utf8_lossy(&dry_esc.stderr).contains("ESCAPE_HATCH_TRIGGERED"));
    fs::remove_file(&esc_flag).unwrap();

    // 6. CLI `settle`
    let settle_out = Command::new(bin)
        .args(["settle", "--boot-dir", sd_card.path().to_str().unwrap()])
        .output()
        .expect("run mzd-carrier settle");
    assert!(settle_out.status.success());
    assert!(String::from_utf8_lossy(&settle_out.stdout).contains("SETTLE_OK"));

    // 7. Tamper with packed initramfs -> `verify` returns exit code 11!
    let initramfs_packed = sd_card.path().join("boot/initramfs-hw11.cpio.gz");
    let mut raw = fs::read(&initramfs_packed).unwrap();
    raw[10] ^= 0x01;
    fs::write(&initramfs_packed, raw).unwrap();

    let verify_bad = Command::new(bin)
        .args(["verify", "--boot-dir", sd_card.path().to_str().unwrap()])
        .output()
        .expect("run verify after tamper");
    assert_eq!(verify_bad.status.code(), Some(11));
    assert!(String::from_utf8_lossy(&verify_bad.stderr).contains("INTEGRITY_FAILED"));
}

#[test]
fn pack_in_place_and_missing_manifest_fallthrough() {
    let dir = TempDir::new("in-place");
    let boot = dir.path().join("boot");
    fs::create_dir_all(&boot).unwrap();

    let kexec = boot.join("oc_kexec.ko");
    let kernel = boot.join("zImage-7.3.7");
    let dtb = boot.join("imx6q-mazda-cmu.dtb");
    let initramfs = boot.join("initramfs.cpio.gz");

    fs::write(&kexec, synthetic_kexec_bytes(b"in-place-kexec")).unwrap();
    fs::write(&kernel, synthetic_zimage_bytes(b"in-place-kernel")).unwrap();
    fs::write(&dtb, synthetic_dtb_bytes(b"in-place-dtb")).unwrap();
    fs::write(&initramfs, synthetic_initramfs_bytes(b"in-place-initramfs")).unwrap();

    // Before packing, missing manifest must cleanly fall through with code 10.
    let mut mock = MockPlatform::default();
    let missing_out = execute_boot(
        dir.path(),
        &dir.path().join(DEFAULT_MANIFEST_FILENAME),
        "",
        &mut mock,
    );
    assert!(matches!(
        missing_out,
        BootOutcome::FallthroughToStock { ref reason } if reason.exit_code() == 10
    ));
    assert!(mock.events.is_empty());

    // Pack in place
    let packed = pack_boot_dir(&PackOptions {
        out_dir: dir.path().to_path_buf(),
        name: "Greenlight In-Place".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        cmdline: None,
        kexec_mode: None,
        safety: SafetyPolicy::default(),
        kexec_module_src: kexec,
        kernel_src: kernel,
        dtb_src: dtb,
        initramfs_src: initramfs,
        boot_subdir: "boot".to_string(),
        in_place: true,
    })
    .unwrap();
    assert_eq!(packed.manifest.kexec_module.as_str(), "boot/oc_kexec.ko");
    assert_eq!(packed.state.status, BootStatus::Settled);

    // Boot succeeds after in-place pack
    let mut mock2 = MockPlatform::with_state_inspection(dir.path());
    let ok = execute_boot(dir.path(), &packed.manifest_path, "debug=0", &mut mock2);
    assert!(matches!(ok, BootOutcome::Chainloaded { .. }));
    assert_eq!(mock2.last_kexec_params.as_deref(), Some("debug=0"));
}

#[test]
fn manifest_symlink_is_rejected() {
    #[cfg(unix)]
    {
        let fix = Fixture::create("manifest-symlink", SafetyPolicy::default());
        let dir2 = TempDir::new("manifest-symlink-link");
        let link = dir2.path().join(DEFAULT_MANIFEST_FILENAME);
        std::os::unix::fs::symlink(&fix.manifest_path, &link).unwrap();
        assert!(BootManifest::from_file(&link).is_err());
    }
}

#[test]
fn lowering_max_unsettled_boots_clamps_remaining_attempts() {
    let fix = Fixture::create(
        "clamp-max",
        SafetyPolicy {
            max_unsettled_boots: 5,
            defer_on_reverse: false,
            escape_hatch: EscapeHatch::None,
        },
    );
    let mut manifest = BootManifest::from_file(&fix.manifest_path).unwrap();
    // Simulate prior unsettled state with 4 remaining out of 5
    save_state_atomic(
        fix.boot_dir(),
        &BootState {
            schema: 1,
            status: BootStatus::Unsettled,
            remaining_attempts: 4,
            max_attempts: 5,
            boot_count: 1,
            manifest_sha256: Some(manifest.fingerprint()),
            skip_next_boot: false,
        },
    )
    .unwrap();

    // Operator lowers max_unsettled_boots to 2 (same payloads -> same fingerprint)
    manifest.safety.max_unsettled_boots = 2;
    fs::write(&fix.manifest_path, manifest.to_toml_string()).unwrap();

    let mut mock = MockPlatform::default();
    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::Chainloaded {
            ref persisted_state,
            ..
        } if persisted_state.remaining_attempts == 1 && persisted_state.max_attempts == 2
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_platform_reads_reverse_gpio_escape_flag_and_quiesce_mounts() {
    use mzd_carrier::platform::{ChainloadPlatform, LinuxPlatform, PlatformConfig};

    let dir = TempDir::new("linux-platform");
    let gpio = dir.path().join("reverse_val");
    let esc = dir.path().join("escape_flag");
    let mounts = dir.path().join("proc_mounts");

    fs::write(&gpio, "1\n").unwrap(); // active-low idle -> false
    fs::write(
        &mounts,
        "rootfs / rootfs rw 0 0\n/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 ro,relatime 0 0\n",
    )
    .unwrap();

    let mut plat = LinuxPlatform::new(PlatformConfig {
        reverse_gpio_paths: vec![gpio.clone()],
        explicit_reverse_gpio: true,
        reverse_gpio_export_num: None,
        reverse_active_low: true,
        escape_flag_paths: vec![esc.clone()],
        input_dev_dir: dir.path().join("no-input"),
        escape_keycodes: vec![158, 14, 1],
        quiesce_mount_path: PathBuf::from("/tmp/mnt/data_persist/"),
        proc_mounts_path: mounts.clone(),
        ..PlatformConfig::default()
    });

    assert_eq!(plat.is_reverse_engaged(), Ok(false));
    fs::write(&gpio, "0\n").unwrap(); // active-low asserted -> true
    assert_eq!(plat.is_reverse_engaged(), Ok(true));

    assert_eq!(
        plat.is_escape_hatch_triggered(EscapeHatch::HoldBack),
        Ok(false)
    );
    fs::write(&esc, "1").unwrap();
    assert_eq!(
        plat.is_escape_hatch_triggered(EscapeHatch::HoldBack),
        Ok(true)
    );
    assert_eq!(plat.is_escape_hatch_triggered(EscapeHatch::None), Ok(false));

    // Already mounted RO in proc_mounts (even with trailing slash!) -> quiesce_storage succeeds without EPERM
    assert_eq!(plat.quiesce_storage(), Ok(()));
    // restore_storage is a clean no-op because quiesce_storage didn't flip RW -> RO
    assert_eq!(plat.restore_storage(), Ok(()));

    // Missing Reverse GPIO -> fail-closed ReverseProbe error
    fs::remove_file(&gpio).unwrap();
    assert!(matches!(
        plat.is_reverse_engaged(),
        Err(PlatformError::ReverseProbe(_))
    ));
}

// ── 7. Security & Audit Remediation Regression Tests (P0-2..P0-4, P1, P2) ────

#[test]
fn mid_hash_reverse_aborts_before_burning_attempt_or_quiesce() {
    let fix = Fixture::create("mid-hash-reverse", SafetyPolicy::default());
    let mut mock = MockPlatform {
        reverse_sequence: VecDeque::from([Ok(false), Ok(true)]),
        ..MockPlatform::with_state_inspection(fix.boot_dir())
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));
    assert_eq!(
        mock.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
            PlatformEvent::CheckReverse,
        ]
    );
    assert!(
        load_state(fix.boot_dir()).unwrap().is_none(),
        "mid-hash Reverse must abort BEFORE burning an anti-bootloop attempt"
    );
    assert!(mock.last_kexec_bytes.is_none());
}

#[test]
fn late_reverse_after_quiesce_restores_storage_and_skips_kexec() {
    let fix = Fixture::create("late-reverse", SafetyPolicy::default());
    let mut mock = MockPlatform {
        reverse_sequence: VecDeque::from([Ok(false), Ok(false), Ok(true)]),
        ..MockPlatform::with_state_inspection(fix.boot_dir())
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));
    assert_eq!(mock.events.len(), 9);
    assert_eq!(mock.events[4], PlatformEvent::QuiesceStorage);
    assert!(matches!(
        mock.events[5],
        PlatformEvent::StageKernelCachedV2 { .. }
    ));
    assert_eq!(mock.events[6], PlatformEvent::CheckReverse);
    assert_eq!(mock.events[7], PlatformEvent::ClearStagedKernel);
    assert_eq!(mock.events[8], PlatformEvent::RestoreStorage);
    assert!(mock.last_kexec_bytes.is_none());
}

#[test]
fn plan_next_attempt_rejects_zero_or_excessive_max_unsettled_boots() {
    let fix = Fixture::create("zero-max-policy", SafetyPolicy::default());
    let mut manifest = BootManifest::from_file(&fix.manifest_path).unwrap();

    // Direct API caller constructing max_unsettled_boots = 0 must NEVER wrap 0u32 - 1 -> u32::MAX!
    manifest.safety.max_unsettled_boots = 0;
    assert!(matches!(
        plan_next_attempt(None, &manifest),
        Err(StateError::InvalidPolicy { .. })
    ));

    // Also guard > MAX_UNSETTLED_BOOTS_LIMIT
    manifest.safety.max_unsettled_boots = MAX_UNSETTLED_BOOTS_LIMIT + 1;
    assert!(matches!(
        plan_next_attempt(None, &manifest),
        Err(StateError::InvalidPolicy { .. })
    ));
}

#[test]
fn boot_state_rejects_duplicate_keys() {
    let dup = "\
schema = 1
status = \"unsettled\"
remaining_attempts = 1
remaining_attempts = 99
max_attempts = 2
boot_count = 1
";
    assert!(
        BootState::parse(dup).is_err(),
        "duplicate keys in cmu-boot.state must fail closed"
    );
}

#[test]
fn proc_mounts_normalizes_trailing_slashes_and_octal_escapes() {
    let mounts = "\
/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 rw,relatime 0 0
/dev/sda1 /mnt/my\\040sd\\011card vfat ro,noatime 0 0
rootfs / rootfs rw 0 0
";
    assert_eq!(
        parse_proc_mounts_state(mounts, "/tmp/mnt/data_persist/"),
        MountState::MountedReadWrite
    );
    assert_eq!(
        parse_proc_mounts_state(mounts, "/tmp/mnt/data_persist///"),
        MountState::MountedReadWrite
    );
    assert_eq!(
        parse_proc_mounts_state(mounts, "/mnt/my sd\tcard"),
        MountState::MountedReadOnly
    );
    assert_eq!(
        parse_proc_mounts_state(mounts, "/mnt/my sd\tcard/"),
        MountState::MountedReadOnly
    );
    assert_eq!(
        parse_proc_mounts_state(mounts, "/"),
        MountState::MountedReadWrite
    );
}

#[test]
fn verifier_rejects_empty_payload_oversized_dtb_and_invalid_magic_before_step_5() {
    // 1. 0-byte kexec_module (even with matching SHA-256 of empty bytes) must fail closed before Step 5!
    let fix_empty = Fixture::create("empty-kexec", SafetyPolicy::default());
    let mut m_empty = BootManifest::from_file(&fix_empty.manifest_path).unwrap();
    let kexec_path = m_empty.kexec_module.join_under(fix_empty.boot_dir());
    fs::write(&kexec_path, b"").unwrap();
    m_empty.sha256.kexec_module = Sha256::hash_bytes(b"");
    fs::write(&fix_empty.manifest_path, m_empty.to_toml_string()).unwrap();

    let mut mock = MockPlatform::with_state_inspection(fix_empty.boot_dir());
    let out = execute_boot(
        fix_empty.boot_dir(),
        &fix_empty.manifest_path,
        "",
        &mut mock,
    );
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::Integrity(VerifyError::EmptyPayload {
                kind: PayloadKind::KexecModule,
                ..
            })
        }
    ));
    assert!(load_state(fix_empty.boot_dir()).unwrap().is_none());
    assert!(!mock.events.contains(&PlatformEvent::QuiesceStorage));

    // 2. Bad ELF magic on kexec_module (with matching SHA-256)
    let fix_magic = Fixture::create("bad-magic", SafetyPolicy::default());
    let mut m_magic = BootManifest::from_file(&fix_magic.manifest_path).unwrap();
    let bad_ko = b"NOT-AN-ELF-MODULE".repeat(16);
    fs::write(
        m_magic.kexec_module.join_under(fix_magic.boot_dir()),
        &bad_ko,
    )
    .unwrap();
    m_magic.sha256.kexec_module = Sha256::hash_bytes(&bad_ko);
    assert!(matches!(
        verify_all_streaming(fix_magic.boot_dir(), &m_magic),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::KexecModule,
            ..
        })
    ));

    // 3. Bad FDT magic on DTB (with matching SHA-256)
    let fix_dtb = Fixture::create("bad-dtb-magic", SafetyPolicy::default());
    let mut m_dtb = BootManifest::from_file(&fix_dtb.manifest_path).unwrap();
    let bad_dtb = b"NOT-A-DTB-HEADER".repeat(16);
    fs::write(m_dtb.dtb.join_under(fix_dtb.boot_dir()), &bad_dtb).unwrap();
    m_dtb.sha256.dtb = Sha256::hash_bytes(&bad_dtb);
    assert!(matches!(
        verify_all_streaming(fix_dtb.boot_dir(), &m_dtb),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::Dtb,
            ..
        })
    ));

    // 4. Bad ARM zImage magic and U-Boot uImage are both rejected (GLK2 requires ARM zImage!)
    let fix_kern = Fixture::create("bad-kernel-magic", SafetyPolicy::default());
    let mut m_kern = BootManifest::from_file(&fix_kern.manifest_path).unwrap();
    let bad_kern = b"NOT-A-KERNEL-IMAGE".repeat(16);
    fs::write(m_kern.kernel.join_under(fix_kern.boot_dir()), &bad_kern).unwrap();
    m_kern.sha256.kernel = Sha256::hash_bytes(&bad_kern);
    assert!(matches!(
        verify_all_streaming(fix_kern.boot_dir(), &m_kern),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::Kernel,
            ..
        })
    ));

    let mut uimage = UIMAGE_MAGIC_BE.to_vec();
    uimage.extend_from_slice(&[0u8; 4096]);
    fs::write(m_kern.kernel.join_under(fix_kern.boot_dir()), &uimage).unwrap();
    m_kern.sha256.kernel = Sha256::hash_bytes(&uimage);
    assert!(matches!(
        verify_all_streaming(fix_kern.boot_dir(), &m_kern),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::Kernel,
            ..
        })
    ));

    // 5. DTB exceeding MAX_DTB_BYTES (4 MiB) is rejected
    let fix_big = Fixture::create("big-dtb", SafetyPolicy::default());
    let m_big = BootManifest::from_file(&fix_big.manifest_path).unwrap();
    let dtb_p = m_big.dtb.join_under(fix_big.boot_dir());
    let f = fs::File::create(&dtb_p).unwrap();
    f.set_len(MAX_DTB_BYTES + 1).unwrap();
    assert!(matches!(
        verify_all_streaming(fix_big.boot_dir(), &m_big),
        Err(VerifyError::TooLarge {
            kind: PayloadKind::Dtb,
            ..
        })
    ));
}

#[cfg(unix)]
#[test]
fn symlink_state_stale_tmp_symlink_and_intermediate_dir_symlink_are_handled_safely() {
    use std::os::unix::fs::symlink;

    // 1. Symlink at cmu-boot.state is rejected by load_state (O_NOFOLLOW)
    let dir = TempDir::new("symlink-state");
    let outside = TempDir::new("symlink-state-outside");
    let outside_target = outside.path().join("secret.txt");
    fs::write(&outside_target, "UNTOUCHED").unwrap();

    symlink(&outside_target, state_file_path(dir.path())).unwrap();
    assert!(load_state(dir.path()).is_err());
    fs::remove_file(state_file_path(dir.path())).unwrap();

    // 2. Pre-existing symlink at cmu-boot.state.tmp is unlinked safely without overwriting target!
    let tmp_path = dir.path().join("cmu-boot.state.tmp");
    symlink(&outside_target, &tmp_path).unwrap();
    let sample_state = BootState {
        schema: 1,
        status: BootStatus::Settled,
        remaining_attempts: 2,
        max_attempts: 2,
        boot_count: 0,
        manifest_sha256: None,
        skip_next_boot: false,
    };
    save_state_atomic(dir.path(), &sample_state).unwrap();
    assert_eq!(
        fs::read_to_string(&outside_target).unwrap(),
        "UNTOUCHED",
        "stale .tmp symlink target must NEVER be overwritten"
    );
    assert!(load_state(dir.path()).unwrap().is_some());

    // 3. Intermediate directory symlink inside boot_dir (`boot -> outside_dir`) rejected by openat(O_NOFOLLOW)
    let fix = Fixture::create("intermediate-dir-symlink", SafetyPolicy::default());
    let manifest = BootManifest::from_file(&fix.manifest_path).unwrap();
    let relocated = TempDir::new("relocated-boot-dir");
    let real_boot = fix.boot_dir().join("boot");
    let dst_boot = relocated.path().join("boot");
    fs::rename(&real_boot, &dst_boot).unwrap();
    symlink(&dst_boot, &real_boot).unwrap();

    assert!(matches!(
        verify_all_streaming(fix.boot_dir(), &manifest),
        Err(VerifyError::SymlinkRejected { .. })
    ));
}

#[test]
fn manifest_rejects_control_chars_in_cmdline_and_pack_accepts_root_boot_subdir() {
    let h = "b".repeat(64);
    let bad_cmdline_esc = format!(
        "\
schema = 1
name = \"Greenlight\"
board = \"mazda-gen1-imx6q\"
kexec_module = \"oc_kexec.ko\"
kernel = \"zImage\"
dtb = \"cmu.dtb\"
initramfs = \"initramfs.cpio.gz\"
cmdline = \"console=ttymxc1\\u0007quiet\"
[sha256]
kexec_module = \"{h}\"
kernel = \"{h}\"
dtb = \"{h}\"
initramfs = \"{h}\"
"
    );
    assert!(matches!(
        BootManifest::parse(&bad_cmdline_esc),
        Err(ManifestError::InvalidValue { .. })
    ));

    let bad_cmdline_raw = bad_cmdline_esc.replace("\\u0007", "\x07");
    assert!(matches!(
        BootManifest::parse(&bad_cmdline_raw),
        Err(ManifestError::Syntax { .. })
    ));

    // Pack with --boot-subdir "/" normalizes cleanly to root of out_dir
    let src = TempDir::new("root-subdir-src");
    let out = TempDir::new("root-subdir-out");
    let kexec = src.path().join("oc_kexec.ko");
    let kernel = src.path().join("zImage-7.3.7");
    let dtb = src.path().join("imx6q-mazda-cmu.dtb");
    let initramfs = src.path().join("initramfs.cpio.gz");
    fs::write(&kexec, synthetic_kexec_bytes(b"root-k")).unwrap();
    fs::write(&kernel, synthetic_zimage_bytes(b"root-zimage-pad!")).unwrap();
    fs::write(&dtb, synthetic_dtb_bytes(b"root-d")).unwrap();
    fs::write(&initramfs, synthetic_initramfs_bytes(b"root-i")).unwrap();

    let packed = pack_boot_dir(&PackOptions {
        out_dir: out.path().to_path_buf(),
        name: "Greenlight Root".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        cmdline: None,
        kexec_mode: None,
        safety: SafetyPolicy::default(),
        kexec_module_src: kexec,
        kernel_src: kernel,
        dtb_src: dtb,
        initramfs_src: initramfs,
        boot_subdir: "/".to_string(),
        in_place: false,
    })
    .expect("pack with boot_subdir '/' should succeed");
    assert_eq!(packed.manifest.kexec_module.as_str(), "oc_kexec.ko");

    // CLI dry-run with explicit nonexistent --reverse-gpio MUST fail closed with exit code 13
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let missing_gpio = out.path().join("does-not-exist-gpio");
    let dry_missing = Command::new(bin)
        .args([
            "dry-run",
            "--boot-dir",
            out.path().to_str().unwrap(),
            "--reverse-gpio",
            missing_gpio.to_str().unwrap(),
        ])
        .output()
        .expect("run dry-run missing explicit reverse-gpio");
    assert_eq!(dry_missing.status.code(), Some(13));
    assert!(String::from_utf8_lossy(&dry_missing.stderr).contains("REVERSE_PROBE_FAILED"));
}

// ── 8. Issue #18 Decoupled oc_kexec_jump.ko + DDR3 Stager & 11.86 MiB Ceiling ─

/// Reference implementation of `oc_kexec_jump.c`'s exact word-wise FNV-1a checksum.
fn reference_c_fnv1a_words(payload: &[u8]) -> u32 {
    let aligned = align_up_32(payload.len()).unwrap();
    let mut padded = payload.to_vec();
    padded.resize(aligned, 0u8);
    let mut hash: u32 = 2_166_136_261;
    for chunk in padded.as_chunks::<4>().0 {
        let w = u32::from_le_bytes(*chunk);
        hash ^= w;
        hash = hash.wrapping_mul(16_777_619);
    }
    hash
}

fn synthetic_zimage_with_end_header(body_len: usize, extra_tail: &[u8]) -> Vec<u8> {
    assert!(body_len >= 48);
    let mut v = vec![0u8; body_len];
    v[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    // ARM zImage header: 0x28 = _start (0), 0x2c = _end (body_len)
    v[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    v[0x2c..0x30].copy_from_slice(&(body_len as u32).to_le_bytes());
    for (i, b) in v[0x30..].iter_mut().enumerate() {
        *b = ((i.wrapping_mul(37) ^ 0xa5) & 0xff) as u8;
    }
    v.extend_from_slice(extra_tail);
    v
}

#[test]
fn staged_kexec_end_to_end_verifies_glkx_header_fnv1a_and_appended_dtb() {
    let src = TempDir::new("staged-e2e-src");
    let out = TempDir::new("staged-e2e-out");

    // Deliberately use non-4-byte-aligned zImage (len % 4 == 3) and dtb (len % 4 == 1)
    // to exercise word-packer boundary stitching across kernel -> dtb -> 32B zero-pad!
    let kexec_bytes = synthetic_kexec_bytes(b"JUMP5K");
    let kernel_bytes = synthetic_zimage_with_end_header(8195, b"");
    let mut dtb_bytes = FDT_MAGIC.to_vec();
    dtb_bytes.extend_from_slice(&[0x5a; 1025]); // 1029 bytes (len % 4 == 1)
    let initramfs_bytes = b"\xfd7zXZ\x00SYNTHETIC-XZ-INITRAMFS".repeat(128);

    let kexec_src = src.path().join("oc_kexec_jump-hw11.ko");
    let kernel_src = src.path().join("zImage-7.3.7-greenlight-hw11");
    let dtb_src = src.path().join("imx6q-mazda-cmu.dtb");
    let initramfs_src = src.path().join("initramfs-hw11.cpio.xz");
    fs::write(&kexec_src, &kexec_bytes).unwrap();
    fs::write(&kernel_src, &kernel_bytes).unwrap();
    fs::write(&dtb_src, &dtb_bytes).unwrap();
    fs::write(&initramfs_src, &initramfs_bytes).unwrap();

    let packed = pack_boot_dir(&PackOptions {
        out_dir: out.path().to_path_buf(),
        name: "Greenlight Staged Kodo".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        cmdline: None,
        kexec_mode: None, // auto -> Staged because filename contains "jump"!
        safety: SafetyPolicy::default(),
        kexec_module_src: kexec_src,
        kernel_src,
        dtb_src,
        initramfs_src: PathBuf::new(),
        boot_subdir: "boot".to_string(),
        in_place: false,
    })
    .expect("pack staged fixture");

    assert_eq!(packed.manifest.kexec_mode, KexecMode::Staged);
    let raw_toml = fs::read_to_string(&packed.manifest_path).unwrap();
    assert!(raw_toml.contains("kexec_mode = \"staged\""));

    let mut expected_combined = Vec::new();
    expected_combined.extend_from_slice(&kernel_bytes);
    expected_combined.extend_from_slice(&dtb_bytes);
    let expected_fnv = reference_c_fnv1a_words(&expected_combined);

    let mut mock = MockPlatform::with_state_inspection(out.path());
    let outcome = execute_boot(out.path(), &packed.manifest_path, "", &mut mock);
    match outcome {
        BootOutcome::Chainloaded {
            staged_summary: Some(st),
            ..
        } => {
            assert_eq!(st.payload_bytes, expected_combined.len());
            assert_eq!(st.fnv1a, expected_fnv);
            assert!(!st.replaced_embedded_dtb);
        }
        other => panic!("expected Chainloaded with staged_summary, got {other:?}"),
    }

    let expected_kexec_sha = Sha256::hash_bytes(&kexec_bytes);
    assert_eq!(
        mock.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
            PlatformEvent::QuiesceStorage,
            PlatformEvent::StageKernelCachedV2 {
                payload_bytes: expected_combined.len(),
                fnv1a: expected_fnv,
                in_place_boot: false,
            },
            PlatformEvent::CheckReverse,
            PlatformEvent::KexecLoadModule {
                module_len: kexec_bytes.len(),
                module_sha256: expected_kexec_sha,
            },
        ]
    );

    // Inspect exact 32-byte GLK2 descriptor layout matching oc_kexec_jump.c!
    let ddr3 = mock.mock_ddr3.as_ref().expect("mock DDR3 populated");
    let hdr = ddr3.header_v2();
    assert_eq!(
        [hdr[0], hdr[1], hdr[2], hdr[3]],
        [
            GLK2_MAGIC,
            expected_combined.len() as u32,
            expected_fnv,
            ZIMAGE_MAGIC,
        ]
    );
    let mut padded = expected_combined.clone();
    padded.resize(align_up_32(padded.len()).unwrap(), 0);
    assert_eq!(
        mock.mock_pinned_v2_payload.as_ref().unwrap().as_bytes(),
        padded.as_slice()
    );
}

#[test]
fn staged_kexec_splices_authoritative_dtb_when_kernel_has_old_appended_dtb() {
    let src = TempDir::new("staged-splice-src");
    let out = TempDir::new("staged-splice-out");

    let mut old_dtb = FDT_MAGIC.to_vec();
    old_dtb.extend_from_slice(b"STALE-OLD-DTB-PAYLOAD".repeat(32).as_slice());
    let mut new_dtb = FDT_MAGIC.to_vec();
    new_dtb.extend_from_slice(b"FRESH-MANIFEST-DTB-PAYLOAD".repeat(48).as_slice());

    let pure_zimage_len = 8192;
    let kernel_with_old_dtb = synthetic_zimage_with_end_header(pure_zimage_len, &old_dtb);

    let kexec_src = src.path().join("oc_kexec_jump-hw11.ko");
    let kernel_src = src.path().join("zImage-7.3.7-greenlight-hw11-dtb");
    let dtb_src = src.path().join("imx6q-mazda-cmu.dtb");
    let initramfs_src = src.path().join("initramfs-hw11.cpio.gz");
    fs::write(&kexec_src, synthetic_glk2_jump_module_bytes(b"JUMP")).unwrap();
    fs::write(&kernel_src, &kernel_with_old_dtb).unwrap();
    fs::write(&dtb_src, &new_dtb).unwrap();
    fs::write(&initramfs_src, synthetic_initramfs_bytes(b"INIT")).unwrap();

    let packed = pack_boot_dir(&PackOptions {
        out_dir: out.path().to_path_buf(),
        name: "Splice Test".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        cmdline: None,
        kexec_mode: Some(KexecMode::Staged),
        safety: SafetyPolicy::default(),
        kexec_module_src: kexec_src,
        kernel_src,
        dtb_src,
        initramfs_src: PathBuf::new(),
        boot_subdir: "boot".to_string(),
        in_place: false,
    })
    .unwrap();

    let mut mock = MockPlatform::default();
    let out_boot = execute_boot(out.path(), &packed.manifest_path, "", &mut mock);
    let st = match out_boot {
        BootOutcome::Chainloaded {
            staged_summary: Some(st),
            ..
        } => st,
        other => panic!("expected staged chainload, got {other:?}"),
    };
    assert!(st.replaced_embedded_dtb);
    assert!(st.cached_v2);
    assert_eq!(st.payload_bytes, pure_zimage_len + new_dtb.len());

    let mut expected = kernel_with_old_dtb[..pure_zimage_len].to_vec();
    expected.extend_from_slice(&new_dtb);
    let expected_fnv = reference_c_fnv1a_words(&expected);
    let mut padded = expected.clone();
    padded.resize(align_up_32(padded.len()).unwrap(), 0);
    assert_eq!(
        mock.mock_pinned_v2_payload.as_ref().unwrap().as_bytes(),
        padded.as_slice()
    );
    assert_eq!(
        mock.mock_ddr3.as_ref().unwrap().header_v2()[2],
        expected_fnv
    );
}

#[test]
fn staged_kexec_staging_err_late_reverse_and_kexec_err_clear_glk2_and_restore_storage() {
    let make_staged = |tag: &str| {
        let src = TempDir::new(&format!("{tag}-src"));
        let out = TempDir::new(&format!("{tag}-out"));
        let kexec_src = src.path().join("oc_kexec_jump-hw11.ko");
        let kernel_src = src.path().join("zImage-7.3.7-hw11");
        let dtb_src = src.path().join("imx6q-mazda-cmu.dtb");
        let initramfs_src = src.path().join("initramfs-hw11.cpio.gz");
        fs::write(&kexec_src, synthetic_glk2_jump_module_bytes(b"JUMP")).unwrap();
        fs::write(&kernel_src, synthetic_zimage_with_end_header(8192, b"")).unwrap();
        fs::write(&dtb_src, synthetic_dtb_bytes(b"DTB")).unwrap();
        fs::write(&initramfs_src, synthetic_initramfs_bytes(b"INIT")).unwrap();
        let packed = pack_boot_dir(&PackOptions {
            out_dir: out.path().to_path_buf(),
            name: "Staged Fault Test".to_string(),
            board: "mazda-gen1-imx6q".to_string(),
            cmdline: None,
            kexec_mode: Some(KexecMode::Staged),
            safety: SafetyPolicy::default(),
            kexec_module_src: kexec_src,
            kernel_src,
            dtb_src,
            initramfs_src,
            boot_subdir: "boot".to_string(),
            in_place: false,
        })
        .unwrap();
        (out, packed.manifest_path)
    };

    // 1. GLK2 staging error -> KernelStagingFailed (exit 15), GLK2 cleared, storage restored, no kexec!
    let (out1, m1) = make_staged("stage-err");
    let mut mock1 = MockPlatform {
        stage_result: Some(Err(PlatformError::KernelStaging("mmap failed".into()))),
        ..MockPlatform::default()
    };
    let r1 = execute_boot(out1.path(), &m1, "", &mut mock1);
    assert!(matches!(
        r1,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KernelStagingFailed(_)
        }
    ));
    assert!(mock1.events.contains(&PlatformEvent::ClearStagedKernel));
    assert!(mock1.events.contains(&PlatformEvent::RestoreStorage));
    assert!(mock1.last_kexec_bytes.is_none());

    // 2. Late Reverse immediately AFTER staging -> GLK2 wiped, payload unpinned, storage restored, no kexec!
    let (out2, m2) = make_staged("staged-late-rev");
    let mut mock2 = MockPlatform {
        reverse_sequence: VecDeque::from([Ok(false), Ok(false), Ok(true)]),
        ..MockPlatform::default()
    };
    let r2 = execute_boot(out2.path(), &m2, "", &mut mock2);
    assert!(matches!(
        r2,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));
    assert_eq!(mock2.mock_ddr3.as_ref().unwrap().header_v2(), [0; 8]);
    assert!(mock2.mock_pinned_v2_payload.is_none());
    assert_eq!(
        mock2
            .events
            .iter()
            .rev()
            .take(3)
            .cloned()
            .collect::<Vec<_>>(),
        vec![
            PlatformEvent::RestoreStorage,
            PlatformEvent::ClearStagedKernel,
            PlatformEvent::CheckReverse,
        ]
    );
    assert!(mock2.last_kexec_bytes.is_none());

    // 3. SYS_init_module failure after staging -> GLK2 wiped, payload unpinned, and storage restored!
    let (out3, m3) = make_staged("staged-kexec-err");
    let mut mock3 = MockPlatform {
        kexec_result: Err(PlatformError::KexecFailed("EIO".into())),
        ..MockPlatform::default()
    };
    let r3 = execute_boot(out3.path(), &m3, "", &mut mock3);
    assert!(matches!(
        r3,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KexecFailed(_)
        }
    ));
    assert_eq!(mock3.mock_ddr3.as_ref().unwrap().header_v2(), [0; 8]);
    assert!(mock3.mock_pinned_v2_payload.is_none());
    assert_eq!(
        mock3
            .events
            .iter()
            .rev()
            .take(2)
            .cloned()
            .collect::<Vec<_>>(),
        vec![
            PlatformEvent::RestoreStorage,
            PlatformEvent::ClearStagedKernel,
        ]
    );
}

#[test]
fn staged_jump_module_cap_and_arm_zimage_requirement_enforced() {
    // 1. Staged mode jump .ko exceeding 512 KiB is rejected BEFORE Step 5!
    let fix = Fixture::create("staged-jump-cap", SafetyPolicy::default());
    let manifest = BootManifest::from_file(&fix.manifest_path).unwrap();
    let ko_path = manifest.kexec_module.join_under(fix.boot_dir());
    let f = fs::File::create(&ko_path).unwrap();
    f.set_len(MAX_STAGED_JUMP_MODULE_BYTES + 1).unwrap();
    assert!(matches!(
        verify_all_streaming(fix.boot_dir(), &manifest),
        Err(VerifyError::TooLarge {
            kind: PayloadKind::KexecModule,
            limit,
            ..
        }) if limit == MAX_STAGED_JUMP_MODULE_BYTES
    ));

    // 2. Staged mode rejects U-Boot uImage (oc_kexec_jump.ko requires ARM zImage magic 0x016f2818)
    let fix_uimg = Fixture::create("staged-uimage", SafetyPolicy::default());
    let mut m_uimg = BootManifest::from_file(&fix_uimg.manifest_path).unwrap();
    let mut uimage = UIMAGE_MAGIC_BE.to_vec();
    uimage.extend_from_slice(&[0u8; 8192]);
    fs::write(m_uimg.kernel.join_under(fix_uimg.boot_dir()), &uimage).unwrap();
    m_uimg.sha256.kernel = Sha256::hash_bytes(&uimage);
    assert!(matches!(
        verify_all_streaming(fix_uimg.boot_dir(), &m_uimg),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::Kernel,
            ..
        })
    ));
}

#[test]
fn discover_artifacts_prefers_oc_kexec_jump_and_accepts_xz_initramfs() {
    let dir = TempDir::new("discover-jump-xz");
    fs::write(dir.path().join("oc_kexec_greenlight-hw11.ko"), b"old").unwrap();
    fs::write(dir.path().join("oc_kexec_jump-hw11.ko"), b"jump").unwrap();
    fs::write(dir.path().join("zImage-7.3.7-greenlight-hw11"), b"z").unwrap();
    fs::write(dir.path().join("zImage-7.3.7-greenlight-hw11-dtb"), b"zd").unwrap();
    fs::write(dir.path().join("imx6q-mazda-cmu.dtb"), b"dtb").unwrap();
    fs::write(dir.path().join("initramfs-hw11.cpio.xz"), b"xz").unwrap();

    let d = discover_artifacts(dir.path(), None, None, None, None).unwrap();
    assert!(d.kexec_module.ends_with("oc_kexec_jump-hw11.ko"));
    assert!(d.kernel.ends_with("zImage-7.3.7-greenlight-hw11"));
    assert!(d.dtb.ends_with("imx6q-mazda-cmu.dtb"));
    assert!(d.initramfs.ends_with("initramfs-hw11.cpio.xz"));
}

#[test]
fn gpio43_reverse_polarity_handles_both_stock_inverted_and_raw_active_high() {
    use mzd_carrier::platform::{PlatformConfig, native_platform, resolve_gpio_active_low};

    let dir = TempDir::new("gpio43-polarity");
    let stock_rev = dir.path().join("Reverse");
    let raw_gpio43 = dir.path().join("gpio43");
    let raw_gpio43_no_al = dir.path().join("no-al").join("gpio43");
    let corrupt_dir = dir.path().join("corrupt-rev");
    fs::create_dir_all(&stock_rev).unwrap();
    fs::create_dir_all(&raw_gpio43).unwrap();
    fs::create_dir_all(&raw_gpio43_no_al).unwrap();
    fs::create_dir_all(&corrupt_dir).unwrap();

    // Case 1: Stock Mazda 3.0.35 /sys/class/gpio/Reverse (active_low=1 -> 1=Park, 0=Reverse)
    fs::write(stock_rev.join("active_low"), "1\n").unwrap();
    fs::write(stock_rev.join("value"), "1\n").unwrap();
    assert_eq!(
        resolve_gpio_active_low(&stock_rev.join("value"), true, None),
        Ok(true)
    );
    let mut p_stock = native_platform(PlatformConfig {
        reverse_gpio_paths: vec![stock_rev.join("value")],
        reverse_gpio_export_num: None,
        ..PlatformConfig::default()
    });
    assert_eq!(p_stock.is_reverse_engaged(), Ok(false));
    fs::write(stock_rev.join("value"), "0\n").unwrap();
    assert_eq!(p_stock.is_reverse_engaged(), Ok(true));

    // Case 2: Raw GPIO43 (DI_VIP_SHIFTR active_low=0 -> 0=Park, 1=Reverse)
    fs::write(raw_gpio43.join("active_low"), "0\n").unwrap();
    fs::write(raw_gpio43.join("value"), "0\n").unwrap();
    assert_eq!(
        resolve_gpio_active_low(&raw_gpio43.join("value"), true, None),
        Ok(false)
    );
    let mut p_raw = native_platform(PlatformConfig {
        reverse_gpio_paths: vec![raw_gpio43.join("value")],
        reverse_gpio_export_num: None,
        ..PlatformConfig::default()
    });
    assert_eq!(p_raw.is_reverse_engaged(), Ok(false));
    fs::write(raw_gpio43.join("value"), "1\n").unwrap();
    assert_eq!(p_raw.is_reverse_engaged(), Ok(true));

    // Case 3 (P0-1): Pre-existing raw gpio43/value WITHOUT sibling active_low MUST default
    // to active-HIGH (1=Reverse, 0=Park) — never silently inverted to active-low!
    fs::write(raw_gpio43_no_al.join("value"), "0\n").unwrap();
    assert_eq!(
        resolve_gpio_active_low(&raw_gpio43_no_al.join("value"), true, None),
        Ok(false)
    );
    let mut p_raw_no_al = native_platform(PlatformConfig {
        reverse_gpio_paths: vec![raw_gpio43_no_al.join("value")],
        reverse_gpio_export_num: None,
        reverse_active_low: true,
        explicit_reverse_polarity: false,
        ..PlatformConfig::default()
    });
    assert_eq!(p_raw_no_al.is_reverse_engaged(), Ok(false));
    fs::write(raw_gpio43_no_al.join("value"), "1\n").unwrap();
    assert_eq!(p_raw_no_al.is_reverse_engaged(), Ok(true));

    // Case 4 (P0-1): Explicit CLI override (--reverse-active-low / --reverse-active-high)
    // wins unconditionally on BOTH raw gpio43 fallback AND stock Reverse!
    assert_eq!(
        resolve_gpio_active_low(&raw_gpio43.join("value"), false, Some(true)),
        Ok(true)
    );
    assert_eq!(
        resolve_gpio_active_low(&stock_rev.join("value"), true, Some(false)),
        Ok(false)
    );
    let mut p_explicit = native_platform(PlatformConfig {
        reverse_gpio_paths: vec![raw_gpio43.join("value")],
        reverse_gpio_export_num: None,
        reverse_active_low: true,
        explicit_reverse_polarity: true,
        ..PlatformConfig::default()
    });
    // raw_gpio43/value currently holds "1\n"; explicit --reverse-active-low treats "1" as idle
    assert_eq!(p_explicit.is_reverse_engaged(), Ok(false));

    // Case 5 (P0-1): Corrupt sibling active_low MUST fail closed (ReverseProbe -> exit 13)!
    fs::write(corrupt_dir.join("active_low"), "2\n").unwrap();
    fs::write(corrupt_dir.join("value"), "1\n").unwrap();
    assert!(resolve_gpio_active_low(&corrupt_dir.join("value"), true, None).is_err());
    let mut p_corrupt = native_platform(PlatformConfig {
        reverse_gpio_paths: vec![corrupt_dir.join("value")],
        reverse_gpio_export_num: None,
        ..PlatformConfig::default()
    });
    assert!(matches!(
        p_corrupt.is_reverse_engaged(),
        Err(PlatformError::ReverseProbe(_))
    ));
}

#[test]
fn plan_staged_payload_rejects_bad_dtb_magic_and_oversized_dtb() {
    use mzd_carrier::stager::{StageError, plan_staged_payload};

    let dir = TempDir::new("stage-plan-bounds");
    let kp = dir.path().join("zImage");
    let dp = dir.path().join("bad.dtb");
    fs::write(&kp, synthetic_zimage_with_end_header(8192, b"")).unwrap();
    fs::write(&dp, b"NOT-FDT-BYTES-123456").unwrap();

    let mut kf = fs::File::open(&kp).unwrap();
    let mut df = fs::File::open(&dp).unwrap();
    assert!(matches!(
        plan_staged_payload(&mut kf, &mut df),
        Err(StageError::InvalidZimageHeader(_))
    ));

    // Oversized DTB (> MAX_DTB_BYTES) rejected inside plan_staged_payload directly
    let dp_big = dir.path().join("big.dtb");
    let f = fs::File::create(&dp_big).unwrap();
    f.set_len(MAX_DTB_BYTES + 1).unwrap();
    drop(f);
    let mut df_big = fs::File::open(&dp_big).unwrap();
    assert!(matches!(
        plan_staged_payload(&mut kf, &mut df_big),
        Err(StageError::InvalidSize { .. })
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_platform_glk2_rejects_high_64bit_vaddr_without_v1_fallback() {
    use mzd_carrier::platform::{ChainloadPlatform, LinuxPlatform, PlatformConfig};
    use mzd_carrier::stager::{
        HDR_MAP_BYTES, plan_staged_payload_from_slices, prepare_cached_stage_payload,
    };

    let out = TempDir::new("linux-glk2-bounds");
    let kernel_bytes = synthetic_zimage_with_end_header(8192, b"");
    let dtb_bytes = synthetic_dtb_bytes(b"LINUX-GLK2-DTB");
    let plan = plan_staged_payload_from_slices(&kernel_bytes, &dtb_bytes).unwrap();
    let prepared = prepare_cached_stage_payload(kernel_bytes, &dtb_bytes, &plan).unwrap();

    // Undersized regular backing file (< HDR_MAP_BYTES) or 64-bit host pointer fails cleanly!
    let tiny_backing = out.path().join("too-small-dev-mem.bin");
    fs::write(&tiny_backing, [0u8; 4096]).unwrap();
    let mut plat_tiny = LinuxPlatform::new(PlatformConfig {
        dev_mem_path: tiny_backing,
        dev_mem_phys_offset: 0,
        ..PlatformConfig::default()
    });
    let res = plat_tiny.stage_kernel_cached_v2(prepared, &plan);
    assert!(
        matches!(
            res,
            Err(PlatformError::UnsupportedHost(_)) | Err(PlatformError::KernelStaging(_))
        ),
        "expected fail-closed GLK2 rejection on undersized backing or 64-bit host, got {res:?}"
    );
    assert_eq!(HDR_MAP_BYTES, 8192);
}

#[test]
fn skip_once_arms_clears_on_next_boot_with_exit_14_and_never_burns_attempts() {
    use mzd_carrier::request_skip_once;

    let fix = Fixture::create("skip-once-flow", SafetyPolicy::default());
    let manifest = BootManifest::from_file(&fix.manifest_path).unwrap();

    // Start from a settled state with 1 prior boot and 2/2 remaining attempts
    let settled = settle_boot(fix.boot_dir(), &manifest).unwrap();
    assert_eq!(settled.remaining_attempts, 2);
    assert!(!settled.skip_next_boot);

    // 1. Arm skip-once (Settings -> System -> Reboot to Stock Mazda, #29)
    let armed = request_skip_once(fix.boot_dir(), &manifest).unwrap();
    assert!(armed.skip_next_boot);
    assert_eq!(armed.remaining_attempts, 2);
    assert_eq!(armed.status, BootStatus::Settled);

    // 2. dry-run observes skip_next_boot -> WouldFallthrough(SkipOnceRequested, exit 14) with ZERO disk writes!
    let mut mock_dry = MockPlatform::default();
    let dry = dry_run(fix.boot_dir(), &fix.manifest_path, &mut mock_dry);
    assert!(matches!(
        dry,
        DryRunOutcome::WouldFallthrough {
            reason: FallthroughReason::SkipOnceRequested,
            ..
        }
    ));
    assert_eq!(FallthroughReason::SkipOnceRequested.exit_code(), 14);
    assert!(
        load_state(fix.boot_dir()).unwrap().unwrap().skip_next_boot,
        "dry-run must NEVER mutate skip_next_boot on disk"
    );

    // 3. Real boot consumes skip_next_boot, clears it atomically, exits 14, burns ZERO attempts, never kexecs!
    let mut mock_skip = MockPlatform::default();
    let out1 = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_skip);
    assert!(matches!(
        out1,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::SkipOnceRequested
        }
    ));
    assert!(
        !mock_skip.events.iter().any(|e| matches!(
            e,
            PlatformEvent::QuiesceStorage | PlatformEvent::KexecLoadModule { .. }
        )),
        "skip-once must fall through cleanly without quiesce or kexec"
    );
    let after_skip = load_state(fix.boot_dir()).unwrap().unwrap();
    assert!(!after_skip.skip_next_boot, "skip_next_boot must auto-clear");
    assert_eq!(
        after_skip.remaining_attempts, 2,
        "skip-once must NOT burn remaining_attempts"
    );
    assert_eq!(after_skip.status, BootStatus::Settled);

    // 4. Next ignition boots Greenlight OS automatically!
    let mut mock_next = MockPlatform::default();
    let out2 = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_next);
    assert!(matches!(out2, BootOutcome::Chainloaded { .. }));

    // 5. CLI `mzd-carrier skip-once --boot-dir <DIR>` end-to-end check
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let skip_cmd = std::process::Command::new(bin)
        .args(["skip-once", "--boot-dir", fix.boot_dir().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        skip_cmd.status.success(),
        "skip-once CLI failed: {}",
        String::from_utf8_lossy(&skip_cmd.stderr)
    );
    assert!(
        String::from_utf8_lossy(&skip_cmd.stdout).contains("SKIP_ONCE_OK: skip_next_boot=true")
    );

    // CLI dry-run exits 14 while skip-once is armed
    let gpio = TempDir::new("skip-once-gpio");
    let rev_gpio = gpio.path().join("reverse");
    fs::write(&rev_gpio, "1\n").unwrap();
    let dry_cmd = std::process::Command::new(bin)
        .args([
            "dry-run",
            "--boot-dir",
            fix.boot_dir().to_str().unwrap(),
            "--reverse-gpio",
            rev_gpio.to_str().unwrap(),
            "--reverse-active-low",
        ])
        .output()
        .unwrap();
    assert_eq!(dry_cmd.status.code(), Some(14));
    assert!(String::from_utf8_lossy(&dry_cmd.stderr).contains("SKIP_ONCE_REQUESTED"));

    // Invalid skip_next_boot value in cmu-boot.state fails closed as Corrupt
    assert!(BootState::parse("schema=1\nstatus=settled\nremaining_attempts=2\nmax_attempts=2\nboot_count=0\nskip_next_boot=maybe\n").is_err());
    // Legacy state file without skip_next_boot still parses with skip_next_boot == false
    let legacy = BootState::parse(
        "schema=1\nstatus=settled\nremaining_attempts=2\nmax_attempts=2\nboot_count=3\n",
    )
    .unwrap();
    assert!(!legacy.skip_next_boot);
}

// ── 10. Real-Silicon Stock Mazda 74.00.324A Cold-Boot Regressions (#25/#32) ──

#[test]
fn pack_auto_kexec_mode_detects_jump_case_insensitively() {
    let src = TempDir::new("auto-jump-case-src");
    let out = TempDir::new("auto-jump-case-out");
    let kexec_src = src.path().join("OC_KEXEC_JUMP-HW11.KO");
    let kernel_src = src.path().join("zImage-7.3.7-greenlight-hw11");
    let dtb_src = src.path().join("imx6q-mazda-cmu.dtb");
    let initramfs_src = src.path().join("initramfs-hw11.cpio.xz");
    fs::write(&kexec_src, synthetic_kexec_bytes(b"JUMP-UPPER")).unwrap();
    fs::write(&kernel_src, synthetic_zimage_with_end_header(8192, b"")).unwrap();
    fs::write(&dtb_src, synthetic_dtb_bytes(b"DTB")).unwrap();
    fs::write(&initramfs_src, b"\xfd7zXZ\x00XZ").unwrap();

    let packed = pack_boot_dir(&PackOptions {
        out_dir: out.path().to_path_buf(),
        name: "Greenlight Case Test".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        cmdline: None,
        kexec_mode: None,
        safety: SafetyPolicy::default(),
        kexec_module_src: kexec_src,
        kernel_src,
        dtb_src,
        initramfs_src,
        boot_subdir: "boot".to_string(),
        in_place: false,
    })
    .expect("pack uppercase jump module");

    assert_eq!(packed.manifest.kexec_mode, KexecMode::Staged);
    let raw_toml = fs::read_to_string(&packed.manifest_path).unwrap();
    assert!(raw_toml.contains("kexec_mode = \"staged\""));
}

#[test]
fn storage_quiesce_locks_cmuboot_strictly_and_tolerates_stock_data_persist_ebusy() {
    use mzd_carrier::platform::{
        MountState, QuiesceOps, QuiesceRollbackState, find_containing_mount, plan_quiesce_targets,
        quiesce_mounts_with_ops, restore_mounts_with_ops,
    };
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct MockQuiesceOps {
        ro_results: BTreeMap<String, Result<(), i32>>,
        freeze_results: BTreeMap<String, Result<(), i32>>,
        log: Vec<String>,
    }

    impl QuiesceOps for MockQuiesceOps {
        fn sync(&mut self) {
            self.log.push("sync".to_string());
        }
        fn remount_ro(&mut self, mp: &str) -> Result<(), i32> {
            self.log.push(format!("remount_ro:{mp}"));
            self.ro_results.get(mp).copied().unwrap_or(Ok(()))
        }
        fn remount_rw(&mut self, mp: &str) -> Result<(), i32> {
            self.log.push(format!("remount_rw:{mp}"));
            Ok(())
        }
        fn freeze_fs(&mut self, mp: &str) -> Result<(), i32> {
            self.log.push(format!("freeze:{mp}"));
            self.freeze_results
                .get(mp)
                .copied()
                .unwrap_or(Err(libc::EOPNOTSUPP))
        }
        fn thaw_fs(&mut self, mp: &str) -> Result<(), i32> {
            self.log.push(format!("thaw:{mp}"));
            Ok(())
        }
    }

    let proc_mounts = "\
rootfs / rootfs rw 0 0
/dev/mmcblk0p5 /tmp/mnt/data_persist relfs rw,noatime 0 0
/dev/sda1 /tmp/mnt/cmuboot vfat rw,sync,noatime 0 0
";

    assert_eq!(
        find_containing_mount(proc_mounts, "/tmp/mnt/cmuboot/boot"),
        Some(("/tmp/mnt/cmuboot".to_string(), MountState::MountedReadWrite))
    );
    assert_eq!(
        find_containing_mount(proc_mounts, "/tmp/unrelated"),
        Some(("/".to_string(), MountState::MountedReadWrite))
    );

    // Case A: Real Stock Mazda 74.00.324A — CMUBOOT locks RO strictly, while /tmp/mnt/data_persist
    // returns EBUSY (sm_svclauncher reflash.log fd) & relfs returns EOPNOTSUPP on FIFREEZE!
    let targets = plan_quiesce_targets(
        Some(proc_mounts),
        Some("/tmp/mnt/cmuboot"),
        "/tmp/mnt/data_persist",
        true,
    );
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].mount_point, "/tmp/mnt/cmuboot");
    assert!(!targets[0].allow_ebusy);
    assert_eq!(targets[1].mount_point, "/tmp/mnt/data_persist");
    assert!(targets[1].allow_ebusy);

    let mut ops_a = MockQuiesceOps::default();
    ops_a
        .ro_results
        .insert("/tmp/mnt/data_persist".to_string(), Err(libc::EBUSY));
    ops_a
        .freeze_results
        .insert("/tmp/mnt/data_persist".to_string(), Err(libc::EOPNOTSUPP));
    let mut rb_a = QuiesceRollbackState::default();
    quiesce_mounts_with_ops(&targets, &mut ops_a, &mut rb_a)
        .expect("stock /tmp/mnt/data_persist EBUSY must succeed after double sync");
    assert_eq!(rb_a.remounted_ro, vec!["/tmp/mnt/cmuboot"]);
    assert!(rb_a.frozen.is_empty());
    assert_eq!(
        ops_a.log,
        vec![
            "sync",
            "remount_ro:/tmp/mnt/cmuboot",
            "remount_ro:/tmp/mnt/data_persist",
            "freeze:/tmp/mnt/data_persist",
            "sync",
            "sync",
        ]
    );
    restore_mounts_with_ops(&mut ops_a, &mut rb_a).unwrap();
    assert_eq!(
        ops_a.log.last().map(String::as_str),
        Some("remount_rw:/tmp/mnt/cmuboot")
    );

    // Case B: FIFREEZE succeeds on busy /tmp/mnt/data_persist -> restore_mounts_with_ops MUST call FITHAW!
    let mut ops_b = MockQuiesceOps::default();
    ops_b
        .ro_results
        .insert("/tmp/mnt/data_persist".to_string(), Err(libc::EBUSY));
    ops_b
        .freeze_results
        .insert("/tmp/mnt/data_persist".to_string(), Ok(()));
    let mut rb_b = QuiesceRollbackState::default();
    quiesce_mounts_with_ops(&targets, &mut ops_b, &mut rb_b).unwrap();
    assert_eq!(rb_b.frozen, vec!["/tmp/mnt/data_persist"]);
    restore_mounts_with_ops(&mut ops_b, &mut rb_b).unwrap();
    assert!(
        ops_b
            .log
            .contains(&"thaw:/tmp/mnt/data_persist".to_string())
    );
    assert!(
        ops_b
            .log
            .contains(&"remount_rw:/tmp/mnt/cmuboot".to_string())
    );
    assert!(rb_b.frozen.is_empty() && rb_b.remounted_ro.is_empty());

    // Case C: CMUBOOT itself returning EBUSY MUST FAIL CLOSED (strict)!
    let mut ops_c = MockQuiesceOps::default();
    ops_c
        .ro_results
        .insert("/tmp/mnt/cmuboot".to_string(), Err(libc::EBUSY));
    let mut rb_c = QuiesceRollbackState::default();
    assert!(matches!(
        quiesce_mounts_with_ops(&targets, &mut ops_c, &mut rb_c),
        Err(PlatformError::StorageQuiesce(_))
    ));

    // Case D: Non-EBUSY error (EPERM) on /tmp/mnt/data_persist MUST FAIL CLOSED AND roll back CMUBOOT RW!
    let mut ops_d = MockQuiesceOps::default();
    ops_d
        .ro_results
        .insert("/tmp/mnt/data_persist".to_string(), Err(libc::EPERM));
    let mut rb_d = QuiesceRollbackState::default();
    assert!(matches!(
        quiesce_mounts_with_ops(&targets, &mut ops_d, &mut rb_d),
        Err(PlatformError::StorageQuiesce(_))
    ));
    assert!(
        ops_d
            .log
            .contains(&"remount_rw:/tmp/mnt/cmuboot".to_string()),
        "failed secondary quiesce must roll back already-RO CMUBOOT"
    );
    assert!(rb_d.remounted_ro.is_empty());

    // Case E: Explicit `--quiesce-mount "$BOOT_DIR"` deduplicates into a single strict CMUBOOT entry!
    let dedup = plan_quiesce_targets(
        Some(proc_mounts),
        Some("/tmp/mnt/cmuboot"),
        "/tmp/mnt/cmuboot",
        true,
    );
    assert_eq!(dedup.len(), 1);
    assert_eq!(dedup[0].mount_point, "/tmp/mnt/cmuboot");
    assert!(!dedup[0].allow_ebusy);

    // Case F: boot_dir residing directly on rootfs `/` must never queue `/` for remount RO!
    let root_only = plan_quiesce_targets(
        Some("rootfs / rootfs rw 0 0\n"),
        Some("/tmp/non-mount-boot-dir"),
        "/tmp/mnt/data_persist",
        true,
    );
    assert!(root_only.is_empty());
}

#[test]
fn sha256_unrolled_matches_fips_180_4_million_a_and_arbitrary_chunks() {
    // Official NIST FIPS 180-4 vector: 1,000,000 repetitions of 'a'
    let million_a = vec![b'a'; 1_000_000];
    let one_shot = Sha256::hash_bytes(&million_a);
    assert_eq!(
        one_shot.to_hex(),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );

    // Prime and unaligned chunk boundaries must match single-shot bit-for-bit.
    for step in [1usize, 7, 63, 64, 65, 1021, 65_537] {
        let mut h = Sha256::new();
        for chunk in million_a.chunks(step) {
            h.update(chunk);
        }
        assert_eq!(h.finalize(), one_shot, "mismatch for chunk size {step}");
    }
}

#[test]
fn staged_execute_boot_verifies_and_stages_external_initramfs_in_glk2() {
    use mzd_boot_kexec::fdt::{read_chosen_bootargs, read_chosen_u32};
    use mzd_carrier::{
        GLK2_INITRD_HEADROOM_BYTES, GLKX_DTB_R2_ABI_MARKER, GLKX_IBC_EMU_ABI_MARKER, IbcEmuMode,
        PHYS_LEGACY_ZIMAGE, PHYS_STAGING, align_up_4096, module_supports_glk2_dtb_r2,
    };

    for (in_place_flag, expected_load_base) in [
        (true, PHYS_STAGING as u32),
        (false, PHYS_LEGACY_ZIMAGE as u32),
    ] {
        let src = TempDir::new(if in_place_flag {
            "staged-ext-ir-inplace-src"
        } else {
            "staged-ext-ir-legacy-src"
        });
        let out = TempDir::new(if in_place_flag {
            "staged-ext-ir-inplace-out"
        } else {
            "staged-ext-ir-legacy-out"
        });

        let mut kexec_bytes = synthetic_glk2_jump_module_bytes(b"JUMP-EXT-IR");
        kexec_bytes.extend_from_slice(GLKX_DTB_R2_ABI_MARKER);
        kexec_bytes.extend_from_slice(GLKX_IBC_EMU_ABI_MARKER);
        assert!(module_supports_glk2_dtb_r2(&kexec_bytes));

        let pure_zimage_len = 8192usize;
        let kernel_bytes = synthetic_zimage_with_end_header(pure_zimage_len, b"");
        let dtb_bytes = build_synthetic_fdt_v17(in_place_flag, false, false);
        let initramfs_bytes = b"\x28\xb5\x2f\xfdZSTD-FASTBOOT-INITRAMFS-PAYLOAD".repeat(256);

        let kexec_src = src.path().join("oc_kexec_jump-hw11.ko");
        let kernel_src = src.path().join("zImage-7.3.7-fastboot");
        let dtb_src = src.path().join("imx6q-mazda-cmu-fastboot.dtb");
        let initramfs_src = src.path().join("guest-initramfs-hw11-fastboot.cpio.zst");
        fs::write(&kexec_src, &kexec_bytes).unwrap();
        fs::write(&kernel_src, &kernel_bytes).unwrap();
        fs::write(&dtb_src, &dtb_bytes).unwrap();
        fs::write(&initramfs_src, &initramfs_bytes).unwrap();

        let packed = pack_boot_dir(&PackOptions {
            out_dir: out.path().to_path_buf(),
            name: "FastBoot Separate Initrd".to_string(),
            board: "mazda-gen1-imx6q".to_string(),
            cmdline: None,
            kexec_mode: Some(KexecMode::Staged),
            safety: SafetyPolicy::default(),
            kexec_module_src: kexec_src,
            kernel_src,
            dtb_src,
            initramfs_src,
            boot_subdir: "boot".to_string(),
            in_place: false,
        })
        .unwrap();

        // 1. Valid 4-payload boot WITH --extra-cmdline stages [zImage | patched_dtb | >=2MiB gap | initramfs]
        //    and sets /chosen/linux,initrd-start & /chosen/linux,initrd-end accurately!
        let mut mock = MockPlatform {
            extra_cmdline: Some("mzd_boot.stock_pid1=1".to_string()),
            ..MockPlatform::with_state_inspection(out.path())
        };
        match execute_boot(out.path(), &packed.manifest_path, "", &mut mock) {
            BootOutcome::Chainloaded {
                report,
                staged_summary: Some(st),
                ..
            } => {
                assert_eq!(report.payloads.len(), 4);
                assert!(
                    report
                        .payloads
                        .iter()
                        .any(|p| p.kind == PayloadKind::Initramfs),
                    "external initramfs MUST be SHA-256 verified and reported"
                );
                assert_eq!(st.in_place_boot, in_place_flag);
                let raw = mock
                    .mock_pinned_v2_payload
                    .as_ref()
                    .expect("pinned GLK2 payload")
                    .as_bytes();
                assert_eq!(raw.len(), st.payload_aligned_bytes);
                assert_eq!(&raw[..pure_zimage_len], kernel_bytes.as_slice());

                // Extract patched appended DTB directly from staged buffer and verify /chosen!
                let dtb_slice = &raw[pure_zimage_len..];
                assert_eq!(&dtb_slice[..4], &FDT_MAGIC);
                let dtb_tot = u32::from_be_bytes(dtb_slice[4..8].try_into().unwrap()) as usize;
                let staged_dtb = &dtb_slice[..dtb_tot];
                let got_start = read_chosen_u32(staged_dtb, "linux,initrd-start")
                    .unwrap()
                    .expect("linux,initrd-start");
                let got_end = read_chosen_u32(staged_dtb, "linux,initrd-end")
                    .unwrap()
                    .expect("linux,initrd-end");
                let got_bootargs = read_chosen_bootargs(staged_dtb)
                    .unwrap()
                    .expect("patched bootargs present");
                assert!(got_bootargs.contains("mzd_boot.stock_pid1=1"));

                let expected_off =
                    align_up_4096(pure_zimage_len + dtb_tot + GLK2_INITRD_HEADROOM_BYTES).unwrap();
                assert_eq!(got_start, expected_load_base + expected_off as u32);
                assert_eq!(got_end, got_start + initramfs_bytes.len() as u32);
                assert_eq!(
                    &raw[expected_off..expected_off + initramfs_bytes.len()],
                    initramfs_bytes.as_slice(),
                    "staged initramfs bytes must match verified archive byte-for-byte"
                );
                // Headroom gap between DTB end and initrd start must be zeroed.
                assert!(
                    raw[pure_zimage_len + dtb_tot..expected_off]
                        .iter()
                        .all(|&b| b == 0)
                );
                // FNV-1a checksum must match oc_kexec_jump.c word-for-word over the full buffer!
                assert_eq!(st.fnv1a, reference_c_fnv1a_words(&raw[..st.payload_bytes]));
            }
            other => panic!("expected Staged Chainloaded with external initramfs, got {other:?}"),
        }

        // 2. --ibc-emu with external initramfs MUST fail closed BEFORE burning a boot attempt!
        let _ = fs::remove_file(state_file_path(out.path()));
        let mut mock_ibc = MockPlatform {
            ibc_emu_mode: IbcEmuMode::Standard,
            ..MockPlatform::default()
        };
        let ibc_out = execute_boot(out.path(), &packed.manifest_path, "", &mut mock_ibc);
        assert!(matches!(
            ibc_out,
            BootOutcome::FallthroughToStock {
                reason: FallthroughReason::KernelStagingFailed(ref msg)
            } if msg.contains("external manifest.initramfs")
        ));
        assert!(!state_file_path(out.path()).exists());

        // 3. Tampered, empty, or missing initramfs MUST fail closed in execute_boot too!
        let packed_initramfs = out.path().join(
            packed
                .manifest
                .initramfs
                .as_ref()
                .expect("initramfs packed")
                .as_str(),
        );
        let mut tampered = fs::read(&packed_initramfs).unwrap();
        tampered[0] ^= 0xff;
        fs::write(&packed_initramfs, &tampered).unwrap();

        let mut mock_bad = MockPlatform::default();
        assert!(matches!(
            execute_boot(out.path(), &packed.manifest_path, "", &mut mock_bad),
            BootOutcome::FallthroughToStock {
                reason: FallthroughReason::Integrity(VerifyError::HashMismatch {
                    kind: PayloadKind::Initramfs,
                    ..
                })
            }
        ));
        assert!(!state_file_path(out.path()).exists());

        fs::write(&packed_initramfs, b"").unwrap();
        let mut mock_empty = MockPlatform::default();
        assert!(matches!(
            execute_boot(out.path(), &packed.manifest_path, "", &mut mock_empty),
            BootOutcome::FallthroughToStock {
                reason: FallthroughReason::Integrity(VerifyError::EmptyPayload {
                    kind: PayloadKind::Initramfs,
                    ..
                })
            }
        ));

        fs::remove_file(&packed_initramfs).unwrap();
        let mut mock_missing = MockPlatform::default();
        assert!(matches!(
            execute_boot(out.path(), &packed.manifest_path, "", &mut mock_missing),
            BootOutcome::FallthroughToStock {
                reason: FallthroughReason::Integrity(VerifyError::Missing {
                    kind: PayloadKind::Initramfs,
                    ..
                })
            }
        ));
    }
}

#[test]
fn glk2_prepare_cached_payload_handles_all_unaligned_seams_and_splices_dtb() {
    use mzd_carrier::{
        MockStagingRegion, plan_staged_payload_from_slices, prepare_cached_stage_payload,
        write_glk2_handoff_header,
    };

    // Exercise every (kernel_staged_len % 4, dtb_len % 4) seam combination + appended DTB splice!
    for k_mod in 0usize..4 {
        for d_mod in 0usize..4 {
            let pure_z_len = 4096 + k_mod;
            let mut old_dtb = FDT_MAGIC.to_vec();
            old_dtb.extend_from_slice(&[0xaa; 37]);
            let kernel = synthetic_zimage_with_end_header(pure_z_len, &old_dtb);

            let mut dtb = FDT_MAGIC.to_vec();
            let extra = 200 + d_mod;
            for i in 0..extra {
                dtb.push((i.wrapping_mul(31) ^ 0x5a) as u8);
            }

            let plan = plan_staged_payload_from_slices(&kernel, &dtb).unwrap();
            assert!(plan.replaced_embedded_dtb);
            assert_eq!(plan.kernel_staged_len, pure_z_len);
            assert_eq!(plan.payload_bytes, pure_z_len + dtb.len());

            let prepared = prepare_cached_stage_payload(kernel.clone(), &dtb, &plan)
                .expect("unaligned seam GLK2 preparation must succeed");
            let mut region = MockStagingRegion::for_header();
            let summary = write_glk2_handoff_header(
                &mut region,
                &plan,
                prepared.fnv1a,
                0x1000_4000,
                prepared.in_place_boot,
                1234,
            )
            .expect("write GLK2 header");

            let mut expected = kernel[..pure_z_len].to_vec();
            expected.extend_from_slice(&dtb);
            let expected_fnv = reference_c_fnv1a_words(&expected);
            assert_eq!(summary.fnv1a, expected_fnv);
            assert_eq!(
                &prepared.buffer.as_bytes()[..expected.len()],
                expected.as_slice()
            );
            let hdr = region.header_v2();
            assert_eq!(
                [hdr[0], hdr[1], hdr[2], hdr[3]],
                [
                    GLK2_MAGIC,
                    expected.len() as u32,
                    expected_fnv,
                    ZIMAGE_MAGIC
                ]
            );
        }
    }
}

#[test]
fn secondary_cpu_offline_guard_offlines_and_rolls_back_cleanly() {
    use mzd_carrier::platform::{
        SecondaryCpuOfflineGuard, discover_secondary_cpu_online_paths, parse_secondary_cpu_id,
    };

    // 1. CPU directory parser strictly excludes cpu0 and non-numeric sysfs entries.
    assert_eq!(parse_secondary_cpu_id("cpu0"), None);
    assert_eq!(parse_secondary_cpu_id("cpu"), None);
    assert_eq!(parse_secondary_cpu_id("cpufreq"), None);
    assert_eq!(parse_secondary_cpu_id("cpuidle"), None);
    assert_eq!(parse_secondary_cpu_id("cpu1a"), None);
    assert_eq!(parse_secondary_cpu_id("cpu1"), Some(1));
    assert_eq!(parse_secondary_cpu_id("cpu2"), Some(2));
    assert_eq!(parse_secondary_cpu_id("cpu10"), Some(10));

    // 2. Missing sysfs dir (single-core / non-hotplug kernel) is a clean no-op.
    let missing = TempDir::new("cpu-sysfs-missing");
    let guard_missing =
        SecondaryCpuOfflineGuard::offline_all(&missing.path().join("nope")).unwrap();
    assert!(guard_missing.offlined_paths().is_empty());

    // 3. Multi-core sysfs: cpu0 untouched, already-offline cpu2 untouched, cpu1 & cpu3
    //    offlined ascending and restored cleanly to "1\n" on Drop!
    let sysfs = TempDir::new("cpu-sysfs-multi");
    for (dir, val) in [
        ("cpu0", Some("1\n")),
        ("cpu1", Some("1\n")),
        ("cpu2", Some("0\n")),
        ("cpu3", Some("1\n")),
        ("cpufreq", None),
    ] {
        let d = sysfs.path().join(dir);
        fs::create_dir_all(&d).unwrap();
        if let Some(v) = val {
            fs::write(d.join("online"), v).unwrap();
        }
    }

    let discovered = discover_secondary_cpu_online_paths(sysfs.path());
    assert_eq!(
        discovered.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );

    {
        let guard = SecondaryCpuOfflineGuard::offline_all(sysfs.path())
            .expect("offlining cpu1 and cpu3 must succeed");
        assert_eq!(guard.offlined_paths().len(), 2);
        assert_eq!(
            fs::read_to_string(sysfs.path().join("cpu0/online")).unwrap(),
            "1\n",
            "boot cpu0 must NEVER be offlined"
        );
        assert_eq!(
            fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
            "0\n"
        );
        assert_eq!(
            fs::read_to_string(sysfs.path().join("cpu2/online")).unwrap(),
            "0\n"
        );
        assert_eq!(
            fs::read_to_string(sysfs.path().join("cpu3/online")).unwrap(),
            "0\n"
        );
    }

    // After Drop: cpu1 & cpu3 restored to "1\n", pre-offline cpu2 remains "0\n"!
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu0/online")).unwrap(),
        "1\n"
    );
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
        "1\n"
    );
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu2/online")).unwrap(),
        "0\n",
        "already-offline cpu2 must NOT be spuriously brought online on rollback"
    );
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu3/online")).unwrap(),
        "1\n"
    );
}

#[cfg(unix)]
#[test]
fn secondary_cpu_offline_guard_fails_closed_and_rolls_back_on_symlink_or_corrupt_node() {
    use mzd_carrier::platform::SecondaryCpuOfflineGuard;
    use std::os::unix::fs::symlink;

    // 1. Symlink at cpu2/online -> fails closed (O_NOFOLLOW), preserves symlink target,
    //    AND automatically restores earlier-offlined cpu1/online back to "1\n"!
    let sysfs = TempDir::new("cpu-sysfs-symlink");
    let outside = TempDir::new("cpu-sysfs-outside");
    let secret = outside.path().join("secret");
    fs::write(&secret, "1\n").unwrap();

    fs::create_dir_all(sysfs.path().join("cpu1")).unwrap();
    fs::create_dir_all(sysfs.path().join("cpu2")).unwrap();
    fs::write(sysfs.path().join("cpu1/online"), "1\n").unwrap();
    symlink(&secret, sysfs.path().join("cpu2/online")).unwrap();

    let err = SecondaryCpuOfflineGuard::offline_all(sysfs.path())
        .expect_err("symlinked cpu2/online MUST fail closed");
    assert!(matches!(err, PlatformError::KexecFailed(_)));
    assert_eq!(
        fs::read_to_string(&secret).unwrap(),
        "1\n",
        "symlink target must never be modified"
    );
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
        "1\n",
        "cpu1 MUST be rolled back online when cpu2 fails"
    );

    // 2. Corrupt cpu2/online value -> fails closed AND rolls back cpu1 online!
    fs::remove_file(sysfs.path().join("cpu2/online")).unwrap();
    fs::write(sysfs.path().join("cpu2/online"), "maybe\n").unwrap();
    let err2 = SecondaryCpuOfflineGuard::offline_all(sysfs.path())
        .expect_err("corrupt cpu2/online MUST fail closed");
    assert!(matches!(err2, PlatformError::KexecFailed(_)));
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
        "1\n"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_kexec_load_module_pins_cpu0_offlines_secondary_and_rolls_back_on_error() {
    use mzd_carrier::{
        ChainloadPlatform, KexecRequest, PlatformConfig, PlatformError, platform::LinuxPlatform,
    };

    let sysfs = TempDir::new("linux-kexec-cpu-rollback");
    fs::create_dir_all(sysfs.path().join("cpu0")).unwrap();
    fs::create_dir_all(sysfs.path().join("cpu1")).unwrap();
    fs::write(sysfs.path().join("cpu0/online"), "1\n").unwrap();
    fs::write(sysfs.path().join("cpu1/online"), "1\n").unwrap();

    let mut before_set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let have_before = unsafe {
        libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut before_set) == 0
    };
    assert!(have_before, "sched_getaffinity should succeed on Linux");

    let mut plat = LinuxPlatform::new(PlatformConfig {
        cpu_sysfs_dir: sysfs.path().to_path_buf(),
        proc_dir: sysfs.path().join("empty-proc"),
        ..PlatformConfig::default()
    });
    let dummy_path = sysfs.path().join("dummy.ko");
    let res = plat.kexec_load_module(&KexecRequest {
        module_bytes: b"\x7fELFnot-a-real-ko",
        module_path: &dummy_path,
        kernel_path: &dummy_path,
        dtb_path: &dummy_path,
        initramfs_path: Some(&dummy_path),
        cmdline: None,
        module_params: "",
    });
    assert!(
        matches!(res, Err(PlatformError::KexecFailed(_))),
        "invalid ELF module must return KexecFailed, got {res:?}"
    );

    // Rollback invariants: cpu1/online restored to "1\n" AND CPU affinity restored!
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
        "1\n",
        "cpu1/online MUST be restored to 1 after SYS_init_module fails"
    );
    let mut after_set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe {
            libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut after_set)
        },
        0
    );
    for cpu in 0..64 {
        let b = unsafe { libc::CPU_ISSET(cpu, &before_set) };
        let a = unsafe { libc::CPU_ISSET(cpu, &after_set) };
        assert_eq!(
            a, b,
            "CPU {cpu} affinity bit must be restored after kexec failure"
        );
    }
}

#[cfg(unix)]
#[test]
fn pu_client_quiesce_guard_stops_galcore_and_vpu_clients_and_resumes_on_drop() {
    use mzd_carrier::platform::{
        ProcessQuiesceOps, PuClientQuiesceGuard, discover_pu_client_pids,
        is_pid_fully_stopped_or_gone, is_pu_device_path, parse_proc_stat_state,
    };
    use std::cell::RefCell;
    use std::os::unix::fs::symlink;
    use std::rc::Rc;

    // 1. Device path matcher accepts ONLY i.MX6 PU-domain devices (never fb0/spi/vim_app).
    assert!(is_pu_device_path("/dev/galcore"));
    assert!(is_pu_device_path("/dev/galcore0"));
    assert!(is_pu_device_path("/dev/graphics/galcore"));
    assert!(is_pu_device_path("/dev/mxc_vpu"));
    assert!(is_pu_device_path("/dev/mxc_vpu (deleted)"));
    assert!(!is_pu_device_path("/dev/galcore_fake"));
    assert!(!is_pu_device_path("/dev/fb0"));
    assert!(!is_pu_device_path("/dev/mxc_ipu"));
    assert!(!is_pu_device_path("/dev/spidev0.0"));
    assert!(!is_pu_device_path("/usr/lib/libGAL.so"));

    // 2. /proc/<pid>/stat parser handles spaces and nested parentheses inside comm safely.
    assert_eq!(
        parse_proc_stat_state("304 (jciNativegui) S 1 304 304 0 -1"),
        Some('S')
    );
    assert_eq!(
        parse_proc_stat_state("713 (opera (render) proc) R 1 713 713"),
        Some('R')
    );
    assert_eq!(parse_proc_stat_state("900 (tranlogo) T 1 900"), Some('T'));
    assert_eq!(parse_proc_stat_state("malformed"), None);

    // 3. Mock /proc tree with diverse processes:
    //    - pid 1 (init) holding /dev/galcore -> MUST NEVER be stopped!
    //    - pid 50 (self) holding /dev/galcore -> excluded!
    //    - pid 114 (vim_app) holding /dev/spidev0.0 -> MUST NEVER be stopped (DO_WDI)!
    //    - pid 304 (jciNativegui) holding /dev/galcore -> MUST be stopped & resumed!
    //    - pid 410 (already_stopped) in 'T' state holding /dev/galcore -> skipped!
    //    - pid 520 (vpu_client) with /dev/mxc_vpu only in maps -> MUST be stopped & resumed!
    //    - pid 600 (exiting_race) returns ESRCH on sigstop -> ignored, not in rollback!
    let proc = TempDir::new("mock-proc-pu-quiesce");
    let make_proc =
        |pid: u32, name: &str, state: char, fd_target: Option<&str>, maps: Option<&str>| {
            let pdir = proc.path().join(pid.to_string());
            fs::create_dir_all(pdir.join("fd")).unwrap();
            fs::create_dir_all(pdir.join("task").join(pid.to_string())).unwrap();
            let stat_line = format!("{pid} ({name}) {state} 1 {pid} {pid} 0 -1\n");
            fs::write(pdir.join("stat"), &stat_line).unwrap();
            fs::write(
                pdir.join("task").join(pid.to_string()).join("stat"),
                &stat_line,
            )
            .unwrap();
            if let Some(target) = fd_target {
                symlink(target, pdir.join("fd/3")).unwrap();
            }
            if let Some(m) = maps {
                fs::write(pdir.join("maps"), m).unwrap();
            }
        };

    make_proc(1, "init_cmu", 'S', Some("/dev/galcore"), None);
    make_proc(50, "mzd-carrier", 'R', Some("/dev/galcore"), None);
    make_proc(114, "vim_app", 'S', Some("/dev/spidev0.0"), None);
    make_proc(304, "jciNativegui", 'R', Some("/dev/galcore"), None);
    make_proc(410, "paused_ui", 'T', Some("/dev/galcore"), None);
    make_proc(
        520,
        "vpu_dec",
        'S',
        Some("/dev/null"),
        Some("70000000-70010000 rw-s 00000000 00:05 42                  /dev/mxc_vpu (deleted)\n"),
    );
    make_proc(600, "racy_logo", 'R', Some("/dev/graphics/galcore"), None);

    assert_eq!(
        discover_pu_client_pids(proc.path(), &[50]),
        vec![304, 520, 600]
    );
    assert!(!is_pid_fully_stopped_or_gone(proc.path(), 304));
    assert!(is_pid_fully_stopped_or_gone(proc.path(), 410));

    #[derive(Default)]
    struct MockProcState {
        stopped: Vec<u32>,
        continued: Vec<u32>,
        slept_ms: Vec<u64>,
    }
    struct MockProcOps {
        proc_dir: PathBuf,
        state: Rc<RefCell<MockProcState>>,
    }
    impl ProcessQuiesceOps for MockProcOps {
        fn sigstop(&mut self, pid: u32) -> std::io::Result<bool> {
            if pid == 600 {
                // Simulate process exiting (ESRCH) right before SIGSTOP delivery.
                return Ok(false);
            }
            self.state.borrow_mut().stopped.push(pid);
            // Transition mock /proc/<pid>/stat + task/<pid>/stat into 'T' state.
            let pdir = self.proc_dir.join(pid.to_string());
            let stat_line = format!("{pid} (stopped) T 1 {pid} {pid} 0 -1\n");
            let _ = fs::write(pdir.join("stat"), &stat_line);
            let _ = fs::write(
                pdir.join("task").join(pid.to_string()).join("stat"),
                &stat_line,
            );
            Ok(true)
        }
        fn sigcont(&mut self, pid: u32) {
            self.state.borrow_mut().continued.push(pid);
        }
        fn sleep_ms(&mut self, ms: u64) {
            self.state.borrow_mut().slept_ms.push(ms);
        }
    }

    let state = Rc::new(RefCell::new(MockProcState::default()));
    {
        let guard = PuClientQuiesceGuard::quiesce(
            proc.path(),
            &[50],
            MockProcOps {
                proc_dir: proc.path().to_path_buf(),
                state: Rc::clone(&state),
            },
        );
        assert_eq!(guard.stopped_pids(), &[304, 520]);
        assert!(is_pid_fully_stopped_or_gone(proc.path(), 304));
        assert!(is_pid_fully_stopped_or_gone(proc.path(), 520));
        // Confirm drain sleep occurred once when PU clients were stopped.
        assert_eq!(state.borrow().slept_ms, vec![150]);
        assert!(state.borrow().continued.is_empty());
    }
    // On Drop: resumed in reverse order, never touched pid 1, 50, 114, 410, or 600!
    assert_eq!(state.borrow().stopped, vec![304, 520]);
    assert_eq!(state.borrow().continued, vec![520, 304]);

    // 4. Fast path when NO PU clients exist: 0 signals, 0 ms sleep!
    let empty_proc = TempDir::new("mock-proc-empty");
    let empty_state = Rc::new(RefCell::new(MockProcState::default()));
    {
        let guard = PuClientQuiesceGuard::quiesce(
            empty_proc.path(),
            &[50],
            MockProcOps {
                proc_dir: empty_proc.path().to_path_buf(),
                state: Rc::clone(&empty_state),
            },
        );
        assert!(guard.stopped_pids().is_empty());
    }
    assert!(empty_state.borrow().stopped.is_empty());
    assert!(empty_state.borrow().continued.is_empty());
    assert!(empty_state.borrow().slept_ms.is_empty());
}

// ── Milestone #2 Phase 1 (#45): GLK2 Cached Staging, FDT In-Place, & GLV1 Vault ──

/// Build a spec-compliant FDT v17 binary for testing `dtb_has_chosen_property` and `GLK2`.
fn build_synthetic_fdt_v17(
    include_inplace_in_chosen: bool,
    include_inplace_in_other_node: bool,
    include_inplace_in_chosen_subnode: bool,
) -> Vec<u8> {
    const FDT_BEGIN_NODE: u32 = 1;
    const FDT_END_NODE: u32 = 2;
    const FDT_PROP: u32 = 3;
    const FDT_END: u32 = 9;

    let mut strings = Vec::<u8>::new();
    let mut add_str = |s: &str| -> u32 {
        let off = strings.len() as u32;
        strings.extend_from_slice(s.as_bytes());
        strings.push(0);
        off
    };
    let bootargs_off = add_str("bootargs");
    let inplace_off = add_str("greenlight,inplace-zreladdr");

    let mut st = Vec::<u8>::new();
    let push_be32 = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_be_bytes());
    let push_begin = |v: &mut Vec<u8>, name: &str| {
        push_be32(v, FDT_BEGIN_NODE);
        v.extend_from_slice(name.as_bytes());
        v.push(0);
        while !v.len().is_multiple_of(4) {
            v.push(0);
        }
    };
    let push_prop = |v: &mut Vec<u8>, nameoff: u32, data: &[u8]| {
        push_be32(v, FDT_PROP);
        push_be32(v, data.len() as u32);
        push_be32(v, nameoff);
        v.extend_from_slice(data);
        while !v.len().is_multiple_of(4) {
            v.push(0);
        }
    };

    // Root node "/"
    push_begin(&mut st, "");
    // Sibling node "/other"
    push_begin(&mut st, "other");
    if include_inplace_in_other_node {
        push_prop(&mut st, inplace_off, &[]);
    }
    push_be32(&mut st, FDT_END_NODE);

    // "/chosen"
    push_begin(&mut st, "chosen");
    push_prop(&mut st, bootargs_off, b"console=ttymxc1,115200\0");
    if include_inplace_in_chosen {
        push_prop(&mut st, inplace_off, &[]);
    }
    if include_inplace_in_chosen_subnode {
        push_begin(&mut st, "sub");
        push_prop(&mut st, inplace_off, &[]);
        push_be32(&mut st, FDT_END_NODE);
    }
    push_be32(&mut st, FDT_END_NODE);

    // End root + FDT_END
    push_be32(&mut st, FDT_END_NODE);
    push_be32(&mut st, FDT_END);

    // Empty memreserve terminator (16 bytes of 0) right after 40-byte header
    let off_mem_rsvmap: u32 = 40;
    let off_struct: u32 = 40 + 16;
    let size_struct: u32 = st.len() as u32;
    let off_strings: u32 = off_struct + size_struct;
    let size_strings: u32 = strings.len() as u32;
    let totalsize: u32 = off_strings + size_strings;

    let mut fdt = Vec::with_capacity(totalsize as usize);
    fdt.extend_from_slice(&FDT_MAGIC);
    push_be32(&mut fdt, totalsize);
    push_be32(&mut fdt, off_struct);
    push_be32(&mut fdt, off_strings);
    push_be32(&mut fdt, off_mem_rsvmap);
    push_be32(&mut fdt, 17); // version
    push_be32(&mut fdt, 16); // last_comp_version
    push_be32(&mut fdt, 0); // boot_cpuid_phys
    push_be32(&mut fdt, size_strings);
    push_be32(&mut fdt, size_struct);
    fdt.extend_from_slice(&[0u8; 16]); // memreserve terminator
    fdt.extend_from_slice(&st);
    fdt.extend_from_slice(&strings);
    fdt
}

fn synthetic_glk2_jump_module_bytes(tag: &[u8]) -> Vec<u8> {
    let mut v = synthetic_kexec_bytes(tag);
    v.extend_from_slice(mzd_carrier::GLKX_V2_ABI_MARKER);
    v
}

fn encode_glp1_frame(json: &str, schema: u32, gen_num: u64, ts: u64) -> Vec<u8> {
    let body = json.as_bytes();
    let canonical = format!(
        "GLP1 schema={schema} gen={gen_num} ts={ts} len={}\n",
        body.len()
    );
    let mut crc_buf = Vec::with_capacity(canonical.len() + body.len());
    crc_buf.extend_from_slice(canonical.as_bytes());
    crc_buf.extend_from_slice(body);
    let crc = mzd_carrier::crc32_ieee(&crc_buf);
    let mut out = format!(
        "GLP1 crc32={crc:08x} schema={schema} gen={gen_num} ts={ts} len={}\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn b64_encode_test(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i];
        let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < input.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

#[test]
fn dtb_chosen_property_walker_handles_valid_missing_wrong_node_and_malformed_fdt() {
    use mzd_carrier::{DTB_INPLACE_ZRELADDR_PROP, dtb_has_chosen_property};

    let with_chosen = build_synthetic_fdt_v17(true, false, false);
    assert!(dtb_has_chosen_property(
        &with_chosen,
        DTB_INPLACE_ZRELADDR_PROP
    ));
    assert!(dtb_has_chosen_property(&with_chosen, "bootargs"));
    assert!(!dtb_has_chosen_property(&with_chosen, "nonexistent,prop"));

    let missing = build_synthetic_fdt_v17(false, false, false);
    assert!(!dtb_has_chosen_property(
        &missing,
        DTB_INPLACE_ZRELADDR_PROP
    ));

    // Must NOT match property placed on a sibling node (/other) or deeper subnode (/chosen/sub)!
    let wrong_node = build_synthetic_fdt_v17(false, true, false);
    assert!(!dtb_has_chosen_property(
        &wrong_node,
        DTB_INPLACE_ZRELADDR_PROP
    ));

    let subnode_only = build_synthetic_fdt_v17(false, false, true);
    assert!(!dtb_has_chosen_property(
        &subnode_only,
        DTB_INPLACE_ZRELADDR_PROP
    ));

    // Malformed / truncated / garbage DTBs must fail closed (false, never panic).
    assert!(!dtb_has_chosen_property(&[], DTB_INPLACE_ZRELADDR_PROP));
    assert!(!dtb_has_chosen_property(
        &with_chosen[..20],
        DTB_INPLACE_ZRELADDR_PROP
    ));
    assert!(!dtb_has_chosen_property(
        &with_chosen[..with_chosen.len() - 5],
        DTB_INPLACE_ZRELADDR_PROP
    ));
    let mut bad_magic = with_chosen.clone();
    bad_magic[0] = 0x00;
    assert!(!dtb_has_chosen_property(
        &bad_magic,
        DTB_INPLACE_ZRELADDR_PROP
    ));
}

#[test]
fn glk2_cached_staging_end_to_end_inplace_and_legacy_v1_fallback() {
    use mzd_carrier::{
        Fnv1a32Words, GLK2_MAGIC, GLKX_FLAG_INPLACE_BOOT, compute_glk2_header_check,
        module_supports_glk2_cached,
    };

    // Build a realistic zImage with a stale appended DTB that MUST be spliced out!
    let mut pure_zimage = synthetic_zimage_bytes(b"GLK2-ZIMAGE-7.3.7-");
    let zsz = pure_zimage.len() as u32;
    pure_zimage[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    pure_zimage[0x2c..0x30].copy_from_slice(&zsz.to_le_bytes());
    let mut kernel_with_stale_dtb = pure_zimage.clone();
    kernel_with_stale_dtb.extend_from_slice(&synthetic_dtb_bytes(b"STALE-OLD-DTB"));

    let dtb_inplace = build_synthetic_fdt_v17(true, false, false);
    let dtb_legacy = build_synthetic_fdt_v17(false, false, false);
    let initramfs = synthetic_initramfs_bytes(b"GLK2-INITRAMFS");

    let ko_v2 = synthetic_glk2_jump_module_bytes(b"OC-KEXEC-JUMP-V2-");
    let ko_v1 = synthetic_kexec_bytes(b"OC-KEXEC-JUMP-V1-LEGACY");
    assert!(module_supports_glk2_cached(&ko_v2));
    assert!(!module_supports_glk2_cached(&ko_v1));

    // Compute independent expected FNV-1a over pure_zimage || dtb_inplace || zero_pad(32B)
    let mut expected_buf = pure_zimage.clone();
    expected_buf.extend_from_slice(&dtb_inplace);
    let aligned_len = align_up_32(expected_buf.len()).unwrap();
    expected_buf.resize(aligned_len, 0);
    let mut expected_fnv = Fnv1a32Words::new();
    for chunk in expected_buf.as_chunks::<4>().0 {
        expected_fnv.update_word(u32::from_le_bytes(*chunk));
    }
    let expected_fnv = expected_fnv.finalize();

    // Case 1: v2 GLK2 module + FDT with /chosen/greenlight,inplace-zreladdr -> cached_v2=true, inplace=true!
    let run_case = |prefix: &str, ko: &[u8], dtb: &[u8]| -> (BootOutcome, MockPlatform) {
        let out_dir = TempDir::new(prefix);
        let src_dir = TempDir::new(&format!("{prefix}-src"));
        let ko_path = src_dir.path().join("oc_kexec_jump.ko");
        let k_path = src_dir.path().join("zImage-7.3.7-greenlight");
        let d_path = src_dir.path().join("imx6q-mazda-cmu.dtb");
        let i_path = src_dir.path().join("initramfs.cpio");
        fs::write(&ko_path, ko).unwrap();
        fs::write(&k_path, &kernel_with_stale_dtb).unwrap();
        fs::write(&d_path, dtb).unwrap();
        fs::write(&i_path, &initramfs).unwrap();

        let packed = pack_boot_dir(&PackOptions {
            out_dir: out_dir.path().to_path_buf(),
            name: "Greenlight OS v1.1".to_string(),
            board: "mazda-gen1-imx6q".to_string(),
            cmdline: None,
            kexec_mode: Some(KexecMode::Staged),
            safety: SafetyPolicy::default(),
            kexec_module_src: ko_path,
            kernel_src: k_path,
            dtb_src: d_path,
            initramfs_src: PathBuf::new(),
            boot_subdir: "boot".to_string(),
            in_place: false,
        })
        .unwrap();

        let mut plat = MockPlatform::default();
        let outcome = execute_boot(out_dir.path(), &packed.manifest_path, "", &mut plat);
        (outcome, plat)
    };

    let (out1, plat1) = run_case("glk2-inplace", &ko_v2, &dtb_inplace);
    let summary1 = match out1 {
        BootOutcome::Chainloaded {
            staged_summary: Some(s),
            ..
        } => s,
        other => panic!("expected Chainloaded with StagedSummary, got {other:?}"),
    };
    assert!(summary1.cached_v2);
    assert!(summary1.in_place_boot);
    assert!(summary1.replaced_embedded_dtb);
    assert_eq!(summary1.fnv1a, expected_fnv);
    assert_eq!(
        summary1.payload_bytes,
        pure_zimage.len() + dtb_inplace.len()
    );
    assert!(
        plat1.v2_payload_live_at_kexec,
        "pinned GLK2 userspace payload MUST remain alive across SYS_init_module!"
    );
    assert!(plat1.events.iter().any(|e| matches!(
        e,
        PlatformEvent::StageKernelCachedV2 {
            in_place_boot: true,
            ..
        }
    )));
    let hdr1 = plat1.mock_ddr3.as_ref().unwrap().header_v2();
    assert_eq!(hdr1[0], GLK2_MAGIC);
    assert_eq!(hdr1[1], summary1.payload_bytes as u32);
    assert_eq!(hdr1[2], expected_fnv);
    assert_eq!(hdr1[3], ZIMAGE_MAGIC);
    assert_ne!(hdr1[4], 0);
    assert_eq!(hdr1[5], GLKX_FLAG_INPLACE_BOOT);
    assert_eq!(hdr1[6], std::process::id());
    assert_eq!(
        hdr1[7],
        compute_glk2_header_check([
            hdr1[0], hdr1[1], hdr1[2], hdr1[3], hdr1[4], hdr1[5], hdr1[6]
        ])
    );
    // Exact spliced payload bytes live in pinned userspace buffer!
    assert_eq!(
        plat1.mock_pinned_v2_payload.as_ref().unwrap().as_bytes(),
        expected_buf.as_slice()
    );

    // Case 2: v2 GLK2 module + older DTB without greenlight,inplace-zreladdr -> cached_v2=true, inplace=false!
    let (out2, plat2) = run_case("glk2-no-inplace", &ko_v2, &dtb_legacy);
    let summary2 = match out2 {
        BootOutcome::Chainloaded {
            staged_summary: Some(s),
            ..
        } => s,
        other => panic!("expected Chainloaded, got {other:?}"),
    };
    assert!(summary2.cached_v2);
    assert!(!summary2.in_place_boot);
    let hdr2 = plat2.mock_ddr3.as_ref().unwrap().header_v2();
    assert_eq!(hdr2[0], GLK2_MAGIC);
    assert_eq!(
        hdr2[5], 0,
        "GLKX_FLAG_INPLACE_BOOT must NOT be set on legacy DTB"
    );

    // Case 3: GLK2 is now the ONLY staging path even if a synthetic test .ko omits glkx_abi=v2_cached\0
    // (real silicon v1 .ko safely rejects GLK2_MAGIC with -EINVAL and falls through to Stock Mazda).
    let (out3, plat3) = run_case("glk2-unmarked-ko", &ko_v1, &dtb_inplace);
    let summary3 = match out3 {
        BootOutcome::Chainloaded {
            staged_summary: Some(s),
            ..
        } => s,
        other => panic!("expected Chainloaded, got {other:?}"),
    };
    assert!(summary3.cached_v2);
    assert!(summary3.in_place_boot);
    assert_eq!(plat3.mock_ddr3.as_ref().unwrap().header_v2()[0], GLK2_MAGIC);
    assert!(
        plat3
            .events
            .iter()
            .any(|e| matches!(e, PlatformEvent::StageKernelCachedV2 { .. }))
    );
}

#[test]
fn glk2_cached_staging_rollback_clears_header_unpins_payload_and_scrubs_vault() {
    use mzd_carrier::{DEFAULT_VAULT_CACHE_FILENAME, VaultBundle, VaultEntry, VaultEntryKind};

    let make_boot_dir = |prefix: &str| -> (TempDir, PathBuf) {
        let out_dir = TempDir::new(prefix);
        let src_dir = TempDir::new(&format!("{prefix}-src"));
        let ko_path = src_dir.path().join("oc_kexec_jump.ko");
        let k_path = src_dir.path().join("zImage-7.3.7-greenlight");
        let d_path = src_dir.path().join("imx6q-mazda-cmu.dtb");
        let i_path = src_dir.path().join("initramfs.cpio");
        fs::write(&ko_path, synthetic_glk2_jump_module_bytes(b"GLK2-ROLLBACK")).unwrap();
        fs::write(&k_path, synthetic_zimage_bytes(b"GLK2-ROLLBACK-K")).unwrap();
        fs::write(&d_path, build_synthetic_fdt_v17(true, false, false)).unwrap();
        fs::write(&i_path, synthetic_initramfs_bytes(b"GLK2-ROLLBACK-I")).unwrap();

        let packed = pack_boot_dir(&PackOptions {
            out_dir: out_dir.path().to_path_buf(),
            name: "Greenlight Rollback".to_string(),
            board: "mazda-gen1-imx6q".to_string(),
            cmdline: None,
            kexec_mode: Some(KexecMode::Staged),
            safety: SafetyPolicy::default(),
            kexec_module_src: ko_path,
            kernel_src: k_path,
            dtb_src: d_path,
            initramfs_src: i_path,
            boot_subdir: "boot".to_string(),
            in_place: false,
        })
        .unwrap();

        let vault = VaultBundle {
            entries: vec![VaultEntry {
                kind: VaultEntryKind::WiFiPsk,
                mode: 0o600,
                rel_path: String::new(),
                data: b"GreenlightSecret1234!".to_vec(),
            }],
        };
        fs::write(
            out_dir.path().join(DEFAULT_VAULT_CACHE_FILENAME),
            vault.encode().unwrap(),
        )
        .unwrap();
        (out_dir, packed.manifest_path)
    };

    // 1. Late Reverse right after GLK2 staging & vault staging (Step 6b)
    let (dir1, man1) = make_boot_dir("glk2-late-rev");
    let mut plat1 = MockPlatform {
        reverse_sequence: VecDeque::from([Ok(false), Ok(false), Ok(true)]),
        ..MockPlatform::default()
    };
    let res1 = execute_boot(dir1.path(), &man1, "", &mut plat1);
    assert!(matches!(
        res1,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));
    assert_eq!(plat1.mock_ddr3.as_ref().unwrap().header_v2(), [0u32; 8]);
    assert!(plat1.mock_pinned_v2_payload.is_none());
    assert!(plat1.mock_vault_blob.is_none());
    assert!(plat1.events.contains(&PlatformEvent::ClearStagedVault));
    assert!(plat1.events.contains(&PlatformEvent::ClearStagedKernel));
    assert!(plat1.events.contains(&PlatformEvent::RestoreStorage));

    // 2. SYS_init_module failure at Step 7
    let (dir2, man2) = make_boot_dir("glk2-kexec-err");
    let mut plat2 = MockPlatform {
        kexec_result: Err(PlatformError::KexecFailed("simulated EFAULT".to_string())),
        ..MockPlatform::default()
    };
    let res2 = execute_boot(dir2.path(), &man2, "", &mut plat2);
    assert!(matches!(
        res2,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KexecFailed(_)
        }
    ));
    assert!(plat2.v2_payload_live_at_kexec);
    assert_eq!(plat2.mock_ddr3.as_ref().unwrap().header_v2(), [0u32; 8]);
    assert!(plat2.mock_pinned_v2_payload.is_none());
    assert!(plat2.mock_vault_blob.is_none());
    assert!(plat2.events.contains(&PlatformEvent::ClearStagedVault));
    assert!(plat2.events.contains(&PlatformEvent::ClearStagedKernel));
    assert!(plat2.events.contains(&PlatformEvent::RestoreStorage));
}

#[test]
fn vault_glv1_roundtrip_crc_tamper_overflow_and_path_traversal() {
    use mzd_carrier::{
        MAX_VAULT_HANDOFF_BYTES, VaultBundle, VaultEntry, VaultEntryKind, VaultHandoffError,
    };

    let bundle = VaultBundle {
        entries: vec![
            VaultEntry {
                kind: VaultEntryKind::WiFiPsk,
                mode: 0o600,
                rel_path: String::new(),
                data: b"MazdaCarPlayPSK2026!".to_vec(),
            },
            VaultEntry {
                kind: VaultEntryKind::Timezone,
                mode: 0o644,
                rel_path: String::new(),
                data: b"CST6CDT,M3.2.0,M11.1.0".to_vec(),
            },
            VaultEntry {
                kind: VaultEntryKind::LastBtMac,
                mode: 0o644,
                rel_path: String::new(),
                data: b"AA:BB:CC:DD:EE:FF".to_vec(),
            },
            VaultEntry {
                kind: VaultEntryKind::BluezFile,
                mode: 0o600,
                rel_path: "11:22:33:44:55:66/AA:BB:CC:DD:EE:FF/info".to_string(),
                data: b"[LinkKey]\nKey=0123456789ABCDEF0123456789ABCDEF\n".to_vec(),
            },
            VaultEntry {
                kind: VaultEntryKind::CarPlayHomeKitFile,
                mode: 0o600,
                rel_path: "pairings/controller-1.bin".to_string(),
                data: vec![0x42; 64],
            },
        ],
    };

    let wire = bundle.encode().expect("valid bundle encodes within 8 KiB");
    assert!(wire.len() <= MAX_VAULT_HANDOFF_BYTES);

    // Padded 8 KiB RAM slot round-trips identically
    let mut slot = vec![0u8; MAX_VAULT_HANDOFF_BYTES];
    slot[..wire.len()].copy_from_slice(&wire);
    let decoded = VaultBundle::decode(&slot).expect("decode valid GLV1 slot");
    assert_eq!(decoded.entries.len(), 5);
    assert_eq!(decoded.entries[0].data, b"MazdaCarPlayPSK2026!");
    assert_eq!(
        decoded.entries[3].rel_path,
        "11:22:33:44:55:66/AA:BB:CC:DD:EE:FF/info"
    );

    // Empty all-zero slot -> EmptySlot
    assert!(matches!(
        VaultBundle::decode(&[0u8; MAX_VAULT_HANDOFF_BYTES]),
        Err(VaultHandoffError::EmptySlot)
    ));

    // Single-bit flip in payload -> CrcMismatch
    let mut flipped = wire.clone();
    let last = flipped.len() - 1;
    flipped[last] ^= 0x01;
    assert!(matches!(
        VaultBundle::decode(&flipped),
        Err(VaultHandoffError::CrcMismatch { .. })
    ));

    // Bad magic -> InvalidMagic
    let mut bad_magic = wire.clone();
    bad_magic[0] = b'X';
    assert!(matches!(
        VaultBundle::decode(&bad_magic),
        Err(VaultHandoffError::InvalidMagic(_))
    ));

    // Bad version -> UnsupportedVersion
    let mut bad_ver = wire.clone();
    bad_ver[4] = 99;
    assert!(matches!(
        VaultBundle::decode(&bad_ver),
        Err(VaultHandoffError::UnsupportedVersion(99))
    ));

    // >8 KiB overflow rejected cleanly
    let huge = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::CarPlayHomeKitFile,
            mode: 0o600,
            rel_path: "huge.bin".to_string(),
            data: vec![0xaa; MAX_VAULT_HANDOFF_BYTES],
        }],
    };
    assert!(matches!(
        huge.encode(),
        Err(VaultHandoffError::Overflow { .. })
    ));

    // Path traversal & invalid PSK/MAC rejected
    for bad_path in ["../escape", "/etc/passwd", "a/../b", ""] {
        let bad = VaultBundle {
            entries: vec![VaultEntry {
                kind: VaultEntryKind::BluezFile,
                mode: 0o600,
                rel_path: bad_path.to_string(),
                data: b"x".to_vec(),
            }],
        };
        assert!(
            matches!(bad.encode(), Err(VaultHandoffError::InvalidEntry(_))),
            "bad path {bad_path:?} MUST be rejected"
        );
    }
    let bad_psk = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::WiFiPsk,
            mode: 0o600,
            rel_path: String::new(),
            data: b"short".to_vec(),
        }],
    };
    assert!(matches!(
        bad_psk.encode(),
        Err(VaultHandoffError::InvalidEntry(_))
    ));
    let bad_mac = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::LastBtMac,
            mode: 0o644,
            rel_path: String::new(),
            data: b"not-a-mac".to_vec(),
        }],
    };
    assert!(matches!(
        bad_mac.encode(),
        Err(VaultHandoffError::InvalidEntry(_))
    ));
}

#[cfg(unix)]
#[test]
fn vault_collect_from_gl_data_glp1_with_bak_fallback_and_cli_pack_unpack_scrub_e2e() {
    use mzd_carrier::{MAX_VAULT_HANDOFF_BYTES, crc32_ieee, write_vault_handoff_mem};
    use std::os::unix::fs::PermissionsExt;

    let work = TempDir::new("vault-cli-e2e");
    let data_dir = work.path().join("gl-data/greenlight-data");
    let vaults_dir = data_dir.join("vaults");
    fs::create_dir_all(&vaults_dir).unwrap();

    // 1. settings.glp with timezone
    let settings_json =
        r#"{"schema_version":1,"timezone":"CST6CDT,M3.2.0,M11.1.0","theme":"dark"}"#;
    fs::write(
        data_dir.join("settings.glp"),
        encode_glp1_frame(settings_json, 1, 2, 1765000000),
    )
    .unwrap();

    // 2. carplay_pairings.glp with wifi_wpa2_passphrase & bt_mac
    let pairings_json = r#"{"wifi_wpa2_passphrase":"GreenlightFastBoot2026!","devices":[{"bt_mac":"aa:bb:cc:dd:ee:ff"}]}"#;
    fs::write(
        data_dir.join("carplay_pairings.glp"),
        encode_glp1_frame(pairings_json, 1, 3, 1765000001),
    )
    .unwrap();

    // 3. vaults/bluez.vault CORRUPTED primary -> MUST recover seamlessly from bluez.vault.bak!
    let bz_bytes = b"[General]\nName=iPhone 17\n[LinkKey]\nKey=AABBCCDDEEFF00112233445566778899\n";
    let bz_crc = crc32_ieee(bz_bytes);
    let bz_json = format!(
        r#"{{"vault_name":"bluez","content_crc32":0,"total_raw_bytes":{},"files":[{{"rel_path":"11:22:33:44:55:66/AA:BB:CC:DD:EE:FF/info","mode":384,"size_bytes":{},"crc32":{},"data_b64":"{}"}}]}}"#,
        bz_bytes.len(),
        bz_bytes.len(),
        bz_crc,
        b64_encode_test(bz_bytes)
    );
    fs::write(
        vaults_dir.join("bluez.vault"),
        b"CORRUPT-PRIMARY-TORN-WRITE",
    )
    .unwrap();
    fs::write(
        vaults_dir.join("bluez.vault.bak"),
        encode_glp1_frame(&bz_json, 1, 4, 1765000002),
    )
    .unwrap();

    // 4. vaults/carplay-homekit.vault
    let hk_bytes = b"homekit-ltpk-ed25519-secret-material";
    let hk_crc = crc32_ieee(hk_bytes);
    let hk_json = format!(
        r#"{{"vault_name":"carplay-homekit","content_crc32":0,"total_raw_bytes":{},"files":[{{"rel_path":"accessory.key","mode":384,"size_bytes":{},"crc32":{},"data_b64":"{}"}}]}}"#,
        hk_bytes.len(),
        hk_bytes.len(),
        hk_crc,
        b64_encode_test(hk_bytes)
    );
    fs::write(
        vaults_dir.join("carplay-homekit.vault"),
        encode_glp1_frame(&hk_json, 1, 5, 1765000003),
    )
    .unwrap();

    // 5. Run real CLI `mzd-carrier vault-pack --data-dir ... --out ...`
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let vault_out = work.path().join("cmuboot/mzd-vault.bin");
    fs::create_dir_all(vault_out.parent().unwrap()).unwrap();
    let pack_out = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            work.path().join("gl-data").to_str().unwrap(),
            "--out",
            vault_out.to_str().unwrap(),
        ])
        .output()
        .expect("run vault-pack");
    assert!(
        pack_out.status.success(),
        "vault-pack failed: stdout={} stderr={}",
        String::from_utf8_lossy(&pack_out.stdout),
        String::from_utf8_lossy(&pack_out.stderr)
    );
    let pack_stdout = String::from_utf8_lossy(&pack_out.stdout);
    assert!(pack_stdout.contains("VAULT_PACK_OK:"));
    assert!(pack_stdout.contains("entries=5"));
    let blob = fs::read(&vault_out).unwrap();
    assert!(blob.len() <= MAX_VAULT_HANDOFF_BYTES);
    assert_eq!(
        fs::metadata(&vault_out).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // 6. Stage blob into 8 KiB backing file (simulating physical DDR3 0x37ff2000)
    let backing = work.path().join("ddr3-vault.bin");
    fs::write(&backing, vec![0u8; MAX_VAULT_HANDOFF_BYTES]).unwrap();
    write_vault_handoff_mem(&backing, 0, Some(&blob)).unwrap();

    // 7. Run real CLI `mzd-carrier vault-unpack --dev <backing> --phys 0 --scrub ...`
    let run_dir = work.path().join("run-greenlight");
    let bluez_dir = work.path().join("var-lib-bluetooth");
    let carplay_dir = work.path().join("var-lib-carplay");
    let unpack_out = Command::new(bin)
        .args([
            "vault-unpack",
            "--dev",
            backing.to_str().unwrap(),
            "--phys",
            "0x0",
            "--scrub",
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--bluez-dir",
            bluez_dir.to_str().unwrap(),
            "--carplay-dir",
            carplay_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run vault-unpack");
    assert!(
        unpack_out.status.success(),
        "vault-unpack failed: stdout={} stderr={}",
        String::from_utf8_lossy(&unpack_out.stdout),
        String::from_utf8_lossy(&unpack_out.stderr)
    );
    let unpack_stdout = String::from_utf8_lossy(&unpack_out.stdout);
    assert!(unpack_stdout.contains("VAULT_UNPACKED: entries=5 wifi_psk=1 bluez_files=1 carplay_files=1 timezone=1 last_bt_mac=1 scrubbed=1"));

    // Verify all unpacked files, permissions, marker, and dual last-bt-mac paths!
    assert_eq!(
        fs::read_to_string(run_dir.join("wifi-psk")).unwrap(),
        "GreenlightFastBoot2026!\n"
    );
    assert_eq!(
        fs::metadata(run_dir.join("wifi-psk"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::read_to_string(run_dir.join("timezone")).unwrap(),
        "CST6CDT,M3.2.0,M11.1.0\n"
    );
    assert_eq!(
        fs::read_to_string(run_dir.join("last-bt-mac")).unwrap(),
        "AA:BB:CC:DD:EE:FF\n"
    );
    assert_eq!(
        fs::read_to_string(carplay_dir.join("bt-last.txt")).unwrap(),
        "AA:BB:CC:DD:EE:FF\n"
    );
    assert!(run_dir.join("vault-unpacked").exists());
    let bz_restored = bluez_dir.join("11:22:33:44:55:66/AA:BB:CC:DD:EE:FF/info");
    assert_eq!(fs::read(&bz_restored).unwrap(), bz_bytes);
    assert_eq!(
        fs::metadata(&bz_restored).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let hk_restored = carplay_dir.join("accessory.key");
    assert_eq!(fs::read(&hk_restored).unwrap(), hk_bytes);
    assert_eq!(
        fs::metadata(&hk_restored).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Backing RAM slot MUST be 100% zero-scrubbed!
    assert!(
        fs::read(&backing).unwrap().iter().all(|&b| b == 0),
        "vault RAM slot MUST be zero-scrubbed after --scrub!"
    );

    // 8. Re-running vault-unpack on now-empty slot MUST print VAULT_EMPTY and exit 0!
    let empty_out = Command::new(bin)
        .args([
            "vault-unpack",
            "--dev",
            backing.to_str().unwrap(),
            "--phys",
            "0",
            "--scrub",
            "--run-dir",
            work.path().join("run-empty").to_str().unwrap(),
        ])
        .output()
        .expect("run vault-unpack on empty slot");
    assert!(empty_out.status.success());
    assert!(String::from_utf8_lossy(&empty_out.stdout).contains("VAULT_EMPTY:"));

    // 9. Corrupt slot -> VAULT_EMPTY + exit 0 + slot scrubbed to zeros!
    let mut corrupt = vec![0xdeu8; MAX_VAULT_HANDOFF_BYTES];
    corrupt[0..4].copy_from_slice(b"GLV1");
    fs::write(&backing, &corrupt).unwrap();
    let corrupt_out = Command::new(bin)
        .args([
            "vault-unpack",
            "--dev",
            backing.to_str().unwrap(),
            "--phys",
            "0",
            "--scrub",
            "--run-dir",
            work.path().join("run-corrupt").to_str().unwrap(),
        ])
        .output()
        .expect("run vault-unpack on corrupt slot");
    assert!(corrupt_out.status.success());
    assert!(String::from_utf8_lossy(&corrupt_out.stdout).contains("VAULT_EMPTY:"));
    assert!(fs::read(&backing).unwrap().iter().all(|&b| b == 0));
}

#[test]
fn discover_artifacts_supports_uncompressed_cpio_and_lz4_initramfs() {
    // 1. Raw uncompressed `.cpio` preferred even when legacy `.cpio.gz` is present alongside it
    let d1 = TempDir::new("discover-raw-cpio");
    fs::write(d1.path().join("oc_kexec_jump.ko"), b"ko").unwrap();
    fs::write(d1.path().join("zImage-7.3.7-greenlight"), b"z").unwrap();
    fs::write(d1.path().join("imx6q-mazda-cmu.dtb"), b"dtb").unwrap();
    fs::write(d1.path().join("initramfs-mazda.cpio"), b"cpio").unwrap();
    fs::write(d1.path().join("initramfs-mazda.cpio.gz"), b"gz").unwrap();

    let found1 = discover_artifacts(d1.path(), None, None, None, None).unwrap();
    assert_eq!(
        found1.initramfs.file_name().and_then(|n| n.to_str()),
        Some("initramfs-mazda.cpio")
    );

    // 2. `.cpio.lz4` auto-discovered cleanly when it's the sole initramfs
    let d2 = TempDir::new("discover-lz4-cpio");
    fs::write(d2.path().join("oc_kexec_jump.ko"), b"ko").unwrap();
    fs::write(d2.path().join("zImage-7.3.7-greenlight"), b"z").unwrap();
    fs::write(d2.path().join("imx6q-mazda-cmu.dtb"), b"dtb").unwrap();
    fs::write(d2.path().join("initramfs-mazda.cpio.lz4"), b"lz4").unwrap();

    let found2 = discover_artifacts(d2.path(), None, None, None, None).unwrap();
    assert_eq!(
        found2.initramfs.file_name().and_then(|n| n.to_str()),
        Some("initramfs-mazda.cpio.lz4")
    );
}

#[cfg(unix)]
#[test]
fn vault_handoff_mem_rejects_unaligned_symlink_and_oversized_inputs() {
    use mzd_carrier::{MAX_VAULT_HANDOFF_BYTES, read_vault_handoff_mem, write_vault_handoff_mem};
    use std::os::unix::fs::symlink;

    let d = TempDir::new("vault-mem-safety");
    let backing = d.path().join("mem.bin");
    fs::write(&backing, vec![0u8; MAX_VAULT_HANDOFF_BYTES]).unwrap();

    // Unaligned offset rejected
    assert!(write_vault_handoff_mem(&backing, 128, None).is_err());
    assert!(read_vault_handoff_mem(Some(&backing), 128, false).is_err());

    // Oversized blob rejected
    let too_big = vec![0u8; MAX_VAULT_HANDOFF_BYTES + 1];
    assert!(write_vault_handoff_mem(&backing, 0, Some(&too_big)).is_err());

    // Symlink target rejected (O_NOFOLLOW)
    let link = d.path().join("mem-link");
    symlink(&backing, &link).unwrap();
    assert!(write_vault_handoff_mem(&link, 0, None).is_err());
    assert!(read_vault_handoff_mem(Some(&link), 0, false).is_err());
}

#[test]
fn vault_collect_selects_highest_last_seen_bt_mac_and_honors_last_paired_file() {
    use mzd_carrier::{VaultEntryKind, VaultPackSources, collect_vault_bundle};

    let work = TempDir::new("vault-multi-phone-mac");
    let base = work.path().join("greenlight-data");
    fs::create_dir_all(&base).unwrap();

    // Multi-phone carplay_pairings.glp: second phone has higher last_seen_epoch_s -> MUST win!
    let pairings_json = r#"{
  "wifi_wpa2_passphrase": "GreenlightMultiPhone26!",
  "controllers": [
    {"controller_id": "old", "bt_mac": "11:11:11:11:11:11", "last_seen_epoch_s": 1700000100},
    {"controller_id": "newest", "bt_mac": "de:ad:be:ef:00:02", "last_seen_epoch_s": 1765009999},
    {"controller_id": "mid", "bt_mac": "22:22:22:22:22:22", "last_seen_epoch_s": 1750000500}
  ]
}"#;
    fs::write(
        base.join("carplay_pairings.glp"),
        encode_glp1_frame(pairings_json, 1, 1, 1765010000),
    )
    .unwrap();

    let bundle1 = collect_vault_bundle(&VaultPackSources {
        data_dir: Some(work.path().to_path_buf()),
        ..VaultPackSources::default()
    })
    .expect("collect multi-phone bundle");
    let mac1 = bundle1
        .entries
        .iter()
        .find(|e| e.kind == VaultEntryKind::LastBtMac)
        .expect("LastBtMac present");
    assert_eq!(
        mac1.data, b"DE:AD:BE:EF:00:02",
        "must pick controller with highest last_seen_epoch_s"
    );

    // Explicit plain-text `last_paired_iphone_mac` takes priority 1 (matches lib-runtime.sh:256-270)!
    fs::write(base.join("last_paired_iphone_mac"), "aa:11:bb:22:cc:33\n").unwrap();
    let bundle2 = collect_vault_bundle(&VaultPackSources {
        data_dir: Some(work.path().to_path_buf()),
        ..VaultPackSources::default()
    })
    .expect("collect bundle with explicit last_paired_iphone_mac");
    let mac2 = bundle2
        .entries
        .iter()
        .find(|e| e.kind == VaultEntryKind::LastBtMac)
        .expect("LastBtMac present");
    assert_eq!(mac2.data, b"AA:11:BB:22:CC:33");
}

#[cfg(unix)]
#[test]
fn p0_2_vault_pack_refuses_empty_and_populated_clobber_with_zero_wear_skip() {
    use mzd_carrier::{
        VaultBundle, VaultEntry, VaultEntryKind, VaultHandoffError, VaultPackWriteOutcome,
        crc32_ieee, write_vault_cache_guarded,
    };
    use std::os::unix::fs::symlink;

    let work = TempDir::new("vault-pack-p0-2-guard");
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let out_file = work.path().join("mzd-vault.bin");
    let empty_data = work.path().join("empty-data");
    fs::create_dir_all(&empty_data).unwrap();

    // 1. Empty --data-dir on non-existent --out MUST refuse (exit 2) and NOT create the file!
    let empty_res = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            empty_data.to_str().unwrap(),
            "--out",
            out_file.to_str().unwrap(),
        ])
        .output()
        .expect("run vault-pack on empty dir");
    assert_eq!(
        empty_res.status.code(),
        Some(2),
        "empty vault-pack must exit 2, got {:?} stderr={}",
        empty_res.status.code(),
        String::from_utf8_lossy(&empty_res.stderr)
    );
    assert!(String::from_utf8_lossy(&empty_res.stderr).contains("VAULT_PACK_REFUSED:"));
    assert!(
        !out_file.exists(),
        "refused empty vault-pack must never create --out"
    );

    // 2. Populate a realistic paired GL_DATA tree and pack it cleanly
    let good_data = work.path().join("good-data/greenlight-data");
    fs::create_dir_all(good_data.join("vaults")).unwrap();
    fs::write(
        good_data.join("settings.glp"),
        encode_glp1_frame(r#"{"timezone":"America/Chicago"}"#, 1, 1, 1765000000),
    )
    .unwrap();
    fs::write(
        good_data.join("carplay_pairings.glp"),
        encode_glp1_frame(
            r#"{"wifi_wpa2_passphrase":"MazdaPopulatedVault2026!","controllers":[{"bt_mac":"AA:BB:CC:DD:EE:FF","last_seen_epoch_s":1765000100}]}"#,
            1,
            1,
            1765000001,
        ),
    )
    .unwrap();
    let bz = b"[LinkKey]\nKey=00112233445566778899AABBCCDDEEFF\n";
    let bz_json = format!(
        r#"{{"vault_name":"bluez","content_crc32":0,"total_raw_bytes":{},"files":[{{"rel_path":"11:22:33:44:55:66/AA:BB:CC:DD:EE:FF/info","mode":384,"size_bytes":{},"crc32":{},"data_b64":"{}"}}]}}"#,
        bz.len(),
        bz.len(),
        crc32_ieee(bz),
        b64_encode_test(bz)
    );
    fs::write(
        good_data.join("vaults/bluez.vault"),
        encode_glp1_frame(&bz_json, 1, 1, 1765000002),
    )
    .unwrap();

    let ok_res = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            work.path().join("good-data").to_str().unwrap(),
            "--out",
            out_file.to_str().unwrap(),
        ])
        .output()
        .expect("run populated vault-pack");
    assert!(ok_res.status.success());
    assert!(String::from_utf8_lossy(&ok_res.stdout).contains("VAULT_PACK_OK:"));
    let populated_bytes = fs::read(&out_file).unwrap();
    assert!(populated_bytes.len() > 100);

    // 3. Re-running vault-pack with identical data hits zero-wear VAULT_PACK_UNCHANGED!
    let same_res = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            work.path().join("good-data").to_str().unwrap(),
            "--out",
            out_file.to_str().unwrap(),
        ])
        .output()
        .expect("run unchanged vault-pack");
    assert!(same_res.status.success());
    assert!(String::from_utf8_lossy(&same_res.stdout).contains("VAULT_PACK_UNCHANGED:"));
    assert_eq!(fs::read(&out_file).unwrap(), populated_bytes);

    // 4. Empty --data-dir against existing populated vault MUST refuse and keep populated bytes!
    let clobber_empty = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            empty_data.to_str().unwrap(),
            "--out",
            out_file.to_str().unwrap(),
        ])
        .output()
        .expect("run empty clobber attempt");
    assert_eq!(clobber_empty.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&clobber_empty.stderr).contains("VAULT_PACK_REFUSED:"));
    assert_eq!(
        fs::read(&out_file).unwrap(),
        populated_bytes,
        "existing populated vault MUST remain bit-for-bit intact on refused empty clobber!"
    );

    // 5. Simulated Trial-2 USB hijack (44 B timezone/PSK-only dir with 0 BlueZ & 0 CarPlay files)
    //    MUST refuse to clobber the populated vault!
    let hijack_data = work.path().join("usb-hijack/greenlight-data");
    fs::create_dir_all(&hijack_data).unwrap();
    fs::write(hijack_data.join("timezone"), "America/Chicago\n").unwrap();
    let clobber_44b = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            work.path().join("usb-hijack").to_str().unwrap(),
            "--out",
            out_file.to_str().unwrap(),
        ])
        .output()
        .expect("run 44B clobber attempt");
    assert_eq!(clobber_44b.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&clobber_44b.stderr).contains("VAULT_PACK_REFUSED:"));
    assert_eq!(
        fs::read(&out_file).unwrap(),
        populated_bytes,
        "existing populated vault MUST remain bit-for-bit intact on 44B USB-hijack clobber!"
    );

    // 6. Explicit `--allow-empty` permits intentional reset/overwrite
    let override_res = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            work.path().join("usb-hijack").to_str().unwrap(),
            "--out",
            out_file.to_str().unwrap(),
            "--allow-empty",
        ])
        .output()
        .expect("run --allow-empty override");
    assert!(override_res.status.success());
    assert!(String::from_utf8_lossy(&override_res.stdout).contains("VAULT_PACK_OK:"));
    assert_ne!(fs::read(&out_file).unwrap(), populated_bytes);

    // 7. Library-level guard checks: symlink rejected, PSK-only downgraded to TZ-only rejected
    let psk_vault = work.path().join("psk-only.bin");
    let b_psk = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::WiFiPsk,
            mode: 0o600,
            rel_path: String::new(),
            data: b"OnlyWifiPsk2026!".to_vec(),
        }],
    };
    assert!(matches!(
        write_vault_cache_guarded(&psk_vault, &b_psk, false),
        Ok(VaultPackWriteOutcome::Written { .. })
    ));
    let b_tz_only = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::Timezone,
            mode: 0o644,
            rel_path: String::new(),
            data: b"UTC0".to_vec(),
        }],
    };
    assert!(matches!(
        write_vault_cache_guarded(&psk_vault, &b_tz_only, false),
        Err(VaultHandoffError::RefusedClobber(_))
    ));
    let sym = work.path().join("vault-symlink.bin");
    symlink(&psk_vault, &sym).unwrap();
    assert!(matches!(
        write_vault_cache_guarded(&sym, &b_psk, true),
        Err(VaultHandoffError::Io(_))
    ));
}

#[test]
fn p1_2_staged_mode_allows_omitted_initramfs_while_embedded_and_partial_fail_closed() {
    let work = TempDir::new("staged-no-initramfs");
    let src = work.path().join("src");
    fs::create_dir_all(&src).unwrap();

    let ko_jump = src.join("oc_kexec_jump-hw11.ko");
    let ko_emb = src.join("oc_kexec_legacy.ko");
    let kernel = src.join("zImage-7.3.7-greenlight");
    let dtb = src.join("imx6q-mazda-cmu.dtb");
    fs::write(
        &ko_jump,
        synthetic_glk2_jump_module_bytes(b"P1-2-STAGED-JUMP"),
    )
    .unwrap();
    fs::write(&ko_emb, synthetic_kexec_bytes(b"P1-2-EMBEDDED-KO")).unwrap();
    fs::write(&kernel, synthetic_zimage_bytes(b"P1-2-ZIMAGE-7.3.7")).unwrap();
    fs::write(&dtb, build_synthetic_fdt_v17(true, false, false)).unwrap();

    // 1. Staged mode with empty initramfs_src -> clean 3-payload CMUBOOT + verify + dry_run + GLK2 boot!
    let out_staged = work.path().join("cmuboot-staged");
    let packed = pack_boot_dir(&PackOptions {
        out_dir: out_staged.clone(),
        name: "Greenlight OS v1.1".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        cmdline: None,
        kexec_mode: Some(KexecMode::Staged),
        safety: SafetyPolicy::default(),
        kexec_module_src: ko_jump.clone(),
        kernel_src: kernel.clone(),
        dtb_src: dtb.clone(),
        initramfs_src: PathBuf::new(),
        boot_subdir: "boot".to_string(),
        in_place: false,
    })
    .expect("staged mode must allow omitting standalone initramfs");

    assert!(packed.manifest.initramfs.is_none());
    assert!(packed.manifest.sha256.initramfs.is_none());
    assert_eq!(packed.report.payloads.len(), 3);
    let toml_text = fs::read_to_string(&packed.manifest_path).unwrap();
    assert!(!toml_text.contains("initramfs"));

    let mut mock = MockPlatform::default();
    assert!(matches!(
        dry_run(&out_staged, &packed.manifest_path, &mut mock),
        DryRunOutcome::WouldChainload { .. }
    ));
    let boot_out = execute_boot(&out_staged, &packed.manifest_path, "", &mut mock);
    let summary = match boot_out {
        BootOutcome::Chainloaded {
            staged_summary: Some(s),
            ..
        } => s,
        other => panic!("expected GLK2 Chainloaded without standalone initramfs, got {other:?}"),
    };
    assert!(summary.cached_v2);
    assert!(summary.in_place_boot);

    // 2. CLI `mzd-carrier pack --no-initramfs` works end-to-end with --artifact-dir!
    fs::write(src.join("initramfs-hw11.cpio"), b"070701dummy-raw-cpio").unwrap();
    let cli_out_dir = work.path().join("cmuboot-cli-no-initrd");
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let cli_pack = Command::new(bin)
        .args([
            "pack",
            "--artifact-dir",
            src.to_str().unwrap(),
            "--kexec-module",
            ko_jump.to_str().unwrap(),
            "--no-initramfs",
            "--out-dir",
            cli_out_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run CLI pack --no-initramfs");
    assert!(
        cli_pack.status.success(),
        "CLI pack --no-initramfs failed: {}",
        String::from_utf8_lossy(&cli_pack.stderr)
    );
    assert!(!cli_out_dir.join("boot/initramfs-hw11.cpio").exists());
    let cli_verify = Command::new(bin)
        .args(["verify", "--boot-dir", cli_out_dir.to_str().unwrap()])
        .output()
        .expect("run CLI verify");
    assert!(cli_verify.status.success());

    // 3. Removed `kexec_mode = "embedded"` MUST be rejected fail-closed by manifest parser AND CLI pack!
    let cli_emb = Command::new(bin)
        .args([
            "pack",
            "--artifact-dir",
            src.to_str().unwrap(),
            "--kexec-mode",
            "embedded",
            "--out-dir",
            work.path().join("cmuboot-emb-fail").to_str().unwrap(),
        ])
        .output()
        .expect("run CLI pack --kexec-mode embedded");
    assert!(
        !cli_emb.status.success(),
        "CLI pack --kexec-mode embedded must fail closed"
    );
    let _ = ko_emb;

    // 4. Manifest parser rejects partial initramfs (path without sha256 or sha256 without path)
    //    AND rejects removed `kexec_mode = "embedded"`!
    let dummy_hex = "a".repeat(64);
    let partial_path_only = format!(
        "schema = 1\nname = \"x\"\nboard = \"b\"\nkexec_mode = \"staged\"\n\
         kexec_module = \"boot/k.ko\"\nkernel = \"boot/z\"\ndtb = \"boot/d.dtb\"\ninitramfs = \"boot/i.cpio\"\n\
         [sha256]\nkexec_module = \"{dummy_hex}\"\nkernel = \"{dummy_hex}\"\ndtb = \"{dummy_hex}\"\n"
    );
    assert!(matches!(
        BootManifest::parse(&partial_path_only),
        Err(ManifestError::MissingField("sha256.initramfs"))
    ));

    let partial_sha_only = format!(
        "schema = 1\nname = \"x\"\nboard = \"b\"\nkexec_mode = \"staged\"\n\
         kexec_module = \"boot/k.ko\"\nkernel = \"boot/z\"\ndtb = \"boot/d.dtb\"\n\
         [sha256]\nkexec_module = \"{dummy_hex}\"\nkernel = \"{dummy_hex}\"\ndtb = \"{dummy_hex}\"\ninitramfs = \"{dummy_hex}\"\n"
    );
    assert!(matches!(
        BootManifest::parse(&partial_sha_only),
        Err(ManifestError::MissingField("initramfs"))
    ));

    let embedded_rejected = format!(
        "schema = 1\nname = \"x\"\nboard = \"b\"\nkexec_mode = \"embedded\"\n\
         kexec_module = \"boot/k.ko\"\nkernel = \"boot/z\"\ndtb = \"boot/d.dtb\"\n\
         [sha256]\nkexec_module = \"{dummy_hex}\"\nkernel = \"{dummy_hex}\"\ndtb = \"{dummy_hex}\"\n"
    );
    assert!(matches!(
        BootManifest::parse(&embedded_rejected),
        Err(ManifestError::InvalidValue { ref field, .. }) if field == "kexec_mode"
    ));
}

#[test]
fn bt_mgmt_bdaddr_parsing_wire_order_and_framing() {
    use mzd_carrier::bt_mgmt::{
        BdAddr, BtMgmtError, MGMT_EV_CMD_COMPLETE, MGMT_OP_SET_PUBLIC_ADDRESS, decode_mgmt_frame,
        encode_mgmt_cmd, validate_mgmt_write_len,
    };

    let addr = BdAddr::parse("70:77:81:aa:bb:cc").expect("valid MAC");
    assert_eq!(addr.to_string(), "70:77:81:AA:BB:CC");
    assert_eq!(addr.to_wire_le(), [0xCC, 0xBB, 0xAA, 0x81, 0x77, 0x70]);
    assert_eq!(BdAddr::from_wire_le(addr.to_wire_le()), addr);

    for bad in [
        "00:00:00:00:00:00",
        "70:77:81:AA:BB",
        "70:77:81:AA:BB:CC:DD",
        "70-77-81-AA-BB-CC",
        "ZZ:77:81:AA:BB:CC",
        "",
    ] {
        assert!(
            matches!(BdAddr::parse(bad), Err(BtMgmtError::InvalidAddress(_))),
            "expected InvalidAddress for {bad:?}"
        );
    }

    let pkt = encode_mgmt_cmd(MGMT_OP_SET_PUBLIC_ADDRESS, 0, &addr.to_wire_le()).unwrap();
    assert_eq!(pkt.len(), 12);
    assert_eq!(&pkt[0..6], &[0x39, 0x00, 0x00, 0x00, 0x06, 0x00]);
    assert_eq!(&pkt[6..12], &[0xCC, 0xBB, 0xAA, 0x81, 0x77, 0x70]);

    let raw_ev = [0x01, 0x00, 0x00, 0x00, 0x03, 0x00, 0x39, 0x00, 0x00];
    let frame = decode_mgmt_frame(&raw_ev).unwrap();
    assert_eq!(frame.event, MGMT_EV_CMD_COMPLETE);
    assert_eq!(frame.index, 0);
    assert_eq!(frame.params, vec![0x39, 0x00, 0x00]);
    assert!(matches!(
        decode_mgmt_frame(&raw_ev[..5]),
        Err(BtMgmtError::Protocol(_))
    ));

    // Linux hci_sock.c:hci_mgmt_cmd() returns 0 on early mgmt_cmd_status() (e.g. READ_INFO on
    // HCI_UNCONFIGURED / HCI_SETUP / HCI_CONFIG / absent hci0) and skb->len on normal dispatch!
    assert_eq!(validate_mgmt_write_len(0, 6), Ok(()));
    assert_eq!(validate_mgmt_write_len(6, 6), Ok(()));
    assert_eq!(validate_mgmt_write_len(12, 12), Ok(()));
    assert!(matches!(
        validate_mgmt_write_len(3, 6),
        Err(BtMgmtError::Io(_))
    ));
    assert!(matches!(
        validate_mgmt_write_len(7, 6),
        Err(BtMgmtError::Io(_))
    ));
    assert!(matches!(
        validate_mgmt_write_len(-1, 6),
        Err(BtMgmtError::Io(_))
    ));

    // CLI argument validation smoke checks (`bt-addr` fails closed with BT_ADDR_FAIL + exit 1).
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    for bad_args in [
        &["bt-addr", "00:00:00:00:00:00"][..],
        &["bt-addr", "--set", "not-a-mac"][..],
        &["bt-addr", "--mac", "00:00:00:00:00:00"][..],
        &["bt-addr", "--index", "65535", "--info"][..],
        &["bt-addr", "--timeout-ms", "0", "--info"][..],
        &["bt-addr", "--info", "--power", "on"][..],
        &["bt-addr", "--power", "maybe"][..],
    ] {
        let out = Command::new(bin)
            .args(bad_args)
            .output()
            .expect("run mzd-carrier bt-addr");
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected exit 1 for {bad_args:?}, got {:?}",
            out.status.code()
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("BT_ADDR_FAIL:"),
            "expected BT_ADDR_FAIL stderr for {bad_args:?}, got {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn bt_mgmt_unconfigured_auto_off_settings_and_timeout_state_machine() {
    use mzd_carrier::bt_mgmt::{
        BdAddr, BtMgmtError, ControllerProbe, ControllerSettingsUpdate, MGMT_EV_INDEX_ADDED,
        MGMT_EV_UNCONF_INDEX_ADDED, MGMT_OP_READ_CONFIG_INFO, MGMT_OP_READ_INFO,
        MGMT_OP_SET_CONNECTABLE, MGMT_OP_SET_FAST_CONNECTABLE, MGMT_OP_SET_POWERED,
        MGMT_OP_SET_PUBLIC_ADDRESS, MGMT_OPTION_PUBLIC_ADDRESS, MGMT_SETTING_CONNECTABLE,
        MGMT_SETTING_FAST_CONNECTABLE, MGMT_SETTING_POWERED, MGMT_STATUS_INVALID_INDEX,
        MGMT_STATUS_REJECTED, MGMT_STATUS_SUCCESS, MockMgmtTransport, apply_controller_settings,
        ensure_public_address, wait_for_controller,
    };
    use std::time::Duration;

    let target = BdAddr::parse("70:77:81:12:34:56").unwrap();
    let other = BdAddr::parse("00:11:22:33:44:55").unwrap();
    let timeout = Duration::from_millis(500);

    // 1. Already configured with target BD_ADDR -> changed=false in a single READ_INFO!
    let mut t1 = MockMgmtTransport::default();
    t1.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(target, 0x07, MGMT_SETTING_POWERED),
    );
    let r1 = ensure_public_address(&mut t1, 0, target, timeout).unwrap();
    assert!(!r1.changed);
    assert_eq!(r1.addr, target);
    assert_eq!(t1.sent.len(), 1);
    assert_eq!(t1.sent[0].0, MGMT_OP_READ_INFO);

    // 2. HCI_UNCONFIGURED WL1285Q flow -> READ_INFO(INVALID_INDEX) -> READ_CONFIG_INFO(missing=0x2)
    //    -> SET_PUBLIC_ADDRESS(0x0039) -> READ_INFO(INVALID_INDEX while power_on runs 0xFC06)
    //    -> MGMT_EV_INDEX_ADDED(0x0004) -> READ_INFO(target) => changed=true!
    let mut t2 = MockMgmtTransport::default();
    t2.push_cmd_status(0, MGMT_OP_READ_INFO, MGMT_STATUS_INVALID_INDEX);
    t2.push_cmd_complete(
        0,
        MGMT_OP_READ_CONFIG_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_config_info_payload(
            MGMT_OPTION_PUBLIC_ADDRESS,
            MGMT_OPTION_PUBLIC_ADDRESS,
        ),
    );
    t2.push_cmd_complete(
        0,
        MGMT_OP_SET_PUBLIC_ADDRESS,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t2.push_cmd_status(0, MGMT_OP_READ_INFO, MGMT_STATUS_INVALID_INDEX);
    t2.push_event(MGMT_EV_INDEX_ADDED, 0, &[]);
    t2.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(target, 0x07, 0),
    );
    let r2 = ensure_public_address(&mut t2, 0, target, timeout).unwrap();
    assert!(r2.changed);
    assert_eq!(r2.addr, target);
    assert_eq!(
        t2.sent.iter().map(|c| c.0).collect::<Vec<_>>(),
        vec![
            MGMT_OP_READ_INFO,
            MGMT_OP_READ_CONFIG_INFO,
            MGMT_OP_SET_PUBLIC_ADDRESS,
            MGMT_OP_READ_INFO,
            MGMT_OP_READ_INFO,
        ]
    );
    assert_eq!(t2.sent[2].2, target.to_wire_le());

    // 3a. Configured + !info.powered() + mismatched addr (Linux 7.3.7 2 s HCI_AUTO_OFF trap):
    //     MUST proactively send SET_POWERED(1) -> SET_POWERED(0) BEFORE SET_PUBLIC_ADDRESS!
    let mut t3 = MockMgmtTransport::default();
    t3.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(other, 0x07, 0),
    );
    t3.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &MGMT_SETTING_POWERED.to_le_bytes(),
    );
    t3.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t3.push_cmd_complete(
        0,
        MGMT_OP_SET_PUBLIC_ADDRESS,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t3.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(target, 0x07, 0),
    );
    let r3 = ensure_public_address(&mut t3, 0, target, timeout).unwrap();
    assert!(r3.changed);
    assert_eq!(
        t3.sent
            .iter()
            .map(|c| (c.0, c.2.clone()))
            .collect::<Vec<_>>(),
        vec![
            (MGMT_OP_READ_INFO, vec![]),
            (MGMT_OP_SET_POWERED, vec![1]),
            (MGMT_OP_SET_POWERED, vec![0]),
            (MGMT_OP_SET_PUBLIC_ADDRESS, target.to_wire_le().to_vec()),
            (MGMT_OP_READ_INFO, vec![]),
        ]
    );

    // 3b. Configured + powered + mismatched addr -> single SET_POWERED(0); also test defense-in-depth
    //     REJECTED retry if another process concurrently powered hci0 back on before SET_PUBLIC_ADDRESS!
    let mut t3b = MockMgmtTransport::default();
    t3b.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(other, 0x07, MGMT_SETTING_POWERED),
    );
    t3b.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t3b.push_cmd_status(0, MGMT_OP_SET_PUBLIC_ADDRESS, MGMT_STATUS_REJECTED);
    t3b.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &MGMT_SETTING_POWERED.to_le_bytes(),
    );
    t3b.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t3b.push_cmd_complete(
        0,
        MGMT_OP_SET_PUBLIC_ADDRESS,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t3b.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(target, 0x07, 0),
    );
    let r3b = ensure_public_address(&mut t3b, 0, target, timeout).unwrap();
    assert!(r3b.changed);
    assert_eq!(
        t3b.sent.iter().map(|c| c.0).collect::<Vec<_>>(),
        vec![
            MGMT_OP_READ_INFO,
            MGMT_OP_SET_POWERED,
            MGMT_OP_SET_PUBLIC_ADDRESS,
            MGMT_OP_SET_POWERED,
            MGMT_OP_SET_POWERED,
            MGMT_OP_SET_PUBLIC_ADDRESS,
            MGMT_OP_READ_INFO,
        ]
    );

    // 4. Settings update applies connectable (0x0007) -> fast_conn (0x0008) -> power (0x0005)!
    let mut t4 = MockMgmtTransport::default();
    t4.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(target, 0x07, 0),
    );
    let s_conn = MGMT_SETTING_CONNECTABLE;
    let s_fast = MGMT_SETTING_CONNECTABLE | MGMT_SETTING_FAST_CONNECTABLE;
    let s_all = s_fast | MGMT_SETTING_POWERED;
    t4.push_cmd_complete(
        0,
        MGMT_OP_SET_CONNECTABLE,
        MGMT_STATUS_SUCCESS,
        &s_conn.to_le_bytes(),
    );
    t4.push_cmd_complete(
        0,
        MGMT_OP_SET_FAST_CONNECTABLE,
        MGMT_STATUS_SUCCESS,
        &s_fast.to_le_bytes(),
    );
    t4.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &s_all.to_le_bytes(),
    );
    let final_s = apply_controller_settings(
        &mut t4,
        0,
        ControllerSettingsUpdate {
            power: Some(true),
            connectable: Some(true),
            fast_conn: Some(true),
        },
        timeout,
    )
    .unwrap();
    assert_eq!(final_s, s_all);
    assert_eq!(
        t4.sent.iter().map(|c| c.0).collect::<Vec<_>>(),
        vec![
            MGMT_OP_READ_INFO,
            MGMT_OP_SET_CONNECTABLE,
            MGMT_OP_SET_FAST_CONNECTABLE,
            MGMT_OP_SET_POWERED,
        ]
    );

    // 5. Initially absent hci0 wakes up on MGMT_EV_UNCONF_INDEX_ADDED (0x001d)!
    let mut t5 = MockMgmtTransport::default();
    t5.push_cmd_status(0, MGMT_OP_READ_INFO, MGMT_STATUS_INVALID_INDEX);
    t5.push_cmd_status(0, MGMT_OP_READ_CONFIG_INFO, MGMT_STATUS_INVALID_INDEX);
    t5.push_event(MGMT_EV_UNCONF_INDEX_ADDED, 0, &[]);
    t5.push_cmd_status(0, MGMT_OP_READ_INFO, MGMT_STATUS_INVALID_INDEX);
    t5.push_cmd_complete(
        0,
        MGMT_OP_READ_CONFIG_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_config_info_payload(
            MGMT_OPTION_PUBLIC_ADDRESS,
            MGMT_OPTION_PUBLIC_ADDRESS,
        ),
    );
    assert_eq!(
        wait_for_controller(&mut t5, 0, timeout).unwrap(),
        ControllerProbe::Unconfigured {
            supported_options: MGMT_OPTION_PUBLIC_ADDRESS,
            missing_options: MGMT_OPTION_PUBLIC_ADDRESS,
        }
    );

    // 6. Readback mismatch fails closed with AddressMismatch; timeout fails closed with Timeout!
    let mut t6 = MockMgmtTransport::default();
    t6.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(other, 0x07, 0),
    );
    t6.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &MGMT_SETTING_POWERED.to_le_bytes(),
    );
    t6.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t6.push_cmd_complete(
        0,
        MGMT_OP_SET_PUBLIC_ADDRESS,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t6.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(other, 0x07, 0),
    );
    assert!(matches!(
        ensure_public_address(&mut t6, 0, target, timeout),
        Err(BtMgmtError::AddressMismatch { expected, actual }) if expected == target && actual == other
    ));

    let mut t7 = MockMgmtTransport::default();
    t7.push_timeout();
    assert!(matches!(
        ensure_public_address(&mut t7, 0, target, Duration::from_millis(50)),
        Err(BtMgmtError::Timeout(_))
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_platform_stage_vault_and_clear_scrubs_backing_mem_cleanly() {
    use mzd_carrier::{
        ChainloadPlatform, DEFAULT_VAULT_CACHE_FILENAME, MAX_VAULT_HANDOFF_BYTES, PlatformConfig,
        VaultBundle, VaultEntry, VaultEntryKind, platform::LinuxPlatform, read_vault_handoff_mem,
    };

    let d = TempDir::new("linux-plat-vault");
    let backing = d.path().join("ddr3-vault.bin");
    fs::write(&backing, vec![0u8; MAX_VAULT_HANDOFF_BYTES]).unwrap();

    let bundle = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::WiFiPsk,
            mode: 0o600,
            rel_path: String::new(),
            data: b"LinuxPlatformVaultTest2026".to_vec(),
        }],
    };
    let wire = bundle.encode().unwrap();
    fs::write(d.path().join(DEFAULT_VAULT_CACHE_FILENAME), &wire).unwrap();

    let mut plat = LinuxPlatform::new(PlatformConfig {
        dev_mem_path: backing.clone(),
        vault_phys_offset: 0,
        ..PlatformConfig::default()
    });

    let staged_len = plat.stage_vault_for_boot(d.path()).expect("stage vault");
    assert_eq!(staged_len, wire.len());
    let raw = read_vault_handoff_mem(Some(&backing), 0, false).unwrap();
    let decoded = VaultBundle::decode(&raw).expect("decode staged vault");
    assert_eq!(decoded.entries.len(), 1);
    assert_eq!(decoded.entries[0].data, b"LinuxPlatformVaultTest2026");

    plat.clear_staged_vault().expect("scrub vault");
    assert!(fs::read(&backing).unwrap().iter().all(|&b| b == 0));
}

#[test]
fn ibc_emu_glk2_flags_validation_and_module_capability_gate() {
    use mzd_carrier::{
        BootOutcome, FallthroughReason, GLK2_MAGIC, GLKX_FLAG_IBC_COLD_GPIO, GLKX_FLAG_IBC_EMU,
        GLKX_FLAG_INPLACE_BOOT, GLKX_IBC_EMU_ABI_MARKER, GLKX_V2_ABI_MARKER, IbcEmuMode,
        MAX_IBC_EMU_PAYLOAD_BYTES, MockPlatform, MockStagingRegion, StageError, StagedPayloadPlan,
        compute_glk2_header_check, execute_boot, module_supports_ibc_emu, resolve_glk2_flags,
        validate_glk2_flags, write_glk2_handoff_header_with_flags,
    };

    // 1. Flag resolution & validation fail-closed checks
    assert_eq!(
        resolve_glk2_flags(true, IbcEmuMode::Disabled),
        GLKX_FLAG_INPLACE_BOOT
    );
    assert_eq!(resolve_glk2_flags(false, IbcEmuMode::Disabled), 0);
    // IBC emulation strictly clears INPLACE_BOOT even when DTB supports in-place!
    assert_eq!(
        resolve_glk2_flags(true, IbcEmuMode::Standard),
        GLKX_FLAG_IBC_EMU
    );
    assert_eq!(
        resolve_glk2_flags(true, IbcEmuMode::ColdGpio),
        GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO
    );

    assert!(validate_glk2_flags(GLKX_FLAG_IBC_EMU, 17 * 1024 * 1024).is_ok());
    assert!(
        validate_glk2_flags(
            GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO,
            17 * 1024 * 1024
        )
        .is_ok()
    );
    assert!(matches!(
        validate_glk2_flags(GLKX_FLAG_INPLACE_BOOT | GLKX_FLAG_IBC_EMU, 4096),
        Err(StageError::IntegrityMismatch(_))
    ));
    assert!(matches!(
        validate_glk2_flags(GLKX_FLAG_IBC_COLD_GPIO, 4096),
        Err(StageError::IntegrityMismatch(_))
    ));
    assert!(matches!(
        validate_glk2_flags(0x80, 4096),
        Err(StageError::IntegrityMismatch(_))
    ));
    assert!(matches!(
        validate_glk2_flags(GLKX_FLAG_IBC_EMU, MAX_IBC_EMU_PAYLOAD_BYTES + 32),
        Err(StageError::InvalidSize { .. })
    ));

    // Direct descriptor write with IBC_EMU | IBC_COLD_GPIO
    let mut region = MockStagingRegion::for_header();
    let plan = StagedPayloadPlan {
        kernel_staged_len: 4096,
        kernel_file_len: 4096,
        replaced_embedded_dtb: false,
        dtb_len: 64,
        initrd_offset: None,
        initrd_len: 0,
        payload_bytes: 4160,
        payload_aligned_bytes: 4160,
    };
    let summary = write_glk2_handoff_header_with_flags(
        &mut region,
        &plan,
        0x1234_5678,
        0x1000_4000,
        GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO,
        4242,
    )
    .expect("write IBC_EMU descriptor");
    assert!(!summary.in_place_boot);
    assert_eq!(summary.flags, GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO);
    let hdr = region.header_v2();
    assert_eq!(hdr[0], GLK2_MAGIC);
    assert_eq!(hdr[5], GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO);
    assert_eq!(
        hdr[7],
        compute_glk2_header_check([hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6]])
    );

    // 2. End-to-end execute_boot fail-closed when module lacks glkx_ibc_emu=1
    let mut old_ko = b"\x7fELF\x01\x01\x01\x00".to_vec();
    old_ko.extend_from_slice(GLKX_V2_ABI_MARKER);
    assert!(!module_supports_ibc_emu(&old_ko));

    let zimg = synthetic_zimage_with_end_header(4096, &[]);
    let dtb = build_synthetic_fdt_v17(true, false, false);
    let old_dir = TempDir::new("ibc-emu-old-ko");
    let old_boot = old_dir.path().join("boot");
    fs::create_dir_all(&old_boot).unwrap();
    fs::write(old_boot.join("oc_kexec_jump.ko"), &old_ko).unwrap();
    fs::write(old_boot.join("zImage"), &zimg).unwrap();
    fs::write(old_boot.join("board.dtb"), &dtb).unwrap();
    let old_manifest = old_dir.path().join("cmu-boot.toml");
    let mut old_toml = format!(
        "schema = 1\nname = \"IBC Emu Old KO\"\nboard = \"mazda-gen1-imx6q\"\nkexec_mode = \"staged\"\nkexec_module = \"boot/oc_kexec_jump.ko\"\nkernel = \"boot/zImage\"\ndtb = \"boot/board.dtb\"\n\n[sha256]\nkexec_module = \"{}\"\nkernel = \"{}\"\ndtb = \"{}\"\n",
        Sha256::hash_bytes(&old_ko),
        Sha256::hash_bytes(&zimg),
        Sha256::hash_bytes(&dtb),
    );
    fs::write(&old_manifest, &old_toml).unwrap();

    let mut plat_old = MockPlatform {
        ibc_emu_mode: IbcEmuMode::Standard,
        ..MockPlatform::default()
    };
    let out_old = execute_boot(old_dir.path(), &old_manifest, "", &mut plat_old);
    assert!(matches!(
        out_old,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KernelStagingFailed(ref msg)
        } if msg.contains("glkx_ibc_emu=1")
    ));
    // Must fail BEFORE burning an attempt or quiescing storage!
    assert!(!old_dir.path().join("cmu-boot.state").exists());
    assert!(plat_old.last_kexec_bytes.is_none());

    // 3. End-to-end execute_boot succeeds with glkx_ibc_emu=1 & clears INPLACE_BOOT
    let mut new_ko = old_ko;
    new_ko.extend_from_slice(GLKX_IBC_EMU_ABI_MARKER);
    assert!(module_supports_ibc_emu(&new_ko));
    fs::write(old_boot.join("oc_kexec_jump.ko"), &new_ko).unwrap();
    old_toml = format!(
        "schema = 1\nname = \"IBC Emu New KO\"\nboard = \"mazda-gen1-imx6q\"\nkexec_mode = \"staged\"\nkexec_module = \"boot/oc_kexec_jump.ko\"\nkernel = \"boot/zImage\"\ndtb = \"boot/board.dtb\"\n\n[sha256]\nkexec_module = \"{}\"\nkernel = \"{}\"\ndtb = \"{}\"\n",
        Sha256::hash_bytes(&new_ko),
        Sha256::hash_bytes(&zimg),
        Sha256::hash_bytes(&dtb),
    );
    fs::write(&old_manifest, &old_toml).unwrap();

    let mut plat_new = MockPlatform {
        ibc_emu_mode: IbcEmuMode::ColdGpio,
        ..MockPlatform::default()
    };
    let out_new = execute_boot(old_dir.path(), &old_manifest, "", &mut plat_new);
    match out_new {
        BootOutcome::Chainloaded {
            staged_summary: Some(st),
            ..
        } => {
            assert!(!st.in_place_boot, "IBC_EMU must override INPLACE_BOOT");
            assert_eq!(st.flags, GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO);
        }
        other => panic!("expected Chainloaded with IBC_EMU summary, got {other:?}"),
    }
    let ddr_hdr = plat_new.mock_ddr3.as_ref().unwrap().header_v2();
    assert_eq!(ddr_hdr[5], GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO);

    // 4. CLI rejects --ibc-cold-gpio without --ibc-emu
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let bad_cli = Command::new(bin)
        .args([
            "dry-run",
            "--boot-dir",
            old_dir.path().to_str().unwrap(),
            "--ibc-cold-gpio",
        ])
        .output()
        .expect("run cli");
    assert_eq!(bad_cli.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_cli.stderr).contains("--ibc-emu"));
}

#[test]
fn kexec_stock_arm_shim_atags_segments_toob_extract_and_transport() {
    use mzd_carrier::{
        ARM_SHIM_BYTES, ATAG_CMDLINE, ATAG_CORE, ATAG_INITRD2, ATAG_MEM, ATAG_NONE, ATAG_RAMDISK,
        ATAG_REVISION, ATAGS_PAGE_OFFSET, DEFAULT_STOCK_ATAG_REVISION, DEFAULT_STOCK_MACH_TYPE,
        DEFAULT_STOCK_MEM_SIZE_BYTES, KEXEC_ARCH_ARM, KEXEC_PAGE_SIZE, KexecSegmentSpec,
        KexecStockError, MockKexecTransport, PHYS_ATAGS_ADDR, PHYS_ATAGS_PAGE, PHYS_DRAM_BASE,
        PHYS_SHIM_PAGE, PHYS_STOCK_INITRD, PHYS_STOCK_ZIMAGE, StockKexecInputs,
        build_arm_kexec_shim, build_ibc_atags_page, execute_stock_kexec,
        extract_stock_from_toob_bytes, plan_stock_kexec, validate_kexec_segments,
    };

    // 1. Verify exact 1128-byte ARMv7 hardware-quiesce + register-fixup shim assembled from
    //    board/mazda-gen1/kexec/kexec_stock_shim.S (fits easily in 4 KiB page @ 0x10003000)
    let shim = build_arm_kexec_shim(DEFAULT_STOCK_MACH_TYPE, PHYS_ATAGS_ADDR, PHYS_STOCK_ZIMAGE);
    assert_eq!(shim.len(), ARM_SHIM_BYTES);
    assert_eq!(shim.len(), 1128);
    assert!(shim.len() <= KEXEC_PAGE_SIZE);
    let shim_words: Vec<u32> = shim
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    assert_eq!(shim_words[0], 0xf10c_00c0, "must start with cpsid if");
    // Final jump sequence before uart_tag/literal pool (words 247..255)
    assert_eq!(
        &shim_words[247..255],
        &[
            0xe3a0_0000, // mov r0, #0
            0xee07_0f15, // mcr p15, 0, r0, cr7, cr5, {0} (ICIALLU)
            0xee07_0fd5, // mcr p15, 0, r0, cr7, cr5, {6} (BPIALL)
            0xf57f_f04f, // dsb sy
            0xf57f_f06f, // isb sy
            0xe59f_1064, // ldr r1, [pc, #100] -> lit_mach
            0xe59f_2064, // ldr r2, [pc, #100] -> lit_atags
            0xe59f_f064, // ldr pc, [pc, #100] -> lit_entry
        ]
    );
    // All critical i.MX6Q quiesce MMIO bases & masks present in literal pool
    for expected_lit in [
        0x020a_4000u32, // GPIO3 (DO_WDI_DISABLE=1, DO_HOST1_PWR=0)
        0x020a_8000,    // GPIO4 (DO_OTG_PWR=0)
        0x020c_4000,    // CCM (CCGR1/3/5/6 incl. usdhc3)
        0x0218_4000,    // USB OTG/H1 (PORTSC1.PHCD=0, USBCMD, USBNC)
        0x020c_8000,    // ANATOP (PLL_USB1/PLL_USB2 lock = 0x3040 -> 0x80003040)
        0x020c_9000,    // USBPHY1 (+0x1000 = USBPHY2)
        0x020e_c000,    // SDMA
        0x0219_8000,    // uSDHC3 (internal eMMC RSTA reset for Stock data_persist)
        0x020d_8000,    // SRC_SCR (IPU1/2 + GPU/VPU reset)
        0x0000_1008,    // SW_IPU1_RST | SW_IPU2_RST
        0x020c_8140,    // ANATOP_REG_CORE (VDDPU check)
        0x020a_c000,    // GPIO5 (DO_LVDS_PWRDWN = 0)
        0x0202_0000,    // UART1 (MAX9259 LVDS control UART)
        0x020e_0000,    // IOMUXC (CSI0_DAT11=ALT3 UART1_RX + daisy-chain)
        0x00a0_1000,    // GIC_DIST
        0x00a0_0100,    // GIC_CPU
        0x020d_c000,    // GPC (GPC_IMR1..4 = 0 for Stock WAIT-mode wakeups)
        0x021e_8000,    // UART2
    ] {
        assert!(
            shim_words.contains(&expected_lit),
            "missing MMIO literal 0x{expected_lit:08x} in quiesce shim"
        );
    }
    // Parameterized 3-word tail matches inputs exactly (verify custom params too!)
    assert_eq!(
        &shim_words[shim_words.len() - 3..],
        &[0x0000_0efd, 0x1000_0100, 0x1000_8000]
    );
    let custom_shim = build_arm_kexec_shim(0x1234, 0x2000_0100, 0x2000_8000);
    let custom_words: Vec<u32> = custom_shim
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    assert_eq!(
        &custom_words[custom_words.len() - 3..],
        &[0x1234, 0x2000_0100, 0x2000_8000]
    );

    // 2. Verify exact IBC 1.68.21 ATAGS page layout (zeroed 0..0x100, exact tags @ 0x100)
    let page = build_ibc_atags_page(
        DEFAULT_STOCK_ATAG_REVISION,
        DEFAULT_STOCK_MEM_SIZE_BYTES,
        Some((PHYS_STOCK_INITRD, 1_579_277)),
        "console=ttymxc1,115200",
    )
    .expect("build ATAGS page");
    assert_eq!(page.len(), KEXEC_PAGE_SIZE);
    assert!(page[..ATAGS_PAGE_OFFSET].iter().all(|&b| b == 0));

    let rd = |off: usize| u32::from_le_bytes(page[off..off + 4].try_into().unwrap());
    let mut off = ATAGS_PAGE_OFFSET;
    // ATAG_CORE
    assert_eq!((rd(off), rd(off + 4), rd(off + 12)), (5, ATAG_CORE, 4096));
    off += 5 * 4;
    // ATAG_REVISION
    assert_eq!(
        (rd(off), rd(off + 4), rd(off + 8)),
        (3, ATAG_REVISION, 0x0006_3000)
    );
    off += 3 * 4;
    // ATAG_MEM
    assert_eq!(
        (rd(off), rd(off + 4), rd(off + 8), rd(off + 12)),
        (4, ATAG_MEM, DEFAULT_STOCK_MEM_SIZE_BYTES, PHYS_DRAM_BASE)
    );
    off += 4 * 4;
    // ATAG_RAMDISK
    assert_eq!(
        (rd(off), rd(off + 4), rd(off + 12)),
        (5, ATAG_RAMDISK, 4096)
    );
    off += 5 * 4;
    // ATAG_INITRD2
    assert_eq!(
        (rd(off), rd(off + 4), rd(off + 8), rd(off + 12)),
        (4, ATAG_INITRD2, PHYS_STOCK_INITRD, 1_579_277)
    );
    off += 4 * 4;
    // ATAG_CMDLINE
    let cmd_words = rd(off) as usize;
    assert_eq!(rd(off + 4), ATAG_CMDLINE);
    let cmd_slice = &page[off + 8..off + cmd_words * 4];
    assert!(cmd_slice.starts_with(b"console=ttymxc1,115200\0"));
    off += cmd_words * 4;
    // ATAG_NONE
    assert_eq!((rd(off), rd(off + 4)), (0, ATAG_NONE));

    // 3. Build a synthetic factory TOOB image (sector 0 + Stock zImage + cmdline + initrd)
    let stock_z = synthetic_zimage_with_end_header(8192, &[]);
    let stock_cmd = b"console=ttymxc1,115200 mem=768M\0";
    let stock_initrd = vec![0x1fu8, 0x8b, 0x08, 0x00, 0xaa, 0xbb, 0xcc, 0xdd];
    let z_secs = stock_z.len().div_ceil(512);
    let c_sec = 1 + z_secs;
    let i_sec = c_sec + 1;
    let i_secs = stock_initrd.len().div_ceil(512);
    let total_secs = i_sec + i_secs + 4;
    let mut toob_img = vec![0xfeu8; total_secs * 512];
    toob_img[0..512].fill(0);
    toob_img[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes());
    toob_img[4..8].copy_from_slice(&3u32.to_le_bytes());
    let write_entry =
        |buf: &mut [u8], idx: usize, kind: u32, pbytes: u32, start: u32, nsec: u32| {
            let e = 0x40 + idx * 20;
            buf[e..e + 4].copy_from_slice(&kind.to_le_bytes());
            buf[e + 4..e + 8].copy_from_slice(&20u32.to_le_bytes());
            buf[e + 8..e + 12].copy_from_slice(&pbytes.to_le_bytes());
            buf[e + 12..e + 16].copy_from_slice(&start.to_le_bytes());
            buf[e + 16..e + 20].copy_from_slice(&nsec.to_le_bytes());
        };
    write_entry(&mut toob_img, 0, 0, stock_z.len() as u32, 1, z_secs as u32);
    write_entry(&mut toob_img, 1, 2, stock_cmd.len() as u32, c_sec as u32, 1);
    write_entry(
        &mut toob_img,
        2,
        1,
        stock_initrd.len() as u32,
        i_sec as u32,
        i_secs as u32,
    );
    toob_img[512..512 + stock_z.len()].copy_from_slice(&stock_z);
    toob_img[c_sec * 512..c_sec * 512 + stock_cmd.len()].copy_from_slice(stock_cmd);
    toob_img[i_sec * 512..i_sec * 512 + stock_initrd.len()].copy_from_slice(&stock_initrd);

    let extracted = extract_stock_from_toob_bytes(&toob_img).expect("extract TOOB stock");
    assert_eq!(extracted.zimage, stock_z);
    assert_eq!(extracted.initrd.as_deref(), Some(stock_initrd.as_slice()));
    assert_eq!(extracted.cmdline, "console=ttymxc1,115200 mem=768M");

    // 4. Plan + MockKexecTransport verification
    let z_sha = Sha256::hash_bytes(&stock_z);
    let i_sha = Sha256::hash_bytes(&stock_initrd);
    let plan = plan_stock_kexec(StockKexecInputs {
        zimage: extracted.zimage.clone(),
        initrd: extracted.initrd.clone(),
        cmdline: extracted.cmdline.clone(),
        mach_type: DEFAULT_STOCK_MACH_TYPE,
        revision: DEFAULT_STOCK_ATAG_REVISION,
        mem_size_bytes: DEFAULT_STOCK_MEM_SIZE_BYTES,
        expected_zimage_sha256: Some(z_sha),
        expected_initrd_sha256: Some(i_sha),
    })
    .expect("plan stock kexec");
    assert_eq!(plan.entry_phys, PHYS_SHIM_PAGE);
    assert_eq!(plan.arch_flags, KEXEC_ARCH_ARM);
    assert_eq!(plan.segments.len(), 4);
    assert_eq!(plan.segments[0].phys_addr, PHYS_ATAGS_PAGE);
    assert_eq!(plan.segments[1].phys_addr, PHYS_SHIM_PAGE);
    assert_eq!(plan.segments[2].phys_addr, PHYS_STOCK_ZIMAGE);
    assert_eq!(plan.segments[3].phys_addr, PHYS_STOCK_INITRD);

    let mut mock = MockKexecTransport::default();
    execute_stock_kexec(&plan, &mut mock, false).expect("execute kexec");
    assert_eq!(
        mock.calls,
        vec![
            "sync",
            "kexec_load",
            "sync",
            "prepare_emmc_user_area",
            "reboot_kexec"
        ]
    );
    assert_eq!(mock.last_entry, Some(PHYS_SHIM_PAGE));
    assert_eq!(mock.last_flags, Some(KEXEC_ARCH_ARM));

    // Verify eMMC PARTITION_ACCESS=0 helper: missing -> Ok(false), regular 512B -> Ok(true),
    // truncated -> Err, symlink -> Err.
    let emmc_dir = TempDir::new("kexec-emmc-switch");
    assert!(!mzd_carrier::switch_emmc_to_user_area(&emmc_dir.path().join("absent")).unwrap());
    let emmc_mock = emmc_dir.path().join("mmcblk0");
    fs::write(&emmc_mock, vec![0x5au8; 4096]).unwrap();
    assert!(mzd_carrier::switch_emmc_to_user_area(&emmc_mock).unwrap());
    let emmc_short = emmc_dir.path().join("short");
    fs::write(&emmc_short, vec![0u8; 64]).unwrap();
    assert!(mzd_carrier::switch_emmc_to_user_area(&emmc_short).is_err());
    let emmc_link = emmc_dir.path().join("link");
    std::os::unix::fs::symlink(&emmc_mock, &emmc_link).unwrap();
    assert!(mzd_carrier::switch_emmc_to_user_area(&emmc_link).is_err());

    let mut mock_load_only = MockKexecTransport::default();
    execute_stock_kexec(&plan, &mut mock_load_only, true).expect("load only");
    assert_eq!(mock_load_only.calls, vec!["sync", "kexec_load"]);

    // 5. Reject bad SHA-256 and segment misalignment / overlap
    let wrong_sha = Sha256::hash_bytes(b"tampered");
    assert!(matches!(
        plan_stock_kexec(StockKexecInputs {
            zimage: extracted.zimage,
            initrd: extracted.initrd,
            cmdline: extracted.cmdline,
            mach_type: DEFAULT_STOCK_MACH_TYPE,
            revision: DEFAULT_STOCK_ATAG_REVISION,
            mem_size_bytes: DEFAULT_STOCK_MEM_SIZE_BYTES,
            expected_zimage_sha256: Some(wrong_sha),
            expected_initrd_sha256: None,
        }),
        Err(KexecStockError::IntegrityMismatch(_))
    ));
    assert!(
        validate_kexec_segments(&[KexecSegmentSpec {
            name: "unaligned",
            phys_addr: 0x1000_0100,
            mem_size: 4096,
            data: vec![0; 16],
        }])
        .is_err()
    );
    assert!(
        validate_kexec_segments(&[
            KexecSegmentSpec {
                name: "a",
                phys_addr: 0x1000_0000,
                mem_size: 8192,
                data: vec![0; 4096],
            },
            KexecSegmentSpec {
                name: "b",
                phys_addr: 0x1000_1000,
                mem_size: 4096,
                data: vec![0; 16],
            },
        ])
        .is_err()
    );

    // 6. CLI E2E: `--ffx00-image --dry-run` and FMVSS 111 Reverse deferral (exit 13)
    let work = TempDir::new("kexec-stock-cli");
    let img_path = work.path().join("ffx00-factory.bin");
    fs::write(&img_path, &toob_img).unwrap();
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let dry = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            img_path.to_str().unwrap(),
            "--zimage-sha256",
            &z_sha.to_string(),
            "--initrd-sha256",
            &i_sha.to_string(),
            "--dry-run",
        ])
        .output()
        .expect("run kexec-stock --dry-run");
    assert!(
        dry.status.success(),
        "kexec-stock dry-run failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("KEXEC_STOCK_DRY_RUN: entry=0x10003000 mach_type=0x0efd"));
    assert!(dry_out.contains("segments=4"));

    // Reverse engaged (raw active-high gpio43 = '1') -> exit 13!
    let rev_dir = work.path().join("gpio43");
    fs::create_dir_all(&rev_dir).unwrap();
    let rev_val = rev_dir.join("value");
    fs::write(&rev_val, "1\n").unwrap();
    let rev_out = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            img_path.to_str().unwrap(),
            "--reverse-gpio",
            rev_val.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("run kexec-stock with Reverse");
    assert_eq!(rev_out.status.code(), Some(13));
    assert!(String::from_utf8_lossy(&rev_out.stderr).contains("REVERSE_ENGAGED"));
}

#[test]
fn stock_linux_3_0_35_128kib_stack_safety_for_verify_and_vault() {
    use mzd_carrier::{MAX_VAULT_HANDOFF_BYTES, read_vault_handoff_mem, write_vault_handoff_mem};

    // Stock Mazda Linux 3.0.35 defaults to `ulimit -s 128` (128 KiB RLIMIT_STACK).
    // Verify streaming payload hashing (`verify_all_streaming`) and 8 KiB vault handoff I/O
    // (`write_vault_handoff_mem` / `read_vault_handoff_mem`) stay safely within a 128 KiB stack.
    let fix = Fixture::create("stock-128kib-stack", SafetyPolicy::default());
    let manifest_raw = fs::read_to_string(&fix.manifest_path).unwrap();
    let manifest = BootManifest::parse(&manifest_raw).unwrap();
    let boot_dir = fix.boot_dir().to_path_buf();
    let vault_backing = fix.boot_dir().join("vault-backing.bin");
    fs::write(&vault_backing, vec![0u8; MAX_VAULT_HANDOFF_BYTES]).unwrap();

    let boot_dir_t = boot_dir.clone();
    let vault_t = vault_backing.clone();
    let handle = std::thread::Builder::new()
        .name("gl-boot-128k-stack".to_string())
        .stack_size(128 * 1024)
        .spawn(move || {
            let verified = verify_all_streaming(&boot_dir_t, &manifest)
                .expect("verify_all_streaming under 128 KiB stack");
            assert!(verified.total_bytes > 0);

            let blob = vec![0xA5u8; 512];
            write_vault_handoff_mem(&vault_t, 0, Some(&blob))
                .expect("write_vault_handoff_mem under 128 KiB stack");
            let read = read_vault_handoff_mem(Some(&vault_t), 0, true)
                .expect("read_vault_handoff_mem scrub under 128 KiB stack");
            assert_eq!(&read[..blob.len()], blob.as_slice());
            let after_scrub = read_vault_handoff_mem(Some(&vault_t), 0, false).unwrap();
            assert!(after_scrub.iter().all(|&b| b == 0));
        })
        .expect("spawn 128 KiB stack thread");
    handle.join().expect("128 KiB stack thread panicked");

    #[cfg(target_os = "linux")]
    {
        let bin = env!("CARGO_BIN_EXE_mzd-carrier");
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg("ulimit -s 128 && exec \"$@\"")
            .arg("--")
            .arg(bin)
            .args([
                "verify",
                "--boot-dir",
                boot_dir.to_str().unwrap(),
                "--manifest",
                fix.manifest_path.to_str().unwrap(),
            ])
            .output()
            .expect("run mzd-carrier verify under ulimit -s 128");
        assert!(
            out.status.success(),
            "mzd-carrier verify under ulimit -s 128 failed ({:?}): stdout={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn phase2b_kexec_stock_emmc_user_area_switch_and_missing_dev_fallback() {
    use mzd_carrier::{
        DEFAULT_STOCK_ATAG_REVISION, DEFAULT_STOCK_MACH_TYPE, DEFAULT_STOCK_MEM_SIZE_BYTES,
        KexecStockError, MockKexecTransport, StockKexecInputs, execute_stock_kexec,
        plan_stock_kexec, switch_emmc_to_user_area,
    };

    let work = TempDir::new("kexec-stock-emmc-switch");

    // 1. Missing eMMC device node (e.g., Phase 2A SD-only build) returns Ok(false).
    assert!(!switch_emmc_to_user_area(&work.path().join("nonexistent-mmcblk0")).unwrap());

    // 2. Present 512+ B mock eMMC returns Ok(true).
    let good_emmc = work.path().join("mock-mmcblk0");
    fs::write(&good_emmc, vec![0x5Au8; 4096]).unwrap();
    assert!(switch_emmc_to_user_area(&good_emmc).unwrap());

    // 3. Truncated < 512 B node fails closed.
    let short_emmc = work.path().join("short-mmcblk0");
    fs::write(&short_emmc, vec![0u8; 128]).unwrap();
    assert!(matches!(
        switch_emmc_to_user_area(&short_emmc),
        Err(KexecStockError::Io(_))
    ));

    // 4. Symlink fails closed.
    let sym_emmc = work.path().join("sym-mmcblk0");
    std::os::unix::fs::symlink(&good_emmc, &sym_emmc).unwrap();
    assert!(matches!(
        switch_emmc_to_user_area(&sym_emmc),
        Err(KexecStockError::InvalidInput(_))
    ));

    // 5. execute_stock_kexec invokes prepare_emmc_user_area right after final sync and before reboot!
    let zimg = synthetic_zimage_bytes(b"STOCK-EMMC-HANDOFF");
    let plan = plan_stock_kexec(StockKexecInputs {
        zimage: zimg,
        initrd: None,
        cmdline: "console=ttymxc1,115200".to_string(),
        mach_type: DEFAULT_STOCK_MACH_TYPE,
        revision: DEFAULT_STOCK_ATAG_REVISION,
        mem_size_bytes: DEFAULT_STOCK_MEM_SIZE_BYTES,
        expected_zimage_sha256: None,
        expected_initrd_sha256: None,
    })
    .unwrap();
    let mut mock = MockKexecTransport::default();
    execute_stock_kexec(&plan, &mut mock, false).unwrap();
    assert_eq!(
        mock.calls,
        vec![
            "sync",
            "kexec_load",
            "sync",
            "prepare_emmc_user_area",
            "reboot_kexec",
        ]
    );
}

#[test]
fn phase2b_clean_room_flash_helper_initrd_uninstall_update_and_cli_e2e() {
    use mzd_carrier::{
        FlashHelperAction, FlashHelperBuildInputs, KexecStockError, Sha256,
        build_flash_helper_initrd, extract_stock_from_toob_bytes, patch_cmdline_for_flash_helper,
        validate_factory_sector0_for_helper,
    };

    // Helper: parse SVR4 newc CPIO entries up to TRAILER!!! and return (entries, end_offset).
    fn parse_newc(buf: &[u8]) -> (Vec<(String, u32, Vec<u8>)>, usize) {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos + 110 <= buf.len() {
            assert_eq!(&buf[pos..pos + 6], b"070701", "bad newc magic at {pos}");
            let mode =
                u32::from_str_radix(std::str::from_utf8(&buf[pos + 14..pos + 22]).unwrap(), 16)
                    .unwrap();
            let fsize =
                usize::from_str_radix(std::str::from_utf8(&buf[pos + 54..pos + 62]).unwrap(), 16)
                    .unwrap();
            let nsize =
                usize::from_str_radix(std::str::from_utf8(&buf[pos + 94..pos + 102]).unwrap(), 16)
                    .unwrap();
            let name = std::str::from_utf8(&buf[pos + 110..pos + 110 + nsize - 1])
                .unwrap()
                .to_string();
            let data_start = (pos + 110 + nsize + 3) & !3;
            let data = buf[data_start..data_start + fsize].to_vec();
            pos = (data_start + fsize + 3) & !3;
            if name == "TRAILER!!!" {
                return (out, pos);
            }
            out.push((name, mode, data));
        }
        panic!("missing TRAILER!!! in newc CPIO");
    }

    // Build synthetic Stock 3.0.35 TOOB image (sector 0 + zImage + cmdline + gzip-magic initrd).
    let stock_zimg = synthetic_zimage_bytes(b"STOCK-3.0.35-ZIMAGE-FH");
    let stock_cmd = b"console=ttymxc1,115200 lpj=8495104 ldb=sin0 init=/old rdinit=/legacy";
    let mut stock_initrd = vec![0x1f, 0x8b, 0x08, 0x00]; // gzip magic
    stock_initrd.extend((0..2048).map(|i| (i as u8).wrapping_mul(31)));

    let z_secs = stock_zimg.len().div_ceil(512);
    let c_start = 1 + z_secs;
    let i_start = c_start + 1;
    let i_secs = stock_initrd.len().div_ceil(512);
    let total_secs = i_start + i_secs;
    let mut toob_img = vec![0u8; total_secs * 512];
    toob_img[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes());
    toob_img[4..8].copy_from_slice(&3u32.to_le_bytes());
    let mut put_entry = |idx: usize, kind: u32, pbytes: usize, start: usize, nsec: usize| {
        let off = 0x40 + idx * 20;
        toob_img[off..off + 4].copy_from_slice(&kind.to_le_bytes());
        toob_img[off + 4..off + 8].copy_from_slice(&20u32.to_le_bytes());
        toob_img[off + 8..off + 12].copy_from_slice(&(pbytes as u32).to_le_bytes());
        toob_img[off + 12..off + 16].copy_from_slice(&(start as u32).to_le_bytes());
        toob_img[off + 16..off + 20].copy_from_slice(&(nsec as u32).to_le_bytes());
    };
    put_entry(0, 0, stock_zimg.len(), 1, z_secs);
    put_entry(1, 2, stock_cmd.len(), c_start, 1);
    put_entry(2, 1, stock_initrd.len(), i_start, i_secs);
    toob_img[512..512 + stock_zimg.len()].copy_from_slice(&stock_zimg);
    toob_img[c_start * 512..c_start * 512 + stock_cmd.len()].copy_from_slice(stock_cmd);
    toob_img[i_start * 512..i_start * 512 + stock_initrd.len()].copy_from_slice(&stock_initrd);

    let extracted = extract_stock_from_toob_bytes(&toob_img).expect("extract TOOB");
    validate_factory_sector0_for_helper(&extracted.factory_sector0).expect("valid Stock s0");
    assert_eq!(extracted.initrd.as_deref(), Some(stock_initrd.as_slice()));

    // Cmdline patcher strips old rdinit=/init=/usbcore.authorized_default=* and appends
    // usbcore.authorized_default=1 + rdinit=/gl-flash-helper.
    let patched = patch_cmdline_for_flash_helper(&extracted.cmdline);
    assert_eq!(
        patched,
        "console=ttymxc1,115200 lpj=8495104 ldb=sin0 usbcore.authorized_default=1 rdinit=/gl-flash-helper"
    );
    assert_eq!(
        patch_cmdline_for_flash_helper("quiet usbcore.authorized_default=0"),
        "quiet console=ttymxc1,115200 usbcore.authorized_default=1 rdinit=/gl-flash-helper"
    );

    // Fake static ARMv7 ELF for option-a2-ffx00
    let mut fake_elf = vec![0x7f, b'E', b'L', b'F', 1, 1, 1, 0];
    fake_elf.resize(1024, 0xCC);
    let stock_sha = Sha256::hash_bytes(&toob_img[512..]);

    // 1. Uninstall flash-helper initrd: overlay_cpio || stock_initrd
    let un_res = build_flash_helper_initrd(&FlashHelperBuildInputs {
        stock_initrd: &stock_initrd,
        factory_sector0: &extracted.factory_sector0,
        option_a2_bin: &fake_elf,
        action: FlashHelperAction::Uninstall {
            restore_erased_fill: true,
            scrub_boot1: true,
            os_name: Some("Greenlight".to_string()),
        },
        expected_stock_sha256: Some(stock_sha),
    })
    .expect("build uninstall initrd");
    let (entries, end_off) = parse_newc(&un_res.initrd);
    assert_eq!(end_off, un_res.overlay_bytes);
    assert_eq!(
        &un_res.initrd[end_off..],
        stock_initrd.as_slice(),
        "Stock gzip initrd must follow overlay cleanly with zero trailing bytes"
    );
    let map: std::collections::HashMap<_, _> =
        entries.into_iter().map(|(k, m, d)| (k, (m, d))).collect();
    assert_eq!(map["gl-flash-helper"].0, 0o100_755);
    assert_eq!(map["gl-flash-helper"].1, fake_elf);
    assert_eq!(
        map["gl-fh/factory-sector0.bin"].1,
        extracted.factory_sector0
    );
    let env_txt = std::str::from_utf8(&map["gl-fh/action.env"].1).unwrap();
    assert!(env_txt.contains("GL_FH_ACTION=uninstall\n"));
    assert!(env_txt.contains("GL_FH_RESTORE_ERASED_FILL=1\n"));
    assert!(env_txt.contains(&format!("GL_FH_EXPECTED_STOCK_SHA256={stock_sha}\n")));

    // 2. Update (Split-TOOB) flash-helper initrd
    let upd_kern = synthetic_zimage_bytes(b"LINUX7-UPDATE-V2");
    let upd_ir = vec![0x28u8, 0xb5, 0x2f, 0xfd, 1, 2, 3, 4, 5, 6, 7, 8];
    let upd_k_sha = Sha256::hash_bytes(&upd_kern);
    let upd_i_sha = Sha256::hash_bytes(&upd_ir);

    let upd_res = build_flash_helper_initrd(&FlashHelperBuildInputs {
        stock_initrd: &stock_initrd,
        factory_sector0: &extracted.factory_sector0,
        option_a2_bin: &fake_elf,
        action: FlashHelperAction::Update {
            kernel: upd_kern.clone(),
            initramfs: Some(upd_ir.clone()),
            target_cmdline: "greenlight.direct_ibc=1 ver=2".to_string(),
            expected_kernel_sha256: upd_k_sha,
            expected_initramfs_sha256: Some(upd_i_sha),
            embed_stock_cpio: true,
            os_name: Some("MyOS".to_string()),
        },
        expected_stock_sha256: Some(stock_sha),
    })
    .expect("build update initrd");
    let (u_entries, u_end) = parse_newc(&upd_res.initrd);
    assert_eq!(&upd_res.initrd[u_end..], stock_initrd.as_slice());
    let umap: std::collections::HashMap<_, _> =
        u_entries.into_iter().map(|(k, m, d)| (k, (m, d))).collect();
    assert_eq!(umap["gl-fh/kernel.dtb"].1, upd_kern);
    assert_eq!(umap["gl-fh/initramfs.bin"].1, upd_ir);
    let uenv = std::str::from_utf8(&umap["gl-fh/action.env"].1).unwrap();
    assert!(uenv.contains("GL_FH_ACTION=update\n"));
    assert!(uenv.contains("GL_FH_CMDLINE=greenlight.direct_ibc=1 ver=2\n"));
    assert!(uenv.contains(&format!("GL_FH_KERNEL_SHA256={upd_k_sha}\n")));
    assert!(uenv.contains(&format!("GL_FH_INITRAMFS_SHA256={upd_i_sha}\n")));

    // 3. Fail-closed rejections: non-ELF binary, bad sector 0, tampered SHA, unsafe cmdline
    assert!(matches!(
        build_flash_helper_initrd(&FlashHelperBuildInputs {
            stock_initrd: &stock_initrd,
            factory_sector0: &extracted.factory_sector0,
            option_a2_bin:
                b"not-an-elf-binary-at-all-pad-pad-pad-pad-pad-pad-pad-pad-pad-pad-pad-pad",
            action: FlashHelperAction::Uninstall {
                restore_erased_fill: false,
                scrub_boot1: false,
                os_name: None,
            },
            expected_stock_sha256: None,
        }),
        Err(KexecStockError::InvalidInput(_))
    ));
    let mut bad_s0 = extracted.factory_sector0;
    bad_s0[0x40 + 12..0x40 + 16].copy_from_slice(&8208u32.to_le_bytes()); // Option A2, not Stock!
    assert!(matches!(
        validate_factory_sector0_for_helper(&bad_s0),
        Err(KexecStockError::InvalidInput(_))
    ));
    let wrong_sha = Sha256::hash_bytes(b"wrong");
    assert!(matches!(
        build_flash_helper_initrd(&FlashHelperBuildInputs {
            stock_initrd: &stock_initrd,
            factory_sector0: &extracted.factory_sector0,
            option_a2_bin: &fake_elf,
            action: FlashHelperAction::Update {
                kernel: upd_kern.clone(),
                initramfs: None,
                target_cmdline: "greenlight.direct_ibc=1".to_string(),
                expected_kernel_sha256: wrong_sha,
                expected_initramfs_sha256: None,
                embed_stock_cpio: true,
                os_name: None,
            },
            expected_stock_sha256: None,
        }),
        Err(KexecStockError::IntegrityMismatch(_))
    ));
    assert!(matches!(
        build_flash_helper_initrd(&FlashHelperBuildInputs {
            stock_initrd: &stock_initrd,
            factory_sector0: &extracted.factory_sector0,
            option_a2_bin: &fake_elf,
            action: FlashHelperAction::Update {
                kernel: upd_kern.clone(),
                initramfs: None,
                target_cmdline: "greenlight.direct_ibc=1;rm -rf /".to_string(),
                expected_kernel_sha256: upd_k_sha,
                expected_initramfs_sha256: None,
                embed_stock_cpio: true,
                os_name: None,
            },
            expected_stock_sha256: None,
        }),
        Err(KexecStockError::InvalidInput(_))
    ));

    // 4. CLI E2E `--dry-run` for locked Uninstall & Split-TOOB Update invocations!
    let work = TempDir::new("kexec-stock-fh-cli");
    let toob_path = work.path().join("ffx00-stock.bin");
    let a2_path = work.path().join("option-a2-ffx00");
    let k_path = work.path().join("zImage-v2-dtb");
    let ir_path = work.path().join("initramfs-v2.cpio.zst");
    fs::write(&toob_path, &toob_img).unwrap();
    fs::write(&a2_path, &fake_elf).unwrap();
    fs::write(&k_path, &upd_kern).unwrap();
    fs::write(&ir_path, &upd_ir).unwrap();

    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let out_un = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            toob_path.to_str().unwrap(),
            "--flash-helper-action",
            "uninstall",
            "--restore-erased-fill",
            "--option-a2-bin",
            a2_path.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("run kexec-stock uninstall dry-run");
    assert!(
        out_un.status.success(),
        "uninstall dry-run failed: {}",
        String::from_utf8_lossy(&out_un.stderr)
    );
    let stdout_un = String::from_utf8_lossy(&out_un.stdout);
    assert!(stdout_un.contains("flash_helper_action=uninstall"));
    assert!(stdout_un.contains("segments=4"));

    let out_up = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            toob_path.to_str().unwrap(),
            "--flash-helper-action",
            "update",
            "--kernel",
            k_path.to_str().unwrap(),
            "--initramfs",
            ir_path.to_str().unwrap(),
            "--cmdline",
            "greenlight.direct_ibc=1 ver=2",
            "--expected-kernel-sha256",
            &upd_k_sha.to_string(),
            "--expected-initramfs-sha256",
            &upd_i_sha.to_string(),
            "--option-a2-bin",
            a2_path.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("run kexec-stock update dry-run");
    assert!(
        out_up.status.success(),
        "update dry-run failed: {}",
        String::from_utf8_lossy(&out_up.stderr)
    );
    let stdout_up = String::from_utf8_lossy(&out_up.stdout);
    assert!(stdout_up.contains("flash_helper_action=update"));
    assert!(stdout_up.contains("segments=4"));

    // Fail-closed: update missing --expected-kernel-sha256 rejected with exit 1.
    let bad_cli = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            toob_path.to_str().unwrap(),
            "--flash-helper-action",
            "update",
            "--kernel",
            k_path.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("run bad update CLI");
    assert_eq!(bad_cli.status.code(), Some(1));
}

#[test]
fn vault_stage_prefers_mzd_vault_and_falls_back_to_legacy() {
    use mzd_carrier::platform::ChainloadPlatform;
    use mzd_carrier::{
        DEFAULT_VAULT_CACHE_FILENAME, LEGACY_VAULT_CACHE_FILENAME, MockPlatform, VaultBundle,
        VaultEntry, VaultEntryKind,
    };

    assert_eq!(DEFAULT_VAULT_CACHE_FILENAME, "mzd-vault.bin");
    assert_eq!(LEGACY_VAULT_CACHE_FILENAME, "greenlight-vault.bin");

    let work = TempDir::new("vault-legacy-fallback");
    let legacy_bundle = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::Timezone,
            mode: 0o644,
            rel_path: String::new(),
            data: b"UTC0".to_vec(),
        }],
    };
    let legacy_bytes = legacy_bundle.encode().unwrap();
    fs::write(work.path().join(LEGACY_VAULT_CACHE_FILENAME), &legacy_bytes).unwrap();

    // 1. Only legacy greenlight-vault.bin exists -> staged read-only as migration fallback.
    let mut plat = MockPlatform::default();
    let n = plat.stage_vault_for_boot(work.path()).unwrap();
    assert_eq!(n, legacy_bytes.len());
    assert_eq!(
        plat.mock_vault_blob.as_deref(),
        Some(legacy_bytes.as_slice())
    );

    // 2. When mzd-vault.bin exists alongside legacy file -> mzd-vault.bin takes priority.
    let primary_bundle = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::Timezone,
            mode: 0o644,
            rel_path: String::new(),
            data: b"CST6CDT".to_vec(),
        }],
    };
    let primary_bytes = primary_bundle.encode().unwrap();
    fs::write(
        work.path().join(DEFAULT_VAULT_CACHE_FILENAME),
        &primary_bytes,
    )
    .unwrap();
    let mut plat2 = MockPlatform::default();
    let n2 = plat2.stage_vault_for_boot(work.path()).unwrap();
    assert_eq!(n2, primary_bytes.len());
    assert_eq!(
        plat2.mock_vault_blob.as_deref(),
        Some(primary_bytes.as_slice())
    );
}

#[test]
fn flash_helper_initrd_builds_path_a_install_and_uninstall_overlays() {
    use mzd_carrier::flash_helper::{
        FlashHelperAction, FlashHelperBuildInputs, build_flash_helper_initrd,
    };

    let mut s0 = [0u8; 512];
    s0[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes()); // "TOOB"
    s0[4..8].copy_from_slice(&1u32.to_le_bytes());
    s0[0x40..0x44].copy_from_slice(&0u32.to_le_bytes()); // type=0 kernel
    s0[0x44..0x48].copy_from_slice(&20u32.to_le_bytes());
    s0[0x48..0x4c].copy_from_slice(&512u32.to_le_bytes());
    s0[0x4c..0x50].copy_from_slice(&1u32.to_le_bytes());
    s0[0x50..0x54].copy_from_slice(&1u32.to_le_bytes());

    let mut fake_elf = vec![0u8; 128];
    fake_elf[0..4].copy_from_slice(b"\x7fELF");
    let stock_initrd = vec![
        0x1fu8, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    let kern = vec![0x55u8; 4096];
    let ir = vec![0x66u8; 2048];
    let k_sha = Sha256::hash_bytes(&kern);
    let ir_sha = Sha256::hash_bytes(&ir);

    // 1. PathAInstall overlay
    let res_i = build_flash_helper_initrd(&FlashHelperBuildInputs {
        stock_initrd: &stock_initrd,
        factory_sector0: &s0,
        option_a2_bin: &fake_elf,
        action: FlashHelperAction::PathAInstall {
            kernel: kern.clone(),
            initramfs: ir.clone(),
            target_cmdline: "mzd.direct_ibc=1".to_string(),
            expected_kernel_sha256: k_sha,
            expected_initramfs_sha256: ir_sha,
            rootfs_rel: "rootfs.tar".to_string(),
            expected_rootfs_sha256: Some(ir_sha),
            os_id: Some("greenlight".to_string()),
            os_name: Some("Greenlight".to_string()),
            os_version: Some("0.5.0".to_string()),
            scratch_dev: Some("/dev/sda1".to_string()),
        },
        expected_stock_sha256: None,
    })
    .expect("build PathAInstall overlay");
    let txt_i = String::from_utf8_lossy(&res_i.initrd[..res_i.overlay_bytes]);
    assert!(txt_i.contains("GL_FH_ACTION=path-a-install"));
    assert!(txt_i.contains("GL_FH_ROOTFS_REL=rootfs.tar"));
    assert!(txt_i.contains(&format!("GL_FH_ROOTFS_SHA256={ir_sha}")));
    assert!(txt_i.contains("GL_FH_OS_ID=greenlight"));
    assert!(txt_i.contains("GL_FH_OS_VERSION=0.5.0"));
    assert!(txt_i.contains("GL_FH_SCRATCH_DEV=/dev/sda1"));

    // Reject traversal rootfs_rel & unsafe scratch_dev!
    assert!(
        build_flash_helper_initrd(&FlashHelperBuildInputs {
            stock_initrd: &stock_initrd,
            factory_sector0: &s0,
            option_a2_bin: &fake_elf,
            action: FlashHelperAction::PathAInstall {
                kernel: kern,
                initramfs: ir,
                target_cmdline: "mzd.direct_ibc=1".to_string(),
                expected_kernel_sha256: k_sha,
                expected_initramfs_sha256: ir_sha,
                rootfs_rel: "../escape".to_string(),
                expected_rootfs_sha256: None,
                os_id: None,
                os_name: None,
                os_version: None,
                scratch_dev: None,
            },
            expected_stock_sha256: None,
        })
        .is_err()
    );

    // 2. PathAUninstall overlay
    let res_u = build_flash_helper_initrd(&FlashHelperBuildInputs {
        stock_initrd: &stock_initrd,
        factory_sector0: &s0,
        option_a2_bin: &fake_elf,
        action: FlashHelperAction::PathAUninstall {
            os_name: Some("Greenlight 0.5.0".to_string()),
            scratch_dev: Some("/dev/sdb1".to_string()),
        },
        expected_stock_sha256: None,
    })
    .expect("build PathAUninstall overlay");
    let txt_u = String::from_utf8_lossy(&res_u.initrd[..res_u.overlay_bytes]);
    assert!(txt_u.contains("GL_FH_ACTION=path-a-uninstall"));
    assert!(txt_u.contains("GL_FH_SCRATCH_DEV=/dev/sdb1"));

    // P1-2 Trap B: ensure_internal_fastboot_cmdline strips live flags & always appends direct_ibc=1
    let res_norm = build_flash_helper_initrd(&FlashHelperBuildInputs {
        stock_initrd: &stock_initrd,
        factory_sector0: &s0,
        option_a2_bin: &fake_elf,
        action: FlashHelperAction::PathAInstall {
            kernel: vec![0x55u8; 4096],
            initramfs: vec![0x66u8; 2048],
            target_cmdline: "console=ttymxc1,115200 mzd_boot.live_usb=1 mzd_boot.stock_pid1=1"
                .to_string(),
            expected_kernel_sha256: k_sha,
            expected_initramfs_sha256: ir_sha,
            rootfs_rel: "rootfs".to_string(),
            expected_rootfs_sha256: None,
            os_id: None,
            os_name: Some("Greenlight".to_string()),
            os_version: None,
            scratch_dev: None,
        },
        expected_stock_sha256: None,
    })
    .expect("build normalized PathAInstall overlay");
    let txt_norm = String::from_utf8_lossy(&res_norm.initrd[..res_norm.overlay_bytes]);
    assert!(txt_norm.contains("GL_FH_CMDLINE=console=ttymxc1,115200 mzd.direct_ibc=1\n"));
}

#[test]
fn p1_2_carrier_extra_cmdline_patches_staged_dtb_bootargs_in_ram() {
    let dir = TempDir::new("carrier-extra-cmdline");
    let boot = dir.path();

    // Minimal valid FDT v17 with /chosen/bootargs containing direct_ibc=1 (tests Trap A override!)
    let dtb = mzd_boot_kexec::fdt::patch_fdt_chosen(
        &minimal_valid_fdt_with_chosen_bootargs("console=ttymxc1,115200 greenlight.direct_ibc=1"),
        &[],
        None,
    )
    .expect("valid test DTB");
    let mut kern = vec![0u8; 8192];
    kern[0x24..0x28].copy_from_slice(&0x016f_2818u32.to_le_bytes()); // ARM zImage magic
    kern[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    let klen = kern.len() as u32;
    kern[0x2c..0x30].copy_from_slice(&klen.to_le_bytes());
    let mut kmod = vec![0x7fu8, b'E', b'L', b'F'];
    kmod.extend_from_slice(b"glkx_abi=v2_cached\0");
    kmod.resize(256, 0);

    fs::write(boot.join("zImage"), &kern).unwrap();
    fs::write(boot.join("board.dtb"), &dtb).unwrap();
    fs::write(boot.join("oc_kexec_jump.ko"), &kmod).unwrap();

    let toml = format!(
        "schema = 1\nboard = \"mazda-gen1-imx6q\"\nname = \"TestOS\"\nkexec_module = \"oc_kexec_jump.ko\"\nkernel = \"zImage\"\ndtb = \"board.dtb\"\n\n[sha256]\nkexec_module = \"{}\"\nkernel = \"{}\"\ndtb = \"{}\"\n\n[safety]\nmax_unsettled_boots = 3\ndefer_on_reverse = true\nescape_hatch = \"none\"\n",
        Sha256::hash_bytes(&kmod),
        Sha256::hash_bytes(&kern),
        Sha256::hash_bytes(&dtb),
    );
    fs::write(boot.join("cmu-boot.toml"), toml).unwrap();

    let mut plat = MockPlatform {
        extra_cmdline: Some("mzd_boot.stock_pid1=1".to_string()),
        ..MockPlatform::default()
    };
    let outcome = execute_boot(boot, &boot.join("cmu-boot.toml"), "", &mut plat);
    assert!(
        matches!(outcome, BootOutcome::Chainloaded { .. }),
        "expected Chainloaded, got {outcome:?}"
    );
    let pinned = plat
        .mock_pinned_v2_payload
        .as_ref()
        .expect("pinned staged GLK2 payload");
    let staged_dtb = &pinned.as_bytes()[kern.len()..];
    let bootargs = mzd_boot_kexec::fdt::read_chosen_bootargs(staged_dtb)
        .expect("parse patched staged DTB")
        .expect("chosen/bootargs present");
    assert!(
        bootargs.contains("mzd_boot.stock_pid1=1"),
        "got: {bootargs}"
    );
    // Verified DTB file on disk stayed 100% untouched!
    assert_eq!(fs::read(boot.join("board.dtb")).unwrap(), dtb);
}

#[test]
fn manifest_and_verifier_support_separate_mzd_boot_initramfs_without_overwriting_live_try() {
    let dir = TempDir::new("separate-mb-ir");
    let boot = dir.path();

    let ko = [0x7f, b'E', b'L', b'F', 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut kern = vec![0x55u8; 8192];
    let kern_len = kern.len() as u32;
    kern[0x24..0x28].copy_from_slice(&0x016f_2818u32.to_le_bytes());
    kern[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    kern[0x2c..0x30].copy_from_slice(&kern_len.to_le_bytes());
    let dtb = minimal_valid_fdt_with_chosen_bootargs("console=ttymxc1,115200");
    let live_ir = b"070701-large-live-usb-guest-initramfs";
    let slim_mb_ir = b"070701-slim-mzd-boot-initramfs";

    fs::write(boot.join("oc_kexec_jump.ko"), ko).unwrap();
    fs::write(boot.join("zImage"), &kern).unwrap();
    fs::write(boot.join("board.dtb"), &dtb).unwrap();
    fs::write(boot.join("guest-initramfs.cpio.zst"), live_ir).unwrap();
    fs::write(boot.join("mzd-boot-initramfs.cpio.zst"), slim_mb_ir).unwrap();

    let manifest_txt = format!(
        "schema = 1\n\
         name = \"Greenlight\"\n\
         version = \"0.5.0\"\n\
         mzd_boot_version = \"0.4.0\"\n\
         board = \"mazda-gen1-imx6q\"\n\
         kexec_mode = \"staged\"\n\
         kexec_module = \"oc_kexec_jump.ko\"\n\
         kernel = \"zImage\"\n\
         dtb = \"board.dtb\"\n\
         initramfs = \"guest-initramfs.cpio.zst\"\n\
         mzd_boot_initramfs = \"mzd-boot-initramfs.cpio.zst\"\n\
         \n\
         [sha256]\n\
         kexec_module = \"{}\"\n\
         kernel = \"{}\"\n\
         dtb = \"{}\"\n\
         initramfs = \"{}\"\n\
         mzd_boot_initramfs = \"{}\"\n",
        Sha256::hash_bytes(&ko),
        Sha256::hash_bytes(&kern),
        Sha256::hash_bytes(&dtb),
        Sha256::hash_bytes(live_ir),
        Sha256::hash_bytes(slim_mb_ir),
    );

    let manifest = BootManifest::parse(&manifest_txt).expect("parse 5-payload manifest");
    assert_eq!(manifest.mzd_boot_version.as_deref(), Some("0.4.0"));
    assert_eq!(
        manifest.mzd_boot_initramfs.as_ref().map(|p| p.as_str()),
        Some("mzd-boot-initramfs.cpio.zst")
    );
    assert_eq!(manifest.payloads().len(), 5);
    // Round-trip serializer preserves all optional fields cleanly.
    let reparsed = BootManifest::parse(&manifest.to_toml_string()).expect("reparse serialized");
    assert_eq!(reparsed, manifest);

    // Unpaired mzd_boot_initramfs MUST fail closed!
    let unpaired =
        manifest_txt.replace("mzd_boot_initramfs = \"mzd-boot-initramfs.cpio.zst\"\n", "");
    assert!(matches!(
        BootManifest::parse(&unpaired),
        Err(ManifestError::MissingField("mzd_boot_initramfs"))
    ));

    // Streaming verification verifies all 5 payloads.
    let rep = verify_all_streaming(boot, &manifest).expect("verify_all_streaming 5 payloads");
    assert_eq!(rep.payloads.len(), 5);
    assert!(
        rep.payloads
            .iter()
            .any(|p| p.kind == PayloadKind::MzdBootInitramfs)
    );

    // Boot payload loader stream-verifies `mzd_boot_initramfs` while keeping `staged_buffers.initramfs_bytes`
    // strictly equal to `guest-initramfs.cpio.zst` (Live-USB Try)!
    let loaded = mzd_carrier::verify::verify_and_load_boot_payloads(boot, &manifest)
        .expect("verify_and_load_boot_payloads");
    assert_eq!(
        loaded.staged_buffers.initramfs_bytes.as_deref(),
        Some(live_ir.as_slice())
    );

    // Tampering `mzd_boot_initramfs` MUST fail closed in both verify & boot loader!
    fs::write(boot.join("mzd-boot-initramfs.cpio.zst"), b"corrupt").unwrap();
    assert!(matches!(
        verify_all_streaming(boot, &manifest),
        Err(VerifyError::HashMismatch {
            kind: PayloadKind::MzdBootInitramfs,
            ..
        })
    ));
    assert!(matches!(
        mzd_carrier::verify::verify_and_load_boot_payloads(boot, &manifest),
        Err(VerifyError::HashMismatch {
            kind: PayloadKind::MzdBootInitramfs,
            ..
        })
    ));
}

fn minimal_valid_fdt_with_chosen_bootargs(bootargs: &str) -> Vec<u8> {
    let mut strings = Vec::new();
    let nameoff = strings.len() as u32;
    strings.extend_from_slice(b"bootargs\0");

    let mut dt_struct = Vec::new();
    // FDT_BEGIN_NODE ""
    dt_struct.extend_from_slice(&1u32.to_be_bytes());
    dt_struct.extend_from_slice(&[0u8; 4]);
    // FDT_BEGIN_NODE "chosen"
    dt_struct.extend_from_slice(&1u32.to_be_bytes());
    dt_struct.extend_from_slice(b"chosen\0\0");
    // FDT_PROP "bootargs"
    dt_struct.extend_from_slice(&3u32.to_be_bytes());
    let mut val = bootargs.as_bytes().to_vec();
    val.push(0);
    dt_struct.extend_from_slice(&(val.len() as u32).to_be_bytes());
    dt_struct.extend_from_slice(&nameoff.to_be_bytes());
    dt_struct.extend_from_slice(&val);
    while dt_struct.len() % 4 != 0 {
        dt_struct.push(0);
    }
    // FDT_END_NODE chosen, FDT_END_NODE root, FDT_END
    dt_struct.extend_from_slice(&2u32.to_be_bytes());
    dt_struct.extend_from_slice(&2u32.to_be_bytes());
    dt_struct.extend_from_slice(&9u32.to_be_bytes());

    let off_mem_rsvmap = 40u32;
    let rsvmap = [0u8; 16];
    let off_dt_struct = off_mem_rsvmap + rsvmap.len() as u32;
    let size_dt_struct = dt_struct.len() as u32;
    let off_dt_strings = off_dt_struct + size_dt_struct;
    let size_dt_strings = strings.len() as u32;
    let totalsize = off_dt_strings + size_dt_strings;

    let mut out = Vec::with_capacity(totalsize as usize);
    out.extend_from_slice(&0xd00d_feedu32.to_be_bytes());
    out.extend_from_slice(&totalsize.to_be_bytes());
    out.extend_from_slice(&off_dt_struct.to_be_bytes());
    out.extend_from_slice(&off_dt_strings.to_be_bytes());
    out.extend_from_slice(&off_mem_rsvmap.to_be_bytes());
    out.extend_from_slice(&17u32.to_be_bytes()); // version
    out.extend_from_slice(&16u32.to_be_bytes()); // last_comp_version
    out.extend_from_slice(&0u32.to_be_bytes()); // boot_cpuid_phys
    out.extend_from_slice(&size_dt_strings.to_be_bytes());
    out.extend_from_slice(&size_dt_struct.to_be_bytes());
    out.extend_from_slice(&rsvmap);
    out.extend_from_slice(&dt_struct);
    out.extend_from_slice(&strings);
    out
}

#[test]
fn no_bootloop_track_skips_state_checks_and_writes_while_enforcing_reverse_and_sha() {
    let fix = Fixture::create(
        "no-bootloop-track",
        SafetyPolicy {
            max_unsettled_boots: 2,
            defer_on_reverse: true,
            escape_hatch: EscapeHatch::HoldBack,
        },
    );
    let state_path = state_file_path(fix.boot_dir());

    // 1. Fresh bundle with skip_bootloop_tracking=true NEVER creates cmu-boot.state.
    let mut mock_fresh = MockPlatform {
        skip_bootloop_tracking: true,
        ..MockPlatform::default()
    };
    let out_fresh = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_fresh);
    assert!(matches!(out_fresh, BootOutcome::Chainloaded { .. }));
    assert!(
        !state_path.exists(),
        "--no-bootloop-track must never create cmu-boot.state"
    );

    // 2. Exhausted cmu-boot.state (remaining_attempts=0): default cold-boot STILL fails closed (rc=12),
    //    while --no-bootloop-track succeeds and leaves cmu-boot.state untouched.
    let exhausted = BootState {
        schema: 1,
        status: BootStatus::Unsettled,
        remaining_attempts: 0,
        max_attempts: 2,
        boot_count: 2,
        manifest_sha256: Some(
            BootManifest::from_file(&fix.manifest_path)
                .unwrap()
                .fingerprint(),
        ),
        skip_next_boot: false,
    };
    save_state_atomic(fix.boot_dir(), &exhausted).unwrap();
    let raw_before = fs::read_to_string(&state_path).unwrap();

    let mut mock_strict = MockPlatform::default();
    let out_strict = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_strict);
    assert!(matches!(
        out_strict,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::AttemptsExhausted { .. }
        }
    ));

    let mut mock_interactive = MockPlatform {
        skip_bootloop_tracking: true,
        ..MockPlatform::default()
    };
    let out_int = execute_boot(
        fix.boot_dir(),
        &fix.manifest_path,
        "",
        &mut mock_interactive,
    );
    assert!(matches!(out_int, BootOutcome::Chainloaded { .. }));
    assert_eq!(
        fs::read_to_string(&state_path).unwrap(),
        raw_before,
        "--no-bootloop-track must never mutate cmu-boot.state"
    );

    // 3. CLI `dry-run --no-bootloop-track` also succeeds on exhausted state (rc=0),
    //    whereas default `dry-run` returns rc=12.
    let rev_clear = fix.dir.path().join("rev_clear");
    fs::write(&rev_clear, "1\n").unwrap();
    let cli_strict = Command::new(env!("CARGO_BIN_EXE_mzd-carrier"))
        .args([
            "dry-run",
            "--boot-dir",
            fix.boot_dir().to_str().unwrap(),
            "--reverse-gpio",
            rev_clear.to_str().unwrap(),
            "--reverse-active-low",
        ])
        .output()
        .expect("run strict dry-run");
    assert_eq!(cli_strict.status.code(), Some(12));

    let cli_skip = Command::new(env!("CARGO_BIN_EXE_mzd-carrier"))
        .args([
            "dry-run",
            "--boot-dir",
            fix.boot_dir().to_str().unwrap(),
            "--reverse-gpio",
            rev_clear.to_str().unwrap(),
            "--reverse-active-low",
            "--no-bootloop-track",
        ])
        .output()
        .expect("run --no-bootloop-track dry-run");
    assert_eq!(
        cli_skip.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&cli_skip.stderr)
    );

    // 4. Reverse gear (FMVSS 111) & SHA-256 verification remain strictly enforced!
    let mut mock_rev = MockPlatform {
        skip_bootloop_tracking: true,
        reverse_result: Ok(true),
        ..MockPlatform::default()
    };
    let out_rev = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_rev);
    assert!(matches!(
        out_rev,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));

    fs::write(
        fix.boot_dir().join("boot/zImage-7.3.7-greenlight"),
        b"corrupted",
    )
    .unwrap();
    let mut mock_sha = MockPlatform {
        skip_bootloop_tracking: true,
        ..MockPlatform::default()
    };
    let out_sha = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_sha);
    assert!(matches!(
        out_sha,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::Integrity(_)
        }
    ));
}

#[test]
fn p0_1_carrier_and_kexec_both_parse_mzd_pack_id_and_rootfs_tar_sha256() {
    let rf_sha = "5555555555555555555555555555555555555555555555555555555555555555";
    let k_sha = "1111111111111111111111111111111111111111111111111111111111111111";
    let d_sha = "2222222222222222222222222222222222222222222222222222222222222222";
    let ir_sha = "3333333333333333333333333333333333333333333333333333333333333333";
    let ko_sha = "4444444444444444444444444444444444444444444444444444444444444444";

    let toml = format!(
        "schema = 1\n\
         id = \"greenlight\"\n\
         name = \"Greenlight\"\n\
         version = \"0.5.0\"\n\
         board = \"mazda-gen1-imx6q\"\n\
         kexec_module = \"oc_kexec_jump.ko\"\n\
         kernel = \"zImage\"\n\
         dtb = \"imx6q-mazda-cmu.dtb\"\n\
         initramfs = \"guest-initramfs.cpio.zst\"\n\
         \n\
         [sha256]\n\
         kexec_module = \"{ko_sha}\"\n\
         kernel = \"{k_sha}\"\n\
         dtb = \"{d_sha}\"\n\
         initramfs = \"{ir_sha}\"\n\
         rootfs_tar = \"{rf_sha}\"\n\
         \n\
         [safety]\n\
         max_unsettled_boots = 2\n\
         defer_on_reverse = true\n\
         escape_hatch = \"hold-back\"\n"
    );

    // 1. Both mzd-carrier AND mzd-boot-kexec MUST accept the exact mzd-pack manifest schema!
    let c_manifest = BootManifest::parse(&toml).expect("mzd-carrier parses mzd-pack manifest");
    assert_eq!(c_manifest.id.as_deref(), Some("greenlight"));
    assert_eq!(
        c_manifest.sha256.rootfs_tar.map(|d| d.to_hex()),
        Some(rf_sha.to_string())
    );
    let k_manifest =
        mzd_boot_kexec::manifest::parse_manifest(&toml).expect("mzd-boot-kexec parses manifest");
    assert_eq!(k_manifest.id, c_manifest.id);
    assert_eq!(
        k_manifest.rootfs_tar_sha256.map(|d| d.to_hex()),
        c_manifest.sha256.rootfs_tar.map(|d| d.to_hex())
    );

    // Round-trip via BootManifest::to_toml_string() preserves both fields cleanly!
    let rt = BootManifest::parse(&c_manifest.to_toml_string()).expect("roundtrip to_toml_string");
    assert_eq!(rt, c_manifest);

    // Alias `rootfs_tar_sha256` also accepted; duplicate fails closed; invalid id fails closed!
    let alias_toml = toml.replace("rootfs_tar =", "rootfs_tar_sha256 =");
    assert_eq!(
        BootManifest::parse(&alias_toml)
            .expect("alias")
            .sha256
            .rootfs_tar
            .map(|d| d.to_hex()),
        Some(rf_sha.to_string())
    );
    let dup_toml = toml.replace(
        &format!("rootfs_tar = \"{rf_sha}\""),
        &format!("rootfs_tar = \"{rf_sha}\"\nrootfs_tar_sha256 = \"{rf_sha}\""),
    );
    assert!(BootManifest::parse(&dup_toml).is_err());
    assert!(BootManifest::parse(&toml.replace("id = \"greenlight\"", "id = \"Bad ID\"")).is_err());
}

#[test]
fn glkx_flag_stock_pid1_sp1h_layout_flags_and_via_kexec_module_handoff() {
    use mzd_carrier::{
        ATAG_CORE, DEFAULT_STOCK_ATAG_REVISION, DEFAULT_STOCK_MACH_TYPE,
        DEFAULT_STOCK_MEM_SIZE_BYTES, GLK2_MAGIC, GLKX_FLAG_IBC_COLD_GPIO, GLKX_FLAG_IBC_EMU,
        GLKX_FLAG_INPLACE_BOOT, GLKX_FLAG_STOCK_PID1, GLKX_STOCK_PID1_ABI_MARKER,
        GLKX_V2_ABI_MARKER, MAX_STOCK_PID1_PAYLOAD_BYTES, SP1H_ATAGS_OFF, SP1H_MAGIC,
        SP1H_ZIMAGE_OFF, StockKexecInputs, ZIMAGE_MAGIC, compute_glk2_header_check,
        compute_sp1h_header_check, execute_stock_pid1_via_module, module_supports_stock_pid1,
        plan_stock_kexec, prepare_stock_pid1_stage_payload, validate_glk2_flags,
    };

    // 1. Flag mutual exclusion & size bounds match oc_kexec_jump.c fail-closed rules.
    assert!(validate_glk2_flags(GLKX_FLAG_STOCK_PID1, SP1H_ZIMAGE_OFF + 64).is_ok());
    assert!(validate_glk2_flags(GLKX_FLAG_STOCK_PID1, MAX_STOCK_PID1_PAYLOAD_BYTES).is_ok());
    assert!(validate_glk2_flags(GLKX_FLAG_STOCK_PID1, SP1H_ZIMAGE_OFF).is_err());
    assert!(validate_glk2_flags(GLKX_FLAG_STOCK_PID1, MAX_STOCK_PID1_PAYLOAD_BYTES + 32).is_err());
    assert!(
        validate_glk2_flags(GLKX_FLAG_STOCK_PID1 | GLKX_FLAG_INPLACE_BOOT, 8192).is_err(),
        "STOCK_PID1 + INPLACE_BOOT must be rejected"
    );
    assert!(
        validate_glk2_flags(GLKX_FLAG_STOCK_PID1 | GLKX_FLAG_IBC_EMU, 8192).is_err(),
        "STOCK_PID1 + IBC_EMU must be rejected"
    );
    assert!(
        validate_glk2_flags(
            GLKX_FLAG_STOCK_PID1 | GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO,
            8192
        )
        .is_err()
    );

    // 2. Build a realistic Stock 3.0.35 zImage + Stage 2 initrd plan and assemble SP1H buffer.
    let mut zimg = vec![0xaa_u8; 8192];
    let zlen = zimg.len() as u32;
    zimg[0x24..0x28].copy_from_slice(&ZIMAGE_MAGIC.to_le_bytes());
    zimg[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    zimg[0x2c..0x30].copy_from_slice(&zlen.to_le_bytes());
    let initrd = b"070701-stage2-stock-pid1-initrd-payload-bytes".to_vec();

    let plan = plan_stock_kexec(StockKexecInputs {
        zimage: zimg.clone(),
        initrd: Some(initrd.clone()),
        cmdline: "console=ttymxc1,115200 rdinit=/mzd-boot".to_string(),
        mach_type: DEFAULT_STOCK_MACH_TYPE,
        revision: DEFAULT_STOCK_ATAG_REVISION,
        mem_size_bytes: DEFAULT_STOCK_MEM_SIZE_BYTES,
        expected_zimage_sha256: Some(Sha256::hash_bytes(&zimg)),
        expected_initrd_sha256: Some(Sha256::hash_bytes(&initrd)),
    })
    .expect("plan_stock_kexec");

    let (sp_plan, sp_prep) =
        prepare_stock_pid1_stage_payload(&plan).expect("prepare_stock_pid1_stage_payload");
    assert!(sp_prep.stock_pid1);
    assert!(!sp_prep.in_place_boot);
    assert_eq!(sp_plan.payload_aligned_bytes % 32, 0);
    assert_eq!(sp_plan.initrd_len, initrd.len());

    let raw = sp_prep.buffer.as_bytes();
    assert_eq!(raw.len(), sp_plan.payload_aligned_bytes);
    let w = |idx: usize| u32::from_le_bytes(raw[idx * 4..idx * 4 + 4].try_into().unwrap());
    let sp1h = [w(0), w(1), w(2), w(3), w(4), w(5), w(6)];
    assert_eq!(sp1h[0], SP1H_MAGIC);
    assert_eq!(sp1h[1], SP1H_ZIMAGE_OFF as u32);
    assert_eq!(sp1h[2], zimg.len() as u32);
    assert_eq!(sp1h[3], (SP1H_ZIMAGE_OFF + zimg.len()) as u32);
    assert_eq!(sp1h[4], ((initrd.len() + 31) & !31) as u32);
    assert!(sp1h[5] >= 8 && sp1h[5] <= 0x0f00 && sp1h[5] % 4 == 0);
    assert_eq!(sp1h[6], DEFAULT_STOCK_MACH_TYPE);
    assert_eq!(w(7), compute_sp1h_header_check(sp1h));

    // ATAG_CORE at +0x100, ATAG_NONE at end of ATAGS, ZIMAGE_MAGIC at +0x1024, initrd at initrd_off
    assert_eq!(w(SP1H_ATAGS_OFF / 4), 5);
    assert_eq!(w(SP1H_ATAGS_OFF / 4 + 1), ATAG_CORE);
    let atag_end = (SP1H_ATAGS_OFF + sp1h[5] as usize) / 4;
    assert_eq!(w(atag_end - 2), 0);
    assert_eq!(w(atag_end - 1), 0);
    assert_eq!(w((SP1H_ZIMAGE_OFF + 0x24) / 4), ZIMAGE_MAGIC);
    let ioff = sp1h[3] as usize;
    assert_eq!(&raw[ioff..ioff + initrd.len()], initrd.as_slice());

    // 3. Also verify solo (no initrd) SP1H sets initrd_off=0, initrd_len=0 cleanly.
    let solo_plan = plan_stock_kexec(StockKexecInputs {
        zimage: zimg.clone(),
        initrd: None,
        cmdline: "console=ttymxc1,115200".to_string(),
        mach_type: DEFAULT_STOCK_MACH_TYPE,
        revision: DEFAULT_STOCK_ATAG_REVISION,
        mem_size_bytes: DEFAULT_STOCK_MEM_SIZE_BYTES,
        expected_zimage_sha256: None,
        expected_initrd_sha256: None,
    })
    .expect("solo plan");
    let (_solo_sp, solo_prep) =
        prepare_stock_pid1_stage_payload(&solo_plan).expect("solo SP1H payload");
    let sraw = solo_prep.buffer.as_bytes();
    assert_eq!(u32::from_le_bytes(sraw[12..16].try_into().unwrap()), 0);
    assert_eq!(u32::from_le_bytes(sraw[16..20].try_into().unwrap()), 0);

    // 4. execute_stock_pid1_via_module fails closed on old .ko lacking glkx_stock_pid1=1!
    let mut legacy_ko = Vec::new();
    legacy_ko.extend_from_slice(&[0x7f, b'E', b'L', b'F', 1, 1, 1, 0]);
    legacy_ko.extend_from_slice(GLKX_V2_ABI_MARKER);
    assert!(!module_supports_stock_pid1(&legacy_ko));
    let mut mock_old = MockPlatform::default();
    let ko_path = Path::new("oc_kexec_jump.ko");
    assert!(execute_stock_pid1_via_module(&plan, ko_path, &legacy_ko, &mut mock_old).is_err());
    assert!(
        mock_old.events.is_empty(),
        "old .ko must fail closed BEFORE quiescing storage or touching GLK2 header"
    );

    // 5. execute_stock_pid1_via_module succeeds with glkx_stock_pid1=1 and emits GLK2 flags=0x8!
    let mut new_ko = legacy_ko.clone();
    new_ko.extend_from_slice(GLKX_STOCK_PID1_ABI_MARKER);
    assert!(module_supports_stock_pid1(&new_ko));
    let mut mock_ok = MockPlatform::default();
    let summary = execute_stock_pid1_via_module(&plan, ko_path, &new_ko, &mut mock_ok)
        .expect("execute_stock_pid1_via_module");
    assert_eq!(summary.flags, GLKX_FLAG_STOCK_PID1);
    assert!(!summary.in_place_boot);
    let hdr = mock_ok.mock_ddr3.as_ref().expect("GLK2 hdr").header_v2();
    assert_eq!(hdr[0], GLK2_MAGIC);
    assert_eq!(hdr[1], sp_plan.payload_aligned_bytes as u32);
    assert_eq!(hdr[2], sp_prep.fnv1a);
    assert_eq!(hdr[3], ZIMAGE_MAGIC);
    assert_eq!(hdr[5], GLKX_FLAG_STOCK_PID1);
    assert_eq!(
        hdr[7],
        compute_glk2_header_check([hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6]])
    );
    assert!(mock_ok.events.contains(&PlatformEvent::QuiesceStorage));
    assert!(mock_ok.events.contains(&PlatformEvent::KexecLoadModule {
        module_len: new_ko.len(),
        module_sha256: Sha256::hash_bytes(&new_ko),
    }));

    // 6. Failure during SYS_init_module scrubs GLK2 header & restores storage RW!
    let mut mock_fail = MockPlatform {
        kexec_result: Err(PlatformError::KexecFailed("simulated EINVAL".to_string())),
        ..MockPlatform::default()
    };
    assert!(execute_stock_pid1_via_module(&plan, ko_path, &new_ko, &mut mock_fail).is_err());
    assert!(mock_fail.events.contains(&PlatformEvent::ClearStagedKernel));
    assert!(mock_fail.events.contains(&PlatformEvent::RestoreStorage));

    // 7. CLI `mzd-carrier kexec-stock --via-kexec-module <ko> --dry-run` validates SP1H + rejects legacy .ko!
    let tmp = TempDir::new("cli-via-ko");
    let zpath = tmp.path().join("zImage");
    let ipath = tmp.path().join("initrd.cpio");
    let kopath = tmp.path().join("oc_kexec_jump.ko");
    let old_kopath = tmp.path().join("old_kexec.ko");
    fs::write(&zpath, &zimg).unwrap();
    fs::write(&ipath, &initrd).unwrap();
    fs::write(&kopath, &new_ko).unwrap();
    fs::write(&old_kopath, &legacy_ko).unwrap();

    let out_ok = Command::new(env!("CARGO_BIN_EXE_mzd-carrier"))
        .args([
            "kexec-stock",
            "--zimage",
            zpath.to_str().unwrap(),
            "--initrd",
            ipath.to_str().unwrap(),
            "--cmdline",
            "console=ttymxc1,115200 rdinit=/mzd-boot",
            "--via-kexec-module",
            kopath.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("run mzd-carrier kexec-stock --via-kexec-module --dry-run");
    assert!(
        out_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    let stdout = String::from_utf8_lossy(&out_ok.stdout);
    assert!(
        stdout.contains("via_kexec_module=glkx_stock_pid1"),
        "{stdout}"
    );
    assert!(stdout.contains("sp1h_payload_bytes="), "{stdout}");

    let out_bad_ko = Command::new(env!("CARGO_BIN_EXE_mzd-carrier"))
        .args([
            "kexec-stock",
            "--zimage",
            zpath.to_str().unwrap(),
            "--via-kexec-module",
            old_kopath.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("run with legacy .ko");
    assert!(!out_bad_ko.status.success());

    let out_conflict = Command::new(env!("CARGO_BIN_EXE_mzd-carrier"))
        .args([
            "kexec-stock",
            "--zimage",
            zpath.to_str().unwrap(),
            "--via-kexec-module",
            kopath.to_str().unwrap(),
            "--load-only",
        ])
        .output()
        .expect("run --via-kexec-module --load-only");
    assert!(!out_conflict.status.success());
}

#[test]
fn stage2_carrier_cli_contract_accepted_by_real_mzd_carrier_binary() {
    use option_a2_ffx00::stage2_menu::{
        StockCmdlineSource, build_stage2_boot_installed_args, build_stage2_boot_stock_args,
        build_stage2_try_usb_args, sanitize_stock_cmdline_fallback,
    };

    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let src = TempDir::new("stage2-cli-src");
    let out = TempDir::new("stage2-cli-out");

    // 1. Pack a valid GLK2 staged OS bundle (both Try <OS> and Boot <OS> paths)
    let kexec_src = src.path().join("oc_kexec_jump.ko");
    let kernel_src = src.path().join("zImage-7.3.7");
    let dtb_src = src.path().join("imx6q-mazda-cmu.dtb");
    let initramfs_src = src.path().join("initramfs.cpio.gz");
    let mut new_ko = synthetic_glk2_jump_module_bytes(b"STAGE2_CLI");
    new_ko.extend_from_slice(b"\0glkx_stock_pid1=1\0");
    fs::write(&kexec_src, &new_ko).unwrap();
    fs::write(&kernel_src, synthetic_zimage_with_end_header(8192, b"")).unwrap();
    let mut dtb_bytes = FDT_MAGIC.to_vec();
    dtb_bytes.extend_from_slice(&[0x5au8; 512]);
    fs::write(&dtb_src, &dtb_bytes).unwrap();
    fs::write(&initramfs_src, synthetic_initramfs_bytes(b"INIT")).unwrap();

    pack_boot_dir(&PackOptions {
        out_dir: out.path().to_path_buf(),
        name: "Stage2 TestOS".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        cmdline: None,
        kexec_mode: Some(KexecMode::Staged),
        safety: SafetyPolicy::default(),
        kexec_module_src: kexec_src.clone(),
        kernel_src,
        dtb_src,
        initramfs_src: PathBuf::new(),
        boot_subdir: "boot".to_string(),
        in_place: false,
    })
    .expect("pack stage2 CLI bundle");

    // Remove any initial state created by `pack_boot_dir` so we prove `--no-bootloop-track` never writes it.
    let _ = fs::remove_file(out.path().join("cmu-boot.state"));

    let rev_gpio = src.path().join("rev-gpio");
    fs::write(&rev_gpio, "1\n").unwrap(); // active-low disengaged

    // 2. Verify build_stage2_try_usb_args() is accepted verbatim by real `mzd-carrier` (`dry-run`
    //    uses the exact same `parse_common_boot_args(args, true, ...)` flag parser as `boot`!)
    let mut try_args = build_stage2_try_usb_args(out.path(), None);
    assert_eq!(try_args[0], "boot");
    try_args[0] = "dry-run".to_string();
    try_args.push("--reverse-gpio".to_string());
    try_args.push(rev_gpio.to_str().unwrap().to_string());
    let try_out = Command::new(bin)
        .args(&try_args)
        .output()
        .expect("run mzd-carrier with build_stage2_try_usb_args");
    assert!(
        try_out.status.success(),
        "try_args={try_args:?} stderr={}",
        String::from_utf8_lossy(&try_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&try_out.stdout).contains("DRY_RUN: WOULD_CHAINLOAD"),
        "{}",
        String::from_utf8_lossy(&try_out.stdout)
    );
    assert!(!out.path().join("cmu-boot.state").exists());

    // 3. Verify build_stage2_boot_installed_args() is accepted verbatim by real `mzd-carrier`
    let mut boot_args = build_stage2_boot_installed_args(out.path(), None);
    assert_eq!(boot_args[0], "boot");
    boot_args[0] = "dry-run".to_string();
    boot_args.push("--reverse-gpio".to_string());
    boot_args.push(rev_gpio.to_str().unwrap().to_string());
    let boot_out = Command::new(bin)
        .args(&boot_args)
        .output()
        .expect("run mzd-carrier with build_stage2_boot_installed_args");
    assert!(
        boot_out.status.success(),
        "boot_args={boot_args:?} stderr={}",
        String::from_utf8_lossy(&boot_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&boot_out.stdout).contains("DRY_RUN: WOULD_CHAINLOAD"),
        "{}",
        String::from_utf8_lossy(&boot_out.stdout)
    );
    assert!(!out.path().join("cmu-boot.state").exists());

    // 4. Verify build_stage2_boot_stock_args() (BOTH --cmdline-file AND sanitized --cmdline)
    //    is accepted verbatim by real `mzd-carrier kexec-stock --dry-run` AND emits ATAG_CMDLINE!
    let stock_z = src.path().join("stock-zimage");
    let stock_i = src.path().join("stock-initrd");
    let stock_cmd = src.path().join("stock-cmdline");
    let stock_cmdline_str =
        "console=ttymxc1,115200 video=mxcfb0:dev=ldb,LDB-WVGA,if=RGB24 gpumem=128M dmfc=3";
    fs::write(&stock_z, synthetic_zimage_with_end_header(16_384, b"")).unwrap();
    fs::write(&stock_i, b"070701SYNTHETIC_STOCK_INITRD").unwrap();
    fs::write(&stock_cmd, format!("{stock_cmdline_str}\n")).unwrap();

    let parse_sp1h_fnv1a = |stdout: &str| -> String {
        for tok in stdout.split_whitespace() {
            if let Some(v) = tok.strip_prefix("sp1h_fnv1a=") {
                return v.to_string();
            }
        }
        panic!("missing `sp1h_fnv1a=` token in stdout:\n{stdout}");
    };

    // Baseline empty cmdline SP1H hash to prove non-empty ATAG_CMDLINE is populated!
    let empty_out = Command::new(bin)
        .args([
            "kexec-stock",
            "--zimage",
            stock_z.to_str().unwrap(),
            "--initrd",
            stock_i.to_str().unwrap(),
            "--via-kexec-module",
            kexec_src.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("baseline empty-cmdline kexec-stock dry-run");
    assert!(empty_out.status.success());
    let bare_fnv1a = parse_sp1h_fnv1a(&String::from_utf8_lossy(&empty_out.stdout));

    let mut file_args = build_stage2_boot_stock_args(
        &stock_z,
        &stock_i,
        &kexec_src,
        StockCmdlineSource::File(&stock_cmd),
    );
    file_args.push("--dry-run".to_string());
    let file_out = Command::new(bin)
        .args(&file_args)
        .output()
        .expect("run mzd-carrier with build_stage2_boot_stock_args(File)");
    assert!(
        file_out.status.success(),
        "file_args={file_args:?} stderr={}",
        String::from_utf8_lossy(&file_out.stderr)
    );
    let file_stdout = String::from_utf8_lossy(&file_out.stdout);
    assert!(file_stdout.contains("via_kexec_module=glkx_stock_pid1"));
    let file_fnv1a = parse_sp1h_fnv1a(&file_stdout);
    assert_ne!(
        file_fnv1a, bare_fnv1a,
        "expected non-empty ATAG_CMDLINE in --cmdline-file SP1H payload"
    );

    let sanitized = sanitize_stock_cmdline_fallback(&format!(
        "{stock_cmdline_str} rdinit=/mzd-boot usbcore.authorized_default=1 mzd_boot.stock_pid1=1 mzd.bench=1"
    ))
    .expect("sanitized fallback");
    assert_eq!(sanitized, stock_cmdline_str);
    let mut inline_args = build_stage2_boot_stock_args(
        &stock_z,
        &stock_i,
        &kexec_src,
        StockCmdlineSource::Inline(&sanitized),
    );
    inline_args.push("--dry-run".to_string());
    let inline_out = Command::new(bin)
        .args(&inline_args)
        .output()
        .expect("run mzd-carrier with build_stage2_boot_stock_args(Inline)");
    assert!(
        inline_out.status.success(),
        "inline_args={inline_args:?} stderr={}",
        String::from_utf8_lossy(&inline_out.stderr)
    );
    let inline_stdout = String::from_utf8_lossy(&inline_out.stdout);
    assert!(inline_stdout.contains("via_kexec_module=glkx_stock_pid1"));
    assert_eq!(
        parse_sp1h_fnv1a(&inline_stdout),
        file_fnv1a,
        "expected bit-exact SP1H payload between --cmdline-file and sanitized --cmdline"
    );
}

#[test]
fn kexec_stock_stage2_overlay_builds_direct_entry_and_rejects_invalid_inputs() {
    use mzd_carrier::flash_helper::{
        Stage2OverlayAction, Stage2OverlayBuildInputs, build_stage2_overlay_initrd,
        patch_cmdline_for_stage2_menu,
    };
    use mzd_carrier::{KexecStockError, Sha256, extract_stock_from_toob_bytes};
    use std::process::Command;

    // 1. Build synthetic Stock 3.0.35 TOOB image (sector 0 + zImage + cmdline + gzip initrd)
    let stock_zimg = synthetic_zimage_bytes(b"STOCK-3.0.35-ZIMAGE-S2");
    let stock_cmd = b"console=ttymxc1,115200 usbcore.authorized_default=0 init=/old rdinit=/legacy";
    let mut stock_initrd = vec![0x1f, 0x8b, 0x08, 0x00];
    stock_initrd.extend((0..1021).map(|i| (i as u8).wrapping_mul(17))); // intentionally non-4B aligned

    let z_secs = stock_zimg.len().div_ceil(512);
    let c_start = 1 + z_secs;
    let i_start = c_start + 1;
    let i_secs = stock_initrd.len().div_ceil(512);
    let mut toob_img = vec![0u8; (i_start + i_secs) * 512];
    toob_img[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes());
    toob_img[4..8].copy_from_slice(&3u32.to_le_bytes());
    let mut put_entry = |idx: usize, kind: u32, pbytes: usize, start: usize, nsec: usize| {
        let off = 0x40 + idx * 20;
        toob_img[off..off + 4].copy_from_slice(&kind.to_le_bytes());
        toob_img[off + 4..off + 8].copy_from_slice(&20u32.to_le_bytes());
        toob_img[off + 8..off + 12].copy_from_slice(&(pbytes as u32).to_le_bytes());
        toob_img[off + 12..off + 16].copy_from_slice(&(start as u32).to_le_bytes());
        toob_img[off + 16..off + 20].copy_from_slice(&(nsec as u32).to_le_bytes());
    };
    put_entry(0, 0, stock_zimg.len(), 1, z_secs);
    put_entry(1, 2, stock_cmd.len(), c_start, 1);
    put_entry(2, 1, stock_initrd.len(), i_start, i_secs);
    toob_img[512..512 + stock_zimg.len()].copy_from_slice(&stock_zimg);
    toob_img[c_start * 512..c_start * 512 + stock_cmd.len()].copy_from_slice(stock_cmd);
    toob_img[i_start * 512..i_start * 512 + stock_initrd.len()].copy_from_slice(&stock_initrd);

    let extracted = extract_stock_from_toob_bytes(&toob_img).expect("extract Stock TOOB");

    // 2. Cmdline patching: strips rdinit=/init=/usbcore.authorized_default=*, enforces rdinit=/mzd-boot,
    //    and adds mzd.bench=1 STRICTLY when bench_stdin == true.
    assert_eq!(
        patch_cmdline_for_stage2_menu(&extracted.cmdline, false),
        "console=ttymxc1,115200 usbcore.authorized_default=1 rdinit=/mzd-boot"
    );
    assert_eq!(
        patch_cmdline_for_stage2_menu(&extracted.cmdline, true),
        "console=ttymxc1,115200 usbcore.authorized_default=1 rdinit=/mzd-boot mzd.bench=1"
    );

    // 3. Gzip stage2-overlay: action_overlay || pad4 || stock_initrd || pad4 || stage2_overlay
    let mut gz_overlay = vec![0x1f, 0x8b, 0x08, 0x00];
    gz_overlay.extend_from_slice(&[0x55; 256]);
    let res_gz = build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
        stock_initrd: &stock_initrd,
        factory_sector0: &extracted.factory_sector0,
        stage2_overlay: &gz_overlay,
        action: Stage2OverlayAction::Menu {
            initial_screen: "confirm-install".to_string(),
            bench_stdin: false,
        },
        expected_stock_sha256: None,
    })
    .expect("build gzip stage2 overlay initrd");
    assert!(res_gz.initrd.starts_with(b"070701"));
    assert!(res_gz.initrd.ends_with(&gz_overlay));
    let env_text = String::from_utf8_lossy(&res_gz.initrd[..res_gz.action_overlay_bytes]);
    assert!(env_text.contains("GL_FH_ACTION=stage2-menu\n"));
    assert!(env_text.contains("GL_FH_INITIAL_SCREEN=confirm-install\n"));
    assert!(!env_text.contains("GL_FH_BENCH_STDIN"));

    // 4. Uncompressed newc stage2-overlay: action_overlay || pad4 || stage2_overlay || pad4 || stock_initrd
    let mut raw_overlay = b"070701".to_vec();
    raw_overlay.extend_from_slice(&[0x30; 128]);
    let res_raw = build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
        stock_initrd: &stock_initrd,
        factory_sector0: &extracted.factory_sector0,
        stage2_overlay: &raw_overlay,
        action: Stage2OverlayAction::PathAUninstall {
            os_name: Some("Greenlight".to_string()),
            scratch_dev: Some("/dev/sdb1".to_string()),
        },
        expected_stock_sha256: None,
    })
    .expect("build newc stage2 overlay initrd");
    assert!(res_raw.initrd.ends_with(&stock_initrd));
    let raw_env = String::from_utf8_lossy(&res_raw.initrd[..res_raw.action_overlay_bytes]);
    assert!(raw_env.contains("GL_FH_ACTION=path-a-uninstall\n"));
    assert!(raw_env.contains("GL_FH_OS_NAME=Greenlight\n"));
    assert!(raw_env.contains("GL_FH_SCRATCH_DEV=/dev/sdb1\n"));

    // 5. Fail-closed rejections: invalid overlay magic & invalid initial screen
    assert!(matches!(
        build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
            stock_initrd: &stock_initrd,
            factory_sector0: &extracted.factory_sector0,
            stage2_overlay: b"NOT_A_VALID_ARCHIVE_BYTES",
            action: Stage2OverlayAction::Menu {
                initial_screen: "menu".to_string(),
                bench_stdin: false,
            },
            expected_stock_sha256: None,
        }),
        Err(KexecStockError::InvalidInput(_))
    ));
    assert!(matches!(
        build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
            stock_initrd: &stock_initrd,
            factory_sector0: &extracted.factory_sector0,
            stage2_overlay: &gz_overlay,
            action: Stage2OverlayAction::Menu {
                initial_screen: "bogus-screen".to_string(),
                bench_stdin: false,
            },
            expected_stock_sha256: None,
        }),
        Err(KexecStockError::InvalidInput(_))
    ));

    // 6. Real CLI E2E (`mzd-carrier kexec-stock --stage2-overlay ... --via-kexec-module ... --dry-run`)
    let tmp = TempDir::new("stage2-overlay-cli");
    let toob_path = tmp.path().join("stock-ffx00.bin");
    let ov_path = tmp.path().join("stage2-overlay.cpio.gz");
    let ko_path = tmp.path().join("oc_kexec_jump.ko");
    fs::write(&toob_path, &toob_img).unwrap();
    fs::write(&ov_path, &gz_overlay).unwrap();
    let mut ko_bytes = vec![0x7f, b'E', b'L', b'F', 1, 1, 1, 0];
    ko_bytes.extend_from_slice(b"glkx_abi=v2_cached\0glkx_stock_pid1=1\0");
    ko_bytes.resize(1024, 0);
    fs::write(&ko_path, &ko_bytes).unwrap();
    let ov_sha = Sha256::hash_bytes(&gz_overlay).to_hex();

    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let ok_out = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            toob_path.to_str().unwrap(),
            "--via-kexec-module",
            ko_path.to_str().unwrap(),
            "--stage2-overlay",
            ov_path.to_str().unwrap(),
            "--expected-stage2-overlay-sha256",
            &ov_sha,
            "--initial-screen",
            "confirm-install",
            "--dry-run",
        ])
        .output()
        .expect("run mzd-carrier kexec-stock --stage2-overlay --dry-run");
    assert!(
        ok_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let ok_stdout = String::from_utf8_lossy(&ok_out.stdout);
    assert!(ok_stdout.contains("KEXEC_STOCK_DRY_RUN:"), "{ok_stdout}");
    assert!(
        ok_stdout.contains("stage2_action=stage2-menu"),
        "{ok_stdout}"
    );
    assert!(
        ok_stdout.contains("via_kexec_module=glkx_stock_pid1"),
        "{ok_stdout}"
    );

    // SHA-256 mismatch must fail closed with exit 11
    let bad_sha = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            toob_path.to_str().unwrap(),
            "--stage2-overlay",
            ov_path.to_str().unwrap(),
            "--expected-stage2-overlay-sha256",
            &"0".repeat(64),
            "--dry-run",
        ])
        .output()
        .expect("bad sha run");
    assert_eq!(bad_sha.status.code(), Some(11));

    // Mutually exclusive --stage2-overlay + --flash-helper-action must fail closed
    let conflict = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            toob_path.to_str().unwrap(),
            "--stage2-overlay",
            ov_path.to_str().unwrap(),
            "--flash-helper-action",
            "uninstall",
            "--dry-run",
        ])
        .output()
        .expect("conflict run");
    assert_eq!(conflict.status.code(), Some(1));
}

#[test]
fn manifest_two_stage_stage1_bin_and_stage2_overlay_must_be_paired() {
    let base = concat!(
        "schema = 1\n",
        "name = \"Greenlight\"\n",
        "board = \"mazda-cmu-gen1\"\n",
        "kexec_mode = \"staged\"\n",
        "kexec_module = \"boot/oc_kexec_jump.ko\"\n",
        "kernel = \"boot/zImage\"\n",
        "dtb = \"boot/board.dtb\"\n",
    );
    let sha_base = concat!(
        "\n[sha256]\n",
        "kexec_module = \"1111111111111111111111111111111111111111111111111111111111111111\"\n",
        "kernel = \"2222222222222222222222222222222222222222222222222222222222222222\"\n",
        "dtb = \"3333333333333333333333333333333333333333333333333333333333333333\"\n",
    );
    let s1_sha = "4444444444444444444444444444444444444444444444444444444444444444";
    let ov_sha = "5555555555555555555555555555555555555555555555555555555555555555";

    let paired = format!(
        "{base}stage1_bin = \"mzd-stage1.bin\"\nstage2_overlay = \"stage2-overlay.cpio.gz\"\n{sha_base}stage1_bin = \"{s1_sha}\"\nstage2_overlay = \"{ov_sha}\"\n"
    );
    let parsed = BootManifest::parse(&paired).expect("paired two-stage manifest parses");
    assert_eq!(
        parsed.stage1_bin.as_ref().map(|p| p.as_str()),
        Some("mzd-stage1.bin")
    );
    assert_eq!(
        parsed.stage2_overlay.as_ref().map(|p| p.as_str()),
        Some("stage2-overlay.cpio.gz")
    );

    let only_s1 =
        format!("{base}stage1_bin = \"mzd-stage1.bin\"\n{sha_base}stage1_bin = \"{s1_sha}\"\n");
    let err1 = BootManifest::parse(&only_s1).expect_err("stage1_bin without stage2_overlay");
    assert!(
        err1.to_string().contains("stage1_bin and stage2_overlay"),
        "{err1}"
    );

    let only_ov = format!(
        "{base}stage2_overlay = \"stage2-overlay.cpio.gz\"\n{sha_base}stage2_overlay = \"{ov_sha}\"\n"
    );
    let err2 = BootManifest::parse(&only_ov).expect_err("stage2_overlay without stage1_bin");
    assert!(
        err2.to_string().contains("stage1_bin and stage2_overlay"),
        "{err2}"
    );
}

#[test]
fn pre_kexec_lvds_disarm_sequence_and_lvds_service_pause_guard() {
    use mzd_carrier::kexec_stock::{
        LVDS_BACKLIGHT_BLANK_CMD, LVDS_DESER_HDCP_OFF_CMD, LVDS_PRE_KEXEC_FRAME_GAP_MS,
        LVDS_PRE_KEXEC_HDCP_OFF_PASSES, LVDS_SER_HDCP_OFF_CMD, LvdsServicePauseGuard,
        STOCK_LVDS_SERVICE_COMM, discover_pids_by_comm, run_lvds_pre_kexec_disarm,
    };
    use mzd_carrier::platform::ProcessQuiesceOps;
    use std::cell::RefCell;
    use std::rc::Rc;

    // 1. Exact silicon-proven pre-kexec disarm bytes & 15 ms inter-frame timing (75 ms total):
    //    PWM=0 -> (SER_HDCP_OFF -> DESER_HDCP_OFF) x 2
    assert_eq!(LVDS_PRE_KEXEC_FRAME_GAP_MS, 15);
    assert_eq!(LVDS_PRE_KEXEC_HDCP_OFF_PASSES, 2);
    let mut frames: Vec<Vec<u8>> = Vec::new();
    let mut sleeps: Vec<u64> = Vec::new();
    let ok = run_lvds_pre_kexec_disarm(
        |f| {
            frames.push(f.to_vec());
            true
        },
        |ms| sleeps.push(ms),
    );
    assert!(ok);
    assert_eq!(
        frames,
        vec![
            LVDS_BACKLIGHT_BLANK_CMD.to_vec(),
            LVDS_SER_HDCP_OFF_CMD.to_vec(),
            LVDS_DESER_HDCP_OFF_CMD.to_vec(),
            LVDS_SER_HDCP_OFF_CMD.to_vec(),
            LVDS_DESER_HDCP_OFF_CMD.to_vec(),
        ]
    );
    assert_eq!(sleeps, vec![15, 15, 15, 15, 15]);

    // Fail-fast on UART write error
    let mut err_frames = 0usize;
    assert!(!run_lvds_pre_kexec_disarm(
        |_| {
            err_frames += 1;
            err_frames < 2
        },
        |_| {}
    ));
    assert_eq!(err_frames, 2);

    // 2. Fake /proc discovery & RAII SIGSTOP/SIGCONT guard (skips PID 1, self PID, other comms,
    //    symlinks, and guards against PID reuse on Drop).
    let tmp = TempDir::new("lvds-service-pause");
    let fake_proc = tmp.path();
    for (pid, comm, stat) in [
        ("1", "lvds_service\n", "1 (lvds_service) S 0 0 0"),
        ("42", "lvds_service\n", "42 (lvds_service) S 1 1 1"),
        ("123", "lvds_service\n", "123 (lvds_service) T 1 1 1"),
        ("456", "lvds_service\n", "456 (lvds_service) T 1 1 1"),
        ("789", "opera\n", "789 (opera) S 1 1 1"),
    ] {
        let p = fake_proc.join(pid);
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("comm"), comm).unwrap();
        fs::write(p.join("stat"), stat).unwrap();
    }
    // Symlinked /proc/999/comm must be ignored fail-closed
    #[cfg(unix)]
    {
        let p = fake_proc.join("999");
        fs::create_dir_all(&p).unwrap();
        std::os::unix::fs::symlink(fake_proc.join("123/comm"), p.join("comm")).unwrap();
    }

    assert_eq!(
        discover_pids_by_comm(fake_proc, STOCK_LVDS_SERVICE_COMM, 42),
        vec![123, 456]
    );

    #[derive(Clone, Default)]
    struct MockOps {
        stops: Rc<RefCell<Vec<u32>>>,
        conts: Rc<RefCell<Vec<u32>>>,
    }
    impl ProcessQuiesceOps for MockOps {
        fn sigstop(&mut self, pid: u32) -> Result<bool, std::io::Error> {
            self.stops.borrow_mut().push(pid);
            Ok(true)
        }
        fn sigcont(&mut self, pid: u32) {
            self.conts.borrow_mut().push(pid);
        }
        fn sleep_ms(&mut self, _ms: u64) {}
    }

    let ops = MockOps::default();
    let stops = Rc::clone(&ops.stops);
    let conts = Rc::clone(&ops.conts);
    {
        let guard =
            LvdsServicePauseGuard::pause_matching(fake_proc, STOCK_LVDS_SERVICE_COMM, 42, ops);
        assert_eq!(guard.stopped_pids(), &[123, 456]);
        assert_eq!(*stops.borrow(), vec![123, 456]);
        assert!(conts.borrow().is_empty());

        // Simulate PID 456 exiting & being reused by another process before Drop!
        fs::write(fake_proc.join("456/comm"), "unrelated_proc\n").unwrap();
    }
    // Drop MUST resume only PID 123 (still lvds_service) and NEVER signal reused PID 456!
    assert_eq!(*conts.borrow(), vec![123]);
}

#[test]
fn wdog_reset_cli_and_stage2_cancel_exits_to_stock_contract() {
    use mzd_carrier::flash_helper::{
        Stage2OverlayAction, Stage2OverlayBuildInputs, build_stage2_overlay_initrd,
    };
    use mzd_carrier::platform::{
        IMX6Q_WDOG1_MAP_BYTES, IMX6Q_WDOG1_PHYS_BASE, IMX6Q_WDOG1_WCR_WARM_RESET,
        trigger_imx6q_wdog1_warm_reset,
    };

    assert_eq!(IMX6Q_WDOG1_PHYS_BASE, 0x020B_C000);
    assert_eq!(IMX6Q_WDOG1_MAP_BYTES, 4096);
    assert_eq!(IMX6Q_WDOG1_WCR_WARM_RESET, 0x0004);

    // 1. CLI contract: missing confirmation fails closed; --dry-run succeeds cleanly.
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let no_confirm = Command::new(bin)
        .args(["wdog-reset"])
        .output()
        .expect("run mzd-carrier wdog-reset without confirmation");
    assert!(!no_confirm.status.success());

    let dry = Command::new(bin)
        .args(["wdog-reset", "--dry-run"])
        .output()
        .expect("run mzd-carrier wdog-reset --dry-run");
    assert!(dry.status.success());
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("DRY_RUN: WOULD_WDOG1_WARM_RESET (0x020bc000=0x0004)"));

    // 2. Symlink target rejected fail-closed even on --dry-run!
    let tmp = TempDir::new("wdog-reset-contract");
    let backing = tmp.path().join("wdog.bin");
    fs::write(&backing, vec![0u8; IMX6Q_WDOG1_MAP_BYTES]).unwrap();
    #[cfg(unix)]
    {
        let link = tmp.path().join("wdog-link");
        std::os::unix::fs::symlink(&backing, &link).unwrap();
        assert!(trigger_imx6q_wdog1_warm_reset(Some(&link), true).is_err());
    }

    // 3. On Linux, real mmap backing-file write proves exact 16-bit LE 0x0004 via CLI args
    //    produced by `option_a2_ffx00::stage2_menu::build_stage2_wdog_reset_args()`!
    #[cfg(target_os = "linux")]
    {
        let mut args = option_a2_ffx00::stage2_menu::build_stage2_wdog_reset_args();
        args.push("--dev-mem".to_string());
        args.push(backing.to_string_lossy().to_string());
        let out = Command::new(bin)
            .args(&args)
            .output()
            .expect("run mzd-carrier wdog-reset against backing file");
        assert!(
            out.status.success(),
            "wdog-reset backing file failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let bytes = fs::read(&backing).unwrap();
        assert_eq!(&bytes[0..2], &IMX6Q_WDOG1_WCR_WARM_RESET.to_le_bytes());
        assert!(bytes[2..].iter().all(|&b| b == 0));
    }

    // 4. `build_stage2_overlay_initrd` emits `GL_FH_CANCEL_EXITS_TO_STOCK=1` strictly on
    //    `confirm-install` (and omits it on `menu`), matching Stock-launched Stage 2 Cancel contract.
    let mut s0 = [0u8; 512];
    s0[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes());
    s0[4..8].copy_from_slice(&1u32.to_le_bytes());
    s0[0x40..0x44].copy_from_slice(&0u32.to_le_bytes());
    s0[0x44..0x48].copy_from_slice(&20u32.to_le_bytes());
    s0[0x4c..0x50].copy_from_slice(&1u32.to_le_bytes());
    s0[0x50..0x54].copy_from_slice(&1u32.to_le_bytes());
    let fake_stock_initrd = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let fake_overlay = b"07070100000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000b00000000TRAILER!!!\0\0\0\0";

    let ci = build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
        stock_initrd: &fake_stock_initrd,
        factory_sector0: &s0,
        stage2_overlay: fake_overlay,
        action: Stage2OverlayAction::Menu {
            initial_screen: "confirm-install".to_string(),
            bench_stdin: false,
        },
        expected_stock_sha256: None,
    })
    .expect("build confirm-install stage2 overlay");
    let ci_txt = String::from_utf8_lossy(&ci.initrd);
    assert!(ci_txt.contains("GL_FH_CANCEL_EXITS_TO_STOCK=1"));

    let menu = build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
        stock_initrd: &fake_stock_initrd,
        factory_sector0: &s0,
        stage2_overlay: fake_overlay,
        action: Stage2OverlayAction::Menu {
            initial_screen: "menu".to_string(),
            bench_stdin: false,
        },
        expected_stock_sha256: None,
    })
    .expect("build menu stage2 overlay");
    let menu_txt = String::from_utf8_lossy(&menu.initrd);
    assert!(!menu_txt.contains("GL_FH_CANCEL_EXITS_TO_STOCK="));
}
