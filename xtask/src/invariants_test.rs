// SPDX-License-Identifier: GPL-3.0-or-later
//! Real hardware Zero-Brick, host C/C++ unit test, docs-site, and zero-host-script invariants
//! executed automatically by standard `cargo test --workspace`.

use crate::bsp::sysroot::USB_WIFI_FW;
use crate::repo_root;
use mzd_check::check_static_arm32_elf_file;
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use walkdir::WalkDir;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct ScratchDir(PathBuf);
impl ScratchDir {
    fn new(tag: &str) -> Self {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("mzd-xtask-inv-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn find_host_cc() -> Option<&'static str> {
    ["cc", "gcc", "clang"]
        .into_iter()
        .find(|&cand| Command::new(cand).arg("--version").output().is_ok())
}

fn host_cc_supports_sanitizers(cc: &str, tmp: &Path) -> bool {
    let src = tmp.join("san_probe.c");
    let bin = tmp.join("san_probe");
    if fs::write(&src, "int main(void) { return 0; }\n").is_err() {
        return false;
    }
    let ok = Command::new(cc)
        .args([
            "-std=c11",
            "-O2",
            "-fsanitize=address,undefined",
            "-fno-omit-frame-pointer",
        ])
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
        && Command::new(&bin)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    let _ = fs::remove_file(&src);
    let _ = fs::remove_file(&bin);
    ok
}

#[test]
fn dts_and_kconfig_enforce_zero_brick_hardware_locks() {
    let root = repo_root();
    let sd_dts = fs::read_to_string(root.join("bsp/mazda-gen1/imx6q-mazda-cmu.dts")).unwrap();
    let fb_dts =
        fs::read_to_string(root.join("bsp/mazda-gen1/imx6q-mazda-cmu-fastboot.dts")).unwrap();
    let kfrag = fs::read_to_string(root.join("bsp/mazda-gen1/kernel.fragment")).unwrap();

    // Production DTS files must never enable bench/telnet flags or write-enable SPI-NOR / OCOTP.
    for (name, dts) in [("sd-only", &sd_dts), ("fastboot", &fb_dts)] {
        for bad in [
            "greenlight.bench=1",
            "greenlight.telnet=1",
            "mzd.bench=1",
            "mzd.telnet=1",
        ] {
            assert!(
                !dts.contains(bad),
                "{name} DTS must not contain bench/telnet token `{bad}`"
            );
        }
    }
    assert!(
        sd_dts.contains("&ecspi1") && sd_dts.contains("&gpmi") && sd_dts.contains("&ocotp"),
        "sd-only DTS must explicitly disable ecspi1, gpmi, and ocotp"
    );
    assert!(
        fb_dts.contains("mazda,boot1-only-rw") && fb_dts.contains("no-1-8-v"),
        "fastboot DTS must enforce mazda,boot1-only-rw and no-1-8-v on usdhc3"
    );
    for must_disable in ["CONFIG_MTD is not set", "CONFIG_NVMEM_IMX_OCOTP is not set"] {
        assert!(
            kfrag.contains(must_disable),
            "kernel.fragment missing Zero-Brick lock `{must_disable}`"
        );
    }
    let patch_count = fs::read_dir(root.join("bsp/mazda-gen1/patches"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("patch"))
        .count();
    assert!(
        patch_count >= 25,
        "expected >= 25 kernel patches, found {patch_count}"
    );
    let patches_dir = root.join("bsp/mazda-gen1/patches");
    assert!(
        !patches_dir
            .join("0026-wifi-wlcore-wl12xx-wl128x-multi-role-support.patch")
            .exists(),
        "retired multi-role patch 0026 must remain removed"
    );
    let p0026 =
        fs::read_to_string(patches_dir.join("0026-wifi-wlcore-ap-tx-watchdog-recovery.patch"))
            .expect("missing 0026 AP TX watchdog recovery patch");
    assert!(
        p0026.contains("if (wl->active_sta_count && (wl->ap_fw_ps_map || wl->ap_ps_map))"),
        "0026 patch must gate AP TX watchdog deferral on active PS stations"
    );

    // TLV320AIC310x pop-free line-out invariants (OpenMZD/mzd-kit#56):
    // never route unwired HPLOUT/HPROUT; explicitly disable unwired HP/mono DAPM pins;
    // enforce 1.65 V OCM, Reg 42 = 0x48, and hot line-out.
    let routing_start = sd_dts
        .find("simple-audio-card,routing =")
        .expect("sd-only DTS missing simple-audio-card,routing");
    let routing_block = &sd_dts[routing_start
        ..routing_start
            + sd_dts[routing_start..]
                .find(';')
                .expect("unterminated simple-audio-card,routing")];
    for unused_hp in ["\"HPLOUT\"", "\"HPROUT\""] {
        assert!(
            !routing_block.contains(unused_hp),
            "simple-audio-card,routing must not route unwired headphone pin {unused_hp}"
        );
    }
    for req in [
        "ai3x-ocmv = <2>;",
        "ai3x-pop-reduction = <0x48>;",
        "ai3x-disabled-pins = \"HPLOUT\", \"HPROUT\", \"HPLCOM\", \"HPRCOM\", \"MONO_LOUT\";",
        "ai3x-keep-line-out-powered;",
    ] {
        assert!(
            sd_dts.contains(req),
            "sd-only DTS missing TLV320AIC310x pop-reduction property `{req}`"
        );
    }
    let p0031 = fs::read_to_string(
        patches_dir.join("0031-asoc-tlv320aic3x-keep-lineout-hot-and-pop-reduction.patch"),
    )
    .expect("missing 0031 TLV320AIC310x pop-reduction kernel patch");
    for needle in [
        "ai3x-pop-reduction",
        "ai3x-disabled-pins",
        "ai3x-keep-line-out-powered",
        "HPOUT_POP_REDUCTION",
        "snd_soc_dapm_disable_pin(dapm, pin)",
        "snd_soc_dapm_set_idle_bias(dapm, true);",
    ] {
        assert!(
            p0031.contains(needle),
            "0031 patch missing required token `{needle}`"
        );
    }
}

#[test]
fn usb_wifi_drivers_and_firmware_pins_stay_consistent() {
    let kfrag = fs::read_to_string(repo_root().join("bsp/mazda-gen1/kernel.fragment")).unwrap();
    let shipped: BTreeSet<&str> = USB_WIFI_FW.iter().map(|&(_, _, dst)| dst).collect();
    let mut used = BTreeSet::new();
    // Every firmware file each driver needs in Linux 7.3.7 with CONFIG_PM=y.
    for (drv, fw) in [
        ("RTW88_8812AU", &["rtw88/rtw8812a_fw.bin"][..]),
        ("RTW88_8814AU", &["rtw88/rtw8814a_fw.bin"]),
        ("RTW88_8821AU", &["rtw88/rtw8821a_fw.bin"]),
        ("RTW88_8821CU", &["rtw88/rtw8821c_fw.bin"]),
        ("RTW88_8822BU", &["rtw88/rtw8822b_fw.bin"]),
        (
            "RTW88_8822CU",
            &["rtw88/rtw8822c_fw.bin", "rtw88/rtw8822c_wow_fw.bin"],
        ),
        ("RTW89_8851BU", &["rtw89/rtw8851b_fw-1.bin"]),
        ("RTW89_8852AU", &["rtw89/rtw8852a_fw-1.bin"]),
        ("RTW89_8852BU", &["rtw89/rtw8852b_fw-2.bin"]),
        ("RTW89_8852CU", &["rtw89/rtw8852c_fw-2.bin"]),
        ("RTW89_8922AU", &["rtw89/rtw8922a_fw-4.bin"]),
        ("MT76x0U", &["mediatek/mt7610e.bin"]),
        ("MT76x2U", &["mt7662.bin", "mt7662_rom_patch.bin"]),
        (
            "MT7921U",
            &[
                "mediatek/WIFI_MT7961_patch_mcu_1_2_hdr.bin",
                "mediatek/WIFI_RAM_CODE_MT7961_1.bin",
            ],
        ),
        (
            "MT7925U",
            &[
                "mediatek/mt7925/WIFI_MT7925_PATCH_MCU_1_1_hdr.bin",
                "mediatek/mt7925/WIFI_RAM_CODE_MT7925_1_1.bin",
            ],
        ),
    ] {
        let want = format!("CONFIG_{drv}=y");
        assert!(
            kfrag.lines().any(|l| l == want),
            "kernel.fragment missing `{want}`"
        );
        for f in fw {
            assert!(shipped.contains(f), "{drv} needs {f}, not in USB_WIFI_FW");
            used.insert(*f);
        }
    }
    for f in shipped.iter().filter(|f| !f.starts_with("LICENCE.")) {
        assert!(used.contains(f), "no enabled driver loads {f}");
    }
    let mut seen = BTreeSet::new();
    for &(sha, src, dst) in USB_WIFI_FW {
        assert!(
            sha.len() == 64 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "bad SHA-256 for {src}"
        );
        for p in [src, dst] {
            assert!(
                Path::new(p)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_))),
                "unsafe firmware path {p}"
            );
        }
        assert!(seen.insert(dst), "duplicate firmware path {dst}");
        assert!(
            mzd_pack::is_usb_wifi_firmware(dst),
            "{dst} would leak into the Stage 1 slot-initramfs"
        );
    }
    for early in ["ti-connectivity/wl128x-nvs.bin", "regulatory.db"] {
        assert!(!mzd_pack::is_usb_wifi_firmware(early));
    }
}

#[test]
fn repo_has_zero_host_shell_or_python_scripts() {
    let root = repo_root();
    const SOLE_ALLOWED_SH: &str = "boot/crates/mzd-bootstrap/assets/tweaks.sh";
    let mut violations = Vec::new();
    for ent in WalkDir::new(&root)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            name != ".git" && name != "target" && name != "build" && name != "dist"
        })
        .filter_map(Result::ok)
    {
        if !ent.file_type().is_file() {
            continue;
        }
        let rel = ent
            .path()
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if rel.ends_with(".py") {
            violations.push(format!("forbidden Python file: {rel}"));
        } else if rel.ends_with(".script") || (rel.ends_with(".sh") && rel != SOLE_ALLOWED_SH) {
            violations.push(format!("forbidden shell script: {rel}"));
        }
    }
    assert!(
        violations.is_empty(),
        "forbidden .sh/.script/.py files found outside {SOLE_ALLOWED_SH}:\n{}",
        violations.join("\n")
    );
}

#[test]
fn mzd_bootstrap_mit_kenatia_license_matches_root_verbatim() {
    let root = repo_root();
    let canonical = fs::read(root.join("LICENSES/MIT-Kenatia.txt"))
        .expect("read root LICENSES/MIT-Kenatia.txt");
    let vendored = fs::read(root.join("boot/crates/mzd-bootstrap/assets/MIT-Kenatia.txt"))
        .expect("read boot/crates/mzd-bootstrap/assets/MIT-Kenatia.txt");
    assert_eq!(
        vendored, canonical,
        "boot/crates/mzd-bootstrap/assets/MIT-Kenatia.txt drifted from LICENSES/MIT-Kenatia.txt"
    );
}

#[test]
fn stage1_mzb1_v2_c11_host_test_passes() {
    let root = repo_root();
    let Some(cc) = find_host_cc() else {
        panic!("host C compiler (cc/gcc/clang) required for mzb1_v2_test.c");
    };
    let tmp = ScratchDir::new("mzb1");
    let inc = root.join("boot/stage1/board/mazda/cmu_gen1");
    let src = root.join("boot/stage1/tests/mzb1_v2_test.c");

    let bin = tmp.path().join("mzb1_v2_test");
    let status = Command::new(cc)
        .args(["-std=c11", "-O2", "-Wall", "-Wextra", "-Werror", "-I"])
        .arg(&inc)
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .unwrap();
    assert!(status.success(), "mzb1_v2_test.c compile failed");
    let out = Command::new(&bin).output().unwrap();
    assert!(out.status.success(), "mzb1_v2_test execution failed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("MZB1_V2_C11_TESTS_OK: golden_crc=0xdcdc286a cases=12 bt_mac_le=PASS"),
        "unexpected mzb1_v2_test output: {stdout}"
    );

    if host_cc_supports_sanitizers(cc, tmp.path()) {
        let san_bin = tmp.path().join("mzb1_v2_test_asan");
        let san_status = Command::new(cc)
            .args([
                "-std=c11",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-fsanitize=address,undefined",
                "-fno-omit-frame-pointer",
                "-I",
            ])
            .arg(&inc)
            .arg(&src)
            .arg("-o")
            .arg(&san_bin)
            .status()
            .unwrap();
        assert!(
            san_status.success(),
            "mzb1_v2_test.c ASan/UBSan compile failed"
        );
        let san_out = Command::new(&san_bin).output().unwrap();
        assert!(
            san_out.status.success(),
            "mzb1_v2_test ASan/UBSan run failed"
        );
        assert!(
            String::from_utf8_lossy(&san_out.stdout).contains("bt_mac_le=PASS"),
            "mzb1_v2_test ASan/UBSan missing bt_mac_le=PASS"
        );
    }
}

fn run_slot_init_case(
    slot_bin: &Path,
    cmdline: &Path,
    p4_dev: &Path,
    run_boot: &Path,
    p4_mnt: &Path,
    wait_ticks: Option<&str>,
) -> std::process::Output {
    let mut cmd = Command::new(slot_bin);
    cmd.env("MZD_SLOT_INIT_TEST_MODE", "1")
        .env("MZD_SLOT_PROC_CMDLINE", cmdline)
        .env("MZD_SLOT_P4_DEV", p4_dev)
        .env("MZD_SLOT_RUN_BOOT", run_boot)
        .env("MZD_SLOT_P4_MNT", p4_mnt);
    if let Some(ticks) = wait_ticks {
        cmd.env("MZD_SLOT_WAIT_TICKS", ticks);
    }
    cmd.output().unwrap()
}

fn assert_slot_init_functional_harness(slot_bin: &Path, tmp: &Path) {
    let td = tmp.join("harness");
    let rootfs = td.join("p4/mzd-boot/os/rootfs");
    let run_dir = td.join("run");
    fs::create_dir_all(rootfs.join("sbin")).unwrap();
    fs::create_dir_all(&run_dir).unwrap();
    let sbin_init = rootfs.join("sbin/init");
    fs::write(&sbin_init, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&sbin_init, fs::Permissions::from_mode(0o755)).unwrap();
    let meta_toml = td.join("p4/mzd-boot/os/meta.toml");
    fs::write(
        &meta_toml,
        "# Sample OS metadata\nid = \"greenlight\"\nname = \"Greenlight\"\nversion = \"2.0.0\" # inline\nrootfs_tar_sha256 = \"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"\n",
    )
    .unwrap();
    let cmdline = td.join("cmdline");
    fs::write(
        &cmdline,
        "console=ttymxc1,115200 mzd_boot.target=os mzd_boot.stage1_ver=2.0.0 quiet\n",
    )
    .unwrap();
    let p4_dev = td.join("fake-p4-dev");
    fs::write(&p4_dev, b"").unwrap();
    let p4_mnt = td.join("p4");

    // 3a. Happy path (/sbin/init + atomic p3-booted)
    let out_3a = run_slot_init_case(slot_bin, &cmdline, &p4_dev, &run_dir, &p4_mnt, None);
    assert!(out_3a.status.success(), "case 3a failed");
    let stdout_3a = String::from_utf8_lossy(&out_3a.stdout);
    let expected_3a = format!(
        "PATH_A_DISPATCH: action=stage1_boot_os target=os stage1_ver=2.0.0 mode=switch_root rootfs={} init=/sbin/init os=Greenlight",
        rootfs.display()
    );
    assert!(stdout_3a.contains(&expected_3a), "3a stdout: {stdout_3a}");
    let booted = fs::read_to_string(run_dir.join("p3-booted")).unwrap();
    for line in [
        "target=os",
        "OS_ID=greenlight",
        "OS_VERSION=2.0.0",
        "ROOTFS_TAR_SHA256=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    ] {
        assert!(
            booted.lines().any(|l| l == line),
            "3a p3-booted missing `{line}`"
        );
    }
    assert!(!run_dir.join("p3-booted.tmp").exists());

    // 3b. Symlinked /sbin/init skipped -> falls back cleanly to regular /init
    fs::remove_file(&sbin_init).unwrap();
    let root_init = rootfs.join("init");
    fs::write(&root_init, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&root_init, fs::Permissions::from_mode(0o755)).unwrap();
    symlink("../init", &sbin_init).unwrap();
    let out_3b = run_slot_init_case(slot_bin, &cmdline, &p4_dev, &run_dir, &p4_mnt, None);
    assert!(out_3b.status.success(), "case 3b failed");
    assert!(String::from_utf8_lossy(&out_3b.stdout).contains("init=/init "));

    // 3c. Symlinked p4_dev rejected fail-closed
    let p4_link = td.join("fake-p4-link");
    symlink(&p4_dev, &p4_link).unwrap();
    let out_3c = run_slot_init_case(slot_bin, &cmdline, &p4_link, &run_dir, &p4_mnt, Some("2"));
    assert!(
        !out_3c.status.success(),
        "case 3c must reject symlinked p4_dev"
    );

    // 3d. Symlinked rootfs directory rejected fail-closed
    let rootfs_real = td.join("p4/mzd-boot/os/rootfs-real");
    fs::rename(&rootfs, &rootfs_real).unwrap();
    symlink("rootfs-real", &rootfs).unwrap();
    let out_3d = run_slot_init_case(slot_bin, &cmdline, &p4_dev, &run_dir, &p4_mnt, None);
    assert!(
        !out_3d.status.success(),
        "case 3d must reject symlinked rootfs"
    );
    fs::remove_file(&rootfs).unwrap();
    fs::rename(&rootfs_real, &rootfs).unwrap();

    // 3e. Non-executable /init rejected fail-closed
    fs::set_permissions(&root_init, fs::Permissions::from_mode(0o644)).unwrap();
    let out_3e = run_slot_init_case(slot_bin, &cmdline, &p4_dev, &run_dir, &p4_mnt, None);
    assert!(
        !out_3e.status.success(),
        "case 3e must reject non-executable /init"
    );
    fs::set_permissions(&root_init, fs::Permissions::from_mode(0o755)).unwrap();

    // 3f. Symlinked meta.toml ignored cleanly (empty OS metadata)
    let meta_real = td.join("p4/mzd-boot/os/meta-real.toml");
    fs::rename(&meta_toml, &meta_real).unwrap();
    symlink("meta-real.toml", &meta_toml).unwrap();
    let out_3f = run_slot_init_case(slot_bin, &cmdline, &p4_dev, &run_dir, &p4_mnt, None);
    assert!(out_3f.status.success(), "case 3f failed");
    assert!(String::from_utf8_lossy(&out_3f.stdout).contains("os="));
    let booted_3f = fs::read_to_string(run_dir.join("p3-booted")).unwrap();
    assert!(
        !booted_3f.contains("OS_ID="),
        "3f must ignore symlinked meta.toml"
    );

    // 3g. Missing p4_dev fails closed after bounded MZD_SLOT_WAIT_TICKS
    let out_3g = run_slot_init_case(
        slot_bin,
        &cmdline,
        &td.join("nonexistent-p4"),
        &run_dir,
        &p4_mnt,
        Some("2"),
    );
    assert!(
        !out_3g.status.success(),
        "case 3g must fail closed when p4_dev absent"
    );
}

#[test]
fn slot_init_c_host_functional_and_sanitizer_tests() {
    let root = repo_root();
    let Some(cc) = find_host_cc() else {
        panic!("host C compiler (cc/gcc/clang) required for slot-init.c");
    };
    let tmp = ScratchDir::new("slot-init");
    let slot_c = root.join("bsp/mazda-gen1/init/slot-init-c/slot-init.c");

    let doc_bin = tmp.path().join("slot-init-doc");
    assert!(
        Command::new(cc)
            .args(["-O2", "-Wall", "-Wextra", "-Werror", "-o"])
            .arg(&doc_bin)
            .arg(&slot_c)
            .status()
            .unwrap()
            .success(),
        "slot-init.c failed documented host build command"
    );

    let slot_bin = tmp.path().join("slot-init-host");
    let mut build = Command::new(cc);
    build.args(["-std=c11", "-O2", "-Wall", "-Wextra", "-Werror"]);
    if host_cc_supports_sanitizers(cc, tmp.path()) {
        build.args(["-fsanitize=address,undefined", "-fno-omit-frame-pointer"]);
    }
    assert!(
        build
            .arg("-o")
            .arg(&slot_bin)
            .arg(&slot_c)
            .status()
            .unwrap()
            .success(),
        "slot-init.c failed strict C11 / sanitizer build"
    );

    assert_slot_init_functional_harness(&slot_bin, tmp.path());

    if Command::new("arm-linux-gnueabihf-gcc")
        .arg("--version")
        .output()
        .is_ok()
    {
        let arm_elf = tmp.path().join("slot-init.elf");
        let cc_arm = Command::new("arm-linux-gnueabihf-gcc")
            .args([
                "-DMZD_SLOT_INIT_FREESTANDING",
                "-static",
                "-no-pie",
                "-nostdlib",
                "-ffreestanding",
                "-fno-builtin",
                "-Os",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-fno-stack-protector",
                "-fno-asynchronous-unwind-tables",
                "-ffunction-sections",
                "-fdata-sections",
                "-Wl,--gc-sections,-z,noexecstack,-z,max-page-size=4096,--build-id=none",
                "-s",
                "-o",
            ])
            .arg(&arm_elf)
            .arg(&slot_c)
            .status()
            .unwrap();
        assert!(
            cc_arm.success(),
            "ARMv7 freestanding slot-init.elf compile failed"
        );
        let rep = check_static_arm32_elf_file(&arm_elf, true, Some(16_384)).unwrap();
        assert!(
            rep.is_ok(),
            "ARMv7 slot-init.elf gate failed: {:?}",
            rep.violations
        );
    }
}

#[test]
fn slot_init_c_post_pivot_cleanup_ordering_locked() {
    let root = repo_root();
    let src = fs::read_to_string(root.join("bsp/mazda-gen1/init/slot-init-c/slot-init.c")).unwrap();
    let open_old = src
        .find("old_root_fd = (int)sys_open(\"/\", O_RDONLY | O_DIRECTORY | O_CLOEXEC, 0);")
        .expect("missing open(/) anchor");
    let pivot = src
        .find("sys_mount(\".\", \"/\", NULL, MS_MOVE, NULL)")
        .expect("missing MS_MOVE pivot anchor");
    let chroot = src
        .find("sys_chroot(\".\")")
        .expect("missing chroot(.) anchor");
    let clean = src
        .find("clean_initramfs_dir(old_root_fd,")
        .expect("missing clean_initramfs_dir(old_root_fd) call");
    let close = src
        .rfind("sys_close(old_root_fd);")
        .expect("missing sys_close(old_root_fd) anchor");
    let exec = src
        .find("sys_execve(init_rel,")
        .expect("missing sys_execve anchor");
    assert!(
        open_old < pivot && pivot < chroot && chroot < clean && clean < close && close < exec,
        "invalid pivot/cleanup ordering: open={open_old} pivot={pivot} chroot={chroot} clean={clean} close={close} exec={exec}"
    );
    let body_start = src
        .find("static void clean_initramfs_dir(")
        .expect("missing clean_initramfs_dir definition");
    let body_end = body_start + src[body_start..].find("\n}\n").expect("missing body end");
    let between = &src[body_end..pivot];
    assert!(
        !between.contains("clean_initramfs_dir("),
        "clean_initramfs_dir() called BEFORE MS_MOVE pivot"
    );
}

#[test]
fn reproducible_newc_cpio_preserves_hardlinks_symlinks_and_char_devs() {
    let tmp = ScratchDir::new("cpio-pack");
    let stage = tmp.path().join("stage");
    let dri = stage.join("usr/lib/arm-linux-gnueabihf/dri");
    fs::create_dir_all(&dri).unwrap();
    let payload = b"\x7fELF-mesa-etnaviv-shared-blob";
    let etna = dri.join("etnaviv_dri.so");
    let imx = dri.join("imx-drm_dri.so");
    fs::write(&etna, payload).unwrap();
    fs::hard_link(&etna, &imx).unwrap();
    symlink("etnaviv_dri.so", dri.join("alias_dri.so")).unwrap();

    let tmp_dir = stage.join("tmp");
    fs::create_dir_all(&tmp_dir).unwrap();
    fs::set_permissions(&tmp_dir, fs::Permissions::from_mode(0o1777)).unwrap();

    let cpio_a = crate::bsp::cpio_pack::write_reproducible_newc_cpio(
        &stage,
        &[
            ("dev/console", 0o020_600, 5, 1),
            ("dev/null", 0o020_666, 1, 3),
        ],
    )
    .unwrap();
    let cpio_b = crate::bsp::cpio_pack::write_reproducible_newc_cpio(
        &stage,
        &[
            ("dev/console", 0o020_600, 5, 1),
            ("dev/null", 0o020_666, 1, 3),
        ],
    )
    .unwrap();
    assert_eq!(
        cpio_a, cpio_b,
        "CPIO output must be bit-for-bit reproducible"
    );

    let entries = mzd_pack::parse_all_newc_entries(&cpio_a).unwrap();
    let find = |name: &str| entries.iter().find(|e| e.name == name).unwrap();
    // Under LC_ALL=C sort, etnaviv_dri.so precedes imx-drm_dri.so, so GNU cpio rule emits
    // 0 bytes on etnaviv_dri.so and full payload on the final hardlink imx-drm_dri.so.
    assert!(find("usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so")
        .data
        .is_empty());
    assert_eq!(
        find("usr/lib/arm-linux-gnueabihf/dri/imx-drm_dri.so").data,
        payload
    );
    assert_eq!(
        find("usr/lib/arm-linux-gnueabihf/dri/alias_dri.so").data,
        b"etnaviv_dri.so"
    );
    assert_eq!(find("tmp").mode, 0o041_777, "sticky bit must be preserved");
    assert_eq!(find("dev/console").mode, 0o020_600);
    assert_eq!(find("dev/null").mode, 0o020_666);
}

#[test]
fn busybox_applet_names_table_ignores_unrelated_elf_strings() {
    // Table contains `[`, `[[`, `ash`, `renice`, `dumpleases`; unrelated rodata contains `\0nice\0`.
    let mut fake_bb = b"\x7fELFheader\0ps-col\0nice\0header".to_vec();
    fake_bb
        .extend_from_slice(b"\x00[\x00[[\x00ash\x00dumpleases\x00renice\x00\x00trailing\0nice\0");
    let applets = crate::bsp::parse_busybox_applet_names(&fake_bb).unwrap();
    assert!(applets.contains("ash"));
    assert!(applets.contains("renice"));
    assert!(applets.contains("dumpleases"));
    assert!(
        !applets.contains("nice"),
        "must not falsely match \\0nice\\0 outside applet_names table"
    );
    assert!(crate::bsp::parse_busybox_applet_names(b"\x7fELF\0ash\0renice\0").is_err());
}

#[test]
fn static_bsp_config_files_exist_and_are_non_empty() {
    let cfg_dir = repo_root().join("bsp/mazda-gen1/configs");
    for name in [
        "mesa-armhf-cross.ini",
        "hostapd.config",
        "wpa_supplicant.config",
        "bluetooth-main.conf",
        "passwd",
        "group",
        "nsswitch.conf",
        "udhcpd.conf",
    ] {
        let p = cfg_dir.join(name);
        let data = fs::read_to_string(&p)
            .unwrap_or_else(|e| panic!("missing static config {}: {e}", p.display()));
        assert!(
            !data.trim().is_empty(),
            "empty config file: {}",
            p.display()
        );
    }
    let hostapd_cfg =
        fs::read_to_string(cfg_dir.join("hostapd.config")).expect("missing hostapd.config");
    assert!(
        hostapd_cfg
            .lines()
            .any(|l| l.trim() == "CONFIG_DEBUG_FILE=y"),
        "hostapd.config must enable CONFIG_DEBUG_FILE=y so `hostapd -B -f /tmp/hostapd.log` logs after daemonizing"
    );
    let cprxd_toml = fs::read_to_string(
        repo_root().join("bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.toml"),
    )
    .expect("missing declarative cprxd.toml");
    let parsed: toml::Value = toml::from_str(&cprxd_toml).expect("cprxd.toml must be valid TOML");
    assert!(
        parsed
            .get("service")
            .and_then(toml::Value::as_table)
            .is_some(),
        "cprxd.toml missing [service] table"
    );
}

#[test]
fn slim_radio_profile_requires_schema7_and_hostapd_debug_file() {
    let dir = std::env::temp_dir().join(format!("mzd-slim-radio-prof-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let prof = dir.join(crate::bsp::slim_radio::SLIM_RADIO_PROFILE_REL);
    fs::create_dir_all(prof.parent().unwrap()).unwrap();

    fs::write(&prof, "schema=7\nhostapd=2.11\nhostapd_debug_file=yes\n").unwrap();
    crate::bsp::slim_radio::verify_slim_radio_profile(&dir).unwrap();

    fs::write(&prof, "schema=6\nhostapd=2.11\n").unwrap();
    assert!(crate::bsp::slim_radio::verify_slim_radio_profile(&dir).is_err());

    fs::write(&prof, "schema=7\nhostapd=2.11\n").unwrap();
    assert!(crate::bsp::slim_radio::verify_slim_radio_profile(&dir).is_err());

    let real = dir.join("real-profile.txt");
    fs::write(&real, "schema=7\nhostapd_debug_file=yes\n").unwrap();
    fs::remove_file(&prof).unwrap();
    std::os::unix::fs::symlink(&real, &prof).unwrap();
    assert!(crate::bsp::slim_radio::verify_slim_radio_profile(&dir).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wl128x_nvs_24ghz_only_patches_debian_generic_and_verifies_factory() {
    use crate::bsp::sysroot::{
        enforce_wl128x_nvs_24ghz_only, stage_wl128x_nvs_24ghz_only, verify_wl128x_nvs_24ghz_only,
        WL128X_NVS_BYTES, WL128X_NVS_DUAL_MODE_SELECT_OFFSET,
    };

    assert_eq!(WL128X_NVS_DUAL_MODE_SELECT_OFFSET, 477);

    // 1. Generic Debian wl128x-nvs.bin (dual_mode_select = 0x01) gets patched to 0x00 with
    //    every other byte preserved verbatim.
    let mut debian_nvs: Vec<u8> = (0..WL128X_NVS_BYTES).map(|i| (i % 251) as u8).collect();
    debian_nvs[WL128X_NVS_DUAL_MODE_SELECT_OFFSET] = 0x01;
    let orig = debian_nvs.clone();
    assert!(enforce_wl128x_nvs_24ghz_only(&mut debian_nvs).unwrap());
    assert_eq!(debian_nvs[WL128X_NVS_DUAL_MODE_SELECT_OFFSET], 0x00);
    assert_eq!(
        &debian_nvs[..WL128X_NVS_DUAL_MODE_SELECT_OFFSET],
        &orig[..WL128X_NVS_DUAL_MODE_SELECT_OFFSET]
    );
    assert_eq!(
        &debian_nvs[WL128X_NVS_DUAL_MODE_SELECT_OFFSET + 1..],
        &orig[WL128X_NVS_DUAL_MODE_SELECT_OFFSET + 1..]
    );

    // 2. Factory mtd5 NVS (already 0x00) is an idempotent no-op.
    assert!(!enforce_wl128x_nvs_24ghz_only(&mut debian_nvs).unwrap());

    // 3. Wrong size (e.g. 912-byte wl1271-nvs.bin) fails closed.
    let mut wrong_len = vec![0u8; 912];
    assert!(enforce_wl128x_nvs_24ghz_only(&mut wrong_len).is_err());

    // 4. File staging + verification roundtrip rejects unpatched dual_mode_select=0x01 and passes
    //    after stage_wl128x_nvs_24ghz_only().
    let dir = std::env::temp_dir().join(format!("mzd-wl128x-nvs-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let raw_src = dir.join("raw-debian-nvs.bin");
    let staged_dst = dir.join("staged-nvs.bin");
    fs::write(&raw_src, &orig).unwrap();
    assert!(verify_wl128x_nvs_24ghz_only(&raw_src).is_err());
    assert!(stage_wl128x_nvs_24ghz_only(&raw_src, &staged_dst).unwrap());
    verify_wl128x_nvs_24ghz_only(&staged_dst).unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn docs_site_relative_assets_exist() {
    let root = repo_root();
    let site_dir = root.join("docs/site");
    let html = fs::read_to_string(site_dir.join("index.html")).unwrap();
    assert!(html.contains("<!DOCTYPE html>") || html.contains("<!doctype html>"));
    for attr in ["href=\"", "src=\""] {
        let mut rest = html.as_str();
        while let Some(pos) = rest.find(attr) {
            rest = &rest[pos + attr.len()..];
            let Some(end) = rest.find('"') else {
                break;
            };
            let target = &rest[..end];
            rest = &rest[end + 1..];
            if target.is_empty()
                || target.starts_with('#')
                || target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with("data:")
                || target.starts_with("mailto:")
            {
                continue;
            }
            let file_part = target.split(['#', '?']).next().unwrap_or("");
            if !file_part.is_empty() {
                assert!(
                    site_dir.join(file_part).exists(),
                    "docs/site/index.html references missing asset `{target}`"
                );
            }
        }
    }
}
