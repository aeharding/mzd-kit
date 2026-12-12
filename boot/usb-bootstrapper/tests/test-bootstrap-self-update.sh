#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline bounded test suite for Mode A Bootstrap Hook Self-Update (#65)
#
# Verifies boot/usb-bootstrapper/mzd-bootstrap-hook.sh:
# - POSIX sh / BusyBox ash compatibility (no grep -F/-x/-E, no head -c)
# - Identical USB hook -> 0 ms no-op, zero writes
# - Newer SHA-256 + syntax-verified USB hook -> atomic self-replace + single re-exec
# - Loop guard (`MZD_HOOK_SELF_UPDATED=1`) prevents infinite re-exec
# - Fail-closed rejection on SHA-256 mismatch, syntax error, missing sentinel, symlinks,
#   uninstall markers (current + legacy), and escape-hatch flag (installed hook untouched)
# - End-to-end integration with build-usb-bootstrapper.sh SHA256SUMS output

set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
BS_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
HOOK_SRC="${BS_DIR}/mzd-bootstrap-hook.sh"
USB_BUILDER="${BS_DIR}/build-usb-bootstrapper.sh"

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/test-bootstrap-self-update.XXXXXX")"
cleanup_all() {
    rm -rf "$TMP_ROOT" 2>/dev/null || true
}
trap cleanup_all EXIT INT TERM

PASS=0
FAIL=0
pass() { printf '  [PASS] %s\n' "$1"; PASS=$((PASS + 1)); }
fail() { printf '  [FAIL] %s\n' "$1" >&2; FAIL=$((FAIL + 1)); }

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$1" | awk '{print $NF}'
    else
        echo "ERROR: no sha256 tool" >&2
        exit 1
    fi
}

make_case_env() {
    case_dir="$1"
    mkdir -p "$case_dir/inst" "$case_dir/usb/mzd-bootstrap" "$case_dir/tmp"
    cp -f "$HOOK_SRC" "$case_dir/inst/mzd-bootstrap-hook.sh"
    chmod 755 "$case_dir/inst/mzd-bootstrap-hook.sh"
    : > "$case_dir/usb/cmu-boot.toml"
    cat > "$case_dir/usb/mzd-carrier" << 'EOF'
#!/bin/sh
printf 'CARRIER_RAN self_updated=%s\n' "${MZD_HOOK_SELF_UPDATED:-0}"
exit 0
EOF
    chmod 755 "$case_dir/usb/mzd-carrier"
    : > "$case_dir/proc_mounts"
}

run_hook_in_case() {
    case_dir="$1"
    extra_env="${2:-}"
    env \
        MZD_HOOK_MOUNT_CANDIDATES="$case_dir/usb" \
        MZD_HOOK_SKIP_DEV_SCAN=1 \
        MZD_HOOK_TMP_DIR="$case_dir/tmp" \
        MZD_BOOT_STATE_FILE="$case_dir/tmp/state" \
        MZD_HOOK_LOCK_DIR="$case_dir/tmp/hook.lock" \
        MZD_HOOK_DEFER_LOCK_DIR="$case_dir/tmp/defer.lock" \
        MZD_HOOK_BOOT_LOG="$case_dir/tmp/boot.log" \
        MZD_HOOK_SELF_UPDATE_LOG="$case_dir/tmp/selfupd.log" \
        MZD_HOOK_PROC_MOUNTS="$case_dir/proc_mounts" \
        MZD_HOOK_DATA_PERSIST="" \
        MZD_HOOK_ESCAPE_FLAGS="$case_dir/tmp/escape-flag" \
        MZD_HOOK_SELF_UPDATE_NO_REMOUNT=1 \
        sh -c "${extra_env:+$extra_env; }exec sh \"\$1\"" _ "$case_dir/inst/mzd-bootstrap-hook.sh"
}

echo "=== Mode A Bootstrap Hook Self-Update Tests ==="

# 1. Syntax & BusyBox compatibility
if sh -n "$HOOK_SRC"; then
    pass "sh -n passes on mzd-bootstrap-hook.sh"
else
    fail "sh -n failed on mzd-bootstrap-hook.sh"
fi

if awk '!/^[[:space:]]*#/ && (/grep[[:space:]]+-[A-Za-z]*[FxE]/ || /head[[:space:]]+-c/)' "$HOOK_SRC" | grep -q .; then
    fail "BusyBox-incompatible grep -F/-x/-E or head -c found in mzd-bootstrap-hook.sh"
else
    pass "Zero BusyBox-incompatible grep/head flags in mzd-bootstrap-hook.sh"
fi

# 2. Identical hook on USB -> 0 ms no-op, zero self-update log, carrier runs normally
C2="$TMP_ROOT/c2"
make_case_env "$C2"
cp -f "$HOOK_SRC" "$C2/usb/mzd-bootstrap/mzd-bootstrap-hook.sh"
H2=$(sha256_of "$C2/usb/mzd-bootstrap/mzd-bootstrap-hook.sh")
printf '%s  mzd-bootstrap-hook.sh\n' "$H2" > "$C2/usb/mzd-bootstrap/SHA256SUMS"
run_hook_in_case "$C2"
if [ ! -e "$C2/tmp/selfupd.log" ] \
    && grep -q 'CARRIER_RAN self_updated=0' "$C2/tmp/boot.log"; then
    pass "Identical USB hook is a 0-write no-op and invokes carrier directly"
else
    fail "Identical USB hook triggered unexpected self-update or missed carrier"
fi

# 3. Valid newer hook + valid SHA256SUMS -> atomically updates & re-execs ONCE on same boot
C3="$TMP_ROOT/c3"
make_case_env "$C3"
cp -f "$HOOK_SRC" "$C3/usb/mzd-bootstrap/mzd-bootstrap-hook.sh"
printf '\n# NEW_VERSION_MARKER_V2\n' >> "$C3/usb/mzd-bootstrap/mzd-bootstrap-hook.sh"
H3=$(sha256_of "$C3/usb/mzd-bootstrap/mzd-bootstrap-hook.sh")
printf '%s  mzd-bootstrap-hook.sh\n' "$H3" > "$C3/usb/mzd-bootstrap/SHA256SUMS"
run_hook_in_case "$C3"
if cmp -s "$C3/usb/mzd-bootstrap/mzd-bootstrap-hook.sh" "$C3/inst/mzd-bootstrap-hook.sh" \
    && grep -q "SELF_UPDATE_OK: sha256=$H3" "$C3/tmp/selfupd.log" \
    && grep -q 'CARRIER_RAN self_updated=1' "$C3/tmp/boot.log" \
    && [ ! -d "$C3/tmp/hook.lock" ]; then
    pass "Valid newer hook atomically replaced installed hook and re-execed carrier once"
else
    fail "Valid newer hook self-update failed"
fi

# 4. Loop guard: MZD_HOOK_SELF_UPDATED=1 refuses second self-update even if hooks differ
C4="$TMP_ROOT/c4"
make_case_env "$C4"
cp -f "$HOOK_SRC" "$C4/usb/mzd-bootstrap/mzd-bootstrap-hook.sh"
printf '\n# WOULD_LOOP_IF_UNGUARDED\n' >> "$C4/usb/mzd-bootstrap/mzd-bootstrap-hook.sh"
H4=$(sha256_of "$C4/usb/mzd-bootstrap/mzd-bootstrap-hook.sh")
printf '%s  mzd-bootstrap-hook.sh\n' "$H4" > "$C4/usb/mzd-bootstrap/SHA256SUMS"
run_hook_in_case "$C4" "export MZD_HOOK_SELF_UPDATED=1"
if cmp -s "$HOOK_SRC" "$C4/inst/mzd-bootstrap-hook.sh" \
    && [ ! -e "$C4/tmp/selfupd.log" ] \
    && grep -q 'CARRIER_RAN self_updated=1' "$C4/tmp/boot.log"; then
    pass "MZD_HOOK_SELF_UPDATED=1 loop guard prevents re-update and boots carrier"
else
    fail "Loop guard failed"
fi

# 5. Tampered SHA-256 -> fails closed, preserves installed hook, still runs carrier
C5="$TMP_ROOT/c5"
make_case_env "$C5"
cp -f "$HOOK_SRC" "$C5/usb/mzd-bootstrap/mzd-bootstrap-hook.sh"
printf '\n# TAMPERED_PAYLOAD\n' >> "$C5/usb/mzd-bootstrap/mzd-bootstrap-hook.sh"
printf '0000000000000000000000000000000000000000000000000000000000000000  mzd-bootstrap-hook.sh\n' \
    > "$C5/usb/mzd-bootstrap/SHA256SUMS"
run_hook_in_case "$C5"
if cmp -s "$HOOK_SRC" "$C5/inst/mzd-bootstrap-hook.sh" \
    && grep -q 'SELF_UPDATE_REJECT: sha256_mismatch' "$C5/tmp/selfupd.log" \
    && grep -q 'CARRIER_RAN self_updated=0' "$C5/tmp/boot.log"; then
    pass "Tampered SHA-256 fails closed without touching installed hook"
else
    fail "Tampered SHA-256 was not rejected cleanly"
fi

# 6. Syntax-broken hook (even with valid SHA-256!) -> fails closed
C6="$TMP_ROOT/c6"
make_case_env "$C6"
cat > "$C6/usb/mzd-bootstrap/mzd-bootstrap-hook.sh" << 'EOF'
#!/bin/sh
# has_valid_cmuboot
if [ 1 -eq 1 ]; then
    echo "unclosed if"
EOF
H6=$(sha256_of "$C6/usb/mzd-bootstrap/mzd-bootstrap-hook.sh")
printf '%s  mzd-bootstrap-hook.sh\n' "$H6" > "$C6/usb/mzd-bootstrap/SHA256SUMS"
run_hook_in_case "$C6"
if cmp -s "$HOOK_SRC" "$C6/inst/mzd-bootstrap-hook.sh" \
    && grep -q 'SELF_UPDATE_REJECT: syntax_check_failed' "$C6/tmp/selfupd.log" \
    && grep -q 'CARRIER_RAN self_updated=0' "$C6/tmp/boot.log"; then
    pass "Syntax-broken candidate hook fails closed even with valid SHA-256"
else
    fail "Syntax-broken candidate hook was not rejected"
fi

# 7. Missing identity sentinel (valid sh -n + valid SHA-256, unrelated script) -> fails closed
C7="$TMP_ROOT/c7"
make_case_env "$C7"
cat > "$C7/usb/mzd-bootstrap/mzd-bootstrap-hook.sh" << 'EOF'
#!/bin/sh
echo "unrelated script"
exit 0
EOF
H7=$(sha256_of "$C7/usb/mzd-bootstrap/mzd-bootstrap-hook.sh")
printf '%s  mzd-bootstrap-hook.sh\n' "$H7" > "$C7/usb/mzd-bootstrap/SHA256SUMS"
run_hook_in_case "$C7"
if cmp -s "$HOOK_SRC" "$C7/inst/mzd-bootstrap-hook.sh" \
    && grep -q 'SELF_UPDATE_REJECT: sentinel_check_failed' "$C7/tmp/selfupd.log" \
    && grep -q 'CARRIER_RAN self_updated=0' "$C7/tmp/boot.log"; then
    pass "Unrelated candidate script without hook sentinel fails closed"
else
    fail "Missing sentinel was not rejected"
fi

# 8. Symlink candidate hook -> fails closed, preserves installed hook
C8="$TMP_ROOT/c8"
make_case_env "$C8"
cp -f "$HOOK_SRC" "$C8/real-hook.sh"
printf '\n# SYMLINK_TARGET\n' >> "$C8/real-hook.sh"
ln -s "$C8/real-hook.sh" "$C8/usb/mzd-bootstrap/mzd-bootstrap-hook.sh"
H8=$(sha256_of "$C8/real-hook.sh")
printf '%s  mzd-bootstrap-hook.sh\n' "$H8" > "$C8/usb/mzd-bootstrap/SHA256SUMS"
run_hook_in_case "$C8"
if cmp -s "$HOOK_SRC" "$C8/inst/mzd-bootstrap-hook.sh" \
    && grep -q 'CARRIER_RAN self_updated=0' "$C8/tmp/boot.log"; then
    pass "Symlink candidate hook is refused fail-closed"
else
    fail "Symlink candidate hook was followed"
fi

# 9. UNINSTALL_MZD_BOOTSTRAP (and legacy UNINSTALL_GREENLIGHT_BOOTSTRAP) suppress self-update cleanly
C9="$TMP_ROOT/c9"
make_case_env "$C9"
cp -f "$HOOK_SRC" "$C9/usb/mzd-bootstrap/mzd-bootstrap-hook.sh"
printf '\n# BLOCKED_BY_UNINSTALL\n' >> "$C9/usb/mzd-bootstrap/mzd-bootstrap-hook.sh"
H9=$(sha256_of "$C9/usb/mzd-bootstrap/mzd-bootstrap-hook.sh")
printf '%s  mzd-bootstrap-hook.sh\n' "$H9" > "$C9/usb/mzd-bootstrap/SHA256SUMS"
: > "$C9/usb/UNINSTALL_MZD_BOOTSTRAP"
run_hook_in_case "$C9"
if cmp -s "$HOOK_SRC" "$C9/inst/mzd-bootstrap-hook.sh" \
    && [ ! -e "$C9/tmp/selfupd.log" ]; then
    pass "UNINSTALL_MZD_BOOTSTRAP marker suppresses hook self-update"
else
    fail "UNINSTALL_MZD_BOOTSTRAP did not suppress hook self-update"
fi

C9B="$TMP_ROOT/c9b"
make_case_env "$C9B"
cp -f "$HOOK_SRC" "$C9B/usb/mzd-bootstrap/mzd-bootstrap-hook.sh"
printf '\n# BLOCKED_BY_LEGACY_UNINSTALL\n' >> "$C9B/usb/mzd-bootstrap/mzd-bootstrap-hook.sh"
H9B=$(sha256_of "$C9B/usb/mzd-bootstrap/mzd-bootstrap-hook.sh")
printf '%s  mzd-bootstrap-hook.sh\n' "$H9B" > "$C9B/usb/mzd-bootstrap/SHA256SUMS"
: > "$C9B/usb/UNINSTALL_GREENLIGHT_BOOTSTRAP"
run_hook_in_case "$C9B"
if cmp -s "$HOOK_SRC" "$C9B/inst/mzd-bootstrap-hook.sh" \
    && [ ! -e "$C9B/tmp/selfupd.log" ]; then
    pass "Legacy UNINSTALL_GREENLIGHT_BOOTSTRAP marker still suppresses hook self-update"
else
    fail "Legacy UNINSTALL_GREENLIGHT_BOOTSTRAP did not suppress hook self-update"
fi

# 10. End-to-end integration with build-usb-bootstrapper.sh packaging
C10="$TMP_ROOT/c10"
make_case_env "$C10"
rm -rf "$C10/usb/mzd-bootstrap"
sh "$USB_BUILDER" --out-dir "$C10/usb" >/dev/null
# Simulate an older installed hook (differs by 1 comment line)
printf '\n# OLDER_INSTALLED_HOOK\n' >> "$C10/inst/mzd-bootstrap-hook.sh"
run_hook_in_case "$C10"
if cmp -s "$HOOK_SRC" "$C10/inst/mzd-bootstrap-hook.sh" \
    && grep -q 'SELF_UPDATE_OK:' "$C10/tmp/selfupd.log" \
    && grep -q 'CARRIER_RAN self_updated=1' "$C10/tmp/boot.log"; then
    pass "build-usb-bootstrapper.sh SHA256SUMS cleanly self-updates older installed hook"
else
    fail "build-usb-bootstrapper.sh self-update integration failed"
fi

echo "-------------------------------------------------------------------"
printf 'TOTAL: %d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
