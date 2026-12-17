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

/* ============================================================================
 * Stage 1 Stock Handoff Parity & Edge-Aware Back-Key Policy (Pure C11)
 * ============================================================================ */

#define MZD_VIP_MSG_BACK_DEV		0x009BU
#define MZD_VIP_MSG_BACK_CMD		0x00B3U

/* i.MX6Q SRC_SRSR warm-reset cause bits: warm_boot(3), wdog_rst_b(4), wdog3_rst_b(6). */
#define MZD_SRC_SRSR_WARM_MASK		((1U << 3) | (1U << 4) | (1U << 6))
/* Mazda Gen-1 IBC 1.68.21 ARM mach_id passed in r1 on real hardware boots. */
#define MZD_STOCK_MACH_TYPE_ID		0x00000EFDU
/* Soldered Toshiba MMC04G cold-12V FTL wake is ~500 ms vs warm-reset ~15–40 ms. */
#define MZD_MMC_WARM_INIT_THRESHOLD_US	100000U

/*
 * Renesas VIP 0x00B3 / 0x009B Back-key frames are strictly edge-only: accept
 * BOTH press (rx[3] != 0) AND release (rx[3] == 0) edges so holding Back before
 * boot and releasing, OR tapping Back during Stage 1, both trigger Stage 2.
 */
static inline bool mzd_vip_is_back_edge(u16 msg_id)
{
	return msg_id == MZD_VIP_MSG_BACK_CMD || msg_id == MZD_VIP_MSG_BACK_DEV;
}

static inline bool mzd_src_srsr_is_warm_reset(u32 srsr, u32 entry_r1)
{
	return (srsr & MZD_SRC_SRSR_WARM_MASK) != 0U || entry_r1 == 0xFFFFFFFFU;
}

/*
 * Classify warm vs cold boot cleanly on Mazda Connect Gen-1: IBC 1.68.21 clears
 * SRC_SRSR to 0x00000000 before entering Stage 1 (proven on live silicon), so
 * combine SRC_SRSR / kexec mach_id with Toshiba MMC04G init duration
 * (`mmc_ok && mmc_init_us < 100 ms`: ~15–40 ms warm vs ~500 ms cold 12V FTL).
 */
static inline bool mzd_stage1_is_warm_boot(u32 srsr, u32 entry_r1,
					   u32 mmc_init_us, bool mmc_ok)
{
	if (mzd_src_srsr_is_warm_reset(srsr, entry_r1))
		return true;
	return mmc_ok && mmc_init_us < MZD_MMC_WARM_INIT_THRESHOLD_US;
}

/*
 * Open a bounded ~900 ms live VIP Back-key drain window ONLY when:
 *   - Back edge has not already been seen,
 *   - No explicit one-shot next_action is armed,
 *   - Dry-run `mzb1_plan_boot(..., false)` does NOT already route to Stage 2
 *     (single-sourcing ABI-too-old, BootMenu, and 3-strike Recovery!), AND
 *   - Either the planned target is Stock (where Stage 1 Back is the primary
 *     escape back to mzd-boot) OR this is a warm reset (e.g. Nav+Back+Mute /
 *     WDOG1 restart).
 *
 * Cold 12V Greenlight boot (default_os == Custom, next_action == NONE, cold POR)
 * returns false -> strictly 0.000 ms added cold-boot tax!
 */
static inline bool mzd_stage1_should_open_back_window(const struct mzb1_block *cur,
						      u32 stage1_abi,
						      bool is_warm_boot,
						      bool back_seen)
{
	struct mzb1_decision dec;

	if (!cur || back_seen)
		return false;
	if (cur->next_action != MZB1_ACTION_NONE)
		return false;
	mzb1_plan_boot(cur, stage1_abi, false, &dec);
	if (dec.kind == MZB1_TARGET_STAGE2)
		return false;
	return dec.kind == MZB1_TARGET_STOCK || is_warm_boot;
}

/*
 * Consumer-car anti-halt guard: keep interactive UART2 'r' bench loop strictly
 * for genuine blank-MZB1 RAM-bench mode (`mmc_ok && !has_mzb1`) and QEMU
 * loader smoke (`!mmc_ok && entry_r1 == 0`). On any real IBC-booted Mazda CMU
 * (`entry_r1 == 0x0EFD`) where eMMC init failed after retries, OR whenever an
 * installed MZB1 (v2 or legacy v1) exhausted all boot targets, flush UART2 and
 * trigger a clean WDOG1 hardware reset instead of halting dark forever.
 */
static inline bool mzd_stage1_should_auto_reset_on_halt(bool mmc_ok,
							bool has_mzb1,
							u32 entry_r1)
{
	if (has_mzb1)
		return true;
	if (!mmc_ok && entry_r1 == MZD_STOCK_MACH_TYPE_ID)
		return true;
	return false;
}

static inline bool mzd_is_ascii_space(char c)
{
	return c == ' ' || c == '\t' || c == '\r' || c == '\n';
}

static inline size_t mzd_ibc_token_prefix_len(const char *tok, size_t tok_len)
{
	static const char *const prefixes[] = {
		"ibc=",
		"ibs=",
		"BOOTSEL=",
		"ibcinfo=",
	};
	size_t i;

	for (i = 0; i < sizeof(prefixes) / sizeof(prefixes[0]); i++) {
		size_t plen = strlen(prefixes[i]);

		if (tok_len > plen && memcmp(tok, prefixes[i], plen) == 0)
			return plen;
	}
	return 0U;
}

static inline bool mzd_cmdline_has_prefix(const char *cmd, const char *prefix,
					  size_t prefix_len)
{
	const char *p = cmd;

	if (!cmd || !prefix || prefix_len == 0U)
		return false;

	while (*p) {
		const char *start;
		size_t len;

		while (*p && mzd_is_ascii_space(*p))
			p++;
		if (!*p)
			break;
		start = p;
		while (*p && !mzd_is_ascii_space(*p))
			p++;
		len = (size_t)(p - start);
		if (len >= prefix_len && memcmp(start, prefix, prefix_len) == 0)
			return true;
	}
	return false;
}

/*
 * Preserve dynamic IBC 1.68.21 ATAG_CMDLINE tokens (ibc=, ibs=, BOOTSEL=,
 * ibcinfo=) onto a plain Stock Mazda Connect cmdline buffer without duplicating
 * tokens already present or overflowing dst_sz.
 * Returns the number of tokens appended.
 */
static inline size_t mzd_append_ibc_stock_tokens(char *dst, size_t dst_sz,
						 const char *ibc_cmdline)
{
	const char *p = ibc_cmdline;
	size_t cur_len;
	size_t added = 0U;

	if (!dst || dst_sz == 0U || !ibc_cmdline)
		return 0U;

	cur_len = 0U;
	while (cur_len < dst_sz && dst[cur_len] != '\0')
		cur_len++;
	if (cur_len >= dst_sz) {
		dst[dst_sz - 1U] = '\0';
		return 0U;
	}

	while (*p) {
		const char *start;
		size_t tok_len, plen, i, sep, need;
		bool printable = true;

		while (*p && mzd_is_ascii_space(*p))
			p++;
		if (!*p)
			break;
		start = p;
		while (*p && !mzd_is_ascii_space(*p))
			p++;
		tok_len = (size_t)(p - start);

		plen = mzd_ibc_token_prefix_len(start, tok_len);
		if (plen == 0U)
			continue;

		for (i = 0; i < tok_len; i++) {
			u8 ch = (u8)start[i];

			if (ch < 0x21U || ch > 0x7EU) {
				printable = false;
				break;
			}
		}
		if (!printable)
			continue;

		if (mzd_cmdline_has_prefix(dst, start, plen))
			continue;

		sep = (cur_len > 0U) ? 1U : 0U;
		if (tok_len >= dst_sz || sep > (dst_sz - 1U - tok_len))
			break;
		need = cur_len + sep + tok_len;
		if (need >= dst_sz)
			break;

		if (sep)
			dst[cur_len++] = ' ';
		memcpy(dst + cur_len, start, tok_len);
		cur_len += tok_len;
		dst[cur_len] = '\0';
		added++;
	}

	return added;
}

#endif /* __MZD_STAGE1_MZB1_H */
