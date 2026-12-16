/* SPDX-License-Identifier: GPL-2.0+ */
/*
 * Shared 512-byte atomic single-slot boot-control block (MZB1 schema v2) for
 * mzd-boot Stage 1 (Issue #38). Must match boot/crates/mzd-boot-layout/src/mzb1.rs
 * byte-for-byte.
 *
 * Stored in mmcblk0boot1 (eMMC hardware partition 2) sectors 1 (0x0200) and
 * 5 (0x0A00), strictly disjoint from sectors 2..3 and 6..7 (MZF1 factory anchor).
 *
 * Pure C11 header (zero U-Boot runtime dependencies) so both Stage 1 U-Boot and
 * host C11 build-gate truth-table tests execute the exact same validation and
 * state-machine implementation.
 */

#ifndef __MZD_STAGE1_MZB1_H
#define __MZD_STAGE1_MZB1_H

#ifdef __UBOOT__
#include <linux/stddef.h>
#include <linux/string.h>
#include <linux/types.h>
#else
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
#ifndef __packed
#define __packed __attribute__((packed))
#endif
#endif

#define MZB1_MAGIC_LE			0x31425A4DU	/* "MZB1" */
#define MZB1_SCHEMA_VER_LEGACY_V1	1U
#define MZB1_SCHEMA_VER			2U
#define MZB1_SIZE			512U
#define MZB1_CRC_OFFSET			508U

#define MZB1_SECTOR_A			1U
#define MZB1_SECTOR_B			5U

#define MZB1_FLAG_VERBOSE_UART		0x0001U

#define MZB1_TRIAL_SETTLED		0U
#define MZB1_TRIAL_PENDING		1U

#define MZB1_DEFAULT_CUSTOM		0U
#define MZB1_DEFAULT_STOCK		1U

#define MZB1_DEFAULT_MAX_ATT		3U
#define MZB1_MIN_ATTEMPTS		1U
#define MZB1_MAX_ATTEMPTS_CAP		10U

#define MZB1_ACTION_NONE		0U
#define MZB1_ACTION_BOOT_MENU		1U
#define MZB1_ACTION_BOOT_STOCK		2U
#define MZB1_ACTION_BOOT_CUSTOM_ONCE	3U
#define MZB1_ACTION_INSTALL_COMPLETE	4U

#define MZB1_DEFAULT_STAGE2_PART	3U
#define MZB1_DEFAULT_OS_PART		4U
#define MZB1_MIN_DATA_PART		3U
#define MZB1_MAX_DATA_PART		4U

#define MZB1_STAGE1_ABI_V2		2U

#define MZB1_RC_OK			0U
/* 1U reserved (retired v1 MZB1_RC_ROLLED_BACK) */
#define MZB1_RC_STRIKE_EXHAUSTED	2U
#define MZB1_RC_OS_LOAD_ERR		3U
#define MZB1_RC_ABI_TOO_OLD		4U
#define MZB1_RC_STAGE2_LOAD_ERR		5U
#define MZB1_RC_STOCK_LOAD_ERR		6U

struct mzb1_block {
	u32 magic;		/* 0x000: "MZB1" (0x31425A4D LE) */
	u16 schema_ver;		/* 0x004: 2 (single-slot v2) */
	u16 flags;		/* 0x006: bit0 = MZB1_FLAG_VERBOSE_UART */
	u64 seq;		/* 0x008: strictly monotonic sequence number */
	u8 trial_pending;	/* 0x010: 0=settled steady-state, 1=active trial */
	u8 reserved0;		/* 0x011: strictly 0 (retires v1 pending_slot) */
	u8 default_os;		/* 0x012: 0=Custom, 1=Stock */
	u8 boot_attempts;	/* 0x013: consecutive unconfirmed strikes (0 settled) */
	u8 max_attempts;	/* 0x014: 1..=10 (default 3) */
	u8 next_action;		/* 0x015: MZB1_ACTION_* */
	u8 stage2_part_num;	/* 0x016: 3..=4 (default 3) */
	u8 os_part_num;		/* 0x017: 3..=4 (default 4) */
	u32 last_stage1_rc;	/* 0x018: MZB1_RC_* */
	u32 min_stage1_abi;	/* 0x01C: minimum Stage 1 ABI version (default 2) */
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
_Static_assert(offsetof(struct mzb1_block, trial_pending) == 0x010, "trial_pending offset");
_Static_assert(offsetof(struct mzb1_block, reserved0) == 0x011, "reserved0 offset");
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

enum mzb1_boot_kind {
	MZB1_TARGET_CUSTOM_OS = 0,
	MZB1_TARGET_STAGE2    = 1,
	MZB1_TARGET_STOCK     = 2,
};

struct mzb1_decision {
	enum mzb1_boot_kind kind;
	u8 attempt;		/* 0 on steady-state settled boot; 1..=max_attempts during trial */
	u32 reason_rc;		/* MZB1_RC_* */
	bool need_commit;	/* true iff next_block must be committed to boot1 */
	struct mzb1_block next_block;
};

/* Pure C11 IEEE 802.3 CRC-32 (0xEDB88320 reflected polynomial) */
static inline u32 mzb1_crc32_ieee(const void *data, size_t len)
{
	const u8 *p = (const u8 *)data;
	u32 crc = 0xFFFFFFFFU;
	size_t i;
	int b;

	for (i = 0; i < len; i++) {
		crc ^= (u32)p[i];
		for (b = 0; b < 8; b++)
			crc = (crc >> 1) ^ (0xEDB88320U & (0U - (crc & 1U)));
	}
	return ~crc;
}

static inline void mzb1_finalize_crc(struct mzb1_block *blk)
{
	blk->magic = MZB1_MAGIC_LE;
	blk->schema_ver = MZB1_SCHEMA_VER;
	blk->reserved0 = 0U;
	memset(blk->reserved, 0, sizeof(blk->reserved));
	blk->crc32 = mzb1_crc32_ieee(blk, MZB1_CRC_OFFSET);
}

static inline bool mzb1_validate(const struct mzb1_block *blk)
{
	if (!blk)
		return false;
	if (blk->magic != MZB1_MAGIC_LE)
		return false;
	if (blk->schema_ver != MZB1_SCHEMA_VER)
		return false;
	if (blk->trial_pending > MZB1_TRIAL_PENDING)
		return false;
	if (blk->reserved0 != 0U)
		return false;
	if (blk->default_os > MZB1_DEFAULT_STOCK)
		return false;
	if (blk->max_attempts < MZB1_MIN_ATTEMPTS ||
	    blk->max_attempts > MZB1_MAX_ATTEMPTS_CAP)
		return false;
	if (blk->next_action > MZB1_ACTION_INSTALL_COMPLETE)
		return false;
	if (blk->stage2_part_num < MZB1_MIN_DATA_PART ||
	    blk->stage2_part_num > MZB1_MAX_DATA_PART)
		return false;
	if (blk->os_part_num < MZB1_MIN_DATA_PART ||
	    blk->os_part_num > MZB1_MAX_DATA_PART)
		return false;

	return mzb1_crc32_ieee(blk, MZB1_CRC_OFFSET) == blk->crc32;
}

/*
 * Fail-closed legacy v1 detector: recognizes a valid-CRC schema_ver == 1 block
 * so Stage 1 v2 can route straight to Stage 2 Recovery (0 boot1 writes) instead
 * of falling into blank-MZB1 RAM-bench mode.
 */
static inline bool mzb1_is_legacy_v1(const struct mzb1_block *blk)
{
	if (!blk)
		return false;
	if (blk->magic != MZB1_MAGIC_LE)
		return false;
	if (blk->schema_ver != MZB1_SCHEMA_VER_LEGACY_V1)
		return false;

	return mzb1_crc32_ieee(blk, MZB1_CRC_OFFSET) == blk->crc32;
}

static inline bool mzb1_is_settled(const struct mzb1_block *blk)
{
	return blk &&
	       blk->trial_pending == MZB1_TRIAL_SETTLED &&
	       blk->boot_attempts == 0U &&
	       blk->last_stage1_rc == MZB1_RC_OK;
}

/*
 * Pure C11 single-slot Stage 1 boot state machine (exact mirror of
 * boot/crates/mzd-boot-layout/src/mzb1.rs::evaluate_stage1_boot()).
 *
 * Priority order:
 *   1. Hardware Back key held -> Stage 2 (RC_OK, zero boot1 writes)
 *   2. min_stage1_abi > stage1_abi -> Stage 2 (RC_ABI_TOO_OLD, commit)
 *   3. next_action == BootMenu -> clear action, Stage 2 (RC_OK, commit)
 *   4. next_action == BootStock or (default_os == Stock without
 *      BootCustomOnce/InstallComplete) -> Stock (commit only to clear BootStock)
 *   5. Custom OS (p4:/mzd-boot/os/boot/):
 *      - InstallComplete clears action, arms trial_pending = 1, resets boot_attempts = 0
 *      - BootCustomOnce clears action
 *      - Settled steady-state (trial_pending == 0 && boot_attempts == 0):
 *        boots directly with attempt = 0 and ZERO boot1 writes when
 *        !had_action && last_stage1_rc == OK
 *      - Active 3-strike trial (trial_pending == 1 || boot_attempts > 0):
 *        if boot_attempts >= max_attempts -> Stage 2 (RC_STRIKE_EXHAUSTED, commit);
 *        else increment boot_attempts -> Custom OS (attempt = boot_attempts, commit)
 */
static inline void mzb1_plan_boot(const struct mzb1_block *cur, u32 stage1_abi,
				  bool back_held, struct mzb1_decision *out)
{
	struct mzb1_block next;
	bool had_install_complete;
	bool had_action;

	if (!out)
		return;
	memset(out, 0, sizeof(*out));
	if (!cur) {
		out->kind = MZB1_TARGET_STAGE2;
		out->reason_rc = MZB1_RC_OK;
		out->need_commit = false;
		return;
	}

	next = *cur;

	if (back_held) {
		out->kind = MZB1_TARGET_STAGE2;
		out->reason_rc = MZB1_RC_OK;
		out->need_commit = false;
		return;
	}

	if (cur->min_stage1_abi > stage1_abi) {
		next.last_stage1_rc = MZB1_RC_ABI_TOO_OLD;
		out->kind = MZB1_TARGET_STAGE2;
		out->reason_rc = MZB1_RC_ABI_TOO_OLD;
		out->need_commit = true;
		out->next_block = next;
		return;
	}

	if (cur->next_action == MZB1_ACTION_BOOT_MENU) {
		next.next_action = MZB1_ACTION_NONE;
		next.last_stage1_rc = MZB1_RC_OK;
		out->kind = MZB1_TARGET_STAGE2;
		out->reason_rc = MZB1_RC_OK;
		out->need_commit = true;
		out->next_block = next;
		return;
	}

	if (cur->next_action == MZB1_ACTION_BOOT_STOCK ||
	    (cur->default_os == MZB1_DEFAULT_STOCK &&
	     cur->next_action != MZB1_ACTION_BOOT_CUSTOM_ONCE &&
	     cur->next_action != MZB1_ACTION_INSTALL_COMPLETE)) {
		out->kind = MZB1_TARGET_STOCK;
		out->reason_rc = MZB1_RC_OK;
		if (cur->next_action == MZB1_ACTION_BOOT_STOCK) {
			next.next_action = MZB1_ACTION_NONE;
			next.last_stage1_rc = MZB1_RC_OK;
			out->need_commit = true;
			out->next_block = next;
		}
		return;
	}

	had_install_complete = (next.next_action == MZB1_ACTION_INSTALL_COMPLETE);
	had_action = (next.next_action != MZB1_ACTION_NONE);
	if (had_install_complete) {
		next.next_action = MZB1_ACTION_NONE;
		next.trial_pending = MZB1_TRIAL_PENDING;
		next.boot_attempts = 0U;
	} else if (next.next_action == MZB1_ACTION_BOOT_CUSTOM_ONCE) {
		next.next_action = MZB1_ACTION_NONE;
	}

	if (next.trial_pending == MZB1_TRIAL_SETTLED && next.boot_attempts == 0U) {
		out->kind = MZB1_TARGET_CUSTOM_OS;
		out->attempt = 0U;
		out->reason_rc = MZB1_RC_OK;
		if (had_action || next.last_stage1_rc != MZB1_RC_OK) {
			next.last_stage1_rc = MZB1_RC_OK;
			out->need_commit = true;
			out->next_block = next;
		} else {
			out->need_commit = false;
		}
		return;
	}

	if (next.boot_attempts >= next.max_attempts) {
		next.last_stage1_rc = MZB1_RC_STRIKE_EXHAUSTED;
		out->kind = MZB1_TARGET_STAGE2;
		out->attempt = 0U;
		out->reason_rc = MZB1_RC_STRIKE_EXHAUSTED;
		out->need_commit = true;
		out->next_block = next;
		return;
	}

	if (next.boot_attempts < 0xFFU)
		next.boot_attempts++;
	next.last_stage1_rc = MZB1_RC_OK;
	out->kind = MZB1_TARGET_CUSTOM_OS;
	out->attempt = next.boot_attempts;
	out->reason_rc = MZB1_RC_OK;
	out->need_commit = true;
	out->next_block = next;
}

static inline int mzd_hex_nibble(char c)
{
	if (c >= '0' && c <= '9')
		return c - '0';
	if (c >= 'A' && c <= 'F')
		return c - 'A' + 10;
	if (c >= 'a' && c <= 'f')
		return c - 'a' + 10;
	return -1;
}

/*
 * Parse a BlueZ adapter directory name ("XX:XX:XX:XX:XX:XX", MSB-first) into a
 * Linux DT `local-bd-address` 6-byte LSB-first array (matching `bdaddr_t` and
 * `Documentation/devicetree/bindings/net/bluetooth/bluetooth-controller.yaml`).
 * Rejects malformed strings, all-00, and all-FF addresses.
 */
static inline bool mzd_parse_bt_mac_le(const char *s, u8 out_le[6])
{
	u8 msb[6];
	u8 all_zero = 0U;
	u8 all_ff = 0xFFU;
	int i;

	if (!s || !out_le)
		return false;

	for (i = 0; i < 6; i++) {
		int hi = mzd_hex_nibble(s[i * 3]);
		int lo;

		if (hi < 0)
			return false;
		lo = mzd_hex_nibble(s[i * 3 + 1]);
		if (lo < 0)
			return false;
		if (i < 5) {
			if (s[i * 3 + 2] != ':')
				return false;
		} else {
			if (s[17] != '\0')
				return false;
		}
		msb[i] = (u8)((hi << 4) | lo);
		all_zero |= msb[i];
		all_ff &= msb[i];
	}

	if (all_zero == 0U || all_ff == 0xFFU)
		return false;

	for (i = 0; i < 6; i++)
		out_le[i] = msb[5 - i];
	return true;
}

#endif /* __MZD_STAGE1_MZB1_H */
