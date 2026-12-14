// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust Linux ARMv7 `SYS_kexec_load` + 1128-byte hardware-quiesce & register-fixup shim
//! for **Linux 7 -> Stock 3.0.35** 1-command software undo (Phase 2 Gate 2A/2B, #46/#53).
//!
//! Why the MMU-off ARMv7 shim (`board/mazda-gen1/kexec/kexec_stock_shim.S`) is required:
//! 1. **Hardware quiesce (proven in live Test C):** Linux 7.3.7 `imx-drm`/`ipu-v3` has no
//!    `.shutdown()` hook, leaving IPU1 scanning out LVDS with pending VSYNC IRQs across
//!    `machine_kexec()`; Stock 3.0.35 `ipu_probe()` then faults on immediate IRQ 38 before
//!    initializing its state. Additionally, Linux 7.3.7 `arch/arm/mach-imx/gpc.c` masks unused
//!    IRQs in `GPC_IMR1..4` (`0x020dc008..0x020dc014`, starving Stock WFI WAIT-mode wakeups in
//!    `ffxblk.ko`/`v4lcapture`), leaves `GPIO5_IO20=1`, `UART1` active, `CSI0_DAT11` parked at
//!    `ALT5` (RX-guard), USB 5V VBUS HOT (`GPIO3_IO31=1`, `GPIO4_IO15=1`), `PORTSC1.PHCD=1` +
//!    `PLL_USB2` powered down during `ci_hdrc` shutdown, `USBPHY1/2` + `USBNC` with stale
//!    IRQ/IP/burst bits, and (in Phase 2B Fast-Boot) `usdhc3` eMMC potentially parked on
//!    `EXT_CSD[179] PARTITION_ACCESS=2` (`mmcblk0boot1`). Before `reboot(KEXEC)`, userspace
//!    executes a cache-dropped 1-sector RO read on `/dev/mmcblk0` to switch `PARTITION_ACCESS`
//!    back to `0` (user area), and the MMU-off shim disables external HW WDI (`GPIO3_IO23=1`),
//!    drops USB 5V VBUS (`GPIO3_IO31=0`, `GPIO4_IO15=0`), ungates CCM clocks, clears
//!    `PORTSC1.PHCD=0`, locks `PLL_USB1/2` (`0x3040` -> `LOCK=1`), quiesces USB OTG/H1 +
//!    restores `USBNC` (`0x1280`) + clears `USBPHY1/2` `CLKGATE`/IP bit 18 + soft-resets
//!    `USBPHY1/2`, quiesces SDMA, soft-resets `uSDHC3` (`0x02198000`), resets IPU1/IPU2
//!    (+ GPU/VPU if VDDPU is on, keeping VDDPU ON!), restores cold-IBC LVDS state
//!    (`GPIO5_IO20=0`, masks `UART1`, restores `CSI0_DAT11=ALT3` + daisy-chain), clears all
//!    GIC Distributor/CPU pending IRQs, unmasks `GPC_IMR1..4 = 0`, and drains/masks UART2
//!    (`[KS]\r\n`).
//! 2. **DT-to-ATAGS register fixup (`arch/arm/kernel/machine_kexec.c:164`):** On a DT-booted
//!    Linux 7 kernel, `machine_arch_type == 0xffffffff`, whereas Stock 3.0.35 requires
//!    `r0 = 0`, `r1 = 0x00000efd` (`3837`, `MACH_TYPE_MX6Q_ARM2`), and `r2 = 0x10000100`.
//! 3. **Page alignment (`kernel/kexec_core.c:144`):** Every segment's `mem` and `memsz` must
//!    be 4 KiB page-aligned.
//!
//! Therefore `kexec-stock` stages up to 4 page-aligned, non-overlapping segments:
//! 1. `0x10000000` (4 KiB): zeroed prefix + exact IBC ATAGS at offset `0x100` (`0x10000100`).
//! 2. `0x10003000` (4 KiB): 1128-byte ARMv7 quiesce + register-fixup shim (`entry = 0x10003000`,
//!    strictly outside Stock 3.0.35's `0x10004000..0x10007fff` L1 page tables!).
//! 3. `0x10008000`: verified Stock 3.0.35 `zImage` (`0x016f2818` magic).
//! 4. `0x10800000` (optional): verified Stock 3.0.35 `initrd`.
//!
//! Zero flash writes occur here; this module only reads verified backup files from
//! removable media/RAM and invokes standard `SYS_kexec_load` + `LINUX_REBOOT_CMD_KEXEC`.

use crate::sha256::{Digest, Sha256};
use crate::verify::{ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};

/// ARMv7 page alignment required by Linux `kernel/kexec_core.c:sanity_check_segment_list`.
pub const KEXEC_PAGE_SIZE: usize = 4096;
/// i.MX6Q DDR3 physical base address.
pub const PHYS_DRAM_BASE: u32 = 0x1000_0000;
/// Page-aligned physical base for Segment 0 (holds ATAGS at offset `+0x100`).
pub const PHYS_ATAGS_PAGE: u32 = 0x1000_0000;
/// Byte offset of IBC ATAGS inside Segment 0 (`0x10000100`).
pub const ATAGS_PAGE_OFFSET: usize = 0x100;
/// Exact physical address of IBC ATAGS (`0x10000100`).
pub const PHYS_ATAGS_ADDR: u32 = PHYS_ATAGS_PAGE + ATAGS_PAGE_OFFSET as u32;
/// Page-aligned physical entry address for the 1128-byte ARMv7 hardware-quiesce + register-fixup shim.
/// Placed at `0x10003000` (above ATAGS `0x10000000..0x10000fff` and strictly below Stock
/// 3.0.35 `head.S` L1 page tables `0x10004000..0x10007fff`).
pub const PHYS_SHIM_PAGE: u32 = 0x1000_3000;
/// Standard ARM Linux `zImage` physical load address (`bank[0].start + 0x8000`).
pub const PHYS_STOCK_ZIMAGE: u32 = 0x1000_8000;
/// IBC 1.68.21 `type=1` initrd physical load address (`bank[0].start + 0x800000`).
pub const PHYS_STOCK_INITRD: u32 = 0x1080_0000;

/// Default Mazda Gen-1 `MACH_TYPE_MX6Q_ARM2` passed in `r1` by IBC 1.68.21 (`3837`).
pub const DEFAULT_STOCK_MACH_TYPE: u32 = 0x0000_0efd;
/// Default `ATAG_REVISION` emitted by IBC 1.68.21 (`0x00063000`, i.MX6Q).
pub const DEFAULT_STOCK_ATAG_REVISION: u32 = 0x0006_3000;
/// Default DDR3 bank size (`1 GiB`).
pub const DEFAULT_STOCK_MEM_SIZE_BYTES: u32 = 0x4000_0000;

/// Maximum Stock `zImage` size when `initrd` is loaded at `0x10800000` (`8 MiB - 32 KiB`).
pub const MAX_STOCK_ZIMAGE_WITH_INITRD: usize = (PHYS_STOCK_INITRD - PHYS_STOCK_ZIMAGE) as usize;
/// Maximum Stock `zImage` size when no separate `initrd` is loaded (`24 MiB`).
pub const MAX_STOCK_ZIMAGE_SOLO: usize = 24 * 1024 * 1024;
/// Maximum Stock `initrd` size (`32 MiB`).
pub const MAX_STOCK_INITRD_BYTES: usize = 32 * 1024 * 1024;
/// Maximum cmdline string length in `ATAG_CMDLINE` (fits easily in 4 KiB page).
pub const MAX_STOCK_CMDLINE_BYTES: usize = 1024;
/// Maximum readable `ffx00` backup image size for `--ffx00-image` extraction (`32 MiB`).
pub const MAX_TOOB_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

/// `uapi/linux/kexec.h`: `KEXEC_ARCH_ARM = (40 << 16)`.
pub const KEXEC_ARCH_ARM: usize = 40 << 16;
/// `uapi/linux/reboot.h`: `LINUX_REBOOT_MAGIC1`.
pub const LINUX_REBOOT_MAGIC1: u32 = 0xfee1_dead;
/// `uapi/linux/reboot.h`: `LINUX_REBOOT_MAGIC2`.
pub const LINUX_REBOOT_MAGIC2: u32 = 672_274_793;
/// `uapi/linux/reboot.h`: `LINUX_REBOOT_CMD_KEXEC`.
pub const LINUX_REBOOT_CMD_KEXEC: u32 = 0x4558_4543;

/// Default internal eMMC user-area device node checked before `reboot(KEXEC)` to switch
/// `EXT_CSD[179] PARTITION_ACCESS` back from `2` (`mmcblk0boot1`) to `0` (user area).
pub const DEFAULT_EMMC_USER_DEV: &str = "/dev/mmcblk0";

/// Exact byte length of the ARMv7 hardware-quiesce + register-fixup shim
/// (`279` verified instruction/literal-pool words + `3` parameterized tail words = `1128` bytes).
pub const ARM_SHIM_BYTES: usize = 1128;

/// Verified machine-code body assembled from `board/mazda-gen1/kexec/kexec_stock_shim.S`
/// via `arm-linux-gnueabihf-gcc -march=armv7-a -marm -mfloat-abi=soft -c`.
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

/// Standard ARM ATAG constants (`arch/arm/include/uapi/asm/setup.h`).
pub const ATAG_NONE: u32 = 0x0000_0000;
pub const ATAG_CORE: u32 = 0x5441_0001;
pub const ATAG_MEM: u32 = 0x5441_0002;
pub const ATAG_RAMDISK: u32 = 0x5441_0004;
pub const ATAG_REVISION: u32 = 0x5441_0007;
pub const ATAG_CMDLINE: u32 = 0x5441_0009;
pub const ATAG_INITRD2: u32 = 0x5442_0005;

/// `TOOB` header magic (`"TOOB"` little-endian) for `--ffx00-image` read-only extraction.
const TOOB_MAGIC: u32 = 0x424f_4f54;
const TOOB_SECTOR_SIZE: usize = 512;
const TOOB_ENTRIES_OFF: usize = 0x40;
const TOOB_ENTRY_SIZE: usize = 20;

/// Errors produced while preparing or executing `kexec-stock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KexecStockError {
    InvalidInput(String),
    IntegrityMismatch(String),
    Io(String),
    Syscall(String),
    UnsupportedHost(String),
}

impl fmt::Display for KexecStockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(s) => write!(f, "invalid kexec-stock input: {s}"),
            Self::IntegrityMismatch(s) => write!(f, "kexec-stock integrity check failed: {s}"),
            Self::Io(s) => write!(f, "kexec-stock I/O error: {s}"),
            Self::Syscall(s) => write!(f, "kexec-stock syscall failed: {s}"),
            Self::UnsupportedHost(s) => write!(f, "kexec-stock unsupported host: {s}"),
        }
    }
}

impl std::error::Error for KexecStockError {}

/// Verified Stock 3.0.35 payloads ready to stage into `SYS_kexec_load`.
#[derive(Debug, Clone)]
pub struct StockKexecInputs {
    pub zimage: Vec<u8>,
    pub initrd: Option<Vec<u8>>,
    pub cmdline: String,
    pub mach_type: u32,
    pub revision: u32,
    pub mem_size_bytes: u32,
    pub expected_zimage_sha256: Option<Digest>,
    pub expected_initrd_sha256: Option<Digest>,
}

/// One validated, page-aligned `kexec_load` memory segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KexecSegmentSpec {
    pub name: &'static str,
    pub phys_addr: u32,
    pub mem_size: usize,
    pub data: Vec<u8>,
}

/// Fully validated, ready-to-load `kexec-stock` plan.
#[derive(Debug, Clone)]
pub struct KexecStockPlan {
    pub entry_phys: u32,
    pub arch_flags: usize,
    pub mach_type: u32,
    pub atags_phys: u32,
    pub zimage_phys: u32,
    pub zimage_sha256: Digest,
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

/// Build the verified 1128-byte ARMv7 MMU-off hardware-quiesce + register-fixup shim
/// assembled from `board/mazda-gen1/kexec/kexec_stock_shim.S`.
///
/// The final 12 bytes (`[1116..1128]`) carry the parameterized `[mach_type, atags_phys, entry_phys]`
/// literal pool words loaded by the final `ldr r1/r2/pc` jump instructions.
pub fn build_arm_kexec_shim(
    mach_type: u32,
    atags_phys: u32,
    entry_phys: u32,
) -> [u8; ARM_SHIM_BYTES] {
    const { assert!((ARM_SHIM_BODY_WORDS.len() + 3) * 4 == ARM_SHIM_BYTES) };
    let mut out = [0u8; ARM_SHIM_BYTES];
    for (idx, word) in ARM_SHIM_BODY_WORDS.iter().enumerate() {
        out[idx * 4..idx * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    let tail_off = ARM_SHIM_BODY_WORDS.len() * 4;
    out[tail_off..tail_off + 4].copy_from_slice(&mach_type.to_le_bytes());
    out[tail_off + 4..tail_off + 8].copy_from_slice(&atags_phys.to_le_bytes());
    out[tail_off + 8..tail_off + 12].copy_from_slice(&entry_phys.to_le_bytes());
    out
}

/// Build the 4 KiB Segment-0 page containing exact IBC 1.68.21 ATAGS at byte offset `0x100`
/// (which lands at physical `0x10000100`).
pub fn build_ibc_atags_page(
    revision: u32,
    mem_size_bytes: u32,
    initrd: Option<(u32, u32)>,
    cmdline: &str,
) -> Result<Vec<u8>, KexecStockError> {
    if mem_size_bytes < 64 * 1024 * 1024 || !mem_size_bytes.is_multiple_of(1024 * 1024) {
        return Err(KexecStockError::InvalidInput(format!(
            "invalid mem_size_bytes 0x{mem_size_bytes:08x} (expected MiB-aligned >= 64 MiB)"
        )));
    }
    if cmdline.len() > MAX_STOCK_CMDLINE_BYTES {
        return Err(KexecStockError::InvalidInput(format!(
            "cmdline too long ({} bytes > max {MAX_STOCK_CMDLINE_BYTES})",
            cmdline.len()
        )));
    }
    if cmdline.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return Err(KexecStockError::InvalidInput(
            "cmdline must contain only printable ASCII without NUL bytes".to_string(),
        ));
    }

    let mut page = vec![0u8; KEXEC_PAGE_SIZE];
    let mut pos = ATAGS_PAGE_OFFSET;

    fn push_u32(page: &mut [u8], pos: &mut usize, val: u32) -> Result<(), KexecStockError> {
        if *pos + 4 > page.len() {
            return Err(KexecStockError::InvalidInput(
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

    // ATAG_INITRD2 (4 words — matches IBC 1.68.21 unconditionally)
    let (initrd_start, initrd_size) = initrd.unwrap_or((0, 0));
    push_u32(&mut page, &mut pos, 4)?;
    push_u32(&mut page, &mut pos, ATAG_INITRD2)?;
    push_u32(&mut page, &mut pos, initrd_start)?;
    push_u32(&mut page, &mut pos, initrd_size)?;

    // ATAG_CMDLINE (2 header words + 4-byte-padded NUL-terminated string)
    if !cmdline.is_empty() {
        let raw_len = cmdline.len() + 1; // include NUL terminator
        let padded_len = (raw_len + 3) & !3;
        let words = 2 + (padded_len / 4);
        push_u32(&mut page, &mut pos, words as u32)?;
        push_u32(&mut page, &mut pos, ATAG_CMDLINE)?;
        if pos + padded_len > page.len() {
            return Err(KexecStockError::InvalidInput(
                "ATAG_CMDLINE overflows 4 KiB page".to_string(),
            ));
        }
        page[pos..pos + cmdline.len()].copy_from_slice(cmdline.as_bytes());
        // Remaining bytes up to pos + padded_len are already zeroed.
        pos += padded_len;
    }

    // ATAG_NONE (2 zero words)
    push_u32(&mut page, &mut pos, 0)?;
    push_u32(&mut page, &mut pos, ATAG_NONE)?;

    Ok(page)
}

/// Validate all Stock 3.0.35 inputs and assemble a verified, page-aligned, non-overlapping
/// [`KexecStockPlan`] matching Linux `kernel/kexec_core.c` constraints.
pub fn plan_stock_kexec(inputs: StockKexecInputs) -> Result<KexecStockPlan, KexecStockError> {
    if inputs.zimage.len() < 48 {
        return Err(KexecStockError::InvalidInput(format!(
            "Stock zImage too small ({} bytes; need >= 48)",
            inputs.zimage.len()
        )));
    }
    if inputs.zimage[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] != ARM_ZIMAGE_MAGIC_LE {
        return Err(KexecStockError::InvalidInput(
            "Stock zImage missing ARM zImage magic 0x016f2818 at offset 0x24".to_string(),
        ));
    }

    let zimage_max = if inputs.initrd.is_some() {
        MAX_STOCK_ZIMAGE_WITH_INITRD
    } else {
        MAX_STOCK_ZIMAGE_SOLO
    };
    if inputs.zimage.len() > zimage_max {
        return Err(KexecStockError::InvalidInput(format!(
            "Stock zImage size {} bytes exceeds safe ceiling {zimage_max} bytes",
            inputs.zimage.len()
        )));
    }

    let zimage_sha256 = Sha256::hash_bytes(&inputs.zimage);
    if let Some(expected) = inputs.expected_zimage_sha256
        && zimage_sha256 != expected
    {
        return Err(KexecStockError::IntegrityMismatch(format!(
            "Stock zImage SHA-256 mismatch: got {zimage_sha256}, expected {expected}"
        )));
    }

    let (initrd_spec, initrd_atag, initrd_sha256) = match inputs.initrd {
        Some(buf) => {
            if buf.is_empty() || buf.len() > MAX_STOCK_INITRD_BYTES {
                return Err(KexecStockError::InvalidInput(format!(
                    "Stock initrd size {} bytes outside [1, {MAX_STOCK_INITRD_BYTES}]",
                    buf.len()
                )));
            }
            let digest = Sha256::hash_bytes(&buf);
            if let Some(expected) = inputs.expected_initrd_sha256
                && digest != expected
            {
                return Err(KexecStockError::IntegrityMismatch(format!(
                    "Stock initrd SHA-256 mismatch: got {digest}, expected {expected}"
                )));
            }
            let mem_size = align_up_page(buf.len())
                .ok_or_else(|| KexecStockError::InvalidInput("initrd size overflow".to_string()))?;
            let atag_size = u32::try_from(buf.len())
                .map_err(|_| KexecStockError::InvalidInput("initrd exceeds u32".to_string()))?;
            (
                Some(KexecSegmentSpec {
                    name: "stock-initrd",
                    phys_addr: PHYS_STOCK_INITRD,
                    mem_size,
                    data: buf,
                }),
                Some((PHYS_STOCK_INITRD, atag_size)),
                Some(digest),
            )
        }
        None => {
            if inputs.expected_initrd_sha256.is_some() {
                return Err(KexecStockError::InvalidInput(
                    "--initrd-sha256 was provided without --initrd".to_string(),
                ));
            }
            (None, None, None)
        }
    };

    let atags_page = build_ibc_atags_page(
        inputs.revision,
        inputs.mem_size_bytes,
        initrd_atag,
        &inputs.cmdline,
    )?;
    let shim = build_arm_kexec_shim(inputs.mach_type, PHYS_ATAGS_ADDR, PHYS_STOCK_ZIMAGE);
    let zimage_memsz = align_up_page(inputs.zimage.len())
        .ok_or_else(|| KexecStockError::InvalidInput("zImage size overflow".to_string()))?;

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
            data: inputs.zimage,
        },
    ];
    if let Some(ird) = initrd_spec {
        segments.push(ird);
    }

    validate_kexec_segments(&segments)?;

    Ok(KexecStockPlan {
        entry_phys: PHYS_SHIM_PAGE,
        arch_flags: KEXEC_ARCH_ARM,
        mach_type: inputs.mach_type,
        atags_phys: PHYS_ATAGS_ADDR,
        zimage_phys: PHYS_STOCK_ZIMAGE,
        zimage_sha256,
        initrd_sha256,
        segments,
    })
}

/// Enforce every `kernel/kexec_core.c:sanity_check_segment_list` invariant up front.
pub fn validate_kexec_segments(segments: &[KexecSegmentSpec]) -> Result<(), KexecStockError> {
    if segments.is_empty() || segments.len() > 16 {
        return Err(KexecStockError::InvalidInput(format!(
            "invalid kexec segment count {} (must be 1..=16)",
            segments.len()
        )));
    }
    for (idx, seg) in segments.iter().enumerate() {
        if !(seg.phys_addr as usize).is_multiple_of(KEXEC_PAGE_SIZE)
            || !seg.mem_size.is_multiple_of(KEXEC_PAGE_SIZE)
            || seg.mem_size == 0
            || seg.data.len() > seg.mem_size
        {
            return Err(KexecStockError::InvalidInput(format!(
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
            .ok_or_else(|| KexecStockError::InvalidInput("segment end overflow".to_string()))?;
        for prev in &segments[..idx] {
            let pstart = u64::from(prev.phys_addr);
            let pend = pstart + prev.mem_size as u64;
            if mend > pstart && mstart < pend {
                return Err(KexecStockError::InvalidInput(format!(
                    "kexec segment overlap between {} [0x{:08x}..0x{:08x}) and {} [0x{:08x}..0x{:08x})",
                    prev.name, pstart, pend, seg.name, mstart, mend
                )));
            }
        }
    }
    Ok(())
}

/// Extracted Stock 3.0.35 payloads from a read-only factory `ffx00` backup image.
#[derive(Debug, Clone)]
pub struct ExtractedToobStock {
    pub factory_sector0: [u8; TOOB_SECTOR_SIZE],
    pub zimage: Vec<u8>,
    pub initrd: Option<Vec<u8>>,
    pub cmdline: String,
}

/// Read-only extraction of Stock 3.0.35 `zImage`, optional `initrd`, and `cmdline` from an
/// off-device/SD factory `ffx00` backup image using its sector-0 `"TOOB"` header.
pub fn extract_stock_from_toob_image(path: &Path) -> Result<ExtractedToobStock, KexecStockError> {
    let raw = read_regular_bounded(path, MAX_TOOB_IMAGE_BYTES)?;
    extract_stock_from_toob_bytes(&raw)
}

/// Pure slice variant of [`extract_stock_from_toob_image`] for deterministic unit tests.
pub fn extract_stock_from_toob_bytes(image: &[u8]) -> Result<ExtractedToobStock, KexecStockError> {
    if image.len() < TOOB_SECTOR_SIZE || !image.len().is_multiple_of(TOOB_SECTOR_SIZE) {
        return Err(KexecStockError::InvalidInput(format!(
            "TOOB image size {} bytes is not a non-empty 512-byte multiple",
            image.len()
        )));
    }
    let magic = u32::from_le_bytes(image[0..4].try_into().unwrap());
    if magic != TOOB_MAGIC {
        return Err(KexecStockError::InvalidInput(format!(
            "sector 0 missing TOOB magic (got 0x{magic:08x}, expected 0x{TOOB_MAGIC:08x})"
        )));
    }
    let count = u32::from_le_bytes(image[4..8].try_into().unwrap()) as usize;
    let max_entries = (TOOB_SECTOR_SIZE - TOOB_ENTRIES_OFF) / TOOB_ENTRY_SIZE;
    if count == 0 || count > max_entries {
        return Err(KexecStockError::InvalidInput(format!(
            "invalid TOOB entry count {count} (must be 1..={max_entries})"
        )));
    }

    let total_sectors = image.len() / TOOB_SECTOR_SIZE;
    let mut zimage: Option<Vec<u8>> = None;
    let mut initrd: Option<Vec<u8>> = None;
    let mut cmdline: Option<String> = None;

    for i in 0..count {
        let off = TOOB_ENTRIES_OFF + i * TOOB_ENTRY_SIZE;
        let kind = u32::from_le_bytes(image[off..off + 4].try_into().unwrap());
        let entry_sz = u32::from_le_bytes(image[off + 4..off + 8].try_into().unwrap()) as usize;
        let payload_bytes =
            u32::from_le_bytes(image[off + 8..off + 12].try_into().unwrap()) as usize;
        let start_sector =
            u32::from_le_bytes(image[off + 12..off + 16].try_into().unwrap()) as usize;
        let num_sectors =
            u32::from_le_bytes(image[off + 16..off + 20].try_into().unwrap()) as usize;

        if entry_sz != TOOB_ENTRY_SIZE {
            return Err(KexecStockError::InvalidInput(format!(
                "TOOB entry[{i}] invalid entry_size {entry_sz} (expected {TOOB_ENTRY_SIZE})"
            )));
        }
        let end_sector = start_sector
            .checked_add(num_sectors)
            .ok_or_else(|| KexecStockError::InvalidInput("TOOB sector overflow".to_string()))?;
        if start_sector == 0 || num_sectors == 0 || end_sector > total_sectors {
            return Err(KexecStockError::InvalidInput(format!(
                "TOOB entry[{i}] sectors [{start_sector}..{end_sector}) outside 1..{total_sectors}"
            )));
        }
        let max_bytes = num_sectors * TOOB_SECTOR_SIZE;
        if payload_bytes == 0 || payload_bytes > max_bytes {
            return Err(KexecStockError::InvalidInput(format!(
                "TOOB entry[{i}] payload_bytes {payload_bytes} outside [1, {max_bytes}]"
            )));
        }
        let byte_start = start_sector * TOOB_SECTOR_SIZE;
        let slice = &image[byte_start..byte_start + payload_bytes];

        match kind {
            0 => {
                if zimage.is_some() {
                    return Err(KexecStockError::InvalidInput(
                        "duplicate TOOB type=0 (kernel) entry".to_string(),
                    ));
                }
                zimage = Some(slice.to_vec());
            }
            1 => {
                if initrd.is_some() {
                    return Err(KexecStockError::InvalidInput(
                        "duplicate TOOB type=1 (initrd) entry".to_string(),
                    ));
                }
                initrd = Some(slice.to_vec());
            }
            2 => {
                if cmdline.is_some() {
                    return Err(KexecStockError::InvalidInput(
                        "duplicate TOOB type=2 (cmdline) entry".to_string(),
                    ));
                }
                let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                let s = std::str::from_utf8(&slice[..end]).map_err(|e| {
                    KexecStockError::InvalidInput(format!("non-UTF-8 cmdline: {e}"))
                })?;
                cmdline = Some(s.trim_end_matches(['\r', '\n']).to_string());
            }
            _ => {}
        }
    }

    let zimage = zimage.ok_or_else(|| {
        KexecStockError::InvalidInput("TOOB image missing type=0 kernel entry".to_string())
    })?;
    let mut factory_sector0 = [0u8; TOOB_SECTOR_SIZE];
    factory_sector0.copy_from_slice(&image[..TOOB_SECTOR_SIZE]);
    Ok(ExtractedToobStock {
        factory_sector0,
        zimage,
        initrd,
        cmdline: cmdline.unwrap_or_default(),
    })
}

/// Read a bounded regular file with `O_NOFOLLOW | O_CLOEXEC` (rejects symlinks/devices).
pub fn read_regular_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, KexecStockError> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| KexecStockError::Io(format!("open {}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| KexecStockError::Io(format!("stat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(KexecStockError::InvalidInput(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(KexecStockError::InvalidInput(format!(
            "{} is {} bytes (exceeds limit {max_bytes})",
            path.display(),
            meta.len()
        )));
    }
    let mut out = Vec::with_capacity(meta.len() as usize);
    let mut limited = file.take(max_bytes + 1);
    limited
        .read_to_end(&mut out)
        .map_err(|e| KexecStockError::Io(format!("read {}: {e}", path.display())))?;
    if out.len() as u64 > max_bytes {
        return Err(KexecStockError::InvalidInput(format!(
            "{} grew beyond {max_bytes} bytes during read",
            path.display()
        )));
    }
    Ok(out)
}

/// Perform a read-only 1-sector (`512 B`) cache-dropped read on `dev_path` (normally
/// `/dev/mmcblk0`) so Linux's `mmc_blk_part_switch()` switches eMMC `EXT_CSD[179]
/// PARTITION_ACCESS` back from `2` (`mmcblk0boot1`) to `0` (user area) before jumping into
/// Stock 3.0.35.
///
/// Returns `Ok(false)` when `dev_path` does not exist (e.g., SD-only / Phase 2A builds with
/// `&usdhc3` disabled), `Ok(true)` when switched cleanly, and fails closed on symlinks or I/O
/// errors when the device node is present.
pub fn switch_emmc_to_user_area(dev_path: &Path) -> Result<bool, KexecStockError> {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    let sym = match std::fs::symlink_metadata(dev_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(KexecStockError::Io(format!(
                "lstat {}: {e}",
                dev_path.display()
            )));
        }
    };
    if sym.file_type().is_symlink() {
        return Err(KexecStockError::InvalidInput(format!(
            "refusing symlink eMMC path {}",
            dev_path.display()
        )));
    }

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dev_path)
        .map_err(|e| KexecStockError::Io(format!("open {} RO: {e}", dev_path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| KexecStockError::Io(format!("fstat {}: {e}", dev_path.display())))?;
    let ft = meta.file_type();
    if !ft.is_block_device() && !ft.is_file() {
        return Err(KexecStockError::InvalidInput(format!(
            "{} is neither a block device nor a regular file",
            dev_path.display()
        )));
    }

    #[cfg(target_os = "linux")]
    if ft.is_block_device() {
        use std::os::fd::AsRawFd;
        // Linux UAPI `BLKFLSBUF` = `_IO(0x12, 97)` = `0x1261` (read-only cache invalidation so
        // the 512 B read below bypasses clean page cache and issues a real hardware CMD17 ->
        // `mmc_blk_part_switch(card, 0)`!).
        const BLKFLSBUF: libc::c_ulong = 0x1261;
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKFLSBUF as _, 0) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(KexecStockError::Io(format!(
                "BLKFLSBUF {} failed: {err}",
                dev_path.display()
            )));
        }
    }

    let mut sector = [0u8; TOOB_SECTOR_SIZE];
    file.read_exact(&mut sector).map_err(|e| {
        KexecStockError::Io(format!(
            "read 512 B from {} to switch eMMC PARTITION_ACCESS=0: {e}",
            dev_path.display()
        ))
    })?;
    Ok(true)
}

/// Testable boundary for `SYS_kexec_load` + `sync()` + eMMC `PARTITION_ACCESS=0` + `LINUX_REBOOT_CMD_KEXEC`.
pub trait KexecTransport {
    fn kexec_load(&mut self, plan: &KexecStockPlan) -> Result<(), KexecStockError>;
    fn sync_fs(&mut self);
    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecStockError>;
    fn reboot_kexec(&mut self) -> Result<(), KexecStockError>;
}

/// Execute a validated [`KexecStockPlan`] through `transport`.
/// When `load_only` is `true`, calls only `kexec_load` without triggering `reboot_kexec`.
pub fn execute_stock_kexec(
    plan: &KexecStockPlan,
    transport: &mut dyn KexecTransport,
    load_only: bool,
) -> Result<(), KexecStockError> {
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

/// Execute a validated [`KexecStockPlan`] directly from Stock Linux `3.0.35` (`CONFIG_KEXEC=n`)
/// via `oc_kexec_jump.ko` (`GLKX_FLAG_STOCK_PID1` + Page-0 `"SP1H"` handoff) with zero Linux `7`
/// hop in between.
///
/// Enforces fail-closed `.modinfo` capability verification (`glkx_abi=v2_cached` +
/// `glkx_stock_pid1=1`), storage quiesce, LVDS PWM=0 blanking (on Linux), and automatic `GLK2`
/// header scrubbing + RW mount restore if `SYS_init_module` returns an error.
pub fn execute_stock_pid1_via_module(
    plan: &KexecStockPlan,
    module_path: &Path,
    module_bytes: &[u8],
    platform: &mut dyn crate::platform::ChainloadPlatform,
) -> Result<crate::stager::StagedSummary, KexecStockError> {
    validate_kexec_segments(&plan.segments)?;
    if !crate::stager::module_supports_glk2_cached(module_bytes)
        || !crate::stager::module_supports_stock_pid1(module_bytes)
    {
        return Err(KexecStockError::InvalidInput(
            "oc_kexec_jump.ko lacks required glkx_abi=v2_cached / glkx_stock_pid1=1 ABI markers"
                .to_string(),
        ));
    }
    let (staged_plan, prepared) = crate::stager::prepare_stock_pid1_stage_payload(plan)
        .map_err(|e| KexecStockError::InvalidInput(format!("prepare SP1H payload: {e}")))?;

    platform
        .quiesce_storage()
        .map_err(|e| KexecStockError::Syscall(format!("quiesce storage: {e}")))?;

    let summary = match platform.stage_kernel_cached_v2(prepared, &staged_plan) {
        Ok(s) => s,
        Err(e) => {
            let _ = platform.clear_staged_kernel();
            let _ = platform.restore_storage();
            return Err(KexecStockError::Syscall(format!(
                "stage GLKX_FLAG_STOCK_PID1 header: {e}"
            )));
        }
    };

    let empty_path = Path::new("");
    let req = crate::platform::KexecRequest {
        module_bytes,
        module_path,
        kernel_path: empty_path,
        dtb_path: empty_path,
        initramfs_path: None,
        cmdline: None,
        module_params: "",
    };
    // Note: LinuxPlatform::kexec_load_module pauses Stock `lvds_service` (RAII SIGSTOP/SIGCONT)
    // and runs the 75 ms PWM=0 + 2x MAX9259/MAX9260 HDCP-off disarm right before SYS_init_module.
    if let Err(e) = platform.kexec_load_module(&req) {
        let _ = platform.clear_staged_kernel();
        let _ = platform.restore_storage();
        return Err(KexecStockError::Syscall(format!(
            "oc_kexec_jump.ko GLKX_FLAG_STOCK_PID1 load failed: {e}"
        )));
    }
    Ok(summary)
}

/// Native Linux `SYS_kexec_load` + `SYS_reboot(LINUX_REBOOT_CMD_KEXEC)` transport.
#[cfg(target_os = "linux")]
pub struct LinuxKexecTransport;

#[cfg(target_os = "linux")]
#[repr(C)]
struct RawKexecSegment {
    buf: *const libc::c_void,
    bufsz: libc::size_t,
    mem: *const libc::c_void,
    memsz: libc::size_t,
}

/// Mazda Gen-1 11-byte write-only LVDS backlight PWM=0 frame (`0..=10_000`, checksum `0x87`).
pub const LVDS_BACKLIGHT_BLANK_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, 0x00, 0x00, 0x87,
];
/// MAX9259 serializer HDCP-off command (`0x79 0x80 0x95 0x01 0x00`).
pub const LVDS_SER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x80, 0x95, 0x01, 0x00];
/// MAX9260 deserializer HDCP-off command (`0x79 0x90 0x95 0x01 0x00`).
pub const LVDS_DESER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x90, 0x95, 0x01, 0x00];
/// Inter-frame settle delay (ms) between pre-kexec LVDS blank and HDCP-off frames.
pub const LVDS_PRE_KEXEC_FRAME_GAP_MS: u64 = 15;
/// Number of MAX9259/MAX9260 HDCP-off passes issued before kexec handover.
pub const LVDS_PRE_KEXEC_HDCP_OFF_PASSES: usize = 2;
/// Stock `74.00.324A` LVDS daemon process `comm` name paused across pre-kexec UART1 disarm.
pub const STOCK_LVDS_SERVICE_COMM: &str = "lvds_service";

/// Execute the silicon-proven pre-kexec LVDS disarm sequence:
/// `PWM=0` (`15 ms`) -> `2×` (`SER_HDCP_OFF` `15 ms` -> `DESER_HDCP_OFF` `15 ms`) = `75 ms`.
///
/// Disarms Stock `74.00.324A`'s active MAX9259/MAX9260 HDCP cipher cleanly BEFORE
/// `oc_kexec_jump.ko` / `SYS_reboot(KEXEC)` resets IPU1/LDB so Stage 2 boots with 0-snow video.
pub fn run_lvds_pre_kexec_disarm<W, S>(mut write_frame: W, mut sleep_ms: S) -> bool
where
    W: FnMut(&[u8]) -> bool,
    S: FnMut(u64),
{
    if !write_frame(&LVDS_BACKLIGHT_BLANK_CMD) {
        return false;
    }
    sleep_ms(LVDS_PRE_KEXEC_FRAME_GAP_MS);
    for _ in 0..LVDS_PRE_KEXEC_HDCP_OFF_PASSES {
        for frame in [
            LVDS_SER_HDCP_OFF_CMD.as_slice(),
            LVDS_DESER_HDCP_OFF_CMD.as_slice(),
        ] {
            if !write_frame(frame) {
                return false;
            }
            sleep_ms(LVDS_PRE_KEXEC_FRAME_GAP_MS);
        }
    }
    true
}

/// Read `/proc/<pid>/comm` (rejecting symlinks/non-files) and check exact match with `target_comm`.
fn proc_pid_comm_matches(proc_dir: &Path, pid: u32, target_comm: &str) -> bool {
    let comm_path = proc_dir.join(pid.to_string()).join("comm");
    let Ok(meta) = std::fs::symlink_metadata(&comm_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return false;
    }
    std::fs::read_to_string(&comm_path)
        .map(|raw| raw.trim_end_matches(['\n', '\r']) == target_comm)
        .unwrap_or(false)
}

/// Discover non-PID-1, non-self PIDs under `proc_dir` whose `/proc/<pid>/comm` equals
/// `target_comm` (rejecting symlinks and non-numeric entries).
pub fn discover_pids_by_comm(proc_dir: &Path, target_comm: &str, self_pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(proc_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let fname = entry.file_name();
        let Some(s) = fname.to_str() else { continue };
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = s.parse::<u32>() else { continue };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        if proc_pid_comm_matches(proc_dir, pid, target_comm) {
            out.push(pid);
        }
    }
    out.sort_unstable();
    out
}

/// RAII guard that pauses Stock `74.00.324A`'s `lvds_service` (`SIGSTOP`) so it cannot collide on
/// `/dev/ttymxc0` during the 75 ms pre-kexec HDCP-off disarm window, and sends `SIGCONT` on `Drop`
/// (verifying `/proc/<pid>/comm` still matches to prevent signaling a reused PID) if kexec fails.
pub struct LvdsServicePauseGuard<O: crate::platform::ProcessQuiesceOps> {
    proc_dir: PathBuf,
    target_comm: &'static str,
    stopped_pids: Vec<u32>,
    ops: O,
}

impl<O: crate::platform::ProcessQuiesceOps> LvdsServicePauseGuard<O> {
    const STOP_POLL_MS: u64 = 5;
    const STOP_MAX_POLLS: usize = 4; // up to 20 ms
    const UART_DRAIN_MS: u64 = 5;

    pub fn pause_matching(
        proc_dir: &Path,
        target_comm: &'static str,
        self_pid: u32,
        mut ops: O,
    ) -> Self {
        let candidates = discover_pids_by_comm(proc_dir, target_comm, self_pid);
        let mut stopped_pids = Vec::new();
        for pid in candidates {
            match ops.sigstop(pid) {
                Ok(true) => stopped_pids.push(pid),
                Ok(false) => {}
                Err(e) => {
                    eprintln!("WARN: lvds_service SIGSTOP pid {pid} failed: {e}");
                }
            }
        }
        if !stopped_pids.is_empty() {
            for _ in 0..Self::STOP_MAX_POLLS {
                if stopped_pids
                    .iter()
                    .all(|&pid| crate::platform::is_pid_fully_stopped_or_gone(proc_dir, pid))
                {
                    break;
                }
                ops.sleep_ms(Self::STOP_POLL_MS);
            }
            ops.sleep_ms(Self::UART_DRAIN_MS);
        }
        Self {
            proc_dir: proc_dir.to_path_buf(),
            target_comm,
            stopped_pids,
            ops,
        }
    }

    pub fn stopped_pids(&self) -> &[u32] {
        &self.stopped_pids
    }

    pub fn ops(&self) -> &O {
        &self.ops
    }
}

impl<O: crate::platform::ProcessQuiesceOps> Drop for LvdsServicePauseGuard<O> {
    fn drop(&mut self) {
        for pid in self.stopped_pids.drain(..).rev() {
            if proc_pid_comm_matches(&self.proc_dir, pid, self.target_comm) {
                self.ops.sigcont(pid);
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl LvdsServicePauseGuard<crate::platform::LinuxProcessQuiesceOps> {
    pub fn pause_stock_lvds_service() -> Self {
        Self::pause_matching(
            Path::new("/proc"),
            STOCK_LVDS_SERVICE_COMM,
            std::process::id(),
            crate::platform::LinuxProcessQuiesceOps,
        )
    }
}

/// Best-effort write-only LVDS PWM=0 blanking + 2-pass MAX9259/MAX9260 HDCP-off disarm
/// (`230400 8E1`, `CREAD=0`, zero touch RX; `75 ms` total) BEFORE `oc_kexec_jump.ko` /
/// `SYS_reboot(LINUX_REBOOT_CMD_KEXEC)` resets IPU1/2 and drops `GPIO5_IO20`, eliminating both
/// pulsing static AND warm-Stock MAX9260 HDCP snow on Stock `3.0.35` Stage 2 / Linux 7 handovers.
#[cfg(target_os = "linux")]
pub fn blank_lvds_backlight_with_stopped_count(stopped_lvds_service: usize) {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::time::Duration;

    const TCGETS: usize = 0x5401;
    const TCSETS: usize = 0x5402;
    const B230400: u32 = 0o010003;
    const CBAUD: u32 = 0o010017;
    const CSIZE: u32 = 0o000060;
    const CS8: u32 = 0o000060;
    const CREAD: u32 = 0o000200;
    const PARENB: u32 = 0o000400;
    const PARODD: u32 = 0o001000;
    const CSTOPB: u32 = 0o000100;
    const CLOCAL: u32 = 0o004000;
    const CRTSCTS: u32 = 0o20000000000;

    #[repr(C)]
    struct KernelTermios {
        c_iflag: u32,
        c_oflag: u32,
        c_cflag: u32,
        c_lflag: u32,
        c_line: u8,
        c_cc: [u8; 19],
    }
    const _: () = assert!(std::mem::size_of::<KernelTermios>() == 36);

    let file = match OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open("/dev/ttymxc0")
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!(
                "mzd-carrier: lvds pre-kexec blank+hdcp-off skipped (/dev/ttymxc0 absent; stopped_lvds_service={stopped_lvds_service})"
            );
            return;
        }
        Err(e) => {
            eprintln!(
                "mzd-carrier: lvds pre-kexec blank+hdcp-off failed (stopped_lvds_service={stopped_lvds_service}): open /dev/ttymxc0: {e}"
            );
            return;
        }
    };
    let fd = file.as_raw_fd();
    // SAFETY: Zeroed 36-byte Linux kernel UAPI `struct termios` matches glibc and musl on ARMv7/x86_64/AArch64.
    let mut tio: KernelTermios = unsafe { std::mem::zeroed() };
    // SAFETY: Valid open write-only TTY fd and initialized KernelTermios pointer.
    if unsafe { libc::ioctl(fd, TCGETS as _, &mut tio) } == 0 {
        tio.c_iflag = 0;
        tio.c_oflag = 0;
        tio.c_lflag = 0;
        tio.c_cflag = (tio.c_cflag & !(CSIZE | PARODD | CSTOPB | CRTSCTS | CBAUD | CREAD))
            | CS8
            | PARENB
            | CLOCAL
            | B230400;
        if unsafe { libc::ioctl(fd, TCSETS as _, &tio) } != 0 {
            eprintln!(
                "mzd-carrier: lvds pre-kexec TCSETS /dev/ttymxc0 warn (stopped_lvds_service={stopped_lvds_service}): {}",
                std::io::Error::last_os_error()
            );
        }
    }
    let mut write_err: Option<String> = None;
    let ok = run_lvds_pre_kexec_disarm(
        |frame| {
            let mut off = 0usize;
            while off < frame.len() {
                // SAFETY: Valid open write-only TTY fd and bounded slice.
                let n = unsafe {
                    libc::write(
                        fd,
                        frame[off..].as_ptr().cast::<libc::c_void>(),
                        frame.len() - off,
                    )
                };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    write_err = Some(format!("write /dev/ttymxc0: {err}"));
                    return false;
                }
                if n == 0 {
                    write_err = Some("zero-byte write on /dev/ttymxc0".to_string());
                    return false;
                }
                off += n as usize;
            }
            true
        },
        |ms| std::thread::sleep(Duration::from_millis(ms)),
    );
    if ok {
        eprintln!(
            "mzd-carrier: lvds pre-kexec blank+hdcp-off ok (stopped_lvds_service={stopped_lvds_service})"
        );
    } else {
        eprintln!(
            "mzd-carrier: lvds pre-kexec blank+hdcp-off failed (stopped_lvds_service={stopped_lvds_service}): {}",
            write_err.as_deref().unwrap_or("incomplete sequence")
        );
    }
}

/// Convenience wrapper for callers without an already-constructed [`LvdsServicePauseGuard`]:
/// pauses Stock `lvds_service` (`SIGSTOP` -> RAII `SIGCONT`) across the 75 ms PWM=0 + 2-pass
/// MAX9259/MAX9260 HDCP-off disarm.
#[cfg(target_os = "linux")]
pub fn blank_lvds_backlight_best_effort() {
    let lvds_guard = LvdsServicePauseGuard::pause_stock_lvds_service();
    blank_lvds_backlight_with_stopped_count(lvds_guard.stopped_pids().len());
}

#[cfg(not(target_os = "linux"))]
pub fn blank_lvds_backlight_best_effort() {}

#[cfg(target_os = "linux")]
impl KexecTransport for LinuxKexecTransport {
    fn kexec_load(&mut self, plan: &KexecStockPlan) -> Result<(), KexecStockError> {
        let raw: Vec<RawKexecSegment> = plan
            .segments
            .iter()
            .map(|seg| RawKexecSegment {
                buf: seg.data.as_ptr().cast::<libc::c_void>(),
                bufsz: seg.data.len(),
                mem: seg.phys_addr as usize as *const libc::c_void,
                memsz: seg.mem_size,
            })
            .collect();

        let rc = unsafe {
            libc::syscall(
                libc::SYS_kexec_load,
                plan.entry_phys as libc::c_ulong,
                raw.len() as libc::c_ulong,
                raw.as_ptr(),
                plan.arch_flags as libc::c_ulong,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(KexecStockError::Syscall(format!(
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
            libc::sync();
        }
    }

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecStockError> {
        switch_emmc_to_user_area(Path::new(DEFAULT_EMMC_USER_DEV))?;
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecStockError> {
        let _lvds_guard = LvdsServicePauseGuard::pause_stock_lvds_service();
        blank_lvds_backlight_with_stopped_count(_lvds_guard.stopped_pids().len());
        let rc = unsafe {
            libc::syscall(
                libc::SYS_reboot,
                LINUX_REBOOT_MAGIC1 as libc::c_ulong,
                LINUX_REBOOT_MAGIC2 as libc::c_ulong,
                LINUX_REBOOT_CMD_KEXEC as libc::c_ulong,
                std::ptr::null::<libc::c_void>(),
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(KexecStockError::Syscall(format!(
                "SYS_reboot(LINUX_REBOOT_CMD_KEXEC) failed: {err}"
            )));
        }
        Ok(())
    }
}

/// Non-Linux host stub (fails closed on real syscalls; `--dry-run` works on all hosts).
#[cfg(not(target_os = "linux"))]
pub struct HostStubKexecTransport;

#[cfg(not(target_os = "linux"))]
impl KexecTransport for HostStubKexecTransport {
    fn kexec_load(&mut self, _plan: &KexecStockPlan) -> Result<(), KexecStockError> {
        Err(KexecStockError::UnsupportedHost(
            "SYS_kexec_load requires Linux ARMv7 with CONFIG_KEXEC=y".to_string(),
        ))
    }

    fn sync_fs(&mut self) {}

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecStockError> {
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecStockError> {
        Err(KexecStockError::UnsupportedHost(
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

/// Deterministic mock [`KexecTransport`] recording exact call order and segment specs.
#[derive(Debug, Default)]
pub struct MockKexecTransport {
    pub calls: Vec<String>,
    pub last_entry: Option<u32>,
    pub last_flags: Option<usize>,
    pub last_segments: Vec<(String, u32, usize, usize)>,
    pub load_error: Option<String>,
    pub reboot_error: Option<String>,
}

impl KexecTransport for MockKexecTransport {
    fn kexec_load(&mut self, plan: &KexecStockPlan) -> Result<(), KexecStockError> {
        self.calls.push("kexec_load".to_string());
        self.last_entry = Some(plan.entry_phys);
        self.last_flags = Some(plan.arch_flags);
        self.last_segments = plan
            .segments
            .iter()
            .map(|s| (s.name.to_string(), s.phys_addr, s.data.len(), s.mem_size))
            .collect();
        if let Some(ref e) = self.load_error {
            return Err(KexecStockError::Syscall(e.clone()));
        }
        Ok(())
    }

    fn sync_fs(&mut self) {
        self.calls.push("sync".to_string());
    }

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecStockError> {
        self.calls.push("prepare_emmc_user_area".to_string());
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecStockError> {
        self.calls.push("reboot_kexec".to_string());
        if let Some(ref e) = self.reboot_error {
            return Err(KexecStockError::Syscall(e.clone()));
        }
        Ok(())
    }
}
