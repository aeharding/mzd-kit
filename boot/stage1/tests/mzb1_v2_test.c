/* SPDX-License-Identifier: GPL-2.0+ */
/*
 * Pure C11 host test for boot/stage1/board/mazda/cmu_gen1/mzb1.h (MZB1 v2).
 *
 * Executed on every Stage 1 build by bsp/scripts/build-stage1-uboot.sh (Gate 2b/4)
 * to prove:
 *   1. Exact 512-byte C11 wire layout & golden IEEE 802.3 CRC-32 (0xDCDC286A)
 *      matching boot/crates/mzd-boot-layout/src/mzb1.rs.
 *   2. Fail-closed mzb1_validate() rejection of invalid fields, reserved0 != 0,
 *      trial_pending > 1, bad schema_ver, and bad CRC-32.
 *   3. Fail-closed mzb1_is_legacy_v1() detection of valid-CRC schema_ver == 1
 *      blocks vs corrupted/blank/v2 sectors.
 *   4. Full 12-case single-slot mzb1_plan_boot() state-machine truth table
 *      (including zero-write steady-state fast path and 3-strike Stage 2 recovery).
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "mzb1.h"

#define MZB1_GOLDEN_V2_CRC32	0xDCDC286AU

#define EXPECT(cond, msg)                                                      \
	do {                                                                   \
		if (!(cond)) {                                                 \
			fprintf(stderr, "FAIL [%s:%d]: %s\n", __FILE__,        \
				__LINE__, (msg));                              \
			exit(1);                                               \
		}                                                              \
	} while (0)

static struct mzb1_block make_settled_default(void)
{
	struct mzb1_block b;

	memset(&b, 0, sizeof(b));
	b.magic = MZB1_MAGIC_LE;
	b.schema_ver = MZB1_SCHEMA_VER;
	b.flags = 0U;
	b.seq = 1ULL;
	b.trial_pending = MZB1_TRIAL_SETTLED;
	b.reserved0 = 0U;
	b.default_os = MZB1_DEFAULT_CUSTOM;
	b.boot_attempts = 0U;
	b.max_attempts = MZB1_DEFAULT_MAX_ATT;
	b.next_action = MZB1_ACTION_NONE;
	b.stage2_part_num = MZB1_DEFAULT_STAGE2_PART;
	b.os_part_num = MZB1_DEFAULT_OS_PART;
	b.last_stage1_rc = MZB1_RC_OK;
	b.min_stage1_abi = MZB1_STAGE1_ABI_V2;
	mzb1_finalize_crc(&b);
	return b;
}

static void assert_commit_valid(struct mzb1_decision *d)
{
	struct mzb1_block next = d->next_block;

	EXPECT(d->need_commit, "expected need_commit == true");
	next.seq++;
	mzb1_finalize_crc(&next);
	EXPECT(mzb1_validate(&next), "committed next_block must pass mzb1_validate");
}

static void test_golden_crc_and_validation(void)
{
	struct mzb1_block b, bad;

	memset(&b, 0, sizeof(b));
	b.magic = MZB1_MAGIC_LE;
	b.schema_ver = MZB1_SCHEMA_VER;
	b.flags = MZB1_FLAG_VERBOSE_UART;
	b.seq = 0x0102030405060708ULL;
	b.trial_pending = MZB1_TRIAL_PENDING;
	b.reserved0 = 0U;
	b.default_os = MZB1_DEFAULT_STOCK;
	b.boot_attempts = 2U;
	b.max_attempts = 3U;
	b.next_action = MZB1_ACTION_BOOT_CUSTOM_ONCE;
	b.stage2_part_num = 3U;
	b.os_part_num = 4U;
	b.last_stage1_rc = MZB1_RC_OS_LOAD_ERR;
	b.min_stage1_abi = MZB1_STAGE1_ABI_V2;
	b.p3_start_lba = 0x00123400ULL;
	b.p3_sectors = 0x00080000ULL;
	b.p4_start_lba = 0x001A3400ULL;
	b.p4_sectors = 0x00300000ULL;
	mzb1_finalize_crc(&b);

	if (b.crc32 != MZB1_GOLDEN_V2_CRC32) {
		fprintf(stderr,
			"MZB1 v2 golden CRC mismatch: expected 0x%08x, got 0x%08x\n",
			MZB1_GOLDEN_V2_CRC32, b.crc32);
		exit(1);
	}
	EXPECT(mzb1_validate(&b), "golden v2 block must validate");
	EXPECT(!mzb1_is_legacy_v1(&b), "v2 block must not match legacy_v1");

	/* NULL and corrupted CRC */
	EXPECT(!mzb1_validate(NULL), "NULL must fail mzb1_validate");
	bad = b;
	bad.crc32 ^= 1U;
	EXPECT(!mzb1_validate(&bad), "1-bit CRC flip must fail mzb1_validate");

	/* Wrong magic */
	bad = b;
	bad.magic = 0x474C4331U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "wrong magic must fail mzb1_validate");

	/* Wrong schema_ver (0, 1, 3) */
	bad = b;
	bad.schema_ver = 0U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "schema_ver=0 must fail");
	bad.schema_ver = 1U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "schema_ver=1 must fail v2 validate");
	bad.schema_ver = 3U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "schema_ver=3 must fail");

	/* trial_pending > 1 rejected */
	bad = b;
	bad.trial_pending = 2U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "trial_pending=2 must fail");

	/* reserved0 != 0 rejected (prevents v1 pending_slot=0xFF aliasing) */
	bad = b;
	bad.reserved0 = 0xFFU;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "reserved0=0xFF must fail");
	bad.reserved0 = 1U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "reserved0=1 must fail");

	/* Out-of-range enums / partition bounds */
	bad = b;
	bad.default_os = 2U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "default_os=2 must fail");

	bad = b;
	bad.max_attempts = 0U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "max_attempts=0 must fail");

	bad = b;
	bad.max_attempts = 11U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "max_attempts=11 must fail");

	bad = b;
	bad.next_action = 5U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "next_action=5 must fail");

	bad = b;
	bad.stage2_part_num = 2U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "stage2_part_num=2 must fail");

	bad = b;
	bad.stage2_part_num = 5U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "stage2_part_num=5 must fail");

	bad = b;
	bad.os_part_num = 2U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "os_part_num=2 must fail");

	bad = b;
	bad.os_part_num = 5U;
	bad.crc32 = mzb1_crc32_ieee(&bad, MZB1_CRC_OFFSET);
	EXPECT(!mzb1_validate(&bad), "os_part_num=5 must fail");
}

static void test_legacy_v1_detection(void)
{
	struct mzb1_block v1, blank;

	/* Valid-CRC legacy v1 block (v1 active_slot=0, pending_slot=0xFF) */
	memset(&v1, 0, sizeof(v1));
	v1.magic = MZB1_MAGIC_LE;
	v1.schema_ver = MZB1_SCHEMA_VER_LEGACY_V1;
	v1.seq = 7ULL;
	v1.trial_pending = 0U;	/* v1 active_slot = A */
	v1.reserved0 = 0xFFU;	/* v1 pending_slot = NONE */
	v1.default_os = MZB1_DEFAULT_CUSTOM;
	v1.max_attempts = 3U;
	v1.stage2_part_num = 3U;
	v1.os_part_num = 4U;
	v1.min_stage1_abi = 1U;
	v1.crc32 = mzb1_crc32_ieee(&v1, MZB1_CRC_OFFSET);

	EXPECT(!mzb1_validate(&v1), "legacy v1 must be rejected by v2 mzb1_validate");
	EXPECT(mzb1_is_legacy_v1(&v1), "valid-CRC legacy v1 must be detected");

	/* Corrupted legacy v1 fails closed (treated as invalid, not legacy v1) */
	v1.crc32 ^= 0x80U;
	EXPECT(!mzb1_validate(&v1), "corrupt v1 must fail validate");
	EXPECT(!mzb1_is_legacy_v1(&v1), "corrupt v1 must fail legacy_v1");

	/* Blank 0x00 and erased 0xFF sectors fail both */
	memset(&blank, 0, sizeof(blank));
	EXPECT(!mzb1_validate(&blank), "zero sector must fail validate");
	EXPECT(!mzb1_is_legacy_v1(&blank), "zero sector must fail legacy_v1");
	memset(&blank, 0xFF, sizeof(blank));
	EXPECT(!mzb1_validate(&blank), "0xFF sector must fail validate");
	EXPECT(!mzb1_is_legacy_v1(&blank), "0xFF sector must fail legacy_v1");
	EXPECT(!mzb1_is_legacy_v1(NULL), "NULL must fail legacy_v1");
}

static void test_12_case_state_machine_truth_table(void)
{
	struct mzb1_block b;
	struct mzb1_decision d;

	/* Case 1: Settled steady-state Custom OS -> zero-write fast path (attempt=0, need_commit=false) */
	b = make_settled_default();
	EXPECT(mzb1_is_settled(&b), "case 1 block must be settled");
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_CUSTOM_OS, "case 1: target CUSTOM_OS");
	EXPECT(d.attempt == 0U, "case 1: attempt=0");
	EXPECT(d.reason_rc == MZB1_RC_OK, "case 1: rc=OK");
	EXPECT(!d.need_commit, "case 1: zero-write steady-state");

	/* Case 2: Hardware Back key overrides min_stage1_abi / BootStock / InstallComplete / strikes (0 writes) */
	b = make_settled_default();
	b.min_stage1_abi = 99U;
	b.next_action = MZB1_ACTION_BOOT_STOCK;
	b.trial_pending = MZB1_TRIAL_PENDING;
	b.boot_attempts = 3U;
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, true, &d);
	EXPECT(d.kind == MZB1_TARGET_STAGE2, "case 2: back_held -> STAGE2");
	EXPECT(d.attempt == 0U, "case 2: attempt=0");
	EXPECT(d.reason_rc == MZB1_RC_OK, "case 2: rc=OK");
	EXPECT(!d.need_commit, "case 2: zero boot1 writes on Back hold");

	/* Case 3: min_stage1_abi > stage1_abi -> Stage 2 with RC_ABI_TOO_OLD (even over BootMenu) */
	b = make_settled_default();
	b.min_stage1_abi = MZB1_STAGE1_ABI_V2 + 1U;
	b.next_action = MZB1_ACTION_BOOT_MENU;
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_STAGE2, "case 3: ABI too old -> STAGE2");
	EXPECT(d.reason_rc == MZB1_RC_ABI_TOO_OLD, "case 3: rc=ABI_TOO_OLD");
	EXPECT(d.next_block.last_stage1_rc == MZB1_RC_ABI_TOO_OLD, "case 3: persisted rc");
	assert_commit_valid(&d);

	/* Case 4: next_action == BootMenu -> clear action & enter Stage 2 */
	b = make_settled_default();
	b.next_action = MZB1_ACTION_BOOT_MENU;
	b.last_stage1_rc = MZB1_RC_OS_LOAD_ERR;
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_STAGE2, "case 4: BootMenu -> STAGE2");
	EXPECT(d.reason_rc == MZB1_RC_OK, "case 4: rc=OK");
	EXPECT(d.next_block.next_action == MZB1_ACTION_NONE, "case 4: action cleared");
	EXPECT(d.next_block.last_stage1_rc == MZB1_RC_OK, "case 4: rc cleared");
	assert_commit_valid(&d);

	/* Case 5: default_os == Stock steady-state -> Stock with zero boot1 writes */
	b = make_settled_default();
	b.default_os = MZB1_DEFAULT_STOCK;
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_STOCK, "case 5: default Stock -> STOCK");
	EXPECT(d.reason_rc == MZB1_RC_OK, "case 5: rc=OK");
	EXPECT(!d.need_commit, "case 5: zero boot1 writes");

	/* Case 6: next_action == BootStock one-shot from Custom -> Stock & clear action, preserve trial state */
	b = make_settled_default();
	b.default_os = MZB1_DEFAULT_CUSTOM;
	b.trial_pending = MZB1_TRIAL_PENDING;
	b.boot_attempts = 1U;
	b.next_action = MZB1_ACTION_BOOT_STOCK;
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_STOCK, "case 6: BootStock -> STOCK");
	EXPECT(d.reason_rc == MZB1_RC_OK, "case 6: rc=OK");
	EXPECT(d.next_block.next_action == MZB1_ACTION_NONE, "case 6: action cleared");
	EXPECT(d.next_block.trial_pending == MZB1_TRIAL_PENDING, "case 6: trial preserved");
	EXPECT(d.next_block.boot_attempts == 1U, "case 6: attempts preserved");
	assert_commit_valid(&d);

	/* Case 7: next_action == BootCustomOnce on settled default_os=Stock -> Custom OS once & clear action */
	b = make_settled_default();
	b.default_os = MZB1_DEFAULT_STOCK;
	b.next_action = MZB1_ACTION_BOOT_CUSTOM_ONCE;
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_CUSTOM_OS, "case 7: BootCustomOnce -> CUSTOM_OS");
	EXPECT(d.attempt == 0U, "case 7: settled attempt=0");
	EXPECT(d.reason_rc == MZB1_RC_OK, "case 7: rc=OK");
	EXPECT(d.next_block.next_action == MZB1_ACTION_NONE, "case 7: action cleared");
	assert_commit_valid(&d);

	/* Case 8: Settled Custom OS with stale last_stage1_rc -> single cleanup commit, then zero-write */
	b = make_settled_default();
	b.last_stage1_rc = MZB1_RC_OS_LOAD_ERR;
	EXPECT(!mzb1_is_settled(&b), "case 8: stale rc is not settled");
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_CUSTOM_OS, "case 8: target CUSTOM_OS");
	EXPECT(d.attempt == 0U, "case 8: attempt=0");
	EXPECT(d.next_block.last_stage1_rc == MZB1_RC_OK, "case 8: rc cleaned to OK");
	assert_commit_valid(&d);
	b = d.next_block;
	EXPECT(mzb1_is_settled(&b), "case 8: cleaned block is settled");
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_CUSTOM_OS && d.attempt == 0U && !d.need_commit,
	       "case 8: subsequent boot is zero-write steady-state");

	/* Case 9: InstallComplete arms trial_pending=1, resets boot_attempts=0 -> strike 1 (even on Stock default) */
	b = make_settled_default();
	b.default_os = MZB1_DEFAULT_STOCK;
	b.trial_pending = MZB1_TRIAL_SETTLED;
	b.boot_attempts = 3U;
	b.next_action = MZB1_ACTION_INSTALL_COMPLETE;
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_CUSTOM_OS, "case 9: InstallComplete -> CUSTOM_OS");
	EXPECT(d.attempt == 1U, "case 9: first trial attempt=1");
	EXPECT(d.reason_rc == MZB1_RC_OK, "case 9: rc=OK");
	EXPECT(d.next_block.next_action == MZB1_ACTION_NONE, "case 9: action cleared");
	EXPECT(d.next_block.trial_pending == MZB1_TRIAL_PENDING, "case 9: trial_pending armed");
	EXPECT(d.next_block.boot_attempts == 1U, "case 9: boot_attempts=1");
	assert_commit_valid(&d);

	/* Case 10: Active trial 3-strike progression (1 -> 2 -> 3) */
	b = make_settled_default();
	b.trial_pending = MZB1_TRIAL_PENDING;
	b.boot_attempts = 0U;
	b.max_attempts = 3U;
	for (u8 expected_att = 1U; expected_att <= 3U; expected_att++) {
		mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
		EXPECT(d.kind == MZB1_TARGET_CUSTOM_OS, "case 10: trial strike -> CUSTOM_OS");
		EXPECT(d.attempt == expected_att, "case 10: attempt increments 1..=3");
		EXPECT(d.reason_rc == MZB1_RC_OK, "case 10: rc=OK");
		EXPECT(d.next_block.trial_pending == MZB1_TRIAL_PENDING, "case 10: trial stays armed");
		EXPECT(d.next_block.boot_attempts == expected_att, "case 10: persisted boot_attempts");
		assert_commit_valid(&d);
		b = d.next_block;
	}

	/* Case 11: Strike exhaustion (boot_attempts >= max_attempts) -> Stage 2 Recovery */
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_STAGE2, "case 11: 3 strikes exhausted -> STAGE2");
	EXPECT(d.attempt == 0U, "case 11: attempt=0");
	EXPECT(d.reason_rc == MZB1_RC_STRIKE_EXHAUSTED, "case 11: rc=STRIKE_EXHAUSTED");
	EXPECT(d.next_block.last_stage1_rc == MZB1_RC_STRIKE_EXHAUSTED, "case 11: persisted rc");
	EXPECT(d.next_block.boot_attempts == 3U, "case 11: attempts stay at 3");
	assert_commit_valid(&d);

	/* Also verify inconsistent trial_pending=0 with boot_attempts>=max_attempts fails closed to Stage 2 */
	b.trial_pending = MZB1_TRIAL_SETTLED;
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_STAGE2 && d.reason_rc == MZB1_RC_STRIKE_EXHAUSTED,
	       "case 11b: non-zero exhausted boot_attempts still enters Stage 2");
	assert_commit_valid(&d);

	/* Case 12: Active trial + BootCustomOnce on default_os=Stock, followed by settle -> steady-state */
	b = make_settled_default();
	b.default_os = MZB1_DEFAULT_STOCK;
	b.trial_pending = MZB1_TRIAL_PENDING;
	b.boot_attempts = 1U;
	b.next_action = MZB1_ACTION_BOOT_CUSTOM_ONCE;
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_CUSTOM_OS, "case 12: active trial BootCustomOnce -> CUSTOM_OS");
	EXPECT(d.attempt == 2U, "case 12: attempt incremented to 2");
	EXPECT(d.next_block.next_action == MZB1_ACTION_NONE, "case 12: action cleared");
	EXPECT(d.next_block.boot_attempts == 2U, "case 12: persisted boot_attempts=2");
	assert_commit_valid(&d);

	/* Simulate mzd-boot mzb1 settle on Custom default -> restores zero-write steady-state */
	b = d.next_block;
	b.default_os = MZB1_DEFAULT_CUSTOM;
	b.trial_pending = MZB1_TRIAL_SETTLED;
	b.boot_attempts = 0U;
	b.last_stage1_rc = MZB1_RC_OK;
	EXPECT(mzb1_is_settled(&b), "case 12: post-settle must be settled");
	mzb1_plan_boot(&b, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_CUSTOM_OS && d.attempt == 0U && !d.need_commit,
	       "case 12: post-settle restores zero-write steady-state");

	/* Defensive NULL cur guard */
	mzb1_plan_boot(NULL, MZB1_STAGE1_ABI_V2, false, &d);
	EXPECT(d.kind == MZB1_TARGET_STAGE2 && !d.need_commit, "NULL cur fails safe to Stage 2");
}

static void test_bt_mac_le_parser(void)
{
	u8 le[6];
	static const u8 exp_upper[6] = { 0x37U, 0x89U, 0x8DU, 0xC1U, 0xD9U, 0x0EU };
	static const u8 exp_lower[6] = { 0x55U, 0x44U, 0x33U, 0x22U, 0x11U, 0x00U };

	memset(le, 0xAA, sizeof(le));
	EXPECT(mzd_parse_bt_mac_le("0E:D9:C1:8D:89:37", le), "valid uppercase MAC parses");
	EXPECT(memcmp(le, exp_upper, 6) == 0, "uppercase MAC converts to LSB-first DT byte order");

	EXPECT(mzd_parse_bt_mac_le("00:11:22:33:44:55", le), "valid DT example MAC parses");
	EXPECT(memcmp(le, exp_lower, 6) == 0, "DT binding example [55 44 33 22 11 00] matches");

	EXPECT(mzd_parse_bt_mac_le("aa:bb:cc:dd:ee:01", le), "lowercase hex MAC parses");
	EXPECT(le[0] == 0x01U && le[5] == 0xAAU, "lowercase MAC LSB-first order");

	EXPECT(!mzd_parse_bt_mac_le(NULL, le), "NULL string rejected");
	EXPECT(!mzd_parse_bt_mac_le("0E:D9:C1:8D:89:37", NULL), "NULL output rejected");
	EXPECT(!mzd_parse_bt_mac_le("00:00:00:00:00:00", le), "all-zero MAC rejected");
	EXPECT(!mzd_parse_bt_mac_le("FF:FF:FF:FF:FF:FF", le), "all-FF uppercase MAC rejected");
	EXPECT(!mzd_parse_bt_mac_le("ff:ff:ff:ff:ff:ff", le), "all-FF lowercase MAC rejected");
	EXPECT(!mzd_parse_bt_mac_le("0E:D9:C1:8D:89:3", le), "short MAC rejected");
	EXPECT(!mzd_parse_bt_mac_le("0E:D9:C1:8D:89:37:00", le), "long MAC rejected");
	EXPECT(!mzd_parse_bt_mac_le("0E-D9-C1-8D-89-37", le), "dash separator rejected");
	EXPECT(!mzd_parse_bt_mac_le("0G:D9:C1:8D:89:37", le), "non-hex char rejected");
	EXPECT(!mzd_parse_bt_mac_le("settings", le), "non-MAC filename rejected");

	/* Exact-length heap allocations catch any 1-byte OOB read past NUL under ASan. */
	{
		static const char *const short_inputs[] = {
			"", "0", "0E", "0E:", "0E:D9:", "0E:D9:C1:",
			"0E:D9:C1:8D:", "0E:D9:C1:8D:89:", "0E:D9:C1:8D:89:3",
		};
		size_t k;

		for (k = 0; k < sizeof(short_inputs) / sizeof(short_inputs[0]); k++) {
			size_t len = strlen(short_inputs[k]);
			char *heap_s = (char *)malloc(len + 1U);

			EXPECT(heap_s != NULL, "malloc for short MAC test");
			memcpy(heap_s, short_inputs[k], len + 1U);
			EXPECT(!mzd_parse_bt_mac_le(heap_s, le),
			       "short/truncated heap string rejected without OOB read");
			free(heap_s);
		}
	}
}

static void test_ibc_stock_tokens_and_back_window_policy(void)
{
	struct mzb1_block b;
	char buf[128];
	char small[24];
	size_t n;

	/* 1. VIP Back edge helper accepts BOTH 0x00B3 and 0x009B, rejects unrelated IDs */
	EXPECT(mzd_vip_is_back_edge(0x00B3U), "0x00B3 must match Back edge");
	EXPECT(mzd_vip_is_back_edge(0x009BU), "0x009B must match Back edge");
	EXPECT(!mzd_vip_is_back_edge(0x0030U), "0x0030 must not match Back edge");
	EXPECT(!mzd_vip_is_back_edge(0x00ABU), "0x00AB OK must not match Back edge");

	/* 2. SRC_SRSR warm-reset classification: cold POR (0x01, IBC 0x0EFD) = false;
	 *    WDOG1 (0x10 / 0x11), warm_boot (0x08), WDOG3 (0x40), or kexec (0xFFFFFFFF) = true */
	EXPECT(!mzd_src_srsr_is_warm_reset(0x00000001U, 0x00000EFDU),
	       "cold 12V POR + IBC mach_id must NOT be warm reset");
	EXPECT(!mzd_src_srsr_is_warm_reset(0x00000000U, 0x00000EFDU),
	       "zero SRSR + IBC mach_id must NOT be warm reset");
	EXPECT(mzd_src_srsr_is_warm_reset(0x00000010U, 0x00000EFDU),
	       "WDOG1 reset bit 4 must be warm reset");
	EXPECT(mzd_src_srsr_is_warm_reset(0x00000011U, 0x00000EFDU),
	       "sticky POR + WDOG1 must be warm reset");
	EXPECT(mzd_src_srsr_is_warm_reset(0x00000008U, 0x00000EFDU),
	       "warm_boot bit 3 must be warm reset");
	EXPECT(mzd_src_srsr_is_warm_reset(0x00000040U, 0x00000EFDU),
	       "WDOG3 bit 6 must be warm reset");
	EXPECT(mzd_src_srsr_is_warm_reset(0x00000001U, 0xFFFFFFFFU),
	       "kexec entry_r1=0xFFFFFFFF must be warm reset");

	/* 2b. Full Stage 1 warm-boot classifier (handles IBC 1.68.21 clearing SRC_SRSR=0):
	 *     cold 12V MMC04G FTL (~500 ms) -> false; warm MMC04G (~15–40 ms < 100 ms) -> true;
	 *     failed MMC init with SRSR=0 -> false (never misclassify failed cold init as warm). */
	EXPECT(!mzd_stage1_is_warm_boot(0x00000000U, 0x00000EFDU, 500000U, true),
	       "cold 12V POR (SRSR=0, mmc_init=500ms) must NOT be warm boot");
	EXPECT(!mzd_stage1_is_warm_boot(0x00000001U, 0x00000EFDU, 100000U, true),
	       "boundary mmc_init == 100ms with cold SRSR must NOT be warm boot");
	EXPECT(mzd_stage1_is_warm_boot(0x00000000U, 0x00000EFDU, 25000U, true),
	       "IBC-cleared SRSR=0 with warm mmc_init=25ms MUST be warm boot");
	EXPECT(mzd_stage1_is_warm_boot(0x00000000U, 0x00000EFDU, 99999U, true),
	       "just below 100ms threshold MUST be warm boot");
	EXPECT(!mzd_stage1_is_warm_boot(0x00000000U, 0x00000EFDU, 10508U, false),
	       "failed mmc_init (10.5ms) with SRSR=0 must NOT be warm boot");
	EXPECT(mzd_stage1_is_warm_boot(0x00000010U, 0x00000EFDU, 500000U, true),
	       "explicit WDOG1 SRSR bit wins even if mmc_init took 500ms");
	EXPECT(mzd_stage1_is_warm_boot(0x00000000U, 0xFFFFFFFFU, 500000U, false),
	       "kexec entry_r1=0xFFFFFFFF is always warm boot");

	/* 2c. Consumer-car anti-halt auto-reset policy:
	 *     - QEMU sabrelite loader smoke (!mmc_ok, !has_mzb1, r1=0) -> bench prompt (false)
	 *     - Blank-MZB1 RAM-bench (mmc_ok, !has_mzb1, any r1) -> bench prompt (false)
	 *     - Real IBC CMU (r1=0x0EFD) with failed eMMC (!mmc_ok) -> WDOG1 auto-reset (true)
	 *     - Any installed MZB1 (v2 or legacy v1) exhausting all targets -> WDOG1 auto-reset (true) */
	EXPECT(!mzd_stage1_should_auto_reset_on_halt(false, false, 0x00000000U),
	       "QEMU sabrelite (!mmc_ok, !mzb1, r1=0) stays on [MZD1_BENCH_DONE] for Gate 4");
	EXPECT(!mzd_stage1_should_auto_reset_on_halt(true, false, 0x00000EFDU),
	       "blank-MZB1 IBC RAM-bench stays on [MZD1_BENCH_DONE]");
	EXPECT(!mzd_stage1_should_auto_reset_on_halt(true, false, 0xFFFFFFFFU),
	       "blank-MZB1 kexec RAM-bench stays on [MZD1_BENCH_DONE]");
	EXPECT(!mzd_stage1_should_auto_reset_on_halt(false, false, 0xFFFFFFFFU),
	       "kexec bench with failed eMMC stays on [MZD1_BENCH_DONE]");
	EXPECT(mzd_stage1_should_auto_reset_on_halt(false, false, MZD_STOCK_MACH_TYPE_ID),
	       "real IBC CMU (r1=0x0EFD) with failed eMMC MUST auto-reset via WDOG1");
	EXPECT(mzd_stage1_should_auto_reset_on_halt(true, true, MZD_STOCK_MACH_TYPE_ID),
	       "installed MZB1 exhausting all targets MUST auto-reset via WDOG1");
	EXPECT(mzd_stage1_should_auto_reset_on_halt(true, true, 0xFFFFFFFFU),
	       "installed MZB1 under kexec exhausting all targets MUST auto-reset via WDOG1");

	/* 3. Back window policy: ZERO ms tax on cold Greenlight boot; opens on Stock default OR warm reset */
	b = make_settled_default();
	EXPECT(!mzd_stage1_should_open_back_window(&b, MZB1_STAGE1_ABI_V2, false, false),
	       "cold Greenlight boot MUST NOT open 900ms window (0ms cold-boot tax)");
	EXPECT(mzd_stage1_should_open_back_window(&b, MZB1_STAGE1_ABI_V2, true, false),
	       "warm reset on Custom default with NONE action MUST open Back window");
	EXPECT(!mzd_stage1_should_open_back_window(&b, MZB1_STAGE1_ABI_V2, true, true),
	       "already-seen Back edge MUST skip Back window");

	b.default_os = MZB1_DEFAULT_STOCK;
	EXPECT(mzd_stage1_should_open_back_window(&b, MZB1_STAGE1_ABI_V2, false, false),
	       "cold Stock default MUST open Back window");
	EXPECT(mzd_stage1_should_open_back_window(&b, MZB1_STAGE1_ABI_V2, true, false),
	       "warm Stock default MUST open Back window");

	/* Explicit one-shot intents skip 900ms delay (BootMenu / BootStock / BootCustomOnce / InstallComplete) */
	b.next_action = MZB1_ACTION_BOOT_MENU;
	EXPECT(!mzd_stage1_should_open_back_window(&b, MZB1_STAGE1_ABI_V2, true, false),
	       "BootMenu one-shot skips Back window");
	b.next_action = MZB1_ACTION_BOOT_STOCK;
	EXPECT(!mzd_stage1_should_open_back_window(&b, MZB1_STAGE1_ABI_V2, true, false),
	       "BootStock one-shot skips Back window");
	b.next_action = MZB1_ACTION_BOOT_CUSTOM_ONCE;
	EXPECT(!mzd_stage1_should_open_back_window(&b, MZB1_STAGE1_ABI_V2, true, false),
	       "BootCustomOnce one-shot skips Back window");
	b.next_action = MZB1_ACTION_INSTALL_COMPLETE;
	EXPECT(!mzd_stage1_should_open_back_window(&b, MZB1_STAGE1_ABI_V2, true, false),
	       "InstallComplete one-shot skips Back window");
	b.next_action = MZB1_ACTION_NONE;
	b.min_stage1_abi = MZB1_STAGE1_ABI_V2 + 1U;
	EXPECT(!mzd_stage1_should_open_back_window(&b, MZB1_STAGE1_ABI_V2, true, false),
	       "ABI-too-old skips Back window");
	/* 3-strike exhausted trial already routes to Stage 2 via mzb1_plan_boot -> skip Back window */
	b = make_settled_default();
	b.trial_pending = 1U;
	b.boot_attempts = 3U;
	b.max_attempts = 3U;
	EXPECT(!mzd_stage1_should_open_back_window(&b, MZB1_STAGE1_ABI_V2, true, false),
	       "3-strike exhausted trial already targeting Stage 2 skips Back window");
	EXPECT(!mzd_stage1_should_open_back_window(NULL, MZB1_STAGE1_ABI_V2, true, false),
	       "NULL block skips Back window");

	/* 4. IBC stock cmdline token preservation (appends dynamic tokens, skips dupes & non-IBC tokens) */
	snprintf(buf, sizeof(buf), "console=ttymxc1,115200 ibc=0.0.0 root=/dev/ram0");
	n = mzd_append_ibc_stock_tokens(
		buf, sizeof(buf),
		"quiet ibc=1.68.21 ibs=1.68.10 BOOTSEL=0x00 ibcinfo=NA_4A foo=bar ibs=dup");
	EXPECT(n == 3U, "appends ibs=, BOOTSEL=, ibcinfo= while deduping ibc= and duplicate ibs=");
	EXPECT(strcmp(buf,
		      "console=ttymxc1,115200 ibc=0.0.0 root=/dev/ram0 ibs=1.68.10 BOOTSEL=0x00 ibcinfo=NA_4A") == 0,
	       "exact preserved IBC stock cmdline");

	/* Rejects empty-value prefixes (e.g. "ibc=") and control chars, never overflows small buffers */
	snprintf(small, sizeof(small), "root=/dev/ram0");
	n = mzd_append_ibc_stock_tokens(small, sizeof(small), "ibc= ibs=1.2\x01 BOOTSEL=1 ibcinfo=TOOLONGVALUE");
	EXPECT(n == 0U, "empty-value/control/overflowing tokens are rejected cleanly");
	EXPECT(strcmp(small, "root=/dev/ram0") == 0, "small buffer untouched on overflow");

	/* Exact fit into empty dst without leading space */
	small[0] = '\0';
	n = mzd_append_ibc_stock_tokens(small, sizeof(small), "BOOTSEL=0x01 ibc=1.68");
	EXPECT(n == 2U, "two tokens fit exact small buffer");
	EXPECT(strcmp(small, "BOOTSEL=0x01 ibc=1.68") == 0, "no leading space on empty dst");

	/* First token fits, second overflowing token stops cleanly without partial copy */
	snprintf(small, sizeof(small), "root");
	n = mzd_append_ibc_stock_tokens(small, sizeof(small), "ibc=1.68 ibcinfo=TOOLONGVALUE");
	EXPECT(n == 1U, "only first fitting token appended");
	EXPECT(strcmp(small, "root ibc=1.68") == 0, "no truncated trailing token");

	EXPECT(mzd_append_ibc_stock_tokens(NULL, 16U, "ibc=1.68") == 0U, "NULL dst safe");
	EXPECT(mzd_append_ibc_stock_tokens(small, 0U, "ibc=1.68") == 0U, "zero dst_sz safe");
	EXPECT(mzd_append_ibc_stock_tokens(small, sizeof(small), NULL) == 0U, "NULL src safe");
}

int main(void)
{
	test_golden_crc_and_validation();
	test_legacy_v1_detection();
	test_12_case_state_machine_truth_table();
	test_bt_mac_le_parser();
	test_ibc_stock_tokens_and_back_window_policy();
	printf("MZB1_V2_C11_TESTS_OK: golden_crc=0x%08x cases=12 legacy_v1=PASS bt_mac_le=PASS stock_parity_back=PASS\n",
	       MZB1_GOLDEN_V2_CRC32);
	return 0;
}
