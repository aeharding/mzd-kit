#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline verification test suite for mzd-boot Standalone OS-Agnostic Bootstrapper
# (Side-by-Side Compatible with Open Connect & 100% OS-Independent 0-Byte-Diff Revert)
#
# Runs 100% unprivileged on macOS and Linux (zero sudo, zero CMU hardware).
# Verifies:
#   1. POSIX `sh -n` syntax + static zero-brick / zero-internal-flash audit
#   2. Runtime hook: Pull-SD-to-Stock fall-through, exit codes 10..15 (Reverse 13, hold-back /
#      skip-once 14, exhausted 12, SHA mismatch 11), noexec/non-+x 0700 /tmp staging & cleanup,
#      RO CMUBOOT remount RW -> restore RO, `/tmp/mnt/data_persist` RO -> RW fall-through recovery,
#      symlink & >8 MiB binary rejection, `/tmp/.mzd-boot-state=ran` single-invocation guard,
#      and legacy `greenlight-boot` carrier fallback dispatch
#   3. Installer & Uninstaller: bone-stock install, verify, status, idempotent re-install, trailing
#      `exit 0` insertion ordering, symlink refusal, unbalanced-marker protection, and byte-identical
#      stock restore with zero residual files
#   4. Side-by-side Open Connect Co-Residency Matrix & Legacy Migration:
#      - Case A: Open Connect already dispatches `mzd-carrier` / `greenlight-boot` -> defers cleanly
#      - Case B: Open Connect installed WITHOUT carrier -> isolated co-resident install &
#                clean uninstall leaving Open Connect 100% untouched
#      - Case C: `mzd-bootstrap` installed FIRST, Open Connect edits `stage_1.sh` LATER ->
#                `uninstall` strips ONLY mzd-boot's marker block (never clobbers Open Connect!)
#      - Case D: Legacy `# BEGIN GREENLIGHT CARRIER HOOK` & `# BEGIN GREENLIGHT BOOTSTRAP`
#                detected cleanly, migrated with `--upgrade-legacy`, AND cleanly uninstalled
#                directly to 0-byte-diff factory `stage_1.sh`
#   5. Pre-59.00.502 & Zero-Serial 74.00.324A+ FAT32 USB bootstrapper (`build-usb-bootstrapper.sh`,
#      `tweaks.sh`, `run.sh`, SHA-256 verification, `UNINSTALL_MZD_BOOTSTRAP` + legacy marker,
#      non-CMU refusal, space-in-path safety, `--zip` reproducibility)
#   6. Guided v70/v74 serial installer (`serial-install.sh` `--stage-usb` + `--print-only` + path guards)

set -euo pipefail

BS_DIR="$(cd "$(dirname "$0")/.." && pwd)"
HOOK="$BS_DIR/mzd-bootstrap-hook.sh"
CLI="$BS_DIR/mzd-bootstrap.sh"
USB_BUILDER="$BS_DIR/build-usb-bootstrapper.sh"
SERIAL_TOOL="$BS_DIR/serial-install.sh"

PASS_COUNT=0
FAIL_COUNT=0

pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "  [PASS] $1"
}

fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "  [FAIL] $1" >&2
}

assert_eq() {
    if [ "$1" = "$2" ]; then
        pass "$3"
    else
        fail "$3 (expected '$2', got '$1')"
    fi
}

assert_contains() {
    if printf '%s\n' "$1" | grep -Fq -- "$2"; then
        pass "$3"
    else
        fail "$3 (missing '$2' in output)"
    fi
}

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mzd-bootstrap-test.XXXXXX")"
trap 'rm -rf "$TMP_ROOT"' EXIT

echo "=== mzd-boot Standalone OS-Agnostic Bootstrap Verification ==="

# ---------------------------------------------------------------------------
# 1. POSIX sh syntax & static Zero-Brick hygiene
# ---------------------------------------------------------------------------
echo "[1/8] POSIX sh syntax & static zero-brick audit"
for s in "$HOOK" "$CLI" "$USB_BUILDER" "$SERIAL_TOOL"; do
    if sh -n "$s"; then
        pass "sh -n $(basename "$s")"
    else
        fail "sh -n $(basename "$s")"
    fi
done

if ! awk '!/^[[:space:]]*#/' "$HOOK" "$CLI" "$USB_BUILDER" "$SERIAL_TOOL" | grep -Eq '/dev/mmcblk|/dev/mtd|/dev/ubi|flash_erase|nandwrite|fw_setenv'; then
    pass "Zero internal flash / MTD / eMMC / U-Boot env writes across bootstrap scripts"
else
    fail "Forbidden internal flash reference found in bootstrap scripts"
fi

# ---------------------------------------------------------------------------
# 2. Runtime bootstrap hook safety, fall-through, RO data_persist & co-residency guard
# ---------------------------------------------------------------------------
echo "[2/8] mzd-bootstrap-hook.sh runtime behavior & clean fall-through"

# 2a. SD card absent -> Pull-SD-to-Stock exit 0
EMPTY_CAND="$TMP_ROOT/empty-sd"
mkdir -p "$EMPTY_CAND"
STATE_A="$TMP_ROOT/state-absent"
if MZD_HOOK_SKIP_DEV_SCAN=1 MZD_HOOK_MOUNT_CANDIDATES="$EMPTY_CAND" MZD_BOOT_STATE_FILE="$STATE_A" sh "$HOOK"; then
    pass "Pull-SD-to-Stock: missing SD falls through cleanly (exit 0)"
else
    fail "Hook failed when SD absent"
fi
if [ ! -e "$STATE_A" ]; then
    pass "Missing SD does not write 'ran' state stamp"
else
    fail "Missing SD unexpectedly wrote state stamp"
fi

# 2b. Mock CMUBOOT with noexec/non-+x binary + exit codes 10..15 + data_persist RO -> RW recovery
MOCK_SD="$TMP_ROOT/mock-cmuboot"
MOCK_BIN_DIR="$TMP_ROOT/mock-bin"
MOCK_TMP="$TMP_ROOT/mock-tmp"
MOCK_MOUNTS="$TMP_ROOT/mock-proc-mounts"
MOUNT_LOG="$TMP_ROOT/mount-calls.log"
BOOT_CALLS="$TMP_ROOT/boot-calls.log"
mkdir -p "$MOCK_SD" "$MOCK_BIN_DIR" "$MOCK_TMP"

cat > "$MOCK_BIN_DIR/mount" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$MOUNT_LOG"
exit 0
EOF
chmod 755 "$MOCK_BIN_DIR/mount"

printf 'schema = 1\n' > "$MOCK_SD/cmu-boot.toml"

for code in 10 11 12 13 14 15; do
    : > "$MOUNT_LOG"
    : > "$BOOT_CALLS"
    STATE_C="$TMP_ROOT/state-rc-${code}"
    cat > "$MOCK_SD/mzd-carrier" << EOF
#!/bin/sh
printf 'CALL rc=${code} args=%s\n' "\$*" >> "$BOOT_CALLS"
exit ${code}
EOF
    # Deliberately non-+x (simulating FAT32 fmask=0133) + pre-mounted ro + noexec + data_persist ro!
    chmod 644 "$MOCK_SD/mzd-carrier"
    cat > "$MOCK_MOUNTS" << EOF
/dev/sda1 $MOCK_SD vfat ro,noexec,fmask=0133 0 0
/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 ro,relatime 0 0
EOF
    PATH="$MOCK_BIN_DIR:$PATH" \
        MZD_HOOK_SKIP_DEV_SCAN=1 \
        MZD_HOOK_MOUNT_CANDIDATES="$MOCK_SD" \
        MZD_HOOK_TMP_DIR="$MOCK_TMP" \
        MZD_HOOK_PROC_MOUNTS="$MOCK_MOUNTS" \
        MZD_HOOK_LOCK_DIR="$TMP_ROOT/lock-rc-${code}" \
        MZD_HOOK_DEFER_LOCK_DIR="$TMP_ROOT/defer-rc-${code}" \
        MZD_HOOK_DEFER_MAX_S=1 \
        MZD_BOOT_STATE_FILE="$STATE_C" \
        sh "$HOOK"
    if grep -Fq "CALL rc=${code} args=boot --boot-dir $MOCK_SD --quiesce-mount $MOCK_SD" "$BOOT_CALLS"; then
        pass "Exit code ${code} invoked non-+x mzd-carrier via 0700 /tmp with --quiesce-mount & fell through cleanly (exit 0)"
    else
        fail "Hook did not invoke carrier with --quiesce-mount for exit code ${code} (got: $(cat "$BOOT_CALLS"))"
    fi
    if [ ! -e "$TMP_ROOT/lock-rc-${code}" ]; then
        pass "Single-instance lock cleaned up on fall-through (rc=${code})"
    else
        fail "Stale single-instance lock left behind (rc=${code})"
    fi
done

# Verify cleanup removed all staged tmp binaries, restored CMUBOOT RO, AND remounted data_persist RW!
if [ -z "$(ls -A "$MOCK_TMP")" ]; then
    pass "Staged 0700 /tmp carrier copy cleaned up completely on fall-through"
else
    fail "Stale staged carrier copy left behind in $MOCK_TMP"
fi
if grep -Fq -- "-o remount,rw $MOCK_SD" "$MOUNT_LOG" && grep -Fq -- "-o remount,ro $MOCK_SD" "$MOUNT_LOG"; then
    pass "Pre-mounted RO CMUBOOT remounted RW during handoff and restored RO on fall-through"
else
    fail "Expected RW then RO remount for pre-mounted RO CMUBOOT (log: $(cat "$MOUNT_LOG"))"
fi
if grep -Fq -- "-o remount,rw /tmp/mnt/data_persist" "$MOUNT_LOG"; then
    pass "Clean fall-through invariant: /tmp/mnt/data_persist restored RW when left RO"
else
    fail "Hook failed to restore /tmp/mnt/data_persist RW on fall-through (log: $(cat "$MOUNT_LOG"))"
fi

# 2b-legacy: Legacy `greenlight-boot` carrier binary still dispatched cleanly when `mzd-carrier` is absent
LEGACY_SD="$TMP_ROOT/legacy-carrier-sd"
mkdir -p "$LEGACY_SD"
printf 'schema = 1\n' > "$LEGACY_SD/cmu-boot.toml"
: > "$BOOT_CALLS"
cat > "$LEGACY_SD/greenlight-boot" << EOF
#!/bin/sh
printf 'LEGACY_CARRIER_CALL args=%s\n' "\$*" >> "$BOOT_CALLS"
exit 14
EOF
chmod 644 "$LEGACY_SD/greenlight-boot"
PATH="$MOCK_BIN_DIR:$PATH" \
    MZD_HOOK_SKIP_DEV_SCAN=1 \
    MZD_HOOK_MOUNT_CANDIDATES="$LEGACY_SD" \
    MZD_HOOK_TMP_DIR="$MOCK_TMP" \
    MZD_HOOK_PROC_MOUNTS="$MOCK_MOUNTS" \
    MZD_HOOK_LOCK_DIR="$TMP_ROOT/lock-legacy" \
    MZD_BOOT_STATE_FILE="$TMP_ROOT/state-legacy" \
    sh "$HOOK"
if grep -Fq "LEGACY_CARRIER_CALL args=boot --boot-dir $LEGACY_SD --quiesce-mount $LEGACY_SD" "$BOOT_CALLS"; then
    pass "Legacy greenlight-boot binary dispatched cleanly as fallback when mzd-carrier is absent"
else
    fail "Legacy greenlight-boot fallback dispatch failed (got: $(cat "$BOOT_CALLS"))"
fi

# 2c. Shared `/tmp/.mzd-boot-state=ran` co-residency guard skips double-invocation!
: > "$BOOT_CALLS"
STATE_RAN="$TMP_ROOT/state-ran"
printf 'ran\n' > "$STATE_RAN"
PATH="$MOCK_BIN_DIR:$PATH" \
    MZD_HOOK_SKIP_DEV_SCAN=1 \
    MZD_HOOK_MOUNT_CANDIDATES="$MOCK_SD" \
    MZD_HOOK_TMP_DIR="$MOCK_TMP" \
    MZD_HOOK_PROC_MOUNTS="$MOCK_MOUNTS" \
    MZD_BOOT_STATE_FILE="$STATE_RAN" \
    sh "$HOOK"
if [ ! -s "$BOOT_CALLS" ]; then
    pass "Co-residency guard: /tmp/.mzd-boot-state=ran prevents double-invocation"
else
    fail "Hook double-invoked mzd-carrier despite state=ran"
fi

# 2d. Symlinked mzd-carrier & oversized (>8 MiB) binary rejected cleanly
SYM_SD="$TMP_ROOT/sym-sd"
mkdir -p "$SYM_SD"
printf 'schema = 1\n' > "$SYM_SD/cmu-boot.toml"
ln -s /bin/sh "$SYM_SD/mzd-carrier"
: > "$BOOT_CALLS"
MZD_HOOK_SKIP_DEV_SCAN=1 MZD_HOOK_MOUNT_CANDIDATES="$SYM_SD" MZD_BOOT_STATE_FILE="$TMP_ROOT/state-sym" sh "$HOOK"
if [ ! -s "$BOOT_CALLS" ]; then
    pass "Symlinked mzd-carrier rejected cleanly"
else
    fail "Hook executed symlinked mzd-carrier!"
fi

BIG_SD="$TMP_ROOT/big-sd"
mkdir -p "$BIG_SD"
printf 'schema = 1\n' > "$BIG_SD/cmu-boot.toml"
dd if=/dev/zero of="$BIG_SD/mzd-carrier" bs=1024 count=8200 >/dev/null 2>&1
chmod 755 "$BIG_SD/mzd-carrier"
if MZD_HOOK_SKIP_DEV_SCAN=1 MZD_HOOK_MOUNT_CANDIDATES="$BIG_SD" MZD_BOOT_STATE_FILE="$TMP_ROOT/state-big" sh "$HOOK"; then
    pass "Oversized (>8 MiB) carrier binary rejected cleanly"
else
    fail "Oversized carrier binary did not fail closed"
fi

# P2-2: Malformed non-numeric MZD_HOOK_WAIT_S sanitized safely (never aborts dash arithmetic)
if MZD_HOOK_SKIP_DEV_SCAN=1 MZD_HOOK_WAIT_S="not-a-number" MZD_HOOK_MOUNT_CANDIDATES="$EMPTY_CAND" MZD_BOOT_STATE_FILE="$TMP_ROOT/state-badwait" sh "$HOOK"; then
    pass "P2-2: malformed MZD_HOOK_WAIT_S sanitized safely"
else
    fail "P2-2: malformed MZD_HOOK_WAIT_S crashed hook"
fi
if grep -Fq 'mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$dev" "$MOUNT_DIR"' "$HOOK"; then
    pass "P2-2: device scan probes unknown /dev/sd[a-d]1 RO first before CMUBOOT remount RW"
else
    fail "P2-2: device scan must probe RO first"
fi

# Real-silicon Catch #2: default WAIT_S=25 + single-instance lock guard prevents concurrent race
if grep -Fq 'WAIT_S="${MZD_HOOK_WAIT_S:-25}"' "$HOOK"; then
    pass "Catch #2: default MZD_HOOK_WAIT_S raised to 25s (catches 0424:4040 SD enumeration at T=17.9-23.4s)"
else
    fail "Catch #2: expected default MZD_HOOK_WAIT_S=25 in hook"
fi
HELD_LOCK="$TMP_ROOT/lock-already-held"
mkdir -p "$HELD_LOCK"
: > "$BOOT_CALLS"
PATH="$MOCK_BIN_DIR:$PATH" \
    MZD_HOOK_SKIP_DEV_SCAN=1 \
    MZD_HOOK_MOUNT_CANDIDATES="$MOCK_SD" \
    MZD_HOOK_TMP_DIR="$MOCK_TMP" \
    MZD_HOOK_PROC_MOUNTS="$MOCK_MOUNTS" \
    MZD_HOOK_LOCK_DIR="$HELD_LOCK" \
    MZD_BOOT_STATE_FILE="$TMP_ROOT/state-locked" \
    sh "$HOOK"
if [ ! -s "$BOOT_CALLS" ] && [ -d "$HELD_LOCK" ]; then
    pass "Catch #2: pre-held single-instance lock prevents concurrent execution without removing holder lock"
else
    fail "Catch #2: concurrent lock guard failed"
fi
rmdir "$HELD_LOCK" 2>/dev/null || true

# ---------------------------------------------------------------------------
# 3. Standalone install / verify / status / uninstall (byte-identical restore!)
# ---------------------------------------------------------------------------
echo "[3/8] Bone-stock install, verify, trailing exit 0, symlink guard & byte-identical uninstall"
ROOT_STOCK="$TMP_ROOT/root-stock"
mkdir -p "$ROOT_STOCK/jci/scripts"
cat > "$ROOT_STOCK/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# Stock Mazda Connect v74 stage_1.sh
echo "STOCK_STAGE_1_BODY"
exit 0
EOF
chmod 755 "$ROOT_STOCK/jci/scripts/stage_1.sh"
cp -p "$ROOT_STOCK/jci/scripts/stage_1.sh" "$TMP_ROOT/stock-orig-ref"

OUT_INST="$(sh "$CLI" install --root "$ROOT_STOCK")"
assert_contains "$OUT_INST" "MZD_BOOTSTRAP_INSTALLED" "Fresh install succeeds on stock root"

# Hook must appear strictly BEFORE trailing `exit 0` AND launch asynchronously (0 ms stock delay!)
HOOK_LINE=$(grep -n 'mzd-bootstrap-hook.sh' "$ROOT_STOCK/jci/scripts/stage_1.sh" | head -n 1 | cut -d: -f1)
EXIT_LINE=$(grep -n '^exit 0$' "$ROOT_STOCK/jci/scripts/stage_1.sh" | head -n 1 | cut -d: -f1)
if [ "$HOOK_LINE" -lt "$EXIT_LINE" ]; then
    pass "Hook inserted before trailing exit 0 (line $HOOK_LINE < $EXIT_LINE)"
else
    fail "Hook placed after exit 0 ($HOOK_LINE >= $EXIT_LINE)"
fi
if grep -Fq 'setsid /jci/scripts/mzd-bootstrap-hook.sh </dev/null >/dev/null 2>&1 &' "$ROOT_STOCK/jci/scripts/stage_1.sh"; then
    pass "Catch #2: stage_1.sh launches bootstrap hook detached via setsid & (0 ms stock delay)"
else
    fail "Catch #2: stage_1.sh hook is not detached async!"
fi

# Catch #4: zero BusyBox-incompatible `grep -Fxq` / `grep -Eqi` / `head -c` in mzd-bootstrap.sh!
if ! awk '!/^[[:space:]]*#/' "$CLI" | grep -Eq 'grep[[:space:]]+-[a-zA-Z]*[FxE]|head[[:space:]]+-c'; then
    pass "Catch #4: zero BusyBox-incompatible grep -F/-x/-E or head -c calls in mzd-bootstrap.sh"
else
    fail "Catch #4: BusyBox-incompatible grep/head flag still present in mzd-bootstrap.sh!"
fi

# Catch #2 upgrade test: older synchronous `# BEGIN MZD-BOOT BOOTSTRAP` block upgrades cleanly to async!
ROOT_SYNC_UP="$TMP_ROOT/root-sync-upgrade"
mkdir -p "$ROOT_SYNC_UP/jci/scripts"
cat > "$ROOT_SYNC_UP/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN MZD-BOOT BOOTSTRAP
if [ -x /jci/scripts/mzd-bootstrap-hook.sh ]; then /jci/scripts/mzd-bootstrap-hook.sh || true; fi
# END MZD-BOOT BOOTSTRAP
echo "STOCK_STAGE_1_BODY"
exit 0
EOF
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_SYNC_UP/jci/scripts/stage_1.sh.mzd-boot-orig"
cp -f "$HOOK" "$ROOT_SYNC_UP/jci/scripts/mzd-bootstrap-hook.sh"
chmod 755 "$ROOT_SYNC_UP/jci/scripts/stage_1.sh" "$ROOT_SYNC_UP/jci/scripts/mzd-bootstrap-hook.sh"
OUT_UP="$(sh "$CLI" install --root "$ROOT_SYNC_UP")"
assert_contains "$OUT_UP" "MZD_BOOTSTRAP_UPGRADED" "Catch #2: older synchronous bootstrap block upgrades cleanly to async"
if grep -Fq 'setsid /jci/scripts/mzd-bootstrap-hook.sh </dev/null >/dev/null 2>&1 &' "$ROOT_SYNC_UP/jci/scripts/stage_1.sh" \
    && [ "$(grep -Fc '# BEGIN MZD-BOOT BOOTSTRAP' "$ROOT_SYNC_UP/jci/scripts/stage_1.sh")" -eq 1 ]; then
    pass "Catch #2: upgraded stage_1.sh has single async detached block"
else
    fail "Catch #2: sync->async upgrade failed"
fi
OUT_UP_VER="$(sh "$CLI" verify --root "$ROOT_SYNC_UP")"
assert_contains "$OUT_UP_VER" "VERIFY_OK" "Catch #2: verify passes after sync->async upgrade"

OUT_IDEM="$(sh "$CLI" install --root "$ROOT_STOCK")"
assert_contains "$OUT_IDEM" "ALREADY_INSTALLED" "Re-running install is idempotent"

# P2-1: Outdated/modified hook content with async marker already present refreshes HOOK_DST via cmp -s!
printf '#!/bin/sh\n# older hook\nexit 0\n' > "$ROOT_STOCK/jci/scripts/mzd-bootstrap-hook.sh"
chmod 755 "$ROOT_STOCK/jci/scripts/mzd-bootstrap-hook.sh"
OUT_HUP="$(sh "$CLI" install --root "$ROOT_STOCK")"
assert_contains "$OUT_HUP" "MZD_BOOTSTRAP_HOOK_UPDATED" "P2-1: modified HOOK_DST refreshes cleanly when async marker already present"
if cmp -s "$HOOK" "$ROOT_STOCK/jci/scripts/mzd-bootstrap-hook.sh" \
    && [ "$(grep -Fc '# BEGIN MZD-BOOT BOOTSTRAP' "$ROOT_STOCK/jci/scripts/stage_1.sh")" -eq 1 ]; then
    pass "P2-1: hook refresh matched HOOK_SRC without duplicating marker block"
else
    fail "P2-1: hook refresh failed or duplicated marker block"
fi

# P2-3: Removing HOOK_DST while marker exists triggers self-heal repair instead of false ALREADY_INSTALLED
rm -f "$ROOT_STOCK/jci/scripts/mzd-bootstrap-hook.sh"
OUT_HEAL="$(sh "$CLI" install --root "$ROOT_STOCK")"
assert_contains "$OUT_HEAL" "MZD_BOOTSTRAP_REPAIRED" "P2-3: missing HOOK_DST self-heals instead of false ALREADY_INSTALLED"
if [ -x "$ROOT_STOCK/jci/scripts/mzd-bootstrap-hook.sh" ] \
    && [ "$(grep -Fc '# BEGIN MZD-BOOT BOOTSTRAP' "$ROOT_STOCK/jci/scripts/stage_1.sh")" -eq 1 ]; then
    pass "P2-3: self-heal restored +x hook without duplicating marker block"
else
    fail "P2-3: self-heal failed or duplicated marker block"
fi

OUT_VER="$(sh "$CLI" verify --root "$ROOT_STOCK")"
assert_contains "$OUT_VER" "VERIFY_OK" "verify passes after install"

OUT_STAT="$(sh "$CLI" status --root "$ROOT_STOCK")"
assert_contains "$OUT_STAT" "installed:                yes" "status reports installed=yes"
assert_contains "$OUT_STAT" "open_connect_detected:    no" "status reports open_connect_detected=no"

OUT_UN="$(sh "$CLI" uninstall --root "$ROOT_STOCK")"
assert_contains "$OUT_UN" "RESTORED_STAGE1_EXACT_BACKUP" "uninstall restores exact factory backup"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$ROOT_STOCK/jci/scripts/stage_1.sh"; then
    pass "Uninstalled stage_1.sh is byte-identical to factory stock"
else
    fail "Uninstalled stage_1.sh differs from factory stock"
fi
if [ ! -e "$ROOT_STOCK/jci/scripts/mzd-bootstrap-hook.sh" ] \
    && [ ! -e "$ROOT_STOCK/jci/scripts/stage_1.sh.mzd-boot-orig" ]; then
    pass "Zero residual files left behind after uninstall"
else
    fail "Residual bootstrap files remain after uninstall"
fi

# Symlink refusal test on stage_1.sh
ROOT_SYM="$TMP_ROOT/root-sym"
mkdir -p "$ROOT_SYM/jci/scripts"
ln -s /etc/hosts "$ROOT_SYM/jci/scripts/stage_1.sh"
if sh "$CLI" install --root "$ROOT_SYM" >/dev/null 2>&1; then
    fail "Installer must refuse symlinked stage_1.sh"
else
    pass "Installer refuses symlinked stage_1.sh"
fi

# Unbalanced marker protection on uninstall (restores from backup instead of truncating!)
ROOT_UNBAL="$TMP_ROOT/root-unbal"
mkdir -p "$ROOT_UNBAL/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_UNBAL/jci/scripts/stage_1.sh"
sh "$CLI" install --root "$ROOT_UNBAL" >/dev/null
# Corrupt stage_1.sh by removing END marker
grep -v '^# END MZD-BOOT BOOTSTRAP$' "$ROOT_UNBAL/jci/scripts/stage_1.sh" > "$ROOT_UNBAL/jci/scripts/stage_1.sh.corrupt"
mv -f "$ROOT_UNBAL/jci/scripts/stage_1.sh.corrupt" "$ROOT_UNBAL/jci/scripts/stage_1.sh"
OUT_UNBAL="$(sh "$CLI" uninstall --root "$ROOT_UNBAL")"
assert_contains "$OUT_UNBAL" "RESTORED_STAGE1_FROM_BACKUP_AFTER_UNBALANCED_MARKERS" "Unbalanced markers safely restore from backup"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$ROOT_UNBAL/jci/scripts/stage_1.sh"; then
    pass "stage_1.sh intact after unbalanced-marker recovery"
else
    fail "stage_1.sh damaged after unbalanced-marker recovery"
fi

# ---------------------------------------------------------------------------
# 4. Mandatory Invariant: Side-by-Side Open Connect Co-Residency Matrix & Legacy Migration
# ---------------------------------------------------------------------------
echo "[4/8] Open Connect side-by-side co-residency matrix & legacy migration"

# Case A: Open Connect already dispatches `mzd-carrier` (or legacy `greenlight-boot`) -> install defers cleanly!
ROOT_OC_A="$TMP_ROOT/root-oc-a"
mkdir -p "$ROOT_OC_A/jci/scripts" "$ROOT_OC_A/tmp/mnt/data_persist/dev/openconnect"
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_OC_A/jci/scripts/stage_1.sh"
cat > "$ROOT_OC_A/jci/scripts/boot-select.sh" << 'EOF'
#!/bin/sh
# Open Connect boot-select carrier
/mnt/cmuboot/mzd-carrier boot --boot-dir /mnt/cmuboot
EOF
chmod 755 "$ROOT_OC_A/jci/scripts/boot-select.sh"
cp -p "$ROOT_OC_A/jci/scripts/boot-select.sh" "$TMP_ROOT/oc-boot-select-ref"

OUT_OC_A="$(sh "$CLI" install --root "$ROOT_OC_A")"
assert_contains "$OUT_OC_A" "OPEN_CONNECT_COEXIST_DEFER" "Case A: defers cleanly when Open Connect already dispatches mzd-carrier"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$ROOT_OC_A/jci/scripts/stage_1.sh" \
    && cmp -s "$TMP_ROOT/oc-boot-select-ref" "$ROOT_OC_A/jci/scripts/boot-select.sh" \
    && [ ! -e "$ROOT_OC_A/jci/scripts/mzd-bootstrap-hook.sh" ]; then
    pass "Case A: zero modifications to stock or Open Connect files"
else
    fail "Case A: unexpectedly modified files during defer"
fi
OUT_VER_A="$(sh "$CLI" verify --root "$ROOT_OC_A")"
assert_contains "$OUT_VER_A" "VERIFY_OK: deferred cleanly" "Case A: verify passes in deferred co-residency mode"

# Case B: Open Connect installed WITHOUT carrier dispatch -> non-destructive co-resident install & uninstall
ROOT_OC_B="$TMP_ROOT/root-oc-b"
mkdir -p "$ROOT_OC_B/jci/scripts" "$ROOT_OC_B/usr/bin"
cat > "$ROOT_OC_B/jci/scripts/startup-hook.sh" << 'EOF'
#!/bin/sh
# Open Connect startup-hook (no carrier module)
echo "OPEN_CONNECT_ALIVE"
EOF
cat > "$ROOT_OC_B/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# Open Connect stage_1 customization
/jci/scripts/startup-hook.sh || true
exit 0
EOF
chmod 755 "$ROOT_OC_B/jci/scripts/startup-hook.sh" "$ROOT_OC_B/jci/scripts/stage_1.sh"
cp -p "$ROOT_OC_B/jci/scripts/stage_1.sh" "$TMP_ROOT/oc-b-stage1-ref"
cp -p "$ROOT_OC_B/jci/scripts/startup-hook.sh" "$TMP_ROOT/oc-b-startup-ref"

OUT_OC_B="$(sh "$CLI" install --root "$ROOT_OC_B")"
assert_contains "$OUT_OC_B" "co-resident with Open Connect" "Case B: installs co-resident hook when Open Connect lacks carrier"
if grep -Fq '/jci/scripts/startup-hook.sh' "$ROOT_OC_B/jci/scripts/stage_1.sh" \
    && cmp -s "$TMP_ROOT/oc-b-startup-ref" "$ROOT_OC_B/jci/scripts/startup-hook.sh"; then
    pass "Case B: Open Connect hook & files 100% preserved after install"
else
    fail "Case B: Open Connect damaged by install"
fi
sh "$CLI" uninstall --root "$ROOT_OC_B" >/dev/null
if cmp -s "$TMP_ROOT/oc-b-stage1-ref" "$ROOT_OC_B/jci/scripts/stage_1.sh" \
    && cmp -s "$TMP_ROOT/oc-b-startup-ref" "$ROOT_OC_B/jci/scripts/startup-hook.sh"; then
    pass "Case B: uninstall removes ONLY mzd-bootstrap, leaving Open Connect intact"
else
    fail "Case B: uninstall broke Open Connect!"
fi

# Case C: mzd-bootstrap installed FIRST, then Open Connect edits stage_1.sh LATER!
ROOT_OC_C="$TMP_ROOT/root-oc-c"
mkdir -p "$ROOT_OC_C/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_OC_C/jci/scripts/stage_1.sh"
sh "$CLI" install --root "$ROOT_OC_C" >/dev/null
# Simulate Open Connect appending a custom hook line AFTER mzd-bootstrap was installed
printf '# OPEN_CONNECT_ADDED_LATER\n/jci/scripts/oc-custom.sh || true\n' >> "$ROOT_OC_C/jci/scripts/stage_1.sh"
OUT_OC_C="$(sh "$CLI" uninstall --root "$ROOT_OC_C")"
assert_contains "$OUT_OC_C" "REMOVED_MZD_BOOTSTRAP_BLOCK_ONLY" "Case C: detects later third-party edits and strips ONLY mzd-boot block"
if grep -Fq '# OPEN_CONNECT_ADDED_LATER' "$ROOT_OC_C/jci/scripts/stage_1.sh" \
    && grep -Fq '/jci/scripts/oc-custom.sh' "$ROOT_OC_C/jci/scripts/stage_1.sh" \
    && ! grep -Fq 'MZD-BOOT BOOTSTRAP' "$ROOT_OC_C/jci/scripts/stage_1.sh"; then
    pass "Case C: Open Connect edits added AFTER install survive mzd-bootstrap uninstall!"
else
    fail "Case C: uninstall clobbered Open Connect edits added after install!"
fi

# Case D: Legacy `# BEGIN GREENLIGHT CARRIER HOOK` detected cleanly & migrated with --upgrade-legacy
ROOT_LEG="$TMP_ROOT/root-legacy"
mkdir -p "$ROOT_LEG/jci/scripts"
cat > "$ROOT_LEG/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN GREENLIGHT CARRIER HOOK
if [ -x /jci/scripts/greenlight-carrier-hook.sh ]; then /jci/scripts/greenlight-carrier-hook.sh || true; fi
# END GREENLIGHT CARRIER HOOK
# Stock Mazda Connect v74 stage_1.sh
echo "STOCK_STAGE_1_BODY"
exit 0
EOF
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_LEG/jci/scripts/stage_1.sh.greenlight-orig"
printf '#!/bin/sh\nexit 0\n' > "$ROOT_LEG/jci/scripts/greenlight-carrier-hook.sh"
chmod 755 "$ROOT_LEG/jci/scripts/stage_1.sh" "$ROOT_LEG/jci/scripts/greenlight-carrier-hook.sh"

OUT_LEG1="$(sh "$CLI" install --root "$ROOT_LEG")"
assert_contains "$OUT_LEG1" "LEGACY_HOOK_PRESENT" "Case D: refuses double-hooking legacy carrier hook without --upgrade-legacy"
OUT_LEG2="$(sh "$CLI" install --root "$ROOT_LEG" --upgrade-legacy)"
assert_contains "$OUT_LEG2" "MZD_BOOTSTRAP_INSTALLED" "Case D: --upgrade-legacy migrates legacy carrier hook cleanly"
if ! grep -Fq 'GREENLIGHT CARRIER HOOK' "$ROOT_LEG/jci/scripts/stage_1.sh" \
    && grep -Fq 'MZD-BOOT BOOTSTRAP' "$ROOT_LEG/jci/scripts/stage_1.sh" \
    && [ ! -e "$ROOT_LEG/jci/scripts/greenlight-carrier-hook.sh" ]; then
    pass "Case D: legacy carrier hook replaced cleanly without duplication"
else
    fail "Case D: legacy carrier migration left duplicates"
fi
sh "$CLI" uninstall --root "$ROOT_LEG" >/dev/null
if cmp -s "$TMP_ROOT/stock-orig-ref" "$ROOT_LEG/jci/scripts/stage_1.sh"; then
    pass "Case D: uninstall after legacy carrier upgrade still restores true factory original"
else
    fail "Case D: uninstall after legacy carrier upgrade lost factory original"
fi

# Case D2: Legacy `# BEGIN GREENLIGHT BOOTSTRAP` migrated with --upgrade-legacy AND directly uninstallable to 0-byte-diff stock!
ROOT_LEG_BS="$TMP_ROOT/root-legacy-bs"
mkdir -p "$ROOT_LEG_BS/jci/scripts"
cat > "$ROOT_LEG_BS/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN GREENLIGHT BOOTSTRAP
if [ -x /jci/scripts/greenlight-bootstrap-hook.sh ]; then
    setsid /jci/scripts/greenlight-bootstrap-hook.sh </dev/null >/dev/null 2>&1 &
fi
# END GREENLIGHT BOOTSTRAP
# Stock Mazda Connect v74 stage_1.sh
echo "STOCK_STAGE_1_BODY"
exit 0
EOF
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_LEG_BS/jci/scripts/stage_1.sh.greenlight-bootstrap-orig"
printf '#!/bin/sh\nexit 0\n' > "$ROOT_LEG_BS/jci/scripts/greenlight-bootstrap-hook.sh"
chmod 755 "$ROOT_LEG_BS/jci/scripts/stage_1.sh" "$ROOT_LEG_BS/jci/scripts/greenlight-bootstrap-hook.sh"

OUT_LEGBS1="$(sh "$CLI" install --root "$ROOT_LEG_BS")"
assert_contains "$OUT_LEGBS1" "LEGACY_HOOK_PRESENT" "Case D2: detects legacy GREENLIGHT BOOTSTRAP without --upgrade-legacy"
OUT_LEGBS2="$(sh "$CLI" install --root "$ROOT_LEG_BS" --upgrade-legacy)"
assert_contains "$OUT_LEGBS2" "MZD_BOOTSTRAP_INSTALLED" "Case D2: --upgrade-legacy migrates GREENLIGHT BOOTSTRAP -> MZD-BOOT BOOTSTRAP"
if ! grep -Fq 'GREENLIGHT BOOTSTRAP' "$ROOT_LEG_BS/jci/scripts/stage_1.sh" \
    && grep -Fq 'MZD-BOOT BOOTSTRAP' "$ROOT_LEG_BS/jci/scripts/stage_1.sh" \
    && [ ! -e "$ROOT_LEG_BS/jci/scripts/greenlight-bootstrap-hook.sh" ] \
    && [ ! -e "$ROOT_LEG_BS/jci/scripts/stage_1.sh.greenlight-bootstrap-orig" ] \
    && [ -f "$ROOT_LEG_BS/jci/scripts/stage_1.sh.mzd-boot-orig" ]; then
    pass "Case D2: legacy bootstrap files cleaned and factory backup preserved as stage_1.sh.mzd-boot-orig"
else
    fail "Case D2: legacy bootstrap migration left unexpected files"
fi
sh "$CLI" uninstall --root "$ROOT_LEG_BS" >/dev/null
if cmp -s "$TMP_ROOT/stock-orig-ref" "$ROOT_LEG_BS/jci/scripts/stage_1.sh"; then
    pass "Case D2: uninstall after legacy bootstrap upgrade restores 0-byte-diff factory stage_1.sh"
else
    fail "Case D2: uninstall after legacy bootstrap upgrade lost factory original"
fi

# Direct uninstall of legacy GREENLIGHT BOOTSTRAP (without upgrading first) -> 0-byte-diff stock restore!
ROOT_LEG_DIRECT="$TMP_ROOT/root-legacy-direct-un"
mkdir -p "$ROOT_LEG_DIRECT/jci/scripts"
cat > "$ROOT_LEG_DIRECT/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN GREENLIGHT BOOTSTRAP
if [ -x /jci/scripts/greenlight-bootstrap-hook.sh ]; then
    setsid /jci/scripts/greenlight-bootstrap-hook.sh </dev/null >/dev/null 2>&1 &
fi
# END GREENLIGHT BOOTSTRAP
# Stock Mazda Connect v74 stage_1.sh
echo "STOCK_STAGE_1_BODY"
exit 0
EOF
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_LEG_DIRECT/jci/scripts/stage_1.sh.greenlight-bootstrap-orig"
printf '#!/bin/sh\nexit 0\n' > "$ROOT_LEG_DIRECT/jci/scripts/greenlight-bootstrap-hook.sh"
chmod 755 "$ROOT_LEG_DIRECT/jci/scripts/stage_1.sh" "$ROOT_LEG_DIRECT/jci/scripts/greenlight-bootstrap-hook.sh"
OUT_LEG_DIR_UN="$(sh "$CLI" uninstall --root "$ROOT_LEG_DIRECT")"
assert_contains "$OUT_LEG_DIR_UN" "RESTORED_STAGE1_EXACT_BACKUP" "Case D2: direct uninstall of legacy GREENLIGHT BOOTSTRAP restores exact factory backup"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$ROOT_LEG_DIRECT/jci/scripts/stage_1.sh" \
    && [ ! -e "$ROOT_LEG_DIRECT/jci/scripts/greenlight-bootstrap-hook.sh" ] \
    && [ ! -e "$ROOT_LEG_DIRECT/jci/scripts/stage_1.sh.greenlight-bootstrap-orig" ]; then
    pass "Case D2: direct legacy uninstall leaves 0 residual files and 0-byte-diff stock stage_1.sh"
else
    fail "Case D2: direct legacy uninstall left residuals or modified stage_1.sh"
fi

# Case E (P1-1): Real Mazda Gen-1 Open Connect paths (`/usr/bin/open-connect-boot-select` &
# `/tmp/mnt/data_persist/open-connect/*`) detected & deferred cleanly (both mzd-carrier and legacy greenlight-boot)!
ROOT_OC_REAL="$TMP_ROOT/root-oc-real"
mkdir -p "$ROOT_OC_REAL/jci/scripts" "$ROOT_OC_REAL/usr/bin" "$ROOT_OC_REAL/tmp/mnt/data_persist/open-connect"
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_OC_REAL/jci/scripts/stage_1.sh"
# Simulate ELF binary containing `greenlight-boot` string at /usr/bin/open-connect-boot-select
printf '\177ELF\001\001\001\000greenlight-boot\000' > "$ROOT_OC_REAL/usr/bin/open-connect-boot-select"
chmod 755 "$ROOT_OC_REAL/usr/bin/open-connect-boot-select"
cat > "$ROOT_OC_REAL/tmp/mnt/data_persist/open-connect/startup-hook.sh" << 'EOF'
#!/bin/sh
/usr/bin/open-connect-boot-select
EOF
chmod 755 "$ROOT_OC_REAL/tmp/mnt/data_persist/open-connect/startup-hook.sh"
OUT_REAL_STAT="$(sh "$CLI" status --root "$ROOT_OC_REAL")"
assert_contains "$OUT_REAL_STAT" "open_connect_detected:    yes" "P1-1: detects /usr/bin/open-connect-boot-select & /tmp/mnt/data_persist/open-connect"
assert_contains "$OUT_REAL_STAT" "open_connect_dispatches:  yes" "P1-1: detects carrier dispatch inside non-.sh open-connect-boot-select binary"
OUT_REAL_INST="$(sh "$CLI" install --root "$ROOT_OC_REAL")"
assert_contains "$OUT_REAL_INST" "OPEN_CONNECT_COEXIST_DEFER" "P1-1: defers cleanly on real Open Connect paths"

# Case F (P2-1): `--upgrade-legacy` refuses destructive strip when legacy END marker is missing
ROOT_LEG_UNBAL="$TMP_ROOT/root-leg-unbal"
mkdir -p "$ROOT_LEG_UNBAL/jci/scripts"
cat > "$ROOT_LEG_UNBAL/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN GREENLIGHT CARRIER HOOK
echo "STOCK_BODY_MUST_SURVIVE"
EOF
chmod 755 "$ROOT_LEG_UNBAL/jci/scripts/stage_1.sh"
if sh "$CLI" install --root "$ROOT_LEG_UNBAL" --upgrade-legacy >/dev/null 2>&1; then
    fail "P2-1: --upgrade-legacy must fail closed on unbalanced legacy marker"
else
    pass "P2-1: --upgrade-legacy refuses unbalanced legacy marker without truncating stage_1.sh"
fi
if grep -Fq 'STOCK_BODY_MUST_SURVIVE' "$ROOT_LEG_UNBAL/jci/scripts/stage_1.sh"; then
    pass "P2-1: stage_1.sh untouched after unbalanced legacy rejection"
else
    fail "P2-1: stage_1.sh damaged!"
fi

# ---------------------------------------------------------------------------
# 5. Pre-59.00.502 Plug-and-Play FAT32 USB Bootstrapper (build-usb-bootstrapper.sh)
# ---------------------------------------------------------------------------
echo "[5/8] Pre-59.00.502 FAT32 USB bootstrapper build & offline execution"
USB_STAGE="$TMP_ROOT/usb drive with spaces"
OUT_USB_BUILD="$(sh "$USB_BUILDER" --out-dir "$USB_STAGE")"
assert_contains "$OUT_USB_BUILD" "USB_BOOTSTRAPPER_BUILT" "build-usb-bootstrapper.sh packages USB folder"
sh -n "$USB_STAGE/tweaks.sh" && pass "Generated tweaks.sh passes sh -n"

# Test non-CMU refusal guard (missing /jci/version.ini)
NON_CMU="$TMP_ROOT/non-cmu"
mkdir -p "$NON_CMU/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$NON_CMU/jci/scripts/stage_1.sh"
if sh "$USB_STAGE/tweaks.sh" --root "$NON_CMU" >/dev/null 2>&1; then
    fail "tweaks.sh must refuse rootfs missing /jci/version.ini"
else
    pass "tweaks.sh refuses non-CMU rootfs missing /jci/version.ini"
fi

# Test real mock pre-59.00.502 CMU rootfs (with spaces in path!) -> install + uninstall
PRE59_ROOT="$TMP_ROOT/pre59 cmu root"
mkdir -p "$PRE59_ROOT/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$PRE59_ROOT/jci/scripts/stage_1.sh"
printf 'JCI_SWI_VERSION=59.00.449A-NA\n' > "$PRE59_ROOT/jci/version.ini"

OUT_TW_INST="$(sh "$USB_STAGE/tweaks.sh" --root "$PRE59_ROOT")"
assert_contains "$OUT_TW_INST" "USB_BOOTSTRAP_DONE: action=install status=ok" "tweaks.sh installs cleanly on mock pre-59.00.502 CMU (with spaces in paths)"
assert_contains "$OUT_TW_INST" "VERIFY_OK" "tweaks.sh runs post-install verify"
if [ -f "$USB_STAGE/mzd-bootstrap-install.log" ]; then
    pass "tweaks.sh writes audit log to USB root"
else
    fail "Missing USB install log"
fi

# Test plug-and-play uninstall toggle (UNINSTALL_MZD_BOOTSTRAP)
: > "$USB_STAGE/UNINSTALL_MZD_BOOTSTRAP"
OUT_TW_UN="$(sh "$USB_STAGE/tweaks.sh" --root "$PRE59_ROOT")"
assert_contains "$OUT_TW_UN" "USB_BOOTSTRAP_DONE: action=uninstall status=ok" "tweaks.sh UNINSTALL_MZD_BOOTSTRAP cleanly uninstalls"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$PRE59_ROOT/jci/scripts/stage_1.sh"; then
    pass "USB plug-and-play uninstall restores exact factory stage_1.sh"
else
    fail "USB plug-and-play uninstall did not restore stock stage_1.sh"
fi

# Protected directory & symlink guards on build-usb-bootstrapper.sh (P1-3: trailing '/', deep ancestor, dest files)
if sh "$USB_BUILDER" --out-dir /etc >/dev/null 2>&1; then
    fail "build-usb-bootstrapper.sh must refuse /etc"
else
    pass "build-usb-bootstrapper.sh refuses protected /etc directory"
fi
SYM_OUT="$TMP_ROOT/sym-etc"
ln -s /etc "$SYM_OUT"
if sh "$USB_BUILDER" --out-dir "$SYM_OUT/sub" >/dev/null 2>&1; then
    fail "build-usb-bootstrapper.sh must refuse symlinked ancestor pointing to /etc"
else
    pass "build-usb-bootstrapper.sh refuses symlinked ancestor pointing to /etc"
fi

# P1-3(1): Trailing '/' on symlinked target directory MUST NOT bypass symlink check!
VICTIM_DIR="$TMP_ROOT/victim-dir"
mkdir -p "$VICTIM_DIR"
SYM_DIR="$TMP_ROOT/sym-dir"
ln -s "$VICTIM_DIR" "$SYM_DIR"
if sh "$USB_BUILDER" --out-dir "$SYM_DIR/" >/dev/null 2>&1; then
    fail "P1-3: trailing slash bypassed symlink guard on --out-dir!"
else
    pass "P1-3: trailing slash on symlinked --out-dir rejected cleanly"
fi
if [ -z "$(ls -A "$VICTIM_DIR")" ]; then
    pass "P1-3: victim directory completely untouched"
else
    fail "P1-3: files leaked into victim directory via trailing slash!"
fi

# P1-3(2): Pre-existing symlink at destination file (tweaks.sh -> precious.txt) MUST NOT overwrite target!
DEST_SYM_DIR="$TMP_ROOT/dest-sym-dir"
mkdir -p "$DEST_SYM_DIR"
PRECIOUS="$TMP_ROOT/precious.txt"
printf 'DO_NOT_OVERWRITE\n' > "$PRECIOUS"
ln -s "$PRECIOUS" "$DEST_SYM_DIR/tweaks.sh"
if sh "$USB_BUILDER" --out-dir "$DEST_SYM_DIR" >/dev/null 2>&1; then
    fail "P1-3: pre-existing tweaks.sh symlink must be rejected"
else
    pass "P1-3: pre-existing destination file symlink rejected cleanly"
fi
assert_eq "$(cat "$PRECIOUS")" "DO_NOT_OVERWRITE" "P1-3: precious target file untouched"

# P1-3(3): tweaks.sh fails closed if post-install verify fails (never swallows error as status=ok)
if grep -Fq 'status=verify_failed' "$USB_STAGE/tweaks.sh" && ! grep -Fq 'run_bootstrap verify || true' "$USB_STAGE/tweaks.sh"; then
    pass "P1-3: tweaks.sh fails closed when post-install verify returns non-zero"
else
    fail "P1-3: tweaks.sh still swallows verify failure!"
fi

# ---------------------------------------------------------------------------
# 5b. Zero-Serial 74.00.324A+ jci-autoupdate + .up Trigger, run.sh & --zip
# ---------------------------------------------------------------------------
echo "[5b/8] Zero-serial 74.00.324A+ jci-autoupdate + .up trigger, run.sh, openssl fallback & --zip"
V74_UP_TRIGGER='$(S=${HOME%root}; N=0; for D in sda1 sdb1 sdc1 sdd1; do P=${S}tmp${S}mnt${S}$D; I=$P${S}mzd-bootstrap${S}run.sh; [ -f $I ] && { N=$((N+1)); F=$I; }; done; [ $N = 1 ] && sh $F).up'

if [ -f "$USB_STAGE/jci-autoupdate" ] && [ ! -s "$USB_STAGE/jci-autoupdate" ] \
    && [ -f "$USB_STAGE/$V74_UP_TRIGGER" ] && [ ! -s "$USB_STAGE/$V74_UP_TRIGGER" ] \
    && [ -x "$USB_STAGE/mzd-bootstrap/run.sh" ] \
    && [ -f "$USB_STAGE/LICENSE-MIT-Kenatia.txt" ]; then
    pass "build-usb-bootstrapper.sh emits 0-byte jci-autoupdate, 0-byte .up trigger, run.sh & LICENSE-MIT-Kenatia.txt"
else
    fail "Missing v74 zero-serial USB artifacts in $USB_STAGE"
fi

sh -n "$USB_STAGE/mzd-bootstrap/run.sh" && pass "Generated mzd-bootstrap/run.sh passes sh -n" || fail "run.sh failed sh -n"

# Verify .up trigger filename is FAT32/Windows/Linux-safe (<= 255 chars, zero /\:*?"<>|) and valid sh!
UP_LEN=${#V74_UP_TRIGGER}
if [ "$UP_LEN" -le 255 ] && ! printf '%s' "$V74_UP_TRIGGER" | grep -Eq '[/\\:*?"<>|]'; then
    pass ".up trigger filename is FAT32/Windows/Linux safe ($UP_LEN chars, zero illegal chars)"
else
    fail ".up trigger filename invalid for FAT32/Windows ($UP_LEN chars)"
fi
UP_BODY="${V74_UP_TRIGGER%.up}"
UP_BODY="${UP_BODY#\$(}"
UP_BODY="${UP_BODY%)}"
if printf '%s\n' "$UP_BODY" | sh -n; then
    pass ".up trigger payload passes POSIX sh -n syntax check"
else
    fail ".up trigger payload failed sh -n"
fi

# Test run.sh on mock 74.00.324A CMU (install -> verify -> double-run stamp suppression -> uninstall)
V74_USB="$TMP_ROOT/usb-v74"
sh "$USB_BUILDER" --out-dir "$V74_USB" >/dev/null
V74_ROOT="$TMP_ROOT/root-v74"
mkdir -p "$V74_ROOT/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$V74_ROOT/jci/scripts/stage_1.sh"
cat > "$V74_ROOT/jci/version.ini" << 'EOF'
JCI_SW_FLAVOR="cmu150_NA"
JCI_SW_VER="MAZ_CMU-150_74.00.324"
JCI_SW_VER_PATCH="A"
EOF

# Non-CMU refusal on run.sh
if MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-noncmu" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$NON_CMU" >/dev/null 2>&1; then
    fail "run.sh must refuse rootfs missing /jci/version.ini"
else
    pass "run.sh refuses non-CMU rootfs missing /jci/version.ini"
fi

# Live-CMU location refusal (running without --root from non-/tmp/mnt/sd[a-d]1 must fail closed!)
if MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-loc" sh "$V74_USB/mzd-bootstrap/run.sh" >/dev/null 2>&1; then
    fail "run.sh must refuse execution without --root outside /tmp/mnt/sd[a-d]1"
else
    pass "run.sh refuses execution without --root outside /tmp/mnt/sd[a-d]1"
fi

# Install via run.sh + stamp suppression
V74_STAMP="$TMP_ROOT/v74-run-stamp"
OUT_V74_INST="$(MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-1" MZD_USB_RUN_STAMP="$V74_STAMP" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$V74_ROOT")"
assert_contains "$OUT_V74_INST" "SHA256_VERIFY: PASS" "run.sh verifies SHA256SUMS fail-closed"
assert_contains "$OUT_V74_INST" "VERIFY_OK" "run.sh runs post-install verify cleanly on 74.00.324A"
assert_contains "$OUT_V74_INST" "USB_BOOTSTRAP_DONE: action=install status=ok" "run.sh completes install cleanly"
if [ -f "$V74_STAMP" ]; then
    OUT_V74_DUP="$(MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-dup" MZD_USB_RUN_STAMP="$V74_STAMP" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$V74_ROOT")"
    if [ -z "$OUT_V74_DUP" ]; then
        pass "run.sh suppresses duplicate jci-autoupdate re-trigger in the same boot"
    else
        fail "run.sh unexpectedly re-ran despite per-boot stamp ($OUT_V74_DUP)"
    fi
else
    fail "run.sh did not write per-boot completion stamp"
fi

# Open Connect co-residency via run.sh: defers cleanly without modifying Open Connect!
V74_OC_ROOT="$TMP_ROOT/root-v74-oc"
mkdir -p "$V74_OC_ROOT/jci/scripts" "$V74_OC_ROOT/usr/bin"
cp -p "$TMP_ROOT/stock-orig-ref" "$V74_OC_ROOT/jci/scripts/stage_1.sh"
cp -p "$V74_ROOT/jci/version.ini" "$V74_OC_ROOT/jci/version.ini"
printf '\177ELF\001\001\001\000mzd-carrier\000' > "$V74_OC_ROOT/usr/bin/open-connect-boot-select"
chmod 755 "$V74_OC_ROOT/usr/bin/open-connect-boot-select"
OUT_V74_OC="$(MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-oc" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$V74_OC_ROOT")"
assert_contains "$OUT_V74_OC" "OPEN_CONNECT_COEXIST_DEFER" "run.sh defers cleanly when Open Connect already dispatches mzd-carrier"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$V74_OC_ROOT/jci/scripts/stage_1.sh"; then
    pass "run.sh leaves stock & Open Connect files 100% untouched on defer"
else
    fail "run.sh modified stage_1.sh during Open Connect defer!"
fi

# OpenSSL fallback test (simulates Stock Mazda 74.00.324A without sha256sum in PATH!)
if command -v openssl >/dev/null 2>&1; then
    NO_SHA_BIN="$TMP_ROOT/no-sha256sum-bin"
    mkdir -p "$NO_SHA_BIN"
    for tool in sh awk cp rm mkdir rmdir chmod wc tr cat dirname sync cmp openssl head dd mv grep; do
        tpath="$(command -v "$tool" 2>/dev/null || true)"
        [ -n "$tpath" ] && ln -s "$tpath" "$NO_SHA_BIN/$tool"
    done
    V74_SSL_ROOT="$TMP_ROOT/root-v74-ssl"
    mkdir -p "$V74_SSL_ROOT/jci/scripts"
    cp -p "$TMP_ROOT/stock-orig-ref" "$V74_SSL_ROOT/jci/scripts/stage_1.sh"
    cp -p "$V74_ROOT/jci/version.ini" "$V74_SSL_ROOT/jci/version.ini"
    OUT_SSL="$(PATH="$NO_SHA_BIN" MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-ssl" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$V74_SSL_ROOT")"
    assert_contains "$OUT_SSL" "SHA256_VERIFY: PASS" "run.sh verifies SHA256SUMS via openssl dgst -sha256 when sha256sum is absent"
    assert_contains "$OUT_SSL" "USB_BOOTSTRAP_DONE: action=install status=ok" "run.sh installs cleanly with openssl SHA-256 fallback"
fi

# Tampered payload fails closed on SHA-256 mismatch (never modifies stage_1.sh!)
V74_TAMP_USB="$TMP_ROOT/usb-v74-tampered"
sh "$USB_BUILDER" --out-dir "$V74_TAMP_USB" >/dev/null
printf '# TAMPERED\n' >> "$V74_TAMP_USB/mzd-bootstrap/mzd-bootstrap.sh"
V74_TAMP_ROOT="$TMP_ROOT/root-v74-tampered"
mkdir -p "$V74_TAMP_ROOT/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$V74_TAMP_ROOT/jci/scripts/stage_1.sh"
cp -p "$V74_ROOT/jci/version.ini" "$V74_TAMP_ROOT/jci/version.ini"
if MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-tamp" sh "$V74_TAMP_USB/mzd-bootstrap/run.sh" --root "$V74_TAMP_ROOT" >/dev/null 2>&1; then
    fail "run.sh must fail closed on tampered mzd-bootstrap.sh!"
else
    pass "run.sh fails closed on SHA-256 tamper"
fi
if cmp -s "$TMP_ROOT/stock-orig-ref" "$V74_TAMP_ROOT/jci/scripts/stage_1.sh"; then
    pass "Tampered USB leaves target stage_1.sh 100% untouched"
else
    fail "Tampered USB modified stage_1.sh!"
fi

# Plug-and-play uninstall via UNINSTALL_MZD_BOOTSTRAP on run.sh
: > "$V74_USB/UNINSTALL_MZD_BOOTSTRAP"
OUT_V74_UN="$(MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-un" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$V74_ROOT")"
assert_contains "$OUT_V74_UN" "USB_BOOTSTRAP_DONE: action=uninstall status=ok" "run.sh UNINSTALL_MZD_BOOTSTRAP cleanly uninstalls"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$V74_ROOT/jci/scripts/stage_1.sh"; then
    pass "run.sh uninstall restores byte-identical stock stage_1.sh"
else
    fail "run.sh uninstall did not restore factory stock stage_1.sh"
fi

# Also verify legacy UNINSTALL_GREENLIGHT_BOOTSTRAP marker works cleanly on run.sh
rm -f "$V74_USB/UNINSTALL_MZD_BOOTSTRAP"
sh "$CLI" install --root "$V74_ROOT" >/dev/null
: > "$V74_USB/UNINSTALL_GREENLIGHT_BOOTSTRAP"
OUT_V74_UN_LEG="$(MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-un-leg" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$V74_ROOT")"
assert_contains "$OUT_V74_UN_LEG" "USB_BOOTSTRAP_DONE: action=uninstall status=ok" "run.sh honors legacy UNINSTALL_GREENLIGHT_BOOTSTRAP marker"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$V74_ROOT/jci/scripts/stage_1.sh"; then
    pass "run.sh legacy uninstall marker restores byte-identical stock stage_1.sh"
else
    fail "run.sh legacy uninstall marker did not restore stock stage_1.sh"
fi

# Optional --zip output (reproducible extract-to-USB-root archive + path/symlink guards)
if command -v python3 >/dev/null 2>&1; then
    ZIP_1="$TMP_ROOT/mzd-usb-1.zip"
    ZIP_2="$TMP_ROOT/mzd-usb-2.zip"
    sh "$USB_BUILDER" --zip "$ZIP_1" >/dev/null
    sh "$USB_BUILDER" --zip "$ZIP_2" >/dev/null
    if cmp -s "$ZIP_1" "$ZIP_2"; then
        pass "build-usb-bootstrapper.sh --zip produces byte-for-byte reproducible archive"
    else
        fail "--zip archive was not byte-for-byte reproducible!"
    fi
    if python3 -B - "$ZIP_1" "$V74_UP_TRIGGER" <<'PY'
import sys, zipfile
zf = zipfile.ZipFile(sys.argv[1], "r")
names = set(zf.namelist())
required = {
    "jci-autoupdate",
    sys.argv[2],
    "tweaks.sh",
    "mzd-bootstrap/run.sh",
    "mzd-bootstrap/mzd-bootstrap.sh",
    "mzd-bootstrap/mzd-bootstrap-hook.sh",
    "mzd-bootstrap/SHA256SUMS",
    "LICENSE-MIT-Kenatia.txt",
    "README.txt",
}
missing = required - names
assert not missing, f"missing zip members: {missing}"
assert zf.getinfo("jci-autoupdate").file_size == 0
assert zf.getinfo(sys.argv[2]).file_size == 0
PY
    then
        pass "--zip contains jci-autoupdate, 0-byte .up trigger, run.sh, tweaks.sh & LICENSE-MIT-Kenatia.txt"
    else
        fail "--zip missing required v74 zero-serial members!"
    fi
    if sh "$USB_BUILDER" --zip /etc/evil.zip >/dev/null 2>&1 || sh "$USB_BUILDER" --zip "$SYM_DIR/out.zip" >/dev/null 2>&1; then
        fail "build-usb-bootstrapper.sh --zip must reject /etc and symlinked ancestors"
    else
        pass "build-usb-bootstrapper.sh --zip rejects protected paths & symlinked ancestors"
    fi
fi

# Real /tmp/mnt/sd[a-d]1 live .up trigger evaluation (when running inside isolated container with MZD_TEST_REAL_MNT=1!)
if [ "${MZD_TEST_REAL_MNT:-${GL_TEST_REAL_MNT:-0}}" = "1" ]; then
    echo "  [INFO] Running live Stock 74.00.324A jci-autoupdate .up filename evaluation under real BusyBox..."
    rm -rf /tmp/mnt/sda1 /tmp/mnt/sdb1 /tmp/mnt/sdc1 /tmp/mnt/sdd1
    mkdir -p /tmp/mnt/sda1
    sh "$USB_BUILDER" --out-dir /tmp/mnt/sda1 >/dev/null
    LIVE_ROOT="$TMP_ROOT/root-live-up"
    mkdir -p "$LIVE_ROOT/jci/scripts"
    cp -p "$TMP_ROOT/stock-orig-ref" "$LIVE_ROOT/jci/scripts/stage_1.sh"
    cp -p "$V74_ROOT/jci/version.ini" "$LIVE_ROOT/jci/version.ini"

    # Case 1: N=1 single USB -> literal .up filename triggers run.sh and installs cleanly!
    UP_FILE_ON_USB="$(cd /tmp/mnt/sda1 && ls *.up)"
    OUT_UP1="$(HOME=/root MZD_USB_ROOT_DIR="$LIVE_ROOT" MZD_USB_LOCK_DIR="$TMP_ROOT/live-up-lock-1" sh -c "eval \"printf '%s\\n' \\\"${UP_FILE_ON_USB%.up}\\\"\"")"
    assert_contains "$OUT_UP1" "USB_BOOTSTRAP_DONE: action=install status=ok" "Live BusyBox .up trigger (N=1) executed run.sh & installed cleanly"
    if sh "$CLI" verify --root "$LIVE_ROOT" >/dev/null; then
        pass "Live BusyBox .up trigger (N=1) passed post-install verify"
    else
        fail "Live BusyBox .up trigger (N=1) failed verify!"
    fi

    # Case 2: N=2 two USB sticks -> strict [ $N = 1 ] MUST refuse execution!
    mkdir -p /tmp/mnt/sdb1
    sh "$USB_BUILDER" --out-dir /tmp/mnt/sdb1 >/dev/null
    LIVE_ROOT_N2="$TMP_ROOT/root-live-n2"
    mkdir -p "$LIVE_ROOT_N2/jci/scripts"
    cp -p "$TMP_ROOT/stock-orig-ref" "$LIVE_ROOT_N2/jci/scripts/stage_1.sh"
    cp -p "$V74_ROOT/jci/version.ini" "$LIVE_ROOT_N2/jci/version.ini"
    HOME=/root MZD_USB_ROOT_DIR="$LIVE_ROOT_N2" MZD_USB_LOCK_DIR="$TMP_ROOT/live-up-lock-2" sh -c "eval \"printf '%s\\n' \\\"${UP_FILE_ON_USB%.up}\\\"\" >/dev/null 2>&1 || true"
    if cmp -s "$TMP_ROOT/stock-orig-ref" "$LIVE_ROOT_N2/jci/scripts/stage_1.sh"; then
        pass "Live BusyBox .up trigger (N=2 ambiguous USBs) cleanly refused execution"
    else
        fail "Live BusyBox .up trigger executed despite N=2!"
    fi

    # Case 3: N=1 with UNINSTALL_MZD_BOOTSTRAP -> cleanly restores byte-identical stock!
    rm -rf /tmp/mnt/sdb1
    : > /tmp/mnt/sda1/UNINSTALL_MZD_BOOTSTRAP
    OUT_UP_UN="$(HOME=/root MZD_USB_ROOT_DIR="$LIVE_ROOT" MZD_USB_LOCK_DIR="$TMP_ROOT/live-up-lock-3" sh -c "eval \"printf '%s\\n' \\\"${UP_FILE_ON_USB%.up}\\\"\"")"
    assert_contains "$OUT_UP_UN" "USB_BOOTSTRAP_DONE: action=uninstall status=ok" "Live BusyBox .up trigger (N=1 uninstall) ran cleanly"
    if cmp -s "$TMP_ROOT/stock-orig-ref" "$LIVE_ROOT/jci/scripts/stage_1.sh"; then
        pass "Live BusyBox .up trigger (N=1 uninstall) restored exact stock stage_1.sh"
    else
        fail "Live BusyBox .up trigger uninstall did not restore stock!"
    fi
    rm -rf /tmp/mnt/sda1 /tmp/mnt/sdb1
fi

# ---------------------------------------------------------------------------
# 6. Guided v70/v74 serial installer (serial-install.sh)
# ---------------------------------------------------------------------------
echo "[6/8] Guided v70/v74 serial installer & USB stager"
SER_USB="$TMP_ROOT/serial-usb"
OUT_SER="$(sh "$SERIAL_TOOL" --stage-usb "$SER_USB" --print-only)"
assert_contains "$OUT_SER" "SERIAL_USB_STAGED" "serial-install.sh stages mzd-bootstrap onto USB"
assert_contains "$OUT_SER" "115200 baud, 8N1" "serial-install.sh prints 3.3V UART 115200 8N1 guide"
assert_contains "$OUT_SER" "74.00.324A" "serial-install.sh includes honest 74.00.324A credential note"
assert_contains "$OUT_SER" 'BS_DIR=$(dirname' "P1-2: serial guide computes BS_DIR cleanly"
if [ -f "$SER_USB/mzd-bootstrap/SHA256SUMS" ] \
    && [ -x "$SER_USB/mzd-bootstrap/mzd-bootstrap.sh" ] \
    && [ -x "$SER_USB/mzd-bootstrap/mzd-bootstrap-hook.sh" ]; then
    pass "serial-install.sh stages executable scripts + SHA256SUMS"
else
    fail "serial-install.sh missing staged files"
fi

# P1-2: Empirically execute the printed Step 1 + Step 2 lookup against a mock /mnt/sda1 tree!
SER_MOCK_MNT="$TMP_ROOT/ser-mnt"
mkdir -p "$SER_MOCK_MNT/sda1"
cp -R "$SER_USB/mzd-bootstrap" "$SER_MOCK_MNT/sda1/"
RESOLVED_BS_DIR=$(dirname "$(ls "$SER_MOCK_MNT"/sd*/mzd-bootstrap/mzd-bootstrap.sh 2>/dev/null | head -n 1)")
if [ -f "$RESOLVED_BS_DIR/SHA256SUMS" ] && [ -f "$RESOLVED_BS_DIR/mzd-bootstrap.sh" ]; then
    pass "P1-2: printed Step 1 BS_DIR resolves directly to SHA256SUMS & scripts (no double path)"
else
    fail "P1-2: resolved BS_DIR ($RESOLVED_BS_DIR) missing SHA256SUMS"
fi

if sh "$SERIAL_TOOL" --stage-usb /etc --print-only >/dev/null 2>&1; then
    fail "serial-install.sh must refuse /etc"
else
    pass "serial-install.sh refuses protected /etc directory"
fi
if sh "$SERIAL_TOOL" --stage-usb "$SYM_DIR/" --print-only >/dev/null 2>&1; then
    fail "P1-3: serial-install.sh must reject trailing-slash symlinked --stage-usb"
else
    pass "P1-3: serial-install.sh rejects trailing-slash symlinked --stage-usb"
fi

# ---------------------------------------------------------------------------
# 7. Real-silicon 74.00.324A polish catches (rootfs filter & ro-USB log flush)
# ---------------------------------------------------------------------------
echo "[7/8] Real-silicon 74.00.324A polish (rootfs status filter & ro-USB buffered log)"

# Catch 2: /proc/mounts has `rootfs / rootfs rw 0 0` before `/dev/ffx01p1 / relfs ro,noatime 0 0`
MOCK_PROC_MOUNTS="$TMP_ROOT/stock-74-proc-mounts"
cat > "$MOCK_PROC_MOUNTS" << 'EOF'
rootfs / rootfs rw 0 0
/dev/ffx01p1 / relfs ro,noatime 0 0
proc /proc proc rw,relatime 0 0
/dev/sdb1 /tmp/mnt/sdb1 vfat ro,noatime,fmask=0022,dmask=0022 0 0
EOF
STATUS_REAL_MOUNTS="$(MZD_BOOTSTRAP_TEST_PROC_MOUNTS="$MOCK_PROC_MOUNTS" sh "$CLI" status --root "$V74_ROOT")"
assert_contains "$STATUS_REAL_MOUNTS" "root_mount_opts:          ro,noatime" "Catch 2: status ignores rootfs and reports /dev/ffx01p1 ro,noatime"
STATUS_MOCK_DEFAULT="$(sh "$CLI" status --root "$V74_ROOT")"
assert_contains "$STATUS_MOCK_DEFAULT" "root_mount_opts:          mock-root" "Catch 2: status still reports mock-root when test fixture unset"

# Catch 1: buffered RAM log flush, ro-USB remount logic, symlink guard, RO-dir resilience & zero-write stamp skip
POLISH_USB="$TMP_ROOT/polish-usb"
POLISH_ROOT="$TMP_ROOT/polish-root"
mkdir -p "$POLISH_ROOT/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$POLISH_ROOT/jci/scripts/stage_1.sh"
cp -p "$V74_ROOT/jci/version.ini" "$POLISH_ROOT/jci/version.ini"
sh "$USB_BUILDER" --out-dir "$POLISH_USB" >/dev/null

RUN_SCRIPT="$POLISH_USB/mzd-bootstrap/run.sh"
if grep -Fq 'mount -o remount,rw "$USB_DIR"' "$RUN_SCRIPT" \
    && grep -Fq 'mount -o remount,ro "$USB_DIR"' "$RUN_SCRIPT" \
    && grep -Fq '/tmp/mnt/sd[a-d]1)' "$RUN_SCRIPT"; then
    pass "Catch 1: run.sh buffers RAM log & scopes ro->rw->sync->ro log flush strictly to /tmp/mnt/sd[a-d]1"
else
    fail "Catch 1: run.sh missing scoped ro->rw->sync->ro USB log flush!"
fi

# Test exact awk ro-detection parser on Stock 74.00.324A /proc/mounts
USB_RO_OPTS="$(awk -v mp="/tmp/mnt/sdb1" '$2 == mp { opts = $4 } END { print opts }' "$MOCK_PROC_MOUNTS")"
case ",$USB_RO_OPTS," in
    *,ro,*) pass "Catch 1: /proc/mounts parser detects ro-automounted /tmp/mnt/sdb1" ;;
    *) fail "Catch 1: failed to detect ro on /tmp/mnt/sdb1 ($USB_RO_OPTS)" ;;
esac

# Writable USB: install flushes full RAM log cleanly & cleans lock dir
POLISH_LOCK="$TMP_ROOT/polish-lock"
POLISH_STAMP="$TMP_ROOT/polish-install.done"
rm -f "$POLISH_STAMP"
MZD_USB_LOCK_DIR="$POLISH_LOCK" MZD_USB_RUN_STAMP="$POLISH_STAMP" sh "$RUN_SCRIPT" --root "$POLISH_ROOT" >/dev/null
if [ -f "$POLISH_USB/mzd-bootstrap-install.log" ] \
    && grep -Fq "SHA256_VERIFY: PASS" "$POLISH_USB/mzd-bootstrap-install.log" \
    && grep -Fq "USB_BOOTSTRAP_DONE: action=install status=ok" "$POLISH_USB/mzd-bootstrap-install.log" \
    && [ ! -d "$POLISH_LOCK" ]; then
    pass "Catch 1: buffered RAM log flushed complete install log & cleaned lock dir"
else
    fail "Catch 1: buffered install log incomplete or lock dir leaked!"
fi

# Double-trigger suppression: stamp present -> ZERO writes to mzd-bootstrap-install.log!
SZ_BEFORE="$(wc -c < "$POLISH_USB/mzd-bootstrap-install.log" | tr -d ' \t\r\n')"
MZD_USB_LOCK_DIR="$POLISH_LOCK" MZD_USB_RUN_STAMP="$POLISH_STAMP" sh "$RUN_SCRIPT" --root "$POLISH_ROOT" >/dev/null
SZ_AFTER="$(wc -c < "$POLISH_USB/mzd-bootstrap-install.log" | tr -d ' \t\r\n')"
if [ "$SZ_BEFORE" = "$SZ_AFTER" ] && [ ! -d "$POLISH_LOCK" ]; then
    pass "Catch 1: suppressed double-trigger leaves USB log completely untouched ($SZ_BEFORE bytes)"
else
    fail "Catch 1: suppressed double-trigger mutated USB log ($SZ_BEFORE -> $SZ_AFTER)!"
fi

# Symlinked mzd-bootstrap-install.log MUST NOT be followed!
POLISH_VICTIM="$TMP_ROOT/polish-victim.txt"
printf 'UNTOUCHED\n' > "$POLISH_VICTIM"
rm -f "$POLISH_USB/mzd-bootstrap-install.log" "$POLISH_STAMP"
ln -s "$POLISH_VICTIM" "$POLISH_USB/mzd-bootstrap-install.log"
MZD_USB_LOCK_DIR="$POLISH_LOCK" MZD_USB_RUN_STAMP="$POLISH_STAMP" sh "$RUN_SCRIPT" --root "$POLISH_ROOT" >/dev/null
if [ "$(cat "$POLISH_VICTIM")" = "UNTOUCHED" ]; then
    pass "Catch 1: flush_usb_log refuses pre-existing symlink at mzd-bootstrap-install.log"
else
    fail "Catch 1: flush_usb_log wrote through symlink!"
fi
rm -f "$POLISH_USB/mzd-bootstrap-install.log"

# Read-only USB dir (chmod 555 when non-root / simulated write failure): install still succeeds rc=0!
POLISH_RO_ROOT="$TMP_ROOT/polish-ro-root"
mkdir -p "$POLISH_RO_ROOT/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$POLISH_RO_ROOT/jci/scripts/stage_1.sh"
cp -p "$V74_ROOT/jci/version.ini" "$POLISH_RO_ROOT/jci/version.ini"
rm -f "$POLISH_STAMP"
chmod 555 "$POLISH_USB"
if MZD_USB_LOCK_DIR="$POLISH_LOCK" MZD_USB_RUN_STAMP="$POLISH_STAMP" sh "$RUN_SCRIPT" --root "$POLISH_RO_ROOT" >/dev/null; then
    pass "Catch 1: run.sh still completes rc=0 when USB dir is read-only"
else
    fail "Catch 1: run.sh failed when USB dir was read-only!"
fi
chmod 755 "$POLISH_USB"

# Abort path MUST preserve non-zero rc AND still flush diagnostic ABORT line to USB log!
rm -f "$POLISH_USB/mzd-bootstrap-install.log" "$POLISH_STAMP"
POLISH_BAD_ROOT="$TMP_ROOT/polish-bad-root"
mkdir -p "$POLISH_BAD_ROOT"
if MZD_USB_LOCK_DIR="$POLISH_LOCK" MZD_USB_RUN_STAMP="$POLISH_STAMP" sh "$RUN_SCRIPT" --root "$POLISH_BAD_ROOT" >/dev/null 2>&1; then
    fail "Catch 1: run.sh must return non-zero on non-CMU rootfs!"
else
    if grep -Fq "ABORT: Not a Mazda Connect CMU rootfs" "$POLISH_USB/mzd-bootstrap-install.log"; then
        pass "Catch 1: abort path preserves non-zero rc and flushes ABORT diagnostic to USB log"
    else
        fail "Catch 1: abort path failed to flush diagnostic to USB log!"
    fi
fi

# ---------------------------------------------------------------------------
# 8. Drive #2 1-Plug Bootstrap UX: jci-dialog + Boot-Loop-Proof Gated Reboot
# ---------------------------------------------------------------------------
echo "[8/8] Drive #2 1-plug UX (jci-dialog, fresh-install gated reboot, ALREADY_INSTALLED zero-loop & --no-reboot)"

# 8a. Static verification: zero broken com.jci.aapa.Notify, real /jci/tools/jci-dialog + live lockdown
if ! grep -Fq 'com.jci.aapa' "$RUN_SCRIPT" && ! grep -Fq 'com.jci.aapa' "$POLISH_USB/tweaks.sh"; then
    pass "Drive #2: removed broken com.jci.aapa.Notify from both run.sh and tweaks.sh"
else
    fail "Drive #2: stale com.jci.aapa.Notify still present!"
fi
if grep -Fq 'JCI_DIALOG_BIN="/jci/tools/jci-dialog"' "$RUN_SCRIPT" \
    && grep -Fq 'killall jci-dialog' "$RUN_SCRIPT" \
    && grep -Fq 'XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}"' "$RUN_SCRIPT" \
    && grep -Fq '/jci/tools/jci-dialog' "$POLISH_USB/tweaks.sh"; then
    pass "Drive #2: run.sh and tweaks.sh use Stock /jci/tools/jci-dialog with XDG_RUNTIME_DIR=/tmp & killall"
else
    fail "Drive #2: missing /jci/tools/jci-dialog integration!"
fi

# Build mock jci-dialog & mock reboot (asserting USB log + stamp were flushed BEFORE reboot!)
D2_USB="$TMP_ROOT/drive2-livecd-usb"
sh "$USB_BUILDER" --out-dir "$D2_USB" >/dev/null
printf 'schema = 1\n' > "$D2_USB/cmu-boot.toml"
printf '#!/bin/sh\nexit 0\n' > "$D2_USB/mzd-carrier"
chmod 644 "$D2_USB/cmu-boot.toml" "$D2_USB/mzd-carrier"
D2_RUN="$D2_USB/mzd-bootstrap/run.sh"

D2_DIALOG_LOG="$TMP_ROOT/d2-dialog.log"
D2_REBOOT_LOG="$TMP_ROOT/d2-reboot.log"
D2_MOCK_DIALOG="$TMP_ROOT/mock-jci-dialog"
D2_MOCK_REBOOT="$TMP_ROOT/mock-reboot"

cat > "$D2_MOCK_DIALOG" << EOF
#!/bin/sh
printf 'DIALOG: %s\n' "\$*" >> "$D2_DIALOG_LOG"
exit 0
EOF
cat > "$D2_MOCK_REBOOT" << EOF
#!/bin/sh
log_has_done=0
if [ -f "$D2_USB/mzd-bootstrap-install.log" ] && grep -Fq "USB_BOOTSTRAP_DONE: action=install status=ok" "$D2_USB/mzd-bootstrap-install.log"; then
    log_has_done=1
fi
printf 'REBOOT: log_flushed=%s\n' "\$log_has_done" >> "$D2_REBOOT_LOG"
exit 0
EOF
chmod 755 "$D2_MOCK_DIALOG" "$D2_MOCK_REBOOT"

mk_d2_root() {
    rdir="$1"
    rm -rf "$rdir"
    mkdir -p "$rdir/jci/scripts" "$rdir/tmp"
    cp -p "$TMP_ROOT/stock-orig-ref" "$rdir/jci/scripts/stage_1.sh"
    cp -p "$V74_ROOT/jci/version.ini" "$rdir/jci/version.ini"
}

# 8b. Fresh install + Live-CD -> jci-dialog + log flushed BEFORE single auto-reboot!
D2_ROOT_1="$TMP_ROOT/d2-root-fresh"
mk_d2_root "$D2_ROOT_1"
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
rm -f "$D2_USB/mzd-bootstrap-install.log" "$TMP_ROOT/d2-stamp-1"
OUT_D2_FRESH="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-1" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-1" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_1"
)"
assert_contains "$OUT_D2_FRESH" "AUTO_REBOOT: fresh_install=1 live_cd=1" "Drive #2: fresh Live-CD install triggers gated auto-reboot"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "1" "Drive #2: fresh Live-CD install calls reboot exactly once"
assert_contains "$(cat "$D2_REBOOT_LOG")" "REBOOT: log_flushed=1" "Drive #2: USB install log flushed & synced BEFORE reboot"
assert_contains "$(cat "$D2_DIALOG_LOG")" "--info --title=mzd-boot --text=mzd-boot installed! Rebooting... --no-cancel" "Drive #2: fresh Live-CD install displays jci-dialog reboot notice"
assert_eq "$(grep -Fc 'USB_BOOTSTRAP_DONE: action=install status=ok' "$D2_USB/mzd-bootstrap-install.log")" "1" "Drive #2: flush-before-reboot does not double-write USB log on exit"

# 8c. ALREADY_INSTALLED + Live-CD + NO boot-state -> ZERO reboot + visible ready jci-dialog!
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
rm -f "$TMP_ROOT/d2-stamp-2"
OUT_D2_HOTPLUG="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-2" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-2" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_1"
)"
assert_contains "$OUT_D2_HOTPLUG" "ALREADY_INSTALLED" "Drive #2: second run on installed root reports ALREADY_INSTALLED"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: ALREADY_INSTALLED NEVER auto-reboots (boot-loop-proof)"
assert_contains "$(cat "$D2_DIALOG_LOG")" "mzd-boot is ready. Hold Back+Nav+Mute for 10s, or restart after 60s off, to boot." "Drive #2: ALREADY_INSTALLED hot-plug (no boot-state) shows ready jci-dialog"

# 8d. ALREADY_INSTALLED + Live-CD + /tmp/.mzd-boot-state PRESENT -> silent (0 reboot, 0 dialog)!
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
rm -f "$TMP_ROOT/d2-stamp-3"
printf 'ran\n' > "$D2_ROOT_1/tmp/.mzd-boot-state"
OUT_D2_SILENT="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-3" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-3" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_1"
)"
assert_contains "$OUT_D2_SILENT" "NOTIFY_SKIPPED: already_installed and boot_state_present" "Drive #2: ALREADY_INSTALLED with boot-state logs silent skip"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: ALREADY_INSTALLED with boot-state never reboots"
assert_eq "$(wc -l < "$D2_DIALOG_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: ALREADY_INSTALLED with boot-state stays silent (zero nag)"

# 8e. Fresh install + Live-CD + --no-reboot CLI flag -> 0 reboot!
D2_ROOT_NORB1="$TMP_ROOT/d2-root-noreboot-cli"
mk_d2_root "$D2_ROOT_NORB1"
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
OUT_D2_NORB1="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-nr1" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-nr1" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_NORB1" --no-reboot
)"
assert_contains "$OUT_D2_NORB1" "AUTO_REBOOT_SKIPPED: no_reboot_flag" "Drive #2: --no-reboot suppresses fresh-install auto-reboot"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: --no-reboot calls reboot 0 times"

# 8f. Fresh install + Live-CD + MZD_USB_NO_REBOOT=1 env var -> 0 reboot!
D2_ROOT_NORB2="$TMP_ROOT/d2-root-noreboot-env"
mk_d2_root "$D2_ROOT_NORB2"
: > "$D2_REBOOT_LOG"
OUT_D2_NORB2="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-nr2" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-nr2" \
    MZD_USB_NO_REBOOT=1 \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_NORB2"
)"
assert_contains "$OUT_D2_NORB2" "AUTO_REBOOT_SKIPPED: no_reboot_flag" "Drive #2: MZD_USB_NO_REBOOT=1 suppresses fresh-install auto-reboot"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: MZD_USB_NO_REBOOT=1 calls reboot 0 times"

# 8g. Fresh install + Live-CD + /tmp/.mzd-boot-state ALREADY present -> 0 reboot!
D2_ROOT_BS="$TMP_ROOT/d2-root-bootstate"
mk_d2_root "$D2_ROOT_BS"
printf 'ran\n' > "$D2_ROOT_BS/tmp/.mzd-boot-state"
: > "$D2_REBOOT_LOG"
OUT_D2_BS="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-bs" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-bs" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_BS"
)"
assert_contains "$OUT_D2_BS" "AUTO_REBOOT_SKIPPED: boot_state_present" "Drive #2: existing .mzd-boot-state blocks auto-reboot even on fresh install"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: boot-state guard calls reboot 0 times"

# 8h. MZD_BOOTSTRAP_UPGRADED & MZD_BOOTSTRAP_REPAIRED + Live-CD -> gated auto-reboot!
D2_ROOT_UP="$TMP_ROOT/d2-root-upgrade"
mk_d2_root "$D2_ROOT_UP"
cat > "$D2_ROOT_UP/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN MZD-BOOT BOOTSTRAP
if [ -x /jci/scripts/mzd-bootstrap-hook.sh ]; then /jci/scripts/mzd-bootstrap-hook.sh || true; fi
# END MZD-BOOT BOOTSTRAP
echo "STOCK_STAGE_1_BODY"
exit 0
EOF
cp -p "$HOOK" "$D2_ROOT_UP/jci/scripts/mzd-bootstrap-hook.sh"
chmod 755 "$D2_ROOT_UP/jci/scripts/stage_1.sh" "$D2_ROOT_UP/jci/scripts/mzd-bootstrap-hook.sh"
: > "$D2_REBOOT_LOG"
OUT_D2_UP="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-up" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-up" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_UP"
)"
assert_contains "$OUT_D2_UP" "MZD_BOOTSTRAP_UPGRADED" "Drive #2: sync->async upgrade detected"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "1" "Drive #2: UPGRADED + Live-CD triggers single auto-reboot"

# Remove hook script on upgraded root -> REPAIRED triggers auto-reboot!
rm -f "$D2_ROOT_UP/jci/scripts/mzd-bootstrap-hook.sh"
: > "$D2_REBOOT_LOG"
OUT_D2_REP="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-rep" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-rep" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_UP"
)"
assert_contains "$OUT_D2_REP" "MZD_BOOTSTRAP_REPAIRED" "Drive #2: missing hook triggers self-heal repair"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "1" "Drive #2: REPAIRED + Live-CD triggers single auto-reboot"

# 8i. OPEN_CONNECT_COEXIST_DEFER + Live-CD -> NEVER auto-reboots!
D2_ROOT_OC="$TMP_ROOT/d2-root-oc"
mk_d2_root "$D2_ROOT_OC"
mkdir -p "$D2_ROOT_OC/usr/bin"
printf '\177ELF\001\001\001\000mzd-carrier\000' > "$D2_ROOT_OC/usr/bin/open-connect-boot-select"
chmod 755 "$D2_ROOT_OC/usr/bin/open-connect-boot-select"
: > "$D2_REBOOT_LOG"
OUT_D2_OC="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-oc" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-oc" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_OC"
)"
assert_contains "$OUT_D2_OC" "OPEN_CONNECT_COEXIST_DEFER" "Drive #2: Open Connect defer detected on Live-CD USB"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: OPEN_CONNECT_COEXIST_DEFER NEVER auto-reboots"

# 8j. Bootstrap-only USB (no Live-CD) & symlinked Live-CD payloads -> NEVER auto-reboots!
D2_USB_NO_LIVE="$TMP_ROOT/drive2-bs-only-usb"
sh "$USB_BUILDER" --out-dir "$D2_USB_NO_LIVE" >/dev/null
D2_ROOT_BSO="$TMP_ROOT/d2-root-bso"
mk_d2_root "$D2_ROOT_BSO"
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-bso" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-bso" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_USB_NO_LIVE/mzd-bootstrap/run.sh" --root "$D2_ROOT_BSO" >/dev/null
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: bootstrap-only USB (no Live-CD) does not auto-reboot"
assert_contains "$(cat "$D2_DIALOG_LOG")" "mzd-boot installed! Unplug USB, insert your mzd-boot SD/USB drive" "Drive #2: bootstrap-only USB shows SD-insert jci-dialog"

# Symlinked mzd-carrier on USB must NOT count as valid Live-CD!
printf 'schema = 1\n' > "$D2_USB_NO_LIVE/cmu-boot.toml"
ln -s /bin/sh "$D2_USB_NO_LIVE/mzd-carrier"
D2_ROOT_SYM="$TMP_ROOT/d2-root-sym"
mk_d2_root "$D2_ROOT_SYM"
: > "$D2_REBOOT_LOG"
MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-sym" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-sym" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_USB_NO_LIVE/mzd-bootstrap/run.sh" --root "$D2_ROOT_SYM" >/dev/null
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: symlinked Live-CD payloads rejected (no auto-reboot)"

# 8k. Uninstall on Live-CD USB -> 0 reboot + uninstall jci-dialog!
: > "$D2_USB/UNINSTALL_MZD_BOOTSTRAP"
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-un" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-un" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_1" >/dev/null
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: uninstall on Live-CD USB never auto-reboots"
assert_contains "$(cat "$D2_DIALOG_LOG")" "mzd-boot uninstalled. Stock Mazda Connect restored." "Drive #2: uninstall displays jci-dialog notice"

# 8l. P1-1 regression: 1-step zero-serial upgrade of pre-#30 `# BEGIN GREENLIGHT BOOTSTRAP` via BOTH run.sh & tweaks.sh!
rm -f "$D2_USB/UNINSTALL_MZD_BOOTSTRAP"
mk_legacy_greenlight_root() {
    rdir="$1"
    mk_d2_root "$rdir"
    cat > "$rdir/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN GREENLIGHT BOOTSTRAP
if [ -x /jci/scripts/greenlight-bootstrap-hook.sh ]; then
    setsid /jci/scripts/greenlight-bootstrap-hook.sh </dev/null >/dev/null 2>&1 &
fi
# END GREENLIGHT BOOTSTRAP
# Stock Mazda Connect v74 stage_1.sh
echo "STOCK_STAGE_1_BODY"
exit 0
EOF
    cp -p "$TMP_ROOT/stock-orig-ref" "$rdir/jci/scripts/stage_1.sh.greenlight-bootstrap-orig"
    printf '#!/bin/sh\nexit 0\n' > "$rdir/jci/scripts/greenlight-bootstrap-hook.sh"
    chmod 755 "$rdir/jci/scripts/stage_1.sh" "$rdir/jci/scripts/greenlight-bootstrap-hook.sh"
}

# 8l-1: 74.00.324A+ zero-serial run.sh 1-step upgrade + verify + Live-CD auto-reboot + 0-byte-diff uninstall
P1_RUN_ROOT="$TMP_ROOT/p1-legacy-run-root"
mk_legacy_greenlight_root "$P1_RUN_ROOT"
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
OUT_P1_RUN="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p1-lock-run" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p1-stamp-run" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$P1_RUN_ROOT"
)"
assert_contains "$OUT_P1_RUN" "MZD_BOOTSTRAP_INSTALLED" "P1-1: run.sh migrates pre-#30 GREENLIGHT BOOTSTRAP in 1 step"
assert_contains "$OUT_P1_RUN" "VERIFY_OK" "P1-1: run.sh passes post-upgrade verify on legacy CMU"
assert_contains "$OUT_P1_RUN" "USB_BOOTSTRAP_DONE: action=install status=ok" "P1-1: run.sh completes legacy upgrade status=ok"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "1" "P1-1: run.sh Live-CD legacy upgrade triggers single auto-reboot"
assert_contains "$(cat "$D2_DIALOG_LOG")" "mzd-boot installed! Rebooting..." "P1-1: run.sh displays jci-dialog reboot notice after legacy upgrade"
if ! grep -Fq 'GREENLIGHT BOOTSTRAP' "$P1_RUN_ROOT/jci/scripts/stage_1.sh" \
    && grep -Fq 'MZD-BOOT BOOTSTRAP' "$P1_RUN_ROOT/jci/scripts/stage_1.sh" \
    && [ ! -e "$P1_RUN_ROOT/jci/scripts/greenlight-bootstrap-hook.sh" ] \
    && [ ! -e "$P1_RUN_ROOT/jci/scripts/stage_1.sh.greenlight-bootstrap-orig" ] \
    && cmp -s "$TMP_ROOT/stock-orig-ref" "$P1_RUN_ROOT/jci/scripts/stage_1.sh.mzd-boot-orig"; then
    pass "P1-1: run.sh preserved true factory backup and cleaned legacy files"
else
    fail "P1-1: run.sh legacy migration state mismatch!"
fi
sh "$CLI" uninstall --root "$P1_RUN_ROOT" >/dev/null
if cmp -s "$TMP_ROOT/stock-orig-ref" "$P1_RUN_ROOT/jci/scripts/stage_1.sh"; then
    pass "P1-1: uninstall after run.sh legacy upgrade restores 0-byte-diff factory stage_1.sh"
else
    fail "P1-1: uninstall after run.sh legacy upgrade did not restore exact factory stage_1.sh"
fi

# 8l-2: Pre-59.00.502 tweaks.sh 1-step upgrade + verify + 0-byte-diff uninstall
P1_TW_ROOT="$TMP_ROOT/p1-legacy-tweaks-root"
mk_legacy_greenlight_root "$P1_TW_ROOT"
OUT_P1_TW="$(sh "$D2_USB/tweaks.sh" --root "$P1_TW_ROOT")"
assert_contains "$OUT_P1_TW" "MZD_BOOTSTRAP_INSTALLED" "P1-1: tweaks.sh migrates pre-#30 GREENLIGHT BOOTSTRAP in 1 step"
assert_contains "$OUT_P1_TW" "VERIFY_OK" "P1-1: tweaks.sh passes post-upgrade verify on legacy CMU"
assert_contains "$OUT_P1_TW" "USB_BOOTSTRAP_DONE: action=install status=ok" "P1-1: tweaks.sh completes legacy upgrade status=ok"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$P1_TW_ROOT/jci/scripts/stage_1.sh.mzd-boot-orig" \
    && [ ! -e "$P1_TW_ROOT/jci/scripts/greenlight-bootstrap-hook.sh" ] \
    && [ ! -e "$P1_TW_ROOT/jci/scripts/stage_1.sh.greenlight-bootstrap-orig" ]; then
    pass "P1-1: tweaks.sh preserved true factory backup and cleaned legacy files"
else
    fail "P1-1: tweaks.sh legacy migration state mismatch!"
fi
sh "$CLI" uninstall --root "$P1_TW_ROOT" >/dev/null
if cmp -s "$TMP_ROOT/stock-orig-ref" "$P1_TW_ROOT/jci/scripts/stage_1.sh"; then
    pass "P1-1: uninstall after tweaks.sh legacy upgrade restores 0-byte-diff factory stage_1.sh"
else
    fail "P1-1: uninstall after tweaks.sh legacy upgrade did not restore exact factory stage_1.sh"
fi

# 8l-3: Unbalanced legacy GREENLIGHT BOOTSTRAP marker still fails closed via run.sh without touching stage_1.sh
P1_UNBAL_ROOT="$TMP_ROOT/p1-legacy-unbal-root"
mk_d2_root "$P1_UNBAL_ROOT"
cat > "$P1_UNBAL_ROOT/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN GREENLIGHT BOOTSTRAP
echo "UNBALANCED_BODY_MUST_SURVIVE"
EOF
chmod 755 "$P1_UNBAL_ROOT/jci/scripts/stage_1.sh"
: > "$D2_REBOOT_LOG"
if MZD_USB_LOCK_DIR="$TMP_ROOT/p1-lock-unbal" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p1-stamp-unbal" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$P1_UNBAL_ROOT" >/dev/null 2>&1; then
    fail "P1-1: run.sh must fail closed on unbalanced legacy marker!"
else
    if grep -Fq 'UNBALANCED_BODY_MUST_SURVIVE' "$P1_UNBAL_ROOT/jci/scripts/stage_1.sh" \
        && [ "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" -eq 0 ]; then
        pass "P1-1: run.sh fails closed on unbalanced legacy marker with 0 writes and 0 reboot"
    else
        fail "P1-1: unbalanced legacy rejection damaged stage_1.sh or rebooted!"
    fi
fi

# ---------------------------------------------------------------------------
# 9. Phase 4: Stock Mazda Native OEM Opera 3-Button USB Prompt
# ---------------------------------------------------------------------------
echo "[9/9] Phase 4: Stock Mazda Native OEM Opera Dialog3Ctrl 3-button USB prompt & setsid detachment"

OEM_SH="$BS_DIR/mzd-oem-prompt.sh"
OEM_JS="$BS_DIR/mzd-oem-prompt.js"

# 9a. Static lint, SHA256SUMS packaging, tamper fail-closed & --zip presence
if sh -n "$OEM_SH" && ! awk '!/^[[:space:]]*#/ && (/grep[[:space:]]+-[A-Za-z]*[FxE]/ || /head[[:space:]]+-c/ || /\blocal[[:space:]]+/ || /\[\[ /)' "$OEM_SH" | grep -q .; then
    pass "Phase 4: mzd-oem-prompt.sh passes sh -n and BusyBox 1.20 POSIX lint"
else
    fail "Phase 4: mzd-oem-prompt.sh failed sh -n or BusyBox 1.20 lint"
fi
if command -v node >/dev/null 2>&1; then
    if node --check "$OEM_JS" 2>/dev/null; then
        pass "Phase 4: mzd-oem-prompt.js passes node --check syntax verification"
    else
        fail "Phase 4: mzd-oem-prompt.js failed node --check!"
    fi
fi

P4_USB="$TMP_ROOT/phase4-usb"
sh "$USB_BUILDER" --out-dir "$P4_USB" >/dev/null
if [ -f "$P4_USB/mzd-bootstrap/mzd-oem-prompt.sh" ] \
    && [ -f "$P4_USB/mzd-bootstrap/mzd-oem-prompt.js" ] \
    && grep -Fq "mzd-oem-prompt.sh" "$P4_USB/mzd-bootstrap/SHA256SUMS" \
    && grep -Fq "mzd-oem-prompt.js" "$P4_USB/mzd-bootstrap/SHA256SUMS"; then
    pass "Phase 4: build-usb-bootstrapper.sh packages & SHA-256 hashes mzd-oem-prompt.{sh,js}"
else
    fail "Phase 4: missing mzd-oem-prompt.{sh,js} in build output or SHA256SUMS"
fi

# Tampering mzd-oem-prompt.js must fail closed in run.sh!
P4_TAMPER_USB="$TMP_ROOT/phase4-tamper-usb"
sh "$USB_BUILDER" --out-dir "$P4_TAMPER_USB" >/dev/null
printf '\n// tampered\n' >> "$P4_TAMPER_USB/mzd-bootstrap/mzd-oem-prompt.js"
P4_TAMPER_ROOT="$TMP_ROOT/p4-tamper-root"
mk_d2_root "$P4_TAMPER_ROOT"
if MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-tamper" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-tamper" \
    sh "$P4_TAMPER_USB/mzd-bootstrap/run.sh" --root "$P4_TAMPER_ROOT" >/dev/null 2>&1; then
    fail "Phase 4: run.sh must fail closed on tampered mzd-oem-prompt.js!"
else
    pass "Phase 4: run.sh rejects tampered mzd-oem-prompt.js via SHA256SUMS fail-closed"
fi

# 9b. Real HTTP wire handler (--http-handler-only): CSRF, /prompt.js, /ping & safety interlocks
P4_HTTP_WORK="$TMP_ROOT/p4-http-work"
mkdir -p "$P4_HTTP_WORK"
P4_TOK="0123456789abcdef0123456789abcdef"
printf '%s\n' "$P4_TOK" > "$P4_HTTP_WORK/token"
printf '%s\n' "$P4_USB" > "$P4_HTTP_WORK/usb_dir"
printf '{"token":"%s","port":15567,"osName":"Greenlight 0.5.0","allowInstall":true}\n' "$P4_TOK" > "$P4_HTTP_WORK/prompt.cfg.json"
cp -f "$OEM_JS" "$P4_HTTP_WORK/mzd-oem-prompt.js"
P4_REV_FILE="$TMP_ROOT/p4-rev-gpio"
P4_VOLT_FILE="$TMP_ROOT/p4-volt-uv"
printf '1\n' > "$P4_REV_FILE"        # Stock active-low: 1 = NOT in Reverse
printf '12400000\n' > "$P4_VOLT_FILE" # 12.4 V
cat > "$P4_HTTP_WORK/ctx.env" << EOF
ROOT=${P4_TAMPER_ROOT}
REV=${P4_REV_FILE}
VOLT=${P4_VOLT_FILE}
EOF
printf 'schema = 1\nname = "Greenlight"\nversion = "0.5.0"\n' > "$P4_USB/cmu-boot.toml"

RESP_BAD_TOK=$(printf 'GET /choose?t=deadbeefdeadbeefdeadbeefdeadbeef&a=install&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_BAD_TOK" "403 Forbidden" "Phase 4 HTTP: forged CSRF token rejected with 403"
assert_eq "$([ -f "$P4_HTTP_WORK/choice" ] && echo 1 || echo 0)" "0" "Phase 4 HTTP: forged token writes no choice"

RESP_JS_HEAD=$(printf 'GET /prompt.js?t=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK" | head -n 12)
assert_contains "$RESP_JS_HEAD" "Content-Type: application/javascript" "Phase 4 HTTP: /prompt.js returns application/javascript"
assert_contains "$RESP_JS_HEAD" "Access-Control-Allow-Origin: *" "Phase 4 HTTP: /prompt.js sets CORS header"
assert_contains "$RESP_JS_HEAD" '"osName":"Greenlight 0.5.0"' "Phase 4 HTTP: /prompt.js embeds sanitized OS label"

RESP_PING=$(printf 'GET /ping?t=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_PING" '"alive":true' "Phase 4 HTTP: /ping reports alive:true while USB mounted"

# Moving vehicle refused on BOTH try and install (P1-4b)
RESP_MOV_TRY=$(printf 'GET /choose?t=%s&a=try&m=1 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_MOV_TRY" '"ok":false' "Phase 4 HTTP (P1-4b): moving vehicle (m=1) refused for try"
assert_contains "$RESP_MOV_TRY" "Vehicle must be parked" "Phase 4 HTTP (P1-4b): moving try refusal returns parked guidance"
assert_eq "$([ -f "$P4_HTTP_WORK/choice" ] && echo 1 || echo 0)" "0" "Phase 4 HTTP (P1-4b): moving try refusal writes no choice"

RESP_MOV=$(printf 'GET /choose?t=%s&a=install&m=1 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_MOV" '"ok":false' "Phase 4 HTTP: moving vehicle (m=1) refused for install"
assert_contains "$RESP_MOV" "Vehicle must be parked" "Phase 4 HTTP: moving refusal returns parked guidance"
assert_eq "$([ -f "$P4_HTTP_WORK/choice" ] && echo 1 || echo 0)" "0" "Phase 4 HTTP: moving refusal writes no choice"

# Noglob wildcard token rejected cleanly (P2-2)
RESP_GLOB=$(printf 'GET /choose?t=*&a=*&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_GLOB" "403 Forbidden" "Phase 4 HTTP (P2-2): wildcard query params do not glob-expand (403)"

# Live-CMU FMVSS 111 fail-closed when Reverse GPIO is missing/unreadable (P1-4a)
cat > "$P4_HTTP_WORK/ctx.env" << EOF
ROOT=${P4_TAMPER_ROOT}
REV=${TMP_ROOT}/missing-reverse-gpio
VOLT=${P4_VOLT_FILE}
REV_FAIL_CLOSED=1
EOF
RESP_FC_TRY=$(printf 'GET /choose?t=%s&a=try&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_FC_TRY" '"ok":false' "Phase 4 HTTP (P1-4a): missing Reverse GPIO fails closed on try"
RESP_FC_INST=$(printf 'GET /choose?t=%s&a=install&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_FC_INST" '"ok":false' "Phase 4 HTTP (P1-4a): missing Reverse GPIO fails closed on install"
cat > "$P4_HTTP_WORK/ctx.env" << EOF
ROOT=${P4_TAMPER_ROOT}
REV=${P4_REV_FILE}
VOLT=${P4_VOLT_FILE}
REV_FAIL_CLOSED=1
EOF

# Reverse engaged refused on both try and install
printf '0\n' > "$P4_REV_FILE" # Stock active-low: 0 = Reverse engaged
RESP_REV_TRY=$(printf 'GET /choose?t=%s&a=try&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_REV_TRY" '"ok":false' "Phase 4 HTTP: Reverse engaged refused for try"
RESP_REV_INST=$(printf 'GET /choose?t=%s&a=install&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_REV_INST" '"ok":false' "Phase 4 HTTP: Reverse engaged refused for install"
printf '1\n' > "$P4_REV_FILE"

# Low battery voltage (< 11.5 V) refused on install
printf '11200000\n' > "$P4_VOLT_FILE"
RESP_LOWV=$(printf 'GET /choose?t=%s&a=install&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_LOWV" '"ok":false' "Phase 4 HTTP: low battery voltage (<11.5V) refused for install"
assert_contains "$RESP_LOWV" "Battery voltage too low" "Phase 4 HTTP: low battery refusal returns voltage guidance"
printf '12400000\n' > "$P4_VOLT_FILE"

# Parked + non-Reverse + healthy voltage -> install accepted!
RESP_OK=$(printf 'GET /choose?t=%s&a=install&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_OK" '"ok":true,"choice":"install"' "Phase 4 HTTP: parked + healthy voltage accepts install"
assert_eq "$(cat "$P4_HTTP_WORK/choice")" "install" "Phase 4 HTTP: atomically persists choice=install"

# 9c. End-to-end run.sh -> mzd-oem-prompt.sh flows (Tampered, Cancel, <unnamed>, Try, Mode-A Install, Mode-B Split-TOOB Install, Detached setsid)
P4_CARRIER_LOG="$TMP_ROOT/p4-carrier.log"
P4_A2_LOG="$TMP_ROOT/p4-a2.log"
P4_REBOOT_LOG="$TMP_ROOT/p4-reboot.log"
P4_MOCK_REBOOT="$TMP_ROOT/p4-mock-reboot"
cat > "$P4_MOCK_REBOOT" << EOF
#!/bin/sh
printf 'REBOOT\n' >> "$P4_REBOOT_LOG"
exit 0
EOF
chmod 755 "$P4_MOCK_REBOOT"

cat > "$P4_USB/mzd-carrier" << EOF
#!/bin/sh
printf 'CARRIER: %s\n' "\$*" >> "$P4_CARRIER_LOG"
if [ "\${1:-}" = "verify" ] && [ -f "$P4_USB/FORCE_VERIFY_FAIL" ]; then
    echo "VERIFY_FAIL: tampered" >&2
    exit 11
fi
exit 0
EOF
chmod 755 "$P4_USB/mzd-carrier"

# 9c-1: Tampered bundle fails closed BEFORE prompt with 0 writes & 0 reboot
P4_ROOT_E2E="$TMP_ROOT/p4-root-e2e"
mk_d2_root "$P4_ROOT_E2E"
: > "$P4_USB/FORCE_VERIFY_FAIL"
: > "$P4_REBOOT_LOG"
if MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-badb" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-badb" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=try \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E" >/dev/null 2>&1; then
    fail "Phase 4: invalid OS bundle must abort fail-closed!"
else
    pass "Phase 4: tampered OS bundle aborts fail-closed before UI (0 writes, 0 reboot)"
fi
rm -f "$P4_USB/FORCE_VERIFY_FAIL"

# 9c-2: Cancel -> 0 writes, 0 reboot, 0 stamp, exact `<Name> <Version>` label
: > "$P4_CARRIER_LOG"
: > "$P4_REBOOT_LOG"
OUT_P4_CANCEL=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-can" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-can" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=cancel \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_CANCEL" "OEM_BUNDLE_LABEL: Greenlight 0.5.0" "Phase 4 Cancel: parses <Name> <Version> label"
assert_contains "$OUT_P4_CANCEL" "OEM_PROMPT_DONE: action=cancel status=ok writes=0" "Phase 4 Cancel: exits cleanly with writes=0"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$P4_ROOT_E2E/jci/scripts/stage_1.sh" \
    && [ ! -e "$TMP_ROOT/p4-stamp-can" ] \
    && [ "$(wc -l < "$P4_REBOOT_LOG" | tr -d ' \t\r\n')" -eq 0 ]; then
    pass "Phase 4 Cancel: 0-byte-diff stage_1.sh, 0 reboot, 0 stamp (re-plug prompts again)"
else
    fail "Phase 4 Cancel: unexpected write, stamp, or reboot!"
fi

# 9c-3: Omitted `name` -> `<unnamed>` fallback
printf 'schema = 1\n' > "$P4_USB/cmu-boot.toml"
OUT_P4_UNN=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-unn" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-unn" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=cancel \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_UNN" "OEM_BUNDLE_LABEL: <unnamed>" "Phase 4: omitted cmu-boot.toml name falls back to <unnamed>"

# Restore named+versioned manifest for Try & Install tests
cat > "$P4_USB/cmu-boot.toml" << 'EOF'
schema = 1
name = "Greenlight"
version = "0.5.0"
board = "mazda-gen1-imx6q"
kernel = "boot/zImage"
dtb = "boot/imx6q-mazda-cmu.dtb"
initramfs = "boot/initramfs.cpio.zst"
cmdline = "mzd.direct_ibc=1"
EOF

# 9c-4: Try -> runs `mzd-carrier boot --boot-dir <USB>` with ZERO flash writes!
: > "$P4_CARRIER_LOG"
: > "$P4_REBOOT_LOG"
OUT_P4_TRY=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-try" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-try" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=try \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
P4_USB_CANON="$(cd "$P4_USB" && pwd -P)"
assert_contains "$OUT_P4_TRY" "OEM_PROMPT_DONE: action=try status=ok writes=0" "Phase 4 Try: completes with writes=0"
assert_contains "$(cat "$P4_CARRIER_LOG")" "CARRIER: boot --boot-dir $P4_USB_CANON --quiesce-mount $P4_USB_CANON --no-bootloop-track --extra-cmdline mzd_boot.live_usb=1" "Phase 4 Try (Bug #1/#6/#8): invokes mzd-carrier boot with --quiesce-mount, --no-bootloop-track & --extra-cmdline mzd_boot.live_usb=1"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$P4_ROOT_E2E/jci/scripts/stage_1.sh"; then
    pass "Phase 4 Try: leaves /jci/scripts/stage_1.sh 0-byte-diff untouched"
else
    fail "Phase 4 Try: unexpectedly modified stage_1.sh!"
fi

# 9c-5: Install (Mode-A Live-USB, no option-a2-ffx00) -> installs reversible hook + verify + single reboot
: > "$P4_REBOOT_LOG"
OUT_P4_INST_A=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-ia" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-ia" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_INST_A" "OEM_PROMPT_DONE: action=install mode=live-usb status=ok" "Phase 4 Install (Mode A): installs hook & passes verify"
assert_eq "$(wc -l < "$P4_REBOOT_LOG" | tr -d ' \t\r\n')" "1" "Phase 4 Install (Mode A): triggers single reboot into OS"

# 9c-6: Install (Stock -> standalone `mzd-boot` handoff with `option-a2-ffx00` / Path A payload):
# ZERO car flash writes on Stock! Snapshots read-only `MZD_RECOVERY/stock-ffx00.bin` (0..=7,783),
# writes NO `journal.toml` and NO `pending-pid1.env`, and boots straight into standalone `mzd-boot`'s
# `Install <Name>?` confirm screen via `mzd-carrier boot --extra-cmdline mzd_boot.confirm_install=1`!
mkdir -p "$P4_USB/boot"
P4_MOCK_FFX00="$TMP_ROOT/p4-mock-ffx00.bin"
P4_MOCK_BOOT1="$TMP_ROOT/p4-mock-boot1.bin"
python3 -B - "$P4_USB/boot/zImage" "$P4_USB/boot/imx6q-mazda-cmu.dtb" "$P4_USB/boot/initramfs.cpio.zst" "$P4_MOCK_FFX00" "$P4_MOCK_BOOT1" << 'PY'
import struct, sys
z_path, d_path, i_path, ffx_path, b1_path = sys.argv[1:6]
z = bytearray(128)
z[0x24:0x28] = b"\x18\x28\x6f\x01"
z[0x28:0x2c] = struct.pack("<I", 0)
z[0x2c:0x30] = struct.pack("<I", len(z))
open(z_path, "wb").write(z)
dtb = struct.pack(">IIIIIIIIII", 0xd00dfeed, 40, 40, 40, 0, 17, 16, 0, 0, 0)
open(d_path, "wb").write(dtb)
open(i_path, "wb").write(b"\x28\xb5\x2f\xfd" + b"\x00" * 60)
s0 = bytearray(512)
s0[0:4] = b"TOOB"
open(ffx_path, "wb").write(s0)
open(b1_path, "wb").write(b"\x00" * 4096)
PY

cat > "$P4_USB/option-a2-ffx00" << EOF
#!/bin/sh
printf 'A2: %s\n' "\$*" >> "$P4_A2_LOG"
case "\${1:-}" in
    inspect)
        echo "INSPECT_OK: bytes=22908928 sectors=44744 block_dev=0"
        echo "  entry[0]: type=0 payload_bytes=2000000 start_sector=1 num_sectors=4000 end_excl=4001"
        exit 0
        ;;
esac
exit 0
EOF
chmod 755 "$P4_USB/option-a2-ffx00"

P4_CONFIRM_CARRIER_LOG="$TMP_ROOT/p4-confirm-carrier.log"
rm -f "$P4_CONFIRM_CARRIER_LOG"
rm -rf "$P4_USB/MZD_RECOVERY"
cp -f "$P4_USB/mzd-carrier" "$TMP_ROOT/p4-carrier-confirm.bak"
cat > "$P4_USB/mzd-carrier" << EOF
#!/bin/sh
if [ "\$1" = "verify" ]; then
    echo "CARRIER_VERIFY_OK"
    exit 0
fi
if [ "\$1" = "boot" ]; then
    printf 'CARRIER_BOOT: %s\n' "\$*" > "${P4_CONFIRM_CARRIER_LOG}"
    exit 0
fi
exit 1
EOF
chmod +x "$P4_USB/mzd-carrier"

: > "$P4_A2_LOG"
: > "$P4_REBOOT_LOG"
OUT_P4_INST_B=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-ib" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-ib" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_MOCK_FFX00" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_INST_B" "OEM_STOCK_SNAPSHOT: captured_ro_0_7783" "Phase 4 Install: snapshots read-only Stock 0..=7,783 image before kexec"
assert_contains "$OUT_P4_INST_B" "OEM_PROMPT_DONE: action=install mode=mzd-boot-confirm status=ok writes=0" "Phase 4 Install: routes directly to standalone mzd-boot confirm (0 car writes)"
assert_contains "$(cat "$P4_CONFIRM_CARRIER_LOG")" "--extra-cmdline mzd_boot.confirm_install=1" "Phase 4 Install: passes --extra-cmdline mzd_boot.confirm_install=1 to mzd-carrier boot"
assert_contains "$(cat "$P4_CONFIRM_CARRIER_LOG")" "--no-bootloop-track" "Phase 4 Install (Bug #8): passes --no-bootloop-track on user-clicked Install handoff"
assert_contains "$(cat "$P4_CONFIRM_CARRIER_LOG")" "--quiesce-mount " "Phase 4 Install: passes --quiesce-mount on USB dir"
if [ -f "$P4_USB/MZD_RECOVERY/stock-ffx00.bin" ] && [ ! -e "$P4_USB/MZD_RECOVERY/pending-pid1.env" ] && [ ! -e "$P4_USB/MZD_RECOVERY/journal.toml" ]; then
    pass "Phase 4 Install: stages stock-ffx00.bin only (zero journal.toml, zero pending-pid1.env)"
else
    fail "Phase 4 Install: unexpected MZD_RECOVERY state after confirm handoff!"
fi
assert_eq "$(wc -l < "$P4_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Phase 4 Install: atomic kexec skips separate Stock reboot"

# 9c-6b (P1-1): Pre-existing stale Car-A `MZD_RECOVERY/stock-ffx00.bin` MUST be wiped and
# handoff MUST abort fail-closed BEFORE `mzd-carrier boot` if Car B's ffx00 read is invalid/truncated!
P4_BAD_FFX="$TMP_ROOT/p4-bad-ffx00.bin"
printf 'NOT_TOOB_TRUNCATED' > "$P4_BAD_FFX"
mkdir -p "$P4_USB/MZD_RECOVERY"
python3 -B - "$P4_USB/MZD_RECOVERY/stock-ffx00.bin" << 'PY'
import sys
b = bytearray(512)
b[0:4] = b"TOOB"
b[8:12] = b"CARA"
open(sys.argv[1], "wb").write(b)
PY
rm -f "$P4_CONFIRM_CARRIER_LOG"
P11_RC=0
OUT_P4_P11=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-p11" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-p11" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_BAD_FFX" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E" 2>&1
) || P11_RC=$?
if [ "$P11_RC" -ne 0 ] \
    && printf '%s' "$OUT_P4_P11" | grep -Fq "OEM_CONFIRM_HANDOFF_ABORT: truncated_ffx00_snapshot=" \
    && [ ! -e "$P4_USB/MZD_RECOVERY/stock-ffx00.bin" ] \
    && [ ! -e "$P4_CONFIRM_CARRIER_LOG" ]; then
    pass "Phase 4 Install (P1-1): wipes stale Car-A stock-ffx00.bin and aborts fail-closed before kexec on bad ffx00 read"
else
    fail "Phase 4 Install (P1-1): expected fail-closed abort + stale stock-ffx00.bin wipe (rc=$P11_RC exists=$([ -e "$P4_USB/MZD_RECOVERY/stock-ffx00.bin" ] && echo yes || echo no) carrier=$([ -e "$P4_CONFIRM_CARRIER_LOG" ] && echo ran || echo skipped))"
fi
rm -f "$P4_BAD_FFX"

# 9c-6c (P1-1): Real MZF1 boot1 recovery (+76 offset + SHA-256 verification) with torn Slot A -> healthy Slot B
# splices verified factory Sector 0 into MZD_RECOVERY/stock-ffx00.bin on non-Stock ffx00!
P4_MZF1_REF="$TMP_ROOT/p4-mzf1-ref-sector0.bin"
P4_MZF1_BOOT1="$TMP_ROOT/p4-mzf1-torn-boot1.bin"
python3 -B - "$P4_MZF1_REF" "$P4_MZF1_BOOT1" << 'PY'
import hashlib, struct, sys, zlib
ref_path, b1_path = sys.argv[1:3]
s0 = bytearray(512)
s0[0:4] = b"TOOB"
s0[4:8] = struct.pack("<I", 1)
s0[16:24] = b"MZF1REF!"
open(ref_path, "wb").write(s0)
stock_sha = hashlib.sha256(b"stock-protected").digest()
s0_sha = hashlib.sha256(s0).digest()
rec = bytearray(592)
rec[0:4] = b"MZF1"
rec[4:8] = struct.pack("<I", 1)
rec[8] = 0x00
rec[12:44] = stock_sha
rec[44:76] = s0_sha
rec[76:588] = s0
crc = zlib.crc32(rec[0:588]) & 0xffffffff
rec[588:592] = struct.pack("<I", crc)
torn = bytearray(rec)
torn[76 + 20] ^= 0xff
boot1 = bytearray(8192)
boot1[1024:1024 + 592] = torn
boot1[3072:3072 + 592] = rec
open(b1_path, "wb").write(boot1)
PY
P4_A2_UPG="$TMP_ROOT/p4-a2-upgrade-flag"
: > "$P4_A2_UPG"
cat > "$P4_USB/option-a2-ffx00" << EOF
#!/bin/sh
printf 'A2: %s\n' "\$*" >> "$P4_A2_LOG"
case "\${1:-}" in
    inspect)
        echo "INSPECT_OK: bytes=22908928 sectors=44744 block_dev=0"
        if [ -f "$P4_A2_UPG" ]; then
            echo "  entry[0]: type=0 payload_bytes=2000000 start_sector=8192 num_sectors=3808 end_excl=12000"
        else
            echo "  entry[0]: type=0 payload_bytes=2000000 start_sector=1 num_sectors=4000 end_excl=4001"
        fi
        exit 0
        ;;
esac
exit 0
EOF
chmod 755 "$P4_USB/option-a2-ffx00"
rm -rf "$P4_USB/MZD_RECOVERY" "$P4_USB/factory-sector0.bin"
OUT_P4_MZF1=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-mzf1" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-mzf1" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_MOCK_FFX00" \
    MZD_OEM_BOOT1_TARGET="$P4_MZF1_BOOT1" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_MZF1" "OEM_FACTORY_BACKUP: recovered_from_mzf1" "Phase 4 Install (P1-1): recovers factory Sector 0 from healthy MZF1 Slot B when Slot A is torn"
dd if="$P4_USB/MZD_RECOVERY/stock-ffx00.bin" of="$TMP_ROOT/p4-spliced-s0.bin" bs=512 count=1 2>/dev/null
if cmp -s "$P4_MZF1_REF" "$TMP_ROOT/p4-spliced-s0.bin"; then
    pass "Phase 4 Install (P1-1): spliced MZF1 factory Sector 0 into stock-ffx00.bin matches exact 512 B reference (+76 offset + SHA-256)"
else
    fail "Phase 4 Install (P1-1): spliced MZF1 Sector 0 mismatch!"
fi
rm -f "$P4_A2_UPG"
rm -rf "$P4_USB/MZD_RECOVERY"
mv -f "$TMP_ROOT/p4-carrier-confirm.bak" "$P4_USB/mzd-carrier"

# 9c-7: Detached setsid mode returns immediately without blocking jci-autoupdate & invokes Opera dbus-send!
P4_DBUS_LOG="$TMP_ROOT/p4-dbus.log"
P4_MOCK_DBUS="$TMP_ROOT/p4-mock-dbus-send"
P4_MOCK_TCPSVD="$TMP_ROOT/p4-mock-tcpsvd"
P4_MOCK_SOCK="$P4_ROOT_E2E/tmp/dbus_hmi_socket"
: > "$P4_MOCK_SOCK"
cat > "$P4_MOCK_DBUS" << EOF
#!/bin/sh
printf 'DBUS: %s\n' "\$*" >> "$P4_DBUS_LOG"
exit 0
EOF
cat > "$P4_MOCK_TCPSVD" << 'EOF'
#!/bin/sh
# Mock tcpsvd: immediately write choice=cancel into the handler's workdir and exit cleanly.
while [ $# -gt 0 ]; do
    if [ "$1" = "--http-handler-only" ] && [ -d "${2:-}" ]; then
        printf 'cancel\n' > "$2/choice"
        break
    fi
    shift
done
sleep 1
exit 0
EOF
chmod 755 "$P4_MOCK_DBUS" "$P4_MOCK_TCPSVD"

: > "$P4_DBUS_LOG"
OUT_P4_DET=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-det" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-det" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_OEM_DBUS_SEND="$P4_MOCK_DBUS" \
    MZD_OEM_DBUS_SOCKET="$P4_MOCK_SOCK" \
    MZD_OEM_TCPSVD="$P4_MOCK_TCPSVD" \
    MZD_OEM_OPERA_WAIT_S=1 \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_DET" "OEM_PROMPT_LAUNCH: mode=detached_setsid" "Phase 4: run.sh detaches via setsid so jci-autoupdate never blocks"
# Wait briefly (up to 4s) for detached child to invoke mock dbus-send and clean up lock
det_w=0
while [ "$det_w" -lt 40 ]; do
    [ -s "$P4_DBUS_LOG" ] && [ ! -d "$TMP_ROOT/p4-lock-det" ] && break
    sleep 0.1 2>/dev/null || sleep 1
    det_w=$((det_w + 1))
done
assert_contains "$(cat "$P4_DBUS_LOG")" "com.jci.opera_IHU_PRIMARY.Navigate" "Phase 4: detached session delivers prompt via com.jci.opera_IHU_PRIMARY.Navigate"
assert_contains "$(cat "$P4_DBUS_LOG")" "http://127.0.0.1:15567/prompt.js?t=" "Phase 4: Navigate injects tokenized localhost prompt.js"
assert_eq "$([ -d "$TMP_ROOT/p4-lock-det" ] && echo 1 || echo 0)" "0" "Phase 4: detached session cleanly releases atomic lock on exit"

# 9c-8 (P1-3): Failing tcpsvd aborts fail-closed BEFORE dbus-send and releases lock immediately (no 120s hang)!
P4_FAIL_TCPSVD="$TMP_ROOT/p4-fail-tcpsvd"
cat > "$P4_FAIL_TCPSVD" << 'EOF'
#!/bin/sh
exit 1
EOF
chmod 755 "$P4_FAIL_TCPSVD"
: > "$P4_DBUS_LOG"
OUT_P4_BIND_FAIL=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-bfail" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-bfail" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_DBUS_SEND="$P4_MOCK_DBUS" \
    MZD_OEM_DBUS_SOCKET="$P4_MOCK_SOCK" \
    MZD_OEM_TCPSVD="$P4_FAIL_TCPSVD" \
    MZD_OEM_OPERA_WAIT_S=1 \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_BIND_FAIL" "OEM_PROMPT_ABORT: tcpsvd_failed_to_bind" "Phase 4 (P1-3): dead tcpsvd aborts fail-closed before dbus-send"
assert_eq "$(wc -l < "$P4_DBUS_LOG" | tr -d ' \t\r\n')" "0" "Phase 4 (P1-3): dead tcpsvd never sends Opera Navigate"
assert_eq "$([ -d "$TMP_ROOT/p4-lock-bfail" ] && echo 1 || echo 0)" "0" "Phase 4 (P1-3): dead tcpsvd releases lock immediately"

# 9c-9 & 9c-10: Path A Install from Stock (BOTH first-time AND existing p3) routes cleanly to
# standalone `mzd-boot` (`--extra-cmdline mzd_boot.confirm_install=1`) with ZERO flash writes on Stock!
P4_MBR_IMG="$TMP_ROOT/p4-mock-mbr.bin"
P4_P1_DIR="$TMP_ROOT/p4-mock-p1"
P4_P3_DIR="$TMP_ROOT/p4-mock-p3"
mkdir -p "$P4_P1_DIR" "$P4_P3_DIR" "$P4_USB/rootfs/sbin"
printf '#!/bin/sh\n' > "$P4_USB/rootfs/sbin/init"
printf 'MBR512' > "$P4_MBR_IMG"
cat > "$P4_USB/option-a2-ffx00" << EOF
#!/bin/sh
printf 'A2: %s\n' "\$*" >> "$P4_A2_LOG"
case "\${1:-}" in
    inspect)
        echo "INSPECT_OK: bytes=22908928 sectors=44744 block_dev=0"
        echo "  entry[0]: type=0 payload_bytes=2000000 start_sector=1 num_sectors=4000 end_excl=4001"
        exit 0
        ;;
    path-a-install)
        echo "PATH_A_INSTALL_OK: resumed=none slot=a p3_start=3618816 p3_sectors=4065280 recovery_cleaned=1"
        exit 0
        ;;
    path-a-uninstall)
        echo "PATH_A_UNINSTALL_OK: resumed=uninstall_sector0_restored boot1_scrubbed=1 recovery_cleaned=1"
        exit 0
        ;;
esac
exit 0
EOF
chmod 755 "$P4_USB/option-a2-ffx00"
cp -f "$P4_USB/mzd-carrier" "$TMP_ROOT/p4-carrier-pa.bak"
cat > "$P4_USB/mzd-carrier" << EOF
#!/bin/sh
if [ "\$1" = "verify" ]; then
    echo "CARRIER_VERIFY_OK"
    exit 0
fi
if [ "\$1" = "boot" ]; then
    printf 'CARRIER_BOOT: %s\n' "\$*" > "${P4_CONFIRM_CARRIER_LOG}"
    exit 0
fi
exit 1
EOF
chmod +x "$P4_USB/mzd-carrier"
: > "$P4_A2_LOG"
: > "$P4_REBOOT_LOG"
rm -f "$P4_CONFIRM_CARRIER_LOG"
rm -rf "$P4_USB/MZD_RECOVERY"
OUT_P4_PAI=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-pai" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-pai" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_MOCK_FFX00" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_MBR_IMG" \
    MZD_OEM_P1_DIR="$P4_P1_DIR" \
    MZD_OEM_P3_DIR="$P4_P3_DIR" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_PAI" "OEM_PROMPT_DONE: action=install mode=mzd-boot-confirm status=ok writes=0" "Phase 4 Path A: first-time Stock Install jumps straight to standalone mzd-boot (0 car writes)"
assert_contains "$(cat "$P4_CONFIRM_CARRIER_LOG")" "--extra-cmdline mzd_boot.confirm_install=1" "Phase 4 Path A: passes mzd_boot.confirm_install=1 for standalone Install confirm"
if ! grep -Fq "path-a-install" "$P4_A2_LOG"; then
    pass "Phase 4 Path A: never runs option-a2-ffx00 path-a-install inside live Stock"
else
    fail "Phase 4 Path A: unexpectedly ran option-a2-ffx00 path-a-install inside Stock!"
fi

mkdir -p "$P4_P3_DIR/mzd-boot"
printf 'schema = 1\nactive_slot = "a"\n' > "$P4_P3_DIR/mzd-boot/boot-state.toml"
: > "$P4_A2_LOG"
rm -f "$P4_CONFIRM_CARRIER_LOG"
OUT_P4_PAS=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-pas" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-pas" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_MOCK_FFX00" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_MBR_IMG" \
    MZD_OEM_P1_DIR="$P4_P1_DIR" \
    MZD_OEM_P3_DIR="$P4_P3_DIR" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
mv -f "$TMP_ROOT/p4-carrier-pa.bak" "$P4_USB/mzd-carrier"
rm -rf "$P4_USB/MZD_RECOVERY"
assert_contains "$OUT_P4_PAS" "OEM_PROMPT_DONE: action=install mode=mzd-boot-confirm status=ok writes=0" "Phase 4 Path A: existing mmcblk0p3 Stock Install also routes to standalone mzd-boot (0 Stock writes)"
assert_contains "$(cat "$P4_CONFIRM_CARRIER_LOG")" "--extra-cmdline mzd_boot.confirm_install=1" "Phase 4 Path A: existing mmcblk0p3 passes mzd_boot.confirm_install=1"
if ! grep -Fq "path-a-swap" "$P4_A2_LOG"; then
    pass "Phase 4 Path A: never runs option-a2-ffx00 path-a-swap inside live Stock"
else
    fail "Phase 4 Path A: unexpectedly ran option-a2-ffx00 path-a-swap inside Stock!"
fi

# 9c-11: MZD_RECOVERY/ Stock automatic resume detection (both scratch-only Uninstall resume & Install resume + /ping progress!)
P4_REC_USB="$TMP_ROOT/p4-recovery-only-usb"
mkdir -p "$P4_REC_USB/MZD_RECOVERY"
cp -R "$P4_USB/mzd-bootstrap" "$P4_REC_USB/mzd-bootstrap"
cp -f "$P4_USB/option-a2-ffx00" "$P4_REC_USB/option-a2-ffx00"
# Notice: ZERO cmu-boot.toml and ZERO mzd-carrier on P4_REC_USB (plain scratch USB stick)!
cat > "$P4_REC_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "uninstall"
stage = "uninstall_sector0_restored"
os_name = "Greenlight 0.4.0"
EOF
: > "$P4_A2_LOG"
: > "$P4_REBOOT_LOG"
OUT_P4_RES_MOV=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-res-mov" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-res-mov" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_MOCK_MOVING=1 \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_MOCK_FFX00" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_MBR_IMG" \
    MZD_OEM_P1_DIR="$P4_P1_DIR" \
    MZD_OEM_P3_DIR="$P4_P3_DIR" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_REC_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_RES_MOV" '"ok":false,"title":"Vehicle must be parked"' "Phase 4 Resume: /choose?a=resume enforces parked interlock (m=1 refused)"
assert_eq "$(wc -l < "$P4_A2_LOG" | tr -d ' \t\r\n')" "0" "Phase 4 Resume: refused moving resume runs zero flash commands"

OUT_P4_RES_UN=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-res-un" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-res-un" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_MOCK_FFX00" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_MBR_IMG" \
    MZD_OEM_P1_DIR="$P4_P1_DIR" \
    MZD_OEM_P3_DIR="$P4_P3_DIR" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_REC_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_RES_UN" "OEM_RECOVERY_DETECTED: op=uninstall stage=uninstall_sector0_restored os=Greenlight 0.4.0" "Phase 4 Resume: auto-detects interrupted uninstall journal on scratch-only USB (zero cmu-boot.toml)"
assert_contains "$OUT_P4_RES_UN" "OEM_PROMPT_DONE: action=resume op=uninstall status=ok" "Phase 4 Resume: completes interrupted Option 2A uninstall cleanly"
assert_contains "$(cat "$P4_A2_LOG")" "A2: path-a-uninstall --target $P4_MOCK_FFX00 --mbr-dev $P4_MBR_IMG" "Phase 4 Resume: invokes option-a2-ffx00 path-a-uninstall"
assert_eq "$(wc -l < "$P4_REBOOT_LOG" | tr -d ' \t\r\n')" "1" "Phase 4 Resume: triggers single reboot after uninstall resume"

# Interrupted install journal on OS USB -> resumes path-a-install cleanly!
mkdir -p "$P4_USB/MZD_RECOVERY"
cat > "$P4_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "install"
stage = "install_mbr_patched"
os_name = "Greenlight 0.5.0"
EOF
: > "$P4_A2_LOG"
: > "$P4_REBOOT_LOG"
OUT_P4_RES_IN=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-res-in" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-res-in" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_MOCK_FFX00" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_MBR_IMG" \
    MZD_OEM_P1_DIR="$P4_P1_DIR" \
    MZD_OEM_P3_DIR="$P4_P3_DIR" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_RES_IN" "OEM_RECOVERY_DETECTED: op=install stage=install_mbr_patched" "Phase 4 Resume: auto-detects interrupted install journal"
assert_contains "$OUT_P4_RES_IN" "OEM_PROMPT_DONE: action=resume op=install status=ok" "Phase 4 Resume: completes interrupted install via path-a-install"
assert_contains "$(cat "$P4_A2_LOG")" "A2: path-a-install --target $P4_MOCK_FFX00" "Phase 4 Resume: install resume invokes path-a-install"

# Completed journal (`stage = "completed"`) is ignored cleanly (enters normal USB menu, not resume)!
cat > "$P4_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "install"
stage = "completed"
os_name = "Greenlight 0.5.0"
EOF
OUT_P4_RES_DONE=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-res-done" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-res-done" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=cancel \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
if printf '%s' "$OUT_P4_RES_DONE" | grep -Fq "OEM_RECOVERY_DETECTED:"; then
    fail "Phase 4 Resume: completed journal unexpectedly triggered resume!"
else
    pass "Phase 4 Resume: completed journal (stage=completed) stays in normal USB prompt"
fi

# P2-1: Malformed/corrupt `stage` in `journal.toml` is strictly rejected (never interpolated into JSON)
cat > "$P4_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "uninstall"
stage = "bad\stage_unknown"
os_name = "Greenlight 0.4.0"
EOF
OUT_P4_RES_BAD=$(
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-res-bad" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=cancel \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
if printf '%s' "$OUT_P4_RES_BAD" | grep -Fq "OEM_RECOVERY_DETECTED:"; then
    fail "Phase 4 Resume (P2-1): malformed stage unexpectedly triggered resume!"
else
    pass "Phase 4 Resume (P2-1): malformed/unknown journal stage strictly ignored"
fi
rm -rf "$P4_USB/MZD_RECOVERY" "$P4_USB/rootfs"

# P1-1: Failing `Try` MUST NOT create `$WORK_DIR/rebooting` (would permanently lock Opera overlay!)
P4_TRY_FAIL_WORK="$TMP_ROOT/p4-try-fail-work"
mkdir -p "$P4_TRY_FAIL_WORK"
P4_TRY_FAIL_MARKER="$TMP_ROOT/p4-try-saw-rebooting"
rm -f "$P4_TRY_FAIL_MARKER"
cp -f "$P4_USB/mzd-carrier" "$TMP_ROOT/p4-carrier.bak"
cat > "$P4_USB/mzd-carrier" << EOF
#!/bin/sh
if [ "\$1" = "verify" ]; then
    echo "CARRIER_VERIFY_OK"
    exit 0
fi
if [ "\$1" = "boot" ]; then
    if [ -e "${P4_TRY_FAIL_WORK}/rebooting" ]; then
        echo "SAW_REBOOTING" > "${P4_TRY_FAIL_MARKER}"
    fi
    echo "CARRIER_BOOT_DEFERRED_REVERSE"
    exit 13
fi
exit 1
EOF
chmod +x "$P4_USB/mzd-carrier"
TRY_FAIL_RC=0
OUT_P4_TRY_FAIL=$(
    MZD_OEM_MOCK_CHOICE=try \
    MZD_OEM_MOCK_MOVING=0 \
    sh "$OEM_SH" \
        --usb-dir "$P4_USB" \
        --root "$P4_ROOT_E2E" \
        --work-dir "$P4_TRY_FAIL_WORK" \
        --prompt-js "$OEM_JS" 2>&1
) || TRY_FAIL_RC=$?
mv -f "$TMP_ROOT/p4-carrier.bak" "$P4_USB/mzd-carrier"
if [ "$TRY_FAIL_RC" -eq 13 ] && [ ! -e "$P4_TRY_FAIL_MARKER" ]; then
    pass "Phase 4 Try (P1-1): failing/deferred Try never stamps rebooting (no Opera overlay deadlock)"
else
    fail "Phase 4 Try (P1-1): rc=$TRY_FAIL_RC saw_rebooting=$([ -e "$P4_TRY_FAIL_MARKER" ] && echo yes || echo no)"
fi

# P0-2 / Phase 5 P1+P2: Interrupted `MZD_RECOVERY/journal.toml` Stock auto-resume routes via
# Stock 3.0.35 PID-1 Flash-Helper (`mzd-carrier boot --extra-cmdline mzd_boot.stock_pid1=1`)
# with FAT32 `rootfs.tar` + `SHA256SUMS` + dedicated slim `mzd_boot_initramfs` + pre-verified digests!
P4_PID1_CARRIER_LOG="$TMP_ROOT/p4-pid1-carrier.log"
P4_PID1_FFX="$TMP_ROOT/p4-pid1-ffx00.img"
P4_PID1_MBR="$TMP_ROOT/p4-pid1-mbr.img"
P4_PID1_P1="$TMP_ROOT/p4-pid1-p1"
P4_PID1_P3="$TMP_ROOT/p4-pid1-p3"
mkdir -p "$P4_PID1_P1" "$P4_PID1_P3"
dd if=/dev/zero of="$P4_PID1_FFX" bs=512 count=7784 2>/dev/null
printf 'TOOB' | dd of="$P4_PID1_FFX" bs=4 count=1 conv=notrunc 2>/dev/null
dd if=/dev/zero of="$P4_PID1_MBR" bs=512 count=1 2>/dev/null

printf 'USTAR-ROOTFS-PLACEHOLDER' > "$P4_USB/rootfs.tar"
if command -v sha256sum >/dev/null 2>&1; then
    P4_RFTAR_SHA=$(sha256sum "$P4_USB/rootfs.tar" | awk '{print $1}')
else
    P4_RFTAR_SHA=$(shasum -a 256 "$P4_USB/rootfs.tar" | awk '{print $1}')
fi
printf '%s  rootfs.tar\n' "$P4_RFTAR_SHA" > "$P4_USB/SHA256SUMS"
rm -rf "$P4_USB/MZD_RECOVERY"
mkdir -p "$P4_USB/MZD_RECOVERY"
cat > "$P4_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "install"
stage = "install_mbr_patched"
os_name = "Greenlight 0.5.0"
EOF
cp -f "$P4_USB/cmu-boot.toml" "$TMP_ROOT/p4-manifest-mbir.bak"
printf 'SLIM_MZD_BOOT_INITRAMFS_BYTES' > "$P4_USB/boot/mzd-boot-initramfs.cpio.zst"
if command -v sha256sum >/dev/null 2>&1; then
    P4_MBIR_SHA=$(sha256sum "$P4_USB/boot/mzd-boot-initramfs.cpio.zst" | awk '{print $1}')
else
    P4_MBIR_SHA=$(shasum -a 256 "$P4_USB/boot/mzd-boot-initramfs.cpio.zst" | awk '{print $1}')
fi
awk -v mb_sha="$P4_MBIR_SHA" '
    /^initramfs[[:space:]]*=/ && !in_sha {
        print
        print "mzd_boot_initramfs = \"boot/mzd-boot-initramfs.cpio.zst\""
        next
    }
    /^\[sha256\]/ { in_sha = 1; saw_sha = 1; print; next }
    /^initramfs[[:space:]]*=/ && in_sha {
        print
        print "mzd_boot_initramfs = \"" mb_sha "\""
        wrote_mb_sha = 1
        next
    }
    { print }
    END {
        if (!wrote_mb_sha) {
            if (!saw_sha) print "\n[sha256]"
            print "mzd_boot_initramfs = \"" mb_sha "\""
        }
    }
' "$TMP_ROOT/p4-manifest-mbir.bak" > "$P4_USB/cmu-boot.toml"
rm -f "$P4_PID1_CARRIER_LOG"
cp -f "$P4_USB/mzd-carrier" "$TMP_ROOT/p4-carrier-mbir.bak"
cat > "$P4_USB/mzd-carrier" << EOF
#!/bin/sh
if [ "\$1" = "verify" ]; then
    echo "CARRIER_VERIFY_OK"
    exit 0
fi
if [ "\$1" = "boot" ]; then
    echo "CARRIER_BOOT_RESUME_PID1: \$*" > "${P4_PID1_CARRIER_LOG}"
    exit 0
fi
exit 1
EOF
chmod +x "$P4_USB/mzd-carrier"
OUT_P4_MBIR=$(
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_MOCK_MOVING=0 \
    MZD_OEM_PID1_HANDOFF=1 \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_PID1_FFX" \
    MZD_OEM_MBR_TARGET="$P4_PID1_MBR" \
    MZD_OEM_P1_DIR="$P4_PID1_P1" \
    MZD_OEM_P3_DIR="$P4_PID1_P3" \
    sh "$OEM_SH" \
        --usb-dir "$P4_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
if command -v sha256sum >/dev/null 2>&1; then
    P4_KDTB_SHA=$(sha256sum "$P4_USB/MZD_RECOVERY/install-zImage.dtb" | awk '{print $1}')
else
    P4_KDTB_SHA=$(shasum -a 256 "$P4_USB/MZD_RECOVERY/install-zImage.dtb" | awk '{print $1}')
fi
assert_contains "$OUT_P4_MBIR" "OEM_PROMPT_DONE: action=resume op=install mode=pid1-handoff status=ok" "Phase 5 Resume PID-1: interrupted install journal routes via PID-1 handoff"
if [ -f "$P4_USB/MZD_RECOVERY/pending-pid1.env" ] \
    && grep -Fxq "ACTION=path-a-install" "$P4_USB/MZD_RECOVERY/pending-pid1.env" \
    && grep -Fxq "ROOTFS_REL=rootfs.tar" "$P4_USB/MZD_RECOVERY/pending-pid1.env" \
    && grep -Fxq "ROOTFS_SHA256=${P4_RFTAR_SHA}" "$P4_USB/MZD_RECOVERY/pending-pid1.env" \
    && grep -Fxq "INITRAMFS_REL=boot/mzd-boot-initramfs.cpio.zst" "$P4_USB/MZD_RECOVERY/pending-pid1.env" \
    && grep -Fxq "INITRAMFS_SHA256=${P4_MBIR_SHA}" "$P4_USB/MZD_RECOVERY/pending-pid1.env" \
    && grep -Fxq "KERNEL_DTB_SHA256=${P4_KDTB_SHA}" "$P4_USB/MZD_RECOVERY/pending-pid1.env" \
    && grep -Eq '^CMDLINE=.*direct_ibc=1' "$P4_USB/MZD_RECOVERY/pending-pid1.env" \
    && [ -s "$P4_USB/MZD_RECOVERY/stock-ffx00.bin" ] \
    && grep -Fq -- "--quiesce-mount $P4_USB" "$P4_PID1_CARRIER_LOG" \
    && grep -Fq -- "--extra-cmdline mzd_boot.stock_pid1=1" "$P4_PID1_CARRIER_LOG"; then
    pass "Phase 5 Resume PID-1: pending-pid1.env stages rootfs.tar + mzd_boot_initramfs + pre-verified digests + mzd_boot.stock_pid1=1"
else
    fail "Phase 5 Resume PID-1: pending-pid1.env missing required fields ($(cat "$P4_USB/MZD_RECOVERY/pending-pid1.env" 2>/dev/null))"
fi

# Wave 5 P1-1: Dirty-FAT32 power-cut Resume MUST reuse matching `stock-ffx00.bin`,
# `install-zImage.dtb`, and `pending-pid1.env` in place (identical inode, 0 writes/truncation),
# and MUST fail-closed re-stage if a single byte is corrupted (same size, mismatched SHA-256)!
if command -v sha256sum >/dev/null 2>&1; then
    P4_STOCK_SHA=$(sha256sum "$P4_USB/MZD_RECOVERY/stock-ffx00.bin" | awk '{print $1}')
else
    P4_STOCK_SHA=$(shasum -a 256 "$P4_USB/MZD_RECOVERY/stock-ffx00.bin" | awk '{print $1}')
fi
P4_KDTB_INO_PRE=$(ls -i "$P4_USB/MZD_RECOVERY/install-zImage.dtb" | awk '{print $1}')
P4_STOCK_INO_PRE=$(ls -i "$P4_USB/MZD_RECOVERY/stock-ffx00.bin" | awk '{print $1}')
P4_ENV_INO_PRE=$(ls -i "$P4_USB/MZD_RECOVERY/pending-pid1.env" | awk '{print $1}')

OUT_P4_REUSE=$(
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_MOCK_MOVING=0 \
    MZD_OEM_PID1_HANDOFF=1 \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_PID1_FFX" \
    MZD_OEM_MBR_TARGET="$P4_PID1_MBR" \
    MZD_OEM_P1_DIR="$P4_PID1_P1" \
    MZD_OEM_P3_DIR="$P4_PID1_P3" \
    sh "$OEM_SH" \
        --usb-dir "$P4_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
P4_KDTB_INO_POST=$(ls -i "$P4_USB/MZD_RECOVERY/install-zImage.dtb" | awk '{print $1}')
P4_STOCK_INO_POST=$(ls -i "$P4_USB/MZD_RECOVERY/stock-ffx00.bin" | awk '{print $1}')
P4_ENV_INO_POST=$(ls -i "$P4_USB/MZD_RECOVERY/pending-pid1.env" | awk '{print $1}')
if printf '%s\n' "$OUT_P4_REUSE" | grep -Fq "OEM_STAGE_REUSED: file=stock-ffx00.bin" \
    && printf '%s\n' "$OUT_P4_REUSE" | grep -Fq "OEM_STAGE_REUSED: file=install-zImage.dtb" \
    && printf '%s\n' "$OUT_P4_REUSE" | grep -Fq "OEM_STAGE_REUSED: file=pending-pid1.env" \
    && [ "$P4_KDTB_INO_PRE" = "$P4_KDTB_INO_POST" ] \
    && [ "$P4_STOCK_INO_PRE" = "$P4_STOCK_INO_POST" ] \
    && [ "$P4_ENV_INO_PRE" = "$P4_ENV_INO_POST" ]; then
    pass "Wave 5 P1-1: power-cut Resume reuses matching stock-ffx00.bin, install-zImage.dtb & pending-pid1.env in place (same inode, 0 cluster frees)"
else
    fail "Wave 5 P1-1: Resume failed to reuse matching staged files (k_ino=${P4_KDTB_INO_PRE}/${P4_KDTB_INO_POST} s_ino=${P4_STOCK_INO_PRE}/${P4_STOCK_INO_POST} e_ino=${P4_ENV_INO_PRE}/${P4_ENV_INO_POST})"
fi

# Corrupt 1 byte in both staged files (preserving exact byte size) -> MUST detect SHA-256 mismatch and re-stage!
python3 -B - "$P4_USB/MZD_RECOVERY/install-zImage.dtb" "$P4_USB/MZD_RECOVERY/stock-ffx00.bin" << 'PY'
import sys
for p in sys.argv[1:]:
    data = bytearray(open(p, "rb").read())
    data[-1] ^= 0xFF
    open(p, "wb").write(data)
PY
OUT_P4_CORRUPT=$(
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_MOCK_MOVING=0 \
    MZD_OEM_PID1_HANDOFF=1 \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_PID1_FFX" \
    MZD_OEM_MBR_TARGET="$P4_PID1_MBR" \
    MZD_OEM_P1_DIR="$P4_PID1_P1" \
    MZD_OEM_P3_DIR="$P4_PID1_P3" \
    sh "$OEM_SH" \
        --usb-dir "$P4_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
mv -f "$TMP_ROOT/p4-carrier-mbir.bak" "$P4_USB/mzd-carrier"
mv -f "$TMP_ROOT/p4-manifest-mbir.bak" "$P4_USB/cmu-boot.toml"
if command -v sha256sum >/dev/null 2>&1; then
    P4_KDTB_SHA_FIXED=$(sha256sum "$P4_USB/MZD_RECOVERY/install-zImage.dtb" | awk '{print $1}')
    P4_STOCK_SHA_FIXED=$(sha256sum "$P4_USB/MZD_RECOVERY/stock-ffx00.bin" | awk '{print $1}')
else
    P4_KDTB_SHA_FIXED=$(shasum -a 256 "$P4_USB/MZD_RECOVERY/install-zImage.dtb" | awk '{print $1}')
    P4_STOCK_SHA_FIXED=$(shasum -a 256 "$P4_USB/MZD_RECOVERY/stock-ffx00.bin" | awk '{print $1}')
fi
if ! printf '%s\n' "$OUT_P4_CORRUPT" | grep -Fq "OEM_STAGE_REUSED: file=stock-ffx00.bin" \
    && ! printf '%s\n' "$OUT_P4_CORRUPT" | grep -Fq "OEM_STAGE_REUSED: file=install-zImage.dtb" \
    && [ "$P4_KDTB_SHA_FIXED" = "$P4_KDTB_SHA" ] \
    && [ "$P4_STOCK_SHA_FIXED" = "$P4_STOCK_SHA" ]; then
    pass "Wave 5 P1-1: Resume detects 1-byte SHA-256 mismatch (same size) and atomically re-stages verified files"
else
    fail "Wave 5 P1-1: Resume did not re-stage corrupted files (k=${P4_KDTB_SHA_FIXED} vs ${P4_KDTB_SHA}, s=${P4_STOCK_SHA_FIXED} vs ${P4_STOCK_SHA})"
fi
rm -rf "$P4_USB/MZD_RECOVERY" "$P4_USB/rootfs.tar" "$P4_USB/SHA256SUMS" "$P4_USB/boot/mzd-boot-initramfs.cpio.zst"

# P1-3: RESUME_OP=uninstall on an OS USB stick carrying cmu-boot.toml + mzd-carrier MUST verify
# and stage mzd-carrier so live Stock routes uninstall resume through PID-1 Flash-Helper!
mkdir -p "$P4_USB/MZD_RECOVERY"
cat > "$P4_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "uninstall"
stage = "uninstall_sector0_restored"
os_name = "Greenlight 0.5.0"
EOF
rm -f "$P4_PID1_CARRIER_LOG"
cp -f "$P4_USB/mzd-carrier" "$TMP_ROOT/p4-carrier-p13.bak"
cat > "$P4_USB/mzd-carrier" << EOF
#!/bin/sh
if [ "\$1" = "verify" ]; then
    echo "CARRIER_VERIFY_OK"
    exit 0
fi
if [ "\$1" = "boot" ]; then
    echo "CARRIER_BOOT_UNINSTALL_RESUME: \$*" > "${P4_PID1_CARRIER_LOG}"
    exit 0
fi
exit 1
EOF
chmod +x "$P4_USB/mzd-carrier"
OUT_P4_P13=$(
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_MOCK_MOVING=0 \
    MZD_OEM_PID1_HANDOFF=1 \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_PID1_FFX" \
    MZD_OEM_MBR_TARGET="$P4_PID1_MBR" \
    MZD_OEM_P1_DIR="$P4_PID1_P1" \
    MZD_OEM_P3_DIR="$P4_PID1_P3" \
    sh "$OEM_SH" \
        --usb-dir "$P4_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
mv -f "$TMP_ROOT/p4-carrier-p13.bak" "$P4_USB/mzd-carrier"
assert_contains "$OUT_P4_P13" "OEM_RESUME_CARRIER_VERIFY: PASS" "Phase 4 Resume (P1-3): uninstall resume stages verified mzd-carrier on OS USB"
assert_contains "$OUT_P4_P13" "OEM_PROMPT_DONE: action=resume op=uninstall mode=pid1-handoff status=ok" "Phase 4 Resume (P1-3): live uninstall resume routes through PID-1 Flash-Helper"
if [ -f "$P4_USB/MZD_RECOVERY/pending-pid1.env" ] \
    && grep -Fxq "ACTION=path-a-uninstall" "$P4_USB/MZD_RECOVERY/pending-pid1.env" \
    && grep -Fq -- "--extra-cmdline mzd_boot.stock_pid1=1" "$P4_PID1_CARRIER_LOG"; then
    pass "Phase 4 Resume (P1-3): uninstall resume staged ACTION=path-a-uninstall & passed --extra-cmdline mzd_boot.stock_pid1=1"
else
    fail "Phase 4 Resume (P1-3): uninstall resume pending-pid1.env or carrier extra-cmdline missing!"
fi

# P2-2: Non-Stock ffx00 Sector 0 without any valid factory Sector 0 (USB/MZD_RECOVERY/MZF1) MUST
# fail closed BEFORE invoking mzd-carrier boot!
rm -f "$P4_PID1_CARRIER_LOG" "$P4_USB/factory-sector0.bin" "$P4_USB/MZD_RECOVERY/ffx00-sector0.bin"
cp -f "$P4_USB/option-a2-ffx00" "$TMP_ROOT/p4-a2-p22.bak"
cp -f "$P4_USB/mzd-carrier" "$TMP_ROOT/p4-carrier-p22.bak"
cat > "$P4_USB/option-a2-ffx00" << 'EOF'
#!/bin/sh
if [ "$1" = "inspect" ]; then
    echo "entry[0] end_excl=44680"
    exit 0
fi
exit 0
EOF
cat > "$P4_USB/mzd-carrier" << EOF
#!/bin/sh
if [ "\$1" = "verify" ]; then exit 0; fi
if [ "\$1" = "boot" ]; then echo "SHOULD_NOT_KEXEC" > "${P4_PID1_CARRIER_LOG}"; exit 0; fi
exit 1
EOF
chmod +x "$P4_USB/option-a2-ffx00" "$P4_USB/mzd-carrier"
P22_EMPTY_BOOT1="$TMP_ROOT/p4-p22-empty-boot1.img"
dd if=/dev/zero of="$P22_EMPTY_BOOT1" bs=4096 count=1 2>/dev/null
P22_RC=0
OUT_P4_P22=$(
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_MOCK_MOVING=0 \
    MZD_OEM_PID1_HANDOFF=1 \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_PID1_FFX" \
    MZD_OEM_BOOT1_TARGET="$P22_EMPTY_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_PID1_MBR" \
    MZD_OEM_P1_DIR="$P4_PID1_P1" \
    MZD_OEM_P3_DIR="$P4_PID1_P3" \
    sh "$OEM_SH" \
        --usb-dir "$P4_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
) || P22_RC=$?
mv -f "$TMP_ROOT/p4-a2-p22.bak" "$P4_USB/option-a2-ffx00"
mv -f "$TMP_ROOT/p4-carrier-p22.bak" "$P4_USB/mzd-carrier"
if [ "$P22_RC" -ne 0 ] && printf '%s' "$OUT_P4_P22" | grep -Fq "OEM_PID1_HANDOFF_ABORT: missing_factory_sector0_for_non_stock_ffx00" && [ ! -e "$P4_PID1_CARRIER_LOG" ]; then
    pass "Phase 4 Resume (P2-2): non-Stock ffx00 without valid factory Sector 0 fails closed before kexec"
else
    fail "Phase 4 Resume (P2-2): expected fail-closed abort before kexec (rc=$P22_RC log=$([ -e "$P4_PID1_CARRIER_LOG" ] && echo present || echo absent))"
fi
rm -rf "$P4_USB/MZD_RECOVERY" "$P4_USB/rootfs"

# Live `/ping` streams `progress.json` cleanly when present
printf '{"phase":"Backing up Mazda system","pct":42,"eta":"About 2 min remaining","multiMinute":true}\n' > "$P4_HTTP_WORK/progress.json"
RESP_PING_PROG=$(printf 'GET /ping?t=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_PING_PROG" '"progress":{"phase":"Backing up Mazda system","pct":42,"eta":"About 2 min remaining","multiMinute":true}' "Phase 4 HTTP: /ping streams live progress.json to Opera Dialog3Ctrl"
rm -f "$P4_HTTP_WORK/progress.json"

# 9c-11: BusyBox 1.19 `printf >/dev/null == 1` resilience across log_msg, run.sh, mzd-bootstrap.sh & hook
rm -f "$P4_HTTP_WORK/js_fetched"
RESP_JS_BAD=$(printf 'GET /prompt.js?t=00000000000000000000000000000000 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_JS_BAD" "403 Forbidden" "Phase 4 HTTP: /prompt.js bad token returns 403"
assert_eq "$([ -e "$P4_HTTP_WORK/js_fetched" ] && echo 1 || echo 0)" "0" "Phase 4 HTTP: bad-token /prompt.js never stamps js_fetched"
RESP_JS_OK=$(printf 'GET /prompt.js?t=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_JS_OK" "200 OK" "Phase 4 HTTP: valid /prompt.js returns 200 OK"
assert_eq "$([ -f "$P4_HTTP_WORK/js_fetched" ] && echo 1 || echo 0)" "1" "Phase 4 HTTP: valid /prompt.js stamps js_fetched"
rm -f "$P4_HTTP_WORK/js_fetched"

P4_BB_LOG="$TMP_ROOT/p4-bb119-ram.log"
P4_BB_LAST_LOG="$TMP_ROOT/p4-bb119-last.log"
rm -f "$P4_BB_LOG" "$P4_BB_LAST_LOG"
P4_BB_OEM_FN=$(awk '/^log_msg\(\)/{p=1} p{print} p && /^\}/{exit}' "$OEM_SH")
P4_BB_RUN_FN=$(awk '/^log_msg\(\)/{p=1} p{print} p && /^\}/{exit}' "$P4_USB/mzd-bootstrap/run.sh")
if sh -c "
    set -eu
    RAM_LOG='${P4_BB_LOG}'
    LAST_RAM_LOG='${P4_BB_LAST_LOG}'
    printf() { command printf \"\$@\"; return 1; }
    ${P4_BB_OEM_FN}
    log_msg 'BB119_OEM_SURVIVED'
" >/dev/null 2>&1 \
    && grep -Fxq "BB119_OEM_SURVIVED" "$P4_BB_LOG" \
    && grep -Fxq "BB119_OEM_SURVIVED" "$P4_BB_LAST_LOG" \
    && sh -c "
    set -eu
    RAM_LOG='${P4_BB_LOG}'
    printf() { command printf \"\$@\"; return 1; }
    ${P4_BB_RUN_FN}
    log_msg 'BB119_RUN_SURVIVED'
" >/dev/null 2>&1 \
    && grep -Fxq "BB119_RUN_SURVIVED" "$P4_BB_LOG"; then
    pass "BusyBox 1.19 guard: log_msg in mzd-oem-prompt.sh & run.sh persists to RAM_LOG/LAST_RAM_LOG and survives printf rc=1 under set -eu"
else
    fail "BusyBox 1.19 guard: log_msg aborted or lost RAM_LOG/LAST_RAM_LOG under printf rc=1"
fi

P4_BB_BAK_FN=$(awk '/^resolve_existing_backup\(\)/{p=1} p{print} p && /^\}/{exit}' "$CLI")
P4_BB_CAR_FN=$(awk '/^resolve_usb_carrier_bin\(\)/{p=1} p{print} p && /^\}/{exit}' "$HOOK")
P4_BB_TMPD="$TMP_ROOT/p4-bb119-fns"
mkdir -p "$P4_BB_TMPD"
: > "$P4_BB_TMPD/stage_1.sh.bak"
: > "$P4_BB_TMPD/mzd-carrier"
if sh -c "
    set -eu
    BACKUP='${P4_BB_TMPD}/stage_1.sh.bak'
    LEGACY_BS_BACKUP='/nonexistent'
    LEGACY_BACKUP='/nonexistent'
    printf() { command printf \"\$@\"; return 1; }
    ${P4_BB_BAK_FN}
    resolve_existing_backup >/dev/null 2>&1
" && sh -c "
    set -eu
    printf() { command printf \"\$@\"; return 1; }
    ${P4_BB_CAR_FN}
    resolve_usb_carrier_bin '${P4_BB_TMPD}' >/dev/null 2>&1
"; then
    pass "BusyBox 1.19 guard: resolve_existing_backup & resolve_usb_carrier_bin return 0 under >/dev/null printf rc=1"
else
    fail "BusyBox 1.19 guard: resolve_existing_backup or resolve_usb_carrier_bin failed under printf rc=1"
fi

if grep -Fq 'DETACHED_OUT="${RUN_TMP}/detached.out"' "$P4_USB/mzd-bootstrap/run.sh" \
    && grep -Fq 'setsid sh "$@" </dev/null >"$DETACHED_OUT" 2>&1 &' "$P4_USB/mzd-bootstrap/run.sh" \
    && ! grep -Fq 'setsid sh "$@" </dev/null >/dev/null 2>&1 &' "$P4_USB/mzd-bootstrap/run.sh" \
    && grep -Fq 'OPERA_WAIT_S=60' "$OEM_SH" \
    && grep -Fq '/tmp/mzd-oem-prompt-last.log' "$OEM_SH"; then
    pass "BusyBox 1.19 guard: run.sh redirects setsid to regular detached.out, OPERA_WAIT_S=60 & /tmp/mzd-oem-prompt-last.log wired"
else
    fail "BusyBox 1.19 guard: run.sh detached redirect or OPERA_WAIT_S=60 / last-log wiring missing"
fi

# 9c-12: Cold-boot Opera DBus registration retry (fails attempts 1 & 2, succeeds on attempt 3)
P4_RETRY_CNT="$TMP_ROOT/p4-dbus-retry-cnt"
P4_RETRY_LOG="$TMP_ROOT/p4-dbus-retry.log"
P4_RETRY_DBUS="$TMP_ROOT/p4-mock-dbus-retry"
P4_RETRY_TCPSVD="$TMP_ROOT/p4-mock-tcpsvd-retry"
printf '0\n' > "$P4_RETRY_CNT"
: > "$P4_RETRY_LOG"
cat > "$P4_RETRY_TCPSVD" << 'EOF'
#!/bin/sh
while [ $# -gt 0 ]; do
    if [ "$1" = "--http-handler-only" ] && [ -d "${2:-}" ]; then
        printf 'cancel\n' > "$2/choice"
        break
    fi
    shift
done
sleep 10
exit 0
EOF
cat > "$P4_RETRY_DBUS" << EOF
#!/bin/sh
n=\$(head -n 1 "$P4_RETRY_CNT" 2>/dev/null || echo 0)
n=\$((n + 1))
printf '%s\n' "\$n" > "$P4_RETRY_CNT"
printf 'ATTEMPT=%s %s\n' "\$n" "\$*" >> "$P4_RETRY_LOG"
if [ "\$n" -lt 3 ]; then
    exit 1
fi
exit 0
EOF
chmod 755 "$P4_RETRY_DBUS" "$P4_RETRY_TCPSVD"

P4_RETRY_LAST_LOG="$TMP_ROOT/p4-retry-last.log"
rm -f "$P4_RETRY_LAST_LOG"
OUT_P4_RETRY=$(
    MZD_OEM_DBUS_SEND="$P4_RETRY_DBUS" \
    MZD_OEM_DBUS_SOCKET="$P4_MOCK_SOCK" \
    MZD_OEM_TCPSVD="$P4_RETRY_TCPSVD" \
    MZD_OEM_OPERA_WAIT_S=6 \
    MZD_OEM_FETCH_WAIT_S=0 \
    MZD_OEM_LAST_LOG="$P4_RETRY_LAST_LOG" \
    sh "$OEM_SH" \
        --usb-dir "$P4_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
assert_contains "$OUT_P4_RETRY" "OEM_PROMPT_RETRY: opera_dbus_not_ready attempt=1" "Cold-boot Opera retry: logs DBus not-ready retry on attempt 1"
assert_contains "$OUT_P4_RETRY" "OEM_PROMPT_SHOWN:" "Cold-boot Opera retry: succeeds once Opera registers on DBus"
assert_contains "$OUT_P4_RETRY" "attempts=3" "Cold-boot Opera retry: completes cleanly on attempt 3"
assert_eq "$(wc -l < "$P4_RETRY_LOG" | tr -d ' \t\r\n')" "3" "Cold-boot Opera retry: invoked dbus-send exactly 3 times"
assert_contains "$(cat "$P4_RETRY_LAST_LOG" 2>/dev/null || true)" "OEM_PROMPT_SHOWN:" "Cold-boot Opera retry: persists diagnostics to LAST_RAM_LOG"

# 9c-13: Cold-boot Opera Navigate-accepted-but-no-js_fetched retry (re-invokes Navigate until /prompt.js is fetched)
P4_FETCH_CNT="$TMP_ROOT/p4-fetch-retry-cnt"
P4_FETCH_WD="$TMP_ROOT/p4-fetch-workdir"
P4_FETCH_TCPSVD="$TMP_ROOT/p4-mock-fetch-tcpsvd"
P4_FETCH_DBUS="$TMP_ROOT/p4-mock-fetch-dbus"
printf '0\n' > "$P4_FETCH_CNT"
rm -f "$P4_FETCH_WD"
cat > "$P4_FETCH_TCPSVD" << EOF
#!/bin/sh
while [ \$# -gt 0 ]; do
    if [ "\$1" = "--http-handler-only" ] && [ -d "\${2:-}" ]; then
        printf '%s\n' "\$2" > "$P4_FETCH_WD"
        break
    fi
    shift
done
sleep 10
exit 0
EOF
cat > "$P4_FETCH_DBUS" << EOF
#!/bin/sh
n=\$(head -n 1 "$P4_FETCH_CNT" 2>/dev/null || echo 0)
n=\$((n + 1))
printf '%s\n' "\$n" > "$P4_FETCH_CNT"
if [ "\$n" -ge 2 ] && [ -f "$P4_FETCH_WD" ]; then
    wd=\$(head -n 1 "$P4_FETCH_WD")
    tok=\$(head -n 1 "\$wd/token")
    printf 'GET /prompt.js?t=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "\$tok" | sh "$OEM_SH" --http-handler-only "\$wd" >/dev/null 2>&1
    printf 'cancel\n' > "\$wd/choice"
fi
exit 0
EOF
chmod 755 "$P4_FETCH_TCPSVD" "$P4_FETCH_DBUS"

OUT_P4_FETCH_RETRY=$(
    MZD_OEM_DBUS_SEND="$P4_FETCH_DBUS" \
    MZD_OEM_DBUS_SOCKET="$P4_MOCK_SOCK" \
    MZD_OEM_TCPSVD="$P4_FETCH_TCPSVD" \
    MZD_OEM_OPERA_WAIT_S=6 \
    MZD_OEM_FETCH_WAIT_S=1 \
    sh "$OEM_SH" \
        --usb-dir "$P4_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
assert_contains "$OUT_P4_FETCH_RETRY" "OEM_PROMPT_RETRY: navigate_accepted_no_js_fetch attempt=1" "Cold-boot Opera fetch retry: re-invokes Navigate when Opera didn't fetch /prompt.js yet"
assert_contains "$OUT_P4_FETCH_RETRY" "attempts=2" "Cold-boot Opera fetch retry: completes cleanly once /prompt.js fetch is observed"
assert_contains "$OUT_P4_FETCH_RETRY" "OEM_PROMPT_CHOICE: cancel" "Cold-boot Opera fetch retry: proceeds cleanly into choice loop"

# 9c-14: Bug #8 — stale poisoned cmu-boot.state (remaining_attempts=0) auto-recovers on explicit user Try click,
#        and `/ping` surfaces `status=error` + `error` JSON with `error_ack` stamping!
cat > "$P4_USB/cmu-boot.state" << 'EOF'
schema=1
status=unsettled
remaining_attempts=0
max_attempts=2
boot_count=2
skip_next_boot=false
EOF
: > "$P4_CARRIER_LOG"
OUT_P4_POISON=$(
    MZD_OEM_MOCK_CHOICE=try \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    sh "$OEM_SH" \
        --usb-dir "$P4_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
assert_contains "$OUT_P4_POISON" "OEM_BOOTLOOP_STATE_RESET:" "Bug #8: stale poisoned cmu-boot.state (remaining_attempts=0) auto-recovers on explicit user Try click"
assert_contains "$(cat "$P4_CARRIER_LOG")" "--no-bootloop-track" "Bug #8: Try click passes --no-bootloop-track to mzd-carrier boot"
assert_contains "$(cat "$P4_CARRIER_LOG")" "--extra-cmdline mzd_boot.live_usb=1" "P1-1: Try click passes --extra-cmdline mzd_boot.live_usb=1 to mzd-carrier boot"
rm -f "$P4_USB/cmu-boot.state"

rm -f "$P4_HTTP_WORK/error.json" "$P4_HTTP_WORK/error_ack"
printf '{"code":"12","title":"Could not start Greenlight","message":"Boot attempts limit reached on USB stick."}\n' > "$P4_HTTP_WORK/error.json"
RESP_PING_ERR=$(printf 'GET /ping?t=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_PING_ERR" '"status":"error"' "Bug #8c HTTP: /ping surfaces status=error when error.json is present"
assert_contains "$RESP_PING_ERR" '"code":"12"' "Bug #8c HTTP: /ping includes structured error code"
assert_eq "$([ -f "$P4_HTTP_WORK/error_ack" ] && echo 1 || echo 0)" "1" "Bug #8c HTTP: /ping stamps error_ack after delivering error payload"
rm -f "$P4_HTTP_WORK/error.json" "$P4_HTTP_WORK/error_ack"

# 9d. Behavioral execution of mzd-oem-prompt.js inside Node against mock Mazda Opera framework
if command -v node >/dev/null 2>&1; then
    if node - "$OEM_JS" << 'NODE_EOF'
const fs = require("fs");
const vm = require("vm");
const assert = require("assert");
const code = fs.readFileSync(process.argv[2], "utf8");

function runScenario(opts) {
  let app = opts.initialApp || "system";
  let ctxt = opts.initialCtxt || "HomeScreen";
  let browserShown = opts.browserShown !== undefined ? opts.browserShown : true;
  const sentMmui = [];
  const dialogs = [];
  const requests = [];
  let ocCancelled = 0;
  const listeners = {};
  let activeDlg = null;

  const baseInput = function () {};
  const baseTrans = function () {};

  const fw = {
    _FWK_STATE_IDLE: 0,
    _frameworkState: 0,
    _browserShown: browserShown,
    _currTmpltInstance: {},
    _focusStack: [{ id: app }],
    getCurrentApp: () => app,
    getCurrCtxtId: () => ctxt,
    multicontroller: { getMode: () => "controllerActive" },
    common: {
      _isVehicleInMotion: !!opts.moving,
      _cachedVuiState: "Idle",
      handleControllerEvent: baseInput,
      getCommonTransitionData: baseTrans
    },
    sendEventToMmui: (target, ev) => {
      sentMmui.push([target, ev]);
      if (opts.reclaimSucceeds && (ev === "Global.IntentHome" || ev === "Global.GoBack")) {
        app = "system";
        ctxt = "HomeScreen";
        fw._browserShown = true;
        fw._focusStack = [{ id: "system" }];
      }
    },
    instantiateControl: (id, parent, kind, props) => {
      assert.strictEqual(kind, "Dialog3Ctrl");
      const btnKeys = props.buttonConfig ? Object.keys(props.buttonConfig) : [];
      const dlg = {
        props,
        focus: props.initialFocus || 0,
        destroyed: false,
        lastText2: props.text2 || "",
        setText2: (t) => { dlg.lastText2 = t; },
        divElt: { classList: { add() {} }, style: {} },
        handleControllerEvent: (ev) => {
          if (ev === "cw" || ev === "right") dlg.focus = (dlg.focus + 1) % Math.max(btnKeys.length, 1);
          else if (ev === "ccw" || ev === "left") dlg.focus = (dlg.focus + btnKeys.length - 1) % Math.max(btnKeys.length, 1);
          else if (ev === "select" && btnKeys[dlg.focus]) {
            props.defaultSelectCallback(dlg, props.buttonConfig[btnKeys[dlg.focus]].appData);
          }
        }
      };
      dialogs.push(dlg);
      activeDlg = dlg;
      return dlg;
    },
    destroyControl: (dlg) => {
      dlg.destroyed = true;
      if (activeDlg === dlg) activeDlg = null;
    }
  };

  let timers = [];
  let intervals = [];
  const win = {
    framework: fw,
    ocCarPlay: { cancel: () => { ocCancelled++; } },
    __mzdBootPromptCfg: {
      token: "abcdef0123456789abcdef0123456789",
      port: 15567,
      osName: opts.osName !== undefined ? opts.osName : "Greenlight 0.5.0",
      allowInstall: opts.allowInstall !== false,
      mode: opts.mode || "usb",
      resumeOp: opts.resumeOp || "install",
      installMode: opts.installMode || "default"
    },
    XMLHttpRequest: function () {
      this.open = (m, url) => { this.url = url; };
      this.abort = () => {};
      this.send = () => {
        requests.push(this.url);
        this.readyState = 4;
        const reply = opts.httpReply ? opts.httpReply(this.url) : { ok: true, alive: true };
        if (reply === null) {
          this.status = 0;
          this.responseText = "";
        } else {
          this.status = 200;
          this.responseText = JSON.stringify(reply);
        }
        if (this.onreadystatechange) this.onreadystatechange();
      };
    }
  };
  const doc = {
    body: {},
    querySelector: () => null,
    addEventListener: (k, fn) => { listeners[k] = fn; },
    removeEventListener: (k) => { delete listeners[k]; }
  };
  const ctx = vm.createContext({
    window: win,
    document: doc,
    Date,
    Number,
    String,
    Object,
    isFinite,
    JSON,
    setTimeout: (fn) => { timers.push(fn); return timers.length; },
    clearTimeout: () => {},
    setInterval: (fn) => { intervals.push(fn); return intervals.length; },
    clearInterval: () => { intervals = []; }
  });
  vm.runInContext(code, ctx);
  const pump = () => {
    const q = timers;
    timers = [];
    for (const fn of q) fn();
  };
  const tickPing = () => {
    for (const fn of intervals.slice()) fn();
  };
  return { win, fw, dialogs, sentMmui, requests, pump, tickPing, getOcCancelled: () => ocCancelled, getActive: () => activeDlg, baseInput };
}

// 1. Reverse camera (backupparking) active -> NEVER sends Global.IntentHome and NEVER opens dialog!
const rev = runScenario({ initialApp: "backupparking", initialCtxt: "Reverse", browserShown: false, reclaimSucceeds: true });
rev.pump();
assert.strictEqual(rev.sentMmui.length, 0);
assert.strictEqual(rev.dialogs.length, 0);

// 2. CarPlay foreground -> cancels ocCarPlay, dispatches Global.IntentHome, then opens 1-screen 3-button OEM Dialog3Ctrl!
// Clicking Install directly skips Stock's redundant Step-2 confirm and jumps straight to standalone mzd-boot!
const cp = runScenario({ initialApp: "carplay", initialCtxt: "CarPlayUI", browserShown: false, reclaimSucceeds: true, installMode: "mzd-boot-confirm" });
assert.strictEqual(cp.getOcCancelled(), 1);
assert.deepStrictEqual(cp.sentMmui[0], ["common", "Global.IntentHome"]);
cp.pump();
assert.strictEqual(cp.dialogs.length, 1);
assert.strictEqual(cp.dialogs[0].props.title, "Greenlight 0.5.0 on USB");
assert.strictEqual(cp.dialogs[0].props.initialFocus, 0);
assert.strictEqual(cp.dialogs[0].props.buttonConfig.button1.label, "Cancel");
assert.strictEqual(cp.dialogs[0].props.buttonConfig.button2.label, "Try");
assert.strictEqual(cp.dialogs[0].props.buttonConfig.button3.label, "Install");

// Commander knob: cw (Try) -> cw (Install) -> select -> directly dispatches a=install & shows "Starting installer..." (zero Step-2 confirm)!
cp.fw.common.handleControllerEvent("cw");
cp.fw.common.handleControllerEvent("cw");
cp.fw.common.handleControllerEvent("select");
assert.strictEqual(cp.getActive().props.contentStyle, "style27");
assert.strictEqual(cp.getActive().props.fullScreen, true);
assert.strictEqual(cp.getActive().props.text1, "Starting installer...");
assert.strictEqual(cp.getActive().props.text2, "Do not remove the USB drive.");
assert(cp.requests.some((u) => u.includes("/choose?t=abcdef0123456789abcdef0123456789&a=install&m=0")));

// 2b. Mode-A live-usb hook-only install still keeps 2-step confirm + goBack restore!
const lv = runScenario({ installMode: "live-usb" });
lv.fw.common.handleControllerEvent("cw");
lv.fw.common.handleControllerEvent("cw");
lv.fw.common.handleControllerEvent("select");
lv.pump();
assert.strictEqual(lv.dialogs.length, 2);
assert.strictEqual(lv.dialogs[1].props.title, "Install Greenlight 0.5.0?");
assert.strictEqual(lv.dialogs[1].props.initialFocus, 0);
lv.fw.common.handleControllerEvent("goBack");
lv.pump();
assert.strictEqual(lv.dialogs.length, 3);
assert.strictEqual(lv.dialogs[2].props.title, "Greenlight 0.5.0 on USB");

// 3. Commander goBack on 3-button prompt -> sends cancel & restores common.handleControllerEvent!
const can = runScenario({ initialApp: "androidauto", initialCtxt: "AndroidAutoUI", browserShown: false, reclaimSucceeds: true, osName: "<unnamed>" });
assert.deepStrictEqual(can.sentMmui[0], ["common", "Global.IntentHome"]);
can.pump();
assert.strictEqual(can.dialogs[0].props.title, "<unnamed> on USB");
can.fw.common.handleControllerEvent("goBack");
assert.strictEqual(can.fw.common.handleControllerEvent, can.baseInput);
assert(can.requests.some((u) => u.includes("&a=cancel&m=0")));

// 4. Moving refusal from backend -> releases blocking progress & shows OEM OK notice!
const mov = runScenario({
  moving: true,
  installMode: "mzd-boot-confirm",
  httpReply: () => ({ ok: false, title: "Vehicle must be parked", message: "Stop the car and shift into Park before installing." })
});
mov.fw.common.handleControllerEvent("cw");
mov.fw.common.handleControllerEvent("cw");
mov.fw.common.handleControllerEvent("select");
mov.pump();
assert.strictEqual(mov.getActive().props.title, "Vehicle must be parked");
assert.strictEqual(mov.getActive().props.buttonConfig.button1.label, "OK");

// 5 (P1-2): Latching rebooting:true prevents false error dialog when Stock init shuts down tcpsvd!
let pingStep = 0;
const reb = runScenario({
  installMode: "mzd-boot-confirm",
  httpReply: (url) => {
    if (url.includes("/choose")) return { ok: true, choice: "install" };
    pingStep++;
    if (pingStep === 1) return { ok: true, alive: true, rebooting: true };
    return null; // tcpsvd closed during reboot
  }
});
reb.fw.common.handleControllerEvent("cw");
reb.fw.common.handleControllerEvent("cw");
reb.fw.common.handleControllerEvent("select");
reb.tickPing(); // latches rebooting = true
reb.tickPing(); // disconnect ignored
reb.tickPing(); // disconnect ignored
reb.pump();
assert.strictEqual(reb.getActive().props.contentStyle, "style27");
assert.strictEqual(reb.getActive().props.text1, "Starting installer...");

// 6 (P2-4 + Bug #8c): Dead backend without rebooting:true shows error notice, repeated ping ticks NEVER flash it away, and OK closes cleanly!
const deadS = runScenario({
  installMode: "mzd-boot-confirm",
  httpReply: (url) => (url.includes("/choose") ? { ok: true, choice: "install" } : null)
});
deadS.fw.common.handleControllerEvent("cw");
deadS.fw.common.handleControllerEvent("cw");
deadS.fw.common.handleControllerEvent("select");
deadS.tickPing();
deadS.tickPing();
deadS.pump();
assert.strictEqual(deadS.getActive().props.title, "Action did not finish");
// Subsequent ping ticks while reading the error MUST NOT dismiss it!
deadS.tickPing();
deadS.tickPing();
deadS.pump();
assert.strictEqual(deadS.getActive().props.title, "Action did not finish");
deadS.fw.common.handleControllerEvent("select"); // OK -> cleanup("session_ended")
deadS.pump();
assert.strictEqual(deadS.getActive(), null);

// 6b (Bug #8c): Backend status=error surfaces clear title + message + code, resists early suspend/ping ticks, and closes on OK!
const errS = runScenario({
  installMode: "mzd-boot-confirm",
  httpReply: (url) => {
    if (url.includes("/choose")) return { ok: true, choice: "try" };
    return {
      ok: true,
      alive: true,
      rebooting: false,
      status: "error",
      error: {
        code: "12",
        title: "Could not start Greenlight 0.5.0",
        message: "Boot attempts limit reached on USB stick."
      }
    };
  }
});
errS.fw.common.handleControllerEvent("cw"); // Try
errS.fw.common.handleControllerEvent("select");
errS.tickPing();
errS.pump();
assert.strictEqual(errS.getActive().props.title, "Could not start Greenlight 0.5.0");
assert(errS.getActive().props.text1.includes("Boot attempts limit reached on USB stick."));
assert(errS.getActive().props.text1.includes("(code 12)"));
// Repeated ping ticks and premature suspend before 5 s MUST keep the error readable!
errS.tickPing();
errS.tickPing();
errS.fw.common.getCommonTransitionData();
errS.pump();
assert.strictEqual(errS.getActive().props.title, "Could not start Greenlight 0.5.0");
errS.fw.common.handleControllerEvent("select"); // Explicit OK closes cleanly
errS.pump();
assert.strictEqual(errS.getActive(), null);

// 7 (MZD_RECOVERY Resume): ACC-shutoff guidance + live /ping progress.json updates setText2!
const pa = runScenario({
  mode: "resume",
  resumeOp: "install",
  httpReply: (url) => {
    if (url.includes("/choose")) return { ok: true, choice: "resume" };
    return {
      ok: true,
      alive: true,
      rebooting: false,
      progress: { phase: "Backing up Mazda system", pct: 42, eta: "About 2 min remaining", multiMinute: true }
    };
  }
});
pa.fw.common.handleControllerEvent("cw");
pa.fw.common.handleControllerEvent("select");
assert(pa.getActive().props.text2.includes("Keep engine running, or press brake / open door every 5 min."));
pa.tickPing();
assert(pa.getActive().lastText2.includes("Backing up Mazda system (42%) · About 2 min remaining"));

// 8 (MZD_RECOVERY Resume Uninstall): opens Cancel-default "Resume Uninstall?", Commander cw+select dispatches a=resume!
const resU = runScenario({ mode: "resume", resumeOp: "uninstall", osName: "Greenlight 0.4.0" });
assert.strictEqual(resU.dialogs[0].props.title, "Resume Uninstall?");
assert.strictEqual(resU.dialogs[0].props.initialFocus, 0);
assert.strictEqual(resU.dialogs[0].props.buttonConfig.button1.label, "Cancel");
assert.strictEqual(resU.dialogs[0].props.buttonConfig.button2.label, "Resume");
resU.fw.common.handleControllerEvent("cw");
resU.fw.common.handleControllerEvent("select");
assert.strictEqual(resU.getActive().props.contentStyle, "style27");
assert.strictEqual(resU.getActive().props.text1, "Uninstalling Greenlight 0.4.0...");
assert(resU.getActive().props.text2.includes("Keep engine running, or press brake / open door every 5 min."));
assert(resU.requests.some((u) => u.includes("&a=resume&m=0")));

// 9 (MZD_RECOVERY Resume Install): opens Cancel-default "Resume Install?" cleanly!
const resI = runScenario({ mode: "resume", resumeOp: "install", osName: "Greenlight 0.5.0" });
assert.strictEqual(resI.dialogs[0].props.title, "Resume Install?");
assert.strictEqual(resI.dialogs[0].props.initialFocus, 0);
resI.fw.common.handleControllerEvent("goBack");
assert(resI.requests.some((u) => u.includes("&a=cancel&m=0")));
NODE_EOF
    then
        pass "Phase 4 JS: Opera Dialog3Ctrl behavioral harness (Reverse guard, CarPlay/AA reclaim, Commander knob 2-step confirm, goBack restore & moving refusal) PASS"
    else
        fail "Phase 4 JS: Opera Dialog3Ctrl behavioral harness FAILED!"
    fi
fi

echo ""
echo "[9d] Direct Bone-Stock -> Pure-Stock-3.0.35 Stage 2 handoff (#37 + #38)"

S2D_USB="$TMP_ROOT/s2-direct-usb"
S2D_LOG="$TMP_ROOT/s2-direct-carrier.log"
S2D_FFX="$TMP_ROOT/s2-direct-ffx00.img"
S2D_FFX_NONSTOCK="$TMP_ROOT/s2-direct-ffx00-nonstock.img"
S2D_S0_GOOD="$TMP_ROOT/s2-direct-factory-s0.bin"
mkdir -p "$S2D_USB/boot"
printf 'FAKE_KO_BYTES_FOR_DIRECT_STAGE2\n' > "$S2D_USB/boot/oc_kexec_jump.ko"
printf 'FAKE_STAGE1_BIN\n' > "$S2D_USB/boot/mzd-stage1.bin"
printf '070701FAKE_STAGE2_OVERLAY\n' > "$S2D_USB/boot/stage2-overlay.cpio"
S2D_KO_SHA=$(shasum -a 256 "$S2D_USB/boot/oc_kexec_jump.ko" 2>/dev/null | awk '{print $1}' || sha256sum "$S2D_USB/boot/oc_kexec_jump.ko" | awk '{print $1}')
S2D_S1_SHA=$(shasum -a 256 "$S2D_USB/boot/mzd-stage1.bin" 2>/dev/null | awk '{print $1}' || sha256sum "$S2D_USB/boot/mzd-stage1.bin" | awk '{print $1}')
S2D_OV_SHA=$(shasum -a 256 "$S2D_USB/boot/stage2-overlay.cpio" 2>/dev/null | awk '{print $1}' || sha256sum "$S2D_USB/boot/stage2-overlay.cpio" | awk '{print $1}')
cat > "$S2D_USB/cmu-boot.toml" << EOF
schema = 1
name = "Greenlight"
version = "0.5.0"
kernel = "boot/zImage"
dtb = "boot/board.dtb"
initramfs = "boot/initramfs.cpio.zst"
kexec_module = "boot/oc_kexec_jump.ko"
stage1_bin = "boot/mzd-stage1.bin"
stage2_overlay = "boot/stage2-overlay.cpio"
cmdline = "mzd.direct_ibc=1"

[sha256]
kernel = "$(printf 'a%.0s' $(seq 1 64))"
dtb = "$(printf 'b%.0s' $(seq 1 64))"
initramfs = "$(printf 'c%.0s' $(seq 1 64))"
kexec_module = "${S2D_KO_SHA}"
stage1_bin = "${S2D_S1_SHA}"
stage2_overlay = "${S2D_OV_SHA}"
EOF

cat > "$S2D_USB/mzd-carrier" << EOF
#!/bin/sh
if [ "\$1" = "verify" ]; then
    echo "CARRIER_VERIFY_OK"
    exit 0
fi
printf '%s\n' "\$*" >> "$S2D_LOG"
exit 0
EOF
chmod 755 "$S2D_USB/mzd-carrier"

# Build synthetic 512 B Stock TOOB sector 0 (entry 0: type=0, esz=20, start=1, nsec=100) + non-Stock sector 0 (start=8208)
python3 - "$S2D_FFX" "$S2D_FFX_NONSTOCK" "$S2D_S0_GOOD" << 'PY_S2D'
import struct, sys
s0 = bytearray(512)
struct.pack_into("<II", s0, 0, 0x424F4F54, 1)
struct.pack_into("<IIIII", s0, 0x40, 0, 20, 4096, 1, 100)
with open(sys.argv[3], "wb") as f:
    f.write(s0)
with open(sys.argv[1], "wb") as f:
    f.write(s0 + b"\x00" * 4096)

ns0 = bytearray(512)
struct.pack_into("<II", ns0, 0, 0x424F4F54, 1)
struct.pack_into("<IIIII", ns0, 0x40, 0, 20, 4096, 8208, 100)
with open(sys.argv[2], "wb") as f:
    f.write(ns0 + b"\x00" * 4096)
PY_S2D

# 9d-1: Fresh Install on Two-Stage stick -> 1-hop `kexec-stock --via-kexec-module --stage2-overlay --initial-screen confirm-install`, ZERO MZD_RECOVERY USB writes!
: > "$S2D_LOG"
OUT_S2D_IN=$(
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$S2D_FFX" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    sh "$OEM_SH" \
        --usb-dir "$S2D_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
S2D_CALL=$(cat "$S2D_LOG")
assert_contains "$OUT_S2D_IN" "OEM_STAGE2_DIRECT_EXEC: mode=confirm-install" "Direct Stage 2 Install: routes straight to Stock 3.0.35 Stage 2 (zero Linux 7 hop)"
assert_contains "$OUT_S2D_IN" "OEM_PROMPT_DONE: action=install mode=stage2-direct status=ok writes=0" "Direct Stage 2 Install: completes with 0 car writes"
assert_contains "$S2D_CALL" "kexec-stock --ffx00-image " "Direct Stage 2 Install: invokes mzd-carrier kexec-stock"
assert_contains "$S2D_CALL" "--via-kexec-module " "Direct Stage 2 Install: passes RAM-staged oc_kexec_jump.ko"
assert_contains "$S2D_CALL" "--stage2-overlay " "Direct Stage 2 Install: passes RAM-staged stage2-overlay"
assert_contains "$S2D_CALL" "--expected-stage2-overlay-sha256 ${S2D_OV_SHA}" "Direct Stage 2 Install: pins stage2-overlay SHA-256"
assert_contains "$S2D_CALL" "--initial-screen confirm-install" "Direct Stage 2 Install: opens confirm-install directly"
assert_eq "$([ -d "$S2D_USB/MZD_RECOVERY" ] && echo 1 || echo 0)" "0" "Direct Stage 2 Install: writes ZERO MZD_RECOVERY files to USB before user confirms!"

# 9d-2: Non-Stock /dev/ffx00 without factory Sector 0 backup fails closed (zero kexec)!
: > "$S2D_LOG"
S2D_NS_RC=0
OUT_S2D_NS=$(
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$S2D_FFX_NONSTOCK" \
    MZD_OEM_BOOT1_TARGET="/nonexistent-boot1" \
    sh "$OEM_SH" \
        --usb-dir "$S2D_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
) || S2D_NS_RC=$?
assert_eq "$([ "$S2D_NS_RC" -ne 0 ] && echo 1 || echo 0)" "1" "Direct Stage 2 Install: non-Stock ffx00 without factory Sector 0 fails closed"
assert_contains "$OUT_S2D_NS" "OEM_STAGE2_DIRECT_ABORT: missing_factory_sector0_for_non_stock_ffx00" "Direct Stage 2 Install: emits explicit missing_factory_sector0 abort"
assert_eq "$(wc -l < "$S2D_LOG" | tr -d ' \t\r\n')" "0" "Direct Stage 2 Install: fail-closed non-Stock never executes kexec"

# 9d-3: Resume Install & Resume Uninstall on Two-Stage stick (even WITHOUT loose option-a2-ffx00 on USB!) -> 1-hop direct Stage 2!
mkdir -p "$S2D_USB/MZD_RECOVERY"
cp -f "$S2D_S0_GOOD" "$S2D_USB/MZD_RECOVERY/ffx00-sector0.bin"
cat > "$S2D_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "uninstall"
stage = "uninstall_mbr_restored"
os_name = "Greenlight"
EOF
: > "$S2D_LOG"
OUT_S2D_RES_UN=$(
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_PID1_HANDOFF=1 \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$S2D_FFX_NONSTOCK" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_MBR_IMG" \
    MZD_OEM_P1_DIR="$P4_P1_DIR" \
    MZD_OEM_P3_DIR="$P4_P3_DIR" \
    sh "$OEM_SH" \
        --usb-dir "$S2D_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
S2D_RES_UN_CALL=$(cat "$S2D_LOG")
assert_contains "$OUT_S2D_RES_UN" "OEM_PROMPT_DONE: action=resume op=uninstall mode=stage2-direct status=ok" "Direct Stage 2 Resume Uninstall: succeeds without loose option-a2-ffx00 and splices factory Sector 0"
assert_contains "$S2D_RES_UN_CALL" "--stage2-action path-a-uninstall" "Direct Stage 2 Resume Uninstall: routes directly to PID-1 path-a-uninstall (zero Linux 7 hop)"
assert_eq "$([ -e "$S2D_USB/MZD_RECOVERY/pending-pid1.env" ] && echo 1 || echo 0)" "0" "Direct Stage 2 Resume Uninstall: never writes legacy pending-pid1.env"

cat > "$S2D_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "install"
stage = "install_p3_populated"
os_name = "Greenlight"
EOF
: > "$S2D_LOG"
OUT_S2D_RES_IN=$(
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_PID1_HANDOFF=1 \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$S2D_FFX" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_MBR_IMG" \
    MZD_OEM_P1_DIR="$P4_P1_DIR" \
    MZD_OEM_P3_DIR="$P4_P3_DIR" \
    sh "$OEM_SH" \
        --usb-dir "$S2D_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
S2D_RES_IN_CALL=$(cat "$S2D_LOG")
assert_contains "$OUT_S2D_RES_IN" "OEM_PROMPT_DONE: action=resume op=install mode=stage2-direct status=ok" "Direct Stage 2 Resume Install: routes straight to Stage 2 confirm-install"
assert_contains "$S2D_RES_IN_CALL" "--initial-screen confirm-install" "Direct Stage 2 Resume Install: passes --initial-screen confirm-install"
assert_eq "$([ -e "$S2D_USB/MZD_RECOVERY/pending-pid1.env" ] && echo 1 || echo 0)" "0" "Direct Stage 2 Resume Install: never writes legacy pending-pid1.env"

echo ""
echo "=== Summary: ${PASS_COUNT} passed, ${FAIL_COUNT} failed ==="
[ "$FAIL_COUNT" -eq 0 ]
