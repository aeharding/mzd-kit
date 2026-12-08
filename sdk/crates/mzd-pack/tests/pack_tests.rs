// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit & integration tests for `mzd-pack` (including <2 s packing speed proof, Live-USB +
//! Split-TOOB dual output, CPIO overlay verification, and fail-closed security guards).

use mzd_boot_kexec::sha256::Sha256;
use mzd_pack::manifest::{
    parse_guest_manifest, parse_guest_manifest_with_options, parse_kit_lock, validate_guest_id,
};
use mzd_pack::{
    OutputFormat, PackOptions, SPLIT_TOOB_SAFE_IBC_CAP_BYTES, pack_guest, verify_live_usb_dir,
    write_lock_for_bundle, write_lock_for_bundle_and_layers,
};
use option_a2_ffx00::cpio::{
    CPIO_MODE_REG_EXEC, CPIO_MODE_REG_RO, CpioEntry, align4, build_newc_archive, parse_newc_entries,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("mzd-pack-test-{tag}-{}-{id}", std::process::id()));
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

fn make_arm32_elf(extra_len: usize) -> Vec<u8> {
    let mut b = vec![0u8; 64 + extra_len];
    b[0..4].copy_from_slice(b"\x7fELF");
    b[4] = 1; // ELFCLASS32
    b[5] = 1; // ELFDATA2LSB
    b[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
    b
}

fn build_ustar_tar_with_modes(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, mode, data) in entries {
        let mut hdr = [0u8; 512];
        let nb = name.as_bytes();
        hdr[..nb.len()].copy_from_slice(nb);
        let mode_str = format!("{:07o}\0", mode & 0o7777);
        hdr[100..108].copy_from_slice(mode_str.as_bytes());
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let sz = format!("{:011o}\0", data.len());
        hdr[124..136].copy_from_slice(sz.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].copy_from_slice(b"        ");
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let cksum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        let ck = format!("{:06o}\0 ", cksum);
        hdr[148..156].copy_from_slice(ck.as_bytes());
        tar.extend_from_slice(&hdr);
        tar.extend_from_slice(data);
        let pad = ((data.len() + 511) & !511) - data.len();
        tar.resize(tar.len() + pad, 0u8);
    }
    tar.resize(tar.len() + 1024, 0u8);
    tar
}

fn build_ustar_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let with_modes: Vec<(&str, u32, &[u8])> =
        entries.iter().map(|(n, d)| (*n, 0o644, *d)).collect();
    build_ustar_tar_with_modes(&with_modes)
}

fn make_mock_base_tar(dir: &Path, initramfs_payload_bytes: usize) -> PathBuf {
    let mut zimage = vec![0xA5u8; 4096];
    zimage[36..40].copy_from_slice(&0x016F_2818u32.to_le_bytes());
    let mut dtb = vec![0u8; 64];
    let dtb_len = dtb.len() as u32;
    dtb[0..4].copy_from_slice(&0xD00D_FEEDu32.to_be_bytes());
    dtb[4..8].copy_from_slice(&dtb_len.to_be_bytes());
    let base_blob = vec![0x5Au8; initramfs_payload_bytes];
    let base_cpio = build_newc_archive(&[CpioEntry {
        name: "etc/mzd/base-marker",
        mode: CPIO_MODE_REG_RO,
        data: &base_blob,
    }])
    .unwrap();

    let z_sha = Sha256::hash_bytes(&zimage).to_hex();
    let d_sha = Sha256::hash_bytes(&dtb).to_hex();
    let i_sha = Sha256::hash_bytes(&base_cpio).to_hex();
    let sums = format!(
        "{d_sha}  dtb/imx6q-mazda-cmu-fastboot.dtb\n{i_sha}  initramfs/base.cpio\n{z_sha}  zImage\n"
    );
    let tar_bytes = build_ustar_tar(&[
        ("mzd-kit-base-0.2.0/SHA256SUMS", sums.as_bytes()),
        ("mzd-kit-base-0.2.0/dtb/imx6q-mazda-cmu-fastboot.dtb", &dtb),
        ("mzd-kit-base-0.2.0/initramfs/base.cpio", &base_cpio),
        ("mzd-kit-base-0.2.0/zImage", &zimage),
    ]);
    let bundle_path = dir.join("mzd-kit-base-0.2.0.tar");
    fs::write(&bundle_path, tar_bytes).unwrap();
    bundle_path
}

#[test]
fn manifest_and_lock_validation_rejects_unsafe_inputs() {
    assert!(validate_guest_id("hello-cmu").is_ok());
    for bad in ["", "../x", "a/b", "Upper", "con", "nul", "-lead"] {
        assert!(validate_guest_id(bad).is_err(), "expected `{bad}` rejected");
    }
    assert!(
        parse_guest_manifest("schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"../bin\"\n")
            .is_err()
    );
    assert!(
        parse_guest_manifest(
            "schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"app\"\ncmdline_extra = \"mzd.telnet=1\"\n"
        )
        .is_err()
    );
    assert!(
        parse_guest_manifest(
            "schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"app\"\ncmdline_extra = \"greenlight.telnet=1\"\n"
        )
        .is_err()
    );
    // Explicit allow_bench_cmdline = true must be honored end-to-end (not dead code!)
    let bench_ok = parse_guest_manifest_with_options(
        "schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"app\"\ncmdline_extra = \"greenlight.telnet=1\"\n",
        true,
    )
    .expect("bench cmdline allowed when explicitly enabled");
    assert_eq!(
        bench_ok.cmdline_extra.as_deref(),
        Some("greenlight.telnet=1")
    );

    // Shell metacharacters, quotes, and whitespace in entrypoint must fail closed (P1-1)
    for bad_ep in [
        "/usr/bin/app;id",
        "/usr/bin/my app",
        "/usr/bin/app'x",
        "/usr/bin/$(id)",
        "/usr/bin/app`id`",
        "app&bg",
        "app|cat",
    ] {
        assert!(
            parse_guest_manifest(&format!(
                "schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"{bad_ep}\"\n"
            ))
            .is_err(),
            "expected unsafe entrypoint `{bad_ep}` rejected"
        );
    }

    // Arbitrary absolute paths outside /usr/bin and /bin must still fail closed
    assert!(
        parse_guest_manifest(
            "schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"/etc/passwd\"\n"
        )
        .is_err()
    );
    assert!(
        parse_guest_manifest(
            "schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"/usr/bin/../etc/passwd\"\n"
        )
        .is_err()
    );

    // Canonical sectioned sdk/templates/hello-cmu/mzd-guest.toml MUST parse cleanly!
    let hello_manifest_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates/hello-cmu/mzd-guest.toml");
    let hello_text =
        fs::read_to_string(&hello_manifest_path).expect("read hello-cmu/mzd-guest.toml");
    let hello = parse_guest_manifest(&hello_text).expect("parse hello-cmu/mzd-guest.toml");
    assert_eq!(hello.id, "hello-cmu");
    assert_eq!(hello.schema, 1);
    assert_eq!(hello.version.as_deref(), Some("0.1.0"));
    assert_eq!(hello.license.as_deref(), Some("GPL-3.0-or-later"));
    assert_eq!(hello.entrypoint, PathBuf::from("/usr/bin/hello-cmu"));
    assert_eq!(
        hello.host_entrypoint_path(Path::new("/work/guest")),
        PathBuf::from("/work/guest/hello-cmu")
    );
    assert_eq!(hello.storage_quota_mib, Some(4));
    assert!(
        hello.permissions.state_shm && hello.permissions.input_sock && hello.permissions.hal_sock
    );

    assert!(parse_kit_lock("schema = 1\nkit_version = \"0.2.0\"\nbase_bundle = \"x.tar\"\nbase_sha256 = \"short\"\n").is_err());
}

#[test]
fn pack_both_live_usb_and_split_toob_fast_and_verifiable() {
    let tmp = TempDir::new("e2e");
    // 4 MiB mock base initramfs -> verify sub-2-second zero-kernel-compile packing!
    let base_tar = make_mock_base_tar(tmp.path(), 4 * 1024 * 1024);

    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(guest_dir.join("assets/icons")).unwrap();
    fs::write(guest_dir.join("hello-cmu"), make_arm32_elf(4096)).unwrap();
    fs::write(guest_dir.join("assets/icons/logo.txt"), b"HELLO_CMU_ASSET").unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "schema = 1\nid = \"hello-cmu\"\nname = \"Hello CMU\"\nboard = \"mazda-gen1\"\nentrypoint = \"hello-cmu\"\nargs = [\"--fps\", \"60\"]\nassets = [\"assets\"]\n",
    )
    .unwrap();

    let lock_path = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "fastboot-emmc-boot1", &lock_path).unwrap();

    let out_dir = tmp.path().join("out");
    let report = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml,
        lock_path,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: out_dir.clone(),
        format: OutputFormat::Both,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .unwrap();

    assert_eq!(report.guest_id, "hello-cmu");
    assert!(
        report.elapsed.as_secs_f64() < 2.0,
        "zero-kernel-compile pack took {:?} (must be < 2.0 s!)",
        report.elapsed
    );

    // 1. Live-USB verification through mzd-boot-kexec manifest parser + SHA-256 verify
    let usb_dir = report.live_usb_dir.as_ref().unwrap();
    let verified = verify_live_usb_dir(usb_dir).unwrap();
    assert_eq!(verified.name, "Hello CMU");
    assert!(verified.safety.defer_on_reverse);

    // 2. Verify concatenated initramfs unpacks BOTH base entry AND guest overlay CPIO cleanly!
    let ir_bytes = fs::read(usb_dir.join(verified.initramfs.unwrap())).unwrap();
    let base_entries = parse_newc_entries(&ir_bytes).unwrap();
    assert!(
        base_entries.iter().any(|e| e.name == "etc/mzd/base-marker"),
        "missing base marker in base CPIO: {:?}",
        base_entries.iter().map(|e| &e.name).collect::<Vec<_>>()
    );
    let trailer_pos = ir_bytes
        .windows(b"TRAILER!!!\0".len())
        .position(|w| w == b"TRAILER!!!\0")
        .expect("base TRAILER!!!");
    let guest_start = align4(trailer_pos + b"TRAILER!!!\0".len());
    let guest_entries = parse_newc_entries(&ir_bytes[guest_start..]).unwrap();
    let names: Vec<&str> = guest_entries.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"bin/mzd-guest"));
    assert!(names.contains(&"etc/mzd/guest-start.sh"));
    assert!(names.contains(&"etc/mzd/guest.toml"));
    assert!(names.contains(&"usr/share/mzd/guest/hello-cmu/assets/icons/logo.txt"));

    // 3. Split-TOOB verification
    let toob_dir = report.split_toob_dir.as_ref().unwrap();
    let zimg_dtb = fs::read(toob_dir.join("zImage-dtb")).unwrap();
    let toob_ir = fs::read(toob_dir.join("guest-base.cpio")).unwrap();
    assert!(zimg_dtb.len() + toob_ir.len() <= SPLIT_TOOB_SAFE_IBC_CAP_BYTES);
    let update_manifest = fs::read_to_string(toob_dir.join("update-manifest.toml")).unwrap();
    assert!(update_manifest.contains("initrd_load_addr = \"0x1C000000\""));
}

#[test]
fn pack_fails_closed_on_lock_sha_mismatch_and_non_arm_elf() {
    let tmp = TempDir::new("fail-closed");
    let base_tar = make_mock_base_tar(tmp.path(), 1024);
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("app"), b"NOT_AN_ARM_ELF").unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "schema = 1\nid = \"bad\"\nname = \"Bad\"\nentrypoint = \"app\"\n",
    )
    .unwrap();
    let lock_path = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "sd-only", &lock_path).unwrap();

    // Non-ARM binary must fail closed when allow_host_binary = false
    let err = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock_path.clone(),
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out1"),
        format: OutputFormat::LiveUsb,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .unwrap_err();
    assert!(err.to_string().contains("ARM ELF"), "got: {err}");

    // Tampered base tarball must fail closed on lock SHA-256 check
    let mut tampered = fs::read(&base_tar).unwrap();
    tampered[10] ^= 0xFF;
    fs::write(&base_tar, tampered).unwrap();
    let err2 = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out2"),
        format: OutputFormat::LiveUsb,
        allow_host_binary: true,
        allow_bench_cmdline: false,
    })
    .unwrap_err();
    assert!(err2.to_string().contains("SHA-256 mismatch"), "got: {err2}");
}

#[test]
fn pack_real_hello_cmu_template_manifest_end_to_end() {
    let tmp = TempDir::new("hello-cmu-e2e");
    let base_tar = make_mock_base_tar(tmp.path(), 64 * 1024);

    let guest_dir = tmp.path().join("hello-cmu-stage");
    fs::create_dir_all(&guest_dir).unwrap();
    let template_manifest =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates/hello-cmu/mzd-guest.toml");
    let staged_manifest = guest_dir.join("mzd-guest.toml");
    fs::copy(&template_manifest, &staged_manifest).unwrap();
    // hello-cmu/mzd-guest.toml uses entrypoint = "/usr/bin/hello-cmu"; host_entrypoint_path resolves it safely inside guest_dir
    fs::write(guest_dir.join("hello-cmu"), make_arm32_elf(2048)).unwrap();

    let lock_path = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "fastboot-emmc-boot1", &lock_path).unwrap();

    let out_dir = tmp.path().join("live-usb");
    let report = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: staged_manifest,
        lock_path,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: out_dir.clone(),
        format: OutputFormat::LiveUsb,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .expect("pack real hello-cmu template manifest");

    assert_eq!(report.guest_id, "hello-cmu");
    let verified = verify_live_usb_dir(&out_dir).expect("verify Live-USB dir");
    assert_eq!(verified.name, "Hello CMU");

    let ir_bytes = fs::read(out_dir.join(verified.initramfs.unwrap())).unwrap();
    let trailer_pos = ir_bytes
        .windows(b"TRAILER!!!\0".len())
        .position(|w| w == b"TRAILER!!!\0")
        .expect("base TRAILER!!!");
    let guest_start = align4(trailer_pos + b"TRAILER!!!\0".len());
    let guest_entries = parse_newc_entries(&ir_bytes[guest_start..]).unwrap();
    let start_sh = guest_entries
        .iter()
        .find(|e| e.name == "etc/mzd/guest-start.sh")
        .expect("guest-start.sh in overlay");
    let start_text = std::str::from_utf8(start_sh.data).unwrap();
    assert!(
        start_text.contains("MZD_GUEST_DIR='/var/lib/mzd/guest/hello-cmu'"),
        "expected singular /var/lib/mzd/guest/hello-cmu in guest-start.sh, got: {start_text}"
    );
}

#[test]
fn pack_composable_sidecar_layer_and_multi_file_rootfs_under_500ms() {
    let tmp = TempDir::new("layers-rootfs");
    let base_tar = make_mock_base_tar(tmp.path(), 256 * 1024);

    // Build an external `cprxd` composable sidecar layer tarball (outside mzd-kit-base!)
    let cprxd_bin = make_arm32_elf(8192);
    let cprxd_hook = b"#!/bin/sh\nexport CPRX_RUN_DIR=/run/cprxd\nexec /usr/bin/cprxd --vpu-sock /run/mzd/vpu-stream.sock --bt-coex-path=none\n";
    let layer_tar_bytes = build_ustar_tar_with_modes(&[
        ("cprxd-0.2.0/usr/bin/cprxd", 0o755, &cprxd_bin),
        ("cprxd-0.2.0/etc/mzd/services.d/cprxd.sh", 0o755, cprxd_hook),
        ("cprxd-0.2.0/etc/mzd/wifi-ssid", 0o644, b"CarPlay-AP\n"),
    ]);
    let layer_path = tmp.path().join("cprxd-armv7.tar");
    fs::write(&layer_path, &layer_tar_bytes).unwrap();

    // Multi-file Guest using `rootfs = "rootfs"` + declarative `[[layers]]`
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(guest_dir.join("rootfs/usr/bin")).unwrap();
    fs::create_dir_all(guest_dir.join("rootfs/usr/share/demo-guest/shaders")).unwrap();
    fs::write(
        guest_dir.join("rootfs/usr/bin/demo-guest"),
        make_arm32_elf(4096),
    )
    .unwrap();
    fs::write(
        guest_dir.join("rootfs/usr/share/demo-guest/shaders/ui.frag"),
        b"precision mediump float; void main() { gl_FragColor = vec4(1.0); }\n",
    )
    .unwrap();

    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        concat!(
            "[guest]\n",
            "schema = 1\n",
            "id = \"demo-guest\"\n",
            "name = \"Demo Composable Guest\"\n",
            "board = \"mazda-gen1\"\n",
            "entrypoint = \"/usr/bin/demo-guest\"\n",
            "rootfs = \"rootfs\"\n",
            "args = [\"--cmu\"]\n",
            "\n",
            "[[layers]]\n",
            "id = \"cprxd\"\n",
        ),
    )
    .unwrap();

    let lock_path = guest_dir.join("mzd-kit.lock");
    let locked = write_lock_for_bundle_and_layers(
        &base_tar,
        "0.2.0",
        "fastboot-emmc-boot1",
        &[("cprxd".to_string(), layer_path.clone())],
        &lock_path,
    )
    .unwrap();
    assert_eq!(locked.layers.len(), 1);
    assert_eq!(locked.layers[0].id, "cprxd");

    let mut overrides = BTreeMap::new();
    overrides.insert("cprxd".to_string(), layer_path);

    let out_dir = tmp.path().join("dist");
    let report = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path,
        base_bundle_override: Some(base_tar),
        layer_overrides: overrides,
        out_dir: out_dir.clone(),
        format: OutputFormat::Both,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .unwrap();

    assert_eq!(report.layers_applied, vec!["cprxd"]);
    assert!(report.layer_overlay_cpio_bytes > 0);
    assert!(
        report.elapsed.as_millis() < 500,
        "composable pack took {:?} (expected < 500 ms)",
        report.elapsed
    );

    // Inspect all 3 concatenated CPIO segments: base -> layers -> guest
    let usb_dir = report.live_usb_dir.as_ref().unwrap();
    let verified = verify_live_usb_dir(usb_dir).unwrap();
    let ir_bytes = fs::read(usb_dir.join(verified.initramfs.unwrap())).unwrap();

    let mut trailers = Vec::new();
    let mut off = 0usize;
    let needle = b"TRAILER!!!\0";
    while let Some(pos) = ir_bytes[off..]
        .windows(needle.len())
        .position(|w| w == needle)
    {
        let abs = off + pos;
        trailers.push(abs);
        off = abs + needle.len();
    }
    assert_eq!(
        trailers.len(),
        3,
        "expected 3 CPIO segments (base + layers + guest)"
    );

    let layer_start = align4(trailers[0] + needle.len());
    let layer_entries = parse_newc_entries(&ir_bytes[layer_start..]).unwrap();
    let cprxd_bin_entry = layer_entries
        .iter()
        .find(|e| e.name == "usr/bin/cprxd")
        .expect("cprxd binary in layer CPIO");
    assert_eq!(cprxd_bin_entry.mode, CPIO_MODE_REG_EXEC);
    let cprxd_hook_entry = layer_entries
        .iter()
        .find(|e| e.name == "etc/mzd/services.d/cprxd.sh")
        .expect("cprxd service hook in layer CPIO");
    assert_eq!(cprxd_hook_entry.mode, CPIO_MODE_REG_EXEC);
    assert!(
        layer_entries
            .iter()
            .any(|e| e.name == "etc/mzd/wifi-ssid" && e.mode == CPIO_MODE_REG_RO)
    );

    let guest_start = align4(trailers[1] + needle.len());
    let guest_entries = parse_newc_entries(&ir_bytes[guest_start..]).unwrap();
    assert!(
        guest_entries
            .iter()
            .any(|e| e.name == "usr/bin/demo-guest" && e.mode == CPIO_MODE_REG_EXEC)
    );
    assert!(
        guest_entries
            .iter()
            .any(|e| e.name == "usr/share/demo-guest/shaders/ui.frag")
    );
    let start_sh = guest_entries
        .iter()
        .find(|e| e.name == "etc/mzd/guest-start.sh")
        .unwrap();
    let start_text = std::str::from_utf8(start_sh.data).unwrap();
    assert!(
        start_text
            .contains("export MZD_GUEST_LOG_DIR=\"${MZD_GUEST_LOG_DIR:-/tmp/mzd-guest-logs}\""),
        "expected MZD_GUEST_LOG_DIR export in guest-start.sh, got: {start_text}"
    );
    assert!(
        start_text.contains("exec '/usr/bin/demo-guest' '--cmu'"),
        "expected single-quoted direct rootfs entrypoint exec, got: {start_text}"
    );
}

#[test]
fn pack_rejects_tampered_layer_and_protected_layer1_overwrite() {
    let tmp = TempDir::new("layer-fail-closed");
    let base_tar = make_mock_base_tar(tmp.path(), 4096);

    // 1. Layer attempting to overwrite protected Layer-1 /bin/mzdd MUST fail closed!
    let evil_layer_bytes = build_ustar_tar_with_modes(&[("bin/mzdd", 0o755, &make_arm32_elf(128))]);
    let evil_layer_path = tmp.path().join("evil.tar");
    fs::write(&evil_layer_path, &evil_layer_bytes).unwrap();

    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("app"), make_arm32_elf(256)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "schema = 1\nid = \"app\"\nname = \"App\"\nentrypoint = \"app\"\n\n[[layers]]\nid = \"evil\"\n",
    )
    .unwrap();

    let lock_path = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle_and_layers(
        &base_tar,
        "0.2.0",
        "sd-only",
        &[("evil".to_string(), evil_layer_path.clone())],
        &lock_path,
    )
    .unwrap();

    let mut overrides = BTreeMap::new();
    overrides.insert("evil".to_string(), evil_layer_path.clone());

    let err = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock_path.clone(),
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: overrides.clone(),
        out_dir: tmp.path().join("out-evil"),
        format: OutputFormat::LiveUsb,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .unwrap_err();
    assert!(
        err.to_string().contains("protected Layer-1"),
        "expected Layer-1 overwrite rejection, got: {err}"
    );

    // 2. Layer attempting to overwrite /bin/sh or Layer-1 binaries MUST also fail closed (P1-2)!
    for protected_target in [
        "bin/sh",
        "bin/ash",
        "usr/bin/mzd-vpu",
        "usr/bin/mzd-check",
        "etc/mzd-sysroot",
    ] {
        let sh_layer_bytes =
            build_ustar_tar_with_modes(&[(protected_target, 0o755, &make_arm32_elf(128))]);
        let sh_layer_path = tmp.path().join("prot.tar");
        fs::write(&sh_layer_path, &sh_layer_bytes).unwrap();
        let prot_lock = tmp.path().join("prot.lock");
        write_lock_for_bundle_and_layers(
            &base_tar,
            "0.2.0",
            "sd-only",
            &[("evil".to_string(), sh_layer_path.clone())],
            &prot_lock,
        )
        .unwrap();
        let mut prot_ov = BTreeMap::new();
        prot_ov.insert("evil".to_string(), sh_layer_path);
        let prot_err = pack_guest(&PackOptions {
            guest_dir: guest_dir.clone(),
            guest_manifest_path: guest_toml.clone(),
            lock_path: prot_lock,
            base_bundle_override: Some(base_tar.clone()),
            layer_overrides: prot_ov,
            out_dir: tmp.path().join("out-prot"),
            format: OutputFormat::LiveUsb,
            allow_host_binary: false,
            allow_bench_cmdline: false,
        })
        .unwrap_err();
        assert!(
            prot_err.to_string().contains("protected Layer-1"),
            "expected `{protected_target}` rejected, got: {prot_err}"
        );
    }

    // 3. Duplicate CPIO path (rootfs/bin/mzd-guest colliding with flat entrypoint) MUST fail closed!
    let dup_guest = tmp.path().join("dup-guest");
    fs::create_dir_all(dup_guest.join("rootfs/bin")).unwrap();
    fs::write(dup_guest.join("app"), make_arm32_elf(256)).unwrap();
    fs::write(dup_guest.join("rootfs/bin/mzd-guest"), make_arm32_elf(256)).unwrap();
    let dup_toml = dup_guest.join("mzd-guest.toml");
    fs::write(
        &dup_toml,
        "schema = 1\nid = \"dup\"\nname = \"Dup\"\nentrypoint = \"app\"\nrootfs = \"rootfs\"\n",
    )
    .unwrap();
    let dup_lock = dup_guest.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "sd-only", &dup_lock).unwrap();
    let dup_err = pack_guest(&PackOptions {
        guest_dir: dup_guest,
        guest_manifest_path: dup_toml,
        lock_path: dup_lock,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out-dup"),
        format: OutputFormat::LiveUsb,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .unwrap_err();
    assert!(
        dup_err.to_string().contains("duplicate CPIO entry path"),
        "expected duplicate CPIO path rejection, got: {dup_err}"
    );

    // 4. Tampered layer SHA-256 MUST fail closed BEFORE parsing tar!
    let mut tampered = evil_layer_bytes;
    tampered[0] ^= 0xFF;
    fs::write(&evil_layer_path, tampered).unwrap();
    let err2 = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path,
        base_bundle_override: Some(base_tar),
        layer_overrides: overrides,
        out_dir: tmp.path().join("out-tamper"),
        format: OutputFormat::LiveUsb,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .unwrap_err();
    assert!(
        err2.to_string().contains("SHA-256 mismatch"),
        "expected layer SHA-256 mismatch, got: {err2}"
    );
}
