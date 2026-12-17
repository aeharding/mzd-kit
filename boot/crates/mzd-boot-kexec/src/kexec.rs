// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux ARMv7 `SYS_kexec_load` planner, hardware-quiesce shim, Stock escape,
//! and Fast USB Live-CD Dev Boot override engine.
//!
//! Zero internal flash writes occur in this module. The only `unsafe` blocks are
//! strictly confined to `#[cfg(target_os = "linux")]` syscall boundaries for:
//! - `SYS_kexec_load` and `SYS_reboot(LINUX_REBOOT_CMD_KEXEC)`
//! - `sync()`
//! - read-only `ioctl(BLKFLSBUF)` (eMMC `PARTITION_ACCESS=0` cache-drop read) and
//!   `ioctl(EVIOCGKEY)` (Commander Back button escape hatch)
//! - strictly read-only removable USB `mount(MS_RDONLY|MS_NOSUID|MS_NODEV|MS_NOEXEC)`
//!   and `umount2()`.

use crate::fdt::{patch_fdt_chosen, read_chosen_bootargs};
use crate::manifest::{parse_manifest, LiveUsbManifest, MAX_MANIFEST_BYTES};
use crate::sha256::{Digest, Sha256};
use crate::toob::{
    extract_stock_from_toob_image, read_regular_bounded, read_regular_bounded_cancellable,
    read_virtual_file_bounded, stream_hash_regular_bounded_cancellable, StreamedArtifactHash,
    O_CLOEXEC_FLAG, O_NOFOLLOW_FLAG, TOOB_SECTOR_SIZE,
};
use crate::zimage::{
    splice_zimage_with_dtb, validate_zimage_header, MAX_ZIMAGE_BYTES, MIN_ZIMAGE_BYTES,
};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// ARMv7 page alignment required by Linux `kernel/kexec_core.c`.
pub const KEXEC_PAGE_SIZE: usize = 4096;
/// i.MX6Q DDR3 physical base address (`1 GiB`: `0x1000_0000..0x5000_0000`).
pub const PHYS_DRAM_BASE: u32 = 0x1000_0000;
/// Exclusive physical end of i.MX6Q 1 GiB DDR3 bank (`0x5000_0000`).
pub const PHYS_DRAM_END: u32 = 0x5000_0000;
/// Page-aligned physical base for Stock IBC ATAGS (`0x1000_0000`, ATAGS at `+0x100`).
pub const PHYS_ATAGS_PAGE: u32 = 0x1000_0000;
/// Byte offset of IBC ATAGS inside Segment 0 (`0x1000_0100`).
pub const ATAGS_PAGE_OFFSET: usize = 0x100;
/// Exact physical address of IBC ATAGS (`0x1000_0100`).
pub const PHYS_ATAGS_ADDR: u32 = PHYS_ATAGS_PAGE + ATAGS_PAGE_OFFSET as u32;
/// Page-aligned physical entry address for the 1128-byte ARMv7 hardware-quiesce shim.
pub const PHYS_SHIM_PAGE: u32 = 0x1000_3000;

/// Stock 3.0.35 `zImage` physical load address (`bank[0].start + 0x8000`).
pub const PHYS_STOCK_ZIMAGE: u32 = 0x1000_8000;
/// Stock 3.0.35 `initrd` physical load address (`bank[0].start + 0x800000`).
pub const PHYS_STOCK_INITRD: u32 = 0x1080_0000;

/// Fast USB Live-CD Linux `zImage || patched_dtb` physical load address (`0x1200_0000`).
/// Satisfies `(0x1200_0000 & 0xF800_0000) == 0x1000_0000` (`CONFIG_AUTO_ZRELADDR`) and leaves
/// `96 MiB` strictly below `lvds_fb0` (`0x1800_0000..0x1830_0000`).
pub const PHYS_LINUX_ZIMAGE: u32 = 0x1200_0000;
/// Reserved `lvds_fb0` framebuffer window (`0x1800_0000..0x1830_0000`) — never overlapped.
pub const PHYS_LVDS_FB0_START: u32 = 0x1800_0000;
pub const PHYS_LVDS_FB0_END: u32 = 0x1830_0000;
/// Patched DTB physical load address passed in `r2` (`0x1B00_0000`, strictly above `lvds_fb0`).
pub const PHYS_LINUX_DTB: u32 = 0x1B00_0000;
/// Optional separate Live-USB `initramfs` physical load address (`0x1C00_0000`, up to `64 MiB`).
pub const PHYS_LINUX_INITRD: u32 = 0x1C00_0000;
/// Reserved `kexec_vault` window (`0x37FF_2000..0x37FF_4000`) — never overlapped.
pub const PHYS_KEXEC_VAULT_START: u32 = 0x37FF_2000;
pub const PHYS_KEXEC_VAULT_END: u32 = 0x37FF_4000;

/// Device-Tree machine type (`~0`) passed in `r1` for modern Linux ARM DT boot.
pub const DT_BOOT_MACH_TYPE: u32 = 0xFFFF_FFFF;
/// Default Mazda Gen-1 `MACH_TYPE_MX6Q_ARM2` passed in `r1` by IBC 1.68.21 (`3837`).
pub const DEFAULT_STOCK_MACH_TYPE: u32 = 0x0000_0efd;
/// Default `ATAG_REVISION` emitted by IBC 1.68.21 (`0x00063000`, i.MX6Q).
pub const DEFAULT_STOCK_ATAG_REVISION: u32 = 0x0006_3000;
/// Default DDR3 bank size (`1 GiB`).
pub const DEFAULT_STOCK_MEM_SIZE_BYTES: u32 = 0x4000_0000;

/// Maximum Stock `zImage` size when `initrd` is loaded at `0x1080_0000` (`8 MiB - 32 KiB`).
pub const MAX_STOCK_ZIMAGE_WITH_INITRD: usize = (PHYS_STOCK_INITRD - PHYS_STOCK_ZIMAGE) as usize;
/// Maximum Stock `zImage` size when no separate `initrd` is loaded (`24 MiB`).
pub const MAX_STOCK_ZIMAGE_SOLO: usize = 24 * 1024 * 1024;
/// Maximum Stock `initrd` size (`32 MiB`).
pub const MAX_STOCK_INITRD_BYTES: usize = 32 * 1024 * 1024;
/// Maximum Live-USB separate `initramfs` size (`64 MiB`, ending at `0x2000_0000`).
pub const MAX_LINUX_INITRD_BYTES: usize = 64 * 1024 * 1024;
/// Maximum Live-USB DTB size (`2 MiB`, strictly below `0x1C00_0000`).
pub const MAX_LINUX_DTB_BYTES: usize = 2 * 1024 * 1024;
/// Maximum Stock ATAG cmdline length (`1024` bytes).
pub const MAX_STOCK_CMDLINE_BYTES: usize = 1024;

/// Kernel command-line loop guard appended to every Live-USB kexec'd kernel.
pub const LIVE_USB_CMDLINE_GUARD: &str = "mzd_boot.live_usb=1";

/// Default path to preserved Stock `ffx00` backup inside the internal OS image.
pub const DEFAULT_STOCK_TOOB_PATH: &str = "/lib/stock/ffx00-stock.bin";
/// Default internal eMMC user-area device node for `PARTITION_ACCESS=0` restore.
pub const DEFAULT_EMMC_USER_DEV: &str = "/dev/mmcblk0";

/// `uapi/linux/kexec.h`: `KEXEC_ARCH_ARM = (40 << 16)`.
pub const KEXEC_ARCH_ARM: usize = 40 << 16;
/// `uapi/linux/reboot.h`: `LINUX_REBOOT_MAGIC1`.
pub const LINUX_REBOOT_MAGIC1: u32 = 0xfee1_dead;
/// `uapi/linux/reboot.h`: `LINUX_REBOOT_MAGIC2`.
pub const LINUX_REBOOT_MAGIC2: u32 = 672_274_793;
/// `uapi/linux/reboot.h`: `LINUX_REBOOT_CMD_KEXEC`.
pub const LINUX_REBOOT_CMD_KEXEC: u32 = 0x4558_4543;

/// Standard ARM ATAG constants (`arch/arm/include/uapi/asm/setup.h`).
pub const ATAG_NONE: u32 = 0x0000_0000;
pub const ATAG_CORE: u32 = 0x5441_0001;
pub const ATAG_MEM: u32 = 0x5441_0002;
pub const ATAG_RAMDISK: u32 = 0x5441_0004;
pub const ATAG_REVISION: u32 = 0x5441_0007;
pub const ATAG_CMDLINE: u32 = 0x5441_0009;
pub const ATAG_INITRD2: u32 = 0x5442_0005;

/// Exact byte length of the ARMv7 MMU-off hardware-quiesce + register-fixup shim
/// (`279` instruction/literal words + `3` parameterized tail words = `1128` bytes).
pub const ARM_SHIM_BYTES: usize = 1128;

/// Verified ARMv7 MMU-off hardware-quiesce + register-fixup shim body.
/// Quiesces WDI, USB VBUS/OTG/H1/PHY, SDMA, uSDHC3, IPU1/2 (+ GPU/VPU), LVDS/UART1,
/// GIC pending IRQs, unmasks GPC_IMR1..4, drains UART2 (`[KS]\r\n`), flushes I-cache,
/// and loads `r0=0`, `r1=mach_type`, `r2=arg_phys`, `pc=entry_phys`.
const ARM_SHIM_BODY_WORDS: [u32; 279] = [
    0xf10c_00c0,
    0xe59f_43f8,
    0xe594_3000,
    0xe383_3502,
    0xe3c3_3102,
    0xe584_3000,
    0xe594_3004,
    0xe383_3502,
    0xe383_3102,
    0xe584_3004,
    0xe59f_43d8,
    0xe594_3000,
    0xe3c3_3902,
    0xe584_3000,
    0xe594_3004,
    0xe383_3902,
    0xe584_3004,
    0xf57f_f04f,
    0xe59f_43bc,
    0xe594_3074,
    0xe59f_23b8,
    0xe183_3002,
    0xe584_3074,
    0xe594_307c,
    0xe383_30c0,
    0xe383_340f,
    0xe584_307c,
    0xe594_3080,
    0xe383_30c3,
    0xe584_3080,
    0xf57f_f04f,
    0xf57f_f06f,
    0xe59f_538c,
    0xe595_3184,
    0xe3c3_3502,
    0xe585_3184,
    0xe595_3384,
    0xe3c3_3502,
    0xe585_3384,
    0xf57f_f04f,
    0xe59f_6370,
    0xe303_3040,
    0xe586_3010,
    0xe586_3020,
    0xf57f_f04f,
    0xe59f_2360,
    0xe596_3010,
    0xe596_1020,
    0xe003_3001,
    0xe313_0102,
    0x1a00_0001,
    0xe252_2001,
    0x1aff_fff8,
    0xe595_3140,
    0xe3c3_3001,
    0xe585_3140,
    0xe595_3340,
    0xe3c3_3001,
    0xe585_3340,
    0xf57f_f04f,
    0xe59f_2328,
    0xe252_2001,
    0x1aff_fffd,
    0xe3a0_3002,
    0xe585_3140,
    0xe585_3340,
    0xf57f_f04f,
    0xe59f_2310,
    0xe595_3140,
    0xe595_1340,
    0xe183_3001,
    0xe313_0002,
    0x0a00_0001,
    0xe252_2001,
    0x1aff_fff8,
    0xe301_3280,
    0xe585_3800,
    0xe585_3804,
    0xe59f_62e8,
    0xe286_7a01,
    0xe3a0_3101,
    0xe586_3038,
    0xe587_3038,
    0xf57f_f04f,
    0xe3a0_3701,
    0xe586_3098,
    0xe587_3098,
    0xf57f_f04f,
    0xe3a0_3102,
    0xe586_3034,
    0xe587_3034,
    0xf57f_f04f,
    0xe59f_52b4,
    0xe3e0_3000,
    0xe585_3008,
    0xe3a0_3000,
    0xe585_300c,
    0xe585_3000,
    0xe585_3038,
    0xe3a0_3001,
    0xe585_3024,
    0xf57f_f04f,
    0xe59f_2284,
    0xe595_3024,
    0xe313_0001,
    0x0a00_0001,
    0xe252_2001,
    0x1aff_fffa,
    0xe59f_5278,
    0xe3a0_3000,
    0xe585_3034,
    0xe585_3038,
    0xe3e0_3000,
    0xe585_3030,
    0xe595_302c,
    0xe383_3401,
    0xe585_302c,
    0xf57f_f04f,
    0xe59f_2244,
    0xe595_302c,
    0xe313_0401,
    0x0a00_0001,
    0xe252_2001,
    0x1aff_fffa,
    0xe3a0_3000,
    0xe585_3034,
    0xe585_3038,
    0xe3e0_3000,
    0xe585_3030,
    0xf57f_f04f,
    0xe59f_5224,
    0xe59f_6224,
    0xe595_3000,
    0xe183_3006,
    0xe585_3000,
    0xf57f_f04f,
    0xe59f_21f4,
    0xe595_3000,
    0xe113_0006,
    0x0a00_0001,
    0xe252_2001,
    0x1aff_fffa,
    0xe59f_61fc,
    0xe596_3000,
    0xe3a0_2c3e,
    0xe113_0002,
    0x0a00_0013,
    0xe594_306c,
    0xe383_340f,
    0xe584_306c,
    0xe594_3074,
    0xe383_3103,
    0xe584_3074,
    0xe594_3080,
    0xe383_3903,
    0xe584_3080,
    0xf57f_f04f,
    0xe595_3000,
    0xe383_3016,
    0xe585_3000,
    0xf57f_f04f,
    0xe59f_2190,
    0xe595_3000,
    0xe313_0016,
    0x0a00_0001,
    0xe252_2001,
    0x1aff_fffa,
    0xe59f_519c,
    0xe595_3000,
    0xe3c3_3601,
    0xe585_3000,
    0xe595_3004,
    0xe383_3601,
    0xe585_3004,
    0xe59f_5184,
    0xe595_3080,
    0xe313_0001,
    0x0a00_0006,
    0xe3a0_3001,
    0xe585_3080,
    0xe3a0_3000,
    0xe585_308c,
    0xe30f_3fff,
    0xe585_3094,
    0xe585_3098,
    0xe59f_515c,
    0xe3a0_3003,
    0xe585_3284,
    0xe3a0_3001,
    0xe585_3920,
    0xf57f_f04f,
    0xe59f_5148,
    0xe3a0_3000,
    0xe585_3000,
    0xe595_1004,
    0xe201_101f,
    0xe281_1001,
    0xe351_0008,
    0x83a0_1008,
    0xe285_6d06,
    0xe285_7d0a,
    0xe3e0_3000,
    0xe486_3004,
    0xe487_3004,
    0xe251_1001,
    0x1aff_fffb,
    0xe59f_5110,
    0xe3a0_3000,
    0xe585_3000,
    0xe59f_5108,
    0xe3a0_3000,
    0xe585_3008,
    0xe585_300c,
    0xe585_3010,
    0xe585_3014,
    0xf57f_f04f,
    0xf57f_f06f,
    0xe59f_70ec,
    0xe597_3080,
    0xe313_0001,
    0x0a00_0011,
    0xe28f_6080,
    0xe3a0_1006,
    0xe59f_20a0,
    0xe597_30b4,
    0xe313_0010,
    0x0a00_0001,
    0xe252_2001,
    0x1aff_fffa,
    0xe4d6_3001,
    0xe587_3040,
    0xe251_1001,
    0x1aff_fff5,
    0xe59f_2070,
    0xe597_3098,
    0xe313_0008,
    0x1a00_0001,
    0xe252_2001,
    0x1aff_fffa,
    0xe3a0_3001,
    0xe587_3080,
    0xe3a0_3000,
    0xe587_308c,
    0xe30f_3fff,
    0xe587_3094,
    0xe587_3098,
    0xf57f_f04f,
    0xe3a0_0000,
    0xee07_0f15,
    0xee07_0fd5,
    0xf57f_f04f,
    0xf57f_f06f,
    0xe59f_1064,
    0xe59f_2064,
    0xe59f_f064,
    0x5d53_4b5b,
    0x0000_0a0d,
    0x020a_4000,
    0x020a_8000,
    0x020c_4000,
    0x0000_0fff,
    0x0218_4000,
    0x020c_8000,
    0x0003_0d40,
    0x0000_c350,
    0x0001_86a0,
    0x020c_9000,
    0x020e_c000,
    0x0219_8000,
    0x020d_8000,
    0x0000_1008,
    0x020c_8140,
    0x020a_c000,
    0x0202_0000,
    0x020e_0000,
    0x00a0_1000,
    0x00a0_0100,
    0x020d_c000,
    0x021e_8000,
];

/// Errors produced while planning or executing kexec / Live-USB override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KexecError {
    InvalidInput(String),
    IntegrityMismatch(String),
    Io(String),
    Syscall(String),
    UnsupportedHost(String),
    Cancelled,
}

impl fmt::Display for KexecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(s) => write!(f, "invalid kexec input: {s}"),
            Self::IntegrityMismatch(s) => write!(f, "kexec integrity check failed: {s}"),
            Self::Io(s) => write!(f, "kexec I/O error: {s}"),
            Self::Syscall(s) => write!(f, "kexec syscall failed: {s}"),
            Self::UnsupportedHost(s) => write!(f, "unsupported host: {s}"),
            Self::Cancelled => write!(f, "kexec verification cancelled"),
        }
    }
}

impl std::error::Error for KexecError {}

/// One validated, page-aligned `SYS_kexec_load` segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KexecSegmentSpec {
    pub name: &'static str,
    pub phys_addr: u32,
    pub mem_size: usize,
    pub data: Vec<u8>,
}

/// Target boot mode of a [`KexecPlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KexecTarget {
    LinuxDeviceTree,
    StockAtags,
}

/// Fully validated, page-aligned, non-overlapping ARMv7 kexec load plan.
#[derive(Debug, Clone)]
pub struct KexecPlan {
    pub target: KexecTarget,
    pub entry_phys: u32,
    pub arch_flags: usize,
    pub mach_type: u32,
    pub arg_phys: u32,
    pub kernel_phys: u32,
    pub kernel_sha256: Digest,
    pub dtb_sha256: Option<Digest>,
    pub initrd_sha256: Option<Digest>,
    pub segments: Vec<KexecSegmentSpec>,
}

/// Round `len` up to the next 4 KiB page boundary (`None` on overflow).
pub const fn align_up_page(len: usize) -> Option<usize> {
    match len.checked_add(KEXEC_PAGE_SIZE - 1) {
        Some(v) => Some(v & !(KEXEC_PAGE_SIZE - 1)),
        None => None,
    }
}

/// Build the verified 1128-byte ARMv7 MMU-off hardware-quiesce + register-fixup shim.
pub fn build_arm_kexec_shim(
    mach_type: u32,
    arg_phys: u32,
    entry_phys: u32,
) -> [u8; ARM_SHIM_BYTES] {
    debug_assert_eq!((ARM_SHIM_BODY_WORDS.len() + 3) * 4, ARM_SHIM_BYTES);
    let mut out = [0u8; ARM_SHIM_BYTES];
    for (idx, word) in ARM_SHIM_BODY_WORDS.iter().enumerate() {
        out[idx * 4..idx * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    let tail_off = ARM_SHIM_BODY_WORDS.len() * 4;
    out[tail_off..tail_off + 4].copy_from_slice(&mach_type.to_le_bytes());
    out[tail_off + 4..tail_off + 8].copy_from_slice(&arg_phys.to_le_bytes());
    out[tail_off + 8..tail_off + 12].copy_from_slice(&entry_phys.to_le_bytes());
    out
}

/// Build the 4 KiB Segment-0 page containing exact IBC 1.68.21 ATAGS at offset `0x100`.
pub fn build_ibc_atags_page(
    revision: u32,
    mem_size_bytes: u32,
    initrd: Option<(u32, u32)>,
    cmdline: &str,
) -> Result<Vec<u8>, KexecError> {
    if mem_size_bytes < 64 * 1024 * 1024 || mem_size_bytes % (1024 * 1024) != 0 {
        return Err(KexecError::InvalidInput(format!(
            "invalid mem_size_bytes 0x{mem_size_bytes:08x}"
        )));
    }
    if cmdline.len() > MAX_STOCK_CMDLINE_BYTES {
        return Err(KexecError::InvalidInput(format!(
            "cmdline too long ({} bytes > {MAX_STOCK_CMDLINE_BYTES})",
            cmdline.len()
        )));
    }
    if cmdline.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return Err(KexecError::InvalidInput(
            "cmdline must contain only printable ASCII without NUL bytes".to_string(),
        ));
    }

    let mut page = vec![0u8; KEXEC_PAGE_SIZE];
    let mut pos = ATAGS_PAGE_OFFSET;

    fn push_u32(page: &mut [u8], pos: &mut usize, val: u32) -> Result<(), KexecError> {
        if *pos + 4 > page.len() {
            return Err(KexecError::InvalidInput(
                "ATAGS payload overflows 4 KiB page".to_string(),
            ));
        }
        page[*pos..*pos + 4].copy_from_slice(&val.to_le_bytes());
        *pos += 4;
        Ok(())
    }

    // ATAG_CORE (5 words)
    push_u32(&mut page, &mut pos, 5)?;
    push_u32(&mut page, &mut pos, ATAG_CORE)?;
    push_u32(&mut page, &mut pos, 0)?;
    push_u32(&mut page, &mut pos, KEXEC_PAGE_SIZE as u32)?;
    push_u32(&mut page, &mut pos, 0)?;

    // ATAG_REVISION (3 words)
    push_u32(&mut page, &mut pos, 3)?;
    push_u32(&mut page, &mut pos, ATAG_REVISION)?;
    push_u32(&mut page, &mut pos, revision)?;

    // ATAG_MEM (4 words)
    push_u32(&mut page, &mut pos, 4)?;
    push_u32(&mut page, &mut pos, ATAG_MEM)?;
    push_u32(&mut page, &mut pos, mem_size_bytes)?;
    push_u32(&mut page, &mut pos, PHYS_DRAM_BASE)?;

    // ATAG_RAMDISK (5 words)
    push_u32(&mut page, &mut pos, 5)?;
    push_u32(&mut page, &mut pos, ATAG_RAMDISK)?;
    push_u32(&mut page, &mut pos, 0)?;
    push_u32(&mut page, &mut pos, KEXEC_PAGE_SIZE as u32)?;
    push_u32(&mut page, &mut pos, 0)?;

    // ATAG_INITRD2 (4 words)
    let (initrd_start, initrd_size) = initrd.unwrap_or((0, 0));
    push_u32(&mut page, &mut pos, 4)?;
    push_u32(&mut page, &mut pos, ATAG_INITRD2)?;
    push_u32(&mut page, &mut pos, initrd_start)?;
    push_u32(&mut page, &mut pos, initrd_size)?;

    if !cmdline.is_empty() {
        let raw_len = cmdline.len() + 1;
        let padded_len = (raw_len + 3) & !3;
        let words = 2 + (padded_len / 4);
        push_u32(&mut page, &mut pos, words as u32)?;
        push_u32(&mut page, &mut pos, ATAG_CMDLINE)?;
        if pos + padded_len > page.len() {
            return Err(KexecError::InvalidInput(
                "ATAG_CMDLINE overflows 4 KiB page".to_string(),
            ));
        }
        page[pos..pos + cmdline.len()].copy_from_slice(cmdline.as_bytes());
        pos += padded_len;
    }

    // ATAG_NONE
    push_u32(&mut page, &mut pos, 0)?;
    push_u32(&mut page, &mut pos, ATAG_NONE)?;
    Ok(page)
}

/// Validate every `kernel/kexec_core.c` invariant + reserved carveout exclusion.
pub fn validate_kexec_segments(segments: &[KexecSegmentSpec]) -> Result<(), KexecError> {
    if segments.is_empty() || segments.len() > 16 {
        return Err(KexecError::InvalidInput(format!(
            "invalid kexec segment count {} (must be 1..=16)",
            segments.len()
        )));
    }
    for (idx, seg) in segments.iter().enumerate() {
        if (seg.phys_addr as usize) % KEXEC_PAGE_SIZE != 0
            || seg.mem_size % KEXEC_PAGE_SIZE != 0
            || seg.mem_size == 0
            || seg.data.len() > seg.mem_size
        {
            return Err(KexecError::InvalidInput(format!(
                "segment {} ({}) violates page alignment or bufsz<=memsz: phys=0x{:08x} bufsz={} memsz={}",
                idx,
                seg.name,
                seg.phys_addr,
                seg.data.len(),
                seg.mem_size
            )));
        }
        let mstart = u64::from(seg.phys_addr);
        let mend = mstart
            .checked_add(seg.mem_size as u64)
            .ok_or_else(|| KexecError::InvalidInput("segment end overflow".to_string()))?;

        // Enforce i.MX6Q 1 GiB DDR3 bounds [0x1000_0000..0x5000_0000).
        if mstart < u64::from(PHYS_DRAM_BASE) || mend > u64::from(PHYS_DRAM_END) {
            return Err(KexecError::InvalidInput(format!(
                "segment {} [0x{:08x}..0x{:08x}) outside i.MX6Q DDR3 [0x{:08x}..0x{:08x})",
                seg.name, mstart, mend, PHYS_DRAM_BASE, PHYS_DRAM_END
            )));
        }

        // Refuse any overlap with reserved lvds_fb0 or kexec_vault carveouts.
        for (rname, rstart, rend) in [
            (
                "lvds_fb0",
                u64::from(PHYS_LVDS_FB0_START),
                u64::from(PHYS_LVDS_FB0_END),
            ),
            (
                "kexec_vault",
                u64::from(PHYS_KEXEC_VAULT_START),
                u64::from(PHYS_KEXEC_VAULT_END),
            ),
        ] {
            if mend > rstart && mstart < rend {
                return Err(KexecError::InvalidInput(format!(
                    "segment {} [0x{:08x}..0x{:08x}) overlaps reserved {rname} [0x{:08x}..0x{:08x})",
                    seg.name, mstart, mend, rstart, rend
                )));
            }
        }

        for prev in &segments[..idx] {
            let pstart = u64::from(prev.phys_addr);
            let pend = pstart + prev.mem_size as u64;
            if mend > pstart && mstart < pend {
                return Err(KexecError::InvalidInput(format!(
                    "kexec segment overlap between {} [0x{:08x}..0x{:08x}) and {} [0x{:08x}..0x{:08x})",
                    prev.name, pstart, pend, seg.name, mstart, mend
                )));
            }
        }
    }
    Ok(())
}

/// Plan a Linux-to-Linux ARMv7 DT `SYS_kexec_load` (Fast USB Live-CD Dev Boot).
///
/// Stages the hardware-quiesce shim at `0x1000_3000`, `zImage || patched_dtb` at
/// `0x1200_0000`, `patched_dtb` at `0x1B00_0000` (passed in `r2`), and optional
/// separate `initramfs` at `0x1C00_0000`.
pub fn plan_linux_kexec(
    spliced_zimage: Vec<u8>,
    patched_dtb: Vec<u8>,
    initramfs: Option<Vec<u8>>,
) -> Result<KexecPlan, KexecError> {
    validate_zimage_header(&spliced_zimage)
        .map_err(|e| KexecError::InvalidInput(format!("Live-USB zImage: {e}")))?;
    if spliced_zimage.len() > MAX_ZIMAGE_BYTES {
        return Err(KexecError::InvalidInput(format!(
            "spliced zImage {} bytes exceeds {} ceiling",
            spliced_zimage.len(),
            MAX_ZIMAGE_BYTES
        )));
    }
    if patched_dtb.len() < 40 || patched_dtb.len() > MAX_LINUX_DTB_BYTES {
        return Err(KexecError::InvalidInput(format!(
            "patched DTB {} bytes outside [40, {MAX_LINUX_DTB_BYTES}]",
            patched_dtb.len()
        )));
    }

    let kernel_sha256 = Sha256::hash_bytes(&spliced_zimage);
    let dtb_sha256 = Sha256::hash_bytes(&patched_dtb);
    let shim = build_arm_kexec_shim(DT_BOOT_MACH_TYPE, PHYS_LINUX_DTB, PHYS_LINUX_ZIMAGE);

    let zimage_memsz = align_up_page(spliced_zimage.len())
        .ok_or_else(|| KexecError::InvalidInput("zImage memsz overflow".to_string()))?;
    let dtb_memsz = align_up_page(patched_dtb.len())
        .ok_or_else(|| KexecError::InvalidInput("DTB memsz overflow".to_string()))?;

    let mut segments = vec![
        KexecSegmentSpec {
            name: "arm-kexec-shim",
            phys_addr: PHYS_SHIM_PAGE,
            mem_size: KEXEC_PAGE_SIZE,
            data: shim.to_vec(),
        },
        KexecSegmentSpec {
            name: "live-zimage-dtb",
            phys_addr: PHYS_LINUX_ZIMAGE,
            mem_size: zimage_memsz,
            data: spliced_zimage,
        },
        KexecSegmentSpec {
            name: "live-dtb",
            phys_addr: PHYS_LINUX_DTB,
            mem_size: dtb_memsz,
            data: patched_dtb,
        },
    ];

    let initrd_sha256 = match initramfs {
        Some(buf) => {
            if buf.is_empty() || buf.len() > MAX_LINUX_INITRD_BYTES {
                return Err(KexecError::InvalidInput(format!(
                    "Live-USB initramfs {} bytes outside [1, {MAX_LINUX_INITRD_BYTES}]",
                    buf.len()
                )));
            }
            let digest = Sha256::hash_bytes(&buf);
            let mem_size = align_up_page(buf.len())
                .ok_or_else(|| KexecError::InvalidInput("initramfs memsz overflow".to_string()))?;
            segments.push(KexecSegmentSpec {
                name: "live-initramfs",
                phys_addr: PHYS_LINUX_INITRD,
                mem_size,
                data: buf,
            });
            Some(digest)
        }
        None => None,
    };

    validate_kexec_segments(&segments)?;
    Ok(KexecPlan {
        target: KexecTarget::LinuxDeviceTree,
        entry_phys: PHYS_SHIM_PAGE,
        arch_flags: KEXEC_ARCH_ARM,
        mach_type: DT_BOOT_MACH_TYPE,
        arg_phys: PHYS_LINUX_DTB,
        kernel_phys: PHYS_LINUX_ZIMAGE,
        kernel_sha256,
        dtb_sha256: Some(dtb_sha256),
        initrd_sha256,
        segments,
    })
}

/// Plan a Linux-to-Stock-3.0.35 ATAGS `SYS_kexec_load` from extracted `"TOOB"` payloads.
pub fn plan_stock_kexec(
    zimage: Vec<u8>,
    initrd: Option<Vec<u8>>,
    cmdline: &str,
) -> Result<KexecPlan, KexecError> {
    if zimage.len() < MIN_ZIMAGE_BYTES {
        return Err(KexecError::InvalidInput(format!(
            "Stock zImage too small ({} bytes)",
            zimage.len()
        )));
    }
    validate_zimage_header(&zimage)
        .map_err(|e| KexecError::InvalidInput(format!("Stock zImage: {e}")))?;

    let zimage_max = if initrd.is_some() {
        MAX_STOCK_ZIMAGE_WITH_INITRD
    } else {
        MAX_STOCK_ZIMAGE_SOLO
    };
    if zimage.len() > zimage_max {
        return Err(KexecError::InvalidInput(format!(
            "Stock zImage {} bytes exceeds ceiling {zimage_max}",
            zimage.len()
        )));
    }

    let kernel_sha256 = Sha256::hash_bytes(&zimage);
    let (initrd_spec, initrd_atag, initrd_sha256) = match initrd {
        Some(buf) => {
            if buf.is_empty() || buf.len() > MAX_STOCK_INITRD_BYTES {
                return Err(KexecError::InvalidInput(format!(
                    "Stock initrd {} bytes outside [1, {MAX_STOCK_INITRD_BYTES}]",
                    buf.len()
                )));
            }
            let digest = Sha256::hash_bytes(&buf);
            let mem_size = align_up_page(buf.len())
                .ok_or_else(|| KexecError::InvalidInput("Stock initrd overflow".to_string()))?;
            let atag_sz = u32::try_from(buf.len())
                .map_err(|_| KexecError::InvalidInput("Stock initrd > u32".to_string()))?;
            (
                Some(KexecSegmentSpec {
                    name: "stock-initrd",
                    phys_addr: PHYS_STOCK_INITRD,
                    mem_size,
                    data: buf,
                }),
                Some((PHYS_STOCK_INITRD, atag_sz)),
                Some(digest),
            )
        }
        None => (None, None, None),
    };

    let atags_page = build_ibc_atags_page(
        DEFAULT_STOCK_ATAG_REVISION,
        DEFAULT_STOCK_MEM_SIZE_BYTES,
        initrd_atag,
        cmdline,
    )?;
    let shim = build_arm_kexec_shim(DEFAULT_STOCK_MACH_TYPE, PHYS_ATAGS_ADDR, PHYS_STOCK_ZIMAGE);
    let zimage_memsz = align_up_page(zimage.len())
        .ok_or_else(|| KexecError::InvalidInput("Stock zImage overflow".to_string()))?;

    let mut segments = vec![
        KexecSegmentSpec {
            name: "ibc-atags",
            phys_addr: PHYS_ATAGS_PAGE,
            mem_size: KEXEC_PAGE_SIZE,
            data: atags_page,
        },
        KexecSegmentSpec {
            name: "arm-kexec-shim",
            phys_addr: PHYS_SHIM_PAGE,
            mem_size: KEXEC_PAGE_SIZE,
            data: shim.to_vec(),
        },
        KexecSegmentSpec {
            name: "stock-zimage",
            phys_addr: PHYS_STOCK_ZIMAGE,
            mem_size: zimage_memsz,
            data: zimage,
        },
    ];
    if let Some(ird) = initrd_spec {
        segments.push(ird);
    }
    validate_kexec_segments(&segments)?;

    Ok(KexecPlan {
        target: KexecTarget::StockAtags,
        entry_phys: PHYS_SHIM_PAGE,
        arch_flags: KEXEC_ARCH_ARM,
        mach_type: DEFAULT_STOCK_MACH_TYPE,
        arg_phys: PHYS_ATAGS_ADDR,
        kernel_phys: PHYS_STOCK_ZIMAGE,
        kernel_sha256,
        dtb_sha256: None,
        initrd_sha256,
        segments,
    })
}

/// Plan Stock Mazda 3.0.35 kexec directly from a preserved factory `ffx00` backup image.
pub fn plan_stock_kexec_from_toob_file(toob_path: &Path) -> Result<KexecPlan, KexecError> {
    let extracted = extract_stock_from_toob_image(toob_path)
        .map_err(|e| KexecError::InvalidInput(format!("extract Stock TOOB: {e}")))?;
    plan_stock_kexec(extracted.zimage, extracted.initrd, &extracted.cmdline)
}

/// Check whether a `/proc/cmdline` string contains an exact whitespace-separated token.
pub fn cmdline_has_token(cmdline: &str, token: &str) -> bool {
    cmdline.split_whitespace().any(|t| t == token)
}

/// Strict removable USB block-device basename filter (`sda`, `sda1`, `sdb1`, ...).
/// Rejects every internal eMMC/SPI/MTD/loop/RAM/virtual device name.
pub fn is_removable_usb_block_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() < 3 || bytes[0] != b's' || bytes[1] != b'd' {
        return false;
    }
    if !bytes[2].is_ascii_lowercase() {
        return false;
    }
    if bytes.len() == 3 {
        return true;
    }
    bytes[3..].iter().all(|b| b.is_ascii_digit())
}

/// Return the parent whole-disk name for a removable USB device (`"sda1"` -> `"sda"`).
pub fn usb_parent_disk_name(name: &str) -> Option<&str> {
    if !is_removable_usb_block_name(name) {
        return None;
    }
    Some(&name[..3])
}

/// Parse a GPIO value (`"0"` / `"1"`) with configured polarity (`active_low`).
pub fn parse_gpio_value(raw: &str, active_low: bool) -> Result<bool, KexecError> {
    match raw.trim() {
        "0" => Ok(active_low),
        "1" => Ok(!active_low),
        other => Err(KexecError::InvalidInput(format!(
            "unexpected GPIO value {other:?} (expected '0' or '1')"
        ))),
    }
}

/// Probe Reverse gear state (FMVSS 111 interlock).
pub fn probe_reverse_engaged(
    explicit_gpio_path: Option<&Path>,
    explicit_active_low: Option<bool>,
) -> Result<bool, KexecError> {
    if let Some(path) = explicit_gpio_path {
        return read_gpio_with_polarity(path, explicit_active_low, false);
    }

    // 1. Optional runtime state file published by guest userspace (active-HIGH, fail-closed on garbage).
    for candidate in [
        "/run/mzd-boot/reverse-active",
        "/run/greenlight/reverse-active",
    ] {
        let run_rev = Path::new(candidate);
        if run_rev.exists() {
            let raw = read_virtual_file_bounded(run_rev, 64)
                .map_err(|e| KexecError::Io(format!("read {}: {e}", run_rev.display())))?;
            let s = std::str::from_utf8(&raw).map_err(|e| {
                KexecError::InvalidInput(format!("non-UTF-8 {}: {e}", run_rev.display()))
            })?;
            return match s.trim() {
                "1" | "true" | "TRUE" | "on" | "ON" => Ok(true),
                "0" | "false" | "FALSE" | "off" | "OFF" => Ok(false),
                other => Err(KexecError::InvalidInput(format!(
                    "unexpected Reverse state {other:?} in {}",
                    run_rev.display()
                ))),
            };
        }
    }

    // 2. Stock / Linux sysfs Reverse GPIO nodes (auto-detect sibling active_low!).
    for (candidate, default_active_low) in [
        ("/sys/class/gpio/Reverse/value", true),
        ("/sys/class/gpio/gpio43/value", false),
    ] {
        let p = Path::new(candidate);
        if p.exists() {
            return read_gpio_with_polarity(p, explicit_active_low, default_active_low);
        }
    }
    Ok(false)
}

fn read_gpio_with_polarity(
    value_path: &Path,
    explicit_active_low: Option<bool>,
    default_active_low: bool,
) -> Result<bool, KexecError> {
    let raw_bytes = read_virtual_file_bounded(value_path, 64)
        .map_err(|e| KexecError::Io(format!("read Reverse GPIO {}: {e}", value_path.display())))?;
    let raw = std::str::from_utf8(&raw_bytes).map_err(|e| {
        KexecError::InvalidInput(format!(
            "non-UTF-8 Reverse GPIO {}: {e}",
            value_path.display()
        ))
    })?;

    let active_low = match explicit_active_low {
        Some(v) => v,
        None => match value_path.parent().map(|d| d.join("active_low")) {
            Some(al_path) => match fs::symlink_metadata(&al_path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => default_active_low,
                Err(e) => {
                    return Err(KexecError::Io(format!(
                        "lstat sibling active_low {}: {e}",
                        al_path.display()
                    )));
                }
                Ok(_) => {
                    let b = read_virtual_file_bounded(&al_path, 32).map_err(|e| {
                        KexecError::Io(format!(
                            "read sibling active_low {}: {e}",
                            al_path.display()
                        ))
                    })?;
                    let s = std::str::from_utf8(&b).map_err(|e| {
                        KexecError::InvalidInput(format!(
                            "non-UTF-8 sibling active_low {}: {e}",
                            al_path.display()
                        ))
                    })?;
                    match s.trim() {
                        "1" => true,
                        "0" => false,
                        other => {
                            return Err(KexecError::InvalidInput(format!(
                                "unexpected sibling active_low {other:?} in {} (expected '0' or '1')",
                                al_path.display()
                            )));
                        }
                    }
                }
            },
            None => default_active_low,
        },
    };
    parse_gpio_value(raw, active_low)
}

/// Resolve a relative path strictly beneath `root`, verifying NO path component is a symlink.
fn resolve_artifact_under_root(root: &Path, rel: &Path) -> Result<PathBuf, KexecError> {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                let meta = fs::symlink_metadata(&cur)
                    .map_err(|e| KexecError::Io(format!("lstat {}: {e}", cur.display())))?;
                if meta.file_type().is_symlink() {
                    return Err(KexecError::InvalidInput(format!(
                        "refusing symlink in Live-USB artifact path: {}",
                        cur.display()
                    )));
                }
            }
            _ => {
                return Err(KexecError::InvalidInput(format!(
                    "refusing non-relative Live-USB artifact path: {}",
                    rel.display()
                )));
            }
        }
    }
    Ok(cur)
}

/// Read a relative path strictly beneath `root`, verifying NO path component is a symlink.
fn read_artifact_under_root(
    root: &Path,
    rel: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, KexecError> {
    let cur = resolve_artifact_under_root(root, rel)?;
    read_regular_bounded(&cur, max_bytes)
        .map_err(|e| KexecError::Io(format!("read Live-USB artifact {}: {e}", cur.display())))
}

fn read_artifact_under_root_cancellable(
    root: &Path,
    rel: &Path,
    max_bytes: u64,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, KexecError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    let cur = resolve_artifact_under_root(root, rel)?;
    match read_regular_bounded_cancellable(&cur, max_bytes, cancel)
        .map_err(|e| KexecError::Io(format!("read Live-USB artifact {}: {e}", cur.display())))?
    {
        Some(bytes) => Ok(bytes),
        None => Err(KexecError::Cancelled),
    }
}

fn stream_hash_artifact_under_root_cancellable(
    root: &Path,
    rel: &Path,
    max_bytes: u64,
    cancel: &AtomicBool,
) -> Result<StreamedArtifactHash, KexecError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    let cur = resolve_artifact_under_root(root, rel)?;
    match stream_hash_regular_bounded_cancellable(&cur, max_bytes, cancel)
        .map_err(|e| KexecError::Io(format!("read Live-USB artifact {}: {e}", cur.display())))?
    {
        Some(info) => Ok(info),
        None => Err(KexecError::Cancelled),
    }
}

/// Check whether a non-symlink regular file exists directly inside `dir`.
fn has_regular_marker(dir: &Path, filename: &str) -> bool {
    let path = dir.join(filename);
    match fs::symlink_metadata(&path) {
        Ok(m) => m.file_type().is_file(),
        Err(_) => false,
    }
}

/// Check host-level Stock escape flags (plus Linux `EVIOCGKEY` Back key when enabled).
pub fn is_escape_hatch_triggered(extra_flags: &[PathBuf], probe_evdev: bool) -> bool {
    let default_flags = [
        "/tmp/mzd-boot-escape-stock",
        "/run/mzd-boot-escape-stock",
        "/tmp/mzd-escape-hatch",
        "/run/mzd-escape-hatch",
        "/tmp/greenlight-escape-hatch",
        "/run/greenlight-escape-hatch",
    ];
    for p in default_flags {
        if fs::symlink_metadata(p)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false)
        {
            return true;
        }
    }
    for p in extra_flags {
        if fs::symlink_metadata(p)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false)
        {
            return true;
        }
    }
    probe_evdev && linux_evdev_back_pressed()
}

/// Options controlling [`run_live_usb_override`].
#[derive(Debug, Clone)]
pub struct LiveUsbOptions {
    /// Explicit mounted USB directory (skips block-device scanning when set).
    pub usb_dir: Option<PathBuf>,
    /// Scan removable `/dev/sd[a-z][0-9]*` block devices when `usb_dir` is `None`.
    pub scan_dev: bool,
    /// Maximum polling time in milliseconds while waiting for a USB stick to enumerate.
    pub poll_ms: u64,
    /// Path to `/proc/cmdline` (injectable for deterministic tests).
    pub cmdline_path: PathBuf,
    /// Path to preserved Stock `ffx00` backup image for `boot-stock` / `hold-back` escape.
    pub stock_toob_path: PathBuf,
    /// Optional explicit Reverse GPIO path (injectable for tests).
    pub reverse_gpio_path: Option<PathBuf>,
    /// Optional explicit Reverse GPIO polarity override.
    pub reverse_active_low: Option<bool>,
    /// Optional extra escape-hatch flag paths (for testing `hold-back`).
    pub extra_escape_flags: Vec<PathBuf>,
    /// Probe `/dev/input/event*` via `EVIOCGKEY` on Linux for Commander Back button.
    pub probe_evdev: bool,
    /// Stage & validate everything without calling `SYS_kexec_load` or `reboot`.
    pub dry_run: bool,
    /// Call `SYS_kexec_load` without calling `reboot(KEXEC)` (for diagnostics).
    pub load_only: bool,
}

impl Default for LiveUsbOptions {
    fn default() -> Self {
        Self {
            usb_dir: None,
            scan_dev: false,
            poll_ms: 0,
            cmdline_path: PathBuf::from("/proc/cmdline"),
            stock_toob_path: PathBuf::from(DEFAULT_STOCK_TOOB_PATH),
            reverse_gpio_path: None,
            reverse_active_low: None,
            extra_escape_flags: Vec::new(),
            probe_evdev: true,
            dry_run: false,
            load_only: false,
        }
    }
}

/// Outcome of [`run_live_usb_override`].
#[derive(Debug)]
pub enum LiveUsbOutcome {
    /// Already booted from a Live-USB kernel (`mzd_boot.live_usb=1` present) — no-op.
    AlreadyLiveUsb,
    /// No valid Live-USB stick found within the poll window — continue normal internal boot.
    NoUsbFound,
    /// USB stick contains `skip-once` marker — skipped Live-USB boot cleanly.
    SkippedOnce { source: String },
    /// Reverse gear is engaged (`defer_on_reverse = true`) — refused kexec to protect camera.
    DeferredOnReverse { source: String },
    /// Escape hatch (`hold-back` or USB `boot-stock`) planned/executed Stock 3.0.35 kexec.
    StockEscape {
        reason: String,
        plan: Box<KexecPlan>,
    },
    /// Escape hatch asserted, but no Stock `ffx00` backup image was present — refused Live-USB.
    EscapeWithoutStock { reason: String },
    /// Validated Live-USB kexec plan ready (returned on `dry_run`, `load_only`, or mock transport).
    LiveUsbReady {
        source: String,
        manifest: Box<LiveUsbManifest>,
        plan: Box<KexecPlan>,
    },
}

/// Testable boundary for `SYS_kexec_load` + `sync()` + eMMC `PARTITION_ACCESS=0` + `reboot(KEXEC)`.
pub trait KexecTransport {
    fn kexec_load(&mut self, plan: &KexecPlan) -> Result<(), KexecError>;
    fn sync_fs(&mut self);
    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecError>;
    fn reboot_kexec(&mut self) -> Result<(), KexecError>;
}

/// Execute a validated [`KexecPlan`] through `transport`.
pub fn execute_kexec_plan(
    plan: &KexecPlan,
    transport: &mut dyn KexecTransport,
    load_only: bool,
) -> Result<(), KexecError> {
    validate_kexec_segments(&plan.segments)?;
    transport.sync_fs();
    transport.kexec_load(plan)?;
    if !load_only {
        transport.sync_fs();
        transport.prepare_emmc_user_area()?;
        transport.reboot_kexec()?;
    }
    Ok(())
}

/// Verify and load all artifacts referenced by `cmu-boot.toml` inside `usb_root`, returning
/// either a Stock escape trigger, `skip-once`, or verified `(manifest, zimage, dtb, initramfs)`.
enum InspectedUsb {
    NotLiveUsb,
    BootStockMarker,
    SkipOnceMarker,
    Verified(Box<VerifiedUsbPayload>),
}

struct VerifiedUsbPayload {
    manifest: LiveUsbManifest,
    kernel: Vec<u8>,
    dtb: Vec<u8>,
    initramfs: Option<Vec<u8>>,
}

fn inspect_and_verify_usb_dir(usb_root: &Path) -> Result<InspectedUsb, KexecError> {
    // Escape marker ALWAYS takes priority over cmu-boot.toml!
    if has_regular_marker(usb_root, "boot-stock")
        || has_regular_marker(usb_root, "greenlight-boot-stock")
    {
        return Ok(InspectedUsb::BootStockMarker);
    }

    let manifest_path = usb_root.join("cmu-boot.toml");
    let manifest_meta = match fs::symlink_metadata(&manifest_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(InspectedUsb::NotLiveUsb),
        Err(e) => {
            return Err(KexecError::Io(format!(
                "lstat {}: {e}",
                manifest_path.display()
            )));
        }
    };
    if !manifest_meta.file_type().is_file() {
        return Err(KexecError::InvalidInput(format!(
            "{} is not a regular file",
            manifest_path.display()
        )));
    }

    if has_regular_marker(usb_root, "skip-once") {
        return Ok(InspectedUsb::SkipOnceMarker);
    }

    let manifest_bytes = read_regular_bounded(&manifest_path, MAX_MANIFEST_BYTES)
        .map_err(|e| KexecError::Io(format!("read cmu-boot.toml: {e}")))?;
    let manifest_str = std::str::from_utf8(&manifest_bytes)
        .map_err(|e| KexecError::InvalidInput(format!("cmu-boot.toml is not valid UTF-8: {e}")))?;
    let manifest = parse_manifest(manifest_str)
        .map_err(|e| KexecError::InvalidInput(format!("invalid cmu-boot.toml: {e}")))?;

    let kernel = read_artifact_under_root(usb_root, &manifest.kernel, MAX_ZIMAGE_BYTES as u64)?;
    let actual_k = Sha256::hash_bytes(&kernel);
    if actual_k != manifest.kernel_sha256 {
        return Err(KexecError::IntegrityMismatch(format!(
            "Live-USB kernel SHA-256 mismatch: got {actual_k}, expected {}",
            manifest.kernel_sha256
        )));
    }

    let dtb = read_artifact_under_root(usb_root, &manifest.dtb, MAX_LINUX_DTB_BYTES as u64)?;
    let actual_d = Sha256::hash_bytes(&dtb);
    if actual_d != manifest.dtb_sha256 {
        return Err(KexecError::IntegrityMismatch(format!(
            "Live-USB dtb SHA-256 mismatch: got {actual_d}, expected {}",
            manifest.dtb_sha256
        )));
    }

    let initramfs = match (&manifest.initramfs, &manifest.initramfs_sha256) {
        (Some(rel), Some(expected)) => {
            let buf = read_artifact_under_root(usb_root, rel, MAX_LINUX_INITRD_BYTES as u64)?;
            let actual_i = Sha256::hash_bytes(&buf);
            if actual_i != *expected {
                return Err(KexecError::IntegrityMismatch(format!(
                    "Live-USB initramfs SHA-256 mismatch: got {actual_i}, expected {expected}"
                )));
            }
            Some(buf)
        }
        _ => None,
    };

    Ok(InspectedUsb::Verified(Box::new(VerifiedUsbPayload {
        manifest,
        kernel,
        dtb,
        initramfs,
    })))
}

fn trigger_stock_escape(
    reason: String,
    opts: &LiveUsbOptions,
    transport: &mut dyn KexecTransport,
) -> Result<LiveUsbOutcome, KexecError> {
    if !opts.stock_toob_path.exists() {
        return Ok(LiveUsbOutcome::EscapeWithoutStock { reason });
    }
    let plan = plan_stock_kexec_from_toob_file(&opts.stock_toob_path)?;
    if !opts.dry_run {
        execute_kexec_plan(&plan, transport, opts.load_only)?;
    }
    Ok(LiveUsbOutcome::StockEscape {
        reason,
        plan: Box::new(plan),
    })
}

/// Maximum bounded size for an optional Stock 3.0.35 `kexec_module` (`.ko`, 16 MiB).
const MAX_KEXEC_MODULE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_STAGE2_OVERLAY_BYTES: u64 = 12 * 1024 * 1024;

/// Validate gzip (`1f 8b`), zstd (`28 b5 2f fd`), Linux LZ4-legacy (`02 21 4c 18`),
/// or SVR4 newc/crc CPIO (`070701`/`070702`) magic via single-source `SlotInitramfsFormat`.
fn has_valid_initramfs_magic(buf: &[u8], allow_modern_compression: bool) -> bool {
    match mzd_boot_layout::SlotInitramfsFormat::classify_magic(buf) {
        Some(fmt) => allow_modern_compression || fmt.is_stock_3_0_35_compatible(),
        None => false,
    }
}

/// Verified read-only summary of an OS-agnostic `cmu-boot.toml` bundle directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBundleReport {
    pub schema: u32,
    pub id: Option<String>,
    pub name: String,
    pub version: Option<String>,
    pub display_name: String,
    pub board: String,
    pub kexec_module_path: Option<PathBuf>,
    pub kexec_module_bytes: Option<usize>,
    pub kexec_module_sha256: Option<String>,
    pub kernel_path: PathBuf,
    pub kernel_bytes: usize,
    pub kernel_sha256: String,
    pub dtb_path: PathBuf,
    pub dtb_bytes: usize,
    pub dtb_sha256: String,
    pub dtb_bootargs: Option<String>,
    pub initramfs_path: Option<PathBuf>,
    pub initramfs_bytes: Option<usize>,
    pub initramfs_sha256: Option<String>,
    pub stage1_bin_path: Option<PathBuf>,
    pub stage1_bin_bytes: Option<usize>,
    pub stage1_bin_sha256: Option<String>,
    pub stage1_version: Option<String>,
    pub stage2_overlay_path: Option<PathBuf>,
    pub stage2_overlay_bytes: Option<usize>,
    pub stage2_overlay_sha256: Option<String>,
    pub slot_initramfs_path: Option<PathBuf>,
    pub slot_initramfs_bytes: Option<usize>,
    pub slot_initramfs_sha256: Option<String>,
    pub mzd_boot_version: Option<String>,
    pub mzd_boot_payload_sha256: Option<String>,
    pub rootfs_tar_sha256: Option<String>,
    pub cmdline: Option<String>,
    pub max_unsettled_boots: u32,
    pub defer_on_reverse: bool,
    pub escape_hatch: String,
}

fn lookup_bundle_sha256sums_entry(boot_dir: &Path, rel: &str) -> Option<String> {
    let raw = read_artifact_under_root(boot_dir, Path::new("SHA256SUMS"), 64 * 1024).ok()?;
    let text = std::str::from_utf8(&raw).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(hex), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        if name.trim_start_matches('*').trim_start_matches("./") == rel {
            if let Ok(d) = Digest::from_hex(hex) {
                return Some(d.to_hex());
            }
        }
    }
    None
}

/// Normalize target `/dev/ffx00` `type=2` internal Fast-Boot cmdline:
/// strips transient Live-USB/PID-1 flags and guarantees `mzd.direct_ibc=1` or
/// `greenlight.direct_ibc=1` so internal cold boots keep 0 ms USB polling overhead.
pub fn ensure_internal_fastboot_cmdline(raw: Option<&str>) -> String {
    let mut tokens: Vec<&str> = raw
        .unwrap_or("")
        .split_whitespace()
        .filter(|t| {
            !matches!(
                *t,
                "mzd_boot.live_usb=1"
                    | "mzd_boot.stock_pid1=1"
                    | "mzd_boot.skip_p3=1"
                    | "mzd_boot.confirm_install=1"
            )
        })
        .collect();
    if tokens.is_empty() {
        return "mzd.direct_ibc=1".to_string();
    }
    let has_direct_ibc = tokens
        .iter()
        .any(|t| matches!(*t, "mzd.direct_ibc=1" | "greenlight.direct_ibc=1"));
    if !has_direct_ibc {
        tokens.push("mzd.direct_ibc=1");
    }
    tokens.join(" ")
}

/// Strictly read-only, fail-closed verifier for any OS-agnostic `cmu-boot.toml` bundle
/// (kernel `zImage` + FDT `dtb` + optional `initramfs` + optional `kexec_module`).
///
/// Rejects symlinks on `boot_dir`, `cmu-boot.toml`, and every artifact path component;
/// checks SHA-256 digests, ARMv7 `zImage` magic/size, and FDT v17 structure with zero
/// assumptions about `mzdd`, `libmzd`, or guest userspace.
pub fn verify_os_bundle(boot_dir: &Path) -> Result<VerifiedBundleReport, KexecError> {
    let never_cancel = AtomicBool::new(false);
    verify_os_bundle_cancellable(boot_dir, &never_cancel)
}

/// Cancellable variant of [`verify_os_bundle`] polling `cancel` between 64 KiB read chunks so
/// async USB scanners abort cleanly within `< 5 ms` when the user selects a menu action mid-hash.
pub fn verify_os_bundle_cancellable(
    boot_dir: &Path,
    cancel: &AtomicBool,
) -> Result<VerifiedBundleReport, KexecError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    let dir_meta = fs::symlink_metadata(boot_dir)
        .map_err(|e| KexecError::Io(format!("lstat {}: {e}", boot_dir.display())))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Err(KexecError::InvalidInput(format!(
            "boot_dir {} must be a real directory (symlinks rejected)",
            boot_dir.display()
        )));
    }

    let manifest_path = boot_dir.join("cmu-boot.toml");
    let manifest_meta = fs::symlink_metadata(&manifest_path)
        .map_err(|e| KexecError::Io(format!("lstat {}: {e}", manifest_path.display())))?;
    if !manifest_meta.file_type().is_file() {
        return Err(KexecError::InvalidInput(format!(
            "{} is not a regular file",
            manifest_path.display()
        )));
    }

    let manifest_bytes =
        match read_regular_bounded_cancellable(&manifest_path, MAX_MANIFEST_BYTES, cancel)
            .map_err(|e| KexecError::Io(format!("read cmu-boot.toml: {e}")))?
        {
            Some(b) => b,
            None => return Err(KexecError::Cancelled),
        };
    let manifest_str = std::str::from_utf8(&manifest_bytes)
        .map_err(|e| KexecError::InvalidInput(format!("cmu-boot.toml is not valid UTF-8: {e}")))?;
    let manifest = parse_manifest(manifest_str)
        .map_err(|e| KexecError::InvalidInput(format!("invalid cmu-boot.toml: {e}")))?;

    let (kexec_module_bytes, kexec_module_sha256) =
        match (&manifest.kexec_module, &manifest.kexec_module_sha256) {
            (Some(rel), Some(expected)) => {
                let info = stream_hash_artifact_under_root_cancellable(
                    boot_dir,
                    rel,
                    MAX_KEXEC_MODULE_BYTES,
                    cancel,
                )?;
                if info.digest != *expected {
                    return Err(KexecError::IntegrityMismatch(format!(
                        "kexec_module SHA-256 mismatch: got {}, expected {expected}",
                        info.digest
                    )));
                }
                (Some(info.bytes), Some(info.digest.to_hex()))
            }
            _ => (None, None),
        };

    let kernel = read_artifact_under_root_cancellable(
        boot_dir,
        &manifest.kernel,
        MAX_ZIMAGE_BYTES as u64,
        cancel,
    )?;
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    let actual_k = Sha256::hash_bytes(&kernel);
    if actual_k != manifest.kernel_sha256 {
        return Err(KexecError::IntegrityMismatch(format!(
            "kernel SHA-256 mismatch: got {actual_k}, expected {}",
            manifest.kernel_sha256
        )));
    }
    validate_zimage_header(&kernel).map_err(|e| KexecError::InvalidInput(e.to_string()))?;

    let dtb = read_artifact_under_root_cancellable(
        boot_dir,
        &manifest.dtb,
        MAX_LINUX_DTB_BYTES as u64,
        cancel,
    )?;
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    let actual_d = Sha256::hash_bytes(&dtb);
    if actual_d != manifest.dtb_sha256 {
        return Err(KexecError::IntegrityMismatch(format!(
            "dtb SHA-256 mismatch: got {actual_d}, expected {}",
            manifest.dtb_sha256
        )));
    }
    let dtb_bootargs =
        read_chosen_bootargs(&dtb).map_err(|e| KexecError::InvalidInput(e.to_string()))?;

    let (initramfs_bytes, initramfs_sha256) =
        match (&manifest.initramfs, &manifest.initramfs_sha256) {
            (Some(rel), Some(expected)) => {
                let info = stream_hash_artifact_under_root_cancellable(
                    boot_dir,
                    rel,
                    MAX_LINUX_INITRD_BYTES as u64,
                    cancel,
                )?;
                if info.digest != *expected {
                    return Err(KexecError::IntegrityMismatch(format!(
                        "initramfs SHA-256 mismatch: got {}, expected {expected}",
                        info.digest
                    )));
                }
                (Some(info.bytes), Some(info.digest.to_hex()))
            }
            _ => (None, None),
        };

    let (stage1_bin_bytes, stage1_bin_sha256, stage1_version) =
        match (&manifest.stage1_bin, &manifest.stage1_bin_sha256) {
            (Some(rel), Some(expected)) => {
                let buf = read_artifact_under_root_cancellable(
                    boot_dir,
                    rel,
                    mzd_boot_layout::mzd1::MZD1_MAX_BYTES as u64,
                    cancel,
                )?;
                if cancel.load(Ordering::Relaxed) {
                    return Err(KexecError::Cancelled);
                }
                let actual_s1 = Sha256::hash_bytes(&buf);
                if actual_s1 != *expected {
                    return Err(KexecError::IntegrityMismatch(format!(
                        "stage1_bin SHA-256 mismatch: got {actual_s1}, expected {expected}"
                    )));
                }
                let hdr = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&buf).map_err(|e| {
                    KexecError::InvalidInput(format!("stage1_bin MZD1 verification failed: {e}"))
                })?;
                (
                    Some(buf.len()),
                    Some(actual_s1.to_hex()),
                    Some(hdr.semver_string()),
                )
            }
            _ => (None, None, None),
        };

    let (stage2_overlay_bytes, stage2_overlay_sha256) = match (
        &manifest.stage2_overlay,
        &manifest.stage2_overlay_sha256,
    ) {
        (Some(rel), Some(expected)) => {
            let info = stream_hash_artifact_under_root_cancellable(
                boot_dir,
                rel,
                MAX_STAGE2_OVERLAY_BYTES,
                cancel,
            )?;
            if info.digest != *expected {
                return Err(KexecError::IntegrityMismatch(format!(
                    "stage2_overlay SHA-256 mismatch: got {}, expected {expected}",
                    info.digest
                )));
            }
            if !has_valid_initramfs_magic(&info.prefix[..info.prefix_len], false) {
                return Err(KexecError::InvalidInput(format!(
                    "stage2_overlay {} must be gzip or uncompressed newc CPIO (Stock 3.0.35 compatible)",
                    rel.display()
                )));
            }
            (Some(info.bytes), Some(info.digest.to_hex()))
        }
        _ => (None, None),
    };

    let (slot_initramfs_bytes, slot_initramfs_sha256) =
        match (&manifest.slot_initramfs, &manifest.slot_initramfs_sha256) {
            (Some(rel), Some(expected)) => {
                let info = stream_hash_artifact_under_root_cancellable(
                    boot_dir,
                    rel,
                    MAX_LINUX_INITRD_BYTES as u64,
                    cancel,
                )?;
                if info.digest != *expected {
                    return Err(KexecError::IntegrityMismatch(format!(
                        "slot_initramfs SHA-256 mismatch: got {}, expected {expected}",
                        info.digest
                    )));
                }
                if !has_valid_initramfs_magic(&info.prefix[..info.prefix_len], true) {
                    return Err(KexecError::InvalidInput(format!(
                        "slot_initramfs {} missing lz4-legacy/zstd/gzip/newc CPIO magic",
                        rel.display()
                    )));
                }
                (Some(info.bytes), Some(info.digest.to_hex()))
            }
            _ => (None, None),
        };

    // Fingerprint the standalone `mzd-boot` payload destined for `/dev/ffx00`:
    // strictly the verified Two-Stage `MZD1` Stage 1 binary SHA-256.
    let mzd_boot_payload_sha256 = stage1_bin_sha256.clone();

    let display_name = manifest.display_name();
    let mzd_boot_version = stage1_version
        .clone()
        .or(manifest.mzd_boot_version)
        .or_else(|| {
            let ver_path = Path::new("mzd-boot-version");
            let raw = read_artifact_under_root(boot_dir, ver_path, 64).ok()?;
            let s = std::str::from_utf8(&raw).ok()?.trim();
            if !s.is_empty()
                && s.len() <= crate::manifest::MAX_VERSION_BYTES
                && s.bytes().all(|b| (0x20..=0x7e).contains(&b))
            {
                Some(s.to_string())
            } else {
                None
            }
        });

    let rootfs_tar_sha256 = manifest.rootfs_tar_sha256.map(|d| d.to_hex()).or_else(|| {
        lookup_bundle_sha256sums_entry(boot_dir, "rootfs.tar")
            .or_else(|| lookup_bundle_sha256sums_entry(boot_dir, "boot/rootfs.tar"))
    });

    Ok(VerifiedBundleReport {
        schema: manifest.schema,
        id: manifest.id,
        name: manifest.name,
        version: manifest.version,
        display_name,
        board: manifest.board,
        kexec_module_path: manifest.kexec_module,
        kexec_module_bytes,
        kexec_module_sha256,
        kernel_path: manifest.kernel,
        kernel_bytes: kernel.len(),
        kernel_sha256: actual_k.to_hex(),
        dtb_path: manifest.dtb,
        dtb_bytes: dtb.len(),
        dtb_sha256: actual_d.to_hex(),
        dtb_bootargs,
        initramfs_path: manifest.initramfs,
        initramfs_bytes,
        initramfs_sha256,
        stage1_bin_path: manifest.stage1_bin,
        stage1_bin_bytes,
        stage1_bin_sha256,
        stage1_version,
        stage2_overlay_path: manifest.stage2_overlay,
        stage2_overlay_bytes,
        stage2_overlay_sha256,
        slot_initramfs_path: manifest.slot_initramfs,
        slot_initramfs_bytes,
        slot_initramfs_sha256,
        mzd_boot_version,
        mzd_boot_payload_sha256,
        rootfs_tar_sha256,
        cmdline: manifest.cmdline,
        max_unsettled_boots: manifest.safety.max_unsettled_boots,
        defer_on_reverse: manifest.safety.defer_on_reverse,
        escape_hatch: manifest.safety.escape_hatch,
    })
}

/// Complete Fast USB Live-CD Dev Boot override workflow (fail-closed, zero flash writes).
pub fn run_live_usb_override(
    opts: &LiveUsbOptions,
    transport: &mut dyn KexecTransport,
) -> Result<LiveUsbOutcome, KexecError> {
    // 1. Loop guard: if already running a Live-USB kernel, exit cleanly with zero I/O.
    if let Ok(raw) = read_virtual_file_bounded(&opts.cmdline_path, 4096) {
        if let Ok(cmdline) = std::str::from_utf8(&raw) {
            if cmdline_has_token(cmdline, LIVE_USB_CMDLINE_GUARD) {
                return Ok(LiveUsbOutcome::AlreadyLiveUsb);
            }
        }
    }

    // 2. Early hold-back / host escape hatch check.
    if is_escape_hatch_triggered(&opts.extra_escape_flags, opts.probe_evdev) {
        return trigger_stock_escape(
            "hold-back escape hatch asserted".to_string(),
            opts,
            transport,
        );
    }

    // 3. Locate and verify Live-USB payload in RAM (unmounting any temporary probe mount
    //    BEFORE Reverse check or SYS_kexec_load!).
    let inspected: Option<(String, InspectedUsb)> = if let Some(ref dir) = opts.usb_dir {
        let res = inspect_and_verify_usb_dir(dir)?;
        Some((dir.display().to_string(), res))
    } else if opts.scan_dev {
        scan_removable_usb_devices(opts.poll_ms)?
    } else {
        return Err(KexecError::InvalidInput(
            "must specify either --usb-dir <DIR> or --scan-dev".to_string(),
        ));
    };

    let (source, payload) = match inspected {
        Some((src, InspectedUsb::BootStockMarker)) => {
            return trigger_stock_escape(
                format!("USB boot-stock escape marker on {src}"),
                opts,
                transport,
            );
        }
        Some((src, InspectedUsb::SkipOnceMarker)) => {
            return Ok(LiveUsbOutcome::SkippedOnce { source: src });
        }
        Some((_, InspectedUsb::NotLiveUsb)) | None => {
            return Ok(LiveUsbOutcome::NoUsbFound);
        }
        Some((src, InspectedUsb::Verified(v))) => (src, *v),
    };

    let VerifiedUsbPayload {
        manifest,
        kernel,
        dtb,
        initramfs,
    } = payload;

    // 4. Late FMVSS 111 Reverse check right before patching & kexec!
    if manifest.safety.defer_on_reverse
        && probe_reverse_engaged(opts.reverse_gpio_path.as_deref(), opts.reverse_active_low)?
    {
        return Ok(LiveUsbOutcome::DeferredOnReverse { source });
    }

    // 5. Patch /chosen/bootargs (+ optional linux,initrd-start/end) and splice zImage || DTB.
    let initrd_range = match &initramfs {
        Some(buf) => {
            let end = PHYS_LINUX_INITRD
                .checked_add(
                    u32::try_from(buf.len())
                        .map_err(|_| KexecError::InvalidInput("initramfs > u32".to_string()))?,
                )
                .ok_or_else(|| KexecError::InvalidInput("initramfs end overflow".to_string()))?;
            Some((PHYS_LINUX_INITRD, end))
        }
        None => None,
    };

    let mut append_args: Vec<&str> = Vec::new();
    if let Some(ref extra) = manifest.cmdline {
        append_args.push(extra.as_str());
    }
    append_args.push(LIVE_USB_CMDLINE_GUARD);

    let patched_dtb = patch_fdt_chosen(&dtb, &append_args, initrd_range)
        .map_err(|e| KexecError::InvalidInput(format!("patch Live-USB DTB /chosen: {e}")))?;
    let spliced = splice_zimage_with_dtb(&kernel, &patched_dtb)
        .map_err(|e| KexecError::InvalidInput(format!("splice Live-USB zImage+DTB: {e}")))?;

    let plan = plan_linux_kexec(spliced.bytes, patched_dtb, initramfs)?;
    if !opts.dry_run {
        execute_kexec_plan(&plan, transport, opts.load_only)?;
    }

    Ok(LiveUsbOutcome::LiveUsbReady {
        source,
        manifest: Box::new(manifest),
        plan: Box::new(plan),
    })
}

/// Perform a read-only 1-sector cache-dropped read on `/dev/mmcblk0` so Linux's
/// `mmc_blk_part_switch()` restores `EXT_CSD[179] PARTITION_ACCESS = 0` before kexec.
pub fn switch_emmc_to_user_area(dev_path: &Path) -> Result<bool, KexecError> {
    let sym = match fs::symlink_metadata(dev_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(KexecError::Io(format!("lstat {}: {e}", dev_path.display())));
        }
    };
    if sym.file_type().is_symlink() {
        return Err(KexecError::InvalidInput(format!(
            "refusing symlink eMMC path {}",
            dev_path.display()
        )));
    }

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG)
            .open(dev_path)
            .map_err(|e| KexecError::Io(format!("open {} RO: {e}", dev_path.display())))?
    };
    #[cfg(not(unix))]
    let mut file = OpenOptions::new()
        .read(true)
        .open(dev_path)
        .map_err(|e| KexecError::Io(format!("open {} RO: {e}", dev_path.display())))?;

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::FileTypeExt;
        use std::os::unix::io::AsRawFd;
        let ft = file
            .metadata()
            .map_err(|e| KexecError::Io(format!("fstat {}: {e}", dev_path.display())))?
            .file_type();
        if !ft.is_block_device() && !ft.is_file() {
            return Err(KexecError::InvalidInput(format!(
                "{} is neither a block device nor regular file",
                dev_path.display()
            )));
        }
        if ft.is_block_device() {
            // Linux UAPI BLKFLSBUF = _IO(0x12, 97) = 0x1261 (read-only cache invalidation).
            const BLKFLSBUF: usize = 0x1261;
            let rc = unsafe { linux_ffi::ioctl(file.as_raw_fd(), BLKFLSBUF, 0usize) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                return Err(KexecError::Io(format!(
                    "BLKFLSBUF {} failed: {err}",
                    dev_path.display()
                )));
            }
        }
    }

    let mut sector = [0u8; TOOB_SECTOR_SIZE];
    file.read_exact(&mut sector).map_err(|e| {
        KexecError::Io(format!(
            "read 512 B from {} to switch eMMC PARTITION_ACCESS=0: {e}",
            dev_path.display()
        ))
    })?;
    Ok(true)
}

#[cfg(target_os = "linux")]
mod linux_ffi {
    use core::ffi::c_void;

    #[cfg(target_arch = "arm")]
    pub const SYS_KEXEC_LOAD: isize = 347;
    #[cfg(target_arch = "arm")]
    pub const SYS_REBOOT: isize = 88;

    #[cfg(target_arch = "aarch64")]
    pub const SYS_KEXEC_LOAD: isize = 104;
    #[cfg(target_arch = "aarch64")]
    pub const SYS_REBOOT: isize = 142;

    #[cfg(target_arch = "x86_64")]
    pub const SYS_KEXEC_LOAD: isize = 246;
    #[cfg(target_arch = "x86_64")]
    pub const SYS_REBOOT: isize = 169;

    pub const MS_RDONLY: usize = 0x1;
    pub const MS_NOSUID: usize = 0x2;
    pub const MS_NODEV: usize = 0x4;
    pub const MS_NOEXEC: usize = 0x8;
    pub const MNT_DETACH: i32 = 0x2;
    pub const EVIOCGKEY_96: usize = 0x8060_4518;
    pub const TCGETS: usize = 0x5401;
    pub const TCSETS: usize = 0x5402;
    pub const B230400: u32 = 0o010003;
    pub const CBAUD: u32 = 0o010017;
    pub const CSIZE: u32 = 0o000060;
    pub const CS8: u32 = 0o000060;
    pub const CREAD: u32 = 0o000200;
    pub const PARENB: u32 = 0o000400;
    pub const PARODD: u32 = 0o001000;
    pub const CSTOPB: u32 = 0o000100;
    pub const CLOCAL: u32 = 0o004000;
    pub const CRTSCTS: u32 = 0o20000000000;
    pub const O_NOCTTY_FLAG: i32 = 0o400;

    /// Exact 36-byte Linux kernel `struct termios` UAPI (`TCGETS`/`TCSETS`, identical on
    /// ARMv7/AArch64/x86_64 across glibc and musl).
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct KernelTermios {
        pub c_iflag: u32,
        pub c_oflag: u32,
        pub c_cflag: u32,
        pub c_lflag: u32,
        pub c_line: u8,
        pub c_cc: [u8; 19],
    }

    const _: () = assert!(core::mem::size_of::<KernelTermios>() == 36);

    #[repr(C)]
    pub struct RawKexecSegment {
        pub buf: *const c_void,
        pub bufsz: usize,
        pub mem: *const c_void,
        pub memsz: usize,
    }

    extern "C" {
        pub fn syscall(num: isize, ...) -> isize;
        pub fn sync();
        pub fn ioctl(fd: i32, request: usize, ...) -> i32;
        pub fn write(fd: i32, buf: *const c_void, count: usize) -> isize;
        pub fn mount(
            source: *const u8,
            target: *const u8,
            fstype: *const u8,
            flags: usize,
            data: *const c_void,
        ) -> i32;
        pub fn umount2(target: *const u8, flags: i32) -> i32;
    }
}

/// Mazda Gen-1 11-byte write-only LVDS backlight PWM=0 frame (`0..=10_000`, checksum `0x87`).
pub const LVDS_BACKLIGHT_BLANK_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, 0x00, 0x00, 0x87,
];

/// Best-effort write-only LVDS backlight PWM=0 blanking (`230400 8E1`, `CREAD=0`, zero touch RX)
/// with 25 ms drain/settle BEFORE tearing down DRM or resetting IPU/MAX9259 across `kexec`.
/// Prevents pulsing static / unlocked GMSL snow when jumping back to Stock `3.0.35` or another OS.
#[cfg(target_os = "linux")]
pub fn blank_lvds_backlight_best_effort() {
    use core::ffi::c_void;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    let Ok(file) = OpenOptions::new()
        .write(true)
        .custom_flags(linux_ffi::O_NOCTTY_FLAG | O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG)
        .open("/dev/ttymxc0")
    else {
        return;
    };
    let fd = file.as_raw_fd();
    // SAFETY: Zeroed 36-byte Linux UAPI `struct termios` matches ARMv7/x86_64/AArch64.
    let mut tio: linux_ffi::KernelTermios = unsafe { core::mem::zeroed() };
    // SAFETY: Valid TTY fd and initialized KernelTermios pointer.
    if unsafe { linux_ffi::ioctl(fd, linux_ffi::TCGETS, &mut tio) } == 0 {
        tio.c_iflag = 0;
        tio.c_oflag = 0;
        tio.c_lflag = 0;
        tio.c_cflag = (tio.c_cflag
            & !(linux_ffi::CSIZE
                | linux_ffi::PARODD
                | linux_ffi::CSTOPB
                | linux_ffi::CRTSCTS
                | linux_ffi::CBAUD
                | linux_ffi::CREAD))
            | linux_ffi::CS8
            | linux_ffi::PARENB
            | linux_ffi::CLOCAL
            | linux_ffi::B230400;
        let _ = unsafe { linux_ffi::ioctl(fd, linux_ffi::TCSETS, &tio) };
    }
    // SAFETY: Valid open write-only TTY fd and 11-byte static PWM=0 command frame.
    let _ = unsafe {
        linux_ffi::write(
            fd,
            LVDS_BACKLIGHT_BLANK_CMD.as_ptr().cast::<c_void>(),
            LVDS_BACKLIGHT_BLANK_CMD.len(),
        )
    };
    std::thread::sleep(Duration::from_millis(25));
}

#[cfg(not(target_os = "linux"))]
pub fn blank_lvds_backlight_best_effort() {}

#[cfg(target_os = "linux")]
fn linux_evdev_back_pressed() -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    let entries = match fs::read_dir("/dev/input") {
        Ok(rd) => rd,
        Err(_) => return false,
    };
    const BACK_KEYCODES: [usize; 3] = [158, 14, 1]; // KEY_BACK, KEY_BACKSPACE, KEY_ESC
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("event") {
            continue;
        }
        let path = entry.path();
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG | crate::toob::O_NONBLOCK_FLAG)
            .open(&path)
        else {
            continue;
        };
        let mut key_bits = [0u8; 96];
        let rc = unsafe {
            linux_ffi::ioctl(
                file.as_raw_fd(),
                linux_ffi::EVIOCGKEY_96,
                key_bits.as_mut_ptr(),
            )
        };
        if rc >= 0 {
            for &code in &BACK_KEYCODES {
                let byte_idx = code / 8;
                let bit_mask = 1u8 << (code % 8);
                if byte_idx < key_bits.len() && (key_bits[byte_idx] & bit_mask) != 0 {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(not(target_os = "linux"))]
fn linux_evdev_back_pressed() -> bool {
    false
}

/// Unescape octal escapes (`\040`, `\011`, `\012`, `\134`) from `/proc/mounts` fields
/// (e.g. FAT32 volume labels with spaces such as `NO\040NAME` -> `NO NAME`).
pub fn unescape_proc_mounts_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (b'0'..=b'3').contains(&bytes[i + 1])
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let val =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(target_os = "linux")]
fn find_existing_mountpoint(dev_path: &str) -> Option<PathBuf> {
    let mounts = fs::read_to_string("/proc/mounts").ok()?;
    for line in mounts.lines() {
        let mut parts = line.split_whitespace();
        let src = parts.next()?;
        let dst = parts.next()?;
        if src == dev_path {
            return Some(PathBuf::from(unescape_proc_mounts_field(dst)));
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn is_sysfs_removable(block_name: &str) -> bool {
    let Some(parent) = usb_parent_disk_name(block_name) else {
        return false;
    };
    let rem_path = PathBuf::from("/sys/class/block")
        .join(parent)
        .join("removable");
    match fs::read_to_string(&rem_path) {
        Ok(s) => s.trim() == "1",
        Err(_) => false,
    }
}

#[cfg(target_os = "linux")]
fn list_removable_usb_candidates() -> Vec<String> {
    let mut parts = Vec::new();
    let mut wholes = Vec::new();
    let Ok(rd) = fs::read_dir("/dev") else {
        return parts;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else {
            continue;
        };
        if !is_removable_usb_block_name(s) {
            continue;
        }
        if !is_sysfs_removable(s) {
            continue;
        }
        if s.len() > 3 {
            parts.push(s.to_string());
        } else {
            wholes.push(s.to_string());
        }
    }
    parts.sort();
    wholes.sort();
    // Prefer partitioned sticks (sda1, sda2, ...) before superfloppy whole-disk (sda).
    parts.extend(wholes);
    parts
}

#[cfg(target_os = "linux")]
struct TempRoMount {
    target: PathBuf,
    target_c: Vec<u8>,
}

#[cfg(target_os = "linux")]
impl TempRoMount {
    fn mount_ro(dev_path: &str, target: &Path) -> Option<Self> {
        use std::os::unix::fs::DirBuilderExt;
        // Refuse any pre-existing symlink or non-directory at mount target before mount(2).
        match fs::symlink_metadata(target) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return None;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if fs::DirBuilder::new().mode(0o700).create(target).is_err() {
                    return None;
                }
            }
            Err(_) => return None,
        }
        let mut src_c = dev_path.as_bytes().to_vec();
        src_c.push(0);
        let mut dst_c = target.to_string_lossy().as_bytes().to_vec();
        dst_c.push(0);
        let flags = linux_ffi::MS_RDONLY
            | linux_ffi::MS_NOSUID
            | linux_ffi::MS_NODEV
            | linux_ffi::MS_NOEXEC;

        for fstype in [b"vfat\0".as_slice(), b"ext4\0".as_slice()] {
            let rc = unsafe {
                linux_ffi::mount(
                    src_c.as_ptr(),
                    dst_c.as_ptr(),
                    fstype.as_ptr(),
                    flags,
                    core::ptr::null(),
                )
            };
            if rc == 0 {
                return Some(Self {
                    target: target.to_path_buf(),
                    target_c: dst_c,
                });
            }
        }
        let _ = fs::remove_dir(target);
        None
    }
}

#[cfg(target_os = "linux")]
impl Drop for TempRoMount {
    fn drop(&mut self) {
        let rc = unsafe { linux_ffi::umount2(self.target_c.as_ptr(), 0) };
        if rc != 0 {
            let _ = unsafe { linux_ffi::umount2(self.target_c.as_ptr(), linux_ffi::MNT_DETACH) };
        }
        let _ = fs::remove_dir(&self.target);
    }
}

/// Evaluate one scan pass across multiple USB candidate roots so that a `boot-stock` rescue
/// stick on ANY port ALWAYS preempts a Live-USB or verification error on another port.
#[cfg(any(target_os = "linux", test))]
fn select_best_usb_in_pass<I>(items: I) -> (Option<(String, InspectedUsb)>, Option<KexecError>)
where
    I: IntoIterator<Item = (String, Result<InspectedUsb, KexecError>)>,
{
    let mut first_live: Option<(String, InspectedUsb)> = None;
    let mut first_err: Option<KexecError> = None;
    for (src, res) in items {
        match res {
            Ok(InspectedUsb::BootStockMarker) => {
                return (Some((src, InspectedUsb::BootStockMarker)), None);
            }
            Ok(InspectedUsb::NotLiveUsb) => {}
            Ok(other) => {
                if first_live.is_none() {
                    first_live = Some((src, other));
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    (first_live, first_err)
}

#[cfg(target_os = "linux")]
fn scan_removable_usb_devices(poll_ms: u64) -> Result<Option<(String, InspectedUsb)>, KexecError> {
    use std::collections::HashSet;

    let deadline = Instant::now() + Duration::from_millis(poll_ms);
    let probe_dir = PathBuf::from(format!("/tmp/mzd-boot-usb-probe-{}", std::process::id()));
    let mut failed_devs: HashSet<String> = HashSet::new();
    let mut last_err: Option<KexecError> = None;

    loop {
        let mut pass_results: Vec<(String, Result<InspectedUsb, KexecError>)> = Vec::new();
        for cand in list_removable_usb_candidates() {
            let dev_path = format!("/dev/{cand}");
            if failed_devs.contains(&dev_path) {
                continue;
            }
            let inspected = if let Some(existing_mnt) = find_existing_mountpoint(&dev_path) {
                Some(inspect_and_verify_usb_dir(&existing_mnt))
            } else if let Some(guard) = TempRoMount::mount_ro(&dev_path, &probe_dir) {
                let res = inspect_and_verify_usb_dir(&guard.target);
                drop(guard); // ALWAYS unmount BEFORE moving on or kexec!
                Some(res)
            } else {
                None
            };
            if let Some(res) = inspected {
                if res.is_err() {
                    failed_devs.insert(dev_path.clone());
                }
                let is_boot_stock = matches!(res, Ok(InspectedUsb::BootStockMarker));
                pass_results.push((dev_path, res));
                if is_boot_stock {
                    break;
                }
            }
        }

        let (selected, pass_err) = select_best_usb_in_pass(pass_results);
        if let Some(found) = selected {
            return Ok(Some(found));
        }
        if let Some(err) = pass_err {
            last_err = Some(err);
        }
        if Instant::now() >= deadline {
            if let Some(err) = last_err {
                return Err(err);
            }
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(not(target_os = "linux"))]
fn scan_removable_usb_devices(_poll_ms: u64) -> Result<Option<(String, InspectedUsb)>, KexecError> {
    let _ = (Duration::from_millis(0), Instant::now());
    Err(KexecError::UnsupportedHost(
        "--scan-dev requires Linux (use --usb-dir <DIR> on macOS/host)".to_string(),
    ))
}

/// Native Linux `SYS_kexec_load` + `SYS_reboot(LINUX_REBOOT_CMD_KEXEC)` transport.
#[cfg(target_os = "linux")]
pub struct LinuxKexecTransport;

#[cfg(target_os = "linux")]
impl KexecTransport for LinuxKexecTransport {
    fn kexec_load(&mut self, plan: &KexecPlan) -> Result<(), KexecError> {
        use core::ffi::c_void;
        let raw: Vec<linux_ffi::RawKexecSegment> = plan
            .segments
            .iter()
            .map(|seg| linux_ffi::RawKexecSegment {
                buf: seg.data.as_ptr().cast::<c_void>(),
                bufsz: seg.data.len(),
                mem: seg.phys_addr as usize as *const c_void,
                memsz: seg.mem_size,
            })
            .collect();

        let rc = unsafe {
            linux_ffi::syscall(
                linux_ffi::SYS_KEXEC_LOAD,
                plan.entry_phys as usize,
                raw.len(),
                raw.as_ptr(),
                plan.arch_flags,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(KexecError::Syscall(format!(
                "SYS_kexec_load(entry=0x{:08x}, nr_segments={}, flags=0x{:x}) failed: {err}",
                plan.entry_phys,
                raw.len(),
                plan.arch_flags
            )));
        }
        Ok(())
    }

    fn sync_fs(&mut self) {
        unsafe {
            linux_ffi::sync();
        }
    }

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecError> {
        let _ = switch_emmc_to_user_area(Path::new(DEFAULT_EMMC_USER_DEV))?;
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecError> {
        use core::ffi::c_void;
        // Fade LVDS backlight PWM=0 cleanly BEFORE IPU/MAX9259 kexec reset so the LCD never
        // flashes pulsing static during Stock 3.0.35 or OS handover.
        blank_lvds_backlight_best_effort();
        let rc = unsafe {
            linux_ffi::syscall(
                linux_ffi::SYS_REBOOT,
                LINUX_REBOOT_MAGIC1 as usize,
                LINUX_REBOOT_MAGIC2 as usize,
                LINUX_REBOOT_CMD_KEXEC as usize,
                core::ptr::null::<c_void>(),
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(KexecError::Syscall(format!(
                "SYS_reboot(LINUX_REBOOT_CMD_KEXEC) failed: {err}"
            )));
        }
        Ok(())
    }
}

/// Non-Linux host stub (fails closed on real syscalls; `--dry-run` works everywhere).
#[cfg(not(target_os = "linux"))]
pub struct HostStubKexecTransport;

#[cfg(not(target_os = "linux"))]
impl KexecTransport for HostStubKexecTransport {
    fn kexec_load(&mut self, _plan: &KexecPlan) -> Result<(), KexecError> {
        Err(KexecError::UnsupportedHost(
            "SYS_kexec_load requires Linux ARMv7 with CONFIG_KEXEC=y".to_string(),
        ))
    }

    fn sync_fs(&mut self) {}

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecError> {
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecError> {
        Err(KexecError::UnsupportedHost(
            "LINUX_REBOOT_CMD_KEXEC requires Linux ARMv7".to_string(),
        ))
    }
}

/// Construct the native [`KexecTransport`] for the current host OS.
pub fn native_kexec_transport() -> Box<dyn KexecTransport> {
    #[cfg(target_os = "linux")]
    {
        Box::new(LinuxKexecTransport)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Box::new(HostStubKexecTransport)
    }
}

/// Deterministic mock [`KexecTransport`] for offline unit and integration tests.
#[derive(Debug, Default)]
pub struct MockKexecTransport {
    pub calls: Vec<String>,
    pub last_entry: Option<u32>,
    pub last_segments: Vec<(String, u32, usize, usize)>,
}

impl KexecTransport for MockKexecTransport {
    fn kexec_load(&mut self, plan: &KexecPlan) -> Result<(), KexecError> {
        self.calls.push("kexec_load".to_string());
        self.last_entry = Some(plan.entry_phys);
        self.last_segments = plan
            .segments
            .iter()
            .map(|s| (s.name.to_string(), s.phys_addr, s.data.len(), s.mem_size))
            .collect();
        Ok(())
    }

    fn sync_fs(&mut self) {
        self.calls.push("sync".to_string());
    }

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecError> {
        self.calls.push("prepare_emmc_user_area".to_string());
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecError> {
        self.calls.push("reboot_kexec".to_string());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fdt::{read_chosen_bootargs, FDT_MAGIC};
    use crate::zimage::ARM_ZIMAGE_MAGIC_LE;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mzd-boot-kexec-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_zimage(len: usize) -> Vec<u8> {
        let mut z = vec![0x55u8; len];
        z[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
        z[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
        z[0x2c..0x30].copy_from_slice(&(len as u32).to_le_bytes());
        z
    }

    fn minimal_dtb(bootargs: &str) -> Vec<u8> {
        let mut strings = Vec::new();
        strings.extend_from_slice(b"bootargs\0");
        let mut st = Vec::new();
        st.extend_from_slice(&1u32.to_be_bytes()); // BEGIN_NODE "/"
        st.extend_from_slice(&[0u8; 4]);
        st.extend_from_slice(&1u32.to_be_bytes()); // BEGIN_NODE "chosen"
        st.extend_from_slice(b"chosen\0\0");
        let mut ba = bootargs.as_bytes().to_vec();
        ba.push(0);
        st.extend_from_slice(&3u32.to_be_bytes()); // PROP
        st.extend_from_slice(&(ba.len() as u32).to_be_bytes());
        st.extend_from_slice(&0u32.to_be_bytes()); // nameoff = 0 ("bootargs")
        st.extend_from_slice(&ba);
        let pad = (4 - (ba.len() % 4)) % 4;
        st.resize(st.len() + pad, 0);
        st.extend_from_slice(&2u32.to_be_bytes()); // END_NODE chosen
        st.extend_from_slice(&2u32.to_be_bytes()); // END_NODE root
        st.extend_from_slice(&9u32.to_be_bytes()); // END

        let off_rsv = 48usize;
        let off_struct = off_rsv + 16;
        let off_strings = off_struct + st.len();
        let totalsize = (off_strings + strings.len() + 3) & !3;
        let mut out = Vec::with_capacity(totalsize);
        out.extend_from_slice(&FDT_MAGIC);
        out.extend_from_slice(&(totalsize as u32).to_be_bytes());
        out.extend_from_slice(&(off_struct as u32).to_be_bytes());
        out.extend_from_slice(&(off_strings as u32).to_be_bytes());
        out.extend_from_slice(&(off_rsv as u32).to_be_bytes());
        out.extend_from_slice(&17u32.to_be_bytes());
        out.extend_from_slice(&16u32.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&(strings.len() as u32).to_be_bytes());
        out.extend_from_slice(&(st.len() as u32).to_be_bytes());
        out.resize(off_rsv, 0);
        out.extend_from_slice(&[0u8; 16]);
        out.extend_from_slice(&st);
        out.extend_from_slice(&strings);
        out.resize(totalsize, 0);
        out
    }

    fn write_sample_usb(dir: &Path) {
        fs::create_dir_all(dir.join("boot")).unwrap();
        let z = fake_zimage(4096);
        let d = minimal_dtb("console=ttymxc1,115200");
        let k_sha = Sha256::hash_bytes(&z);
        let d_sha = Sha256::hash_bytes(&d);
        fs::write(dir.join("boot/zImage"), &z).unwrap();
        fs::write(dir.join("boot/cmu.dtb"), &d).unwrap();
        let manifest = format!(
            "schema = 1\nname = \"Test Live OS\"\nboard = \"mazda-gen1-imx6q\"\n\
             kernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\n\
             [sha256]\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\n\
             [safety]\ndefer_on_reverse = true\nescape_hatch = \"hold-back\"\n"
        );
        fs::write(dir.join("cmu-boot.toml"), manifest).unwrap();
    }

    #[test]
    fn shim_length_and_tail_words_match_verified_contract() {
        assert_eq!((ARM_SHIM_BODY_WORDS.len() + 3) * 4, ARM_SHIM_BYTES);
        let shim = build_arm_kexec_shim(DT_BOOT_MACH_TYPE, PHYS_LINUX_DTB, PHYS_LINUX_ZIMAGE);
        assert_eq!(
            u32::from_le_bytes(shim[1116..1120].try_into().unwrap()),
            DT_BOOT_MACH_TYPE
        );
        assert_eq!(
            u32::from_le_bytes(shim[1120..1124].try_into().unwrap()),
            PHYS_LINUX_DTB
        );
        assert_eq!(
            u32::from_le_bytes(shim[1124..1128].try_into().unwrap()),
            PHYS_LINUX_ZIMAGE
        );
    }

    #[test]
    fn removable_usb_filter_rejects_internal_flash_devices() {
        for ok in ["sda", "sda1", "sdb2", "sdc10"] {
            assert!(is_removable_usb_block_name(ok), "{ok} should be accepted");
        }
        for bad in [
            "mmcblk0",
            "mmcblk0p1",
            "mmcblk0p2",
            "mtd0",
            "mtd2",
            "ubi0",
            "ffx00",
            "loop0",
            "zram0",
            "sd",
            "sd1",
            "../sda1",
        ] {
            assert!(!is_removable_usb_block_name(bad), "{bad} must be rejected");
        }
    }

    #[test]
    fn live_usb_end_to_end_patches_loop_guard_and_executes_kexec_order() {
        let dir = temp_dir("e2e");
        write_sample_usb(&dir);
        let cmdline = dir.join("cmdline");
        fs::write(&cmdline, "console=ttymxc1,115200 direct_ibc=1\n").unwrap();
        let rev_gpio = dir.join("rev-val");
        fs::write(&rev_gpio, "0\n").unwrap(); // raw active-HIGH: 0 = Park

        let opts = LiveUsbOptions {
            usb_dir: Some(dir.clone()),
            cmdline_path: cmdline,
            stock_toob_path: dir.join("no-stock.bin"),
            reverse_gpio_path: Some(rev_gpio),
            reverse_active_low: Some(false),
            probe_evdev: false,
            ..LiveUsbOptions::default()
        };
        let mut transport = MockKexecTransport::default();
        let outcome = run_live_usb_override(&opts, &mut transport).expect("live usb ok");
        match outcome {
            LiveUsbOutcome::LiveUsbReady { plan, .. } => {
                assert_eq!(plan.entry_phys, PHYS_SHIM_PAGE);
                assert_eq!(plan.arg_phys, PHYS_LINUX_DTB);
                assert_eq!(plan.kernel_phys, PHYS_LINUX_ZIMAGE);
                let dtb_seg = plan.segments.iter().find(|s| s.name == "live-dtb").unwrap();
                let patched_ba = read_chosen_bootargs(&dtb_seg.data).unwrap().unwrap();
                assert!(patched_ba.contains("console=ttymxc1,115200"));
                assert!(patched_ba.contains(LIVE_USB_CMDLINE_GUARD));
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(
            transport.calls,
            vec![
                "sync",
                "kexec_load",
                "sync",
                "prepare_emmc_user_area",
                "reboot_kexec"
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loop_guard_reverse_defer_tamper_and_boot_stock_priority() {
        let dir = temp_dir("guards");
        write_sample_usb(&dir);
        let cmdline = dir.join("cmdline");
        let rev_dir = dir.join("gpio_rev");
        fs::create_dir_all(&rev_dir).unwrap();
        let rev_val = rev_dir.join("value");
        fs::write(rev_dir.join("active_low"), "1\n").unwrap();
        fs::write(&rev_val, "0\n").unwrap(); // active_low=1 + value=0 => Reverse ENGAGED!

        // 1. Loop guard suppresses re-kexec when already running Live USB.
        fs::write(&cmdline, "console=ttymxc1,115200 mzd_boot.live_usb=1\n").unwrap();
        let mut transport = MockKexecTransport::default();
        let mut opts = LiveUsbOptions {
            usb_dir: Some(dir.clone()),
            cmdline_path: cmdline.clone(),
            stock_toob_path: dir.join("no-stock.bin"),
            reverse_gpio_path: Some(rev_val.clone()),
            probe_evdev: false,
            ..LiveUsbOptions::default()
        };
        assert!(matches!(
            run_live_usb_override(&opts, &mut transport).unwrap(),
            LiveUsbOutcome::AlreadyLiveUsb
        ));
        assert!(transport.calls.is_empty());

        // 2. Reverse engaged defers kexec cleanly (FMVSS 111).
        fs::write(&cmdline, "console=ttymxc1,115200\n").unwrap();
        assert!(matches!(
            run_live_usb_override(&opts, &mut transport).unwrap(),
            LiveUsbOutcome::DeferredOnReverse { .. }
        ));
        assert!(transport.calls.is_empty());

        // 3. Clear Reverse + tamper kernel -> fail closed!
        fs::write(&rev_val, "1\n").unwrap(); // active_low=1 + value=1 => Park
        fs::write(dir.join("boot/zImage"), fake_zimage(4097)).unwrap();
        assert!(matches!(
            run_live_usb_override(&opts, &mut transport),
            Err(KexecError::IntegrityMismatch(_))
        ));
        assert!(transport.calls.is_empty());

        // 4. boot-stock marker overrides even a tampered cmu-boot.toml!
        fs::write(dir.join("boot-stock"), b"").unwrap();
        assert!(matches!(
            run_live_usb_override(&opts, &mut transport).unwrap(),
            LiveUsbOutcome::EscapeWithoutStock { .. }
        ));

        // 5. Rejects segment overlap with lvds_fb0 carveout.
        let bad_seg = vec![KexecSegmentSpec {
            name: "overlap-fb0",
            phys_addr: PHYS_LVDS_FB0_START,
            mem_size: KEXEC_PAGE_SIZE,
            data: vec![0u8; 64],
        }];
        assert!(validate_kexec_segments(&bad_seg).is_err());

        opts.dry_run = true;
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unescapes_proc_mounts_octal_spaces() {
        assert_eq!(
            unescape_proc_mounts_field("/tmp/mnt/NO\\040NAME"),
            "/tmp/mnt/NO NAME"
        );
        assert_eq!(
            unescape_proc_mounts_field("/mnt/a\\011b\\134c"),
            "/mnt/a\tb\\c"
        );
    }

    #[test]
    fn corrupt_active_low_fails_closed_and_ddr_bounds_enforced() {
        let dir = temp_dir("active-low");
        let gpio_dir = dir.join("Reverse");
        fs::create_dir_all(&gpio_dir).unwrap();
        let val = gpio_dir.join("value");
        fs::write(&val, "1\n").unwrap();
        fs::write(gpio_dir.join("active_low"), "garbage\n").unwrap();
        assert!(probe_reverse_engaged(Some(&val), None).is_err());

        // DDR3 bounds check rejects addresses below 0x1000_0000 or above 0x5000_0000.
        let low_seg = vec![KexecSegmentSpec {
            name: "too-low",
            phys_addr: 0x0800_0000,
            mem_size: KEXEC_PAGE_SIZE,
            data: vec![0u8; 64],
        }];
        assert!(validate_kexec_segments(&low_seg).is_err());
        let high_seg = vec![KexecSegmentSpec {
            name: "too-high",
            phys_addr: PHYS_DRAM_END,
            mem_size: KEXEC_PAGE_SIZE,
            data: vec![0u8; 64],
        }];
        assert!(validate_kexec_segments(&high_seg).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_usb_boot_stock_preempts_live_usb_and_integrity_error() {
        let dir = temp_dir("multi-usb");
        let usb_a = dir.join("sda1");
        let usb_b = dir.join("sdb1");
        write_sample_usb(&usb_a);
        fs::create_dir_all(&usb_b).unwrap();
        fs::write(usb_b.join("boot-stock"), b"").unwrap();

        let pass = vec![
            ("/dev/sda1".to_string(), inspect_and_verify_usb_dir(&usb_a)),
            ("/dev/sdb1".to_string(), inspect_and_verify_usb_dir(&usb_b)),
        ];
        let (selected, err) = select_best_usb_in_pass(pass);
        assert!(err.is_none());
        assert!(matches!(
            selected,
            Some((ref dev, InspectedUsb::BootStockMarker)) if dev == "/dev/sdb1"
        ));

        // Even when sda1 fails SHA-256 verification, sdb1 boot-stock rescue stick still wins!
        fs::write(usb_a.join("boot/zImage"), fake_zimage(4097)).unwrap();
        let pass2 = vec![
            ("/dev/sda1".to_string(), inspect_and_verify_usb_dir(&usb_a)),
            ("/dev/sdb1".to_string(), inspect_and_verify_usb_dir(&usb_b)),
        ];
        let (selected2, err2) = select_best_usb_in_pass(pass2);
        assert!(err2.is_none());
        assert!(matches!(
            selected2,
            Some((ref dev, InspectedUsb::BootStockMarker)) if dev == "/dev/sdb1"
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_os_bundle_computes_mzd_boot_sha256_and_reads_optional_version() {
        let dir = temp_dir("verify-mb-sha");
        write_sample_usb(&dir);

        // Sample USB has no stage1_bin -> mzd_boot_payload_sha256 is None.
        let rep0 = verify_os_bundle(&dir).expect("verify sample without stage1_bin");
        assert!(rep0.mzd_boot_payload_sha256.is_none());
        assert!(rep0.mzd_boot_version.is_none());

        // Add valid MZD1 stage1_bin + stage2_overlay -> exact Stage 1 SHA-256 + MZD1 semver!
        let stage1_payload = vec![0xA5u8; 4096];
        let stage1_bin =
            mzd_boot_layout::mzd1::build_synthetic_mzd1_image(1, 2, 3, 1, &stage1_payload);
        let mut stage2_ov = vec![0x1f, 0x8b, 0x08, 0x00];
        stage2_ov.extend_from_slice(b"synthetic-stage2-overlay-gz");
        fs::write(dir.join("boot/mzd-stage1.bin"), &stage1_bin).unwrap();
        fs::write(dir.join("boot/stage2-overlay.cpio.gz"), &stage2_ov).unwrap();
        let s1_sha = Sha256::hash_bytes(&stage1_bin);
        let s2_sha = Sha256::hash_bytes(&stage2_ov);

        let updated = format!(
            "schema = 1\n\
             name = \"MyOS\"\n\
             version = \"1.0\"\n\
             mzd_boot_version = \"0.5.0\"\n\
             board = \"mazda-gen1-cmu\"\n\
             kernel = \"{}\"\n\
             dtb = \"{}\"\n\
             stage1_bin = \"boot/mzd-stage1.bin\"\n\
             stage2_overlay = \"boot/stage2-overlay.cpio.gz\"\n\
             \n\
             [sha256]\n\
             kernel = \"{}\"\n\
             dtb = \"{}\"\n\
             stage1_bin = \"{s1_sha}\"\n\
             stage2_overlay = \"{s2_sha}\"\n",
            rep0.kernel_path.display(),
            rep0.dtb_path.display(),
            rep0.kernel_sha256,
            rep0.dtb_sha256,
        );
        fs::write(dir.join("cmu-boot.toml"), &updated).unwrap();

        let rep1 = verify_os_bundle(&dir).expect("verify sample with two-stage artifacts");
        assert_eq!(
            rep1.mzd_boot_payload_sha256.as_deref(),
            Some(s1_sha.to_hex().as_str())
        );
        // MZD1 semver takes precedence over manifest mzd_boot_version.
        assert_eq!(rep1.mzd_boot_version.as_deref(), Some("1.2.3"));

        // Sidecar fallback `mzd-boot-version` file works when stage1_bin & TOML omit version (and rejects symlinks).
        let no_stage1 = format!(
            "schema = 1\n\
             name = \"MyOS\"\n\
             version = \"1.0\"\n\
             board = \"mazda-gen1-cmu\"\n\
             kernel = \"{}\"\n\
             dtb = \"{}\"\n\
             \n\
             [sha256]\n\
             kernel = \"{}\"\n\
             dtb = \"{}\"\n",
            rep0.kernel_path.display(),
            rep0.dtb_path.display(),
            rep0.kernel_sha256,
            rep0.dtb_sha256,
        );
        fs::write(dir.join("cmu-boot.toml"), &no_stage1).unwrap();
        fs::write(dir.join("mzd-boot-version"), "0.6.0\n").unwrap();
        let rep2 = verify_os_bundle(&dir).expect("verify with sidecar mzd-boot-version");
        assert!(rep2.mzd_boot_payload_sha256.is_none());
        assert_eq!(rep2.mzd_boot_version.as_deref(), Some("0.6.0"));

        #[cfg(unix)]
        {
            fs::remove_file(dir.join("mzd-boot-version")).unwrap();
            std::os::unix::fs::symlink("/etc/hosts", dir.join("mzd-boot-version")).unwrap();
            let rep3 = verify_os_bundle(&dir).expect("symlink sidecar ignored safely");
            assert!(rep3.mzd_boot_version.is_none());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn initramfs_magic_accepts_lz4_legacy_only_when_modern_allowed() {
        let lz4_legacy = [0x02u8, 0x21, 0x4c, 0x18, 0x04, 0x00, 0x00, 0x00];
        let zstd = [0x28u8, 0xb5, 0x2f, 0xfd, 0x20, 0x00];
        let gzip = [0x1fu8, 0x8b, 0x08, 0x00];
        let lz4_standard_frame = [0x04u8, 0x22, 0x4d, 0x18, 0x64, 0x40];

        assert!(has_valid_initramfs_magic(&lz4_legacy, true));
        assert!(has_valid_initramfs_magic(&zstd, true));
        assert!(has_valid_initramfs_magic(&gzip, true));
        // Stock 3.0.35 stage2_overlay rejects modern zstd & lz4-legacy
        assert!(!has_valid_initramfs_magic(&lz4_legacy, false));
        assert!(!has_valid_initramfs_magic(&zstd, false));
        assert!(has_valid_initramfs_magic(&gzip, false));
        // Linux CONFIG_RD_LZ4 requires legacy framing (`lz4 -l`), never standard frame magic
        assert!(!has_valid_initramfs_magic(&lz4_standard_frame, true));
    }

    #[test]
    fn verify_os_bundle_cancellable_honors_cancel_flag_and_matches_standard_verify() {
        let dir = temp_dir("verify-cancel");
        let _ = fs::remove_dir_all(&dir);
        write_sample_usb(&dir);

        let never_cancel = AtomicBool::new(false);
        let rep_std = verify_os_bundle(&dir).expect("standard verify");
        let rep_can =
            verify_os_bundle_cancellable(&dir, &never_cancel).expect("uncancelled verify");
        assert_eq!(rep_std, rep_can);

        let cancelled = AtomicBool::new(true);
        let err = verify_os_bundle_cancellable(&dir, &cancelled)
            .expect_err("cancelled verify must abort immediately");
        assert_eq!(err, KexecError::Cancelled);

        let _ = fs::remove_dir_all(&dir);
    }
}
