#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Atomic Healthy-Boot Settle Worker
#
# Runs asynchronously in the background (NEVER blocking mzdd, DO_WDI, or FMVSS 111
# Reverse preemption):
# 1. Waits (bounded timeout) for /run/mzd/healthy (atomically written by mzdd ONLY after
#    DRM/KMS scanout + Renesas VIP SPI ACK + DO_WDI watchdog kicks + Guest ready are live).
# 2. Briefly mounts CMUBOOT (p1 FAT32) RW with noatime,sync,nosuid,nodev,noexec.
# 3. Invokes `mzd-carrier settle --boot-dir <MNT>` to atomically reset cmu-boot.state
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

HEALTH_FILE="${MZD_HEALTH_FILE:-/run/mzd/healthy}"
SETTLED_STAMP="${MZD_SETTLED_STAMP:-/run/mzd-init/settled}"
MNT_DIR="${MZD_CMUBOOT_MNT:-/mnt/cmuboot}"
PROC_MOUNTS="${MZD_PROC_MOUNTS:-/proc/mounts}"
PROC_CMDLINE="${MZD_PROC_CMDLINE:-/proc/cmdline}"
TIMEOUT_S="${MZD_SETTLE_TIMEOUT_S:-60}"
BOOT_BIN_OVERRIDE="${MZD_BOOT_BIN:-}"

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

# 0. Fail-closed zero-write Live-USB Try guard: NEVER mutate mmcblk0p3 or USB in Try mode.
if [ "$DIR_MODE" -eq 0 ] && [ "$LOCKED_MOUNT_MODE" -eq 0 ] && [ -r "$PROC_CMDLINE" ]; then
    parse_cmdline "$PROC_CMDLINE"
    if [ "${MZD_LIVE_USB_BOOT:-0}" = "1" ]; then
        echo "BOOT_SETTLE_SKIPPED: live_usb_zero_write"
        exit 0
    fi
fi

# 1. Fail-closed wait for mzdd/OS healthy marker (regular non-symlink file containing
#    either exact `ready` written by mzdd or `status=healthy` written by custom OSes).
is_daemon_healthy() {
    if [ -f "$HEALTH_FILE" ] && [ ! -L "$HEALTH_FILE" ] && [ -r "$HEALTH_FILE" ]; then
        if grep -Fx "ready" "$HEALTH_FILE" >/dev/null 2>&1 \
            || grep -Fx "status=healthy" "$HEALTH_FILE" >/dev/null 2>&1; then
            return 0
        fi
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

# 1b. Stage 1 MZB1 (`mmcblk0boot1` sectors 1/5) + Path A internal (`mmcblk0p4` two-stage or
#     legacy `mmcblk0p3`) A/B boot-state settle (reuses live RW `/mnt/p3-persist` directly when
#     mounted so `SB_RDONLY` is never re-enabled).
MZB1_SETTLE_RC=2
if [ "$DIR_MODE" -eq 0 ] && [ "$LOCKED_MOUNT_MODE" -eq 0 ]; then
    settle_mzb1_boot_state "${MZD_MENU_BIN:-/bin/mzd-boot}" "${MZD_BOOT1_DEV:-/dev/mmcblk0boot1}" "${MZD_MZB1_ALLOW_REGULAR:-0}"
    MZB1_SETTLE_RC=$?
    if [ "$MZB1_SETTLE_RC" -eq 1 ]; then
        echo "BOOT_SETTLE_FAIL: MZB1 settle failed" >&2
        exit 1
    fi
fi

PATH_A_DEV=$(resolve_path_a_data_dev /dev/mmcblk0p4 /dev/mmcblk0p3 2>/dev/null || printf '%s\n' "${MZD_P3_DEV:-/dev/mmcblk0p3}")
PATH_A_SETTLED=0
# On Two-Stage (`#37 + #38`) cars, `MZB1` on `/dev/mmcblk0boot1` is the single mutable
# boot-control authority: skip legacy `boot-state settle` when `MZB1` settled (`MZB1_SETTLE_RC=0`)
# so a Stage 1 3-strike rollback (which never writes ext4) cannot have its stale `pending_slot`
# in `boot-state.toml` mistakenly promoted!
if [ "$MZB1_SETTLE_RC" -ne 0 ] && [ "$DIR_MODE" -eq 0 ] && [ "$LOCKED_MOUNT_MODE" -eq 0 ] \
    && { [ "${MZD_P3_DIR_MODE:-0}" = "1" ] || [ -b "$PATH_A_DEV" ] || is_p3_persist_mounted_rw "${MZD_P3_PERSIST_MNT:-/mnt/p3-persist}" "$PROC_MOUNTS" "$PATH_A_DEV"; }; then
    if settle_path_a_boot_state "$PATH_A_DEV" "${MZD_P3_SETTLE_MNT:-/mnt/p3-settle}" "${MZD_MENU_BIN:-/bin/mzd-boot}" "${MZD_P3_PERSIST_MNT:-/mnt/p3-persist}" "$PROC_MOUNTS"; then
        PATH_A_SETTLED=1
    fi
fi

if [ "$MZB1_SETTLE_RC" -eq 0 ] || [ "$PATH_A_SETTLED" -eq 1 ]; then
    mkdir -p "$(dirname "$SETTLED_STAMP")" 2>/dev/null || true
    printf 'status=settled\np3_dev=%s\nmzb1=%s\n' "$PATH_A_DEV" "$([ "$MZB1_SETTLE_RC" -eq 0 ] && echo 1 || echo 0)" > "$SETTLED_STAMP"
    boot_stage "path_a_boot_settled"
    echo "PATH_A_BOOT_SETTLE_OK: dev=$PATH_A_DEV mzb1=$([ "$MZB1_SETTLE_RC" -eq 0 ] && echo 1 || echo 0)"
    if [ -z "$BOOT_DEV" ] || is_path_a_p3_booted "${MZD_BOOT_RUN_DIR:-/run/mzd-boot}" || [ "$MZB1_SETTLE_RC" -eq 0 ]; then
        exit 0
    fi
fi

# 2. Locate mzd-carrier binary (exec-capable regular files only; never execute from noexec CMUBOOT in mount mode)
resolve_boot_bin() {
    dir="$1"
    if [ -n "$BOOT_BIN_OVERRIDE" ] && [ -f "$BOOT_BIN_OVERRIDE" ] && [ -x "$BOOT_BIN_OVERRIDE" ] && [ ! -L "$BOOT_BIN_OVERRIDE" ]; then
        printf '%s\n' "$BOOT_BIN_OVERRIDE"
        return 0
    fi
    if [ -f /bin/mzd-carrier ] && [ -x /bin/mzd-carrier ] && [ ! -L /bin/mzd-carrier ]; then
        printf '%s\n' "/bin/mzd-carrier"
        return 0
    fi
    if [ -f /bin/greenlight-boot ] && [ -x /bin/greenlight-boot ] && [ ! -L /bin/greenlight-boot ]; then
        printf '%s\n' "/bin/greenlight-boot"
        return 0
    fi
    if [ "$DIR_MODE" -eq 1 ] && [ -n "$dir" ] && [ -f "$dir/mzd-carrier" ] && [ -x "$dir/mzd-carrier" ] && [ ! -L "$dir/mzd-carrier" ]; then
        printf '%s\n' "$dir/mzd-carrier"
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
        echo "BOOT_SETTLE_FAIL: mzd-carrier binary not found" >&2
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
#    `/run/mzd-init/usb-fat32.lock` kernel flock (coordinating with mzd-persist,
#    drive-diag.sh & /init), settle, sync, remount RO & unmount cleanly.
if [ -z "$BOOT_DEV" ]; then
    discover_storage_partitions "${MZD_DEV_DIR:-/dev}" "${MZD_CMUBOOT_PROBE_SEEN:-/tmp/cmuboot-probe.seen}"
    BOOT_DEV="$MZD_BOOT_DEV"
fi

if [ -z "$BOOT_DEV" ] || { [ ! -b "$BOOT_DEV" ] && [ "${MZD_SETTLE_TEST_ALLOW_NONBLOCK:-0}" != "1" ]; }; then
    echo "BOOT_SETTLE_SKIPPED: no CMUBOOT block device found"
    exit 1
fi

USB_FAT32_LOCK="${MZD_USB_FAT32_LOCK:-/run/mzd-init/usb-fat32.lock}"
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

# Inspect /proc/mounts for an existing non-root mount of $BOOT_DEV (e.g. RO /run/mzd/usb-bundle/sdb1)
# so we reuse it via temporary `remount,rw` -> `settle` -> `remount,ro` instead of failing EBUSY.
find_existing_mount_for_dev() {
    fm_dev="$1"
    fm_mounts="$2"
    [ -r "$fm_mounts" ] || return 1
    awk -v dev="$fm_dev" '
        $1 == dev && $2 != "/" {
            is_ro = 0
            n = split($4, a, ",")
            for (i = 1; i <= n; i++) {
                if (a[i] == "ro") {
                    is_ro = 1
                    break
                }
            }
            print $2 " " is_ro
            found = 1
            exit
        }
        END { exit(found ? 0 : 1) }
    ' "$fm_mounts" 2>/dev/null
}

ACTIVE_MNT=""
MOUNTED_BY_US=0
REMOUNTED_EXISTING_RW=0
REUSED_EXISTING_RW=0
cleanup_cmuboot() {
    if [ "$REMOUNTED_EXISTING_RW" -eq 1 ] && [ -n "$ACTIVE_MNT" ]; then
        sync
        mount -o remount,ro,noatime,nosuid,nodev,noexec "$ACTIVE_MNT" 2>/dev/null \
            || mount -o remount,ro "$ACTIVE_MNT" 2>/dev/null || true
        REMOUNTED_EXISTING_RW=0
    elif [ "$MOUNTED_BY_US" -eq 1 ] && [ -n "$ACTIVE_MNT" ]; then
        sync
        mount -o remount,ro "$ACTIVE_MNT" 2>/dev/null || true
        umount "$ACTIVE_MNT" 2>/dev/null || true
        MOUNTED_BY_US=0
    elif [ "$REUSED_EXISTING_RW" -eq 1 ]; then
        sync
        REUSED_EXISTING_RW=0
    fi
}
trap cleanup_cmuboot EXIT TERM INT HUP

try_reuse_existing_mount() {
    ex_info=$(find_existing_mount_for_dev "$BOOT_DEV" "$PROC_MOUNTS" 2>/dev/null || true)
    [ -n "$ex_info" ] || return 1
    ex_mnt="${ex_info% *}"
    ex_ro="${ex_info##* }"
    [ -n "$ex_mnt" ] && [ -d "$ex_mnt" ] && [ ! -L "$ex_mnt" ] || return 1
    ACTIVE_MNT="$ex_mnt"
    if [ "$ex_ro" = "1" ]; then
        if ! mount -o remount,rw,noatime,sync,nosuid,nodev,noexec "$ACTIVE_MNT" 2>/dev/null; then
            ACTIVE_MNT=""
            return 2
        fi
        REMOUNTED_EXISTING_RW=1
    else
        REUSED_EXISTING_RW=1
    fi
    return 0
}

reuse_rc=0
try_reuse_existing_mount || reuse_rc=$?
if [ "$reuse_rc" -eq 2 ]; then
    echo "BOOT_SETTLE_FAIL: unable to remount existing $BOOT_DEV RW" >&2
    exit 15
elif [ "$reuse_rc" -ne 0 ]; then
    mkdir -p "$MNT_DIR" 2>/dev/null || true
    if mount -t vfat -o rw,noatime,sync,nosuid,nodev,noexec "$BOOT_DEV" "$MNT_DIR" 2>/dev/null; then
        ACTIVE_MNT="$MNT_DIR"
        MOUNTED_BY_US=1
    else
        # Handle race where another process mounted $BOOT_DEV between /proc/mounts check and mount().
        reuse_rc2=0
        try_reuse_existing_mount || reuse_rc2=$?
        if [ "$reuse_rc2" -ne 0 ]; then
            echo "BOOT_SETTLE_FAIL: unable to mount $BOOT_DEV RW at $MNT_DIR" >&2
            exit 15
        fi
    fi
fi

if [ ! -f "$ACTIVE_MNT/cmu-boot.toml" ] || [ -L "$ACTIVE_MNT/cmu-boot.toml" ]; then
    echo "BOOT_SETTLE_SKIPPED: $BOOT_DEV has no regular cmu-boot.toml"
    exit 10
fi

BOOT_BIN=$(resolve_boot_bin "$ACTIVE_MNT") || {
    echo "BOOT_SETTLE_FAIL: mzd-carrier binary not found" >&2
    exit 15
}

"$BOOT_BIN" settle --boot-dir "$ACTIVE_MNT"
rc=$?
cleanup_cmuboot
exit "$rc"
