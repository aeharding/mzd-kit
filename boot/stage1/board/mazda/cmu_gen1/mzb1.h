/* SPDX-License-Identifier: GPL-2.0+ */
/*
 * Shared 512-byte atomic A/B boot-control block (MZB1) for mzd-boot Stage 1
 * (Issue #38). Must match boot/crates/mzd-boot-layout/src/mzb1.rs byte-for-byte.
 *
 * Stored in mmcblk0boot1 (eMMC hardware partition 2) sectors 1 (0x0200) and
 * 5 (0x0A00), strictly disjoint from sectors 0/4 (GLC1) and 2..3/6..7 (MZF1).
 */

#ifndef __MZD_STAGE1_MZB1_H
#define __MZD_STAGE1_MZB1_H

#include <linux/stddef.h>
#include <linux/types.h>

#define MZB1_MAGIC_LE		0x31425A4DU	/* "MZB1" */
#define MZB1_SCHEMA_VER		1U
#define MZB1_SIZE		512U
#define MZB1_CRC_OFFSET		508U

#define MZB1_SECTOR_A		1U
#define MZB1_SECTOR_B		5U

#define MZB1_FLAG_VERBOSE_UART	0x0001U

#define MZB1_SLOT_A		0U
#define MZB1_SLOT_B		1U
#define MZB1_SLOT_NONE		0xFFU

#define MZB1_DEFAULT_CUSTOM	0U
#define MZB1_DEFAULT_STOCK	1U

#define MZB1_DEFAULT_MAX_ATT	3U
#define MZB1_MIN_ATTEMPTS	1U
#define MZB1_MAX_ATTEMPTS_CAP	10U

#define MZB1_ACTION_NONE		0U
#define MZB1_ACTION_BOOT_MENU		1U
#define MZB1_ACTION_BOOT_STOCK		2U
#define MZB1_ACTION_BOOT_CUSTOM_ONCE	3U
#define MZB1_ACTION_INSTALL_COMPLETE	4U

#define MZB1_DEFAULT_STAGE2_PART	3U
#define MZB1_DEFAULT_OS_PART		4U
#define MZB1_MIN_DATA_PART		3U
#define MZB1_MAX_DATA_PART		4U

#define MZB1_STAGE1_ABI_V1		1U

#define MZB1_RC_OK			0U
#define MZB1_RC_ROLLED_BACK		1U
#define MZB1_RC_STRIKE_EXHAUSTED	2U
#define MZB1_RC_SLOT_LOAD_ERR		3U
#define MZB1_RC_ABI_TOO_OLD		4U
#define MZB1_RC_STAGE2_LOAD_ERR		5U
#define MZB1_RC_STOCK_LOAD_ERR		6U

struct mzb1_block {
	u32 magic;		/* 0x000: "MZB1" (0x31425A4D LE) */
	u16 schema_ver;		/* 0x004: 1 */
	u16 flags;		/* 0x006: bit0 = MZB1_FLAG_VERBOSE_UART */
	u64 seq;		/* 0x008: strictly monotonic sequence number */
	u8 active_slot;		/* 0x010: 0=A, 1=B */
	u8 pending_slot;	/* 0x011: 0=A, 1=B, 0xFF=None */
	u8 default_os;		/* 0x012: 0=Custom, 1=Stock */
	u8 boot_attempts;	/* 0x013: consecutive unconfirmed strikes */
	u8 max_attempts;	/* 0x014: 1..=10 (default 3) */
	u8 next_action;		/* 0x015: MZB1_ACTION_* */
	u8 stage2_part_num;	/* 0x016: 3..=4 (default 3) */
	u8 os_part_num;		/* 0x017: 3..=4 (default 3 or 4) */
	u32 last_stage1_rc;	/* 0x018: MZB1_RC_* */
	u32 min_stage1_abi;	/* 0x01C: minimum Stage 1 ABI version */
	u64 p3_start_lba;	/* 0x020: expected p3 MBR start LBA (0=unchecked) */
	u64 p3_sectors;		/* 0x028: expected p3 MBR sector count (0=unchecked) */
	u64 p4_start_lba;	/* 0x030: expected p4 MBR start LBA (0=absent) */
	u64 p4_sectors;		/* 0x038: expected p4 MBR sector count (0=absent) */
	u8 reserved[444];	/* 0x040..0x1FB: zeroed */
	u32 crc32;		/* 0x1FC: IEEE 802.3 CRC-32 over [0x000..0x1FC) */
} __packed;

_Static_assert(sizeof(struct mzb1_block) == 512, "mzb1_block must be 512 bytes");
_Static_assert(offsetof(struct mzb1_block, magic) == 0x000, "magic offset");
_Static_assert(offsetof(struct mzb1_block, schema_ver) == 0x004, "schema_ver offset");
_Static_assert(offsetof(struct mzb1_block, flags) == 0x006, "flags offset");
_Static_assert(offsetof(struct mzb1_block, seq) == 0x008, "seq offset");
_Static_assert(offsetof(struct mzb1_block, active_slot) == 0x010, "active_slot offset");
_Static_assert(offsetof(struct mzb1_block, pending_slot) == 0x011, "pending_slot offset");
_Static_assert(offsetof(struct mzb1_block, default_os) == 0x012, "default_os offset");
_Static_assert(offsetof(struct mzb1_block, boot_attempts) == 0x013, "boot_attempts offset");
_Static_assert(offsetof(struct mzb1_block, max_attempts) == 0x014, "max_attempts offset");
_Static_assert(offsetof(struct mzb1_block, next_action) == 0x015, "next_action offset");
_Static_assert(offsetof(struct mzb1_block, stage2_part_num) == 0x016, "stage2_part_num offset");
_Static_assert(offsetof(struct mzb1_block, os_part_num) == 0x017, "os_part_num offset");
_Static_assert(offsetof(struct mzb1_block, last_stage1_rc) == 0x018, "last_stage1_rc offset");
_Static_assert(offsetof(struct mzb1_block, min_stage1_abi) == 0x01C, "min_stage1_abi offset");
_Static_assert(offsetof(struct mzb1_block, p3_start_lba) == 0x020, "p3_start_lba offset");
_Static_assert(offsetof(struct mzb1_block, p3_sectors) == 0x028, "p3_sectors offset");
_Static_assert(offsetof(struct mzb1_block, p4_start_lba) == 0x030, "p4_start_lba offset");
_Static_assert(offsetof(struct mzb1_block, p4_sectors) == 0x038, "p4_sectors offset");
_Static_assert(offsetof(struct mzb1_block, reserved) == 0x040, "reserved offset");
_Static_assert(offsetof(struct mzb1_block, crc32) == 0x1FC, "crc32 offset");

#endif /* __MZD_STAGE1_MZB1_H */
