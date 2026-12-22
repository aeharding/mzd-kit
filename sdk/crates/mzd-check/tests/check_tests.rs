// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit & synthetic ELF / GLSL / live-SHM tests for `mzd-check`.

use mzd_check::{
    ElfCheckOptions, GlibcVersion, check_elf_bytes, check_elf_bytes_with_options, check_glsl_shader,
};
use mzd_protocol::{MzdFlags, MzdStateShm, StateShmReader, StateShmWriter};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn temp_path(tag: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("mzd-check-test-{tag}-{}-{id}", std::process::id()))
}

/// Build a synthetic 32-bit little-endian ARM ELF with custom `.ARM.attributes`, `.gnu.version_r`,
/// `.dynamic` (`DT_NEEDED`), `.dynsym`, `.dynstr`, and `.rodata`.
#[allow(clippy::too_many_arguments)]
fn build_synthetic_arm_elf(
    e_flags: u32,
    cpu_name: &str,
    fp_arch: u8,
    vfp_args: u8,
    needed: &[&str],
    glibc_vers: &[&str],
    undef_syms: &[&str],
    rodata: &[u8],
) -> Vec<u8> {
    let mut out = vec![0u8; 52];
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 1; // ELFCLASS32
    out[5] = 1; // ELFDATA2LSB
    out[6] = 1; // EV_CURRENT
    out[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    out[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
    out[20..24].copy_from_slice(&1u32.to_le_bytes());
    out[36..40].copy_from_slice(&e_flags.to_le_bytes());
    out[40..42].copy_from_slice(&52u16.to_le_bytes());
    out[46..48].copy_from_slice(&40u16.to_le_bytes());

    // Build .dynstr (section 1)
    let mut dynstr = vec![0u8];
    let mut add_str = |s: &str| -> u32 {
        let off = dynstr.len() as u32;
        dynstr.extend_from_slice(s.as_bytes());
        dynstr.push(0);
        off
    };

    // Build .dynamic (section 2)
    let mut dynamic = Vec::new();
    for lib in needed {
        let off = add_str(lib);
        dynamic.extend_from_slice(&1u32.to_le_bytes()); // DT_NEEDED
        dynamic.extend_from_slice(&off.to_le_bytes());
    }
    dynamic.extend_from_slice(&[0u8; 8]); // DT_NULL

    // Build .gnu.version_r (section 3)
    let mut verneed = Vec::new();
    if !glibc_vers.is_empty() {
        let libc_off = add_str("libc.so.6");
        // Elf32_Verneed (16 bytes)
        verneed.extend_from_slice(&1u16.to_le_bytes()); // vn_version
        verneed.extend_from_slice(&(glibc_vers.len() as u16).to_le_bytes()); // vn_cnt
        verneed.extend_from_slice(&libc_off.to_le_bytes()); // vn_file
        verneed.extend_from_slice(&16u32.to_le_bytes()); // vn_aux
        verneed.extend_from_slice(&0u32.to_le_bytes()); // vn_next
        for (idx, gv) in glibc_vers.iter().enumerate() {
            let name_off = add_str(gv);
            let next = if idx + 1 < glibc_vers.len() { 16u32 } else { 0 };
            verneed.extend_from_slice(&0u32.to_le_bytes()); // vna_hash
            verneed.extend_from_slice(&0u16.to_le_bytes()); // vna_flags
            verneed.extend_from_slice(&((idx + 2) as u16).to_le_bytes()); // vna_other
            verneed.extend_from_slice(&name_off.to_le_bytes()); // vna_name
            verneed.extend_from_slice(&next.to_le_bytes()); // vna_next
        }
    }

    // Build .dynsym (section 4)
    let mut dynsym = vec![0u8; 16]; // STN_UNDEF
    for sym in undef_syms {
        let off = add_str(sym);
        let mut ent = [0u8; 16];
        ent[0..4].copy_from_slice(&off.to_le_bytes());
        ent[14..16].copy_from_slice(&0u16.to_le_bytes()); // SHN_UNDEF
        dynsym.extend_from_slice(&ent);
    }

    // Build .ARM.attributes (section 5)
    let mut file_attrs = Vec::new();
    file_attrs.push(5); // Tag_CPU_name
    file_attrs.extend_from_slice(cpu_name.as_bytes());
    file_attrs.push(0);
    file_attrs.extend_from_slice(&[6, 10]); // Tag_CPU_arch = ARMv7 (10)
    file_attrs.extend_from_slice(&[10, fp_arch]); // Tag_FP_arch
    file_attrs.extend_from_slice(&[28, vfp_args]); // Tag_ABI_VFP_args
    let sub_len = (5 + file_attrs.len()) as u32;
    let mut aeabi_body = Vec::new();
    aeabi_body.extend_from_slice(b"aeabi\0");
    aeabi_body.push(1); // Tag_File
    aeabi_body.extend_from_slice(&sub_len.to_le_bytes());
    aeabi_body.extend_from_slice(&file_attrs);
    let sec_len = (4 + aeabi_body.len()) as u32;
    let mut arm_attrs = vec![b'A'];
    arm_attrs.extend_from_slice(&sec_len.to_le_bytes());
    arm_attrs.extend_from_slice(&aeabi_body);

    let blobs: &[(u32, &[u8], u32, u32)] = &[
        (0, &[], 0, 0),                  // 0: SHT_NULL
        (3, &dynstr, 0, 0),              // 1: SHT_STRTAB (.dynstr)
        (6, &dynamic, 1, 8),             // 2: SHT_DYNAMIC
        (0x6FFF_FFFE, &verneed, 1, 0),   // 3: SHT_GNU_VERNEED
        (11, &dynsym, 1, 16),            // 4: SHT_DYNSYM
        (0x7000_0003, &arm_attrs, 0, 0), // 5: SHT_ARM_ATTRIBUTES
        (1, rodata, 0, 0),               // 6: SHT_PROGBITS (.rodata)
    ];

    let mut offsets = Vec::new();
    for &(_ty, data, _link, _entsz) in blobs {
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        offsets.push(out.len() as u32);
        out.extend_from_slice(data);
    }
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    let shoff = out.len() as u32;
    out[32..36].copy_from_slice(&shoff.to_le_bytes());
    out[48..50].copy_from_slice(&(blobs.len() as u16).to_le_bytes());

    for (idx, &(ty, data, link, entsz)) in blobs.iter().enumerate() {
        let mut sh = [0u8; 40];
        sh[4..8].copy_from_slice(&ty.to_le_bytes());
        sh[16..20].copy_from_slice(&offsets[idx].to_le_bytes());
        sh[20..24].copy_from_slice(&(data.len() as u32).to_le_bytes());
        sh[24..28].copy_from_slice(&link.to_le_bytes());
        sh[36..40].copy_from_slice(&entsz.to_le_bytes());
        out.extend_from_slice(&sh);
    }
    out
}

#[test]
fn elf_checker_passes_clean_armv7_hf_and_catches_every_abi_violation() {
    let clean = build_synthetic_arm_elf(
        0x0500_0400,
        "7-A",
        4, // VFPv3-D16
        1, // VFP registers
        &["libc.so.6", "libGLESv2.so.2"],
        &["GLIBC_2.4", "GLIBC_2.34"],
        &["printf", "mmap"],
        b"clean-guest-binary\0",
    );
    let rep = check_elf_bytes(&clean, GlibcVersion(2, 34, 0));
    assert!(rep.is_ok(), "unexpected violations: {:?}", rep.violations);
    assert_eq!(rep.cpu_name.as_deref(), Some("7-A"));
    assert_eq!(rep.max_glibc_found, Some(GlibcVersion(2, 34, 0)));

    // 1. GLIBC > 2.34 rejected
    let too_new = build_synthetic_arm_elf(
        0x0500_0400,
        "7-A",
        4,
        1,
        &["libc.so.6"],
        &["GLIBC_2.38"],
        &[],
        b"",
    );
    let rep_new = check_elf_bytes(&too_new, GlibcVersion(2, 34, 0));
    assert!(!rep_new.is_ok());
    assert!(rep_new.violations.iter().any(|v| v.contains("GLIBC_2.38")));

    // 2. libatomic & __atomic_load_8 rejected
    let atomic_bad = build_synthetic_arm_elf(
        0x0500_0400,
        "7-A",
        4,
        1,
        &["libatomic.so.1"],
        &["GLIBC_2.28"],
        &["__atomic_load_8"],
        b"",
    );
    let rep_atom = check_elf_bytes(&atomic_bad, GlibcVersion(2, 34, 0));
    assert!(rep_atom.violations.iter().any(|v| v.contains("libatomic")));
    assert!(
        rep_atom
            .violations
            .iter()
            .any(|v| v.contains("__atomic_load_8"))
    );

    // 3. Banned raw hardware device paths rejected
    let mut bad_rodata = Vec::new();
    bad_rodata.extend_from_slice(b"/dev/");
    bad_rodata.extend_from_slice(b"spidev0.0\0");
    let hw_bad = build_synthetic_arm_elf(
        0x0500_0400,
        "7-A",
        4,
        1,
        &["libc.so.6"],
        &["GLIBC_2.28"],
        &[],
        &bad_rodata,
    );
    let rep_hw = check_elf_bytes(&hw_bad, GlibcVersion(2, 34, 0));
    assert!(rep_hw.violations.iter().any(|v| v.contains("raw SPI")));

    // 4. X11 DT_NEEDED rejected on both Layer-2 and Layer-1 ELFs
    let x11_bad = build_synthetic_arm_elf(
        0x0500_0400,
        "7-A",
        4,
        1,
        &["libc.so.6", "libX11.so.6", "libxcb.so.1"],
        &["GLIBC_2.28"],
        &[],
        b"",
    );
    let rep_x11 = check_elf_bytes(&x11_bad, GlibcVersion(2, 34, 0));
    assert!(rep_x11.violations.iter().any(|v| v.contains("libX11.so.6")));
    assert!(rep_x11.violations.iter().any(|v| v.contains("libxcb.so.1")));

    // 5. Layer-1 daemon mode allows VIP spidev1.0 while still rejecting SPI-NOR spidev0.0, MTD & X11
    let mut vip_rodata = Vec::new();
    vip_rodata.extend_from_slice(b"/dev/");
    vip_rodata.extend_from_slice(b"spidev1.0\0");
    let l1_ok = build_synthetic_arm_elf(
        0x0500_0400,
        "7-A",
        4,
        1,
        &["libc.so.6"],
        &["GLIBC_2.31"],
        &[],
        &vip_rodata,
    );
    assert!(
        !check_elf_bytes(&l1_ok, GlibcVersion(2, 34, 0)).is_ok(),
        "Layer-2 guest check must reject /dev/spidev1.0"
    );
    assert!(
        check_elf_bytes_with_options(
            &l1_ok,
            ElfCheckOptions {
                max_glibc: GlibcVersion(2, 34, 0),
                layer1_daemon: true,
            }
        )
        .is_ok(),
        "Layer-1 check must allow VIP spidev1.0"
    );
    let rep_l1_bad = check_elf_bytes_with_options(
        &hw_bad,
        ElfCheckOptions {
            max_glibc: GlibcVersion(2, 34, 0),
            layer1_daemon: true,
        },
    );
    assert!(
        rep_l1_bad.violations.iter().any(|v| v.contains("spidev0")),
        "Layer-1 check must still reject SPI-NOR spidev0.0: {:?}",
        rep_l1_bad.violations
    );
}

#[test]
fn glsl_checker_enforces_es100_and_gc2000_limits() {
    let good_frag = r#"
        #version 100
        precision mediump float;
        varying vec2 v_uv;
        uniform sampler2D u_tex;
        uniform vec4 u_tint;
        void main() {
            float a = smoothstep(0.1, 0.9, v_uv.x);
            gl_FragColor = texture2D(u_tex, v_uv) * u_tint * a;
        }
    "#;
    let ok = check_glsl_shader("good.frag", good_frag);
    assert!(ok.is_ok(), "violations: {:?}", ok.violations);
    assert_eq!(ok.shaders_checked, 1);

    let bad_frag = r#"
        #version 300 es
        varying vec2 v1;
        varying vec2 v2;
        varying vec2 v3;
        varying vec2 v4;
        varying vec2 v5;
        varying vec2 v6;
        varying vec2 v7;
        varying vec2 v8;
        varying vec2 v9;
        uniform samplerExternalOES u_cam;
        void main() {
            float x = pow(v1.x, 2.2) + fwidth(v1.y) + smoothstep(0.8, 0.2, v1.x);
            gl_FragColor = vec4(x);
        }
    "#;
    let bad = check_glsl_shader("bad.frag", bad_frag);
    assert!(!bad.is_ok());
    assert!(bad.violations.iter().any(|v| v.contains("#version 300 es")));
    assert!(bad.violations.iter().any(|v| v.contains("precision")));
    assert!(
        bad.violations
            .iter()
            .any(|v| v.contains("GL_OES_EGL_image_external"))
    );
    assert!(bad.violations.iter().any(|v| v.contains("pow()")));
    assert!(bad.violations.iter().any(|v| v.contains("fwidth()")));
    assert!(
        bad.violations
            .iter()
            .any(|v| v.contains("inverted smoothstep"))
    );
    assert!(bad.violations.iter().any(|v| v.contains("varyings exceed")));

    // Real GLSL ES 3.00 fragment shader (no gl_FragColor / no gl_Position!) MUST NOT silently pass!
    let es300_frag = r#"
        #version 300 es
        precision mediump float;
        in vec2 v_uv;
        uniform sampler2D u_tex;
        layout(location = 0) out vec4 fragColor;
        void main() {
            fragColor = texture(u_tex, v_uv);
        }
    "#;
    let rep_300 = check_glsl_shader("es300.frag", es300_frag);
    assert_eq!(rep_300.shaders_checked, 1);
    assert!(!rep_300.is_ok());
    assert!(
        rep_300
            .violations
            .iter()
            .any(|v| v.contains("#version 300 es")),
        "missing #version 300 es violation: {:?}",
        rep_300.violations
    );
    assert!(
        rep_300.violations.iter().any(|v| v.contains("layout(")),
        "missing layout() violation: {:?}",
        rep_300.violations
    );
    assert!(
        rep_300.violations.iter().any(|v| v.contains("texture()")),
        "missing texture() violation: {:?}",
        rep_300.violations
    );
}

#[test]
fn state_shm_seqlock_roundtrip_is_consistent_and_fast() {
    let p = temp_path("shm");
    let mut initial = MzdStateShm::default();
    initial.flags |= MzdFlags::REVERSE_ACTIVE;
    initial.volume = 33;
    let mut writer = StateShmWriter::create(&p, &initial).unwrap();
    let reader = StateShmReader::open(&p).unwrap();

    let s1 = reader.read();
    assert!(s1.is_valid_header());
    assert_eq!(s1.volume, 33);
    assert_ne!(s1.flags & MzdFlags::REVERSE_ACTIVE, 0);

    initial.volume = 42;
    initial.flags &= !MzdFlags::REVERSE_ACTIVE;
    writer.publish(&initial);
    let s2 = reader.read();
    assert_eq!(s2.volume, 42);
    assert_eq!(s2.flags & MzdFlags::REVERSE_ACTIVE, 0);
    assert!(s2.seq > s1.seq && (s2.seq & 1) == 0);

    let _ = fs::remove_file(&p);
}

#[test]
fn cli_package_binary_resolution_and_compat_warnings() {
    use std::process::Command;

    let bin = env!("CARGO_BIN_EXE_mzd-check");
    let dir = temp_path("pkg-cli");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let clean_elf = build_synthetic_arm_elf(
        0x0500_0400,
        "7-A",
        4,
        1,
        &["libc.so.6"],
        &["GLIBC_2.4", "GLIBC_2.31"],
        &["printf"],
        b"clean-guest\0",
    );

    // 1. Missing binary without [guest] binary or --binary -> actionable error with Tried + fix hints
    let bare_manifest = dir.join("mzd-guest.toml");
    fs::write(
        &bare_manifest,
        "[guest]\nid = \"amber-os\"\nname = \"Amber OS\"\nentrypoint = \"/usr/bin/amber-os\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let out_missing = Command::new(bin)
        .args(["package", bare_manifest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out_missing.status.success());
    let stderr_missing = String::from_utf8_lossy(&out_missing.stderr);
    assert!(
        stderr_missing.contains("MZD_CHECK_PKG_FAIL:"),
        "got: {stderr_missing}"
    );
    assert!(stderr_missing.contains("Tried:"), "got: {stderr_missing}");
    assert!(
        stderr_missing.contains(&dir.join("amber-os").display().to_string()),
        "got: {stderr_missing}"
    );
    assert!(
        stderr_missing.contains("--binary "),
        "got: {stderr_missing}"
    );
    assert!(
        stderr_missing.contains("binary = \""),
        "got: {stderr_missing}"
    );

    // 2. [guest] binary = "target/armv7-unknown-linux-gnueabihf/release/amber-os" + compatible 0.2.0 base & 0.3.0 crate -> PASS, 0 warnings!
    let rel_bin = "target/armv7-unknown-linux-gnueabihf/release/amber-os";
    fs::create_dir_all(dir.join("target/armv7-unknown-linux-gnueabihf/release")).unwrap();
    fs::write(dir.join(rel_bin), &clean_elf).unwrap();
    fs::write(
        &bare_manifest,
        format!(
            "[guest]\nid = \"amber-os\"\nname = \"Amber OS\"\nentrypoint = \"/usr/bin/amber-os\"\nbinary = \"{rel_bin}\"\n\n[runtime]\nprotocol_version = 1\n"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"amber-os\"\nversion = \"0.1.0\"\n[dependencies]\nmzd-protocol = \"0.3\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"mzd-protocol\"\nversion = \"0.3.0\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("mzd-kit.lock"),
        "schema = 1\nkit_version = \"0.2.0\"\nprofile = \"fastboot-emmc-boot1\"\nbase_bundle = \"mzd-kit-base-0.2.0.tar.zst\"\nbase_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n",
    )
    .unwrap();

    let out_manifest = Command::new(bin)
        .args(["manifest", bare_manifest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out_manifest.status.success());
    let stdout_manifest = String::from_utf8_lossy(&out_manifest.stdout);
    assert!(
        stdout_manifest.contains(&format!("binary={rel_bin}")),
        "got: {stdout_manifest}"
    );

    let out_ok = Command::new(bin)
        .args(["package", bare_manifest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    let stdout_ok = String::from_utf8_lossy(&out_ok.stdout);
    let stderr_ok = String::from_utf8_lossy(&out_ok.stderr);
    assert!(stdout_ok.contains("MZD_CHECK_PKG_OK:"), "got: {stdout_ok}");
    assert!(
        !stderr_ok.contains("MZD_COMPAT_WARN"),
        "unexpected warning: {stderr_ok}"
    );

    // 3. CLI --binary override works even to an external path + --lock with pre-v1 kit_version warns
    let alt_bin = dir.join("alt-amber-os");
    fs::write(&alt_bin, &clean_elf).unwrap();
    let old_lock = dir.join("old.lock");
    fs::write(
        &old_lock,
        "schema = 1\nkit_version = \"0.1.0\"\nprofile = \"sd-only\"\nbase_bundle = \"mzd-kit-base-0.1.0.tar.zst\"\nbase_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n",
    )
    .unwrap();
    let out_override = Command::new(bin)
        .args([
            "package",
            bare_manifest.to_str().unwrap(),
            "--binary",
            alt_bin.to_str().unwrap(),
            "--lock",
            old_lock.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out_override.status.success());
    let stdout_ov = String::from_utf8_lossy(&out_override.stdout);
    let stderr_ov = String::from_utf8_lossy(&out_override.stderr);
    assert!(stdout_ov.contains("alt-amber-os"), "got: {stdout_ov}");
    assert!(
        stderr_ov.contains("MZD_COMPAT_WARN: [BASE_PRE_PROTOCOL_V1]"),
        "expected BASE_PRE_PROTOCOL_V1 warning, got: {stderr_ov}"
    );

    // 4. `mzd-check package --lock` fails closed when a required `[[layers]]` is not pinned in mzd-kit.lock,
    //    and passes once the layer is pinned (or marked `optional = true`).
    let layer_manifest = dir.join("mzd-guest-layers.toml");
    fs::write(
        &layer_manifest,
        format!(
            "[guest]\nid = \"amber-os\"\nname = \"Amber OS\"\nentrypoint = \"/usr/bin/amber-os\"\nbinary = \"{rel_bin}\"\n\n[runtime]\nprotocol_version = 1\n\n[[layers]]\nid = \"cprxd\"\n\n[[layers]]\nid = \"opt-layer\"\noptional = true\n"
        ),
    )
    .unwrap();
    let unpinned_lock = dir.join("unpinned.lock");
    fs::write(
        &unpinned_lock,
        "schema = 1\nkit_version = \"0.4.0\"\nprofile = \"fastboot-emmc-boot1\"\nbase_bundle = \"mzd-kit-base-0.4.0.tar.zst\"\nbase_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n",
    )
    .unwrap();
    let out_missing_layer = Command::new(bin)
        .args([
            "package",
            layer_manifest.to_str().unwrap(),
            "--lock",
            unpinned_lock.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out_missing_layer.status.success());
    let stderr_ml = String::from_utf8_lossy(&out_missing_layer.stderr);
    assert!(
        stderr_ml.contains("MZD_CHECK_PKG_FAIL: required [[layers]] `cprxd`"),
        "got: {stderr_ml}"
    );
    assert!(
        stderr_ml.contains("--layer cprxd=<PATH>"),
        "got: {stderr_ml}"
    );
    assert!(
        !stderr_ml.contains("opt-layer"),
        "optional layer must not fail check: {stderr_ml}"
    );

    let pinned_lock = dir.join("pinned.lock");
    fs::write(
        &pinned_lock,
        "schema = 1\nkit_version = \"0.4.0\"\nprofile = \"fastboot-emmc-boot1\"\nbase_bundle = \"mzd-kit-base-0.4.0.tar.zst\"\nbase_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n\n[[layers]]\nid = \"cprxd\"\nbundle = \"cprxd-0.4.0.tar.zst\"\nsha256 = \"1111111111111111111111111111111111111111111111111111111111111111\"\n",
    )
    .unwrap();
    let out_pinned = Command::new(bin)
        .args([
            "package",
            layer_manifest.to_str().unwrap(),
            "--lock",
            pinned_lock.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out_pinned.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_pinned.stderr)
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_subcommand_help_flags_exit_zero_with_usage() {
    use std::process::Command;

    let bin = env!("CARGO_BIN_EXE_mzd-check");
    for (subcmd, expected_needle) in [
        ("elf", "--max-glibc"),
        ("glsl", "GLSL ES 1.00"),
        ("manifest", "mzd-guest.toml"),
        ("package", "BINARY RESOLUTION PRECEDENCE"),
        ("live", "--test-sim-interlocks"),
    ] {
        for flag in ["--help", "-h"] {
            let out = Command::new(bin).args([subcmd, flag]).output().unwrap();
            assert!(
                out.status.success(),
                "`mzd-check {subcmd} {flag}` failed: stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains(expected_needle),
                "`mzd-check {subcmd} {flag}` missing `{expected_needle}`: {stdout}"
            );
        }

        let out_help = Command::new(bin).args(["help", subcmd]).output().unwrap();
        assert!(
            out_help.status.success(),
            "`mzd-check help {subcmd}` failed: stderr={}",
            String::from_utf8_lossy(&out_help.stderr)
        );
        let stdout_help = String::from_utf8_lossy(&out_help.stdout);
        assert!(
            stdout_help.contains(expected_needle),
            "`mzd-check help {subcmd}` missing `{expected_needle}`: {stdout_help}"
        );
    }

    let out_bad = Command::new(bin).args(["help", "bogus"]).output().unwrap();
    assert!(!out_bad.status.success());
}
