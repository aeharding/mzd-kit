// SPDX-License-Identifier: GPL-3.0-or-later
//! Unbrickable 4-partition MBR layout planner & verifier for Two-Stage `mzd-boot` (`#37`/`#38`).
//!
//! Layout on Mazda Connect Gen-1 `MMC04G` (`7,684,096` 512-byte sectors = `3,752 MiB`):
//! - `p1`: Shrunk Stock `relfs` (`/tmp/mnt/resources`, `~1.19 GiB` on NA with generous update cushion;
//!   start sector bit-identical to factory `1,171,968`, INV-04)
//! - `p2`: Untouched Stock `data_persist` (`16..1,171,968`, `572.24 MiB`, **16-byte raw MBR entry
//!   bit-identical**, INV-02)
//! - `p3`: Fixed `16 MiB` (`32,768` sectors, `4 MiB`-aligned) `ext4` Stage 2 + car's own factory
//!   backups (`/mzd-boot/factory/{stock-zimage,stock-initrd,stage2-overlay.cpio,mbr-factory.bin,
//!   ffx00-sector0.bin}`), **unconditionally kernel-locked READ-ONLY in Linux 7** (patch `0010`)
//! - `p4`: Remainder (`~1.97 GiB` on NA, `4 MiB`-aligned) `ext4` writable custom OS sandbox
//!   (`/mzd-boot/{slots/{a,b},persist/*,boot-state.toml}`)
//!
//! Restore Factory verifies that `p1`+`p3`+`p4` lie strictly inside the backed-up factory `p1`
//! extent, `p2` never drifted, and returns a 100% bit-exact 512-byte factory `p1`+`p2` MBR!

#![forbid(unsafe_code)]

use crate::{
    compute_slot_budget, parse_factory_mbr_sector, required_relfs_p1_bytes, target_relfs_p1_bytes,
    DiskGeometry, FactoryMbrLayout, LayoutError, MbrPartition, ShrinkPolicy, SlotBudget,
    MBR_ENTRY_SIZE, MBR_SIGNATURE, MBR_SIG_OFFSET, MBR_TABLE_OFFSET, MBR_TYPE_LINUX, MIB,
    SECTORS_PER_MIB, SECTOR_SIZE,
};

/// Partition alignment boundary for two-stage `p3` and `p4` (`4 MiB` = `8,192` 512-byte sectors).
pub const TWO_STAGE_ALIGN_SECTORS: u64 = 4 * SECTORS_PER_MIB;

/// Fixed size of kernel-RO Stage 2 `mmcblk0p3` in MiB (`16 MiB`).
pub const STAGE2_P3_MIB: u64 = 16;

/// Fixed sector count of kernel-RO Stage 2 `mmcblk0p3` (`32,768` 512-byte sectors = `16 MiB`).
pub const STAGE2_P3_SECTORS: u64 = STAGE2_P3_MIB * SECTORS_PER_MIB;

/// Canonical relative paths inside kernel-RO Stage 2 `mmcblk0p3`.
pub const STAGE2_FACTORY_DIR_REL: &str = "mzd-boot/factory";
pub const STAGE2_STOCK_ZIMAGE_REL: &str = "mzd-boot/factory/stock-zimage";
pub const STAGE2_STOCK_INITRD_REL: &str = "mzd-boot/factory/stock-initrd";
pub const STAGE2_STOCK_CMDLINE_REL: &str = "mzd-boot/factory/stock-cmdline";
pub const STAGE2_OVERLAY_CPIO_REL: &str = "mzd-boot/factory/stage2-overlay.cpio";
pub const STAGE2_FACTORY_MBR_REL: &str = "mzd-boot/factory/mbr-factory.bin";
pub const STAGE2_FACTORY_SECTOR0_REL: &str = "mzd-boot/factory/ffx00-sector0.bin";

/// Installed 4-partition two-stage MBR layout (`p1` shrunk, `p2` untouched, `p3` 16 MiB Stage 2 RO,
/// `p4` writable OS sandbox).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TwoStageMbrLayout {
    pub disk: DiskGeometry,
    pub p1: MbrPartition,
    pub p2: MbrPartition,
    pub p3: MbrPartition,
    pub p4: MbrPartition,
}

/// Complete invariant-verified 4-partition two-stage install plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TwoStageInstallPlan {
    pub factory: FactoryMbrLayout,
    pub installed: TwoStageMbrLayout,
    pub used_p1_bytes: u64,
    pub required_p1_bytes: u64,
    pub p1_headroom_bytes: u64,
    /// Symmetric A/B slot + shared persistent state budget inside `mmcblk0p4`.
    pub slot_budget: SlotBudget,
}

/// Verified factory-revert plan proving 100% bit-exact restoration from 4-partition to factory
/// 2-partition (`p1`+`p2`) MBR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TwoStageRevertPlan {
    pub current: TwoStageMbrLayout,
    pub restored: FactoryMbrLayout,
    pub reclaimed_p3_sectors: u64,
    pub reclaimed_p4_sectors: u64,
}

fn ceil_div_u128(n: u128, d: u128) -> u128 {
    if n == 0 {
        0
    } else {
        (n - 1) / d + 1
    }
}

fn align_up(val: u64, align: u64) -> Result<u64, LayoutError> {
    let rem = val % align;
    if rem == 0 {
        Ok(val)
    } else {
        val.checked_add(align - rem)
            .ok_or(LayoutError::ArithmeticOverflow("two_stage align_up"))
    }
}

fn align_down(val: u64, align: u64) -> u64 {
    val - (val % align)
}

fn validate_part_bounds(p: &MbrPartition, total_sectors: u64) -> Result<(), LayoutError> {
    if p.start_sector == 0 {
        return Err(LayoutError::InvalidFactoryLayout(
            "partition overlaps MBR sector 0",
        ));
    }
    if p.sector_count == 0 {
        return Err(LayoutError::InvalidFactoryLayout(
            "partition has zero sector_count",
        ));
    }
    let end = p.end_sector()?;
    if end > total_sectors {
        return Err(LayoutError::InvalidFactoryLayout(
            "partition exceeds disk total_sectors",
        ));
    }
    Ok(())
}

fn decode_mbr_entry(raw: &[u8], index: u8) -> Option<MbrPartition> {
    let partition_type = raw[4];
    let start_sector = u64::from(u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]));
    let sector_count = u64::from(u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]));
    if partition_type == 0 && start_sector == 0 && sector_count == 0 {
        return None;
    }
    Some(MbrPartition {
        index,
        start_sector,
        sector_count,
        partition_type,
        bootable: raw[0] == 0x80,
    })
}

fn encode_mbr_entry(part: &MbrPartition) -> Result<[u8; MBR_ENTRY_SIZE], LayoutError> {
    let start_lba = u32::try_from(part.start_sector)
        .map_err(|_| LayoutError::ArithmeticOverflow("two_stage mbr start_lba u32"))?;
    let count_lba = u32::try_from(part.sector_count)
        .map_err(|_| LayoutError::ArithmeticOverflow("two_stage mbr sector_count u32"))?;
    let mut out = [0u8; MBR_ENTRY_SIZE];
    out[0] = if part.bootable { 0x80 } else { 0x00 };
    out[1] = 0xFE;
    out[2] = 0xFF;
    out[3] = 0xFF;
    out[4] = part.partition_type;
    out[5] = 0xFE;
    out[6] = 0xFF;
    out[7] = 0xFF;
    out[8..12].copy_from_slice(&start_lba.to_le_bytes());
    out[12..16].copy_from_slice(&count_lba.to_le_bytes());
    Ok(out)
}

/// Plan a fail-closed 4-partition two-stage MBR install:
/// - `p1`: shrunk Stock `relfs` (same start sector as factory `p1`)
/// - `p2`: byte-identical untouched factory `data_persist`
/// - `p3`: fixed `16 MiB` (`32,768` sectors, `4 MiB` aligned) Stage 2 + factory store
/// - `p4`: remainder (`4 MiB` aligned, `>= policy.min_p3_mib`) writable OS A/B + persist sandbox
pub fn plan_two_stage_install(
    factory: &FactoryMbrLayout,
    used_p1_bytes: u64,
    policy: &ShrinkPolicy,
) -> Result<TwoStageInstallPlan, LayoutError> {
    factory.validate()?;
    policy.validate()?;

    let align = policy.align_sectors.max(TWO_STAGE_ALIGN_SECTORS);
    if STAGE2_P3_SECTORS % align != 0 {
        return Err(LayoutError::InvalidPolicy(
            "STAGE2_P3_SECTORS must be an exact multiple of alignment boundary",
        ));
    }

    let orig_p1_bytes = factory.p1.size_bytes(factory.disk.sector_size)?;
    if used_p1_bytes > orig_p1_bytes {
        return Err(LayoutError::InvalidUsedBytes(
            "used_p1_bytes exceeds factory mmcblk0p1 capacity",
        ));
    }

    let required_p1_bytes = required_relfs_p1_bytes(used_p1_bytes, policy)?;
    let required_p1_sectors = u64::try_from(ceil_div_u128(
        u128::from(required_p1_bytes),
        u128::from(factory.disk.sector_size),
    ))
    .map_err(|_| LayoutError::ArithmeticOverflow("two_stage required_p1_sectors"))?;

    let orig_p1_end = factory.p1.end_sector()?;
    let min_p1_end = factory
        .p1
        .start_sector
        .checked_add(required_p1_sectors)
        .ok_or(LayoutError::ArithmeticOverflow("two_stage min_p1_end"))?;

    let min_p3_start = align_up(min_p1_end, align)?;
    let p4_end_sector = align_down(orig_p1_end, align);

    let required_p1_mib = ceil_div_u128(u128::from(required_p1_bytes), u128::from(MIB)) as u64;
    let available_p1_mib = orig_p1_bytes / MIB;

    let min_p4_start = min_p3_start
        .checked_add(STAGE2_P3_SECTORS)
        .ok_or(LayoutError::ArithmeticOverflow("two_stage min_p4_start"))?;

    if min_p4_start >= p4_end_sector {
        return Err(LayoutError::InsufficientSpace {
            required_p1_mib,
            available_p1_mib,
            reclaimed_p3_mib: 0,
            min_p3_mib: policy.min_p3_mib,
        });
    }

    let max_p4_sectors = p4_end_sector - min_p4_start;
    let max_p4_mib = (max_p4_sectors * factory.disk.sector_size) / MIB;
    if max_p4_mib < policy.min_p3_mib {
        return Err(LayoutError::InsufficientSpace {
            required_p1_mib,
            available_p1_mib,
            reclaimed_p3_mib: max_p4_mib,
            min_p3_mib: policy.min_p3_mib,
        });
    }

    // Apply the generous Stock update cushion (`relfs_target_cushion_mib`) when space allows,
    // clamping gracefully toward `relfs_safety_margin_mib` only if needed to preserve `16 MiB` p3
    // AND `p4 >= min_p3_mib` satisfying `compute_slot_budget`.
    let target_p1_bytes = target_relfs_p1_bytes(used_p1_bytes, policy)?;
    let target_p1_sectors = u64::try_from(ceil_div_u128(
        u128::from(target_p1_bytes),
        u128::from(factory.disk.sector_size),
    ))
    .map_err(|_| LayoutError::ArithmeticOverflow("two_stage target_p1_sectors"))?;
    let target_p1_end = factory.p1.start_sector.saturating_add(target_p1_sectors);
    let target_p3_start =
        align_up(target_p1_end.min(p4_end_sector), align).unwrap_or(p4_end_sector);

    let min_p4_sectors_needed = policy
        .min_p3_mib
        .checked_mul(MIB / factory.disk.sector_size)
        .ok_or(LayoutError::ArithmeticOverflow("two_stage min_p4_sectors"))?;
    let max_p3_start_raw = p4_end_sector
        .saturating_sub(min_p4_sectors_needed)
        .saturating_sub(STAGE2_P3_SECTORS);
    let mut max_p3_start = align_down(max_p3_start_raw, align).max(min_p3_start);
    while max_p3_start > min_p3_start {
        let cand_p4_start = max_p3_start.saturating_add(STAGE2_P3_SECTORS);
        if cand_p4_start < p4_end_sector {
            let cand_p4_mib = ((p4_end_sector - cand_p4_start) * factory.disk.sector_size) / MIB;
            if cand_p4_mib >= policy.min_p3_mib && compute_slot_budget(cand_p4_mib, policy).is_ok()
            {
                break;
            }
        }
        max_p3_start = max_p3_start.saturating_sub(align).max(min_p3_start);
    }

    let p3_start_sector = target_p3_start.clamp(min_p3_start, max_p3_start);
    let p4_start_sector = p3_start_sector
        .checked_add(STAGE2_P3_SECTORS)
        .ok_or(LayoutError::ArithmeticOverflow("two_stage p4_start"))?;
    let p4_sectors = p4_end_sector
        .checked_sub(p4_start_sector)
        .ok_or(LayoutError::InvariantViolation("p4_start exceeds p4_end"))?;
    let p4_mib = (p4_sectors * factory.disk.sector_size) / MIB;

    let new_p1 = MbrPartition {
        index: 1,
        start_sector: factory.p1.start_sector,
        sector_count: p3_start_sector - factory.p1.start_sector,
        partition_type: factory.p1.partition_type,
        bootable: factory.p1.bootable,
    };
    let new_p3 = MbrPartition {
        index: 3,
        start_sector: p3_start_sector,
        sector_count: STAGE2_P3_SECTORS,
        partition_type: MBR_TYPE_LINUX,
        bootable: false,
    };
    let new_p4 = MbrPartition {
        index: 4,
        start_sector: p4_start_sector,
        sector_count: p4_sectors,
        partition_type: MBR_TYPE_LINUX,
        bootable: false,
    };

    let installed = TwoStageMbrLayout {
        disk: factory.disk,
        p1: new_p1,
        p2: factory.p2, // INV-02: byte-identical preserved!
        p3: new_p3,
        p4: new_p4,
    };

    let slot_budget = compute_slot_budget(p4_mib, policy)?;
    let new_p1_bytes = new_p1.size_bytes(factory.disk.sector_size)?;
    let p1_headroom_bytes =
        new_p1_bytes
            .checked_sub(used_p1_bytes)
            .ok_or(LayoutError::InvariantViolation(
                "new p1 smaller than used_p1_bytes",
            ))?;

    let plan = TwoStageInstallPlan {
        factory: *factory,
        installed,
        used_p1_bytes,
        required_p1_bytes,
        p1_headroom_bytes,
        slot_budget,
    };
    verify_two_stage_install_invariants(&plan, policy)?;
    Ok(plan)
}

/// Independently audit every zero-brick invariant on a 4-partition [`TwoStageInstallPlan`].
pub fn verify_two_stage_install_invariants(
    plan: &TwoStageInstallPlan,
    policy: &ShrinkPolicy,
) -> Result<(), LayoutError> {
    plan.factory.validate()?;
    policy.validate()?;

    let inst = &plan.installed;
    if inst.disk != plan.factory.disk {
        return Err(LayoutError::InvariantViolation("disk geometry mutated"));
    }
    if inst.p2 != plan.factory.p2 {
        return Err(LayoutError::InvariantViolation(
            "mmcblk0p2 mutated (INV-02 violation)",
        ));
    }
    if inst.p1.index != 1 || inst.p2.index != 2 || inst.p3.index != 3 || inst.p4.index != 4 {
        return Err(LayoutError::InvariantViolation(
            "expected two-stage partition indices p1=1, p2=2, p3=3, p4=4",
        ));
    }

    validate_part_bounds(&inst.p1, inst.disk.total_sectors)?;
    validate_part_bounds(&inst.p2, inst.disk.total_sectors)?;
    validate_part_bounds(&inst.p3, inst.disk.total_sectors)?;
    validate_part_bounds(&inst.p4, inst.disk.total_sectors)?;

    if inst.p1.start_sector != plan.factory.p1.start_sector {
        return Err(LayoutError::InvariantViolation("p1 start_sector moved"));
    }
    if inst.p1.partition_type != plan.factory.p1.partition_type {
        return Err(LayoutError::InvariantViolation("p1 partition_type changed"));
    }
    if inst.p3.partition_type != MBR_TYPE_LINUX || inst.p4.partition_type != MBR_TYPE_LINUX {
        return Err(LayoutError::InvariantViolation(
            "p3 and p4 must have MBR partition type 0x83",
        ));
    }

    let orig_p1_end = plan.factory.p1.end_sector()?;
    let new_p1_end = inst.p1.end_sector()?;
    let p3_end = inst.p3.end_sector()?;
    let p4_end = inst.p4.end_sector()?;

    if new_p1_end > orig_p1_end || p3_end > orig_p1_end || p4_end > orig_p1_end {
        return Err(LayoutError::InvariantViolation(
            "shrunk p1, p3, or p4 extends past original factory p1",
        ));
    }
    if inst.p3.start_sector < new_p1_end {
        return Err(LayoutError::InvariantViolation("p3 overlaps shrunk p1"));
    }
    if inst.p4.start_sector < p3_end {
        return Err(LayoutError::InvariantViolation("p4 overlaps Stage 2 p3"));
    }
    if inst.p3.sector_count != STAGE2_P3_SECTORS {
        return Err(LayoutError::InvariantViolation(
            "Stage 2 p3 must be exactly 16 MiB (32,768 sectors)",
        ));
    }
    if inst.p3.start_sector % TWO_STAGE_ALIGN_SECTORS != 0
        || inst.p4.start_sector % TWO_STAGE_ALIGN_SECTORS != 0
        || p4_end % TWO_STAGE_ALIGN_SECTORS != 0
    {
        return Err(LayoutError::InvariantViolation(
            "Stage 2 p3/p4 boundaries must be 4 MiB aligned",
        ));
    }

    // Check all 6 unordered partition pairs for zero overlap.
    let parts = [inst.p1, inst.p2, inst.p3, inst.p4];
    for i in 0..parts.len() {
        for j in (i + 1)..parts.len() {
            if parts[i].overlaps(&parts[j])? {
                return Err(LayoutError::InvariantViolation(
                    "two-stage installed partitions overlap",
                ));
            }
        }
    }

    let p4_mib = inst.p4.size_mib(inst.disk.sector_size)?;
    if p4_mib < policy.min_p3_mib {
        return Err(LayoutError::InvariantViolation(
            "installed p4 smaller than policy minimum OS partition size",
        ));
    }
    if p4_mib != plan.slot_budget.p3_total_mib {
        return Err(LayoutError::InvariantViolation(
            "slot_budget total does not match installed p4 size",
        ));
    }

    let recomputed_required = required_relfs_p1_bytes(plan.used_p1_bytes, policy)?;
    if plan.required_p1_bytes != recomputed_required {
        return Err(LayoutError::InvariantViolation(
            "plan.required_p1_bytes mismatch",
        ));
    }
    let new_p1_bytes = inst.p1.size_bytes(inst.disk.sector_size)?;
    if new_p1_bytes < recomputed_required {
        return Err(LayoutError::InvariantViolation(
            "new p1 smaller than required RelFS bytes",
        ));
    }
    let expected_headroom =
        new_p1_bytes
            .checked_sub(plan.used_p1_bytes)
            .ok_or(LayoutError::InvariantViolation(
                "new p1 smaller than used_p1_bytes",
            ))?;
    if plan.p1_headroom_bytes != expected_headroom {
        return Err(LayoutError::InvariantViolation(
            "plan.p1_headroom_bytes mismatch",
        ));
    }
    if plan.slot_budget.slot_a_mib != plan.slot_budget.slot_b_mib
        || plan.slot_budget.slot_a_mib < policy.min_slot_mib
        || plan.slot_budget.persist_mib < policy.min_persist_mib
    {
        return Err(LayoutError::InvariantViolation(
            "p4 slot budget violated A/B symmetry or minimums",
        ));
    }
    Ok(())
}

/// Produce a patched 512-byte MBR sector for a 4-partition two-stage install while preserving
/// bytes `0..446`, `p2`'s exact 16-byte raw entry (`462..478`), and `0x55AA` (`510..512`)
/// bit-for-bit.
pub fn patch_two_stage_mbr_sector(
    factory_sector0: &[u8; 512],
    plan: &TwoStageInstallPlan,
    policy: &ShrinkPolicy,
) -> Result<[u8; 512], LayoutError> {
    verify_two_stage_install_invariants(plan, policy)?;
    let parsed = parse_factory_mbr_sector(factory_sector0, plan.factory.disk)?;
    if parsed != plan.factory {
        return Err(LayoutError::InvariantViolation(
            "raw factory MBR does not match plan.factory",
        ));
    }
    let mut out = *factory_sector0;
    let p1_bytes = encode_mbr_entry(&plan.installed.p1)?;
    let p3_bytes = encode_mbr_entry(&plan.installed.p3)?;
    let p4_bytes = encode_mbr_entry(&plan.installed.p4)?;
    out[MBR_TABLE_OFFSET..MBR_TABLE_OFFSET + MBR_ENTRY_SIZE].copy_from_slice(&p1_bytes);
    // p2 (462..478) is deliberately left byte-for-byte untouched!
    out[MBR_TABLE_OFFSET + 2 * MBR_ENTRY_SIZE..MBR_TABLE_OFFSET + 3 * MBR_ENTRY_SIZE]
        .copy_from_slice(&p3_bytes);
    out[MBR_TABLE_OFFSET + 3 * MBR_ENTRY_SIZE..MBR_TABLE_OFFSET + 4 * MBR_ENTRY_SIZE]
        .copy_from_slice(&p4_bytes);
    Ok(out)
}

/// Parse a raw 512-byte MBR sector into a validated 4-partition [`TwoStageMbrLayout`].
pub fn parse_two_stage_mbr_sector(
    sector0: &[u8; 512],
    disk: DiskGeometry,
) -> Result<TwoStageMbrLayout, LayoutError> {
    if disk.sector_size != SECTOR_SIZE {
        return Err(LayoutError::UnsupportedSectorSize(disk.sector_size));
    }
    if sector0[MBR_SIG_OFFSET..512] != MBR_SIGNATURE {
        return Err(LayoutError::InvalidFactoryLayout(
            "missing 0x55AA MBR boot signature",
        ));
    }
    let p1 = decode_mbr_entry(
        &sector0[MBR_TABLE_OFFSET..MBR_TABLE_OFFSET + MBR_ENTRY_SIZE],
        1,
    )
    .ok_or(LayoutError::InvalidFactoryLayout("missing MBR entry p1"))?;
    let p2 = decode_mbr_entry(
        &sector0[MBR_TABLE_OFFSET + MBR_ENTRY_SIZE..MBR_TABLE_OFFSET + 2 * MBR_ENTRY_SIZE],
        2,
    )
    .ok_or(LayoutError::InvalidFactoryLayout("missing MBR entry p2"))?;
    let p3 = decode_mbr_entry(
        &sector0[MBR_TABLE_OFFSET + 2 * MBR_ENTRY_SIZE..MBR_TABLE_OFFSET + 3 * MBR_ENTRY_SIZE],
        3,
    )
    .ok_or(LayoutError::InvalidFactoryLayout("missing MBR entry p3"))?;
    let p4 = decode_mbr_entry(
        &sector0[MBR_TABLE_OFFSET + 3 * MBR_ENTRY_SIZE..MBR_TABLE_OFFSET + 4 * MBR_ENTRY_SIZE],
        4,
    )
    .ok_or(LayoutError::InvalidFactoryLayout("missing MBR entry p4"))?;

    for p in [&p1, &p2, &p3, &p4] {
        validate_part_bounds(p, disk.total_sectors)?;
        if p.partition_type != MBR_TYPE_LINUX {
            return Err(LayoutError::InvalidFactoryLayout(
                "two-stage MBR partitions must have Linux type 0x83",
            ));
        }
    }
    let parts = [p1, p2, p3, p4];
    for i in 0..parts.len() {
        for j in (i + 1)..parts.len() {
            if parts[i].overlaps(&parts[j])? {
                return Err(LayoutError::OverlappingPartitions(
                    "two-stage MBR partitions overlap",
                ));
            }
        }
    }
    Ok(TwoStageMbrLayout {
        disk,
        p1,
        p2,
        p3,
        p4,
    })
}

/// Plan and verify a 100% bit-exact factory MBR revert from an installed 4-partition two-stage
/// layout back to factory `p1`+`p2` (reclaiming both `p3` and `p4`).
pub fn plan_two_stage_factory_revert(
    factory_backup: &FactoryMbrLayout,
    installed: &TwoStageMbrLayout,
) -> Result<TwoStageRevertPlan, LayoutError> {
    factory_backup.validate()?;
    if installed.disk != factory_backup.disk {
        return Err(LayoutError::InvariantViolation(
            "two-stage revert disk geometry mismatch",
        ));
    }
    if installed.p2 != factory_backup.p2 {
        return Err(LayoutError::InvariantViolation(
            "two-stage revert detected unexpected p2 drift",
        ));
    }
    validate_part_bounds(&installed.p1, installed.disk.total_sectors)?;
    validate_part_bounds(&installed.p3, installed.disk.total_sectors)?;
    validate_part_bounds(&installed.p4, installed.disk.total_sectors)?;
    if installed.p1.start_sector != factory_backup.p1.start_sector {
        return Err(LayoutError::InvariantViolation(
            "two-stage revert detected unexpected p1 start_sector drift",
        ));
    }

    let orig_p1_end = factory_backup.p1.end_sector()?;
    let new_p1_end = installed.p1.end_sector()?;
    let p3_end = installed.p3.end_sector()?;
    let p4_end = installed.p4.end_sector()?;
    if installed.p3.start_sector < new_p1_end
        || p3_end > orig_p1_end
        || installed.p4.start_sector < p3_end
        || p4_end > orig_p1_end
    {
        return Err(LayoutError::InvariantViolation(
            "installed p3/p4 lie outside backed-up factory p1 extent",
        ));
    }

    let restored = FactoryMbrLayout {
        disk: installed.disk,
        p1: factory_backup.p1,
        p2: installed.p2,
        p3: None,
        p4: None,
    };
    if restored != *factory_backup {
        return Err(LayoutError::InvariantViolation(
            "restored MBR does not match factory backup bit-for-bit",
        ));
    }

    Ok(TwoStageRevertPlan {
        current: *installed,
        restored,
        reclaimed_p3_sectors: installed.p3.sector_count,
        reclaimed_p4_sectors: installed.p4.sector_count,
    })
}

/// Validate a 4-partition MBR against the backed-up raw 512-byte factory MBR and return the
/// verified bit-exact factory `p1`+`p2` MBR sector (zeros `p3`/`p4` and restores `p1` + bootcode).
pub fn restore_factory_mbr_sector_from_two_stage(
    current_sector0: &[u8; 512],
    factory_backup_sector0: &[u8; 512],
    disk: DiskGeometry,
) -> Result<[u8; 512], LayoutError> {
    let factory = parse_factory_mbr_sector(factory_backup_sector0, disk)?;
    let current = parse_two_stage_mbr_sector(current_sector0, disk)?;
    // Verify raw 16-byte p2 entry (462..478) is literally bit-for-bit unchanged!
    let p2_off = MBR_TABLE_OFFSET + MBR_ENTRY_SIZE;
    if current_sector0[p2_off..p2_off + MBR_ENTRY_SIZE]
        != factory_backup_sector0[p2_off..p2_off + MBR_ENTRY_SIZE]
    {
        return Err(LayoutError::InvariantViolation(
            "raw 16-byte p2 MBR entry drifted during two-stage install",
        ));
    }
    let _revert = plan_two_stage_factory_revert(&factory, &current)?;
    Ok(*factory_backup_sector0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        RegionProfile, HARDWARE_EMMC_TOTAL_SECTORS, HARDWARE_FACTORY_P1_START_SECTOR,
        HARDWARE_FACTORY_P2_SECTORS, HARDWARE_FACTORY_P2_START_SECTOR,
    };

    fn synthetic_factory_mbr_sector() -> [u8; 512] {
        let factory = FactoryMbrLayout::hardware_factory();
        let mut s0 = [0u8; 512];
        // Distinctive bootcode + disk signature bytes to prove 0..446 preservation
        for (i, b) in s0[..MBR_TABLE_OFFSET].iter_mut().enumerate() {
            *b = ((i * 37) ^ 0xA5) as u8;
        }
        let p1 = encode_mbr_entry(&factory.p1).unwrap();
        let mut p2 = encode_mbr_entry(&factory.p2).unwrap();
        // Custom OEM CHS bytes inside p2 to prove raw 16-byte entry is preserved untouched!
        p2[1] = 0x01;
        p2[2] = 0x02;
        p2[3] = 0x03;
        s0[MBR_TABLE_OFFSET..MBR_TABLE_OFFSET + MBR_ENTRY_SIZE].copy_from_slice(&p1);
        s0[MBR_TABLE_OFFSET + MBR_ENTRY_SIZE..MBR_TABLE_OFFSET + 2 * MBR_ENTRY_SIZE]
            .copy_from_slice(&p2);
        s0[MBR_SIG_OFFSET..512].copy_from_slice(&MBR_SIGNATURE);
        s0
    }

    #[test]
    fn two_stage_four_partition_plans_fit_mmc04g_across_na_4a_eu_with_zero_overlap() {
        let factory = FactoryMbrLayout::hardware_factory();
        let policy = ShrinkPolicy::default();

        // NA (~878 MiB used): p1 ~1.17 GiB (1,195 MiB), p2 572 MiB untouched, p3 16 MiB, p4 ~1.92 GiB (~1,968 MiB)
        let na = plan_two_stage_install(
            &factory,
            RegionProfile::Na.typical_resources_used_bytes(),
            &policy,
        )
        .expect("NA two-stage plan");
        assert_eq!(
            na.installed.p2.start_sector,
            HARDWARE_FACTORY_P2_START_SECTOR
        );
        assert_eq!(na.installed.p2.sector_count, HARDWARE_FACTORY_P2_SECTORS);
        assert_eq!(
            na.installed.p1.start_sector,
            HARDWARE_FACTORY_P1_START_SECTOR
        );
        assert_eq!(na.installed.p3.sector_count, STAGE2_P3_SECTORS);
        assert_eq!(na.installed.p3.size_mib(SECTOR_SIZE).unwrap(), 16);
        assert_eq!(na.installed.p3.start_sector % TWO_STAGE_ALIGN_SECTORS, 0);
        assert_eq!(na.installed.p4.start_sector % TWO_STAGE_ALIGN_SECTORS, 0);
        assert_eq!(
            na.installed.p4.end_sector().unwrap(),
            HARDWARE_EMMC_TOTAL_SECTORS
        );
        let na_p4_mib = na.installed.p4.size_mib(SECTOR_SIZE).unwrap();
        assert!(
            (1940..=2050).contains(&na_p4_mib),
            "NA p4 should be ~1.92 GiB (1,968 MiB), got {na_p4_mib} MiB"
        );
        assert!(na.p1_headroom_bytes / MIB >= 300);

        // 4A ADR (~1,978.6 MiB used) & EU (~2,437 MiB used) both succeed inside 7,684,096 sectors!
        for region in [RegionProfile::Adr4a, RegionProfile::Eu] {
            let plan =
                plan_two_stage_install(&factory, region.typical_resources_used_bytes(), &policy)
                    .unwrap_or_else(|e| panic!("region {} failed: {e}", region.as_str()));
            assert_eq!(plan.installed.p2, factory.p2);
            assert_eq!(plan.installed.p3.sector_count, STAGE2_P3_SECTORS);
            assert_eq!(plan.installed.p3.start_sector % TWO_STAGE_ALIGN_SECTORS, 0);
            assert_eq!(plan.installed.p4.start_sector % TWO_STAGE_ALIGN_SECTORS, 0);
            assert!(plan.installed.p4.end_sector().unwrap() <= HARDWARE_EMMC_TOTAL_SECTORS);
            assert!(plan.installed.p4.size_mib(SECTOR_SIZE).unwrap() >= policy.min_p3_mib);
            assert_eq!(plan.slot_budget.slot_a_mib, plan.slot_budget.slot_b_mib);
        }
    }

    #[test]
    fn two_stage_mbr_patch_and_factory_revert_are_bit_exact() {
        let factory = FactoryMbrLayout::hardware_factory();
        let policy = ShrinkPolicy::default();
        let raw_factory = synthetic_factory_mbr_sector();
        let plan = plan_two_stage_install(
            &factory,
            RegionProfile::Na.typical_resources_used_bytes(),
            &policy,
        )
        .unwrap();

        let patched = patch_two_stage_mbr_sector(&raw_factory, &plan, &policy).unwrap();
        // Bootcode (0..446), exact raw p2 entry (462..478), and 0x55AA preserved bit-for-bit!
        assert_eq!(
            &patched[..MBR_TABLE_OFFSET],
            &raw_factory[..MBR_TABLE_OFFSET]
        );
        let p2_off = MBR_TABLE_OFFSET + MBR_ENTRY_SIZE;
        assert_eq!(
            &patched[p2_off..p2_off + MBR_ENTRY_SIZE],
            &raw_factory[p2_off..p2_off + MBR_ENTRY_SIZE]
        );
        assert_eq!(&patched[MBR_SIG_OFFSET..512], &MBR_SIGNATURE);

        // Parsing patched 4-partition MBR matches plan 1:1
        let parsed = parse_two_stage_mbr_sector(&patched, factory.disk).unwrap();
        assert_eq!(parsed, plan.installed);

        // Restore Factory yields 100% bit-exact original 512-byte factory MBR (zero p3/p4)!
        let restored =
            restore_factory_mbr_sector_from_two_stage(&patched, &raw_factory, factory.disk)
                .unwrap();
        assert_eq!(restored, raw_factory);

        let rev = plan_two_stage_factory_revert(&factory, &parsed).unwrap();
        assert_eq!(rev.reclaimed_p3_sectors, STAGE2_P3_SECTORS);
        assert_eq!(rev.reclaimed_p4_sectors, plan.installed.p4.sector_count);
        assert_eq!(
            parsed.p1.sector_count + rev.reclaimed_p3_sectors + rev.reclaimed_p4_sectors,
            factory.p1.sector_count
        );

        // Tampering p2 raw byte fails closed!
        let mut tampered_p2 = patched;
        tampered_p2[p2_off + 1] ^= 0xFF;
        assert!(restore_factory_mbr_sector_from_two_stage(
            &tampered_p2,
            &raw_factory,
            factory.disk
        )
        .is_err());
    }

    #[test]
    fn two_stage_verifier_rejects_misaligned_or_overlapping_or_wrong_p3_size() {
        let factory = FactoryMbrLayout::hardware_factory();
        let policy = ShrinkPolicy::default();
        let mut plan = plan_two_stage_install(
            &factory,
            RegionProfile::Na.typical_resources_used_bytes(),
            &policy,
        )
        .unwrap();

        // Wrong p3 size fails closed
        let mut bad_p3 = plan;
        bad_p3.installed.p3.sector_count = STAGE2_P3_SECTORS / 2;
        assert!(verify_two_stage_install_invariants(&bad_p3, &policy).is_err());

        // Overlapping p3/p4 fails closed
        let mut bad_ov = plan;
        bad_ov.installed.p4.start_sector -= 8;
        assert!(verify_two_stage_install_invariants(&bad_ov, &policy).is_err());

        // Mutated p2 fails closed
        plan.installed.p2.sector_count -= 1;
        assert!(verify_two_stage_install_invariants(&plan, &policy).is_err());
    }
}
