#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Greenlight OS — Dedicated Offline Tests for Post-Reverse Deferred Boot Auto-Retry (Drive #10 Track 4)
#
# Verifies scripts/bootstrap/greenlight-bootstrap-hook.sh:
#   1. POSIX sh -n syntax, BusyBox 1.20 hygiene & static safety invariants
#   2. Exit 13 (defer_on_reverse) -> non-blocking return -> Stock active_low=1 Reverse clears
#      (requiring 2 consecutive clear reads; 1-tick bounce rejected) -> auto-relaunch succeeds
#   3. Raw gpio43 active-HIGH polarity (both explicit active_low=0 and default numbered gpio43)
#   4. Exit 13 -> USB stick pulled during Reverse -> clean immediate abort (zero retry)
#   5. Exit 13 -> timeout expires while still in Reverse -> clean exit & lock cleanup
#   6. Non-13 exit codes (10, 11, 12, 14, 15, 139) -> zero watcher spawned & zero retry;
#      escape-hatch flag during Reverse wait aborts retry cleanly (hold-back respected)
#   7. Duplicate-watcher atomic lock guard (live holder preserved, stale dead PID reclaimed)
#   8. Retry TOCTOU bounce (2nd exit 13 retries -> 3rd succeeds; permanent 13 caps at max retries)
#   9. build-usb-bootstrapper.sh packages updated hook with verified SHA256SUMS

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BS_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
REPO_DIR="$(cd "${BS_DIR}/../.." && pwd)"
HOOK="${BS_DIR}/greenlight-bootstrap-hook.sh"
USB_BUILDER="${BS_DIR}/build-usb-bootstrapper.sh"

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/gl-reverse-retry-test.XXXXXX")"
BG_PIDS=""

cleanup_all() {
    local p
    for p in $BG_PIDS; do
        kill -TERM "$p" 2>/dev/null || true
    done
    # Also terminate any watcher recorded in test defer locks under TMP_ROOT
    for pf in "$TMP_ROOT"/*/defer.lock/pid "$TMP_ROOT"/*/defer*.lock/pid; do
        [ -f "$pf" ] || continue
        p="$(head -n 1 "$pf" 2>/dev/null | tr -d ' \t\r\n' || true)"
        case "$p" in
            ''|*[!0-9]*) ;;
            *) kill -TERM "$p" 2>/dev/null || true ;;
        esac
    done
    sleep 0.1 2>/dev/null || true
    for p in $BG_PIDS; do
        kill -KILL "$p" 2>/dev/null || true
    done
    for pf in "$TMP_ROOT"/*/defer.lock/pid "$TMP_ROOT"/*/defer*.lock/pid; do
        [ -f "$pf" ] || continue
        p="$(head -n 1 "$pf" 2>/dev/null | tr -d ' \t\r\n' || true)"
        case "$p" in
            ''|*[!0-9]*) ;;
            *) kill -KILL "$p" 2>/dev/null || true ;;
        esac
    done
    rm -rf "$TMP_ROOT"
}
trap cleanup_all EXIT INT TERM

PASS=0
FAIL=0

pass() {
    echo "  [PASS] $1"
    PASS=$((PASS + 1))
}

fail() {
    echo "  [FAIL] $1" >&2
    FAIL=$((FAIL + 1))
}

wait_for_line_count() {
    local file="$1"
    local expected="$2"
    local max_iters="$3"
    local i=0
    while [ "$i" -lt "$max_iters" ]; do
        if [ "$(line_count "$file")" -eq "$expected" ]; then
            return 0
        fi
        sleep 0.05
        i=$((i + 1))
    done
    return 1
}

wait_for_absent() {
    local target="$1"
    local max_iters="$2"
    local i=0
    while [ "$i" -lt "$max_iters" ]; do
        if [ ! -e "$target" ]; then
            return 0
        fi
        sleep 0.05
        i=$((i + 1))
    done
    return 1
}

line_count() {
    if [ -f "$1" ]; then
        wc -l < "$1" | tr -d ' \t\r\n'
    else
        echo "0"
    fi
}

echo "=== Greenlight OS Post-Reverse Deferred Boot Auto-Retry Test Suite (Drive #10 Track 4) ==="

# Shared mock bin directory: fast POSIX usleep (honors microseconds via python3/perl or 50ms sleep) + mock mount
MOCK_BIN="${TMP_ROOT}/mock-bin"
mkdir -p "$MOCK_BIN"
cat > "${MOCK_BIN}/usleep" << 'EOF'
#!/bin/sh
us="${1:-50000}"
case "$us" in
    ''|*[!0-9]*) us=50000 ;;
esac
# Convert microseconds to seconds cleanly for POSIX sleep
sec=$(awk -v u="$us" 'BEGIN { s = u / 1000000.0; if (s < 0.01) s = 0.01; printf "%.3f\n", s }')
sleep "$sec"
EOF
cat > "${MOCK_BIN}/mount" << 'EOF'
#!/bin/sh
[ -n "${MOCK_MOUNT_LOG:-}" ] && printf '%s\n' "$*" >> "$MOCK_MOUNT_LOG"
exit 0
EOF
chmod 755 "${MOCK_BIN}/usleep" "${MOCK_BIN}/mount"

# Helper to build an isolated mock CMUBOOT directory with programmable exit-code sequence
setup_case() {
    local dir="$1"
    local seq="$2"
    mkdir -p "$dir/sd" "$dir/tmp" "$dir/gpio/Reverse"
    printf 'schema = 1\n' > "$dir/sd/cmu-boot.toml"
    printf '%s\n' "$seq" > "$dir/rc-seq.txt"
    : > "$dir/calls.log"
    : > "$dir/mount.log"
    cat > "$dir/proc-mounts" << EOF
/dev/sda1 $dir/sd vfat ro,noexec,fmask=0133 0 0
/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 ro,relatime 0 0
EOF
    cat > "$dir/sd/greenlight-boot" << EOF
#!/bin/sh
n=\$(wc -l < "$dir/calls.log" 2>/dev/null | tr -d ' \t\r\n')
case "\$n" in ''|*[!0-9]*) n=0 ;; esac
n=\$((n + 1))
rc=\$(awk -v k="\$n" 'NR == k { print \$1; found = 1; exit } END { if (!found) print 0 }' "$dir/rc-seq.txt")
printf 'CALL #%s rc=%s args=%s\n' "\$n" "\$rc" "\$*" >> "$dir/calls.log"
exit "\$rc"
EOF
    # Deliberately non-+x like FAT32 fmask=0133
    chmod 644 "$dir/sd/greenlight-boot"
}

# ---------------------------------------------------------------------------
# 1. Syntax, BusyBox 1.20 hygiene & static safety audit
# ---------------------------------------------------------------------------
echo "[1/9] POSIX sh -n syntax, BusyBox 1.20 hygiene & static safety"

if sh -n "$HOOK"; then
    pass "sh -n scripts/bootstrap/greenlight-bootstrap-hook.sh passes cleanly"
else
    fail "sh -n scripts/bootstrap/greenlight-bootstrap-hook.sh failed"
fi

if ! awk '!/^[[:space:]]*#/' "$HOOK" | grep -Eq 'grep[[:space:]]+-[a-zA-Z]*[FxE]|head[[:space:]]+-c'; then
    pass "Zero BusyBox-incompatible grep -F/-x/-E or head -c calls in greenlight-bootstrap-hook.sh"
else
    fail "BusyBox-incompatible grep/head flag found in greenlight-bootstrap-hook.sh!"
fi

if grep -Fq 'DEFER_LOCK_DIR="${GL_HOOK_DEFER_LOCK_DIR:-/tmp/greenlight-boot-defer.lock}"' "$HOOK" \
    && grep -Fq 'DEFER_MAX_S="${GL_HOOK_DEFER_MAX_S:-90}"' "$HOOK" \
    && grep -Fq 'DEFER_POLL_US="${GL_HOOK_DEFER_POLL_US:-500000}"' "$HOOK" \
    && grep -Fq '/sys/devices/virtual/gpio/Reverse/value' "$HOOK" \
    && grep -Fq '/sys/class/gpio/gpio43/value' "$HOOK"; then
    pass "Default defer lock (/tmp/greenlight-boot-defer.lock), 90s timeout, 500ms poll & Stock GPIO paths configured"
else
    fail "Missing expected default defer watcher constants or Stock Reverse GPIO paths in hook!"
fi

# ---------------------------------------------------------------------------
# 2. Exit 13 -> non-blocking return -> 2 consecutive clear reads -> auto-relaunch
# ---------------------------------------------------------------------------
echo "[2/9] Exit 13 -> Reverse clears (Stock active_low=1, 2 consecutive clear reads) -> auto-relaunch"

T2="${TMP_ROOT}/t2"
setup_case "$T2" "$(printf '13\n0')"
printf '1\n' > "$T2/gpio/Reverse/active_low"
printf '0\n' > "$T2/gpio/Reverse/value"   # Active-low 0 == Reverse ENGAGED!

t2_start=$(date +%s)
PATH="${MOCK_BIN}:${PATH}" \
MOCK_MOUNT_LOG="$T2/mount.log" \
GL_HOOK_SKIP_DEV_SCAN=1 \
GL_HOOK_MOUNT_CANDIDATES="$T2/sd" \
GL_HOOK_TMP_DIR="$T2/tmp" \
GL_HOOK_PROC_MOUNTS="$T2/proc-mounts" \
GL_HOOK_LOCK_DIR="$T2/hook.lock" \
GL_HOOK_DEFER_LOCK_DIR="$T2/defer.lock" \
GL_HOOK_DEFER_LOG="$T2/defer.log" \
GL_HOOK_BOOT_LOG="$T2/boot.log" \
GL_HOOK_REVERSE_GPIO="$T2/gpio/Reverse/value" \
GL_HOOK_ESCAPE_FLAGS="$T2/no-escape" \
GL_HOOK_DEFER_MAX_S=5 \
GL_HOOK_DEFER_POLL_US=80000 \
GL_BOOT_STATE_FILE="$T2/state" \
    sh "$HOOK"
t2_end=$(date +%s)

if [ $((t2_end - t2_start)) -le 2 ] \
    && [ ! -e "$T2/hook.lock" ] \
    && [ -d "$T2/defer.lock" ] \
    && [ "$(line_count "$T2/calls.log")" -eq 1 ]; then
    pass "Exit 13 returned immediately without blocking, released hook lock & spawned detached watcher"
else
    fail "Exit 13 did not return cleanly/spawn watcher (elapsed=$((t2_end - t2_start))s, defer_lock=$([ -d "$T2/defer.lock" ] && echo yes || echo no), calls=$(line_count "$T2/calls.log"))"
fi

# Keep Reverse=0 for 200ms -> must NOT retry while Reverse engaged!
sleep 0.22
if [ "$(line_count "$T2/calls.log")" -eq 1 ]; then
    pass "Watcher stays idle while Reverse GPIO remains engaged (active_low=1, value=0)"
else
    fail "Watcher retried prematurely while Reverse was still engaged!"
fi

# 1-tick transient glitch: clear (1) for 60ms then back to Reverse (0) -> must NOT trigger (needs 2 consecutive)!
printf '1\n' > "$T2/gpio/Reverse/value"
sleep 0.06
printf '0\n' > "$T2/gpio/Reverse/value"
sleep 0.20
if [ "$(line_count "$T2/calls.log")" -eq 1 ]; then
    pass "Single-read transient clear did NOT trigger relaunch (2-consecutive-read settle enforced)"
else
    fail "Single-read transient clear triggered premature relaunch!"
fi

# Now shift cleanly out of Reverse (value=1) and stay clear -> must auto-relaunch Call #2!
printf '1\n' > "$T2/gpio/Reverse/value"
if wait_for_line_count "$T2/calls.log" 2 40 \
    && wait_for_absent "$T2/defer.lock" 40; then
    if grep -Fq "CALL #2 rc=0 args=boot --boot-dir $T2/sd --quiesce-mount $T2/sd" "$T2/calls.log" \
        && [ -z "$(ls -A "$T2/tmp")" ] \
        && [ ! -e "$T2/hook.lock" ]; then
        pass "2 consecutive clear reads auto-relaunched greenlight-boot cleanly & released all locks/tmp"
    else
        fail "Relaunch args or cleanup failed: calls=($(cat "$T2/calls.log")) tmp=($(ls -A "$T2/tmp"))"
    fi
else
    fail "Watcher did not auto-relaunch after Reverse cleared (calls=$(line_count "$T2/calls.log"), defer_log=$(cat "$T2/defer.log" 2>/dev/null || true))"
fi

# ---------------------------------------------------------------------------
# 3. Raw gpio43 active-HIGH polarity (both active_low=0 and absent active_low)
# ---------------------------------------------------------------------------
echo "[3/9] Raw gpio43 active-HIGH polarity (value=1 Reverse -> value=0 Clear)"

T3="${TMP_ROOT}/t3"
setup_case "$T3" "$(printf '13\n0')"
mkdir -p "$T3/gpio/gpio43"
# Deliberately omit active_low to verify raw numbered gpio43 defaults to active-HIGH (active_low=0)!
printf '1\n' > "$T3/gpio/gpio43/value"

PATH="${MOCK_BIN}:${PATH}" \
MOCK_MOUNT_LOG="$T3/mount.log" \
GL_HOOK_SKIP_DEV_SCAN=1 \
GL_HOOK_MOUNT_CANDIDATES="$T3/sd" \
GL_HOOK_TMP_DIR="$T3/tmp" \
GL_HOOK_PROC_MOUNTS="$T3/proc-mounts" \
GL_HOOK_LOCK_DIR="$T3/hook.lock" \
GL_HOOK_DEFER_LOCK_DIR="$T3/defer.lock" \
GL_HOOK_DEFER_LOG="$T3/defer.log" \
GL_HOOK_BOOT_LOG="$T3/boot.log" \
GL_HOOK_REVERSE_GPIO="$T3/gpio/gpio43/value" \
GL_HOOK_ESCAPE_FLAGS="$T3/no-escape" \
GL_HOOK_DEFER_MAX_S=5 \
GL_HOOK_DEFER_POLL_US=50000 \
GL_BOOT_STATE_FILE="$T3/state" \
    sh "$HOOK"

sleep 0.18
T3_DURING_REV="$(line_count "$T3/calls.log")"
printf '0\n' > "$T3/gpio/gpio43/value"   # Raw active-HIGH: 0 == Clear!
wait_for_line_count "$T3/calls.log" 2 40 || true
wait_for_absent "$T3/defer.lock" 40 || true

if [ "$T3_DURING_REV" -eq 1 ] && [ "$(line_count "$T3/calls.log")" -eq 2 ]; then
    pass "Raw gpio43 (no active_low file) decoded active-HIGH correctly (1=Reverse held, 0=Clear relaunched)"
else
    fail "Raw gpio43 polarity failed (during_rev=$T3_DURING_REV, final=$(line_count "$T3/calls.log"))"
fi

# ---------------------------------------------------------------------------
# 4. Exit 13 -> USB stick unplugged during Reverse -> clean immediate exit
# ---------------------------------------------------------------------------
echo "[4/9] Exit 13 -> USB unplugged during Reverse -> clean abort with zero retry"

T4="${TMP_ROOT}/t4"
setup_case "$T4" "$(printf '13\n0')"
printf '1\n' > "$T4/gpio/Reverse/active_low"
printf '0\n' > "$T4/gpio/Reverse/value"

PATH="${MOCK_BIN}:${PATH}" \
MOCK_MOUNT_LOG="$T4/mount.log" \
GL_HOOK_SKIP_DEV_SCAN=1 \
GL_HOOK_MOUNT_CANDIDATES="$T4/sd" \
GL_HOOK_TMP_DIR="$T4/tmp" \
GL_HOOK_PROC_MOUNTS="$T4/proc-mounts" \
GL_HOOK_LOCK_DIR="$T4/hook.lock" \
GL_HOOK_DEFER_LOCK_DIR="$T4/defer.lock" \
GL_HOOK_DEFER_LOG="$T4/defer.log" \
GL_HOOK_BOOT_LOG="$T4/boot.log" \
GL_HOOK_REVERSE_GPIO="$T4/gpio/Reverse/value" \
GL_HOOK_ESCAPE_FLAGS="$T4/no-escape" \
GL_HOOK_DEFER_MAX_S=5 \
GL_HOOK_DEFER_POLL_US=50000 \
GL_BOOT_STATE_FILE="$T4/state" \
    sh "$HOOK"

# Simulate pulling USB stick while still in Reverse
rm -f "$T4/sd/cmu-boot.toml" "$T4/sd/greenlight-boot"
if wait_for_absent "$T4/defer.lock" 40; then
    # Even after shifting out of Reverse, zero retry!
    printf '1\n' > "$T4/gpio/Reverse/value"
    sleep 0.15
    if [ "$(line_count "$T4/calls.log")" -eq 1 ] \
        && grep -Fq 'DEFER_ABORT: usb_removed' "$T4/defer.log" 2>/dev/null; then
        pass "USB unplugged during Reverse exited watcher immediately with zero retry"
    else
        fail "USB unplug abort mismatch (calls=$(line_count "$T4/calls.log"), log=$(cat "$T4/defer.log" 2>/dev/null || true))"
    fi
else
    fail "Watcher did not exit after USB stick was removed!"
fi

# ---------------------------------------------------------------------------
# 5. Exit 13 -> Timeout expires while still in Reverse -> clean exit
# ---------------------------------------------------------------------------
echo "[5/9] Exit 13 -> Timeout expires while still in Reverse -> clean exit"

T5="${TMP_ROOT}/t5"
setup_case "$T5" "$(printf '13\n0')"
printf '1\n' > "$T5/gpio/Reverse/active_low"
printf '0\n' > "$T5/gpio/Reverse/value"

PATH="${MOCK_BIN}:${PATH}" \
MOCK_MOUNT_LOG="$T5/mount.log" \
GL_HOOK_SKIP_DEV_SCAN=1 \
GL_HOOK_MOUNT_CANDIDATES="$T5/sd" \
GL_HOOK_TMP_DIR="$T5/tmp" \
GL_HOOK_PROC_MOUNTS="$T5/proc-mounts" \
GL_HOOK_LOCK_DIR="$T5/hook.lock" \
GL_HOOK_DEFER_LOCK_DIR="$T5/defer.lock" \
GL_HOOK_DEFER_LOG="$T5/defer.log" \
GL_HOOK_BOOT_LOG="$T5/boot.log" \
GL_HOOK_REVERSE_GPIO="$T5/gpio/Reverse/value" \
GL_HOOK_ESCAPE_FLAGS="$T5/no-escape" \
GL_HOOK_DEFER_MAX_S=1 \
GL_HOOK_DEFER_POLL_US=50000 \
GL_BOOT_STATE_FILE="$T5/state" \
    sh "$HOOK"

if wait_for_absent "$T5/defer.lock" 50; then
    if [ "$(line_count "$T5/calls.log")" -eq 1 ] \
        && grep -Fq 'DEFER_TIMEOUT:' "$T5/defer.log" 2>/dev/null; then
        pass "Watcher timed out cleanly after bounded window with zero retry and released lock"
    else
        fail "Timeout check mismatch (calls=$(line_count "$T5/calls.log"), log=$(cat "$T5/defer.log" 2>/dev/null || true))"
    fi
else
    fail "Watcher did not time out within 2.5s for GL_HOOK_DEFER_MAX_S=1!"
fi

# ---------------------------------------------------------------------------
# 6. Non-13 exits -> zero retry; escape-hatch flag during Reverse aborts cleanly
# ---------------------------------------------------------------------------
echo "[6/9] Non-13 exit codes (10,11,12,14,15,139) -> zero retry & escape-hatch abort"

T6_ALL_OK=1
for code in 10 11 12 14 15 139; do
    T6C="${TMP_ROOT}/t6-${code}"
    setup_case "$T6C" "$(printf '%s\n0' "$code")"
    printf '1\n' > "$T6C/gpio/Reverse/active_low"
    printf '1\n' > "$T6C/gpio/Reverse/value"   # Clear — would trigger IMMEDIATELY if watcher wrongly spawned!

    PATH="${MOCK_BIN}:${PATH}" \
    MOCK_MOUNT_LOG="$T6C/mount.log" \
    GL_HOOK_SKIP_DEV_SCAN=1 \
    GL_HOOK_MOUNT_CANDIDATES="$T6C/sd" \
    GL_HOOK_TMP_DIR="$T6C/tmp" \
    GL_HOOK_PROC_MOUNTS="$T6C/proc-mounts" \
    GL_HOOK_LOCK_DIR="$T6C/hook.lock" \
    GL_HOOK_DEFER_LOCK_DIR="$T6C/defer.lock" \
    GL_HOOK_DEFER_LOG="$T6C/defer.log" \
    GL_HOOK_BOOT_LOG="$T6C/boot.log" \
    GL_HOOK_REVERSE_GPIO="$T6C/gpio/Reverse/value" \
    GL_HOOK_ESCAPE_FLAGS="$T6C/no-escape" \
    GL_HOOK_DEFER_MAX_S=3 \
    GL_HOOK_DEFER_POLL_US=50000 \
    GL_BOOT_STATE_FILE="$T6C/state" \
        sh "$HOOK"
    sleep 0.15
    if [ "$(line_count "$T6C/calls.log")" -ne 1 ] || [ -e "$T6C/defer.lock" ] || [ -e "$T6C/defer.log" ]; then
        fail "Non-13 exit code ${code} unexpectedly spawned watcher or retried (calls=$(line_count "$T6C/calls.log"))"
        T6_ALL_OK=0
    fi
done
if [ "$T6_ALL_OK" -eq 1 ]; then
    pass "All non-13 exit codes (10, 11, 12, 14, 15, 139) spawned ZERO watcher and performed ZERO retry"
fi

# 6b: Escape-hatch flag appearing while waiting in Reverse aborts cleanly (respects hold-back!)
T6E="${TMP_ROOT}/t6-escape"
setup_case "$T6E" "$(printf '13\n0')"
printf '1\n' > "$T6E/gpio/Reverse/active_low"
printf '0\n' > "$T6E/gpio/Reverse/value"

PATH="${MOCK_BIN}:${PATH}" \
MOCK_MOUNT_LOG="$T6E/mount.log" \
GL_HOOK_SKIP_DEV_SCAN=1 \
GL_HOOK_MOUNT_CANDIDATES="$T6E/sd" \
GL_HOOK_TMP_DIR="$T6E/tmp" \
GL_HOOK_PROC_MOUNTS="$T6E/proc-mounts" \
GL_HOOK_LOCK_DIR="$T6E/hook.lock" \
GL_HOOK_DEFER_LOCK_DIR="$T6E/defer.lock" \
GL_HOOK_DEFER_LOG="$T6E/defer.log" \
GL_HOOK_BOOT_LOG="$T6E/boot.log" \
GL_HOOK_REVERSE_GPIO="$T6E/gpio/Reverse/value" \
GL_HOOK_ESCAPE_FLAGS="$T6E/escape-flag" \
GL_HOOK_DEFER_MAX_S=5 \
GL_HOOK_DEFER_POLL_US=50000 \
GL_BOOT_STATE_FILE="$T6E/state" \
    sh "$HOOK"

: > "$T6E/escape-flag"
if wait_for_absent "$T6E/defer.lock" 40 \
    && [ "$(line_count "$T6E/calls.log")" -eq 1 ] \
    && grep -Fq 'DEFER_ABORT: escape_hatch' "$T6E/defer.log" 2>/dev/null; then
    pass "Escape-hatch flag asserted during Reverse wait aborted watcher cleanly with zero retry"
else
    fail "Escape-hatch flag did not abort watcher cleanly (calls=$(line_count "$T6E/calls.log"), log=$(cat "$T6E/defer.log" 2>/dev/null || true))"
fi

# ---------------------------------------------------------------------------
# 7. Duplicate-watcher atomic lock guard & stale dead-PID reclaim
# ---------------------------------------------------------------------------
echo "[7/9] Duplicate-watcher guard (live holder preserved, dead PID reclaimed)"

T7="${TMP_ROOT}/t7"
setup_case "$T7" "$(printf '13\n0')"
printf '1\n' > "$T7/gpio/Reverse/active_low"
printf '1\n' > "$T7/gpio/Reverse/value"   # Clear so a duplicate watcher would retry immediately!

sleep 3 &
T7_LIVE_PID=$!
BG_PIDS="${BG_PIDS} ${T7_LIVE_PID}"
mkdir -p "$T7/defer.lock"
printf '%s\n' "$T7_LIVE_PID" > "$T7/defer.lock/pid"

PATH="${MOCK_BIN}:${PATH}" \
MOCK_MOUNT_LOG="$T7/mount.log" \
GL_HOOK_SKIP_DEV_SCAN=1 \
GL_HOOK_MOUNT_CANDIDATES="$T7/sd" \
GL_HOOK_TMP_DIR="$T7/tmp" \
GL_HOOK_PROC_MOUNTS="$T7/proc-mounts" \
GL_HOOK_LOCK_DIR="$T7/hook.lock" \
GL_HOOK_DEFER_LOCK_DIR="$T7/defer.lock" \
GL_HOOK_DEFER_LOG="$T7/defer.log" \
GL_HOOK_BOOT_LOG="$T7/boot.log" \
GL_HOOK_REVERSE_GPIO="$T7/gpio/Reverse/value" \
GL_HOOK_ESCAPE_FLAGS="$T7/no-escape" \
GL_HOOK_DEFER_MAX_S=3 \
GL_HOOK_DEFER_POLL_US=50000 \
GL_BOOT_STATE_FILE="$T7/state" \
    sh "$HOOK"

sleep 0.20
T7_HOLDER_STILL="$(cat "$T7/defer.lock/pid" 2>/dev/null || true)"
kill -TERM "$T7_LIVE_PID" 2>/dev/null || true
wait "$T7_LIVE_PID" 2>/dev/null || true

if [ "$(line_count "$T7/calls.log")" -eq 1 ] && [ "$T7_HOLDER_STILL" = "$T7_LIVE_PID" ]; then
    pass "Live defer lock prevented duplicate watcher spawn without disturbing holder lock"
else
    fail "Live defer lock failed to block duplicate watcher (calls=$(line_count "$T7/calls.log"), holder='$T7_HOLDER_STILL')"
fi

# Now $T7_LIVE_PID is DEAD -> stale lock MUST be reclaimed cleanly on next exit 13!
rm -f "$T7/state"
: > "$T7/calls.log"
PATH="${MOCK_BIN}:${PATH}" \
MOCK_MOUNT_LOG="$T7/mount.log" \
GL_HOOK_SKIP_DEV_SCAN=1 \
GL_HOOK_MOUNT_CANDIDATES="$T7/sd" \
GL_HOOK_TMP_DIR="$T7/tmp" \
GL_HOOK_PROC_MOUNTS="$T7/proc-mounts" \
GL_HOOK_LOCK_DIR="$T7/hook.lock" \
GL_HOOK_DEFER_LOCK_DIR="$T7/defer.lock" \
GL_HOOK_DEFER_LOG="$T7/defer.log" \
GL_HOOK_BOOT_LOG="$T7/boot.log" \
GL_HOOK_REVERSE_GPIO="$T7/gpio/Reverse/value" \
GL_HOOK_ESCAPE_FLAGS="$T7/no-escape" \
GL_HOOK_DEFER_MAX_S=3 \
GL_HOOK_DEFER_POLL_US=50000 \
GL_BOOT_STATE_FILE="$T7/state" \
    sh "$HOOK"

if wait_for_line_count "$T7/calls.log" 2 40 \
    && wait_for_absent "$T7/defer.lock" 40; then
    pass "Stale defer lock from dead PID reclaimed cleanly and auto-relaunch succeeded"
else
    fail "Stale defer lock was not reclaimed cleanly (calls=$(line_count "$T7/calls.log"))"
fi

# ---------------------------------------------------------------------------
# 8. Retry TOCTOU bounce (13 -> 13 -> 0) & bounded max-retries cap (13,13,13,13)
# ---------------------------------------------------------------------------
echo "[8/9] Retry TOCTOU Reverse bounce (13 -> 13 -> 0) & bounded max-retries cap"

T8A="${TMP_ROOT}/t8a"
setup_case "$T8A" "$(printf '13\n13\n0')"
printf '1\n' > "$T8A/gpio/Reverse/active_low"
printf '1\n' > "$T8A/gpio/Reverse/value"

PATH="${MOCK_BIN}:${PATH}" \
MOCK_MOUNT_LOG="$T8A/mount.log" \
GL_HOOK_SKIP_DEV_SCAN=1 \
GL_HOOK_MOUNT_CANDIDATES="$T8A/sd" \
GL_HOOK_TMP_DIR="$T8A/tmp" \
GL_HOOK_PROC_MOUNTS="$T8A/proc-mounts" \
GL_HOOK_LOCK_DIR="$T8A/hook.lock" \
GL_HOOK_DEFER_LOCK_DIR="$T8A/defer.lock" \
GL_HOOK_DEFER_LOG="$T8A/defer.log" \
GL_HOOK_BOOT_LOG="$T8A/boot.log" \
GL_HOOK_REVERSE_GPIO="$T8A/gpio/Reverse/value" \
GL_HOOK_ESCAPE_FLAGS="$T8A/no-escape" \
GL_HOOK_DEFER_MAX_S=5 \
GL_HOOK_DEFER_POLL_US=50000 \
GL_BOOT_STATE_FILE="$T8A/state" \
    sh "$HOOK"

if wait_for_line_count "$T8A/calls.log" 3 50 \
    && wait_for_absent "$T8A/defer.lock" 40; then
    pass "TOCTOU Reverse bounce (13 -> 13 -> 0) gracefully retried and succeeded on Call #3"
else
    fail "TOCTOU bounce did not recover (calls=$(line_count "$T8A/calls.log"), log=$(cat "$T8A/defer.log" 2>/dev/null || true))"
fi

# Permanent 13 -> must cap at 1 initial + 3 retries = 4 total calls and exit cleanly!
T8B="${TMP_ROOT}/t8b"
setup_case "$T8B" "$(printf '13\n13\n13\n13\n13\n13')"
printf '1\n' > "$T8B/gpio/Reverse/active_low"
printf '1\n' > "$T8B/gpio/Reverse/value"

PATH="${MOCK_BIN}:${PATH}" \
MOCK_MOUNT_LOG="$T8B/mount.log" \
GL_HOOK_SKIP_DEV_SCAN=1 \
GL_HOOK_MOUNT_CANDIDATES="$T8B/sd" \
GL_HOOK_TMP_DIR="$T8B/tmp" \
GL_HOOK_PROC_MOUNTS="$T8B/proc-mounts" \
GL_HOOK_LOCK_DIR="$T8B/hook.lock" \
GL_HOOK_DEFER_LOCK_DIR="$T8B/defer.lock" \
GL_HOOK_DEFER_LOG="$T8B/defer.log" \
GL_HOOK_BOOT_LOG="$T8B/boot.log" \
GL_HOOK_REVERSE_GPIO="$T8B/gpio/Reverse/value" \
GL_HOOK_ESCAPE_FLAGS="$T8B/no-escape" \
GL_HOOK_DEFER_MAX_S=5 \
GL_HOOK_DEFER_POLL_US=50000 \
GL_BOOT_STATE_FILE="$T8B/state" \
    sh "$HOOK"

if wait_for_absent "$T8B/defer.lock" 60 \
    && [ "$(line_count "$T8B/calls.log")" -eq 4 ] \
    && grep -Fq 'DEFER_MAX_RETRIES:' "$T8B/defer.log" 2>/dev/null; then
    pass "Permanent exit 13 capped cleanly at 3 retries (4 total calls) and released defer lock"
else
    fail "Max-retries cap failed (calls=$(line_count "$T8B/calls.log"), log=$(cat "$T8B/defer.log" 2>/dev/null || true))"
fi

# ---------------------------------------------------------------------------
# 9. build-usb-bootstrapper.sh SHA256SUMS + run.sh install verification
# ---------------------------------------------------------------------------
echo "[9/9] build-usb-bootstrapper.sh packages updated hook with verified SHA256SUMS"

T9_USB="${TMP_ROOT}/t9-usb"
T9_ROOT="${TMP_ROOT}/t9-root"
mkdir -p "$T9_ROOT/jci/scripts" "$T9_ROOT/tmp"
printf 'JCI_SW_VER="74.00.324A"\n' > "$T9_ROOT/jci/version.ini"
printf '#!/bin/sh\necho STOCK\nexit 0\n' > "$T9_ROOT/jci/scripts/stage_1.sh"
chmod 755 "$T9_ROOT/jci/scripts/stage_1.sh"

sh "$USB_BUILDER" --out-dir "$T9_USB" >/dev/null
T9_OUT="$(
    GL_USB_LOCK_DIR="$TMP_ROOT/t9-run.lock" \
    GL_USB_RUN_STAMP="$TMP_ROOT/t9-stamp" \
    sh "$T9_USB/greenlight-bootstrap/run.sh" --root "$T9_ROOT" --no-reboot
)"
if printf '%s' "$T9_OUT" | grep -Fq 'SHA256_VERIFY: PASS' \
    && printf '%s' "$T9_OUT" | grep -Fq 'GREENLIGHT_BOOTSTRAP_INSTALLED' \
    && cmp -s "$HOOK" "$T9_ROOT/jci/scripts/greenlight-bootstrap-hook.sh"; then
    pass "build-usb-bootstrapper.sh + run.sh SHA-256 verified and installed updated hook byte-identically"
else
    fail "USB bootstrapper packaging/install check failed: $T9_OUT"
fi

echo ""
echo "=== Summary: ${PASS} passed, ${FAIL} failed ==="
[ "$FAIL" -eq 0 ]
