// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared zero-dependency `MZB1` v2 512-byte atomic single-slot boot-control block for
//! Two-Stage `mzd-boot` (Issue #38).
//!
//! Storage layout inside eMMC hardware partition 2 (`/dev/mmcblk0boot1`, `1,024 KiB` on
//! Mazda Connect Gen-1 `MMC04G`):
//! - Sector `0` (`0x0000`) & Sector `4` (`0x0800`): reserved (retired legacy `GLC1`)
//! - **Sector `1` (`0x0200`) & Sector `5` (`0x0A00`): `MZB1` Copy A & Copy B** (this module)
//! - Sectors `2..=3` (`0x0400..0x07FF`) & `6..=7` (`0x0C00..0x0FFF`): `MZF1` factory anchor
//!
//! Invariants:
//! - Stage 1 NEVER writes `ext4` on `mmcblk0p3`/`mmcblk0p4`; ALL boot-counter increments,
//!   one-shot action clears, and 3-strike Stage 2 fallbacks are single-sector (`512 B`) atomic
//!   writes alternating between Copy A (sector `1`) and Copy B (sector `5`).
//! - Steady-state settled boots (`!trial_pending && boot_attempts == 0 && last_stage1_rc == OK`
//!   with `next_action == None`) perform **ZERO `mmcblk0boot1` writes**.
//! - Dual-sector arbitration always picks the CRC-32-valid v2 copy with the highest monotonic
//!   `seq: u64`; a power cut mid-write can corrupt at most one copy while the opposite sector
//!   remains intact.
//! - Binary wire layout and state machine match `boot/stage1/board/mazda/cmu_gen1/mzb1.h`
//!   byte-for-byte (enforced by compile-time `size_of`/`offset_of!` assertions, golden IEEE
//!   CRC-32 `0xDCDC286A`, and the shared 12-case truth-table tests).

#![forbid(unsafe_code)]

use crate::os_meta::DefaultOs;
use std::fmt;

/// 4-byte ASCII magic (`"MZB1"`, `0x31425A4D` little-endian).
pub const MZB1_MAGIC: [u8; 4] = *b"MZB1";
/// Retired legacy `MZB1` A/B schema version (recognized fail-closed for safe upgrade routing).
pub const MZB1_SCHEMA_VER_LEGACY_V1: u16 = 1;
/// Current single-slot `MZB1` binary schema version.
pub const MZB1_SCHEMA_VER: u16 = 2;
/// Exact on-disk sector size in bytes (`512 B`).
pub const MZB1_SIZE: usize = 512;
/// Offset of the trailing IEEE 802.3 CRC-32 field (`508`).
pub const MZB1_CRC_OFFSET: usize = 508;

/// `mmcblk0boot1` (eMMC hardware partition 2) sector indices for redundant `MZB1` copies.
pub const MZB1_SECTOR_A: u64 = 1;
pub const MZB1_SECTOR_B: u64 = 5;
/// Byte offsets inside `/dev/mmcblk0boot1` corresponding to sectors `1` and `5`.
pub const MZB1_OFFSET_A: u64 = MZB1_SECTOR_A * 512;
pub const MZB1_OFFSET_B: u64 = MZB1_SECTOR_B * 512;

/// Reserved `boot1` sectors owned by sibling headers (compile-time disjointness proof).
const BOOT1_RESERVED_LEGACY_A: u64 = 0;
const BOOT1_RESERVED_LEGACY_B: u64 = 4;
const BOOT1_RESERVED_ANCHOR_A_START: u64 = 2;
const BOOT1_RESERVED_ANCHOR_A_END: u64 = 3;
const BOOT1_RESERVED_ANCHOR_B_START: u64 = 6;
const BOOT1_RESERVED_ANCHOR_B_END: u64 = 7;

const _: () = {
    assert!(MZB1_SECTOR_A != BOOT1_RESERVED_LEGACY_A);
    assert!(MZB1_SECTOR_A != BOOT1_RESERVED_LEGACY_B);
    assert!(
        MZB1_SECTOR_A < BOOT1_RESERVED_ANCHOR_A_START
            || MZB1_SECTOR_A > BOOT1_RESERVED_ANCHOR_A_END
    );
    assert!(
        MZB1_SECTOR_A < BOOT1_RESERVED_ANCHOR_B_START
            || MZB1_SECTOR_A > BOOT1_RESERVED_ANCHOR_B_END
    );
    assert!(MZB1_SECTOR_B != BOOT1_RESERVED_LEGACY_A);
    assert!(MZB1_SECTOR_B != BOOT1_RESERVED_LEGACY_B);
    assert!(
        MZB1_SECTOR_B < BOOT1_RESERVED_ANCHOR_A_START
            || MZB1_SECTOR_B > BOOT1_RESERVED_ANCHOR_A_END
    );
    assert!(
        MZB1_SECTOR_B < BOOT1_RESERVED_ANCHOR_B_START
            || MZB1_SECTOR_B > BOOT1_RESERVED_ANCHOR_B_END
    );
    assert!(MZB1_SECTOR_A != MZB1_SECTOR_B);
    assert!(MZB1_OFFSET_A == 0x200);
    assert!(MZB1_OFFSET_B == 0xA00);
};

/// Optional Stage 1 flag: emit verbose UART2 diagnostics during boot.
pub const MZB1_FLAG_VERBOSE_UART: u16 = 0x0001;
/// Mask of all currently defined `flags` bits.
pub const MZB1_FLAGS_KNOWN_MASK: u16 = MZB1_FLAG_VERBOSE_UART;

/// Wire encoding for `trial_pending` at offset `0x010`.
pub const MZB1_TRIAL_SETTLED: u8 = 0;
pub const MZB1_TRIAL_PENDING: u8 = 1;

/// Default and permitted range for `max_attempts` (3-strike Stage 2 recovery).
pub const MZB1_DEFAULT_MAX_ATTEMPTS: u8 = 3;
pub const MZB1_MIN_ATTEMPTS: u8 = 1;
pub const MZB1_MAX_ATTEMPTS_CAP: u8 = 10;

/// Default MBR partition numbers (`p3` = 16 MiB kernel-RO Stage 2 + factory backups;
/// `p4` = ~1.97 GiB writable custom OS sandbox).
pub const MZB1_DEFAULT_STAGE2_PART: u8 = 3;
pub const MZB1_DEFAULT_OS_PART: u8 = 4;
pub const MZB1_MIN_DATA_PART: u8 = 3;
pub const MZB1_MAX_DATA_PART: u8 = 4;

/// Current Stage 1 ABI version understood by single-slot `boot/stage1/` (`MZB1 v2`).
pub const MZB1_STAGE1_ABI_V2: u32 = 2;

/// Stage 1 `last_stage1_rc` diagnostic codes persisted in `MZB1 v2`.
pub const MZB1_RC_OK: u32 = 0;
// 1 reserved (retired v1 MZB1_RC_ROLLED_BACK)
pub const MZB1_RC_STRIKE_EXHAUSTED: u32 = 2;
pub const MZB1_RC_OS_LOAD_ERR: u32 = 3;
pub const MZB1_RC_ABI_TOO_OLD: u32 = 4;
pub const MZB1_RC_STAGE2_LOAD_ERR: u32 = 5;
pub const MZB1_RC_STOCK_LOAD_ERR: u32 = 6;

/// Golden cross-language IEEE 802.3 CRC-32 locked between `mzb1.h` (`mzb1_v2_test.c`) and Rust.
pub const MZB1_GOLDEN_V2_CRC32: u32 = 0xDCDC_286A;

/// One-shot Stage 1 directive written by Stage 2 or a running OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Mzb1NextAction {
    /// Normal policy (`default_os` + settled/trial custom OS).
    None = 0,
    /// Clear directive atomically and enter Stage 2 interactive Boot Menu.
    BootMenu = 1,
    /// Clear directive atomically and boot factory Mazda Connect once.
    BootStock = 2,
    /// Clear directive atomically and boot custom OS once (even if `default_os == Stock`).
    BootCustomOnce = 3,
    /// Clear directive atomically, arm `trial_pending = true`, reset `boot_attempts = 0`, and boot custom OS.
    InstallComplete = 4,
}

impl Mzb1NextAction {
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::None),
            1 => Some(Self::BootMenu),
            2 => Some(Self::BootStock),
            3 => Some(Self::BootCustomOnce),
            4 => Some(Self::InstallComplete),
            _ => None,
        }
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Errors returned while validating, encoding, decoding, or arbitrating `MZB1 v2` blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mzb1Error {
    InvalidLength(usize),
    BadMagic([u8; 4]),
    UnsupportedSchema(u16),
    BadCrc { expected: u32, actual: u32 },
    InvalidTrialPending(u8),
    NonZeroReserved0(u8),
    InvalidDefaultOs(u8),
    InvalidNextAction(u8),
    InvalidMaxAttempts(u8),
    InvalidPartitionNum { field: &'static str, value: u8 },
    SeqOverflow,
    NoValidCopy,
}

impl fmt::Display for Mzb1Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength(n) => write!(f, "MZB1 sector must be {MZB1_SIZE} bytes, got {n}"),
            Self::BadMagic(m) => write!(f, "MZB1 bad magic: {m:02x?}"),
            Self::UnsupportedSchema(v) => write!(f, "MZB1 unsupported schema_ver={v}"),
            Self::BadCrc { expected, actual } => {
                write!(
                    f,
                    "MZB1 CRC-32 mismatch: expected 0x{expected:08x}, got 0x{actual:08x}"
                )
            }
            Self::InvalidTrialPending(v) => {
                write!(f, "MZB1 invalid trial_pending={v} (expected 0 or 1)")
            }
            Self::NonZeroReserved0(v) => {
                write!(f, "MZB1 reserved0 must be 0, got 0x{v:02x}")
            }
            Self::InvalidDefaultOs(v) => write!(f, "MZB1 invalid default_os={v}"),
            Self::InvalidNextAction(v) => write!(f, "MZB1 invalid next_action={v}"),
            Self::InvalidMaxAttempts(v) => {
                write!(
                    f,
                    "MZB1 invalid max_attempts={v} (expected {MZB1_MIN_ATTEMPTS}..={MZB1_MAX_ATTEMPTS_CAP})"
                )
            }
            Self::InvalidPartitionNum { field, value } => write!(
                f,
                "MZB1 invalid {field}={value} (expected {MZB1_MIN_DATA_PART}..={MZB1_MAX_DATA_PART})"
            ),
            Self::SeqOverflow => write!(f, "MZB1 monotonic seq overflow"),
            Self::NoValidCopy => {
                write!(f, "MZB1 neither sector 1 nor sector 5 contains a valid v2 copy")
            }
        }
    }
}

impl std::error::Error for Mzb1Error {}

/// Exact C-ABI `#[repr(C)]` layout mirroring `struct mzb1_block` in
/// `boot/stage1/board/mazda/cmu_gen1/mzb1.h` (512 bytes, zero implicit padding).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Mzb1Raw {
    pub magic: [u8; 4],
    pub schema_ver: u16,
    pub flags: u16,
    pub seq: u64,
    pub trial_pending: u8,
    pub reserved0: u8,
    pub default_os: u8,
    pub boot_attempts: u8,
    pub max_attempts: u8,
    pub next_action: u8,
    pub stage2_part_num: u8,
    pub os_part_num: u8,
    pub last_stage1_rc: u32,
    pub min_stage1_abi: u32,
    pub p3_start_lba: u64,
    pub p3_sectors: u64,
    pub p4_start_lba: u64,
    pub p4_sectors: u64,
    pub reserved: [u8; 444],
    pub crc32: u32,
}

const _: () = {
    assert!(std::mem::size_of::<Mzb1Raw>() == MZB1_SIZE);
    assert!(std::mem::offset_of!(Mzb1Raw, magic) == 0x000);
    assert!(std::mem::offset_of!(Mzb1Raw, schema_ver) == 0x004);
    assert!(std::mem::offset_of!(Mzb1Raw, flags) == 0x006);
    assert!(std::mem::offset_of!(Mzb1Raw, seq) == 0x008);
    assert!(std::mem::offset_of!(Mzb1Raw, trial_pending) == 0x010);
    assert!(std::mem::offset_of!(Mzb1Raw, reserved0) == 0x011);
    assert!(std::mem::offset_of!(Mzb1Raw, default_os) == 0x012);
    assert!(std::mem::offset_of!(Mzb1Raw, boot_attempts) == 0x013);
    assert!(std::mem::offset_of!(Mzb1Raw, max_attempts) == 0x014);
    assert!(std::mem::offset_of!(Mzb1Raw, next_action) == 0x015);
    assert!(std::mem::offset_of!(Mzb1Raw, stage2_part_num) == 0x016);
    assert!(std::mem::offset_of!(Mzb1Raw, os_part_num) == 0x017);
    assert!(std::mem::offset_of!(Mzb1Raw, last_stage1_rc) == 0x018);
    assert!(std::mem::offset_of!(Mzb1Raw, min_stage1_abi) == 0x01C);
    assert!(std::mem::offset_of!(Mzb1Raw, p3_start_lba) == 0x020);
    assert!(std::mem::offset_of!(Mzb1Raw, p3_sectors) == 0x028);
    assert!(std::mem::offset_of!(Mzb1Raw, p4_start_lba) == 0x030);
    assert!(std::mem::offset_of!(Mzb1Raw, p4_sectors) == 0x038);
    assert!(std::mem::offset_of!(Mzb1Raw, reserved) == 0x040);
    assert!(std::mem::offset_of!(Mzb1Raw, crc32) == MZB1_CRC_OFFSET);
};

/// Validated high-level single-slot `MZB1 v2` boot-control block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mzb1ControlBlock {
    pub schema_ver: u16,
    pub flags: u16,
    pub seq: u64,
    /// `false` = settled steady-state (zero `boot1` writes on boot); `true` = active 3-strike trial.
    pub trial_pending: bool,
    pub default_os: DefaultOs,
    pub boot_attempts: u8,
    pub max_attempts: u8,
    pub next_action: Mzb1NextAction,
    pub stage2_part_num: u8,
    pub os_part_num: u8,
    pub last_stage1_rc: u32,
    pub min_stage1_abi: u32,
    pub p3_start_lba: u64,
    pub p3_sectors: u64,
    pub p4_start_lba: u64,
    pub p4_sectors: u64,
}

impl Default for Mzb1ControlBlock {
    fn default() -> Self {
        Self {
            schema_ver: MZB1_SCHEMA_VER,
            flags: 0,
            seq: 1,
            trial_pending: false,
            default_os: DefaultOs::Custom,
            boot_attempts: 0,
            max_attempts: MZB1_DEFAULT_MAX_ATTEMPTS,
            next_action: Mzb1NextAction::None,
            stage2_part_num: MZB1_DEFAULT_STAGE2_PART,
            os_part_num: MZB1_DEFAULT_OS_PART,
            last_stage1_rc: MZB1_RC_OK,
            min_stage1_abi: MZB1_STAGE1_ABI_V2,
            p3_start_lba: 0,
            p3_sectors: 0,
            p4_start_lba: 0,
            p4_sectors: 0,
        }
    }
}

/// Result of arbitrating redundant `MZB1 v2` Copy A (sector `1`) and Copy B (sector `5`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mzb1Arbitration {
    /// Winning valid `MZB1 v2` block (highest monotonic `seq`).
    pub block: Mzb1ControlBlock,
    /// `mmcblk0boot1` sector (`1` or `5`) holding the winning copy.
    pub active_sector: u64,
    /// Opposite `mmcblk0boot1` sector (`5` or `1`) where the next atomic update must be written.
    pub next_write_sector: u64,
    /// Whether Copy A (sector `1`) passed magic/schema/CRC validation.
    pub copy_a_valid: bool,
    /// Whether Copy B (sector `5`) passed magic/schema/CRC validation.
    pub copy_b_valid: bool,
}

impl Mzb1Arbitration {
    /// True if exactly one copy was valid and the sibling sector was blank or torn.
    pub const fn has_torn_sibling(&self) -> bool {
        self.copy_a_valid ^ self.copy_b_valid
    }

    /// Increment `seq` monotonically, validate `updated`, and encode a 512-byte sector targeting
    /// `self.next_write_sector` (`1 <-> 5`).
    pub fn prepare_next_write(
        &self,
        mut updated: Mzb1ControlBlock,
    ) -> Result<(u64, [u8; MZB1_SIZE]), Mzb1Error> {
        let next_seq = self
            .block
            .seq
            .checked_add(1)
            .ok_or(Mzb1Error::SeqOverflow)?;
        updated.seq = next_seq;
        let bytes = updated.encode()?;
        Ok((self.next_write_sector, bytes))
    }
}

/// Pure-Rust mirror of Stage 1's single-slot boot decision state machine (`mzb1.h::mzb1_plan_boot`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mzb1Stage1Target {
    /// Boot the single custom OS on `os_part_num:/mzd-boot/os/boot/`, with `attempt` (`0` on
    /// settled steady-state zero-write boot, or `1..=max_attempts` during an active 3-strike trial).
    CustomOs { attempt: u8 },
    /// Enter Stage 2 Boot Menu / Recovery on `stage2_part_num`.
    Stage2 { reason_rc: u32 },
    /// Boot preserved factory Mazda Connect from `stage2_part_num:/mzd-boot/factory/`.
    Stock,
}

/// Outcome of evaluating a single Stage 1 boot cycle against an `Mzb1ControlBlock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mzb1Stage1Decision {
    pub target: Mzb1Stage1Target,
    /// Updated `MZB1 v2` block to commit atomically to `next_write_sector` (if `Some`).
    pub next_block: Option<Mzb1ControlBlock>,
}

/// Pure safe Rust IEEE 802.3 CRC-32 (`0xEDB88320` reflected polynomial, matching `mzb1_crc32_ieee`).
pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Fail-closed detector for a valid-CRC retired legacy `MZB1` `schema_ver == 1` sector
/// (exact mirror of `mzb1.h::mzb1_is_legacy_v1()`).
pub fn is_legacy_v1_sector(buf: &[u8]) -> bool {
    if buf.len() != MZB1_SIZE {
        return false;
    }
    if buf[0..4] != MZB1_MAGIC {
        return false;
    }
    let schema_ver = u16::from_le_bytes([buf[0x004], buf[0x005]]);
    if schema_ver != MZB1_SCHEMA_VER_LEGACY_V1 {
        return false;
    }
    let stored_crc = u32::from_le_bytes([
        buf[MZB1_CRC_OFFSET],
        buf[MZB1_CRC_OFFSET + 1],
        buf[MZB1_CRC_OFFSET + 2],
        buf[MZB1_CRC_OFFSET + 3],
    ]);
    crc32_ieee(&buf[..MZB1_CRC_OFFSET]) == stored_crc
}

/// Extract the highest `seq` among any valid-CRC legacy `MZB1 v1` copies (used to keep monotonic
/// `seq` moving forward when upgrading an existing `v1` car cleanly to `MZB1 v2`).
pub fn max_legacy_v1_seq(copy_a: &[u8; MZB1_SIZE], copy_b: &[u8; MZB1_SIZE]) -> Option<u64> {
    let seq_a = is_legacy_v1_sector(copy_a).then(|| {
        u64::from_le_bytes([
            copy_a[0x008],
            copy_a[0x009],
            copy_a[0x00A],
            copy_a[0x00B],
            copy_a[0x00C],
            copy_a[0x00D],
            copy_a[0x00E],
            copy_a[0x00F],
        ])
    });
    let seq_b = is_legacy_v1_sector(copy_b).then(|| {
        u64::from_le_bytes([
            copy_b[0x008],
            copy_b[0x009],
            copy_b[0x00A],
            copy_b[0x00B],
            copy_b[0x00C],
            copy_b[0x00D],
            copy_b[0x00E],
            copy_b[0x00F],
        ])
    });
    match (seq_a, seq_b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Extract preserved eMMC partition geometry, `default_os`, `max_attempts`, and `seq` from a
/// valid-CRC retired legacy `MZB1 v1` sector (`schema_ver == 1`) into a validated `MZB1 v2` block
/// for seamless power-cut-safe `v1 -> v2` in-place upgrade in Stage 2.
pub fn parse_legacy_v1_sector_for_upgrade(buf: &[u8; MZB1_SIZE]) -> Option<Mzb1ControlBlock> {
    if !is_legacy_v1_sector(buf) {
        return None;
    }
    let seq = u64::from_le_bytes(buf[0x008..0x010].try_into().ok()?);
    let default_os = u8_to_default_os(buf[0x012])?;
    let max_attempts = buf[0x014];
    let stage2_part_num = buf[0x016];
    let os_part_num = buf[0x017];
    let p3_start_lba = u64::from_le_bytes(buf[0x020..0x028].try_into().ok()?);
    let p3_sectors = u64::from_le_bytes(buf[0x028..0x030].try_into().ok()?);
    let p4_start_lba = u64::from_le_bytes(buf[0x030..0x038].try_into().ok()?);
    let p4_sectors = u64::from_le_bytes(buf[0x038..0x040].try_into().ok()?);
    let blk = Mzb1ControlBlock {
        schema_ver: MZB1_SCHEMA_VER,
        flags: 0,
        seq: seq.max(1),
        trial_pending: true,
        default_os,
        boot_attempts: 0,
        max_attempts,
        next_action: Mzb1NextAction::None,
        stage2_part_num,
        os_part_num,
        last_stage1_rc: MZB1_RC_OK,
        min_stage1_abi: MZB1_STAGE1_ABI_V2,
        p3_start_lba,
        p3_sectors,
        p4_start_lba,
        p4_sectors,
    };
    blk.validate().ok()?;
    Some(blk)
}

const fn default_os_to_u8(os: DefaultOs) -> u8 {
    match os {
        DefaultOs::Custom => 0,
        DefaultOs::Stock => 1,
    }
}

const fn u8_to_default_os(raw: u8) -> Option<DefaultOs> {
    match raw {
        0 => Some(DefaultOs::Custom),
        1 => Some(DefaultOs::Stock),
        _ => None,
    }
}

impl Mzb1ControlBlock {
    /// Validate all structural invariants before encoding or executing a Stage 1 step.
    pub fn validate(&self) -> Result<(), Mzb1Error> {
        if self.schema_ver != MZB1_SCHEMA_VER {
            return Err(Mzb1Error::UnsupportedSchema(self.schema_ver));
        }
        if self.max_attempts < MZB1_MIN_ATTEMPTS || self.max_attempts > MZB1_MAX_ATTEMPTS_CAP {
            return Err(Mzb1Error::InvalidMaxAttempts(self.max_attempts));
        }
        if self.stage2_part_num < MZB1_MIN_DATA_PART || self.stage2_part_num > MZB1_MAX_DATA_PART {
            return Err(Mzb1Error::InvalidPartitionNum {
                field: "stage2_part_num",
                value: self.stage2_part_num,
            });
        }
        if self.os_part_num < MZB1_MIN_DATA_PART || self.os_part_num > MZB1_MAX_DATA_PART {
            return Err(Mzb1Error::InvalidPartitionNum {
                field: "os_part_num",
                value: self.os_part_num,
            });
        }
        Ok(())
    }

    /// Encode this block into an exact 512-byte little-endian `MZB1 v2` sector with trailing CRC-32.
    pub fn encode(&self) -> Result<[u8; MZB1_SIZE], Mzb1Error> {
        self.validate()?;

        let mut buf = [0u8; MZB1_SIZE];
        buf[0x000..0x004].copy_from_slice(&MZB1_MAGIC);
        buf[0x004..0x006].copy_from_slice(&self.schema_ver.to_le_bytes());
        buf[0x006..0x008].copy_from_slice(&self.flags.to_le_bytes());
        buf[0x008..0x010].copy_from_slice(&self.seq.to_le_bytes());
        buf[0x010] = if self.trial_pending {
            MZB1_TRIAL_PENDING
        } else {
            MZB1_TRIAL_SETTLED
        };
        buf[0x011] = 0; // reserved0 strictly zero
        buf[0x012] = default_os_to_u8(self.default_os);
        buf[0x013] = self.boot_attempts;
        buf[0x014] = self.max_attempts;
        buf[0x015] = self.next_action.as_u8();
        buf[0x016] = self.stage2_part_num;
        buf[0x017] = self.os_part_num;
        buf[0x018..0x01C].copy_from_slice(&self.last_stage1_rc.to_le_bytes());
        buf[0x01C..0x020].copy_from_slice(&self.min_stage1_abi.to_le_bytes());
        buf[0x020..0x028].copy_from_slice(&self.p3_start_lba.to_le_bytes());
        buf[0x028..0x030].copy_from_slice(&self.p3_sectors.to_le_bytes());
        buf[0x030..0x038].copy_from_slice(&self.p4_start_lba.to_le_bytes());
        buf[0x038..0x040].copy_from_slice(&self.p4_sectors.to_le_bytes());
        // Bytes 0x040..0x1FC stay zeroed.

        let crc = crc32_ieee(&buf[..MZB1_CRC_OFFSET]);
        buf[MZB1_CRC_OFFSET..MZB1_SIZE].copy_from_slice(&crc.to_le_bytes());
        Ok(buf)
    }

    /// Decode and strictly validate a 512-byte `MZB1 v2` sector.
    pub fn decode(buf: &[u8]) -> Result<Self, Mzb1Error> {
        if buf.len() != MZB1_SIZE {
            return Err(Mzb1Error::InvalidLength(buf.len()));
        }
        let magic: [u8; 4] = [buf[0], buf[1], buf[2], buf[3]];
        if magic != MZB1_MAGIC {
            return Err(Mzb1Error::BadMagic(magic));
        }

        let stored_crc = u32::from_le_bytes([
            buf[MZB1_CRC_OFFSET],
            buf[MZB1_CRC_OFFSET + 1],
            buf[MZB1_CRC_OFFSET + 2],
            buf[MZB1_CRC_OFFSET + 3],
        ]);
        let calc_crc = crc32_ieee(&buf[..MZB1_CRC_OFFSET]);
        if stored_crc != calc_crc {
            return Err(Mzb1Error::BadCrc {
                expected: calc_crc,
                actual: stored_crc,
            });
        }

        let schema_ver = u16::from_le_bytes([buf[0x004], buf[0x005]]);
        if schema_ver != MZB1_SCHEMA_VER {
            return Err(Mzb1Error::UnsupportedSchema(schema_ver));
        }
        let flags = u16::from_le_bytes([buf[0x006], buf[0x007]]);
        let seq = u64::from_le_bytes([
            buf[0x008], buf[0x009], buf[0x00A], buf[0x00B], buf[0x00C], buf[0x00D], buf[0x00E],
            buf[0x00F],
        ]);

        let trial_pending = match buf[0x010] {
            MZB1_TRIAL_SETTLED => false,
            MZB1_TRIAL_PENDING => true,
            other => return Err(Mzb1Error::InvalidTrialPending(other)),
        };
        if buf[0x011] != 0 {
            return Err(Mzb1Error::NonZeroReserved0(buf[0x011]));
        }
        let default_os =
            u8_to_default_os(buf[0x012]).ok_or(Mzb1Error::InvalidDefaultOs(buf[0x012]))?;
        let boot_attempts = buf[0x013];
        let max_attempts = buf[0x014];
        let next_action =
            Mzb1NextAction::from_u8(buf[0x015]).ok_or(Mzb1Error::InvalidNextAction(buf[0x015]))?;
        let stage2_part_num = buf[0x016];
        let os_part_num = buf[0x017];

        let last_stage1_rc = u32::from_le_bytes([buf[0x018], buf[0x019], buf[0x01A], buf[0x01B]]);
        let min_stage1_abi = u32::from_le_bytes([buf[0x01C], buf[0x01D], buf[0x01E], buf[0x01F]]);
        let p3_start_lba = u64::from_le_bytes([
            buf[0x020], buf[0x021], buf[0x022], buf[0x023], buf[0x024], buf[0x025], buf[0x026],
            buf[0x027],
        ]);
        let p3_sectors = u64::from_le_bytes([
            buf[0x028], buf[0x029], buf[0x02A], buf[0x02B], buf[0x02C], buf[0x02D], buf[0x02E],
            buf[0x02F],
        ]);
        let p4_start_lba = u64::from_le_bytes([
            buf[0x030], buf[0x031], buf[0x032], buf[0x033], buf[0x034], buf[0x035], buf[0x036],
            buf[0x037],
        ]);
        let p4_sectors = u64::from_le_bytes([
            buf[0x038], buf[0x039], buf[0x03A], buf[0x03B], buf[0x03C], buf[0x03D], buf[0x03E],
            buf[0x03F],
        ]);

        let block = Self {
            schema_ver,
            flags,
            seq,
            trial_pending,
            default_os,
            boot_attempts,
            max_attempts,
            next_action,
            stage2_part_num,
            os_part_num,
            last_stage1_rc,
            min_stage1_abi,
            p3_start_lba,
            p3_sectors,
            p4_start_lba,
            p4_sectors,
        };
        block.validate()?;
        Ok(block)
    }

    /// Arbitrate Copy A (`mmcblk0boot1` sector `1`) vs Copy B (sector `5`).
    ///
    /// Selects the CRC-32-valid v2 copy with the highest monotonic `seq`. On exact tie (both valid
    /// with equal `seq`), Copy A wins and the next write targets Copy B.
    pub fn arbitrate(
        copy_a: &[u8; MZB1_SIZE],
        copy_b: &[u8; MZB1_SIZE],
    ) -> Result<Mzb1Arbitration, Mzb1Error> {
        let a = Self::decode(copy_a).ok();
        let b = Self::decode(copy_b).ok();

        match (a, b) {
            (Some(ba), Some(bb)) => {
                if ba.seq >= bb.seq {
                    Ok(Mzb1Arbitration {
                        block: ba,
                        active_sector: MZB1_SECTOR_A,
                        next_write_sector: MZB1_SECTOR_B,
                        copy_a_valid: true,
                        copy_b_valid: true,
                    })
                } else {
                    Ok(Mzb1Arbitration {
                        block: bb,
                        active_sector: MZB1_SECTOR_B,
                        next_write_sector: MZB1_SECTOR_A,
                        copy_a_valid: true,
                        copy_b_valid: true,
                    })
                }
            }
            (Some(ba), None) => Ok(Mzb1Arbitration {
                block: ba,
                active_sector: MZB1_SECTOR_A,
                next_write_sector: MZB1_SECTOR_B,
                copy_a_valid: true,
                copy_b_valid: false,
            }),
            (None, Some(bb)) => Ok(Mzb1Arbitration {
                block: bb,
                active_sector: MZB1_SECTOR_B,
                next_write_sector: MZB1_SECTOR_A,
                copy_a_valid: false,
                copy_b_valid: true,
            }),
            (None, None) => Err(Mzb1Error::NoValidCopy),
        }
    }

    /// Evaluate one Stage 1 boot cycle (exact mirror of `boot/stage1/board/mazda/cmu_gen1/mzb1.h::mzb1_plan_boot()`).
    pub fn evaluate_stage1_boot(
        &self,
        stage1_abi: u32,
        back_held: bool,
    ) -> Result<Mzb1Stage1Decision, Mzb1Error> {
        self.validate()?;

        if back_held {
            return Ok(Mzb1Stage1Decision {
                target: Mzb1Stage1Target::Stage2 {
                    reason_rc: MZB1_RC_OK,
                },
                next_block: None,
            });
        }

        if self.min_stage1_abi > stage1_abi {
            let mut next = self.clone();
            next.last_stage1_rc = MZB1_RC_ABI_TOO_OLD;
            return Ok(Mzb1Stage1Decision {
                target: Mzb1Stage1Target::Stage2 {
                    reason_rc: MZB1_RC_ABI_TOO_OLD,
                },
                next_block: Some(next),
            });
        }

        if self.next_action == Mzb1NextAction::BootMenu {
            let mut next = self.clone();
            next.next_action = Mzb1NextAction::None;
            next.last_stage1_rc = MZB1_RC_OK;
            return Ok(Mzb1Stage1Decision {
                target: Mzb1Stage1Target::Stage2 {
                    reason_rc: MZB1_RC_OK,
                },
                next_block: Some(next),
            });
        }

        if self.next_action == Mzb1NextAction::BootStock
            || (self.default_os == DefaultOs::Stock
                && self.next_action != Mzb1NextAction::BootCustomOnce
                && self.next_action != Mzb1NextAction::InstallComplete)
        {
            let next_block = if self.next_action == Mzb1NextAction::BootStock {
                let mut next = self.clone();
                next.next_action = Mzb1NextAction::None;
                next.last_stage1_rc = MZB1_RC_OK;
                Some(next)
            } else {
                None
            };
            return Ok(Mzb1Stage1Decision {
                target: Mzb1Stage1Target::Stock,
                next_block,
            });
        }

        let mut next = self.clone();
        let had_install_complete = next.next_action == Mzb1NextAction::InstallComplete;
        let had_action = next.next_action != Mzb1NextAction::None;
        if had_install_complete {
            next.next_action = Mzb1NextAction::None;
            next.trial_pending = true;
            next.boot_attempts = 0;
        } else if next.next_action == Mzb1NextAction::BootCustomOnce {
            next.next_action = Mzb1NextAction::None;
        }

        if !next.trial_pending && next.boot_attempts == 0 {
            let next_block = if had_action || next.last_stage1_rc != MZB1_RC_OK {
                next.last_stage1_rc = MZB1_RC_OK;
                Some(next)
            } else {
                None
            };
            return Ok(Mzb1Stage1Decision {
                target: Mzb1Stage1Target::CustomOs { attempt: 0 },
                next_block,
            });
        }

        if next.boot_attempts >= next.max_attempts {
            next.last_stage1_rc = MZB1_RC_STRIKE_EXHAUSTED;
            return Ok(Mzb1Stage1Decision {
                target: Mzb1Stage1Target::Stage2 {
                    reason_rc: MZB1_RC_STRIKE_EXHAUSTED,
                },
                next_block: Some(next),
            });
        }

        next.boot_attempts = next.boot_attempts.saturating_add(1);
        next.last_stage1_rc = MZB1_RC_OK;
        Ok(Mzb1Stage1Decision {
            target: Mzb1Stage1Target::CustomOs {
                attempt: next.boot_attempts,
            },
            next_block: Some(next),
        })
    }

    /// True when the custom OS is already settled in steady-state (`!trial_pending`,
    /// `boot_attempts == 0`, and `last_stage1_rc == MZB1_RC_OK`), so both Stage 1 and
    /// `mzd-boot mzb1 settle` skip redundant `mmcblk0boot1` flash writes.
    pub const fn is_settled(&self) -> bool {
        !self.trial_pending && self.boot_attempts == 0 && self.last_stage1_rc == MZB1_RC_OK
    }

    /// Settle a confirmed boot (called by the booted OS or `mzd-boot mzb1 settle`):
    /// clears `trial_pending = false`, resets `boot_attempts = 0`, and clears `last_stage1_rc`.
    pub fn mark_boot_settled(&self) -> Result<Self, Mzb1Error> {
        self.validate()?;
        let mut settled = self.clone();
        settled.trial_pending = false;
        settled.boot_attempts = 0;
        settled.last_stage1_rc = MZB1_RC_OK;
        Ok(settled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_ieee_matches_standard_check_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_ieee(b""), 0x0000_0000);
    }

    #[test]
    fn golden_v2_crc_and_validation_matrix_match_c11_header() {
        let block = Mzb1ControlBlock {
            schema_ver: MZB1_SCHEMA_VER,
            flags: MZB1_FLAG_VERBOSE_UART,
            seq: 0x0102_0304_0506_0708,
            trial_pending: true,
            default_os: DefaultOs::Stock,
            boot_attempts: 2,
            max_attempts: 3,
            next_action: Mzb1NextAction::BootCustomOnce,
            stage2_part_num: 3,
            os_part_num: 4,
            last_stage1_rc: MZB1_RC_OS_LOAD_ERR,
            min_stage1_abi: MZB1_STAGE1_ABI_V2,
            p3_start_lba: 0x0000_0000_0012_3400,
            p3_sectors: 0x0000_0000_0008_0000,
            p4_start_lba: 0x0000_0000_001A_3400,
            p4_sectors: 0x0000_0000_0030_0000,
        };

        let raw = block.encode().expect("encode golden v2 block");
        assert_eq!(&raw[0x000..0x004], b"MZB1");
        assert_eq!(u16::from_le_bytes([raw[0x004], raw[0x005]]), 2);
        assert_eq!(u16::from_le_bytes([raw[0x006], raw[0x007]]), 0x0001);
        assert_eq!(
            u64::from_le_bytes(raw[0x008..0x010].try_into().unwrap()),
            0x0102_0304_0506_0708
        );
        assert_eq!(raw[0x010], 1); // trial_pending = 1
        assert_eq!(raw[0x011], 0); // reserved0 = 0
        assert_eq!(raw[0x012], 1); // default_os = Stock
        assert_eq!(raw[0x013], 2); // boot_attempts
        assert_eq!(raw[0x014], 3); // max_attempts
        assert_eq!(raw[0x015], 3); // next_action = BootCustomOnce
        assert_eq!(raw[0x016], 3); // stage2_part_num
        assert_eq!(raw[0x017], 4); // os_part_num
        assert_eq!(
            u32::from_le_bytes(raw[0x018..0x01C].try_into().unwrap()),
            MZB1_RC_OS_LOAD_ERR
        );
        assert_eq!(
            u32::from_le_bytes(raw[0x01C..0x020].try_into().unwrap()),
            MZB1_STAGE1_ABI_V2
        );
        assert!(raw[0x040..MZB1_CRC_OFFSET].iter().all(|&b| b == 0));

        // Exact cross-language golden CRC-32 verified against C11 boot/stage1/tests/mzb1_v2_test.c:
        let crc = u32::from_le_bytes(raw[MZB1_CRC_OFFSET..MZB1_SIZE].try_into().unwrap());
        assert_eq!(crc, MZB1_GOLDEN_V2_CRC32);
        assert!(!is_legacy_v1_sector(&raw));
        assert_eq!(Mzb1ControlBlock::decode(&raw).expect("decode v2"), block);

        // Helper to re-CRC a mutated sector so structural validators (not CRC) are tested.
        let recrc = |mut buf: [u8; MZB1_SIZE]| -> [u8; MZB1_SIZE] {
            let c = crc32_ieee(&buf[..MZB1_CRC_OFFSET]);
            buf[MZB1_CRC_OFFSET..MZB1_SIZE].copy_from_slice(&c.to_le_bytes());
            buf
        };

        // 1-bit CRC corruption rejected.
        let mut bad = raw;
        bad[MZB1_CRC_OFFSET] ^= 0x01;
        assert!(matches!(
            Mzb1ControlBlock::decode(&bad),
            Err(Mzb1Error::BadCrc { .. })
        ));

        // Wrong magic rejected.
        let mut bad = raw;
        bad[0..4].copy_from_slice(b"GLC1");
        assert!(matches!(
            Mzb1ControlBlock::decode(&recrc(bad)),
            Err(Mzb1Error::BadMagic(_))
        ));

        // Wrong schema_ver (0, 1, 3) rejected.
        for bad_ver in [0u16, 1, 3] {
            let mut bad = raw;
            bad[0x004..0x006].copy_from_slice(&bad_ver.to_le_bytes());
            assert_eq!(
                Mzb1ControlBlock::decode(&recrc(bad)),
                Err(Mzb1Error::UnsupportedSchema(bad_ver))
            );
        }

        // trial_pending > 1 rejected.
        let mut bad = raw;
        bad[0x010] = 2;
        assert_eq!(
            Mzb1ControlBlock::decode(&recrc(bad)),
            Err(Mzb1Error::InvalidTrialPending(2))
        );

        // reserved0 != 0 rejected (prevents v1 pending_slot=0xFF aliasing!).
        for r0 in [1u8, 0xFF] {
            let mut bad = raw;
            bad[0x011] = r0;
            assert_eq!(
                Mzb1ControlBlock::decode(&recrc(bad)),
                Err(Mzb1Error::NonZeroReserved0(r0))
            );
        }

        // Out-of-range enums & partition bounds rejected.
        let mut bad = raw;
        bad[0x012] = 2;
        assert_eq!(
            Mzb1ControlBlock::decode(&recrc(bad)),
            Err(Mzb1Error::InvalidDefaultOs(2))
        );
        for att in [0u8, 11] {
            let mut bad = raw;
            bad[0x014] = att;
            assert_eq!(
                Mzb1ControlBlock::decode(&recrc(bad)),
                Err(Mzb1Error::InvalidMaxAttempts(att))
            );
        }
        let mut bad = raw;
        bad[0x015] = 5;
        assert_eq!(
            Mzb1ControlBlock::decode(&recrc(bad)),
            Err(Mzb1Error::InvalidNextAction(5))
        );
        for p in [2u8, 5] {
            let mut bad = raw;
            bad[0x016] = p;
            assert_eq!(
                Mzb1ControlBlock::decode(&recrc(bad)),
                Err(Mzb1Error::InvalidPartitionNum {
                    field: "stage2_part_num",
                    value: p
                })
            );
            let mut bad = raw;
            bad[0x017] = p;
            assert_eq!(
                Mzb1ControlBlock::decode(&recrc(bad)),
                Err(Mzb1Error::InvalidPartitionNum {
                    field: "os_part_num",
                    value: p
                })
            );
        }
    }

    #[test]
    fn legacy_v1_detection_is_fail_closed() {
        let mut v1 = [0u8; MZB1_SIZE];
        v1[0x000..0x004].copy_from_slice(&MZB1_MAGIC);
        v1[0x004..0x006].copy_from_slice(&MZB1_SCHEMA_VER_LEGACY_V1.to_le_bytes());
        v1[0x008..0x010].copy_from_slice(&7u64.to_le_bytes());
        v1[0x010] = 0; // v1 active_slot = A
        v1[0x011] = 0xFF; // v1 pending_slot = NONE
        v1[0x014] = 3;
        v1[0x016] = 3;
        v1[0x017] = 4;
        let crc = crc32_ieee(&v1[..MZB1_CRC_OFFSET]);
        v1[MZB1_CRC_OFFSET..MZB1_SIZE].copy_from_slice(&crc.to_le_bytes());

        assert_eq!(
            Mzb1ControlBlock::decode(&v1),
            Err(Mzb1Error::UnsupportedSchema(1))
        );
        assert!(is_legacy_v1_sector(&v1));
        assert_eq!(max_legacy_v1_seq(&v1, &[0u8; MZB1_SIZE]), Some(7));

        // Corrupted v1 fails closed.
        let mut bad_v1 = v1;
        bad_v1[MZB1_CRC_OFFSET] ^= 0x80;
        assert!(!is_legacy_v1_sector(&bad_v1));
        assert_eq!(max_legacy_v1_seq(&bad_v1, &[0xFFu8; MZB1_SIZE]), None);

        // Blank sectors fail both.
        assert!(!is_legacy_v1_sector(&[0u8; MZB1_SIZE]));
        assert!(!is_legacy_v1_sector(&[0xFFu8; MZB1_SIZE]));
    }

    #[test]
    fn dual_sector_arbitration_picks_highest_seq_and_recovers_torn_writes() {
        let b1 = Mzb1ControlBlock {
            seq: 10,
            trial_pending: true,
            boot_attempts: 1,
            ..Mzb1ControlBlock::default()
        };
        let b2 = Mzb1ControlBlock {
            seq: 11,
            trial_pending: false,
            boot_attempts: 0,
            ..Mzb1ControlBlock::default()
        };
        let s1 = b1.encode().unwrap();
        let s5 = b2.encode().unwrap();

        let arb = Mzb1ControlBlock::arbitrate(&s1, &s5).unwrap();
        assert_eq!(arb.block.seq, 11);
        assert!(!arb.block.trial_pending);
        assert_eq!(arb.active_sector, MZB1_SECTOR_B);
        assert_eq!(arb.next_write_sector, MZB1_SECTOR_A);
        assert!(!arb.has_torn_sibling());

        let (target_lba, s1_next) = arb.prepare_next_write(arb.block.clone()).unwrap();
        assert_eq!(target_lba, MZB1_SECTOR_A);
        let arb2 = Mzb1ControlBlock::arbitrate(&s1_next, &s5).unwrap();
        assert_eq!(arb2.block.seq, 12);
        assert_eq!(arb2.active_sector, MZB1_SECTOR_A);
        assert_eq!(arb2.next_write_sector, MZB1_SECTOR_B);

        // Torn Copy A falls back cleanly to Copy B.
        let mut torn = s1_next;
        torn[0x010] ^= 0xFF;
        let recovered = Mzb1ControlBlock::arbitrate(&torn, &s5).unwrap();
        assert_eq!(recovered.block.seq, 11);
        assert_eq!(recovered.active_sector, MZB1_SECTOR_B);
        assert_eq!(recovered.next_write_sector, MZB1_SECTOR_A);
        assert!(recovered.has_torn_sibling());

        let zeros = [0u8; MZB1_SIZE];
        assert_eq!(
            Mzb1ControlBlock::arbitrate(&zeros, &zeros),
            Err(Mzb1Error::NoValidCopy)
        );
    }

    #[test]
    fn twelve_case_state_machine_truth_table_matches_c11_verbatim() {
        // Case 1: Settled steady-state Custom OS -> zero-write fast path (attempt=0, next_block=None)
        let b = Mzb1ControlBlock::default();
        assert!(b.is_settled());
        let d = b.evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false).unwrap();
        assert_eq!(d.target, Mzb1Stage1Target::CustomOs { attempt: 0 });
        assert!(d.next_block.is_none());

        // Case 2: Hardware Back key overrides min_stage1_abi / BootStock / InstallComplete / strikes (0 writes)
        let b2 = Mzb1ControlBlock {
            min_stage1_abi: 99,
            next_action: Mzb1NextAction::BootStock,
            trial_pending: true,
            boot_attempts: 3,
            ..Mzb1ControlBlock::default()
        };
        let d = b2.evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, true).unwrap();
        assert_eq!(
            d.target,
            Mzb1Stage1Target::Stage2 {
                reason_rc: MZB1_RC_OK
            }
        );
        assert!(d.next_block.is_none());

        // Case 3: min_stage1_abi > stage1_abi -> Stage 2 with RC_ABI_TOO_OLD (even over BootMenu)
        let b3 = Mzb1ControlBlock {
            min_stage1_abi: MZB1_STAGE1_ABI_V2 + 1,
            next_action: Mzb1NextAction::BootMenu,
            ..Mzb1ControlBlock::default()
        };
        let d = b3.evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false).unwrap();
        assert_eq!(
            d.target,
            Mzb1Stage1Target::Stage2 {
                reason_rc: MZB1_RC_ABI_TOO_OLD
            }
        );
        assert_eq!(
            d.next_block.as_ref().unwrap().last_stage1_rc,
            MZB1_RC_ABI_TOO_OLD
        );

        // Case 4: next_action == BootMenu -> clear action & enter Stage 2
        let b4 = Mzb1ControlBlock {
            next_action: Mzb1NextAction::BootMenu,
            last_stage1_rc: MZB1_RC_OS_LOAD_ERR,
            ..Mzb1ControlBlock::default()
        };
        let d = b4.evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false).unwrap();
        assert_eq!(
            d.target,
            Mzb1Stage1Target::Stage2 {
                reason_rc: MZB1_RC_OK
            }
        );
        let n4 = d.next_block.unwrap();
        assert_eq!(n4.next_action, Mzb1NextAction::None);
        assert_eq!(n4.last_stage1_rc, MZB1_RC_OK);

        // Case 5: default_os == Stock steady-state -> Stock with zero boot1 writes
        let b5 = Mzb1ControlBlock {
            default_os: DefaultOs::Stock,
            ..Mzb1ControlBlock::default()
        };
        let d = b5.evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false).unwrap();
        assert_eq!(d.target, Mzb1Stage1Target::Stock);
        assert!(d.next_block.is_none());

        // Case 6: next_action == BootStock one-shot from Custom -> Stock & clear action, preserve trial
        let b6 = Mzb1ControlBlock {
            default_os: DefaultOs::Custom,
            trial_pending: true,
            boot_attempts: 1,
            next_action: Mzb1NextAction::BootStock,
            ..Mzb1ControlBlock::default()
        };
        let d = b6.evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false).unwrap();
        assert_eq!(d.target, Mzb1Stage1Target::Stock);
        let n6 = d.next_block.unwrap();
        assert_eq!(n6.next_action, Mzb1NextAction::None);
        assert!(n6.trial_pending);
        assert_eq!(n6.boot_attempts, 1);

        // Case 7: next_action == BootCustomOnce on settled default_os=Stock -> Custom OS once & clear action
        let b7 = Mzb1ControlBlock {
            default_os: DefaultOs::Stock,
            next_action: Mzb1NextAction::BootCustomOnce,
            ..Mzb1ControlBlock::default()
        };
        let d = b7.evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false).unwrap();
        assert_eq!(d.target, Mzb1Stage1Target::CustomOs { attempt: 0 });
        assert_eq!(d.next_block.unwrap().next_action, Mzb1NextAction::None);

        // Case 8: Settled Custom OS with stale last_stage1_rc -> single cleanup commit, then zero-write
        let b8 = Mzb1ControlBlock {
            last_stage1_rc: MZB1_RC_OS_LOAD_ERR,
            ..Mzb1ControlBlock::default()
        };
        assert!(!b8.is_settled());
        let d = b8.evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false).unwrap();
        assert_eq!(d.target, Mzb1Stage1Target::CustomOs { attempt: 0 });
        let n8 = d.next_block.expect("stale rc must clear once");
        assert!(n8.is_settled());
        let d8b = n8.evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false).unwrap();
        assert_eq!(d8b.target, Mzb1Stage1Target::CustomOs { attempt: 0 });
        assert!(d8b.next_block.is_none());

        // Case 9: InstallComplete arms trial_pending=true, resets boot_attempts=0 -> strike 1 (even on Stock default)
        let b9 = Mzb1ControlBlock {
            default_os: DefaultOs::Stock,
            trial_pending: false,
            boot_attempts: 3,
            next_action: Mzb1NextAction::InstallComplete,
            ..Mzb1ControlBlock::default()
        };
        let d = b9.evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false).unwrap();
        assert_eq!(d.target, Mzb1Stage1Target::CustomOs { attempt: 1 });
        let n9 = d.next_block.unwrap();
        assert_eq!(n9.next_action, Mzb1NextAction::None);
        assert!(n9.trial_pending);
        assert_eq!(n9.boot_attempts, 1);

        // Case 10: Active trial 3-strike progression (1 -> 2 -> 3)
        let mut b10 = Mzb1ControlBlock {
            trial_pending: true,
            boot_attempts: 0,
            max_attempts: 3,
            ..Mzb1ControlBlock::default()
        };
        for expected_att in 1..=3u8 {
            let d = b10.evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false).unwrap();
            assert_eq!(
                d.target,
                Mzb1Stage1Target::CustomOs {
                    attempt: expected_att
                }
            );
            b10 = d.next_block.unwrap();
            assert!(b10.trial_pending);
            assert_eq!(b10.boot_attempts, expected_att);
        }

        // Case 11: Strike exhaustion (boot_attempts >= max_attempts) -> Stage 2 Recovery
        let d11 = b10.evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false).unwrap();
        assert_eq!(
            d11.target,
            Mzb1Stage1Target::Stage2 {
                reason_rc: MZB1_RC_STRIKE_EXHAUSTED
            }
        );
        let n11 = d11.next_block.unwrap();
        assert_eq!(n11.last_stage1_rc, MZB1_RC_STRIKE_EXHAUSTED);
        assert_eq!(n11.boot_attempts, 3);

        // Case 11b: inconsistent trial_pending=false with boot_attempts>=max_attempts still enters Stage 2
        let mut b11b = b10;
        b11b.trial_pending = false;
        let d11b = b11b
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false)
            .unwrap();
        assert_eq!(
            d11b.target,
            Mzb1Stage1Target::Stage2 {
                reason_rc: MZB1_RC_STRIKE_EXHAUSTED
            }
        );

        // Case 12: Active trial + BootCustomOnce on default_os=Stock, followed by settle -> steady-state
        let b12 = Mzb1ControlBlock {
            default_os: DefaultOs::Stock,
            trial_pending: true,
            boot_attempts: 1,
            next_action: Mzb1NextAction::BootCustomOnce,
            ..Mzb1ControlBlock::default()
        };
        let d12 = b12.evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false).unwrap();
        assert_eq!(d12.target, Mzb1Stage1Target::CustomOs { attempt: 2 });
        let mut after_once = d12.next_block.unwrap();
        assert_eq!(after_once.next_action, Mzb1NextAction::None);
        assert_eq!(after_once.boot_attempts, 2);

        after_once.default_os = DefaultOs::Custom;
        let settled = after_once.mark_boot_settled().unwrap();
        assert!(settled.is_settled());
        let steady = settled
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V2, false)
            .unwrap();
        assert_eq!(steady.target, Mzb1Stage1Target::CustomOs { attempt: 0 });
        assert!(steady.next_block.is_none());
    }

    #[test]
    fn c_header_mzb1_h_matches_rust_offsets_and_constants() {
        let header_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../stage1/board/mazda/cmu_gen1/mzb1.h");
        let src = std::fs::read_to_string(&header_path)
            .expect("boot/stage1/board/mazda/cmu_gen1/mzb1.h must exist");

        for required in [
            "#define MZB1_MAGIC_LE",
            "#define MZB1_SCHEMA_VER\t\t\t2U",
            "#define MZB1_SECTOR_A\t\t\t1U",
            "#define MZB1_SECTOR_B\t\t\t5U",
            "#define MZB1_STAGE1_ABI_V2\t\t2U",
            "#define MZB1_RC_OS_LOAD_ERR\t\t3U",
            "#define MZB1_DEFAULT_STAGE2_PART\t3U",
            "#define MZB1_DEFAULT_OS_PART\t\t4U",
            "_Static_assert(sizeof(struct mzb1_block) == 512",
            "_Static_assert(offsetof(struct mzb1_block, seq) == 0x008",
            "_Static_assert(offsetof(struct mzb1_block, trial_pending) == 0x010",
            "_Static_assert(offsetof(struct mzb1_block, reserved0) == 0x011",
            "_Static_assert(offsetof(struct mzb1_block, next_action) == 0x015",
            "_Static_assert(offsetof(struct mzb1_block, stage2_part_num) == 0x016",
            "_Static_assert(offsetof(struct mzb1_block, os_part_num) == 0x017",
            "_Static_assert(offsetof(struct mzb1_block, p3_start_lba) == 0x020",
            "_Static_assert(offsetof(struct mzb1_block, p4_start_lba) == 0x030",
            "_Static_assert(offsetof(struct mzb1_block, crc32) == 0x1FC",
        ] {
            assert!(
                src.contains(required),
                "mzb1.h missing required ABI invariant `{required}`"
            );
        }

        let def = Mzb1ControlBlock::default();
        assert_eq!(def.stage2_part_num, 3);
        assert_eq!(def.os_part_num, 4);
        assert_eq!(def.min_stage1_abi, MZB1_STAGE1_ABI_V2);
        assert_eq!(
            Mzb1ControlBlock::decode(&def.encode().unwrap()).unwrap(),
            def
        );
    }
}
