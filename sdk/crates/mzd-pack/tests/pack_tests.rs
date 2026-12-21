// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit & integration tests for `mzd-pack` (including <2 s packing speed proof, Live-USB +
//! Two-Stage output, CPIO overlay verification, and fail-closed security guards).

use mzd_boot_kexec::sha256::Sha256;
use mzd_pack::manifest::{
    parse_guest_manifest, parse_guest_manifest_with_options, parse_kit_lock, validate_guest_id,
};
use mzd_pack::{
    OutputFormat, PackOptions, pack_guest, verify_live_usb_dir, write_lock_for_bundle,
    write_lock_for_bundle_and_layers,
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
    dtb[8..12].copy_from_slice(&40u32.to_be_bytes()); // off_dt_struct
    dtb[12..16].copy_from_slice(&56u32.to_be_bytes()); // off_dt_strings
    dtb[16..20].copy_from_slice(&40u32.to_be_bytes()); // off_mem_rsvmap
    dtb[20..24].copy_from_slice(&17u32.to_be_bytes()); // version = 17
    dtb[24..28].copy_from_slice(&16u32.to_be_bytes()); // last_comp_version = 16
    dtb[32..36].copy_from_slice(&0u32.to_be_bytes()); // size_dt_strings
    dtb[36..40].copy_from_slice(&16u32.to_be_bytes()); // size_dt_struct
    dtb[40..44].copy_from_slice(&1u32.to_be_bytes()); // FDT_BEGIN_NODE ""
    dtb[44..48].copy_from_slice(&0u32.to_be_bytes());
    dtb[48..52].copy_from_slice(&2u32.to_be_bytes()); // FDT_END_NODE
    dtb[52..56].copy_from_slice(&9u32.to_be_bytes()); // FDT_END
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
        hello.binary,
        Some(PathBuf::from(
            "target/armv7-unknown-linux-gnueabihf/release/hello-cmu"
        ))
    );
    assert_eq!(
        hello.host_entrypoint_path(Path::new("/work/guest")),
        PathBuf::from("/work/guest/hello-cmu")
    );
    assert_eq!(hello.storage_quota_mib, Some(4));
    assert!(hello.mzdd_enabled);

    assert!(parse_kit_lock("schema = 1\nkit_version = \"0.2.0\"\nbase_bundle = \"x.tar\"\nbase_sha256 = \"short\"\n").is_err());
}

#[test]
fn pack_live_usb_fast_and_verifiable() {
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
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: out_dir.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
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
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out1"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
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
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out2"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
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
    // hello-cmu/mzd-guest.toml declares explicit [guest] binary = "target/armv7-unknown-linux-gnueabihf/release/hello-cmu"
    let bin_path = guest_dir.join("target/armv7-unknown-linux-gnueabihf/release/hello-cmu");
    fs::create_dir_all(bin_path.parent().unwrap()).unwrap();
    fs::write(&bin_path, make_arm32_elf(2048)).unwrap();

    let lock_path = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "fastboot-emmc-boot1", &lock_path).unwrap();

    let out_dir = tmp.path().join("live-usb");
    let report = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: staged_manifest,
        lock_path,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: out_dir.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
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
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: overrides,
        out_dir: out_dir.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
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
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: overrides.clone(),
        out_dir: tmp.path().join("out-evil"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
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
            binary_override: None,
            base_bundle_override: Some(base_tar.clone()),
            layer_overrides: prot_ov,
            out_dir: tmp.path().join("out-prot"),
            format: OutputFormat::LiveUsb,
            rootfs_dir: None,
            rootfs_tar: None,
            stage1_bin: None,
            stage2_overlay: None,
            slot_initramfs: None,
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
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out-dup"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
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
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: overrides,
        out_dir: tmp.path().join("out-tamper"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .unwrap_err();
    assert!(
        err2.to_string().contains("SHA-256 mismatch"),
        "expected layer SHA-256 mismatch, got: {err2}"
    );
}

fn make_mock_base_tar_with_manifest(
    dir: &Path,
    kit_ver: &str,
    profile: &str,
    schema_version: u32,
) -> PathBuf {
    let mut zimage = vec![0xA5u8; 4096];
    zimage[36..40].copy_from_slice(&0x016F_2818u32.to_le_bytes());
    let mut dtb = vec![0u8; 64];
    let dtb_len = dtb.len() as u32;
    dtb[0..4].copy_from_slice(&0xD00D_FEEDu32.to_be_bytes());
    dtb[4..8].copy_from_slice(&dtb_len.to_be_bytes());
    dtb[8..12].copy_from_slice(&40u32.to_be_bytes()); // off_dt_struct
    dtb[12..16].copy_from_slice(&56u32.to_be_bytes()); // off_dt_strings
    dtb[16..20].copy_from_slice(&40u32.to_be_bytes()); // off_mem_rsvmap
    dtb[20..24].copy_from_slice(&17u32.to_be_bytes()); // version = 17
    dtb[24..28].copy_from_slice(&16u32.to_be_bytes()); // last_comp_version = 16
    dtb[32..36].copy_from_slice(&0u32.to_be_bytes()); // size_dt_strings
    dtb[36..40].copy_from_slice(&16u32.to_be_bytes()); // size_dt_struct
    dtb[40..44].copy_from_slice(&1u32.to_be_bytes()); // FDT_BEGIN_NODE ""
    dtb[44..48].copy_from_slice(&0u32.to_be_bytes());
    dtb[48..52].copy_from_slice(&2u32.to_be_bytes()); // FDT_END_NODE
    dtb[52..56].copy_from_slice(&9u32.to_be_bytes()); // FDT_END
    let base_cpio = build_newc_archive(&[CpioEntry {
        name: "etc/mzd/base-marker",
        mode: CPIO_MODE_REG_RO,
        data: b"base",
    }])
    .unwrap();
    let manifest_json = format!(
        "{{\n  \"arch\": \"armv7-unknown-linux-gnueabihf\",\n  \"board\": \"mazda-gen1\",\n  \"components\": {{\n    \"zimage\": {{ \"path\": \"zImage\", \"kit_version\": \"ignored-nested\" }}\n  }},\n  \"kit_version\": \"{kit_ver}\",\n  \"profile\": \"{profile}\",\n  \"schema_version\": {schema_version}\n}}\n"
    );

    let z_sha = Sha256::hash_bytes(&zimage).to_hex();
    let d_sha = Sha256::hash_bytes(&dtb).to_hex();
    let i_sha = Sha256::hash_bytes(&base_cpio).to_hex();
    let m_sha = Sha256::hash_bytes(manifest_json.as_bytes()).to_hex();
    let sums = format!(
        "{d_sha}  dtb/imx6q-mazda-cmu.dtb\n{i_sha}  initramfs/base.cpio\n{m_sha}  manifest.json\n{z_sha}  zImage\n"
    );
    let prefix = format!("mzd-kit-base-{kit_ver}");
    let tar_bytes = build_ustar_tar(&[
        (&format!("{prefix}/SHA256SUMS"), sums.as_bytes()),
        (&format!("{prefix}/dtb/imx6q-mazda-cmu.dtb"), &dtb),
        (&format!("{prefix}/initramfs/base.cpio"), &base_cpio),
        (&format!("{prefix}/manifest.json"), manifest_json.as_bytes()),
        (&format!("{prefix}/zImage"), &zimage),
    ]);
    let bundle_path = dir.join(format!("mzd-kit-base-{kit_ver}.tar"));
    fs::write(&bundle_path, tar_bytes).unwrap();
    bundle_path
}

#[test]
fn explicit_manifest_binary_and_cli_override_and_actionable_errors() {
    let tmp = TempDir::new("binary-dx");
    let base_tar = make_mock_base_tar(tmp.path(), 4096);

    // 1. Unsafe [guest] binary values MUST fail closed at parse time
    for bad_bin in ["../target/app", "/abs/path/app", "a\\b", ""] {
        assert!(
            parse_guest_manifest(&format!(
                "schema = 1\nid = \"amber-os\"\nname = \"Amber OS\"\nentrypoint = \"/usr/bin/amber-os\"\nbinary = \"{bad_bin}\"\n"
            ))
            .is_err(),
            "expected unsafe binary `{bad_bin}` rejected"
        );
    }

    // 2. Cargo-style [guest] binary = "target/armv7-unknown-linux-gnueabihf/release/amber-os"
    let guest_dir = tmp.path().join("amber-os");
    let rel_bin = "target/armv7-unknown-linux-gnueabihf/release/amber-os";
    fs::create_dir_all(guest_dir.join("target/armv7-unknown-linux-gnueabihf/release")).unwrap();
    fs::write(guest_dir.join(rel_bin), make_arm32_elf(1024)).unwrap();

    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        format!(
            "[guest]\nid = \"amber-os\"\nname = \"Amber OS\"\nentrypoint = \"/usr/bin/amber-os\"\nbinary = \"{rel_bin}\"\n\n[runtime]\nprotocol_version = 1\n"
        ),
    )
    .unwrap();
    let lock_path = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "fastboot-emmc-boot1", &lock_path).unwrap();

    let report = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock_path.clone(),
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out-manifest-bin"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .expect("pack using [guest] binary");
    assert_eq!(report.guest_id, "amber-os");
    assert!(report.compat_warnings.is_empty());

    // 3. When [guest] binary is missing, MUST fail closed (never silently fall back to stale ./amber-os)
    fs::remove_file(guest_dir.join(rel_bin)).unwrap();
    fs::write(guest_dir.join("amber-os"), make_arm32_elf(512)).unwrap();
    let missing_explicit = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock_path.clone(),
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out-missing-explicit"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .unwrap_err();
    let msg = missing_explicit.to_string();
    assert!(msg.contains("Tried:"), "expected Tried list, got: {msg}");
    assert!(
        msg.contains(rel_bin),
        "expected exact path tried, got: {msg}"
    );
    assert!(
        msg.contains("--binary"),
        "expected --binary fix hint, got: {msg}"
    );

    // 4. CLI --binary override works even to an out-of-tree binary and overrides [guest] binary
    let ext_bin = tmp.path().join("external-amber-os");
    fs::write(&ext_bin, make_arm32_elf(2048)).unwrap();
    let rep_override = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock_path.clone(),
        binary_override: Some(ext_bin.clone()),
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out-cli-override"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .expect("pack using CLI --binary override");
    assert_eq!(rep_override.guest_id, "amber-os");

    // 5. Default lookup (no binary, no --binary) missing error lists exact tried paths + all 3 fixes
    let bare_dir = tmp.path().join("bare-guest");
    fs::create_dir_all(&bare_dir).unwrap();
    let bare_toml = bare_dir.join("mzd-guest.toml");
    fs::write(
        &bare_toml,
        "[guest]\nid = \"bare\"\nname = \"Bare\"\nentrypoint = \"/usr/bin/bare\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let bare_lock = bare_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "sd-only", &bare_lock).unwrap();
    let bare_err = pack_guest(&PackOptions {
        guest_dir: bare_dir.clone(),
        guest_manifest_path: bare_toml,
        lock_path: bare_lock,
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out-bare"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .unwrap_err()
    .to_string();
    assert!(bare_err.contains("Tried:"), "got: {bare_err}");
    assert!(
        bare_err.contains(&bare_dir.join("bare").display().to_string()),
        "expected staged path tried, got: {bare_err}"
    );
    assert!(bare_err.contains("binary = \""), "got: {bare_err}");
    assert!(bare_err.contains("--binary "), "got: {bare_err}");

    // 6. Conflict between [guest] rootfs containing entrypoint and explicit --binary MUST fail closed
    let conflict_dir = tmp.path().join("conflict-guest");
    fs::create_dir_all(conflict_dir.join("rootfs/usr/bin")).unwrap();
    fs::write(
        conflict_dir.join("rootfs/usr/bin/demo"),
        make_arm32_elf(256),
    )
    .unwrap();
    let conflict_toml = conflict_dir.join("mzd-guest.toml");
    fs::write(
        &conflict_toml,
        "[guest]\nid = \"demo\"\nname = \"Demo\"\nentrypoint = \"/usr/bin/demo\"\nrootfs = \"rootfs\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let conflict_lock = conflict_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "sd-only", &conflict_lock).unwrap();
    let conflict_err = pack_guest(&PackOptions {
        guest_dir: conflict_dir,
        guest_manifest_path: conflict_toml,
        lock_path: conflict_lock,
        binary_override: Some(ext_bin),
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out-conflict"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .unwrap_err()
    .to_string();
    assert!(
        conflict_err.contains("conflicts with explicit binary"),
        "expected rootfs/binary conflict error, got: {conflict_err}"
    );
}

#[test]
fn version_compatibility_matrix_and_mismatch_warnings() {
    use mzd_pack::check_lock_bundle_compatibility;
    use mzd_pack::compat::{
        BaseManifestMeta, CargoSdkDeps, CompatCheckInput, SemVer, check_compatibility,
        parse_base_manifest_json,
    };

    let tmp = TempDir::new("compat");

    // 1. manifest.json parser ignores nested object fields and extracts top-level metadata cleanly
    let parsed_meta = parse_base_manifest_json(
        r#"{
          "board": "mazda-gen1",
          "components": { "zimage": { "kit_version": "9.9.9", "profile": "wrong" } },
          "kit_version": "0.2.0",
          "profile": "fastboot-emmc-boot1",
          "schema_version": 1
        }"#,
    );
    assert_eq!(parsed_meta.kit_version.as_deref(), Some("0.2.0"));
    assert_eq!(parsed_meta.profile.as_deref(), Some("fastboot-emmc-boot1"));
    assert_eq!(parsed_meta.board.as_deref(), Some("mazda-gen1"));
    assert_eq!(parsed_meta.schema_version, Some(1));

    // 2. Known-good PROTOCOL_V1 matrix: mzd-kit-base 0.2.0 + mzd-protocol 0.3.0 + mzd-dmabuf-egl 0.3.0 -> ZERO warnings!
    let base_020 = make_mock_base_tar_with_manifest(tmp.path(), "0.2.0", "fastboot-emmc-boot1", 1);
    let guest_dir = tmp.path().join("good-guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("good"), make_arm32_elf(512)).unwrap();
    fs::write(
        guest_dir.join("Cargo.toml"),
        "[package]\nname = \"good\"\nversion = \"0.1.0\"\n[dependencies]\nmzd-protocol = \"0.3\"\n",
    )
    .unwrap();
    fs::write(
        guest_dir.join("Cargo.lock"),
        concat!(
            "version = 4\n\n",
            "[[package]]\nname = \"mzd-protocol\"\nversion = \"0.3.0\"\n\n",
            "[[package]]\nname = \"mzd-dmabuf-egl\"\nversion = \"0.3.0\"\n",
        ),
    )
    .unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"good\"\nname = \"Good\"\nentrypoint = \"/usr/bin/good\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let lock_ok = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_020, "0.2.0", "fastboot-emmc-boot1", &lock_ok).unwrap();

    let rep_ok = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock_ok.clone(),
        binary_override: None,
        base_bundle_override: Some(base_020.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out-ok"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .unwrap();
    assert!(
        rep_ok.compat_warnings.is_empty(),
        "mzd-kit-base 0.2.0 + mzd-protocol 0.3.0 MUST have 0 warnings, got: {:?}",
        rep_ok.compat_warnings
    );

    // 3. Lockfile claiming kit_version 0.3.0 & profile sd-only against 0.2.0 fastboot tarball -> warns on BOTH!
    let lock_drift = guest_dir.join("drift.lock");
    let drift_parsed = write_lock_for_bundle(&base_020, "0.3.0", "sd-only", &lock_drift).unwrap();
    let lock_warns = check_lock_bundle_compatibility(&base_020, &drift_parsed);
    assert!(
        lock_warns
            .iter()
            .any(|w| w.code == "LOCK_BASE_VERSION_MISMATCH"),
        "expected LOCK_BASE_VERSION_MISMATCH, got: {lock_warns:?}"
    );
    assert!(
        lock_warns
            .iter()
            .any(|w| w.code == "LOCK_BASE_PROFILE_MISMATCH"),
        "expected LOCK_BASE_PROFILE_MISMATCH, got: {lock_warns:?}"
    );

    let rep_drift = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml,
        lock_path: lock_drift,
        binary_override: None,
        base_bundle_override: Some(base_020),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out-drift"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .unwrap();
    assert!(
        rep_drift
            .compat_warnings
            .iter()
            .any(|w| w.code == "LOCK_BASE_VERSION_MISMATCH")
    );
    assert!(
        rep_drift
            .compat_warnings
            .iter()
            .any(|w| w.code == "LOCK_BASE_PROFILE_MISMATCH")
    );

    // 4. Direct policy unit checks: pre-v1 base/crate, newer minor, and major mismatch
    let pre_v1_base = check_compatibility(&CompatCheckInput {
        tool_version: SemVer::new(0, 3, 0),
        guest: None,
        lock: None,
        base_meta: Some(&BaseManifestMeta {
            kit_version: Some("0.1.0".to_string()),
            ..BaseManifestMeta::default()
        }),
        cargo_deps: None,
    });
    assert!(pre_v1_base.iter().any(|w| w.code == "BASE_PRE_PROTOCOL_V1"));

    let pre_v1_crate = check_compatibility(&CompatCheckInput {
        tool_version: SemVer::new(0, 3, 0),
        guest: None,
        lock: None,
        base_meta: Some(&BaseManifestMeta {
            kit_version: Some("0.2.0".to_string()),
            ..BaseManifestMeta::default()
        }),
        cargo_deps: Some(&CargoSdkDeps {
            source_path: Some(PathBuf::from("Cargo.lock")),
            mzd_protocol: vec!["0.1.0".to_string()],
            mzd_dmabuf_egl: vec![],
            mzd_display: vec![],
        }),
    });
    assert!(
        pre_v1_crate
            .iter()
            .any(|w| w.code == "CRATE_PRE_PROTOCOL_V1")
    );

    let future_major = check_compatibility(&CompatCheckInput {
        tool_version: SemVer::new(0, 3, 0),
        guest: None,
        lock: None,
        base_meta: Some(&BaseManifestMeta {
            kit_version: Some("0.2.0".to_string()),
            ..BaseManifestMeta::default()
        }),
        cargo_deps: Some(&CargoSdkDeps {
            source_path: Some(PathBuf::from("Cargo.lock")),
            mzd_protocol: vec!["1.0.0".to_string()],
            mzd_dmabuf_egl: vec!["0.4.0".to_string()],
            mzd_display: vec!["0.3.0".to_string()],
        }),
    });
    assert!(
        future_major
            .iter()
            .any(|w| w.code == "CRATE_MAJOR_MISMATCH")
    );
    assert!(
        future_major
            .iter()
            .any(|w| w.code == "CRATE_NEWER_THAN_TOOL")
    );
    assert!(
        !future_major
            .iter()
            .any(|w| w.message.contains("mzd-display")),
        "mzd-display 0.3.0 should not warn: {future_major:?}"
    );

    // 5. Real CLI test (`mzd-pack lock` & `mzd-pack pack --binary`) verifying stderr warnings
    let pack_bin = env!("CARGO_BIN_EXE_mzd-pack");
    let cli_dir = tmp.path().join("cli-e2e");
    fs::create_dir_all(&cli_dir).unwrap();
    let base_for_cli =
        make_mock_base_tar_with_manifest(&cli_dir, "0.2.0", "fastboot-emmc-boot1", 1);
    let cli_lock = cli_dir.join("mzd-kit.lock");
    let lock_out = std::process::Command::new(pack_bin)
        .args([
            "lock",
            "--base",
            base_for_cli.to_str().unwrap(),
            "--kit-version",
            "0.3.0",
            "--profile",
            "fastboot-emmc-boot1",
            "--out",
            cli_lock.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(lock_out.status.success());
    let lock_stderr = String::from_utf8_lossy(&lock_out.stderr);
    assert!(
        lock_stderr.contains("MZD_COMPAT_WARN: [LOCK_BASE_VERSION_MISMATCH]"),
        "expected lock compat warning on stderr, got: {lock_stderr}"
    );

    let cli_bin = cli_dir.join("custom-out-of-tree-guest");
    fs::write(&cli_bin, make_arm32_elf(1024)).unwrap();
    let cli_manifest = cli_dir.join("mzd-guest.toml");
    fs::write(
        &cli_manifest,
        "[guest]\nid = \"cli-guest\"\nname = \"CLI Guest\"\nentrypoint = \"/usr/bin/cli-guest\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let pack_out = std::process::Command::new(pack_bin)
        .args([
            "pack",
            "--guest",
            cli_manifest.to_str().unwrap(),
            "--lock",
            cli_lock.to_str().unwrap(),
            "--base",
            base_for_cli.to_str().unwrap(),
            "--binary",
            cli_bin.to_str().unwrap(),
            "--out",
            cli_dir.join("dist").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        pack_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&pack_out.stderr)
    );
    assert!(String::from_utf8_lossy(&pack_out.stdout).contains("MZD_PACK_OK:"));
    assert!(
        String::from_utf8_lossy(&pack_out.stderr)
            .contains("MZD_COMPAT_WARN: [LOCK_BASE_VERSION_MISMATCH]"),
        "stderr: {}",
        String::from_utf8_lossy(&pack_out.stderr)
    );
}

#[test]
fn guest_launcher_execs_directly_without_sandbox_and_runtime_mzdd_controls_disable_marker() {
    let tmp = TempDir::new("mzdd-opt-out");
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("app"), make_arm32_elf(256)).unwrap();

    // 1. Legacy `[permissions]` sandbox section is rejected fail-closed (full Linux root freedom).
    let raw_legacy_perms = "[guest]\nid = \"app\"\nname = \"App\"\nentrypoint = \"app\"\n\n[runtime]\nprotocol_version = 1\n\n[permissions]\nsystem_time = true\n";
    assert!(
        parse_guest_manifest(raw_legacy_perms).is_err(),
        "removed [permissions] sandbox section must be rejected"
    );

    // 2. Default (`[runtime] mzdd` omitted -> true): direct `exec`, zero `mzdctl exec-guest`,
    //    and NO `etc/mzd/mzdd-disabled` marker staged.
    let raw_default = "[guest]\nid = \"app\"\nname = \"App\"\nentrypoint = \"app\"\n\n[runtime]\nprotocol_version = 1\n";
    let parsed_default = parse_guest_manifest(raw_default).unwrap();
    assert!(parsed_default.mzdd_enabled);
    let cpio_default = mzd_pack::build_guest_overlay_cpio(
        &guest_dir,
        &parsed_default,
        raw_default.as_bytes(),
        false,
    )
    .unwrap();
    let entries_default = parse_newc_entries(&cpio_default).unwrap();
    let sh_default = std::str::from_utf8(
        entries_default
            .iter()
            .find(|e| e.name == "etc/mzd/guest-start.sh")
            .unwrap()
            .data,
    )
    .unwrap();
    assert!(
        sh_default.contains("exec '/bin/mzd-guest'") && !sh_default.contains("mzdctl exec-guest"),
        "guest-start.sh must exec Guest directly without capability stripping: {sh_default}"
    );
    assert!(
        !entries_default
            .iter()
            .any(|e| e.name == "etc/mzd/mzdd-disabled"),
        "default overlay must not stage etc/mzd/mzdd-disabled"
    );

    // 3. Explicit `[runtime] mzdd = false`: stages `etc/mzd/mzdd-disabled` regular marker file.
    let raw_disabled = "[guest]\nid = \"app\"\nname = \"App\"\nentrypoint = \"app\"\n\n[runtime]\nprotocol_version = 1\nmzdd = false\n";
    let parsed_disabled = parse_guest_manifest(raw_disabled).unwrap();
    assert!(!parsed_disabled.mzdd_enabled);
    let cpio_disabled = mzd_pack::build_guest_overlay_cpio(
        &guest_dir,
        &parsed_disabled,
        raw_disabled.as_bytes(),
        false,
    )
    .unwrap();
    let entries_disabled = parse_newc_entries(&cpio_disabled).unwrap();
    let marker = entries_disabled
        .iter()
        .find(|e| e.name == "etc/mzd/mzdd-disabled")
        .expect("mzdd = false must stage etc/mzd/mzdd-disabled");
    assert!(!marker.data.is_empty());

    // 4. Protected path guard prevents rootfs/layer spoofing of `etc/mzd/mzdd-disabled`.
    assert!(mzd_pack::validate_overlay_target_path("etc/mzd/mzdd-disabled").is_err());
}

#[test]
fn p1_6_pack_live_usb_emits_kexec_module_version_and_canonical_board() {
    let tmp = TempDir::new("p1-6-kexec-ko");
    let mut zimage = vec![0xA5u8; 4096];
    zimage[36..40].copy_from_slice(&0x016F_2818u32.to_le_bytes());
    let mut dtb = vec![0u8; 64];
    dtb[0..4].copy_from_slice(&0xD00D_FEEDu32.to_be_bytes());
    dtb[4..8].copy_from_slice(&64u32.to_be_bytes());
    let initramfs = build_newc_archive(&[CpioEntry {
        name: "init",
        mode: CPIO_MODE_REG_EXEC,
        data: b"#!/bin/sh\n",
    }])
    .unwrap();
    let kexec_ko = make_arm32_elf(1024);
    let sums = format!(
        "{}  dtb/imx6q-mazda-cmu.dtb\n{}  initramfs/initramfs-hw11.cpio\n{}  kexec/oc_kexec_jump-hw11.ko\n{}  zImage\n",
        Sha256::hash_bytes(&dtb).to_hex(),
        Sha256::hash_bytes(&initramfs).to_hex(),
        Sha256::hash_bytes(&kexec_ko).to_hex(),
        Sha256::hash_bytes(&zimage).to_hex(),
    );
    let tar = build_ustar_tar(&[
        ("mzd-kit-base-0.4.0/zImage", &zimage),
        ("mzd-kit-base-0.4.0/dtb/imx6q-mazda-cmu.dtb", &dtb),
        (
            "mzd-kit-base-0.4.0/initramfs/initramfs-hw11.cpio",
            &initramfs,
        ),
        ("mzd-kit-base-0.4.0/kexec/oc_kexec_jump-hw11.ko", &kexec_ko),
        ("mzd-kit-base-0.4.0/SHA256SUMS", sums.as_bytes()),
    ]);
    let base_tar = tmp.path().join("mzd-kit-base-0.4.0.tar");
    fs::write(&base_tar, &tar).unwrap();

    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("hello"), make_arm32_elf(256)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"hello\"\nname = \"Hello\"\nversion = \"0.5.0\"\nboard = \"mazda-gen1\"\nentrypoint = \"hello\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let lock = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.4.0", "sd-only", &lock).unwrap();

    let out = tmp.path().join("out-live");
    let rep = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path: lock,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: out.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .expect("pack_guest with kexec_ko");

    let live_dir = rep.live_usb_dir.expect("live_usb_dir");
    assert_eq!(
        fs::read(live_dir.join("oc_kexec_jump-hw11.ko")).unwrap(),
        kexec_ko
    );
    let toml_txt = fs::read_to_string(live_dir.join("cmu-boot.toml")).unwrap();
    assert!(toml_txt.contains("board = \"mazda-gen1-imx6q\""));
    assert!(toml_txt.contains("version = \"0.5.0\""));
    assert!(toml_txt.contains("kexec_module = \"oc_kexec_jump-hw11.ko\""));
    let expected_ko_sha = Sha256::hash_bytes(&kexec_ko).to_hex();
    assert!(toml_txt.contains(&format!("kexec_module = \"{expected_ko_sha}\"")));
    let sha_txt = fs::read_to_string(live_dir.join("SHA256SUMS")).unwrap();
    assert!(sha_txt.contains("oc_kexec_jump-hw11.ko"));

    let verified = verify_live_usb_dir(&live_dir).expect("verify_live_usb_dir with kexec_module");
    assert_eq!(
        verified.kexec_module.as_deref(),
        Some(Path::new("oc_kexec_jump-hw11.ko"))
    );

    // Tampering kexec_module MUST fail verify_live_usb_dir closed!
    fs::write(live_dir.join("oc_kexec_jump-hw11.ko"), b"tampered").unwrap();
    assert!(verify_live_usb_dir(&live_dir).is_err());
}

#[test]
fn pack_guest_and_verify_single_fat32_rootfs_tar_dir_and_tar_modes() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = TempDir::new("pack-rootfs-tar");
    let base_tar = make_mock_base_tar(tmp.path(), 1024);

    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("hello"), make_arm32_elf(256)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"hello\"\nname = \"Hello\"\nversion = \"0.5.0\"\nboard = \"mazda-gen1\"\nentrypoint = \"hello\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let lock = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.4.0", "fastboot-emmc-boot1", &lock).unwrap();

    // Prepare OS rootfs dir with executable /init + POSIX symlinks (preserved inside FAT32 rootfs.tar!)
    let rf_dir = tmp.path().join("os-rootfs");
    fs::create_dir_all(rf_dir.join("bin")).unwrap();
    fs::write(rf_dir.join("init"), b"#!/bin/sh\nexec /bin/busybox sh\n").unwrap();
    fs::set_permissions(rf_dir.join("init"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(rf_dir.join("bin/busybox"), b"ELF-BB").unwrap();
    symlink("busybox", rf_dir.join("bin/sh")).unwrap();

    // 1. Pack with --rootfs-dir -> emits rootfs.tar + SHA256SUMS entry & verifies cleanly!
    let out1 = tmp.path().join("out-from-dir");
    let rep1 = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock.clone(),
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: out1.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: Some(rf_dir.clone()),
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .expect("pack_guest with rootfs_dir");
    let live1 = rep1.live_usb_dir.expect("live_usb_dir");
    let packed_tar = live1.join("rootfs.tar");
    assert!(packed_tar.is_file());
    let tar_sha = rep1.rootfs_tar_sha256.expect("rootfs_tar_sha256");
    assert!(rep1.rootfs_tar_bytes.unwrap_or(0) >= 1536);
    let sums1 = fs::read_to_string(live1.join("SHA256SUMS")).unwrap();
    assert!(sums1.contains(&format!("{}  rootfs.tar", tar_sha.to_hex())));
    verify_live_usb_dir(&live1).expect("verify_live_usb_dir with rootfs.tar");

    // 2. Pack with --rootfs-tar (prebuilt tar) -> identical SHA-256 & verifies cleanly!
    let out2 = tmp.path().join("out-from-tar");
    let rep2 = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock.clone(),
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: out2.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: Some(packed_tar.clone()),
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .expect("pack_guest with rootfs_tar");
    assert_eq!(rep2.rootfs_tar_sha256, Some(tar_sha));
    let live2 = rep2.live_usb_dir.expect("live2");
    verify_live_usb_dir(&live2).expect("verify_live_usb_dir from prebuilt tar");

    // 3. Tampering rootfs.tar MUST fail verify_live_usb_dir closed!
    let mut raw = fs::read(live2.join("rootfs.tar")).unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 0xff;
    fs::write(live2.join("rootfs.tar"), &raw).unwrap();
    assert!(verify_live_usb_dir(&live2).is_err());

    // 4. Both --rootfs-dir and --rootfs-tar MUST fail closed!
    assert!(
        pack_guest(&PackOptions {
            guest_dir: guest_dir.clone(),
            guest_manifest_path: guest_toml.clone(),
            lock_path: lock.clone(),
            binary_override: None,
            base_bundle_override: Some(base_tar.clone()),
            layer_overrides: BTreeMap::new(),
            out_dir: tmp.path().join("out-both-err"),
            format: OutputFormat::LiveUsb,
            rootfs_dir: Some(rf_dir),
            rootfs_tar: Some(packed_tar),
            stage1_bin: None,
            stage2_overlay: None,
            slot_initramfs: None,
            allow_host_binary: false,
            allow_bench_cmdline: false,
        })
        .is_err()
    );
}

#[test]
fn pack_guest_never_emits_retired_mzd_boot_initramfs_and_cli_rejects_retired_flags() {
    let tmp = TempDir::new("no-mb-ir");
    let base_tar = make_mock_base_tar(tmp.path(), 1024);

    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("hello"), make_arm32_elf(256)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"hello\"\nname = \"Hello\"\nversion = \"0.5.0\"\nboard = \"mazda-gen1\"\nentrypoint = \"hello\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let lock = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.4.0", "fastboot-emmc-boot1", &lock).unwrap();

    // 1. Packing with `--rootfs-dir` MUST NOT emit any `mzd-boot-*` initramfs file (-8.35 MiB stick savings!).
    let rf_dir = tmp.path().join("os-rootfs");
    fs::create_dir_all(&rf_dir).unwrap();
    fs::write(rf_dir.join("init"), b"#!/bin/sh\n").unwrap();
    let out = tmp.path().join("out-rootfs");
    let rep = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path: lock,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: out,
        format: OutputFormat::LiveUsb,
        rootfs_dir: Some(rf_dir),
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .expect("pack_guest with rootfs_dir");
    let live = rep.live_usb_dir.expect("live_usb_dir");
    let verified = verify_live_usb_dir(&live).expect("verify_live_usb_dir");
    assert_eq!(verified.id.as_deref(), Some("hello"));
    assert_eq!(verified.rootfs_tar_sha256, rep.rootfs_tar_sha256);
    let toml_txt = fs::read_to_string(live.join("cmu-boot.toml")).unwrap();
    assert!(!toml_txt.contains("mzd_boot_initramfs"));
    assert!(toml_txt.contains("id = \"hello\""));
    assert!(toml_txt.contains(&format!(
        "rootfs_tar = \"{}\"",
        rep.rootfs_tar_sha256.unwrap().to_hex()
    )));
    let sums = fs::read_to_string(live.join("SHA256SUMS")).unwrap();
    assert!(!sums.contains("mzd-boot-"));
    assert!(!live.join("mzd-boot-base.cpio").exists());

    // 2. CLI MUST reject retired `--format split-toob`, `--format both`, and `--mzd-boot-initramfs` fail-closed!
    let pack_bin = env!("CARGO_BIN_EXE_mzd-pack");
    for bad_args in [
        vec!["pack", "--format", "split-toob", "--out", "/tmp/unused"],
        vec!["pack", "--format", "both", "--out", "/tmp/unused"],
        vec![
            "pack",
            "--mzd-boot-initramfs",
            "/tmp/ir.cpio.zst",
            "--out",
            "/tmp/unused",
        ],
    ] {
        let res = std::process::Command::new(pack_bin)
            .args(&bad_args)
            .output()
            .unwrap();
        assert!(
            !res.status.success(),
            "expected retired CLI args {bad_args:?} to fail closed"
        );
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(
            stderr.contains("retired"),
            "expected explicit retirement error for {bad_args:?}, got: {stderr}"
        );
    }
}

#[test]
fn two_stage_pack_verifies_mzd1_stage2_overlay_slot_initramfs_and_fails_closed() {
    use mzd_boot_kexec::kexec::verify_os_bundle;
    use mzd_boot_layout::mzd1::build_synthetic_mzd1_image;
    use std::path::Path;

    let tmp = TempDir::new("two-stage-pack");
    let base_tar = make_mock_base_tar(tmp.path(), 1024);

    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("app.arm"), make_arm32_elf(256)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"greenlight\"\nname = \"Greenlight\"\nversion = \"2.0.0\"\nboard = \"mazda-gen1\"\nentrypoint = \"app.arm\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let lock = tmp.path().join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.4.0", "fastboot-emmc-boot1", &lock).unwrap();

    // Valid synthetic MZD1 Stage 1 + gzip Stage 2 overlay + zstd slot-initramfs
    let stage1_bytes = build_synthetic_mzd1_image(0, 4, 0, 1, b"STAGE1_PAYLOAD_OK");
    let s1_path = tmp.path().join("mzd-stage1.bin");
    fs::write(&s1_path, &stage1_bytes).unwrap();

    let mut ov_bytes = vec![0x1f, 0x8b, 0x08, 0x00];
    ov_bytes.extend_from_slice(&[0x42u8; 256]);
    let ov_path = tmp.path().join("stage2-overlay.cpio.gz");
    fs::write(&ov_path, &ov_bytes).unwrap();

    let mut slot_ir_bytes = vec![0x28, 0xb5, 0x2f, 0xfd];
    slot_ir_bytes.extend_from_slice(&[0x24u8; 256]);
    let si_path = tmp.path().join("slot-initramfs.cpio.zst");
    fs::write(&si_path, &slot_ir_bytes).unwrap();

    let out_ok = tmp.path().join("out-two-stage");
    let rep = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock.clone(),
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: out_ok.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: Some(s1_path.clone()),
        stage2_overlay: Some(ov_path.clone()),
        slot_initramfs: Some(si_path.clone()),
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .expect("two-stage pack must succeed");

    assert_eq!(rep.stage1_bin_bytes, Some(stage1_bytes.len()));
    assert_eq!(rep.stage1_version.as_deref(), Some("0.4.0"));
    assert_eq!(rep.stage2_overlay_bytes, Some(ov_bytes.len()));
    assert_eq!(rep.slot_initramfs_bytes, Some(slot_ir_bytes.len()));

    // Verify round-trip via BOTH mzd-pack::verify_live_usb_dir AND mzd-boot-kexec::verify_os_bundle!
    let verified = verify_live_usb_dir(&out_ok).expect("mzd-pack verify");
    assert_eq!(
        verified.stage1_bin.as_deref(),
        Some(Path::new("mzd-stage1.bin"))
    );
    assert_eq!(
        verified.stage2_overlay.as_deref(),
        Some(Path::new("stage2-overlay.cpio.gz"))
    );
    assert_eq!(
        verified.slot_initramfs.as_deref(),
        Some(Path::new("slot-initramfs.cpio.zst"))
    );
    assert_eq!(verified.mzd_boot_version.as_deref(), Some("0.4.0"));

    let kexec_rep = verify_os_bundle(&out_ok).expect("mzd-boot-kexec verify_os_bundle");
    assert_eq!(kexec_rep.stage1_version.as_deref(), Some("0.4.0"));
    assert!(kexec_rep.stage1_bin_sha256.is_some());
    assert!(kexec_rep.stage2_overlay_sha256.is_some());
    assert!(kexec_rep.slot_initramfs_sha256.is_some());

    // SHA256SUMS covers all 3 Two-Stage files
    let sums = fs::read_to_string(out_ok.join("SHA256SUMS")).unwrap();
    assert!(sums.contains("  mzd-stage1.bin\n"), "{sums}");
    assert!(sums.contains("  stage2-overlay.cpio.gz\n"), "{sums}");
    assert!(sums.contains("  slot-initramfs.cpio.zst\n"), "{sums}");

    // Fail-closed 1: unpaired --stage1-bin without --stage2-overlay MUST fail!
    assert!(
        pack_guest(&PackOptions {
            guest_dir: guest_dir.clone(),
            guest_manifest_path: guest_toml.clone(),
            lock_path: lock.clone(),
            binary_override: None,
            base_bundle_override: Some(base_tar.clone()),
            layer_overrides: BTreeMap::new(),
            out_dir: tmp.path().join("out-unpaired"),
            format: OutputFormat::LiveUsb,
            rootfs_dir: None,
            rootfs_tar: None,
            stage1_bin: Some(s1_path.clone()),
            stage2_overlay: None,
            slot_initramfs: None,
            allow_host_binary: false,
            allow_bench_cmdline: false,
        })
        .is_err()
    );

    // Fail-closed 2: tampered MZD1 CRC in stage1_bin MUST fail!
    let mut bad_s1 = stage1_bytes.clone();
    bad_s1[0x88] ^= 0xFF;
    let bad_s1_path = tmp.path().join("bad-stage1.bin");
    fs::write(&bad_s1_path, &bad_s1).unwrap();
    assert!(
        pack_guest(&PackOptions {
            guest_dir: guest_dir.clone(),
            guest_manifest_path: guest_toml.clone(),
            lock_path: lock.clone(),
            binary_override: None,
            base_bundle_override: Some(base_tar.clone()),
            layer_overrides: BTreeMap::new(),
            out_dir: tmp.path().join("out-bad-s1"),
            format: OutputFormat::LiveUsb,
            rootfs_dir: None,
            rootfs_tar: None,
            stage1_bin: Some(bad_s1_path),
            stage2_overlay: Some(ov_path),
            slot_initramfs: None,
            allow_host_binary: false,
            allow_bench_cmdline: false,
        })
        .is_err()
    );

    // Fail-closed 3: bad magic in stage2_overlay MUST fail!
    let bad_ov_path = tmp.path().join("bad-overlay.bin");
    fs::write(&bad_ov_path, b"NOT_GZIP_OR_CPIO_ARCHIVE").unwrap();
    assert!(
        pack_guest(&PackOptions {
            guest_dir: guest_dir.clone(),
            guest_manifest_path: guest_toml.clone(),
            lock_path: lock.clone(),
            binary_override: None,
            base_bundle_override: Some(base_tar.clone()),
            layer_overrides: BTreeMap::new(),
            out_dir: tmp.path().join("out-bad-ov"),
            format: OutputFormat::LiveUsb,
            rootfs_dir: None,
            rootfs_tar: None,
            stage1_bin: Some(s1_path.clone()),
            stage2_overlay: Some(bad_ov_path),
            slot_initramfs: None,
            allow_host_binary: false,
            allow_bench_cmdline: false,
        })
        .is_err()
    );

    // Valid LZ4-legacy (`02 21 4c 18`) slot_initramfs packs to `slot-initramfs.cpio.lz4`
    // and verifies end-to-end through both `verify_usb_stick` and `mzd_boot_kexec::verify_os_bundle`.
    let lz4_slot_ir_path = tmp.path().join("slot-initramfs.cpio.lz4");
    let mut lz4_bytes = vec![0x02, 0x21, 0x4c, 0x18];
    lz4_bytes.extend_from_slice(&[0u8; 32]);
    fs::write(&lz4_slot_ir_path, &lz4_bytes).unwrap();
    let lz4_out = tmp.path().join("out-lz4-slot-ir");
    let lz4_rep = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock.clone(),
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: lz4_out.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: Some(s1_path.clone()),
        stage2_overlay: Some(tmp.path().join("stage2-overlay.cpio.gz")),
        slot_initramfs: Some(lz4_slot_ir_path),
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .expect("lz4-legacy slot_initramfs must pack cleanly");
    assert_eq!(lz4_rep.slot_initramfs_bytes, Some(lz4_bytes.len()));
    let lz4_verified =
        verify_live_usb_dir(&lz4_out).expect("mzd-pack verify on lz4 slot_initramfs");
    assert_eq!(
        lz4_verified.slot_initramfs.as_deref(),
        Some(Path::new("slot-initramfs.cpio.lz4"))
    );
    let lz4_kexec =
        verify_os_bundle(&lz4_out).expect("mzd-boot-kexec verify_os_bundle on lz4 slot_initramfs");
    assert!(lz4_kexec.slot_initramfs_sha256.is_some());
    let lz4_sums = fs::read_to_string(lz4_out.join("SHA256SUMS")).unwrap();
    assert!(
        lz4_sums.contains("  slot-initramfs.cpio.lz4\n"),
        "{lz4_sums}"
    );

    // Fail-closed 4a: Standard LZ4 frame (`04 22 4d 18`) MUST fail closed (Linux CONFIG_RD_LZ4 requires legacy `02 21 4c 18`)!
    let lz4_std_path = tmp.path().join("slot-initramfs-std.cpio.lz4");
    let mut lz4_std_bytes = vec![0x04, 0x22, 0x4d, 0x18];
    lz4_std_bytes.extend_from_slice(&[0u8; 32]);
    fs::write(&lz4_std_path, &lz4_std_bytes).unwrap();
    pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock.clone(),
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out-bad-lz4-std"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: Some(s1_path.clone()),
        stage2_overlay: Some(tmp.path().join("stage2-overlay.cpio.gz")),
        slot_initramfs: Some(lz4_std_path),
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .expect_err("standard LZ4 frame magic must fail closed");

    // Fail-closed 4 (P1-3): `.cpio.xz` slot_initramfs MUST fail closed (Stage 1 only supports lz4-legacy/zstd/gzip/newc)!
    let xz_slot_ir_path = tmp.path().join("slot-initramfs.cpio.xz");
    let mut xz_bytes = vec![0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00];
    xz_bytes.extend_from_slice(&[0u8; 32]);
    fs::write(&xz_slot_ir_path, &xz_bytes).unwrap();
    let xz_err = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path: lock,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out-bad-xz-slot-ir"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: Some(s1_path),
        stage2_overlay: Some(tmp.path().join("stage2-overlay.cpio.gz")),
        slot_initramfs: Some(xz_slot_ir_path),
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .expect_err("xz-compressed slot_initramfs must fail closed");
    assert!(xz_err.to_string().contains("xz is unsupported"), "{xz_err}");
}

#[test]
fn pack_emits_optional_install_tips_in_sha256sums_and_validates_strictly() {
    let tmp = TempDir::new("install-tips");
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    let guest_bin = guest_dir.join("hello-guest");
    fs::write(&guest_bin, make_arm32_elf(256)).unwrap();

    // Multi-line TOML array with all 4 Greenlight tips + trailing comma
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        r#"
[guest]
id = "hello"
name = "HelloOS"
version = "2.0.0"
board = "mazda-gen1"
entrypoint = "hello-guest"
install_tips = [
  "Dual-boot anytime: hold Back at boot, or switch in Settings.",
  "Restore to stock removes everything like it was never there.",
  "Touchscreen unlocked, right alongside the Commander knob.",
  "Wireless CarPlay on stock hardware. No dongles or hub swap.",
]

[runtime]
protocol_version = 1
"#,
    )
    .unwrap();

    let base_tar = make_mock_base_tar(tmp.path(), 1024);
    let lock = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.4.0", "fastboot-emmc-boot1", &lock).unwrap();

    let out_dir = tmp.path().join("out-tips");
    let rep = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock.clone(),
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: out_dir.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .expect("pack_guest with multi-line install_tips");

    let live_dir = rep.live_usb_dir.expect("live_usb_dir");
    let tips_path = live_dir.join(mzd_pack::INSTALL_TIPS_REL_PATH);
    let tips_txt = fs::read_to_string(&tips_path).expect("boot/install-tips.txt emitted");
    assert_eq!(tips_txt.lines().count(), 4);
    assert!(
        fs::read_to_string(live_dir.join("SHA256SUMS"))
            .unwrap()
            .contains("boot/install-tips.txt"),
        "SHA256SUMS must record boot/install-tips.txt"
    );
    verify_live_usb_dir(&live_dir).expect("verify_live_usb_dir accepts boot/install-tips.txt");

    // Tampering boot/install-tips.txt MUST fail verify_live_usb_dir closed!
    fs::write(&tips_path, "Tampered tip\n").unwrap();
    let tamper_err = verify_live_usb_dir(&live_dir).expect_err("tampered tips must fail closed");
    assert!(
        tamper_err.to_string().contains("SHA-256 mismatch"),
        "{tamper_err}"
    );

    // Fail-loud validation on > 72-byte tip, non-ASCII tip, and > 8 tips
    let bad_len_toml = r#"
[guest]
id = "hello"
name = "HelloOS"
entrypoint = "/usr/bin/hello-guest"
install_tips = ["01234567890123456789012345678901234567890123456789012345678901234567890123"]
[runtime]
protocol_version = 1
"#;
    assert!(mzd_pack::manifest::parse_guest_manifest(bad_len_toml).is_err());

    let bad_ascii_toml = r#"
[guest]
id = "hello"
name = "HelloOS"
entrypoint = "/usr/bin/hello-guest"
install_tips = ["Non-ASCII café tip"]
[runtime]
protocol_version = 1
"#;
    assert!(mzd_pack::manifest::parse_guest_manifest(bad_ascii_toml).is_err());

    let bad_count_toml = r#"
[guest]
id = "hello"
name = "HelloOS"
entrypoint = "/usr/bin/hello-guest"
install_tips = ["1", "2", "3", "4", "5", "6", "7", "8", "9"]
[runtime]
protocol_version = 1
"#;
    assert!(mzd_pack::manifest::parse_guest_manifest(bad_count_toml).is_err());
}

#[test]
fn crate_base_minor_drift_warns_for_040_protocol_against_pre_040_base_and_missing_layer_hint() {
    use mzd_pack::compat::{
        BaseManifestMeta, CargoSdkDeps, CompatCheckInput, SemVer, check_compatibility,
    };

    // mzd-protocol 0.4.0 against mzd-kit-base 0.2.0 or 0.3.1 -> CRATE_BASE_MINOR_DRIFT!
    for base_ver in ["0.2.0", "0.3.1"] {
        let warns = check_compatibility(&CompatCheckInput {
            tool_version: SemVer::new(0, 4, 0),
            guest: None,
            lock: None,
            base_meta: Some(&BaseManifestMeta {
                kit_version: Some(base_ver.to_string()),
                ..BaseManifestMeta::default()
            }),
            cargo_deps: Some(&CargoSdkDeps {
                source_path: Some(PathBuf::from("Cargo.lock")),
                mzd_protocol: vec!["0.4.0".to_string()],
                mzd_dmabuf_egl: vec!["0.4.0".to_string()],
                mzd_display: vec!["0.4.0".to_string()],
            }),
        });
        assert!(
            warns.iter().any(|w| w.code == "CRATE_BASE_MINOR_DRIFT"),
            "expected CRATE_BASE_MINOR_DRIFT for base {base_ver}, got: {warns:?}"
        );
    }

    // mzd-protocol 0.4.0 against mzd-kit-base 0.4.0 -> 0 warnings!
    let ok_040 = check_compatibility(&CompatCheckInput {
        tool_version: SemVer::new(0, 4, 0),
        guest: None,
        lock: None,
        base_meta: Some(&BaseManifestMeta {
            kit_version: Some("0.4.0".to_string()),
            ..BaseManifestMeta::default()
        }),
        cargo_deps: Some(&CargoSdkDeps {
            source_path: Some(PathBuf::from("Cargo.lock")),
            mzd_protocol: vec!["0.4.0".to_string()],
            mzd_dmabuf_egl: vec!["0.4.0".to_string()],
            mzd_display: vec!["0.4.0".to_string()],
        }),
    });
    assert!(
        ok_040.is_empty(),
        "expected 0 warnings for 0.4.0+0.4.0: {ok_040:?}"
    );

    // Missing pinned layer archive produces actionable `--layer <id>=<PATH>` error.
    let tmp = TempDir::new("missing-layer-hint");
    let base_tar = make_mock_base_tar(tmp.path(), 4096);
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("carplay-os"), make_arm32_elf(1024)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"carplay-os\"\nname = \"CarPlay OS\"\nentrypoint = \"/usr/bin/carplay-os\"\n\n[runtime]\nprotocol_version = 1\n\n[[layers]]\nid = \"cprxd\"\n",
    )
    .unwrap();
    let lock_path = guest_dir.join("mzd-kit.lock");
    let fake_layer = tmp.path().join("cprxd-0.4.0.tar");
    fs::write(&fake_layer, b"not-used-after-removal").unwrap();
    write_lock_for_bundle_and_layers(
        &base_tar,
        "0.4.0",
        "fastboot-emmc-boot1",
        &[("cprxd".to_string(), fake_layer.clone())],
        &lock_path,
    )
    .unwrap();
    fs::remove_file(&fake_layer).unwrap();

    let err = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml,
        lock_path,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
    })
    .expect_err("missing layer archive must fail");
    let msg = err.to_string();
    assert!(msg.contains("--layer cprxd=<PATH>"), "got: {msg}");
    assert!(msg.contains("beside `mzd-kit.lock`"), "got: {msg}");
}
