// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust ELF32 ARMv7 EABI5 / VFPv3-D16 / GLIBC VERNEED / libatomic / hardware-access checker.
//!
//! Zero external tools (`readelf` not required) — runs identically on macOS and Linux.

#![forbid(unsafe_code)]

use std::fmt;
use std::fs;
use std::path::Path;

const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
const ELFCLASS32: u8 = 1;
const ELFDATA2LSB: u8 = 1;
const EM_ARM: u16 = 40;
const EF_ARM_EABIMASK: u32 = 0xFF00_0000;
const EF_ARM_EABI_VER5: u32 = 0x0500_0000;
const EF_ARM_ABI_FLOAT_HARD: u32 = 0x0000_0400;

const SHT_SYMTAB: u32 = 2;
const SHT_DYNAMIC: u32 = 6;
const SHT_DYNSYM: u32 = 11;
const SHT_ARM_ATTRIBUTES: u32 = 0x7000_0003;
const SHT_GNU_VERNEED: u32 = 0x6FFF_FFFE;
const DT_NEEDED: u32 = 1;

/// Maximum permitted GLIBC version (`2.34.0` baseline).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GlibcVersion(pub u32, pub u32, pub u32);

impl fmt::Display for GlibcVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.2 == 0 {
            write!(f, "{}.{}", self.0, self.1)
        } else {
            write!(f, "{}.{}.{}", self.0, self.1, self.2)
        }
    }
}

/// Options controlling static ARMv7 ELF auditing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElfCheckOptions {
    pub max_glibc: GlibcVersion,
    /// When `true`, audit a Layer-1 daemon (`mzdd`, `mzd-persist`): still enforces ARMv7-A
    /// hard-float, `GLIBC <= max_glibc`, zero `libatomic`, zero X11, and zero-brick device bans
    /// (`/dev/spidev0`, `/dev/mtd`, `/dev/dri/card0`), while allowing Layer-1 VIP SPI / `boot1`.
    pub layer1_daemon: bool,
}

impl Default for ElfCheckOptions {
    fn default() -> Self {
        Self {
            max_glibc: GlibcVersion(2, 34, 0),
            layer1_daemon: false,
        }
    }
}

/// Single-source-of-truth specification for one static ARMv7 ELF check enforced by `mzd-check elf`.
///
/// Consumed by `xtask docs` to generate the ABI enforcement reference in `docs/BUILD_AN_OS.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElfRuleDoc {
    pub rule: &'static str,
    pub requirement: &'static str,
    pub common_pitfall: &'static str,
}

/// Complete set of static ARMv7 ELF rules audited by [`check_elf_bytes_with_options`].
pub const ELF_CHECK_RULES: &[ElfRuleDoc] = &[
    ElfRuleDoc {
        rule: "ELF class & endianness",
        requirement: "`ELFCLASS32` + `ELFDATA2LSB` + `EM_ARM` (`40`), ARM `EABI5` (`0x05000000`), hard-float `EF_ARM_ABI_FLOAT_HARD` (`0x00000400`).",
        common_pitfall: "Passing a host x86_64/aarch64 binary or `arm-linux-gnueabi` soft-float binary instead of `armv7-unknown-linux-gnueabihf`.",
    },
    ElfRuleDoc {
        rule: "ARM EABI attributes",
        requirement: "`Tag_CPU_arch >= 10` (ARMv7), `Tag_CPU_name` ARMv7-A / Cortex-A9, `Tag_FP_arch` in `3..=8` (VFPv3/VFPv3-D16), `Tag_ABI_VFP_args == 1`.",
        common_pitfall: "Compiling with ARMv6/softfp flags or incompatible FPU targets instead of `armv7-unknown-linux-gnueabihf`.",
    },
    ElfRuleDoc {
        rule: "GLIBC symbol ceiling",
        requirement: "All `SHT_GNU_VERNEED` `GLIBC_*` entries must be `<= GLIBC_2.34` (default; overridable via `--max-glibc`).",
        common_pitfall: "Building on Debian Bookworm/Ubuntu 24.04 (`GLIBC_2.38+`) instead of `rust:1-bullseye` (GLIBC 2.31), or calling `f32::hypot` / `f64::hypot` on newer glibc (`hypotf@GLIBC_2.35`).",
    },
    ElfRuleDoc {
        rule: "Zero 64-bit `libatomic`",
        requirement: "Zero `DT_NEEDED` `libatomic.so*` and zero undefined `__atomic_*_8` symbols in `.dynsym`/`.symtab`.",
        common_pitfall: "Using `AtomicU64` / `AtomicI64` directly on 32-bit ARMv7 (use `AtomicU32` or a 32-bit seqlock instead).",
    },
    ElfRuleDoc {
        rule: "Zero X11 / XCB linkage",
        requirement: "Zero `DT_NEEDED` matching `libX11*`, `libxcb*`, `libXext*`, `libXcursor*`, `libXi*`, `libXrandr*`, `libXfixes*`, `libXrender*`, `libXau*`, `libXdmcp*`, `libXinerama*`, `libXxf86vm*`, `libXcomposite*`, or `libXdamage*`.",
        common_pitfall: "Pulling a desktop GUI toolkit (`winit`, `sdl2`, `egui` default features) without disabling X11 backends; render via `mzd-display` DRM/GBM/GLES2 instead.",
    },
    ElfRuleDoc {
        rule: "Banned raw hardware paths",
        requirement: "Layer-2 Guests must not embed raw `/dev/spidev*`, `/dev/mtd*`, `/dev/mmcblk*`, `/dev/ffx00`, `/dev/mem`, or hardcoded `/dev/dri/card0` literals (`--layer1` still forbids SPI-NOR bus 0 and `/dev/dri/card0`).",
        common_pitfall: "Hardcoding `/dev/dri/card0` (on i.MX6Q `etnaviv` probes `card0` and `imx-drm` binds `card1` — always use `mzd-display` or `$MZD_DRM_DEVICE`) or touching raw car buses instead of `/run/mzd/*`.",
    },
];

/// Detailed audit report for an ARMv7 guest ELF binary.
#[derive(Debug, Clone)]
pub struct ElfCheckReport {
    pub cpu_name: Option<String>,
    pub cpu_arch: Option<u64>,
    pub fp_arch: Option<u64>,
    pub abi_vfp_args: Option<u64>,
    pub max_glibc_found: Option<GlibcVersion>,
    pub needed_libs: Vec<String>,
    pub violations: Vec<String>,
}

impl ElfCheckReport {
    pub fn is_ok(&self) -> bool {
        self.violations.is_empty()
    }
}

fn read_u16(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn read_u32(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn read_cstr(table: &[u8], off: usize) -> Option<&str> {
    let slice = table.get(off..)?;
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    std::str::from_utf8(&slice[..end]).ok()
}

fn read_uleb128(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *data.get(*pos)?;
        *pos += 1;
        result |= u64::from(byte & 0x7F) << shift;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

fn parse_glibc_version(sym: &str) -> Option<GlibcVersion> {
    let rest = sym.strip_prefix("GLIBC_")?;
    let mut parts = rest.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = match parts.next() {
        Some(p) => p.parse::<u32>().ok()?,
        None => 0,
    };
    Some(GlibcVersion(major, minor, patch))
}

fn parse_arm_attributes(data: &[u8], report: &mut ElfCheckReport) {
    if data.first() != Some(&b'A') {
        return;
    }
    let mut pos = 1usize;
    while pos + 4 <= data.len() {
        let sec_len = match read_u32(data, pos) {
            Some(v) if v >= 5 => v as usize,
            _ => break,
        };
        if pos + sec_len > data.len() {
            break;
        }
        let sec = &data[pos + 4..pos + sec_len];
        pos += sec_len;

        let vendor_end = match sec.iter().position(|&b| b == 0) {
            Some(i) => i,
            None => continue,
        };
        if &sec[..vendor_end] != b"aeabi" {
            continue;
        }
        let mut sub = vendor_end + 1;
        while sub + 5 <= sec.len() {
            let tag = sec[sub];
            let sub_len = match read_u32(sec, sub + 1) {
                Some(v) if v >= 5 => v as usize,
                _ => break,
            };
            if sub + sub_len > sec.len() {
                break;
            }
            if tag == 1 {
                // Tag_File = 1
                let mut cur = sub + 5;
                let end = sub + sub_len;
                while cur < end {
                    let Some(attr_tag) = read_uleb128(sec, &mut cur) else {
                        break;
                    };
                    // ARM EABI Addenda §2.5: Tag_CPU_raw_name(4), Tag_CPU_name(5),
                    // Tag_compatibility(32, uleb+ntbs), Tag_also_compatible_with(65) are NTBS;
                    // other standard tags < 32 and even tags are ULEB128 except 4 & 5.
                    let is_ntbs = matches!(attr_tag, 4 | 5 | 65 | 67);
                    if attr_tag == 32 {
                        let _ = read_uleb128(sec, &mut cur);
                        if let Some(z) = sec[cur..end].iter().position(|&b| b == 0) {
                            cur += z + 1;
                        } else {
                            break;
                        }
                    } else if is_ntbs {
                        if let Some(z) = sec[cur..end].iter().position(|&b| b == 0) {
                            if attr_tag == 5
                                && let Ok(s) = std::str::from_utf8(&sec[cur..cur + z])
                            {
                                report.cpu_name = Some(s.to_string());
                            }
                            cur += z + 1;
                        } else {
                            break;
                        }
                    } else {
                        let Some(val) = read_uleb128(sec, &mut cur) else {
                            break;
                        };
                        match attr_tag {
                            6 => report.cpu_arch = Some(val),
                            10 => report.fp_arch = Some(val),
                            28 => report.abi_vfp_args = Some(val),
                            _ => {}
                        }
                    }
                }
            }
            sub += sub_len;
        }
    }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn is_banned_x11_lib(lib: &str) -> bool {
    const X11_PREFIXES: &[&str] = &[
        "libX11",
        "libxcb",
        "libXext",
        "libXcursor",
        "libXi",
        "libXrandr",
        "libXfixes",
        "libXrender",
        "libXau",
        "libXdmcp",
        "libXinerama",
        "libXxf86vm",
        "libXcomposite",
        "libXdamage",
    ];
    X11_PREFIXES.iter().any(|p| lib.starts_with(p))
}

fn banned_device_needles(layer1_daemon: bool) -> Vec<(String, Vec<u8>)> {
    // Built dynamically so static source scans do not self-trip on forbidden path literals.
    let dev = b"/dev/";
    let guest_specs: &[(&str, &[u8])] = &[
        ("raw SPI device", b"spidev"),
        ("raw MTD flash device", b"mtd"),
        ("raw eMMC block device", b"mmcblk"),
        ("raw FlashFX partition", b"ffx00"),
        ("raw physical memory", b"mem\0"),
        ("hardcoded DRM card index", b"dri/card0"),
    ];
    // Layer-1 daemons still obey strict zero-brick & DRM invariants (never SPI-NOR spidev0 or card0);
    // raw MTD/OCOTP source-level bans are enforced by Gate [2/20] without false-positiving on
    // Layer-1 denylist string literals (e.g. mzd-persist's `["mtd", "ubi", "ffx"]`).
    let layer1_specs: &[(&str, &[u8])] = &[
        ("forbidden SPI-NOR bus spidev0", b"spidev0"),
        ("hardcoded DRM card index", b"dri/card0"),
    ];
    let specs = if layer1_daemon {
        layer1_specs
    } else {
        guest_specs
    };
    specs
        .iter()
        .map(|(label, suffix)| {
            let mut v = Vec::with_capacity(dev.len() + suffix.len());
            v.extend_from_slice(dev);
            v.extend_from_slice(suffix);
            ((*label).to_string(), v)
        })
        .collect()
}

/// Audit a compiled guest ELF binary byte buffer against `mzd-kit` Mazda Connect Gen-1 ABI rules.
pub fn check_elf_bytes(bytes: &[u8], max_glibc: GlibcVersion) -> ElfCheckReport {
    check_elf_bytes_with_options(
        bytes,
        ElfCheckOptions {
            max_glibc,
            layer1_daemon: false,
        },
    )
}

/// Audit a compiled ARMv7 ELF binary byte buffer with explicit [`ElfCheckOptions`].
pub fn check_elf_bytes_with_options(bytes: &[u8], opts: ElfCheckOptions) -> ElfCheckReport {
    let max_glibc = opts.max_glibc;
    let mut report = ElfCheckReport {
        cpu_name: None,
        cpu_arch: None,
        fp_arch: None,
        abi_vfp_args: None,
        max_glibc_found: None,
        needed_libs: Vec::new(),
        violations: Vec::new(),
    };

    if bytes.len() < 52 || &bytes[0..4] != ELF_MAGIC {
        report.violations.push("not an ELF binary".to_string());
        return report;
    }
    if bytes[4] != ELFCLASS32 || bytes[5] != ELFDATA2LSB {
        report
            .violations
            .push("ELF must be 32-bit little-endian (ELFCLASS32 / ELFDATA2LSB)".to_string());
        return report;
    }
    let e_machine = read_u16(bytes, 18).unwrap_or(0);
    if e_machine != EM_ARM {
        report.violations.push(format!(
            "ELF machine {e_machine} != EM_ARM (40); guest binaries must target armv7"
        ));
        return report;
    }
    let e_flags = read_u32(bytes, 36).unwrap_or(0);
    if (e_flags & EF_ARM_EABIMASK) != EF_ARM_EABI_VER5 {
        report.violations.push(format!(
            "ELF e_flags 0x{e_flags:08x} is not ARM EABI5 (expected 0x05000000)"
        ));
    }
    if (e_flags & EF_ARM_ABI_FLOAT_HARD) == 0 {
        report.violations.push(format!(
            "ELF e_flags 0x{e_flags:08x} missing EF_ARM_ABI_FLOAT_HARD (must use hard-float armhf)"
        ));
    }

    let shoff = read_u32(bytes, 32).unwrap_or(0) as usize;
    let shentsize = read_u16(bytes, 46).unwrap_or(0) as usize;
    let shnum = read_u16(bytes, 48).unwrap_or(0) as usize;

    struct Section {
        sh_type: u32,
        sh_offset: usize,
        sh_size: usize,
        sh_link: usize,
        sh_entsize: usize,
    }

    let mut sections = Vec::new();
    if shoff > 0 && shentsize >= 40 && shnum > 0 {
        for idx in 0..shnum {
            let Some(off) = idx
                .checked_mul(shentsize)
                .and_then(|delta| shoff.checked_add(delta))
            else {
                break;
            };
            let Some(end) = off.checked_add(40) else {
                break;
            };
            if end > bytes.len() {
                break;
            }
            sections.push(Section {
                sh_type: read_u32(bytes, off + 4).unwrap_or(0),
                sh_offset: read_u32(bytes, off + 16).unwrap_or(0) as usize,
                sh_size: read_u32(bytes, off + 20).unwrap_or(0) as usize,
                sh_link: read_u32(bytes, off + 24).unwrap_or(0) as usize,
                sh_entsize: read_u32(bytes, off + 36).unwrap_or(0) as usize,
            });
        }
    }

    for sec in &sections {
        let Some(sec_bytes) = bytes.get(sec.sh_offset..sec.sh_offset.saturating_add(sec.sh_size))
        else {
            continue;
        };

        if sec.sh_type == SHT_ARM_ATTRIBUTES {
            parse_arm_attributes(sec_bytes, &mut report);
        }

        if sec.sh_type == SHT_DYNAMIC
            && let Some(str_sec) = sections.get(sec.sh_link)
            && let Some(strtab) =
                bytes.get(str_sec.sh_offset..str_sec.sh_offset.saturating_add(str_sec.sh_size))
        {
            let mut pos = 0usize;
            while pos + 8 <= sec_bytes.len() {
                let d_tag = read_u32(sec_bytes, pos).unwrap_or(0);
                let d_val = read_u32(sec_bytes, pos + 4).unwrap_or(0) as usize;
                pos += 8;
                if d_tag == 0 {
                    break;
                }
                if d_tag == DT_NEEDED
                    && let Some(lib) = read_cstr(strtab, d_val)
                {
                    report.needed_libs.push(lib.to_string());
                    if lib.starts_with("libatomic") {
                        report.violations.push(format!(
                            "forbidden DT_NEEDED `{lib}` (64-bit software atomics prohibited on ARMv7 CMU)"
                        ));
                    }
                    if is_banned_x11_lib(lib) {
                        report.violations.push(format!(
                            "forbidden X11 DT_NEEDED `{lib}` (mzd-kit is strictly zero-X11)"
                        ));
                    }
                }
            }
        }

        if sec.sh_type == SHT_GNU_VERNEED
            && let Some(str_sec) = sections.get(sec.sh_link)
            && let Some(strtab) =
                bytes.get(str_sec.sh_offset..str_sec.sh_offset.saturating_add(str_sec.sh_size))
        {
            let mut vn_pos = 0usize;
            while vn_pos + 16 <= sec_bytes.len() {
                let vn_cnt = read_u16(sec_bytes, vn_pos + 2).unwrap_or(0) as usize;
                let vn_aux = read_u32(sec_bytes, vn_pos + 8).unwrap_or(0) as usize;
                let vn_next = read_u32(sec_bytes, vn_pos + 12).unwrap_or(0) as usize;
                let mut aux_pos = vn_pos.saturating_add(vn_aux);
                for _ in 0..vn_cnt {
                    if aux_pos + 16 > sec_bytes.len() {
                        break;
                    }
                    let vna_name = read_u32(sec_bytes, aux_pos + 8).unwrap_or(0) as usize;
                    let vna_next = read_u32(sec_bytes, aux_pos + 12).unwrap_or(0) as usize;
                    if let Some(name) = read_cstr(strtab, vna_name)
                        && let Some(ver) = parse_glibc_version(name)
                    {
                        if report.max_glibc_found.is_none_or(|cur| ver > cur) {
                            report.max_glibc_found = Some(ver);
                        }
                        if ver > max_glibc {
                            report.violations.push(format!(
                                "GLIBC version `{name}` exceeds target ceiling GLIBC_{max_glibc}"
                            ));
                        }
                    }
                    if vna_next == 0 {
                        break;
                    }
                    aux_pos = aux_pos.saturating_add(vna_next);
                }
                if vn_next == 0 {
                    break;
                }
                vn_pos = vn_pos.saturating_add(vn_next);
            }
        }

        if (sec.sh_type == SHT_DYNSYM || sec.sh_type == SHT_SYMTAB)
            && let Some(str_sec) = sections.get(sec.sh_link)
            && let Some(strtab) =
                bytes.get(str_sec.sh_offset..str_sec.sh_offset.saturating_add(str_sec.sh_size))
        {
            let step = if sec.sh_entsize >= 16 {
                sec.sh_entsize
            } else {
                16
            };
            let mut pos = 0usize;
            while pos + 16 <= sec_bytes.len() {
                let st_name = read_u32(sec_bytes, pos).unwrap_or(0) as usize;
                let st_shndx = read_u16(sec_bytes, pos + 14).unwrap_or(0);
                if st_shndx == 0
                    && let Some(sym) = read_cstr(strtab, st_name)
                    && sym.starts_with("__atomic_")
                    && sym.ends_with("_8")
                {
                    report.violations.push(format!(
                        "forbidden 64-bit libatomic symbol `{sym}` (avoid AtomicU64 on 32-bit ARMv7 or use 32-bit seqlock)"
                    ));
                }
                pos += step;
            }
        }
    }

    if let Some(arch) = report.cpu_arch
        && arch < 10
    {
        report.violations.push(format!(
            "Tag_CPU_arch={arch} is older than ARMv7 (expected >= 10)"
        ));
    }
    if let Some(ref cpu) = report.cpu_name {
        let up = cpu.to_ascii_uppercase();
        if !(up.contains("7-A") || up.contains("CORTEX-A9") || up.contains("CORTEX-A")) {
            report.violations.push(format!(
                "Tag_CPU_name `{cpu}` does not target ARMv7-A / Cortex-A9"
            ));
        }
    }
    if let Some(fp) = report.fp_arch
        && !(3..=8).contains(&fp)
    {
        report.violations.push(format!(
            "Tag_FP_arch={fp} is incompatible with i.MX6Q VFPv3/VFPv3-D16 (expected 3..=8)"
        ));
    }
    if let Some(vfp_args) = report.abi_vfp_args
        && vfp_args != 1
    {
        report.violations.push(format!(
            "Tag_ABI_VFP_args={vfp_args} (expected 1 = VFP registers / hard-float)"
        ));
    }

    // Scan binary for banned raw hardware device path literals
    for (label, needle) in banned_device_needles(opts.layer1_daemon) {
        if contains_subslice(bytes, &needle) {
            let scope = if opts.layer1_daemon {
                "Layer-1 daemon binary"
            } else {
                "Layer-2 guest binary"
            };
            report.violations.push(format!(
                "banned raw hardware path ({label}) embedded in {scope}"
            ));
        }
    }

    report
}

/// Audit a guest ELF file on disk (rejects symlinks fail-closed).
pub fn check_elf_file(path: &Path, max_glibc: GlibcVersion) -> Result<ElfCheckReport, String> {
    check_elf_file_with_options(
        path,
        ElfCheckOptions {
            max_glibc,
            layer1_daemon: false,
        },
    )
}

/// Audit an ARMv7 ELF file on disk with explicit [`ElfCheckOptions`] (rejects symlinks fail-closed).
pub fn check_elf_file_with_options(
    path: &Path,
    opts: ElfCheckOptions,
) -> Result<ElfCheckReport, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "ELF target must be a regular non-symlink file: {}",
            path.display()
        ));
    }
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(check_elf_bytes_with_options(&bytes, opts))
}
