#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Greenlight OS — Atomic Healthy-Boot Settle Worker (Issue #26 AC #2)
#
# Runs asynchronously in the background (NEVER blocking greenlightd, DO_WDI, or FMVSS 111
# Reverse preemption):
# 1. Waits (bounded timeout) for /run/greenlight/healthy (atomically written by greenlightd
#    ONLY after DRM/KMS scanout + Renesas VIP SPI ACK + DO_WDI watchdog kicks are all live).
# 2. Briefly mounts CMUBOOT (p1 FAT32) RW with noatime,sync,nosuid,nodev,noexec.
# 3. Invokes `greenlight-boot settle --boot-dir <MNT>` to atomically reset cmu-boot.state
#    back to `status=settled` and restore `remaining_attempts = max_unsettled_boots`.
# 4. Calls `sync`, remounts RO, and unmounts CMUBOOT unconditionally (even on error/signal).
#
# Usage:
#   settle-boot.sh [BOOT_DEV]
#   settle-boot.sh --dir-mode <BOOT_DIR>   (unprivileged host test mode — skips mount/umount)

set -u

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=bsp/mazda-gen1/init/lib-runtime.sh
. "$SCRIPT_DIR/lib-runtime.sh"

HEALTH_FILE="${GL_HEALTH_FILE:-/run/greenlight/healthy}"
ALT_HEALTH_FILE=""
[ -z "${GL_HEALTH_FILE:-}" ] && ALT_HEALTH_FILE="/run/mzd/healthy"
SETTLED_STAMP="${GL_SETTLED_STAMP:-/run/greenlight/settled}"
MNT_DIR="${GL_CMUBOOT_MNT:-/mnt/cmuboot}"
TIMEOUT_S="${GL_SETTLE_TIMEOUT_S:-60}"
BOOT_BIN_OVERRIDE="${GL_BOOT_BIN:-}"

DIR_MODE=0
LOCKED_MOUNT_MODE=0
BOOT_DEV=""
BOOT_DIR=""

if [ "${1:-}" = "--dir-mode" ]; then
    DIR_MODE=1
    BOOT_DIR="${2:-}"
    if [ -z "$BOOT_DIR" ] || [ ! -d "$BOOT_DIR" ]; then
        echo "BOOT_SETTLE_FAIL: invalid --dir-mode directory" >&2
        exit 2
    fi
elif [ "${1:-}" = "--locked-mount" ]; then
    LOCKED_MOUNT_MODE=1
    BOOT_DEV="${2:-}"
else
    BOOT_DEV="${1:-}"
fi

# 1. Fail-closed wait for mzdd/greenlightd healthy marker (must be regular non-symlink file with status=healthy)
is_daemon_healthy() {
    if [ -f "$HEALTH_FILE" ] && [ ! -L "$HEALTH_FILE" ] && [ -r "$HEALTH_FILE" ] \
        && grep -Fx "status=healthy" "$HEALTH_FILE" >/dev/null 2>&1; then
        return 0
    fi
    if [ -n "$ALT_HEALTH_FILE" ] && [ -f "$ALT_HEALTH_FILE" ] && [ ! -L "$ALT_HEALTH_FILE" ] && [ -r "$ALT_HEALTH_FILE" ] \
        && grep -Fx "status=healthy" "$ALT_HEALTH_FILE" >/dev/null 2>&1; then
        return 0
    fi
    return 1
}

if [ "$LOCKED_MOUNT_MODE" -eq 0 ]; then
    elapsed_ticks=0
    max_ticks=$((TIMEOUT_S * 4))
    while [ "$elapsed_ticks" -lt "$max_ticks" ]; do
        if is_daemon_healthy; then
            break
        fi
        if command -v usleep >/dev/null 2>&1; then
            usleep 250000
            elapsed_ticks=$((elapsed_ticks + 1))
        else
            sleep 1
            elapsed_ticks=$((elapsed_ticks + 4))
        fi
    done

    if ! is_daemon_healthy; then
        echo "BOOT_SETTLE_SKIPPED: daemon_not_healthy (timeout=${TIMEOUT_S}s, leaving cmu-boot.state unsettled)"
        exit 1
    fi
fi

# 2. Locate greenlight-boot binary (exec-capable regular files only; never execute from noexec CMUBOOT in mount mode)
resolve_boot_bin() {
    dir="$1"
    if [ -n "$BOOT_BIN_OVERRIDE" ] && [ -f "$BOOT_BIN_OVERRIDE" ] && [ -x "$BOOT_BIN_OVERRIDE" ] && [ ! -L "$BOOT_BIN_OVERRIDE" ]; then
        printf '%s\n' "$BOOT_BIN_OVERRIDE"
        return 0
    fi
    if [ -f /bin/greenlight-boot ] && [ -x /bin/greenlight-boot ] && [ ! -L /bin/greenlight-boot ]; then
        printf '%s\n' "/bin/greenlight-boot"
        return 0
    fi
    if [ "$DIR_MODE" -eq 1 ] && [ -n "$dir" ] && [ -f "$dir/greenlight-boot" ] && [ -x "$dir/greenlight-boot" ] && [ ! -L "$dir/greenlight-boot" ]; then
        printf '%s\n' "$dir/greenlight-boot"
        return 0
    fi
    return 1
}

if [ "$DIR_MODE" -eq 1 ]; then
    BOOT_BIN=$(resolve_boot_bin "$BOOT_DIR") || {
        echo "BOOT_SETTLE_FAIL: greenlight-boot binary not found" >&2
        exit 15
    }
    if [ ! -f "$BOOT_DIR/cmu-boot.toml" ] || [ -L "$BOOT_DIR/cmu-boot.toml" ]; then
        echo "BOOT_SETTLE_SKIPPED: no cmu-boot.toml in $BOOT_DIR"
        exit 10
    fi
    "$BOOT_BIN" settle --boot-dir "$BOOT_DIR"
    rc=$?
    if [ "$rc" -eq 0 ]; then
        mkdir -p "$(dirname "$SETTLED_STAMP")" 2>/dev/null || true
        printf 'status=settled\nboot_dir=%s\n' "$BOOT_DIR" > "$SETTLED_STAMP"
        echo "BOOT_SETTLE_OK: dir=$BOOT_DIR"
    else
        echo "BOOT_SETTLE_FAIL: rc=$rc dir=$BOOT_DIR" >&2
    fi
    exit "$rc"
fi

# 3. Real CMU mode: discover CMUBOOT if not passed, serialize RW mount via shared
#    `/run/greenlight/usb-fat32.lock` kernel flock (coordinating with greenlight-persist,
#    greenlightd, drive-diag.sh & /init), settle, sync, remount RO & unmount cleanly.
if [ -z "$BOOT_DEV" ]; then
    discover_storage_partitions "${GL_DEV_DIR:-/dev}" "${GL_CMUBOOT_PROBE_SEEN:-/tmp/cmuboot-probe.seen}"
    BOOT_DEV="$GL_BOOT_DEV"
fi

if [ -z "$BOOT_DEV" ] || [ ! -b "$BOOT_DEV" ]; then
    echo "BOOT_SETTLE_SKIPPED: no CMUBOOT block device found"
    exit 1
fi

USB_FAT32_LOCK="${GL_USB_FAT32_LOCK:-/run/greenlight/usb-fat32.lock}"
if [ "$LOCKED_MOUNT_MODE" -eq 0 ]; then
    run_with_usb_fat32_lock "$USB_FAT32_LOCK" 10 sh "$0" --locked-mount "$BOOT_DEV"
    rc=$?
    if [ "$rc" -eq 75 ]; then
        echo "BOOT_SETTLE_FAIL: timed out waiting for shared FAT32 USB lock ($USB_FAT32_LOCK)" >&2
        exit 15
    fi
    if [ "$rc" -eq 0 ]; then
        mkdir -p "$(dirname "$SETTLED_STAMP")" 2>/dev/null || true
        printf 'status=settled\nboot_dev=%s\n' "$BOOT_DEV" > "$SETTLED_STAMP"
        boot_stage "boot_settled"
        echo "BOOT_SETTLE_OK: dev=$BOOT_DEV"
    elif [ "$rc" -ne 10 ]; then
        echo "BOOT_SETTLE_FAIL: rc=$rc dev=$BOOT_DEV" >&2
    fi
    exit "$rc"
fi

MOUNTED_BY_US=0
cleanup_cmuboot() {
    if [ "$MOUNTED_BY_US" -eq 1 ]; then
        sync
        mount -o remount,ro "$MNT_DIR" 2>/dev/null || true
        umount "$MNT_DIR" 2>/dev/null || true
        MOUNTED_BY_US=0
    fi
}
trap cleanup_cmuboot EXIT TERM INT HUP

mkdir -p "$MNT_DIR" 2>/dev/null || true
if ! mount -t vfat -o rw,noatime,sync,nosuid,nodev,noexec "$BOOT_DEV" "$MNT_DIR" 2>/dev/null; then
    echo "BOOT_SETTLE_FAIL: unable to mount $BOOT_DEV RW at $MNT_DIR" >&2
    exit 15
fi
MOUNTED_BY_US=1

if [ ! -f "$MNT_DIR/cmu-boot.toml" ] || [ -L "$MNT_DIR/cmu-boot.toml" ]; then
    echo "BOOT_SETTLE_SKIPPED: $BOOT_DEV has no regular cmu-boot.toml"
    exit 10
fi

BOOT_BIN=$(resolve_boot_bin "$MNT_DIR") || {
    echo "BOOT_SETTLE_FAIL: greenlight-boot binary not found" >&2
    exit 15
}

"$BOOT_BIN" settle --boot-dir "$MNT_DIR"
rc=$?
cleanup_cmuboot
exit "$rc"
