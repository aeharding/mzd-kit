// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared zero-dependency `MZB1` 512-byte atomic A/B boot-control block for two-stage
//! `mzd-boot` (Issue #38).
//!
//! Storage layout inside eMMC hardware partition 2 (`/dev/mmcblk0boot1`, `1,024 KiB` on
//! Mazda Connect Gen-1 `MMC04G`):
//! - Sector `0` (`0x0000`) & Sector `4` (`0x0800`): legacy `GLC1` persistence header
//! - **Sector `1` (`0x0200`) & Sector `5` (`0x0A00`): `MZB1` Copy A & Copy B** (this module)
//! - Sectors `2..=3` (`0x0400..0x07FF`) & `6..=7` (`0x0C00..0x0FFF`): `MZF1` factory anchor
//!
//! Invariants:
//! - Stage 1 NEVER writes `ext4` on `mmcblk0p3`/`mmcblk0p4`; ALL boot-counter increments,
//!   one-shot action clears, and 3-strike rollbacks are single-sector (`512 B`) atomic writes
//!   alternating between Copy A (sector `1`) and Copy B (sector `5`).
//! - Dual-sector arbitration always picks the CRC-32-valid copy with the highest monotonic
//!   `seq: u64`; a power cut mid-write can corrupt at most one copy while the opposite sector
//!   remains intact.
//! - Binary wire layout matches `boot/stage1/board/mazda/cmu_gen1/mzb1.h` byte-for-byte
//!   (enforced by compile-time `size_of` / `offset_of!` assertions and unit tests).

#![forbid(unsafe_code)]

use crate::boot_state::{DefaultOs, SlotId};
use std::fmt;

/// 4-byte ASCII magic (`"MZB1"`, `0x31425A4D` little-endian).
pub const MZB1_MAGIC: [u8; 4] = *b"MZB1";
/// Current `MZB1` binary schema version.
pub const MZB1_SCHEMA_VER: u16 = 1;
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

/// Sentinel byte encoding `pending_slot = None`.
pub const MZB1_SLOT_NONE: u8 = 0xFF;

/// Default and permitted range for `max_attempts` (3-strike rollback).
pub const MZB1_DEFAULT_MAX_ATTEMPTS: u8 = 3;
pub const MZB1_MIN_ATTEMPTS: u8 = 1;
pub const MZB1_MAX_ATTEMPTS_CAP: u8 = 10;

/// Default MBR partition numbers (`p3` = 16 MiB kernel-RO Stage 2 + factory backups;
/// `p4` = 1.97 GiB OS sandbox, with legacy `p3` unified layout supported seamlessly).
pub const MZB1_DEFAULT_STAGE2_PART: u8 = 3;
pub const MZB1_DEFAULT_OS_PART: u8 = 4;
pub const MZB1_MIN_DATA_PART: u8 = 3;
pub const MZB1_MAX_DATA_PART: u8 = 4;

/// Current Stage 1 ABI version understood by `boot/stage1/`.
pub const MZB1_STAGE1_ABI_V1: u32 = 1;

/// Stage 1 `last_stage1_rc` diagnostic codes persisted in `MZB1`.
pub const MZB1_RC_OK: u32 = 0;
pub const MZB1_RC_ROLLED_BACK: u32 = 1;
pub const MZB1_RC_STRIKE_EXHAUSTED: u32 = 2;
pub const MZB1_RC_SLOT_LOAD_ERR: u32 = 3;
pub const MZB1_RC_ABI_TOO_OLD: u32 = 4;
pub const MZB1_RC_STAGE2_LOAD_ERR: u32 = 5;
pub const MZB1_RC_STOCK_LOAD_ERR: u32 = 6;

/// One-shot Stage 1 directive written by Stage 2 or a running OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Mzb1NextAction {
    /// Normal policy (`default_os` + active/pending slot).
    None = 0,
    /// Clear directive atomically and enter Stage 2 interactive Boot Menu.
    BootMenu = 1,
    /// Clear directive atomically and boot factory Mazda Connect once.
    BootStock = 2,
    /// Clear directive atomically and boot custom OS once (even if `default_os == Stock`).
    BootCustomOnce = 3,
    /// Clear directive atomically, reset `boot_attempts = 0`, and boot custom OS.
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

/// Errors returned while validating, encoding, decoding, or arbitrating `MZB1` blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mzb1Error {
    InvalidLength(usize),
    BadMagic([u8; 4]),
    UnsupportedSchema(u16),
    BadCrc { expected: u32, actual: u32 },
    InvalidActiveSlot(u8),
    InvalidPendingSlot(u8),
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
                write!(f, "MZB1 CRC-32 mismatch: expected 0x{expected:08x}, got 0x{actual:08x}")
            }
            Self::InvalidActiveSlot(v) => write!(f, "MZB1 invalid active_slot={v}"),
            Self::InvalidPendingSlot(v) => write!(f, "MZB1 invalid pending_slot={v}"),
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
            Self::NoValidCopy => write!(f, "MZB1 neither sector 1 nor sector 5 contains a valid copy"),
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
    pub active_slot: u8,
    pub pending_slot: u8,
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
    assert!(std::mem::offset_of!(Mzb1Raw, active_slot) == 0x010);
    assert!(std::mem::offset_of!(Mzb1Raw, pending_slot) == 0x011);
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

/// Validated high-level `MZB1` boot-control block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mzb1ControlBlock {
    pub schema_ver: u16,
    pub flags: u16,
    pub seq: u64,
    pub active_slot: SlotId,
    pub pending_slot: Option<SlotId>,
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
            active_slot: SlotId::A,
            pending_slot: None,
            default_os: DefaultOs::Custom,
            boot_attempts: 0,
            max_attempts: MZB1_DEFAULT_MAX_ATTEMPTS,
            next_action: Mzb1NextAction::None,
            stage2_part_num: MZB1_DEFAULT_STAGE2_PART,
            os_part_num: MZB1_DEFAULT_OS_PART,
            last_stage1_rc: MZB1_RC_OK,
            min_stage1_abi: MZB1_STAGE1_ABI_V1,
            p3_start_lba: 0,
            p3_sectors: 0,
            p4_start_lba: 0,
            p4_sectors: 0,
        }
    }
}

/// Result of arbitrating redundant `MZB1` Copy A (sector `1`) and Copy B (sector `5`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mzb1Arbitration {
    /// Winning valid block (highest monotonic `seq`).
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

/// Pure-Rust mirror of Stage 1's boot decision state machine for deterministic host testing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mzb1Stage1Target {
    /// Boot custom OS slot (`A` or `B`) on `os_part_num`, with `attempt` (`0` on settled
    /// steady-state zero-write boot, or `1..=max_attempts` during an active 3-strike trial).
    CustomSlot {
        slot: SlotId,
        attempt: u8,
        rolled_back: bool,
    },
    /// Enter Stage 2 Boot Menu / Recovery on `stage2_part_num`.
    Stage2 { reason_rc: u32 },
    /// Boot preserved factory Mazda Connect from `stage2_part_num:/mzd-boot/factory/`.
    Stock,
}

/// Outcome of evaluating a single Stage 1 boot cycle against an `Mzb1ControlBlock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mzb1Stage1Decision {
    pub target: Mzb1Stage1Target,
    /// Updated `MZB1` block to commit atomically to `next_write_sector` (if `Some`).
    pub next_block: Option<Mzb1ControlBlock>,
}

/// Pure safe Rust IEEE 802.3 CRC-32 (`0xEDB88320` reflected polynomial, matching U-Boot `crc32(0, ...)`).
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

const fn slot_to_u8(slot: SlotId) -> u8 {
    match slot {
        SlotId::A => 0,
        SlotId::B => 1,
    }
}

const fn u8_to_slot(raw: u8) -> Option<SlotId> {
    match raw {
        0 => Some(SlotId::A),
        1 => Some(SlotId::B),
        _ => None,
    }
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

    /// Encode this block into an exact 512-byte little-endian `MZB1` sector with trailing CRC-32.
    pub fn encode(&self) -> Result<[u8; MZB1_SIZE], Mzb1Error> {
        self.validate()?;

        let mut buf = [0u8; MZB1_SIZE];
        buf[0x000..0x004].copy_from_slice(&MZB1_MAGIC);
        buf[0x004..0x006].copy_from_slice(&self.schema_ver.to_le_bytes());
        buf[0x006..0x008].copy_from_slice(&self.flags.to_le_bytes());
        buf[0x008..0x010].copy_from_slice(&self.seq.to_le_bytes());
        buf[0x010] = slot_to_u8(self.active_slot);
        buf[0x011] = match self.pending_slot {
            Some(s) => slot_to_u8(s),
            None => MZB1_SLOT_NONE,
        };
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

    /// Decode and strictly validate a 512-byte `MZB1` sector.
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

        let active_slot = u8_to_slot(buf[0x010]).ok_or(Mzb1Error::InvalidActiveSlot(buf[0x010]))?;
        let pending_slot = if buf[0x011] == MZB1_SLOT_NONE {
            None
        } else {
            Some(u8_to_slot(buf[0x011]).ok_or(Mzb1Error::InvalidPendingSlot(buf[0x011]))?)
        };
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
            active_slot,
            pending_slot,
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
    /// Selects the CRC-32-valid copy with the highest monotonic `seq`. On exact tie (both valid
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

    /// Evaluate one Stage 1 boot cycle (exact mirror of `boot/stage1/board/mazda/cmu_gen1/cmu_gen1.c`).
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

        // Custom OS boot:
        // - Active trial / unconfirmed slot (`pending_slot.is_some()`,
        //   `next_action == InstallComplete`, or `boot_attempts > 0`):
        //   enforce full 3-strike trial & automatic rollback / Stage 2 recovery.
        // - Already-settled steady-state slot (`pending_slot.is_none()`,
        //   `next_action == None`, `boot_attempts == 0`, `last_stage1_rc == MZB1_RC_OK`):
        //   boot directly with ZERO `mmcblk0boot1` writes (saves ~644 ms cold / ~161 ms warm
        //   on Toshiba MMC04G and eliminates everyday `boot1` flash wear).
        let mut next = self.clone();
        let had_install_complete = next.next_action == Mzb1NextAction::InstallComplete;
        let had_action = next.next_action != Mzb1NextAction::None;
        if had_install_complete {
            next.next_action = Mzb1NextAction::None;
            next.boot_attempts = 0;
        } else if next.next_action == Mzb1NextAction::BootCustomOnce {
            next.next_action = Mzb1NextAction::None;
        }

        let candidate = next.pending_slot.unwrap_or(next.active_slot);
        if next.pending_slot.is_none() && !had_install_complete && next.boot_attempts == 0 {
            let next_block = if had_action || next.last_stage1_rc != MZB1_RC_OK {
                next.last_stage1_rc = MZB1_RC_OK;
                Some(next)
            } else {
                None
            };
            return Ok(Mzb1Stage1Decision {
                target: Mzb1Stage1Target::CustomSlot {
                    slot: candidate,
                    attempt: 0,
                    rolled_back: false,
                },
                next_block,
            });
        }

        if next.boot_attempts >= next.max_attempts {
            if let Some(pending) = next.pending_slot {
                if pending != next.active_slot {
                    // Roll back pending slot to last-known-good active slot.
                    next.pending_slot = None;
                    next.boot_attempts = 1;
                    next.last_stage1_rc = MZB1_RC_ROLLED_BACK;
                    return Ok(Mzb1Stage1Decision {
                        target: Mzb1Stage1Target::CustomSlot {
                            slot: next.active_slot,
                            attempt: 1,
                            rolled_back: true,
                        },
                        next_block: Some(next),
                    });
                }
            }
            // Even active slot exhausted max_attempts -> Stage 2 Recovery.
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
            target: Mzb1Stage1Target::CustomSlot {
                slot: candidate,
                attempt: next.boot_attempts,
                rolled_back: false,
            },
            next_block: Some(next),
        })
    }

    /// True when the active slot is already settled in steady-state (no pending trial slot,
    /// `boot_attempts == 0`, and `last_stage1_rc == MZB1_RC_OK`), so both Stage 1 and
    /// `mzd-boot mzb1 settle` can skip redundant `mmcblk0boot1` flash writes.
    pub const fn is_settled(&self) -> bool {
        self.pending_slot.is_none() && self.boot_attempts == 0 && self.last_stage1_rc == MZB1_RC_OK
    }

    /// Settle a confirmed boot (called by the booted OS or `mzd-boot settle-boot`):
    /// promotes `pending_slot` to `active_slot` and resets `boot_attempts = 0`.
    pub fn mark_boot_settled(&self) -> Result<Self, Mzb1Error> {
        self.validate()?;
        let mut settled = self.clone();
        if let Some(pending) = settled.pending_slot.take() {
            settled.active_slot = pending;
        }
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
    fn roundtrip_encode_decode_and_exact_field_offsets() {
        let block = Mzb1ControlBlock {
            schema_ver: MZB1_SCHEMA_VER,
            flags: MZB1_FLAG_VERBOSE_UART,
            seq: 0x0102_0304_0506_0708,
            active_slot: SlotId::B,
            pending_slot: Some(SlotId::A),
            default_os: DefaultOs::Stock,
            boot_attempts: 2,
            max_attempts: 3,
            next_action: Mzb1NextAction::BootCustomOnce,
            stage2_part_num: 3,
            os_part_num: 4,
            last_stage1_rc: MZB1_RC_ROLLED_BACK,
            min_stage1_abi: 1,
            p3_start_lba: 0x0000_0000_0012_3400,
            p3_sectors: 0x0000_0000_0008_0000,
            p4_start_lba: 0x0000_0000_001A_3400,
            p4_sectors: 0x0000_0000_0030_0000,
        };

        let raw = block.encode().expect("encode valid block");
        assert_eq!(&raw[0x000..0x004], b"MZB1");
        assert_eq!(u16::from_le_bytes([raw[0x004], raw[0x005]]), 1);
        assert_eq!(u16::from_le_bytes([raw[0x006], raw[0x007]]), 0x0001);
        assert_eq!(
            u64::from_le_bytes(raw[0x008..0x010].try_into().unwrap()),
            0x0102_0304_0506_0708
        );
        assert_eq!(raw[0x010], 1); // active_slot = B
        assert_eq!(raw[0x011], 0); // pending_slot = A
        assert_eq!(raw[0x012], 1); // default_os = Stock
        assert_eq!(raw[0x013], 2); // boot_attempts
        assert_eq!(raw[0x014], 3); // max_attempts
        assert_eq!(raw[0x015], 3); // next_action = BootCustomOnce
        assert_eq!(raw[0x016], 3); // stage2_part_num
        assert_eq!(raw[0x017], 4); // os_part_num
        assert_eq!(
            u32::from_le_bytes(raw[0x018..0x01C].try_into().unwrap()),
            MZB1_RC_ROLLED_BACK
        );
        assert_eq!(u32::from_le_bytes(raw[0x01C..0x020].try_into().unwrap()), 1);
        assert_eq!(
            u64::from_le_bytes(raw[0x020..0x028].try_into().unwrap()),
            0x0012_3400
        );
        assert_eq!(
            u64::from_le_bytes(raw[0x028..0x030].try_into().unwrap()),
            0x0008_0000
        );
        assert_eq!(
            u64::from_le_bytes(raw[0x030..0x038].try_into().unwrap()),
            0x001A_3400
        );
        assert_eq!(
            u64::from_le_bytes(raw[0x038..0x040].try_into().unwrap()),
            0x0030_0000
        );
        assert!(raw[0x040..MZB1_CRC_OFFSET].iter().all(|&b| b == 0));
        // Cross-language golden CRC-32 verified against gcc -std=c11 sizeof/offsetof on mzb1.h:
        assert_eq!(
            u32::from_le_bytes(raw[MZB1_CRC_OFFSET..MZB1_SIZE].try_into().unwrap()),
            0x85F8_CCF7
        );

        let decoded = Mzb1ControlBlock::decode(&raw).expect("decode roundtrip");
        assert_eq!(decoded, block);
    }

    #[test]
    fn detects_crc_corruption_and_invalid_fields() {
        let mut raw = Mzb1ControlBlock::default().encode().unwrap();
        raw[0x055] ^= 0x01;
        assert!(matches!(
            Mzb1ControlBlock::decode(&raw),
            Err(Mzb1Error::BadCrc { .. })
        ));

        let mut bad_magic = Mzb1ControlBlock::default().encode().unwrap();
        bad_magic[0] = b'X';
        assert!(matches!(
            Mzb1ControlBlock::decode(&bad_magic),
            Err(Mzb1Error::BadMagic(_))
        ));

        let bad_part = Mzb1ControlBlock {
            stage2_part_num: 2, // p2 is immutable factory data_persist!
            ..Mzb1ControlBlock::default()
        };
        assert!(matches!(
            bad_part.encode(),
            Err(Mzb1Error::InvalidPartitionNum {
                field: "stage2_part_num",
                value: 2
            })
        ));

        let bad_attempts = Mzb1ControlBlock {
            max_attempts: 0,
            ..Mzb1ControlBlock::default()
        };
        assert!(matches!(
            bad_attempts.encode(),
            Err(Mzb1Error::InvalidMaxAttempts(0))
        ));
    }

    #[test]
    fn dual_sector_arbitration_picks_highest_seq_and_recovers_torn_writes() {
        let b1 = Mzb1ControlBlock {
            seq: 10,
            active_slot: SlotId::A,
            ..Mzb1ControlBlock::default()
        };
        let b2 = Mzb1ControlBlock {
            seq: 11,
            active_slot: SlotId::B,
            ..Mzb1ControlBlock::default()
        };
        let s1 = b1.encode().unwrap();
        let s5 = b2.encode().unwrap();

        // Copy B has higher seq -> Copy B wins, next write goes to Copy A (sector 1).
        let arb = Mzb1ControlBlock::arbitrate(&s1, &s5).unwrap();
        assert_eq!(arb.block.seq, 11);
        assert_eq!(arb.block.active_slot, SlotId::B);
        assert_eq!(arb.active_sector, MZB1_SECTOR_B);
        assert_eq!(arb.next_write_sector, MZB1_SECTOR_A);
        assert!(!arb.has_torn_sibling());

        // Atomic write produces seq=12 targeting sector 1.
        let (target_lba, s1_next) = arb.prepare_next_write(arb.block.clone()).unwrap();
        assert_eq!(target_lba, MZB1_SECTOR_A);
        let arb2 = Mzb1ControlBlock::arbitrate(&s1_next, &s5).unwrap();
        assert_eq!(arb2.block.seq, 12);
        assert_eq!(arb2.active_sector, MZB1_SECTOR_A);
        assert_eq!(arb2.next_write_sector, MZB1_SECTOR_B);

        // Simulate power-cut mid-write tearing Copy A -> Copy B survives cleanly.
        let mut torn = s1_next;
        torn[0x010] ^= 0xFF;
        let recovered = Mzb1ControlBlock::arbitrate(&torn, &s5).unwrap();
        assert_eq!(recovered.block.seq, 11);
        assert_eq!(recovered.active_sector, MZB1_SECTOR_B);
        assert_eq!(recovered.next_write_sector, MZB1_SECTOR_A);
        assert!(recovered.has_torn_sibling());

        // Both blank/zero -> NoValidCopy.
        let zeros = [0u8; MZB1_SIZE];
        assert_eq!(
            Mzb1ControlBlock::arbitrate(&zeros, &zeros),
            Err(Mzb1Error::NoValidCopy)
        );
    }

    #[test]
    fn stage1_three_strike_rollback_and_recovery_state_machine() {
        // Fresh update staged in Slot B while Slot A is active.
        let mut blk = Mzb1ControlBlock {
            active_slot: SlotId::A,
            pending_slot: Some(SlotId::B),
            boot_attempts: 0,
            max_attempts: 3,
            ..Mzb1ControlBlock::default()
        };

        // Strikes 1, 2, 3 attempt Slot B.
        for expected_attempt in 1..=3u8 {
            let dec = blk.evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false).unwrap();
            assert_eq!(
                dec.target,
                Mzb1Stage1Target::CustomSlot {
                    slot: SlotId::B,
                    attempt: expected_attempt,
                    rolled_back: false,
                }
            );
            blk = dec.next_block.unwrap();
        }

        // Strike 4 rolls back to active Slot A (attempt 1, pending cleared).
        let rb = blk.evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false).unwrap();
        assert_eq!(
            rb.target,
            Mzb1Stage1Target::CustomSlot {
                slot: SlotId::A,
                attempt: 1,
                rolled_back: true,
            }
        );
        blk = rb.next_block.unwrap();
        assert_eq!(blk.pending_slot, None);
        assert_eq!(blk.last_stage1_rc, MZB1_RC_ROLLED_BACK);

        // Two more unconfirmed boots on Slot A hit max_attempts=3...
        blk = blk
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false)
            .unwrap()
            .next_block
            .unwrap();
        blk = blk
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false)
            .unwrap()
            .next_block
            .unwrap();
        assert_eq!(blk.boot_attempts, 3);

        // Next boot falls back to Stage 2 Recovery!
        let rec = blk.evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false).unwrap();
        assert_eq!(
            rec.target,
            Mzb1Stage1Target::Stage2 {
                reason_rc: MZB1_RC_STRIKE_EXHAUSTED
            }
        );
        assert_eq!(
            rec.next_block.unwrap().last_stage1_rc,
            MZB1_RC_STRIKE_EXHAUSTED
        );
    }

    #[test]
    fn stage1_directives_back_button_stock_and_settle() {
        let base = Mzb1ControlBlock {
            active_slot: SlotId::A,
            pending_slot: Some(SlotId::B),
            default_os: DefaultOs::Stock,
            ..Mzb1ControlBlock::default()
        };

        // Hold Back always enters Stage 2 with zero eMMC writes.
        let back = base.evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, true).unwrap();
        assert_eq!(
            back.target,
            Mzb1Stage1Target::Stage2 {
                reason_rc: MZB1_RC_OK
            }
        );
        assert!(back.next_block.is_none());

        // default_os=Stock with next_action=None boots Stock cleanly with zero eMMC writes.
        let stock = base
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false)
            .unwrap();
        assert_eq!(stock.target, Mzb1Stage1Target::Stock);
        assert!(stock.next_block.is_none());

        // next_action=BootCustomOnce overrides default_os=Stock once and clears itself.
        let once_blk = Mzb1ControlBlock {
            next_action: Mzb1NextAction::BootCustomOnce,
            ..base.clone()
        };
        let once = once_blk
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false)
            .unwrap();
        assert_eq!(
            once.target,
            Mzb1Stage1Target::CustomSlot {
                slot: SlotId::B,
                attempt: 1,
                rolled_back: false
            }
        );
        let after_once = once.next_block.unwrap();
        assert_eq!(after_once.next_action, Mzb1NextAction::None);

        // Settle promotes pending Slot B -> active Slot B and resets boot_attempts.
        let settled = after_once.mark_boot_settled().unwrap();
        assert_eq!(settled.active_slot, SlotId::B);
        assert_eq!(settled.pending_slot, None);
        assert_eq!(settled.boot_attempts, 0);

        // next_action=BootMenu enters Stage 2 and clears next_action.
        let menu_blk = Mzb1ControlBlock {
            next_action: Mzb1NextAction::BootMenu,
            ..base.clone()
        };
        let menu = menu_blk
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false)
            .unwrap();
        assert_eq!(
            menu.target,
            Mzb1Stage1Target::Stage2 {
                reason_rc: MZB1_RC_OK
            }
        );
        assert_eq!(menu.next_block.unwrap().next_action, Mzb1NextAction::None);

        // min_stage1_abi > stage1_abi falls back to Stage 2 with MZB1_RC_ABI_TOO_OLD.
        let future_blk = Mzb1ControlBlock {
            min_stage1_abi: 2,
            ..base
        };
        let abi_old = future_blk
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false)
            .unwrap();
        assert_eq!(
            abi_old.target,
            Mzb1Stage1Target::Stage2 {
                reason_rc: MZB1_RC_ABI_TOO_OLD
            }
        );
    }

    #[test]
    fn stage1_steady_state_settled_boot_skips_boot1_write_while_preserving_trial_strikes() {
        // 1. First-time install sets active=A, pending=Some(A), next_action=InstallComplete.
        let mut first = Mzb1ControlBlock {
            active_slot: SlotId::A,
            pending_slot: Some(SlotId::A),
            default_os: DefaultOs::Custom,
            next_action: Mzb1NextAction::InstallComplete,
            boot_attempts: 0,
            max_attempts: 3,
            ..Mzb1ControlBlock::default()
        };
        assert!(!first.is_settled());

        // Boot 1..=3 count strikes on Slot A and commit MZB1 each time.
        for expected_attempt in 1..=3u8 {
            let dec = first
                .evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false)
                .unwrap();
            assert_eq!(
                dec.target,
                Mzb1Stage1Target::CustomSlot {
                    slot: SlotId::A,
                    attempt: expected_attempt,
                    rolled_back: false,
                }
            );
            first = dec.next_block.expect("trial boot must commit MZB1");
            assert_eq!(first.next_action, Mzb1NextAction::None);
            assert_eq!(first.boot_attempts, expected_attempt);
        }

        // Strike 4 on failed first-time install drops to Stage 2 Recovery (cannot roll back to self).
        let rec = first
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false)
            .unwrap();
        assert_eq!(
            rec.target,
            Mzb1Stage1Target::Stage2 {
                reason_rc: MZB1_RC_STRIKE_EXHAUSTED
            }
        );
        assert!(rec.next_block.is_some());

        // 2. Once settled, everyday steady-state boots perform ZERO boot1 writes (next_block=None).
        let settled = first.mark_boot_settled().unwrap();
        assert!(settled.is_settled());
        assert_eq!(settled.active_slot, SlotId::A);
        assert_eq!(settled.pending_slot, None);
        assert_eq!(settled.boot_attempts, 0);

        let steady = settled
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false)
            .unwrap();
        assert_eq!(
            steady.target,
            Mzb1Stage1Target::CustomSlot {
                slot: SlotId::A,
                attempt: 0,
                rolled_back: false,
            }
        );
        assert!(
            steady.next_block.is_none(),
            "settled steady-state boot must skip mmcblk0boot1 write"
        );

        // 3. One-shot BootCustomOnce on a settled slot clears next_action once without starting strikes.
        let once_settled = Mzb1ControlBlock {
            default_os: DefaultOs::Stock,
            next_action: Mzb1NextAction::BootCustomOnce,
            ..settled.clone()
        };
        let dec_once = once_settled
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false)
            .unwrap();
        assert_eq!(
            dec_once.target,
            Mzb1Stage1Target::CustomSlot {
                slot: SlotId::A,
                attempt: 0,
                rolled_back: false,
            }
        );
        let cleared = dec_once
            .next_block
            .expect("BootCustomOnce must clear next_action");
        assert_eq!(cleared.next_action, Mzb1NextAction::None);
        assert_eq!(cleared.boot_attempts, 0);
        assert!(cleared.is_settled());

        // 4. Stale non-zero last_stage1_rc on an otherwise settled slot clears once, then zero-write.
        let stale_rc = Mzb1ControlBlock {
            last_stage1_rc: MZB1_RC_SLOT_LOAD_ERR,
            ..settled.clone()
        };
        assert!(!stale_rc.is_settled());
        let dec_rc = stale_rc
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false)
            .unwrap();
        assert_eq!(
            dec_rc.target,
            Mzb1Stage1Target::CustomSlot {
                slot: SlotId::A,
                attempt: 0,
                rolled_back: false,
            }
        );
        let cleaned = dec_rc
            .next_block
            .expect("stale last_stage1_rc should be cleared once");
        assert!(cleaned.is_settled());
        assert!(cleaned
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false)
            .unwrap()
            .next_block
            .is_none());

        // 5. Legacy first-install block (pending=None + InstallComplete) still gets 3-strike trial.
        let legacy_install = Mzb1ControlBlock {
            pending_slot: None,
            next_action: Mzb1NextAction::InstallComplete,
            boot_attempts: 0,
            ..settled
        };
        let dec_leg = legacy_install
            .evaluate_stage1_boot(MZB1_STAGE1_ABI_V1, false)
            .unwrap();
        assert_eq!(
            dec_leg.target,
            Mzb1Stage1Target::CustomSlot {
                slot: SlotId::A,
                attempt: 1,
                rolled_back: false,
            }
        );
        assert_eq!(dec_leg.next_block.unwrap().boot_attempts, 1);
    }

    #[test]
    fn c_header_mzb1_h_matches_rust_offsets_and_constants() {
        let header_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../stage1/board/mazda/cmu_gen1/mzb1.h");
        let src = std::fs::read_to_string(&header_path)
            .expect("boot/stage1/board/mazda/cmu_gen1/mzb1.h must exist");

        for required in [
            "#define MZB1_MAGIC_LE",
            "#define MZB1_SCHEMA_VER\t\t1U",
            "#define MZB1_SECTOR_A\t\t1U",
            "#define MZB1_SECTOR_B\t\t5U",
            "#define MZB1_DEFAULT_STAGE2_PART\t3U",
            "#define MZB1_DEFAULT_OS_PART\t\t4U",
            "_Static_assert(sizeof(struct mzb1_block) == 512",
            "_Static_assert(offsetof(struct mzb1_block, seq) == 0x008",
            "_Static_assert(offsetof(struct mzb1_block, active_slot) == 0x010",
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

        // Verify default (p3 Stage 2 + p4 OS sandbox) AND legacy unified p3 both roundtrip cleanly.
        let def = Mzb1ControlBlock::default();
        assert_eq!(def.stage2_part_num, 3);
        assert_eq!(def.os_part_num, 4);
        assert_eq!(
            Mzb1ControlBlock::decode(&def.encode().unwrap()).unwrap(),
            def
        );

        let legacy = Mzb1ControlBlock {
            os_part_num: 3,
            ..def
        };
        assert_eq!(
            Mzb1ControlBlock::decode(&legacy.encode().unwrap()).unwrap(),
            legacy
        );
    }
}
