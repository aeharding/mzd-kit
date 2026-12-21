#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Opt-In Single-USB Flight-Recorder & Auto-Diagnostic Collector
#
# Strictly opt-in & fail-closed:
#   - Fixed-target mode: armed ONLY when the boot FAT32 USB partition (MZD_BOOT_DEV) contains
#     a regular non-symlink marker file named `MZD_DRIVE_DIAG` at its root (probed ONCE RO;
#     exits 0 with ZERO writes on normal production drives!).
#   - Hotplug `--auto-scan` mode (Path A): stays 100% DORMANT in a pure-shell `sleep 5` watch
#     (caching probed `(dev, size, model)` tuples and skipping `size == 0` empty readers — ZERO
#     `dd|od|awk`, ZERO `iw`/`wlcore` debugfs, ZERO `bluetoothctl`/`i2cdump`, ZERO storage
#     writes!) until a removable FAT32 USB/SD carrying regular non-symlink `MZD_DRIVE_DIAG`
#     attaches at boot OR mid-drive. The instant it attaches, arms immediately, captures an
#     attach snapshot + flushes all `/tmp/*.log` + `dmesg` + `mzdctl diag`, and enters the
#     active flight-recorder loop (returning to dormant mode on unplug).
#   - Serializes ALL mounts of MZD_BOOT_DEV against settle-boot.sh and mzd-persist via
#     the shared kernel flock `${MZD_USB_FAT32_LOCK:-/run/mzd-init/usb-fat32.lock}`.
#   - Stages the complete zero-secret snapshot into RAM first so the actual FAT32 RW
#     window is <100 ms (mount -o rw,sync -> copy -> remount,ro -> umount -> unlock),
#     avoiding global `sync` stalls on `mmcblk0p4` during periodic flushes while keeping
#     global `sync` as safety fallback on `remount,ro` failure or ACC-OFF `FAST_SHUTDOWN=1`!
#   - Allocates ONE monotonic per-boot folder `mzd-drive-logs/boot-<NNN>/` per CMU boot
#     (persisted outside STAGE_DIR in `${RUN_DIR}/diag-boot-id`, retaining last 50
#     boots with octal-safe decimal parsing + 64 MiB USB free-space pruning) plus updates `latest/`.
#   - Uses fast incremental byte-offset append (`$RUN_DIR/diag-offsets/`) for append-only logs
#     (32 MiB cap; 16 MiB telemetry.jsonl trimmed to 12 MiB; 4 MiB wifi-1hz.jsonl trimmed to 3 MiB)
#     and SHA-256 unchanged-file skip for snapshots so periodic flushes write only tiny deltas!
#   - Runs heavy hardware probes (bluetoothctl [skipped when live CarPlay is active to avoid
#     HCI/D-Bus interference], TLV320 i2cdump, media-ctl, amixer, aplay, clk_summary, iw survey,
#     wlcore fw_stats) ONLY at startup (deduplicated if audio probe already fired), once on first
#     CarPlay audio active, and at most ONCE on Reverse exit (deferred ~2 s), plus one calm
#     radio-only `wlcore-post90.txt` snapshot at uptime >= 90 s (ZERO bluetoothctl/i2cdump/amixer),
#     and keeps ADV7180 I2C2 dump strictly 1-shot at startup/attach!
#   - Appends one lightweight zero-secret JSONL flight-recorder row every 10 s (and before
#     every periodic flush) to `/tmp/telemetry.jsonl` plus high-res 1 Hz Wi-Fi spike telemetry
#     to `/tmp/wifi-1hz.jsonl` (all samples <= 120 s uptime; anomaly/spike + 30 s heartbeat after
#     120 s; paused during Reverse), flushed incrementally to USB every 30 s + on audio/crash/signal.
#   - Strictly excludes all secrets (NEVER copies hostapd.conf, wifi-psk, homekit.bin,
#     or BlueZ LinkKey files).
#
# Usage:
#   drive-diag.sh <BOOT_DEV>
#   drive-diag.sh --auto-scan                    # Path A hotplug USB/SD flight-recorder mode
#   drive-diag.sh --dir <MOCK_USB_DIR> [--once] [--auto-scan]  # offline unit-test mode (no mount)

set -u

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=lib-runtime.sh
. "$SCRIPT_DIR/lib-runtime.sh"

BOOT_DEV=""
DIR_MODE=0
AUTO_SCAN=0
LOCKED_ACTION=""
USB_DIR=""
RUN_ONCE="${MZD_DIAG_ONCE:-0}"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --dir)
            DIR_MODE=1
            USB_DIR="$2"
            shift 2
            ;;
        --auto-scan)
            AUTO_SCAN=1
            shift
            ;;
        --once)
            RUN_ONCE=1
            shift
            ;;
        --locked-probe)
            LOCKED_ACTION="probe"
            BOOT_DEV="$2"
            shift 2
            ;;
        --locked-flush)
            LOCKED_ACTION="flush"
            BOOT_DEV="$2"
            shift 2
            ;;
        --locked-dir-flush)
            DIR_MODE=1
            LOCKED_ACTION="dir-flush"
            USB_DIR="$2"
            shift 2
            ;;
        *)
            BOOT_DEV="$1"
            shift
            ;;
    esac
done

MNT_DIR="${MZD_DIAG_MNT_DIR:-/tmp/cmuboot-diag}"
STAGE_DIR="${MZD_DIAG_STAGE_DIR:-/tmp/drive-diag-stage}"
DEV_DIR="${MZD_DIAG_DEV_DIR:-/dev}"
SYS_BLOCK_DIR="${MZD_DIAG_SYS_BLOCK_DIR:-/sys/block}"
PROBE_SEEN_FILE="${STAGE_DIR}.probe-seen.$$"
ADV_LOG="${MZD_DIAG_ADV_LOG:-/tmp/drive-diag-adv7180.log}"
HEAVY_CAM_CACHE="${MZD_DIAG_HEAVY_CAM:-/tmp/drive-diag-heavy-cam.txt}"
HEAVY_HW_CACHE="${MZD_DIAG_HEAVY_HW:-/tmp/drive-diag-heavy-hw.txt}"
TELEM_LOG="${MZD_DIAG_TELEM_LOG:-/tmp/telemetry.jsonl}"
REV_FILE="${MZD_DIAG_REVERSE_FILE:-/run/mzd-init/reverse-active}"
GPIO43_FILE="${MZD_DIAG_GPIO43_FILE:-/sys/class/gpio/gpio43/value}"
LOG_SRC_DIR="${MZD_DIAG_LOG_SRC_DIR:-/tmp}"
GUEST_LOG_DIR="${MZD_GUEST_LOG_DIR:-/tmp/mzd-guest-logs}"
MZDCTL_CMD="${MZD_DIAG_MZDCTL_CMD:-/usr/bin/mzdctl}"
MZD_HAL_SOCK="${MZD_DIAG_HAL_SOCK:-/run/mzd/hal.sock}"
RUN_DIR="${MZD_DIAG_RUN_DIR:-/run/mzd-init}"
SHM_CAM="${MZD_DIAG_SHM_CAM:-/run/mzd/camera.shm}"
BTCTL_CMD="${MZD_DIAG_BTCTL_CMD:-/usr/bin/bluetoothctl}"
BLUEZ_DIR="${MZD_DIAG_BLUEZ_DIR:-/var/lib/bluetooth}"
CLK_SUMMARY_FILE="${MZD_DIAG_CLK_SUMMARY:-/sys/kernel/debug/clk/clk_summary}"
IW_CMD="${MZD_DIAG_IW_CMD:-/usr/bin/iw}"
WLCORE_DEBUG_ROOT="${MZD_DIAG_WLCORE_ROOT:-/sys/kernel/debug/ieee80211}"
WIFI_AUTO_CH_LOG="${MZD_DIAG_WIFI_AUTO_CH_LOG:-/run/mzd-init/wifi-auto-channel}"
WIFI_CH_FILE="${MZD_DIAG_WIFI_CH_FILE:-/run/mzd-init/wifi-channel}"
SSI1_REGMAP_FILE="${MZD_DIAG_SSI1_REGMAP:-/sys/kernel/debug/regmap/2028000.ssi/registers}"
THERMAL_FILE="${MZD_DIAG_THERMAL_FILE:-/sys/class/thermal/thermal_zone0/temp}"
PCM_STATUS_FILE="${MZD_DIAG_PCM_STATUS_FILE:-/proc/asound/card0/pcm0p/sub0/status}"
PROC_UPTIME_FILE="${MZD_DIAG_PROC_UPTIME:-/proc/uptime}"
PROC_CMDLINE_FILE="${MZD_DIAG_PROC_CMDLINE:-/proc/cmdline}"
PROC_INTERRUPTS_FILE="${MZD_DIAG_PROC_INTERRUPTS:-/proc/interrupts}"
PROC_MOUNTS_FILE="${MZD_DIAG_PROC_MOUNTS:-/proc/mounts}"
PID_FILE="${MZD_DIAG_PID_FILE:-${RUN_DIR}/drive-diag.pid}"
FLUSHED_MARKER="${MZD_DIAG_FLUSHED_MARKER:-${RUN_DIR}/drive-diag-flushed}"
STARTUP_HEAVY_MIN_UPTIME_S="${MZD_DIAG_STARTUP_HEAVY_MIN_UPTIME_S:-15}"
case "$STARTUP_HEAVY_MIN_UPTIME_S" in
    ''|*[!0-9]*) STARTUP_HEAVY_MIN_UPTIME_S=15 ;;
esac
WLCORE_POST_UPTIME_S="${MZD_DIAG_WLCORE_POST_UPTIME_S:-90}"
case "$WLCORE_POST_UPTIME_S" in
    ''|*[!0-9]*) WLCORE_POST_UPTIME_S=90 ;;
esac
WIFI_1HZ_WINDOW_S="${MZD_DIAG_WIFI_1HZ_WINDOW_S:-120}"
case "$WIFI_1HZ_WINDOW_S" in
    ''|*[!0-9]*) WIFI_1HZ_WINDOW_S=120 ;;
esac
WIFI_1HZ_HB_S="${MZD_DIAG_WIFI_1HZ_HB_S:-30}"
case "$WIFI_1HZ_HB_S" in
    ''|*[!0-9]*) WIFI_1HZ_HB_S=30 ;;
esac
[ "$WIFI_1HZ_HB_S" -lt 1 ] && WIFI_1HZ_HB_S=1
LOCK_DIR="${MZD_CMUBOOT_LOCK_DIR:-/run/mzd-init/cmuboot-rw.lock}"
USB_FAT32_LOCK="${MZD_USB_FAT32_LOCK:-/run/mzd-init/usb-fat32.lock}"
LOCK_TIMEOUT_S="${MZD_DIAG_LOCK_TIMEOUT_S:-8}"
case "$LOCK_TIMEOUT_S" in
    ''|*[!0-9]*) LOCK_TIMEOUT_S=8 ;;
esac

# Persist chosen boot-NNN & incremental flush offsets strictly OUTSIDE STAGE_DIR
# (stage_ram_snapshot wipes STAGE_DIR!).
# Real CMU mode persists in tmpfs /run/mzd-init/{diag-boot-id,diag-offsets} and /tmp/* for the
# entire boot; offline --dir mode uses MZD_DIAG_* overrides when given or ephemeral per-process paths.
EPHEMERAL_SESSION_FILE=0
EPHEMERAL_OFFSETS_DIR=0
EPHEMERAL_WIFI_1HZ_LOG=0
EPHEMERAL_WLCORE_POST90=0
if [ "$DIR_MODE" -eq 1 ]; then
    if [ -n "${MZD_DIAG_SESSION_FILE:-}" ]; then
        SESSION_FILE="$MZD_DIAG_SESSION_FILE"
    else
        SESSION_FILE="${STAGE_DIR}.session.$$"
        EPHEMERAL_SESSION_FILE=1
    fi
    if [ -n "${MZD_DIAG_OFFSETS_DIR:-}" ]; then
        OFFSETS_DIR="$MZD_DIAG_OFFSETS_DIR"
    else
        OFFSETS_DIR="${STAGE_DIR}.offsets.$$"
        EPHEMERAL_OFFSETS_DIR=1
    fi
    if [ -n "${MZD_DIAG_WIFI_1HZ_LOG:-}" ]; then
        WIFI_1HZ_LOG="$MZD_DIAG_WIFI_1HZ_LOG"
    else
        WIFI_1HZ_LOG="${STAGE_DIR}.wifi-1hz.$$"
        EPHEMERAL_WIFI_1HZ_LOG=1
    fi
    if [ -n "${MZD_DIAG_WLCORE_POST90:-}" ]; then
        WLCORE_POST90_CACHE="$MZD_DIAG_WLCORE_POST90"
    else
        WLCORE_POST90_CACHE="${STAGE_DIR}.wlcore-post90.$$"
        EPHEMERAL_WLCORE_POST90=1
    fi
else
    SESSION_FILE="${MZD_DIAG_SESSION_FILE:-${RUN_DIR}/diag-boot-id}"
    OFFSETS_DIR="${MZD_DIAG_OFFSETS_DIR:-${RUN_DIR}/diag-offsets}"
    WIFI_1HZ_LOG="${MZD_DIAG_WIFI_1HZ_LOG:-/tmp/wifi-1hz.jsonl}"
    WLCORE_POST90_CACHE="${MZD_DIAG_WLCORE_POST90:-/tmp/drive-diag-wlcore-post90.txt}"
fi

POLL_INTERVAL_US="${MZD_DIAG_POLL_US:-500000}"
DORMANT_SLEEP_S="${MZD_DIAG_DORMANT_SLEEP_S:-5}"
DORMANT_POLL_US="${MZD_DIAG_DORMANT_POLL_US:-}"
case "$POLL_INTERVAL_US" in ''|*[!0-9]*) POLL_INTERVAL_US=500000 ;; esac
[ "$POLL_INTERVAL_US" -lt 1000 ] && POLL_INTERVAL_US=1000
[ "$POLL_INTERVAL_US" -gt 60000000 ] && POLL_INTERVAL_US=60000000
case "$DORMANT_SLEEP_S" in ''|*[!0-9]*) DORMANT_SLEEP_S=5 ;; esac
case "$DORMANT_POLL_US" in ''|*[!0-9]*) DORMANT_POLL_US="" ;; esac
[ "$DORMANT_SLEEP_S" -lt 1 ] && DORMANT_SLEEP_S=1

# Single wall-clock timebase (ms): derive all loop tick counts from POLL_INTERVAL_US
# so tuning poll cadence never silently drifts intervals (while preserving explicit
# MZD_DIAG_FLUSH_MS and MZD_DIAG_*_TICKS test overrides).
TELEM_INTERVAL_MS=10000          # 10 s telemetry JSONL sample
FLUSH_INTERVAL_MS="${MZD_DIAG_FLUSH_MS:-30000}"  # 30 s periodic USB flush (idle; avoids ~7.5 s FAT32 remount churn)
case "$FLUSH_INTERVAL_MS" in ''|*[!0-9]*) FLUSH_INTERVAL_MS=30000 ;; esac
[ "$FLUSH_INTERVAL_MS" -lt 1000 ] && FLUSH_INTERVAL_MS=1000
[ "$FLUSH_INTERVAL_MS" -gt 600000 ] && FLUSH_INTERVAL_MS=600000
ACTIVE_FLUSH_INTERVAL_MS="${MZD_DIAG_ACTIVE_FLUSH_MS:-$FLUSH_INTERVAL_MS}"  # 30 s periodic USB flush (active audio)
case "$ACTIVE_FLUSH_INTERVAL_MS" in ''|*[!0-9]*) ACTIVE_FLUSH_INTERVAL_MS="$FLUSH_INTERVAL_MS" ;; esac
[ "$ACTIVE_FLUSH_INTERVAL_MS" -lt 1000 ] && ACTIVE_FLUSH_INTERVAL_MS=1000
[ "$ACTIVE_FLUSH_INTERVAL_MS" -gt 600000 ] && ACTIVE_FLUSH_INTERVAL_MS=600000
CPRXD_CHECK_INTERVAL_MS=1000     # 1 s cprxd audio open/error check
REV_EXIT_DELAY_MS=2000           # 2 s post-Reverse calm before 1-shot heavy snapshot
WIFI_1HZ_INTERVAL_MS="${MZD_DIAG_WIFI_1HZ_MS:-1000}"  # 1 s high-res Wi-Fi spike telemetry
case "$WIFI_1HZ_INTERVAL_MS" in ''|*[!0-9]*) WIFI_1HZ_INTERVAL_MS=1000 ;; esac
[ "$WIFI_1HZ_INTERVAL_MS" -lt 200 ] && WIFI_1HZ_INTERVAL_MS=200
[ "$WIFI_1HZ_INTERVAL_MS" -gt 60000 ] && WIFI_1HZ_INTERVAL_MS=60000

TICKS_OUT=1
_ms_to_poll_ticks() {
    _mtp_ms="$1"
    _mtp_ticks=$(( (_mtp_ms * 1000 + POLL_INTERVAL_US - 1) / POLL_INTERVAL_US ))
    [ "$_mtp_ticks" -lt 1 ] && _mtp_ticks=1
    TICKS_OUT="$_mtp_ticks"
}

_resolve_poll_ticks() {
    _rpt_override="$1"
    _rpt_ms="$2"
    case "$_rpt_override" in
        ''|*[!0-9]*)
            _ms_to_poll_ticks "$_rpt_ms"
            ;;
        *)
            if [ "$_rpt_override" -lt 1 ]; then
                TICKS_OUT=1
            else
                TICKS_OUT="$_rpt_override"
            fi
            ;;
    esac
}

_resolve_poll_ticks "${MZD_DIAG_TELEM_TICKS:-}" "$TELEM_INTERVAL_MS"
TELEM_TICKS="$TICKS_OUT"
_resolve_poll_ticks "${MZD_DIAG_FLUSH_TICKS:-}" "$FLUSH_INTERVAL_MS"
FLUSH_TICKS="$TICKS_OUT"
if [ -n "${MZD_DIAG_ACTIVE_FLUSH_TICKS:-}" ]; then
    _resolve_poll_ticks "$MZD_DIAG_ACTIVE_FLUSH_TICKS" "$ACTIVE_FLUSH_INTERVAL_MS"
    ACTIVE_FLUSH_TICKS="$TICKS_OUT"
elif [ -n "${MZD_DIAG_FLUSH_TICKS:-}" ]; then
    ACTIVE_FLUSH_TICKS="$FLUSH_TICKS"
else
    _ms_to_poll_ticks "$ACTIVE_FLUSH_INTERVAL_MS"
    ACTIVE_FLUSH_TICKS="$TICKS_OUT"
fi
_resolve_poll_ticks "${MZD_DIAG_CPRXD_CHECK_TICKS:-}" "$CPRXD_CHECK_INTERVAL_MS"
CPRXD_CHECK_TICKS="$TICKS_OUT"
_resolve_poll_ticks "${MZD_DIAG_REV_EXIT_DELAY_TICKS:-}" "$REV_EXIT_DELAY_MS"
REV_EXIT_HEAVY_DELAY_TICKS="$TICKS_OUT"
_resolve_poll_ticks "${MZD_DIAG_WIFI_1HZ_TICKS:-}" "$WIFI_1HZ_INTERVAL_MS"
WIFI_1HZ_TICKS="$TICKS_OUT"
CR=$(printf '\r')

MAX_BOOT_DIRS="${MZD_DIAG_MAX_BOOTS:-50}"
MIN_FREE_KB="${MZD_DIAG_MIN_FREE_KB:-65536}"  # 64 MiB free-space floor on USB
case "$MIN_FREE_KB" in ''|*[!0-9]*) MIN_FREE_KB=65536 ;; esac
ADV_LOG_MAX_BYTES=131072
LOG_COPY_MAX_BYTES=33554432     # 32 MiB (fits 3-4+ hour continuous road trip without losing start)
TELEM_LOG_MAX_BYTES=16777216    # 16 MiB (>30 hours @ 5s cadence)
TELEM_LOG_TRIM_KEEP_BYTES=12582912  # Keep 12 MiB when trimming at 16 MiB
WIFI_1HZ_LOG_MAX_BYTES=4194304  # 4 MiB RAM cap for 1 Hz Wi-Fi spike telemetry
WIFI_1HZ_LOG_TRIM_KEEP_BYTES=3145728  # Keep 3 MiB when trimming at 4 MiB
FLIGHT_REC_MAX_BYTES=262144     # 256 KiB rendered text cap for `mzdctl diag` 64 KiB ring
GUEST_LOG_MAX_FILES=16

# USB log root directory (defaults strictly to `mzd-drive-logs`, optional safe MZD_DIAG_ROOT_DIR override).
if [ -n "${MZD_DIAG_ROOT_DIR:-}" ]; then
    case "$MZD_DIAG_ROOT_DIR" in
        ''|.|..|*/*|*[!A-Za-z0-9._-]*)
            DIAG_ROOT_NAME="mzd-drive-logs"
            ;;
        *)
            DIAG_ROOT_NAME="$MZD_DIAG_ROOT_DIR"
            ;;
    esac
else
    DIAG_ROOT_NAME="mzd-drive-logs"
fi

has_diag_marker() {
    dm_dir="$1"
    [ -f "$dm_dir/MZD_DRIVE_DIAG" ] && [ ! -L "$dm_dir/MZD_DRIVE_DIAG" ]
}

STOP_REQ=0
FLUSH_REQ=0
SLEEP_PID=""
LOCK_HELD=0
MOUNTED_BY_US=0
MOUNTED_RW=0
DIAG_ATTACHED=0
BOOT_SESSION_DIR=""
CUR_CRASH_CNT=0
CUR_CPRXD_AUDIO_CNT=0
PID_FILE_OWNED=0

cleanup_stage_dir() {
    case "$STAGE_DIR" in
        ''|'/') ;;
        *) rm -rf "$STAGE_DIR" 2>/dev/null || true ;;
    esac
}

is_mountpoint_active() {
    _ima_mp="$1"
    [ -n "$_ima_mp" ] && [ -r "$PROC_MOUNTS_FILE" ] || return 1
    while read -r _ima_src _ima_tgt _ima_rest; do
        if [ "$_ima_tgt" = "$_ima_mp" ]; then
            return 0
        fi
    done < "$PROC_MOUNTS_FILE" 2>/dev/null
    return 1
}

# Zero-fork `/proc/mounts` check: returns 0 iff `$1` is already mounted `ro` elsewhere
# (e.g. `mzdd`'s `/run/mzd/usb-bundle/sdXN` RO bundle mount). Allows `--locked-flush`
# to skip the doomed initial `mount -o rw` (eliminating Linux 7 VFS
# `Can't mount, would change RO state` dmesg spam on every flush) and cleanly
# mount `ro` -> `remount,rw` -> flush -> `sync` -> `remount,ro` -> `umount`.
is_dev_mounted_ro() {
    _imr_dev="$1"
    [ -n "$_imr_dev" ] && [ -r "$PROC_MOUNTS_FILE" ] || return 1
    while read -r _imr_src _imr_tgt _imr_fs _imr_opts _imr_rest; do
        if [ "$_imr_src" = "$_imr_dev" ]; then
            case ",${_imr_opts}," in
                *,ro,*) return 0 ;;
            esac
        fi
    done < "$PROC_MOUNTS_FILE" 2>/dev/null
    return 1
}

mount_diag_dev_rw() {
    _mdd_dev="$1"
    MOUNTED_BY_US=0
    MOUNTED_RW=0
    if is_dev_mounted_ro "$_mdd_dev"; then
        if mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$_mdd_dev" "$MNT_DIR" 2>/dev/null; then
            MOUNTED_BY_US=1
            if mount -o remount,rw,noatime,sync,nosuid,nodev,noexec "$MNT_DIR" 2>/dev/null; then
                MOUNTED_RW=1
                return 0
            fi
        fi
        return 1
    fi
    if mount -t vfat -o rw,noatime,sync,nosuid,nodev,noexec "$_mdd_dev" "$MNT_DIR" 2>/dev/null; then
        MOUNTED_BY_US=1
        MOUNTED_RW=1
        return 0
    elif mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$_mdd_dev" "$MNT_DIR" 2>/dev/null; then
        # Fallback for races where another consumer mounted `$_mdd_dev` RO between our
        # `/proc/mounts` check and `mount -o rw` (e.g. concurrent `mzdd` bundle attach).
        MOUNTED_BY_US=1
        if mount -o remount,rw,noatime,sync,nosuid,nodev,noexec "$MNT_DIR" 2>/dev/null; then
            MOUNTED_RW=1
            return 0
        fi
    fi
    return 1
}

cleanup_mount() {
    if [ "$MOUNTED_BY_US" -eq 1 ]; then
        if [ "$MOUNTED_RW" -eq 1 ]; then
            # VFAT is mounted with `-o sync` and `mount -o remount,ro` atomically flushes that
            # superblock via kernel `sync_filesystem(sb)` without stalling `mmcblk0p4`. Reserve
            # global `sync` strictly as fallback on `remount,ro` failure or `FAST_SHUTDOWN=1`!
            remount_ro_ok=0
            for _r in 1 2 3; do
                if mount -o remount,ro,noatime,nosuid,nodev,noexec "$MNT_DIR" 2>/dev/null \
                    || mount -o remount,ro "$MNT_DIR" 2>/dev/null; then
                    remount_ro_ok=1
                    break
                fi
                usleep 50000 2>/dev/null || sleep 1
            done
            if [ "$remount_ro_ok" -ne 1 ]; then
                echo "DRIVE_DIAG_WARN: remount,ro failed for $MNT_DIR after 3 retries" >&2
                sync
            elif [ "${FAST_SHUTDOWN:-0}" = "1" ]; then
                sync
            fi
        fi
        umount_ok=0
        for _u in 1 2 3; do
            if umount "$MNT_DIR" 2>/dev/null; then
                umount_ok=1
                break
            fi
            usleep 50000 2>/dev/null || sleep 1
        done
        if [ "$umount_ok" -ne 1 ]; then
            echo "DRIVE_DIAG_WARN: umount failed for $MNT_DIR after 3 retries" >&2
        fi
        MOUNTED_BY_US=0
        MOUNTED_RW=0
    fi
    if [ "$LOCK_HELD" -eq 1 ]; then
        release_cmuboot_rw_lock "$LOCK_DIR"
        LOCK_HELD=0
    fi
    if [ -z "$LOCKED_ACTION" ] && [ "$EPHEMERAL_SESSION_FILE" -eq 1 ] && [ -n "$SESSION_FILE" ]; then
        rm -f "$SESSION_FILE" 2>/dev/null || true
    fi
    if [ -z "$LOCKED_ACTION" ] && [ "$EPHEMERAL_OFFSETS_DIR" -eq 1 ] && [ -n "$OFFSETS_DIR" ]; then
        case "$OFFSETS_DIR" in ''|'/') ;; *) rm -rf "$OFFSETS_DIR" 2>/dev/null || true ;; esac
    fi
    if [ -z "$LOCKED_ACTION" ] && [ "$EPHEMERAL_WIFI_1HZ_LOG" -eq 1 ] && [ -n "$WIFI_1HZ_LOG" ]; then
        rm -f "$WIFI_1HZ_LOG" "${WIFI_1HZ_LOG}.trim" 2>/dev/null || true
    fi
    if [ -z "$LOCKED_ACTION" ] && [ "$EPHEMERAL_WLCORE_POST90" -eq 1 ] && [ -n "$WLCORE_POST90_CACHE" ]; then
        rm -f "$WLCORE_POST90_CACHE" 2>/dev/null || true
    fi
    if [ -z "$LOCKED_ACTION" ] && [ -n "$PROBE_SEEN_FILE" ]; then
        rm -f "$PROBE_SEEN_FILE" 2>/dev/null || true
    fi
    if [ -z "$LOCKED_ACTION" ] && [ "$PID_FILE_OWNED" -eq 1 ] && [ -n "$PID_FILE" ] && [ ! -L "$PID_FILE" ]; then
        _pf_cur=""
        if [ -r "$PID_FILE" ]; then
            IFS= read -r _pf_cur < "$PID_FILE" 2>/dev/null || _pf_cur=""
            _pf_cur="${_pf_cur%"$CR"}"
        fi
        if [ "$_pf_cur" = "$$" ] || [ -z "$_pf_cur" ]; then
            rm -f "$PID_FILE" 2>/dev/null || true
        fi
        PID_FILE_OWNED=0
    fi
    if [ -z "$LOCKED_ACTION" ]; then
        cleanup_stage_dir
    fi
}

write_pid_file_atomic() {
    [ -z "$LOCKED_ACTION" ] && [ "$RUN_ONCE" != "1" ] || return 0
    [ -n "$PID_FILE" ] && [ ! -L "$PID_FILE" ] || return 0
    if [ -n "$FLUSHED_MARKER" ] && [ ! -L "$FLUSHED_MARKER" ]; then
        rm -f "$FLUSHED_MARKER" 2>/dev/null || true
    fi
    _wp_dir=$(dirname "$PID_FILE")
    mkdir -p "$_wp_dir" 2>/dev/null || return 0
    _wp_tmp="${PID_FILE}.tmp.$$"
    rm -f "$_wp_tmp" 2>/dev/null || true
    if printf '%s\n' "$$" > "$_wp_tmp" 2>/dev/null; then
        if mv -f "$_wp_tmp" "$PID_FILE" 2>/dev/null; then
            PID_FILE_OWNED=1
        else
            rm -f "$_wp_tmp" 2>/dev/null || true
        fi
    else
        rm -f "$_wp_tmp" 2>/dev/null || true
    fi
}

_count_cprxd_audio_events() {
    CUR_CPRXD_AUDIO_CNT=0
    _ca_log="${LOG_SRC_DIR}/cprxd.log"
    [ -f "$_ca_log" ] && [ ! -L "$_ca_log" ] && [ -r "$_ca_log" ] || return 0
    CUR_CPRXD_AUDIO_CNT=$(awk '/CARPLAY_OPEN_AUDIO|SETUP_AUDIO_FAILED|AUDIO_RX_ERR/ { c++ } END { print c + 0 }' "$_ca_log" 2>/dev/null || echo 0)
    case "$CUR_CPRXD_AUDIO_CNT" in
        ''|*[!0-9]*) CUR_CPRXD_AUDIO_CNT=0 ;;
    esac
}

stamp_flushed_marker() {
    if [ -n "$FLUSHED_MARKER" ] && [ ! -L "$FLUSHED_MARKER" ]; then
        _fm_dir=$(dirname "$FLUSHED_MARKER")
        mkdir -p "$_fm_dir" 2>/dev/null || true
        _fm_tmp="${FLUSHED_MARKER}.tmp.$$"
        rm -f "$_fm_tmp" 2>/dev/null || true
        if printf '1\n' > "$_fm_tmp" 2>/dev/null; then
            mv -f "$_fm_tmp" "$FLUSHED_MARKER" 2>/dev/null || rm -f "$_fm_tmp" 2>/dev/null || true
        else
            rm -f "$_fm_tmp" 2>/dev/null || true
        fi
    fi
}

handle_usr1_flush() {
    while [ "$FLUSH_REQ" -eq 1 ] && [ "$STOP_REQ" -eq 0 ]; do
        FLUSH_REQ=0
        if [ "$DIAG_ATTACHED" -eq 1 ]; then
            FAST_SHUTDOWN=1
            append_telemetry_sample
            flush_if_attached || true
            FAST_SHUTDOWN=0
        fi
    done
    # Only stamp `drive-diag-flushed` here if `SIGTERM` hasn't superseded us (if `STOP_REQ=1`,
    # the final shutdown exit path stamps the marker strictly after its last flush completes!).
    if [ "$STOP_REQ" -eq 0 ]; then
        stamp_flushed_marker
    fi
}

on_term() {
    STOP_REQ=1
    [ -n "$SLEEP_PID" ] && kill "$SLEEP_PID" 2>/dev/null || true
}
on_usr1() {
    FLUSH_REQ=1
    [ -n "$SLEEP_PID" ] && kill "$SLEEP_PID" 2>/dev/null || true
}
trap on_term TERM INT HUP
trap on_usr1 USR1
trap cleanup_mount EXIT

active_sleep() {
    [ "$STOP_REQ" -eq 0 ] && [ "$FLUSH_REQ" -eq 0 ] || return 0
    if command -v usleep >/dev/null 2>&1; then
        usleep "$POLL_INTERVAL_US" &
    elif [ "$POLL_INTERVAL_US" -le 100000 ] 2>/dev/null; then
        sleep 0.05 2>/dev/null &
    else
        sleep 0.5 2>/dev/null &
    fi
    SLEEP_PID=$!
    if [ "$STOP_REQ" -ne 0 ] || [ "$FLUSH_REQ" -ne 0 ]; then
        kill "$SLEEP_PID" 2>/dev/null || true
    fi
    wait "$SLEEP_PID" 2>/dev/null || true
    SLEEP_PID=""
}

dormant_sleep() {
    [ "$STOP_REQ" -eq 0 ] && [ "$FLUSH_REQ" -eq 0 ] || return 0
    if [ -n "$DORMANT_POLL_US" ] && [ "$DORMANT_POLL_US" -gt 0 ] 2>/dev/null; then
        usleep "$DORMANT_POLL_US" 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    else
        sleep "$DORMANT_SLEEP_S" &
        SLEEP_PID=$!
        if [ "$STOP_REQ" -ne 0 ] || [ "$FLUSH_REQ" -ne 0 ]; then
            kill "$SLEEP_PID" 2>/dev/null || true
        fi
        wait "$SLEEP_PID" 2>/dev/null || true
        SLEEP_PID=""
    fi
}

read_uptime() {
    if [ -r "$PROC_UPTIME_FILE" ] && [ ! -L "$PROC_UPTIME_FILE" ]; then
        _up_sec=""
        if read -r _up_sec _ < "$PROC_UPTIME_FILE" 2>/dev/null && [ -n "$_up_sec" ]; then
            _up_sec="${_up_sec%"$CR"}"
            printf '%s\n' "$_up_sec"
            return 0
        fi
    fi
    echo "0"
}

# Pure-shell integer uptime reader (octal-safe, zero forks). Sets UPTIME_INT_OUT.
UPTIME_INT_OUT=0
read_uptime_int() {
    UPTIME_INT_OUT=0
    [ -r "$PROC_UPTIME_FILE" ] && [ ! -L "$PROC_UPTIME_FILE" ] || return 1
    _ui_raw=""
    read -r _ui_raw _ < "$PROC_UPTIME_FILE" 2>/dev/null || return 1
    _ui_raw="${_ui_raw%"$CR"}"
    _ui_int="${_ui_raw%%.*}"
    # Strip leading zeros safely (avoid octal interpretation in POSIX sh arithmetic).
    while [ "${#_ui_int}" -gt 1 ]; do
        case "$_ui_int" in
            0*) _ui_int="${_ui_int#0}" ;;
            *) break ;;
        esac
    done
    case "$_ui_int" in
        ''|*[!0-9]*) return 1 ;;
    esac
    UPTIME_INT_OUT="$_ui_int"
    return 0
}

# Defer startup/early-attach heavy hardware probes (`bluetoothctl`, `i2cdump`, `media-ctl`,
# `amixer`, `clk_summary`) until kernel uptime >= STARTUP_HEAVY_MIN_UPTIME_S (default 15 s)
# so `drive-diag.sh` never contends with cold Home reveal or initial CarPlay connect!
# Immediate in `--once` mode, when min_uptime == 0, or on non-Linux dev hosts lacking `/proc/uptime`.
startup_heavy_ready() {
    [ "$RUN_ONCE" = "1" ] && return 0
    [ "$STARTUP_HEAVY_MIN_UPTIME_S" -le 0 ] && return 0
    read_uptime_int || return 0
    [ "$UPTIME_INT_OUT" -ge "$STARTUP_HEAVY_MIN_UPTIME_S" ]
}

# Post-settle 1-shot WL1273 radio snapshot gate (default uptime >= 90 s; returns 1 when
# `/proc/uptime` is unavailable so non-Linux host tests without mock uptime stay quiet).
wlcore_post90_ready() {
    [ "$WLCORE_POST_UPTIME_S" -gt 0 ] || return 1
    read_uptime_int || return 1
    [ "$UPTIME_INT_OUT" -ge "$WLCORE_POST_UPTIME_S" ]
}

# Returns 0 iff `${LOG_SRC_DIR}/cprxd.log` (checked after optional rotated `.prev`) shows a
# live CarPlay session (`SESSION_CONNECTED` after the last `SESSION_DISCONNECTED` /
# `SESSION_ENDED` / `SESSION_STOP` / `DAEMON_START` / `DAEMON_SHUTDOWN`). Uses one `awk`
# pass over validated non-symlink files (~10 ms even on 4 MiB road-trip logs).
is_carplay_session_live() {
    _cp_prev="${LOG_SRC_DIR}/cprxd.log.prev"
    _cp_cur="${LOG_SRC_DIR}/cprxd.log"
    set --
    if [ -f "$_cp_prev" ] && [ ! -L "$_cp_prev" ] && [ -r "$_cp_prev" ]; then
        set -- "$@" "$_cp_prev"
    fi
    if [ -f "$_cp_cur" ] && [ ! -L "$_cp_cur" ] && [ -r "$_cp_cur" ]; then
        set -- "$@" "$_cp_cur"
    fi
    [ "$#" -gt 0 ] || return 1
    awk '
        /SESSION_DISCONNECTED|SESSION_ENDED|SESSION_STOP|DAEMON_START|DAEMON_SHUTDOWN/ { live = 0; next }
        /SESSION_CONNECTED/ { live = 1 }
        END { exit(live == 1 ? 0 : 1) }
    ' "$@" 2>/dev/null
}

# Pure-shell zero-fork Reverse check (flag file + GPIO43 only; NEVER runs `dd|od|awk`)
# used in both dormant mode and the steady-state active loop so polling NEVER creates fork storms.
CUR_REV=0
is_reverse_fast_active() {
    CUR_REV=0
    if [ -f "$REV_FILE" ] && [ ! -L "$REV_FILE" ] && [ -r "$REV_FILE" ]; then
        _rf_v=""
        read -r _rf_v < "$REV_FILE" 2>/dev/null || _rf_v=""
        _rf_v="${_rf_v%"$CR"}"
        case "$_rf_v" in
            1|true|TRUE|on|ON) CUR_REV=1; return 0 ;;
            *) CUR_REV=0; return 1 ;;
        esac
    fi
    if [ -f "$GPIO43_FILE" ] && [ ! -L "$GPIO43_FILE" ] && [ -r "$GPIO43_FILE" ]; then
        _rf_v=""
        read -r _rf_v < "$GPIO43_FILE" 2>/dev/null || _rf_v=""
        _rf_v="${_rf_v%"$CR"}"
        if [ "$_rf_v" = "1" ]; then
            CUR_REV=1
            return 0
        fi
    fi
    return 1
}

read_shm_demand() {
    if [ -f "$SHM_CAM" ] && [ ! -L "$SHM_CAM" ] && [ -r "$SHM_CAM" ]; then
        w=$(dd if="$SHM_CAM" bs=4 skip=7 count=1 2>/dev/null | od -tx4 2>/dev/null | awk 'NR==1 { print $2 }')
        case "$w" in
            ""|00000000) echo "0"; return 0 ;;
            *) echo "1"; return 0 ;;
        esac
    fi
    echo "absent"
}

is_pcm_audio_running() {
    if [ -f "$PCM_STATUS_FILE" ] && [ ! -L "$PCM_STATUS_FILE" ] && [ -r "$PCM_STATUS_FILE" ]; then
        while IFS= read -r _pcm_line; do
            case "$_pcm_line" in
                *RUNNING*) return 0 ;;
            esac
        done < "$PCM_STATUS_FILE" 2>/dev/null || true
    fi
    return 1
}

_count_crash_files() {
    CUR_CRASH_CNT=0
    for cf in "$LOG_SRC_DIR"/crash-*.txt; do
        [ -f "$cf" ] && [ ! -L "$cf" ] || continue
        CUR_CRASH_CNT=$((CUR_CRASH_CNT + 1))
    done
}

count_crash_files() {
    _count_crash_files
    echo "$CUR_CRASH_CNT"
}

# Read SSI1 SCR(0x02028010), STCR(0x0202801c), SRCR(0x02028020) safely without bus-aborting
# when SSI1 ipg clock is gated off in CCM_CCGR5[19:18]. Prints 3 tokens: "<scr> <stcr> <srcr>"
# where each token is "0x..." or "null".
read_ssi1_regs_triple() {
    r_scr="null"
    r_stcr="null"
    r_srcr="null"
    if [ -n "${MZD_DIAG_SSI1_REGS_CMD:-}" ]; then
        raw_s=$("$MZD_DIAG_SSI1_REGS_CMD" 2>/dev/null || true)
        eval "$(printf '%s\n' "$raw_s" | awk '
            {
                for (i = 1; i <= NF; i++) {
                    if ($i ~ /SCR\(0x02028010\)=0[xX][0-9A-Fa-f]+/) {
                        v = $i; sub(/^.*=/, "", v); scr = v
                    } else if ($i ~ /STCR\(0x0202801c\)=0[xX][0-9A-Fa-f]+/) {
                        v = $i; sub(/^.*=/, "", v); stcr = v
                    } else if ($i ~ /SRCR\(0x02028020\)=0[xX][0-9A-Fa-f]+/) {
                        v = $i; sub(/^.*=/, "", v); srcr = v
                    }
                }
            }
            END {
                if (scr != "") printf "r_scr=%s\n", scr
                if (stcr != "") printf "r_stcr=%s\n", stcr
                if (srcr != "") printf "r_srcr=%s\n", srcr
            }
        ')"
    elif command -v devmem >/dev/null 2>&1 && [ -c /dev/mem ]; then
        ccgr5=$(devmem 0x020c407c 2>/dev/null | head -n 1 | tr -d '\r\n ')
        case "$ccgr5" in
            0x[0-9A-Fa-f]*|0X[0-9A-Fa-f]*)
                if [ "$(( ccgr5 & 0x000c0000 ))" -ne 0 ] 2>/dev/null; then
                    v_scr=$(devmem 0x02028010 2>/dev/null | head -n 1 | tr -d '\r\n ')
                    v_stcr=$(devmem 0x0202801c 2>/dev/null | head -n 1 | tr -d '\r\n ')
                    v_srcr=$(devmem 0x02028020 2>/dev/null | head -n 1 | tr -d '\r\n ')
                    case "$v_scr" in 0x[0-9A-Fa-f]*|0X[0-9A-Fa-f]*) r_scr="$v_scr" ;; esac
                    case "$v_stcr" in 0x[0-9A-Fa-f]*|0X[0-9A-Fa-f]*) r_stcr="$v_stcr" ;; esac
                    case "$v_srcr" in 0x[0-9A-Fa-f]*|0X[0-9A-Fa-f]*) r_srcr="$v_srcr" ;; esac
                fi
                ;;
        esac
    fi
    if [ "$r_scr" = "null" ] && [ -f "$SSI1_REGMAP_FILE" ] && [ ! -L "$SSI1_REGMAP_FILE" ] && [ -r "$SSI1_REGMAP_FILE" ]; then
        eval "$(awk '
            /^010:[[:space:]]*[0-9A-Fa-f]+/ { printf "r_scr=0x%s\n", $2 }
            /^01c:[[:space:]]*[0-9A-Fa-f]+/ { printf "r_stcr=0x%s\n", $2 }
            /^020:[[:space:]]*[0-9A-Fa-f]+/ { printf "r_srcr=0x%s\n", $2 }
        ' "$SSI1_REGMAP_FILE" 2>/dev/null)"
    fi
    printf '%s %s %s\n' "$r_scr" "$r_stcr" "$r_srcr"
}

capture_adv7180() {
    tag="$1"
    up=$(read_uptime)
    rev_v="absent"
    if [ -f "$REV_FILE" ] && [ ! -L "$REV_FILE" ] && [ -r "$REV_FILE" ]; then
        read -r rev_v < "$REV_FILE" 2>/dev/null || rev_v="absent"
        rev_v="${rev_v%"$CR"}"
    fi
    shm_v=$(read_shm_demand)
    g43_v="absent"
    if [ -f "$GPIO43_FILE" ] && [ ! -L "$GPIO43_FILE" ] && [ -r "$GPIO43_FILE" ]; then
        read -r g43_v < "$GPIO43_FILE" 2>/dev/null || g43_v="absent"
        g43_v="${g43_v%"$CR"}"
    fi

    # Bound ADV7180 register log so tmpfs never grows unbounded over long drives
    if [ -f "$ADV_LOG" ]; then
        adv_sz=$(wc -c < "$ADV_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
        case "$adv_sz" in
            ''|*[!0-9]*) adv_sz=0 ;;
        esac
        if [ "$adv_sz" -ge "$ADV_LOG_MAX_BYTES" ]; then
            tail -c 65536 "$ADV_LOG" > "${ADV_LOG}.trim" 2>/dev/null && mv -f "${ADV_LOG}.trim" "$ADV_LOG" 2>/dev/null || true
        fi
    fi

    {
        echo "=== ADV7180 [${tag}] uptime=${up}s reverse_active=${rev_v:-absent} shm_demand=${shm_v:-absent} gpio43=${g43_v:-absent} ==="
        if [ -n "${MZD_DIAG_I2CDUMP_CMD:-}" ]; then
            "$MZD_DIAG_I2CDUMP_CMD" 2>&1 || true
        elif command -v i2cdump >/dev/null 2>&1 && [ -c /dev/i2c-1 ]; then
            i2cdump -y -f 1 0x20 b 2>&1 || true
        else
            echo "(i2cdump or /dev/i2c-1 unavailable)"
        fi
        echo ""
    } >> "$ADV_LOG" 2>/dev/null
}

# Copy bounded tail of a regular non-symlink log file into destination
copy_bounded_log() {
    src="$1"
    dst="$2"
    max_b="${3:-$LOG_COPY_MAX_BYTES}"
    [ -f "$src" ] && [ ! -L "$src" ] && [ -r "$src" ] || return 0
    sz=$(wc -c < "$src" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
    case "$sz" in
        ''|*[!0-9]*) sz=0 ;;
    esac
    if [ "$sz" -gt "$max_b" ]; then
        tail -c "$max_b" "$src" > "$dst" 2>/dev/null || true
    else
        cp -f "$src" "$dst" 2>/dev/null || true
    fi
}

run_btctl() {
    if command -v timeout >/dev/null 2>&1; then
        timeout 3 "$BTCTL_CMD" 2>&1 || true
    else
        "$BTCTL_CMD" 2>&1 || true
    fi
}

# Dump TI WL12xx/WL18xx firmware statistics text counters (zero forks for debugfs dir layout;
# supports single-file `$wl_dir/fw_stats`, directory `$wl_dir/fw_stats/*`, AND real Linux 7.3.7
# `$wl_dir/wl12xx/fw_stats/*` / `$wl_dir/wl18xx/fw_stats/*`; never reads binary `fw_stats_raw`
# and never follows symlinks!).
_dump_wlcore_fw_stats() {
    _dw_dir="$1"
    _dw_found=0
    if [ -f "$_dw_dir/fw_stats" ] && [ ! -L "$_dw_dir/fw_stats" ] && [ -r "$_dw_dir/fw_stats" ]; then
        _dw_found=1
        echo "--- $_dw_dir/fw_stats ---"
        cat "$_dw_dir/fw_stats" 2>&1 || true
    fi
    for _dw_sd in "$_dw_dir/fw_stats" "$_dw_dir/wl12xx/fw_stats" "$_dw_dir/wl18xx/fw_stats"; do
        [ -d "$_dw_sd" ] && [ ! -L "$_dw_sd" ] || continue
        _dw_found=1
        echo "--- $_dw_sd ---"
        for _dw_f in "$_dw_sd"/*; do
            [ -f "$_dw_f" ] && [ ! -L "$_dw_f" ] && [ -r "$_dw_f" ] || continue
            _dw_bn="${_dw_f##*/}"
            case "$_dw_bn" in
                clear_fw_stats) continue ;;
            esac
            _dw_v=""
            if IFS= read -r _dw_v < "$_dw_f" 2>/dev/null; then
                _dw_v="${_dw_v%"$CR"}"
                printf '%s = %s\n' "$_dw_bn" "$_dw_v"
            fi
        done
    done
    if [ "$_dw_found" -eq 0 ]; then
        echo "($_dw_dir/fw_stats unavailable)"
    fi
}

# Shared radio-only dump (`iw station dump`, `iw survey dump`, `wlcore` state + `fw_stats`).
_dump_wlcore_radio_section() {
    echo "=== iw dev wlan0 station dump ==="
    if [ -x "$IW_CMD" ]; then
        "$IW_CMD" dev wlan0 station dump 2>&1 || true
    else
        echo "(iw not present)"
    fi
    echo "=== iw dev wlan0 survey dump ==="
    if [ -x "$IW_CMD" ]; then
        "$IW_CMD" dev wlan0 survey dump 2>&1 || true
    else
        echo "(iw not present)"
    fi
    echo "=== wlcore/driver_state & retry_count ==="
    wlcore_found=0
    for wl_dir in "$WLCORE_DEBUG_ROOT"/phy*/wlcore; do
        [ -d "$wl_dir" ] || continue
        wlcore_found=1
        echo "--- $wl_dir ---"
        if [ -f "$wl_dir/sleep_auth" ] && [ ! -L "$wl_dir/sleep_auth" ] && [ -r "$wl_dir/sleep_auth" ]; then
            printf 'sleep_auth = %s\n' "$(head -n 1 "$wl_dir/sleep_auth" 2>/dev/null | tr -d '\r\n ')"
        fi
        if [ -f "$wl_dir/retry_count" ] && [ ! -L "$wl_dir/retry_count" ] && [ -r "$wl_dir/retry_count" ]; then
            printf 'retry_count = %s\n' "$(head -n 1 "$wl_dir/retry_count" 2>/dev/null | tr -d '\r\n ')"
        fi
        if [ -f "$wl_dir/excessive_retries" ] && [ ! -L "$wl_dir/excessive_retries" ] && [ -r "$wl_dir/excessive_retries" ]; then
            printf 'excessive_retries = %s\n' "$(head -n 1 "$wl_dir/excessive_retries" 2>/dev/null | tr -d '\r\n ')"
        fi
        if [ -f "$wl_dir/vifs_state" ] && [ ! -L "$wl_dir/vifs_state" ] && [ -r "$wl_dir/vifs_state" ]; then
            echo "--- $wl_dir/vifs_state ---"
            cat "$wl_dir/vifs_state" 2>&1 || true
        fi
        if [ -f "$wl_dir/driver_state" ] && [ ! -L "$wl_dir/driver_state" ] && [ -r "$wl_dir/driver_state" ]; then
            echo "--- $wl_dir/driver_state ---"
            cat "$wl_dir/driver_state" 2>&1 || true
        fi
        _dump_wlcore_fw_stats "$wl_dir"
    done
    if [ "$wlcore_found" -eq 0 ]; then
        echo "($WLCORE_DEBUG_ROOT/phy*/wlcore unavailable)"
    fi
}

# Calm 1-shot post-settle (uptime >= 90 s) radio-only WL1273 snapshot (`wlcore-post90.txt`).
# Strictly ZERO bluetoothctl, ZERO i2cdump, ZERO amixer, ZERO media-ctl, ZERO devmem!
capture_wlcore_post90_snapshot() {
    _wp90_up=$(read_uptime)
    _wp90_tmp="${WLCORE_POST90_CACHE}.tmp.$$"
    rm -f "$_wp90_tmp" 2>/dev/null || true
    {
        echo "=== wlcore_post90 uptime=${_wp90_up}s ==="
        _dump_wlcore_radio_section
    } > "$_wp90_tmp" 2>/dev/null && mv -f "$_wp90_tmp" "$WLCORE_POST90_CACHE" 2>/dev/null || rm -f "$_wp90_tmp" 2>/dev/null || true
}

# Heavy hardware probe (bluetoothctl [skipped during live CarPlay], TLV320 i2cdump, media-ctl,
# amixer, aplay, clk_summary, iw survey, wlcore fw_stats).
# Runs ONLY at startup (deduplicated with audio probe), once on first CarPlay audio active, and
# at most once on Reverse exit so we NEVER hammer I2C-0 or BlueZ during a 3-hour drive!
capture_heavy_snapshot() {
    reason="${1:-startup}"
    up=$(read_uptime)
    cam_tmp="${HEAVY_CAM_CACHE}.tmp.$$"
    hw_tmp="${HEAVY_HW_CACHE}.tmp.$$"
    bt_devs_tmp="${HEAVY_HW_CACHE}.bt.$$"
    rm -f "$cam_tmp" "$hw_tmp" "$bt_devs_tmp" 2>/dev/null || true

    {
        echo "=== heavy_probe reason=${reason} uptime=${up}s ==="
        echo "=== media-ctl -p ==="
        if [ -x /usr/bin/media-ctl ]; then
            /usr/bin/media-ctl -p 2>&1 || true
        else
            echo "(media-ctl not present)"
        fi
        echo "=== camera pipeline mode ==="
        if [ -f "${RUN_DIR}/camera-pipeline-mode" ] && [ ! -L "${RUN_DIR}/camera-pipeline-mode" ] && [ -r "${RUN_DIR}/camera-pipeline-mode" ]; then
            cat "${RUN_DIR}/camera-pipeline-mode" 2>&1 || true
        else
            echo "(camera-pipeline-mode absent)"
        fi
        echo "=== active camera node (/dev/video6: ipu2_csi1 -> [ipu2_vdic ->] ipu2_ic_prp -> ipu2_ic_prpvf) ==="
        ls -la /dev/video6 2>&1 || true
        echo "=== /dev/video* & /dev/shm ==="
        ls -la /dev/video* /dev/shm 2>&1 || true
        echo "=== GLPR 64B header ($SHM_CAM) ==="
        if [ -f "$SHM_CAM" ] && [ ! -L "$SHM_CAM" ]; then
            od -tx4 -N 64 "$SHM_CAM" 2>&1 || true
        else
            echo "(camera SHM absent)"
        fi
    } > "$cam_tmp" 2>/dev/null && mv -f "$cam_tmp" "$HEAVY_CAM_CACHE" 2>/dev/null || rm -f "$cam_tmp" 2>/dev/null || true

    {
        echo "=== heavy_probe reason=${reason} uptime=${up}s ==="
        echo "=== bluetoothctl show ==="
        if is_carplay_session_live; then
            echo "(bluetoothctl skipped: live CarPlay session active — zero HCI/D-Bus probe)"
        elif [ -x "$BTCTL_CMD" ]; then
            printf 'show\ndevices\nquit\n' | run_btctl > "$bt_devs_tmp"
            cat "$bt_devs_tmp"
            echo "=== bluetoothctl devices Paired ==="
            printf 'devices Paired\nquit\n' | run_btctl > "${bt_devs_tmp}.p"
            cat "${bt_devs_tmp}.p"
            cat "${bt_devs_tmp}.p" >> "$bt_devs_tmp"
            rm -f "${bt_devs_tmp}.p" 2>/dev/null || true
            # Dump bluetoothctl info <MAC> for each discovered/paired device (strictly zero LinkKeys!)
            bt_macs=$(awk '
                {
                    for (i = 1; i <= NF; i++) {
                        if ($i ~ /^[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]$/) {
                            m = toupper($i)
                            if (i > 1 && $(i-1) == "Device" && !seen[m]) {
                                seen[m] = 1
                                count++
                                if (count <= 16) print m
                            }
                        }
                    }
                }
            ' "$bt_devs_tmp" 2>/dev/null || true)
            for mac in $bt_macs; do
                validate_bt_mac "$mac" || continue
                echo "=== bluetoothctl info ${mac} ==="
                printf 'info %s\nquit\n' "$mac" | run_btctl
            done
        else
            echo "(bluetoothctl not present)"
        fi
        echo "=== /var/lib/bluetooth listing (names/perms only; ZERO LinkKeys) ==="
        if [ -d "$BLUEZ_DIR" ]; then
            ls -la "$BLUEZ_DIR" "$BLUEZ_DIR"/* "$BLUEZ_DIR"/*/* 2>&1 || true
        else
            echo "($BLUEZ_DIR absent)"
        fi
        echo "=== WIFI_AUTO_CHANNEL ==="
        if [ -f "$WIFI_AUTO_CH_LOG" ] && [ ! -L "$WIFI_AUTO_CH_LOG" ] && [ -r "$WIFI_AUTO_CH_LOG" ]; then
            cat "$WIFI_AUTO_CH_LOG" 2>&1 || true
        else
            echo "($WIFI_AUTO_CH_LOG unavailable)"
        fi
        echo "=== iw dev wlan0 info ==="
        if [ -x "$IW_CMD" ]; then
            "$IW_CMD" dev wlan0 info 2>&1 || true
        else
            echo "(iw not present)"
        fi
        echo "=== iw dev wlan0 get power_save ==="
        if [ -x "$IW_CMD" ]; then
            "$IW_CMD" dev wlan0 get power_save 2>&1 || true
        else
            echo "(iw not present)"
        fi
        echo "=== iw reg get ==="
        if [ -x "$IW_CMD" ]; then
            "$IW_CMD" reg get 2>&1 || true
        else
            echo "(iw not present)"
        fi
        _dump_wlcore_radio_section
        echo "=== ip addr ==="
        ip addr 2>&1 || true
        echo "=== amixer -c 0 contents ==="
        if [ -x /usr/bin/amixer ]; then
            /usr/bin/amixer -c 0 contents 2>&1 || true
        else
            echo "(amixer not present)"
        fi
        echo "=== aplay -l ==="
        if [ -x /usr/bin/aplay ]; then
            /usr/bin/aplay -l 2>&1 || true
        else
            echo "(aplay not present)"
        fi
        echo "=== TLV320AIC310x I2C dump (i2cdump -y -f 0 0x18 b) ==="
        if [ -n "${MZD_DIAG_CODEC_I2CDUMP_CMD:-}" ]; then
            "$MZD_DIAG_CODEC_I2CDUMP_CMD" 2>&1 || true
        elif command -v i2cdump >/dev/null 2>&1 && [ -c /dev/i2c-0 ]; then
            i2cdump -y -f 0 0x18 b 2>&1 || true
        else
            echo "(i2cdump or /dev/i2c-0 unavailable)"
        fi
        echo "=== CCM_CCOSR (devmem 0x020c4060) ==="
        if [ -n "${MZD_DIAG_CCOSR_CMD:-}" ]; then
            "$MZD_DIAG_CCOSR_CMD" 2>&1 || true
        elif command -v devmem >/dev/null 2>&1 && [ -c /dev/mem ]; then
            devmem 0x020c4060 2>&1 || true
        else
            echo "(devmem or /dev/mem unavailable)"
        fi
        echo "=== SSI1 registers (SCR=0x02028010 STCR=0x0202801c SRCR=0x02028020) ==="
        if [ -n "${MZD_DIAG_SSI1_REGS_CMD:-}" ]; then
            "$MZD_DIAG_SSI1_REGS_CMD" 2>&1 || true
        elif command -v devmem >/dev/null 2>&1 && [ -c /dev/mem ]; then
            ccgr5=$(devmem 0x020c407c 2>/dev/null | head -n 1 | tr -d '\r\n ')
            ssi1_clk_on=0
            case "$ccgr5" in
                0x[0-9A-Fa-f]*|0X[0-9A-Fa-f]*)
                    if [ "$(( ccgr5 & 0x000c0000 ))" -ne 0 ] 2>/dev/null; then
                        ssi1_clk_on=1
                    fi
                    ;;
            esac
            if [ "$ssi1_clk_on" -eq 1 ]; then
                printf 'SCR(0x02028010)=%s STCR(0x0202801c)=%s SRCR(0x02028020)=%s CCM_CCGR5=%s\n' \
                    "$(devmem 0x02028010 2>/dev/null | head -n 1 | tr -d '\r\n ')" \
                    "$(devmem 0x0202801c 2>/dev/null | head -n 1 | tr -d '\r\n ')" \
                    "$(devmem 0x02028020 2>/dev/null | head -n 1 | tr -d '\r\n ')" \
                    "$ccgr5"
            else
                echo "SSI1_CLK_GATED (CCM_CCGR5=${ccgr5:-unknown}; skipping raw devmem to avoid bus abort)"
            fi
        else
            echo "(devmem or /dev/mem unavailable)"
        fi
        if [ -f "$SSI1_REGMAP_FILE" ] && [ ! -L "$SSI1_REGMAP_FILE" ] && [ -r "$SSI1_REGMAP_FILE" ]; then
            echo "--- regmap 2028000.ssi (010=SCR, 01c=STCR, 020=SRCR) ---"
            grep -E '^(010|01c|020):' "$SSI1_REGMAP_FILE" 2>&1 || true
        fi
        echo "=== clk_summary (cko|ssi1|pll4) ==="
        if [ -f "$CLK_SUMMARY_FILE" ] && [ ! -L "$CLK_SUMMARY_FILE" ] && [ -r "$CLK_SUMMARY_FILE" ]; then
            grep -iE 'cko|ssi1|pll4' "$CLK_SUMMARY_FILE" 2>&1 || true
        else
            echo "($CLK_SUMMARY_FILE unavailable)"
        fi
        echo "=== ps ==="
        ps 2>&1 || true
        echo "=== /proc/mounts ==="
        cat /proc/mounts 2>&1 || true
        echo "=== /proc/cmdline ==="
        cat /proc/cmdline 2>&1 || true
    } > "$hw_tmp" 2>/dev/null && mv -f "$hw_tmp" "$HEAVY_HW_CACHE" 2>/dev/null || rm -f "$hw_tmp" 2>/dev/null || true
    rm -f "$bt_devs_tmp" 2>/dev/null || true
}

# Shared lightweight Wi-Fi station + wlcore debugfs sampler (zero forks for all wlcore reads!).
# Sets W_RSSI, W_RXBR, W_TXBR, W_TX_PKTS, W_TX_RET, W_TX_FAIL, W_RX_PKTS, W_RX_DROP, W_INACT,
# W_WL_RET, W_WL_EXC, W_AP_PS, W_AP_PS_RAW, W_SG, W_WL_REC, W_TX_BLK, W_TXQ.
_sample_wifi_sta_and_wlcore() {
    W_RSSI="null"
    W_RXBR="null"
    W_TXBR="null"
    W_TX_PKTS="null"
    W_TX_RET="null"
    W_TX_FAIL="null"
    W_RX_PKTS="null"
    W_RX_DROP="null"
    W_INACT="null"
    W_WL_RET="null"
    W_WL_EXC="null"
    W_AP_PS="null"
    W_AP_PS_RAW=""
    W_SG="null"
    W_WL_REC="null"
    W_TX_BLK="null"
    _w_q0="null"
    _w_q1="null"
    _w_q2="null"
    _w_q3="null"

    if [ -x "$IW_CMD" ]; then
        iw_sta=$("$IW_CMD" dev wlan0 station dump 2>/dev/null || true)
        eval "$(printf '%s\n' "$iw_sta" | awk '
            /^[[:space:]]*inactive time:/ { v=$3; gsub(/[^0-9]/, "", v); if (v != "") printf "W_INACT=%s\n", v }
            /^[[:space:]]*rx packets:/ { v=$3; gsub(/[^0-9]/, "", v); if (v != "") printf "W_RX_PKTS=%s\n", v }
            /^[[:space:]]*tx packets:/ { v=$3; gsub(/[^0-9]/, "", v); if (v != "") printf "W_TX_PKTS=%s\n", v }
            /^[[:space:]]*tx retries:/ { v=$3; gsub(/[^0-9]/, "", v); if (v != "") printf "W_TX_RET=%s\n", v }
            /^[[:space:]]*tx failed:/ { v=$3; gsub(/[^0-9]/, "", v); if (v != "") printf "W_TX_FAIL=%s\n", v }
            /^[[:space:]]*rx drop misc:/ { v=$4; gsub(/[^0-9]/, "", v); if (v != "") printf "W_RX_DROP=%s\n", v }
            /^[[:space:]]*signal avg:/ { v=$3; gsub(/[^0-9-]/, "", v); if (v != "") printf "W_RSSI=%s\n", v }
            /^[[:space:]]*rx bitrate:/ {
                s = $0
                sub(/^[[:space:]]*rx bitrate:[[:space:]]*/, "", s)
                gsub(/[^A-Za-z0-9.\/ -]/, "", s)
                if (s != "") printf "W_RXBR=\"\\\"%s\\\"\"\n", s
            }
            /^[[:space:]]*tx bitrate:/ {
                s = $0
                sub(/^[[:space:]]*tx bitrate:[[:space:]]*/, "", s)
                gsub(/[^A-Za-z0-9.\/ -]/, "", s)
                if (s != "") printf "W_TXBR=\"\\\"%s\\\"\"\n", s
            }
        ')"
    fi

    for wl_dir in "$WLCORE_DEBUG_ROOT"/phy*/wlcore; do
        [ -d "$wl_dir" ] || continue
        if [ -f "$wl_dir/retry_count" ] && [ ! -L "$wl_dir/retry_count" ] && [ -r "$wl_dir/retry_count" ]; then
            _v=""
            IFS= read -r _v < "$wl_dir/retry_count" 2>/dev/null || _v=""
            _v="${_v%"$CR"}"
            _v="${_v#"${_v%%[! 	]*}"}"
            _v="${_v%"${_v##*[! 	]}"}"
            case "$_v" in ''|*[!0-9]*) ;; *) W_WL_RET="$_v" ;; esac
        fi
        if [ -f "$wl_dir/excessive_retries" ] && [ ! -L "$wl_dir/excessive_retries" ] && [ -r "$wl_dir/excessive_retries" ]; then
            _v=""
            IFS= read -r _v < "$wl_dir/excessive_retries" 2>/dev/null || _v=""
            _v="${_v%"$CR"}"
            _v="${_v#"${_v%%[! 	]*}"}"
            _v="${_v%"${_v##*[! 	]}"}"
            case "$_v" in ''|*[!0-9]*) ;; *) W_WL_EXC="$_v" ;; esac
        fi
        if [ -f "$wl_dir/driver_state" ] && [ ! -L "$wl_dir/driver_state" ] && [ -r "$wl_dir/driver_state" ]; then
            # Snapshot debugfs driver_state in a single atomic buffered `cat` read (avoids
            # byte-at-a-time shell `read` tearing tokens mid-update into `00x` or `None`)
            # and validate every token strictly before eval/JSON emission.
            _ds_buf=$(cat "$wl_dir/driver_state" 2>/dev/null || true)
            if [ -n "$_ds_buf" ]; then
                eval "$(printf '%s\n' "$_ds_buf" | awk '
                    function norm_uint(s) {
                        while (length(s) > 1 && substr(s, 1, 1) == "0") s = substr(s, 2)
                        return s
                    }
                    function norm_int(s, neg) {
                        neg = ""
                        if (substr(s, 1, 1) == "-") { neg = "-"; s = substr(s, 2) }
                        s = norm_uint(s)
                        return (s == "0") ? "0" : (neg s)
                    }
                    {
                        sub(/\r$/, "", $0)
                        eq = index($0, "=")
                        if (eq <= 1) next
                        k = substr($0, 1, eq - 1)
                        v = substr($0, eq + 1)
                        gsub(/^[ \t]+|[ \t]+$/, "", k)
                        gsub(/^[ \t]+|[ \t]+$/, "", v)
                        if (k == "ap_fw_ps_map") {
                            if (v ~ /^0[xX][0-9A-Fa-f]+$/) {
                                printf "W_AP_PS_RAW=%s\nW_AP_PS=\"\\\"%s\\\"\"\n", v, v
                            }
                        } else if (k == "sg_enabled") {
                            if (v ~ /^-?[0-9]+$/) printf "W_SG=%s\n", norm_int(v)
                        } else if (k == "recovery_count") {
                            if (v ~ /^[0-9]+$/) printf "W_WL_REC=%s\n", norm_uint(v)
                        } else if (k == "tx_blocks_available") {
                            if (v ~ /^[0-9]+$/) printf "W_TX_BLK=%s\n", norm_uint(v)
                        } else if (k == "tx_queue_count[0]") {
                            if (v ~ /^[0-9]+$/) printf "_w_q0=%s\n", norm_uint(v)
                        } else if (k == "tx_queue_count[1]") {
                            if (v ~ /^[0-9]+$/) printf "_w_q1=%s\n", norm_uint(v)
                        } else if (k == "tx_queue_count[2]") {
                            if (v ~ /^[0-9]+$/) printf "_w_q2=%s\n", norm_uint(v)
                        } else if (k == "tx_queue_count[3]") {
                            if (v ~ /^[0-9]+$/) printf "_w_q3=%s\n", norm_uint(v)
                        }
                    }
                ')"
            fi
        fi
        break
    done
    W_TXQ="[${_w_q0},${_w_q1},${_w_q2},${_w_q3}]"
}

# 1 Hz Wi-Fi spike telemetry state (strictly armed-only, paused during Reverse).
W1HZ_PREV_TX=""
W1HZ_PREV_RET=""
W1HZ_PREV_FAIL=""
W1HZ_PREV_RX=""
W1HZ_PREV_WL_RET=""
W1HZ_PREV_WL_EXC=""
W1HZ_IN_SPIKE=0
W1HZ_LAST_EMIT_UP=-1

_reset_wifi_1hz_prev() {
    W1HZ_PREV_TX=""
    W1HZ_PREV_RET=""
    W1HZ_PREV_FAIL=""
    W1HZ_PREV_RX=""
    W1HZ_PREV_WL_RET=""
    W1HZ_PREV_WL_EXC=""
}

_reset_wifi_1hz_state() {
    _reset_wifi_1hz_prev
    W1HZ_IN_SPIKE=0
    W1HZ_LAST_EMIT_UP=-1
}

DELTA_OUT=0
_calc_counter_delta() {
    _cd_cur="$1"
    _cd_prev="$2"
    DELTA_OUT=0
    case "$_cd_cur" in ''|*[!0-9]*) return 0 ;; esac
    case "$_cd_prev" in ''|*[!0-9]*) return 0 ;; esac
    if [ "$_cd_cur" -ge "$_cd_prev" ]; then
        DELTA_OUT=$((_cd_cur - _cd_prev))
    fi
}

# High-res 1 Hz Wi-Fi spike telemetry (`/tmp/wifi-1hz.jsonl`):
# - Always emits during uptime <= WIFI_1HZ_WINDOW_S (default 120 s).
# - After WIFI_1HZ_WINDOW_S, emits strictly on anomaly/spike rows (`dret >= 15`, `dfail > 0`,
#   `dwl_exc > 0`, `ap_fw_ps != 0x0`, `inactive_ms >= 250`, `sg_coex != 0`), on spike -> clean
#   exit boundary, or once every WIFI_1HZ_HB_S (30 s) quiet heartbeat.
# - Always updates previous counters on every 1 Hz tick so deltas remain true 1-second deltas!
append_wifi_1hz_sample() {
    _w1_up=$(read_uptime)
    case "$_w1_up" in ''|*[!0-9.]*) _w1_up="0" ;; esac
    read_uptime_int || UPTIME_INT_OUT=0
    _w1_up_int="$UPTIME_INT_OUT"

    _sample_wifi_sta_and_wlcore

    _calc_counter_delta "$W_TX_PKTS" "$W1HZ_PREV_TX"; _dtx="$DELTA_OUT"
    _calc_counter_delta "$W_TX_RET" "$W1HZ_PREV_RET"; _dret="$DELTA_OUT"
    _calc_counter_delta "$W_TX_FAIL" "$W1HZ_PREV_FAIL"; _dfail="$DELTA_OUT"
    _calc_counter_delta "$W_RX_PKTS" "$W1HZ_PREV_RX"; _drx="$DELTA_OUT"
    _calc_counter_delta "$W_WL_RET" "$W1HZ_PREV_WL_RET"; _dwl_ret="$DELTA_OUT"
    _calc_counter_delta "$W_WL_EXC" "$W1HZ_PREV_WL_EXC"; _dwl_exc="$DELTA_OUT"

    case "$W_TX_PKTS" in ''|*[!0-9]*) W1HZ_PREV_TX="" ;; *) W1HZ_PREV_TX="$W_TX_PKTS" ;; esac
    case "$W_TX_RET" in ''|*[!0-9]*) W1HZ_PREV_RET="" ;; *) W1HZ_PREV_RET="$W_TX_RET" ;; esac
    case "$W_TX_FAIL" in ''|*[!0-9]*) W1HZ_PREV_FAIL="" ;; *) W1HZ_PREV_FAIL="$W_TX_FAIL" ;; esac
    case "$W_RX_PKTS" in ''|*[!0-9]*) W1HZ_PREV_RX="" ;; *) W1HZ_PREV_RX="$W_RX_PKTS" ;; esac
    case "$W_WL_RET" in ''|*[!0-9]*) W1HZ_PREV_WL_RET="" ;; *) W1HZ_PREV_WL_RET="$W_WL_RET" ;; esac
    case "$W_WL_EXC" in ''|*[!0-9]*) W1HZ_PREV_WL_EXC="" ;; *) W1HZ_PREV_WL_EXC="$W_WL_EXC" ;; esac

    _w1_spike=0
    if [ "$_dret" -ge 15 ] || [ "$_dfail" -gt 0 ] || [ "$_dwl_exc" -gt 0 ]; then
        _w1_spike=1
    fi
    case "$W_AP_PS_RAW" in
        *[123456789ABCDEFabcdef]*) _w1_spike=1 ;;
    esac
    case "$W_INACT" in
        ''|*[!0-9]*) ;;
        *) [ "$W_INACT" -ge 250 ] && _w1_spike=1 ;;
    esac
    case "$W_SG" in
        ''|*[!0-9-]*) ;;
        *) [ "$W_SG" -ne 0 ] && _w1_spike=1 ;;
    esac

    _w1_emit=0
    if [ "$_w1_up_int" -le "$WIFI_1HZ_WINDOW_S" ]; then
        _w1_emit=1
    elif [ "$_w1_spike" -eq 1 ] || [ "$W1HZ_IN_SPIKE" -eq 1 ]; then
        _w1_emit=1
    elif [ "$W1HZ_LAST_EMIT_UP" -lt 0 ] || [ "$_w1_up_int" -lt "$W1HZ_LAST_EMIT_UP" ] \
        || [ $((_w1_up_int - W1HZ_LAST_EMIT_UP)) -ge "$WIFI_1HZ_HB_S" ]; then
        _w1_emit=1
    fi

    W1HZ_IN_SPIKE="$_w1_spike"
    [ "$_w1_emit" -eq 1 ] || return 0
    W1HZ_LAST_EMIT_UP="$_w1_up_int"

    # Bound wifi-1hz.jsonl cleanly in RAM (4 MiB -> keep 3 MiB)
    if [ -f "$WIFI_1HZ_LOG" ] && [ ! -L "$WIFI_1HZ_LOG" ]; then
        _w1_sz=$(wc -c < "$WIFI_1HZ_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
        case "$_w1_sz" in ''|*[!0-9]*) _w1_sz=0 ;; esac
        if [ "$_w1_sz" -ge "$WIFI_1HZ_LOG_MAX_BYTES" ]; then
            tail -c "$WIFI_1HZ_LOG_TRIM_KEEP_BYTES" "$WIFI_1HZ_LOG" 2>/dev/null | tail -n +2 > "${WIFI_1HZ_LOG}.trim" 2>/dev/null \
                && mv -f "${WIFI_1HZ_LOG}.trim" "$WIFI_1HZ_LOG" 2>/dev/null || true
        fi
    fi

    [ ! -L "$WIFI_1HZ_LOG" ] || return 0
    printf '{"u":%s,"rssi":%s,"rx_br":%s,"tx_br":%s,"tx":%s,"ret":%s,"fail":%s,"rx":%s,"rdrop":%s,"inact":%s,"wl_ret":%s,"wl_exc":%s,"ps":%s,"sg":%s,"txblk":%s,"txq":%s,"dtx":%s,"dret":%s,"dfail":%s,"drx":%s,"dwl_ret":%s,"dwl_exc":%s}\n' \
        "$_w1_up" "$W_RSSI" "$W_RXBR" "$W_TXBR" "$W_TX_PKTS" "$W_TX_RET" "$W_TX_FAIL" \
        "$W_RX_PKTS" "$W_RX_DROP" "$W_INACT" "$W_WL_RET" "$W_WL_EXC" "$W_AP_PS" "$W_SG" \
        "$W_TX_BLK" "$W_TXQ" "$_dtx" "$_dret" "$_dfail" "$_drx" "$_dwl_ret" "$_dwl_exc" \
        >> "$WIFI_1HZ_LOG" 2>/dev/null || true
}

# Lightweight 10s flight-recorder JSONL sample (pure /proc, /sys, iw station dump,
# clock-gate-guarded SSI1 regs; ZERO bluetoothctl, ZERO i2cdump, ZERO media-ctl, ZERO secrets!).
append_telemetry_sample() {
    t_up=$(read_uptime)
    case "$t_up" in ''|*[!0-9.]*) t_up="0" ;; esac

    t_ch="null"
    t_txpower="null"

    if [ -x "$IW_CMD" ]; then
        iw_info=$("$IW_CMD" dev wlan0 info 2>/dev/null || true)
        eval "$(printf '%s\n' "$iw_info" | awk '
            /^[[:space:]]*channel[[:space:]]+[0-9]+/ {
                c = $2; gsub(/[^0-9]/, "", c)
                if (c != "") printf "t_ch=%s\n", c
            }
            /^[[:space:]]*txpower[[:space:]]+-?[0-9]+/ {
                p = $2; gsub(/[^0-9.-]/, "", p)
                if (p != "") printf "t_txpower=%s\n", p
            }
        ')"
    fi
    if [ "$t_ch" = "null" ] && [ -f "$WIFI_CH_FILE" ] && [ ! -L "$WIFI_CH_FILE" ] && [ -r "$WIFI_CH_FILE" ]; then
        c_f=$(head -n 1 "$WIFI_CH_FILE" 2>/dev/null | tr -d '\r\n ')
        case "$c_f" in 1|6|11) t_ch="$c_f" ;; esac
    fi

    _sample_wifi_sta_and_wlcore
    t_rssi="$W_RSSI"
    t_rxbr="$W_RXBR"
    t_txbr="$W_TXBR"
    t_tx_pkts="$W_TX_PKTS"
    t_tx_ret="$W_TX_RET"
    t_tx_fail="$W_TX_FAIL"
    t_rx_pkts="$W_RX_PKTS"
    t_rx_drop="$W_RX_DROP"
    t_inact="$W_INACT"
    t_wl_ret="$W_WL_RET"
    t_wl_exc="$W_WL_EXC"
    t_ap_ps="$W_AP_PS"
    t_sg="$W_SG"
    t_wl_rec="$W_WL_REC"
    t_tx_blk="$W_TX_BLK"
    t_tx_q="$W_TXQ"

    t_load1="null"
    if [ -r /proc/loadavg ]; then
        v=$(awk '{ print $1 }' /proc/loadavg 2>/dev/null || true)
        case "$v" in ''|*[!0-9.]*) ;; *) t_load1="$v" ;; esac
    fi

    t_mem_mb="null"
    if [ -r /proc/meminfo ]; then
        v=$(awk '
            /^MemAvailable:/ { avail = $2 }
            /^MemFree:/ { free = $2 }
            END {
                kb = (avail > 0) ? avail : free
                if (kb > 0) printf "%d\n", int(kb / 1024)
            }
        ' /proc/meminfo 2>/dev/null || true)
        case "$v" in ''|*[!0-9]*) ;; *) t_mem_mb="$v" ;; esac
    fi

    t_temp_mc="null"
    if [ -f "$THERMAL_FILE" ] && [ ! -L "$THERMAL_FILE" ] && [ -r "$THERMAL_FILE" ]; then
        v=$(head -n 1 "$THERMAL_FILE" 2>/dev/null | tr -d '\r\n ')
        case "$v" in ''|*[!0-9-]*) ;; *) t_temp_mc="$v" ;; esac
    fi

    # shellcheck disable=SC2046
    set -- $(read_ssi1_regs_triple)
    s_scr="${1:-null}"
    s_stcr="${2:-null}"
    s_srcr="${3:-null}"
    [ "$s_scr" != "null" ] && s_scr="\"$s_scr\""
    [ "$s_stcr" != "null" ] && s_stcr="\"$s_stcr\""
    [ "$s_srcr" != "null" ] && s_srcr="\"$s_srcr\""

    # Lightweight service PID map from /run/mzd-init/*.pid (zero `ps` fork!)
    t_pids="{"
    p_first=1
    for pf in "$RUN_DIR"/*.pid; do
        [ -f "$pf" ] && [ ! -L "$pf" ] && [ -r "$pf" ] || continue
        p_base=$(basename "$pf" .pid)
        case "$p_base" in
            supervise-*|*[!A-Za-z0-9._-]*) continue ;;
        esac
        p_val=$(head -n 1 "$pf" 2>/dev/null | tr -d '\r\n ')
        case "$p_val" in ''|*[!0-9]*) continue ;; esac
        if [ "$p_first" -eq 0 ]; then
            t_pids="${t_pids},"
        fi
        t_pids="${t_pids}\"${p_base}\":${p_val}"
        p_first=0
    done
    t_pids="${t_pids}}"

    # Bound telemetry.jsonl cleanly in RAM (trim only at 16 MiB -> keep 12 MiB)
    if [ -f "$TELEM_LOG" ]; then
        t_sz=$(wc -c < "$TELEM_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
        case "$t_sz" in ''|*[!0-9]*) t_sz=0 ;; esac
        if [ "$t_sz" -ge "$TELEM_LOG_MAX_BYTES" ]; then
            tail -c "$TELEM_LOG_TRIM_KEEP_BYTES" "$TELEM_LOG" > "${TELEM_LOG}.trim" 2>/dev/null && mv -f "${TELEM_LOG}.trim" "$TELEM_LOG" 2>/dev/null || true
        fi
    fi

    printf '{"uptime_s":%s,"ch":%s,"txpower":%s,"rssi_avg":%s,"rx_bitrate":%s,"tx_bitrate":%s,"tx_pkts":%s,"tx_retries":%s,"tx_failed":%s,"rx_pkts":%s,"rx_drop":%s,"inactive_ms":%s,"wl_retries":%s,"wl_exc":%s,"ap_fw_ps":%s,"sg_coex":%s,"wl_recovery":%s,"tx_blocks":%s,"tx_q":%s,"load1":%s,"mem_free_mb":%s,"soc_temp_mc":%s,"ssi1_scr":%s,"ssi1_stcr":%s,"ssi1_srcr":%s,"service_pids":%s}\n' \
        "$t_up" "$t_ch" "$t_txpower" "$t_rssi" "$t_rxbr" "$t_txbr" "$t_tx_pkts" "$t_tx_ret" "$t_tx_fail" \
        "$t_rx_pkts" "$t_rx_drop" "$t_inact" "$t_wl_ret" "$t_wl_exc" "$t_ap_ps" "$t_sg" \
        "$t_wl_rec" "$t_tx_blk" "$t_tx_q" "$t_load1" "$t_mem_mb" "$t_temp_mc" "$s_scr" "$s_stcr" "$s_srcr" "$t_pids" \
        >> "$TELEM_LOG" 2>/dev/null || true
}

capture_mzdd_flight_recorder() {
    fr_dst="$1"
    [ -x "$MZDCTL_CMD" ] && [ ! -L "$MZDCTL_CMD" ] || return 0
    [ -S "$MZD_HAL_SOCK" ] && [ ! -L "$MZD_HAL_SOCK" ] || return 0
    fr_run_dir=$(dirname "$MZD_HAL_SOCK")
    fr_tmp="${fr_dst}.tmp.$$"
    rm -f "$fr_tmp" 2>/dev/null || true
    fr_ok=0
    if command -v timeout >/dev/null 2>&1; then
        if MZD_RUN_DIR="$fr_run_dir" timeout 2 "$MZDCTL_CMD" diag > "$fr_tmp" 2>/dev/null; then
            fr_ok=1
        fi
    else
        if MZD_RUN_DIR="$fr_run_dir" "$MZDCTL_CMD" diag > "$fr_tmp" 2>/dev/null; then
            fr_ok=1
        fi
    fi
    if [ "$fr_ok" -eq 1 ] && [ -s "$fr_tmp" ]; then
        copy_bounded_log "$fr_tmp" "$fr_dst" "$FLIGHT_REC_MAX_BYTES"
    fi
    rm -f "$fr_tmp" 2>/dev/null || true
    return 0
}

sweep_guest_logs() {
    gl_dst_dir="$1"
    [ -n "$GUEST_LOG_DIR" ] && [ -d "$GUEST_LOG_DIR" ] && [ ! -L "$GUEST_LOG_DIR" ] || return 0
    gl_count=0
    for gl_src in "$GUEST_LOG_DIR"/*.log "$GUEST_LOG_DIR"/*.jsonl "$GUEST_LOG_DIR"/*.txt; do
        [ -f "$gl_src" ] && [ ! -L "$gl_src" ] && [ -r "$gl_src" ] || continue
        gl_name=$(basename "$gl_src")
        case "$gl_name" in
            .*|''|*[!A-Za-z0-9._-]*) continue ;;
        esac
        if [ "$gl_count" -eq 0 ]; then
            mkdir -p "$gl_dst_dir" 2>/dev/null || return 0
        fi
        copy_bounded_log "$gl_src" "$gl_dst_dir/$gl_name" "$LOG_COPY_MAX_BYTES"
        gl_count=$((gl_count + 1))
        [ "$gl_count" -ge "$GUEST_LOG_MAX_FILES" ] && break
    done
    return 0
}

# Fast portable byte-size, SHA-256 content signature & incremental offset cache helpers
# (zero USB write-amplification across 1,800+ 5 s road-trip flushes!).
_file_size() {
    [ -f "$1" ] && [ ! -L "$1" ] && [ -r "$1" ] || { echo 0; return 1; }
    _fs_b=$(wc -c < "$1" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
    case "$_fs_b" in ''|*[!0-9]*) _fs_b=0 ;; esac
    printf '%s\n' "$_fs_b"
}

_file_sig() {
    _sg_p="$1"
    [ -f "$_sg_p" ] && [ ! -L "$_sg_p" ] && [ -r "$_sg_p" ] || return 1
    _sg_sz=$(_file_size "$_sg_p")
    if command -v sha256sum >/dev/null 2>&1; then
        _sg_h=$(sha256sum "$_sg_p" 2>/dev/null | awk '{ print $1 }')
    elif command -v shasum >/dev/null 2>&1; then
        _sg_h=$(shasum -a 256 "$_sg_p" 2>/dev/null | awk '{ print $1 }')
    else
        return 1
    fi
    [ -n "$_sg_h" ] || return 1
    printf '%s|%s\n' "$_sg_sz" "$_sg_h"
}

_offset_key() {
    _ok_in="$1"
    _ok_out=""
    while :; do
        case "$_ok_in" in
            */*)
                _ok_out="${_ok_out}${_ok_in%%/*}__"
                _ok_in="${_ok_in#*/}"
                ;;
            *)
                _ok_out="${_ok_out}${_ok_in}"
                break
                ;;
        esac
    done
    printf '%s\n' "$_ok_out"
}

reset_flush_offsets() {
    case "$OFFSETS_DIR" in
        ''|'/') return 0 ;;
    esac
    [ ! -L "$OFFSETS_DIR" ] || return 0
    rm -rf "$OFFSETS_DIR" 2>/dev/null || true
}

_read_cached_offset() {
    _ro_f="${OFFSETS_DIR}/off.$1"
    if [ -f "$_ro_f" ] && [ ! -L "$_ro_f" ] && [ -r "$_ro_f" ]; then
        IFS= read -r _ro_v < "$_ro_f" 2>/dev/null || _ro_v=""
        _ro_v="${_ro_v%"$CR"}"
        case "$_ro_v" in
            ''|*[!0-9]*) ;;
            *) printf '%s\n' "$_ro_v"; return 0 ;;
        esac
    fi
    printf '%s\n' "-1"
}

_write_cached_offset() {
    _wo_k="$1"
    _wo_v="$2"
    [ -n "$OFFSETS_DIR" ] && [ ! -L "$OFFSETS_DIR" ] || return 0
    mkdir -p "$OFFSETS_DIR" 2>/dev/null || return 0
    _wo_f="${OFFSETS_DIR}/off.${_wo_k}"
    [ ! -L "$_wo_f" ] || return 0
    if [ "$_wo_v" -lt 0 ] 2>/dev/null; then
        rm -f "$_wo_f" 2>/dev/null || true
        return 0
    fi
    _wo_tmp="${_wo_f}.tmp.$$"
    if printf '%s\n' "$_wo_v" > "$_wo_tmp" 2>/dev/null; then
        mv -f "$_wo_tmp" "$_wo_f" 2>/dev/null || rm -f "$_wo_tmp" 2>/dev/null || true
    else
        rm -f "$_wo_tmp" 2>/dev/null || true
    fi
}

_read_cached_sig() {
    _rs_f="${OFFSETS_DIR}/sig.$1"
    if [ -f "$_rs_f" ] && [ ! -L "$_rs_f" ] && [ -r "$_rs_f" ]; then
        IFS= read -r _rs_v < "$_rs_f" 2>/dev/null || _rs_v=""
        _rs_v="${_rs_v%"$CR"}"
        [ -n "$_rs_v" ] && { printf '%s\n' "$_rs_v"; return 0; }
    fi
    return 1
}

_write_cached_sig() {
    _ws_k="$1"
    _ws_v="$2"
    [ -n "$OFFSETS_DIR" ] && [ ! -L "$OFFSETS_DIR" ] || return 0
    mkdir -p "$OFFSETS_DIR" 2>/dev/null || return 0
    _ws_f="${OFFSETS_DIR}/sig.${_ws_k}"
    [ ! -L "$_ws_f" ] || return 0
    _ws_tmp="${_ws_f}.tmp.$$"
    if printf '%s\n' "$_ws_v" > "$_ws_tmp" 2>/dev/null; then
        mv -f "$_ws_tmp" "$_ws_f" 2>/dev/null || rm -f "$_ws_tmp" 2>/dev/null || true
    else
        rm -f "$_ws_tmp" 2>/dev/null || true
    fi
}

# Stage one append-only log file incrementally (skip / delta / full bounded fallback) into STAGE_DIR.
# Usage: stage_append_only_log <rel_path> <src_path> <max_bytes>
stage_append_only_log() {
    _sa_rel="$1"
    _sa_src="$2"
    _sa_max="$3"
    [ -f "$_sa_src" ] && [ ! -L "$_sa_src" ] && [ -r "$_sa_src" ] || return 0
    _sa_cur=$(_file_size "$_sa_src")
    _sa_key=$(_offset_key "$_sa_rel")
    _sa_prev=$(_read_cached_offset "$_sa_key")

    if [ "$_sa_prev" -ge 0 ] && [ "$_sa_cur" -eq "$_sa_prev" ] && [ "$_sa_cur" -le "$_sa_max" ]; then
        printf 'skip|%s|%s|%s|%s|%s|%s\n' "$_sa_rel" "$_sa_key" "$_sa_prev" "$_sa_cur" "$_sa_max" "$_sa_src" >> "$STAGE_DIR/.append-plan"
        return 0
    fi

    if [ "$_sa_prev" -gt 0 ] && [ "$_sa_cur" -gt "$_sa_prev" ] && [ "$_sa_cur" -le "$_sa_max" ]; then
        _sa_delta=$((_sa_cur - _sa_prev))
        _sa_start=$((_sa_prev + 1))
        _sa_dst="$STAGE_DIR/delta/$_sa_rel"
        mkdir -p "$(dirname "$_sa_dst")" 2>/dev/null || true
        tail -c "+${_sa_start}" "$_sa_src" 2>/dev/null | head -c "$_sa_delta" > "$_sa_dst" 2>/dev/null || true
        _sa_got=$(_file_size "$_sa_dst")
        if [ "$_sa_got" -eq "$_sa_delta" ]; then
            printf 'append|%s|%s|%s|%s|%s|%s\n' "$_sa_rel" "$_sa_key" "$_sa_prev" "$_sa_cur" "$_sa_max" "$_sa_src" >> "$STAGE_DIR/.append-plan"
            return 0
        fi
        rm -f "$_sa_dst" 2>/dev/null || true
    fi

    _sa_dst="$STAGE_DIR/full/$_sa_rel"
    mkdir -p "$(dirname "$_sa_dst")" 2>/dev/null || true
    copy_bounded_log "$_sa_src" "$_sa_dst" "$_sa_max"
    # Measure exact staged size AFTER copy_bounded_log so concurrent daemon appends between
    # initial _file_size and copy_bounded_log never leave cached offset < staged USB bytes!
    _sa_copied=$(_file_size "$_sa_dst")
    _sa_new_off="$_sa_copied"
    if [ "$_sa_cur" -gt "$_sa_max" ] || [ "$_sa_copied" -ge "$_sa_max" ]; then
        _sa_new_off="-1"
    fi
    printf 'full|%s|%s|%s|%s|%s|%s\n' "$_sa_rel" "$_sa_key" "$_sa_copied" "$_sa_new_off" "$_sa_max" "$_sa_src" >> "$STAGE_DIR/.append-plan"
    return 0
}

stage_ram_snapshot() {
    case "$STAGE_DIR" in
        ''|'/') return 1 ;;
    esac
    rm -rf "$STAGE_DIR" 2>/dev/null || true
    mkdir -p "$STAGE_DIR/logs" "$STAGE_DIR/full/logs" "$STAGE_DIR/delta/logs" 2>/dev/null || return 1
    : > "$STAGE_DIR/.append-plan" 2>/dev/null || return 1

    # 1. Full kernel dmesg (bounded to 32 MiB) + `/proc/cmdline` + `/proc/interrupts`
    if command -v dmesg >/dev/null 2>&1; then
        dmesg 2>&1 | tail -c "$LOG_COPY_MAX_BYTES" > "$STAGE_DIR/dmesg.txt" 2>/dev/null || true
    else
        echo "(dmesg unavailable)" > "$STAGE_DIR/dmesg.txt"
    fi
    if [ -r "$PROC_CMDLINE_FILE" ] && [ ! -L "$PROC_CMDLINE_FILE" ]; then
        cat "$PROC_CMDLINE_FILE" > "$STAGE_DIR/cmdline.txt" 2>/dev/null || echo "(cmdline unreadable)" > "$STAGE_DIR/cmdline.txt"
    else
        echo "(cmdline unavailable)" > "$STAGE_DIR/cmdline.txt"
    fi
    if [ -r "$PROC_INTERRUPTS_FILE" ] && [ ! -L "$PROC_INTERRUPTS_FILE" ]; then
        cat "$PROC_INTERRUPTS_FILE" > "$STAGE_DIR/interrupts.txt" 2>/dev/null || echo "(interrupts unreadable)" > "$STAGE_DIR/interrupts.txt"
    else
        echo "(interrupts unavailable)" > "$STAGE_DIR/interrupts.txt"
    fi

    # 2. All timestamped ADV7180 I2C register dumps (startup + pre/during/post-Reverse)
    if [ -f "$ADV_LOG" ] && [ ! -L "$ADV_LOG" ]; then
        cp -f "$ADV_LOG" "$STAGE_DIR/adv7180-regs.txt" 2>/dev/null || true
    else
        echo "(no ADV7180 dumps recorded yet)" > "$STAGE_DIR/adv7180-regs.txt"
    fi

    # 3. Cached heavy hardware probes (captured at boot, first audio active, Reverse exit)
    if [ -f "$HEAVY_CAM_CACHE" ] && [ ! -L "$HEAVY_CAM_CACHE" ]; then
        cp -f "$HEAVY_CAM_CACHE" "$STAGE_DIR/camera-pipe.txt" 2>/dev/null || true
    else
        echo "(camera-pipe probe not captured yet)" > "$STAGE_DIR/camera-pipe.txt"
    fi
    if [ -f "$HEAVY_HW_CACHE" ] && [ ! -L "$HEAVY_HW_CACHE" ]; then
        cp -f "$HEAVY_HW_CACHE" "$STAGE_DIR/bt-wifi-alsa.txt" 2>/dev/null || true
    else
        echo "(bt-wifi-alsa probe not captured yet)" > "$STAGE_DIR/bt-wifi-alsa.txt"
    fi
    if [ -f "$WLCORE_POST90_CACHE" ] && [ ! -L "$WLCORE_POST90_CACHE" ]; then
        cp -f "$WLCORE_POST90_CACHE" "$STAGE_DIR/wlcore-post90.txt" 2>/dev/null || true
    fi

    # 4. Continuous flight-recorder telemetry time-series (incremental byte-offset append, 16 MiB cap)
    stage_append_only_log "telemetry.jsonl" "$TELEM_LOG" "$TELEM_LOG_MAX_BYTES"
    # 4b. High-res 1 Hz Wi-Fi spike telemetry (incremental byte-offset append, 4 MiB cap)
    stage_append_only_log "wifi-1hz.jsonl" "$WIFI_1HZ_LOG" "$WIFI_1HZ_LOG_MAX_BYTES"

    # 5a. Strictly allowlisted append-only non-secret service logs (incremental byte-offset append,
    #     32 MiB cap; NEVER hostapd.conf, wifi-psk, homekit.bin, or BlueZ LinkKeys!)
    for lf in \
        init.log \
        boot-stages.log \
        mzdd.log \
        mzd-guest.log \
        cprxd.log \
        bluetoothd.log \
        hostapd.log \
        udhcpd.log \
        v4l2_cam.log \
        bt-addr.log \
        boot-settle.log \
        dbus.log \
        vpu-daemon.log \
        persist-init.log; do
        stage_append_only_log "logs/$lf" "$LOG_SRC_DIR/$lf" "$LOG_COPY_MAX_BYTES"
    done

    # 5b. Rotated `.prev` service archives (copied/skipped via SHA-256 signature)
    for lf in \
        mzdd.log.prev \
        mzd-guest.log.prev \
        cprxd.log.prev \
        v4l2_cam.log.prev \
        vpu-daemon.log.prev; do
        copy_bounded_log "$LOG_SRC_DIR/$lf" "$STAGE_DIR/logs/$lf" "$LOG_COPY_MAX_BYTES"
    done
    # 6. Layer-1 `mzdd` 64 KiB Flight Recorder trace:
    #    - On fast `SIGTERM` shutdown (`FAST_SHUTDOWN=1`), skip live `mzdctl diag` socket IPC
    #      so `mzdd` can never deadlock while waiting <= 800 ms for `drive-diag.sh` to flush!
    #      Instead copy `/tmp/mzdd-flight-recorder.txt` pre-dumped atomically by `mzdd` before SIGTERM.
    #    - On normal periodic/edge flushes, query `mzdctl diag` live (bounded <= 2 s).
    if [ "${FAST_SHUTDOWN:-0}" = "1" ]; then
        if [ -f "${LOG_SRC_DIR}/mzdd-flight-recorder.txt" ] && [ ! -L "${LOG_SRC_DIR}/mzdd-flight-recorder.txt" ]; then
            copy_bounded_log "${LOG_SRC_DIR}/mzdd-flight-recorder.txt" "$STAGE_DIR/logs/mzdd-flight-recorder.txt" "$FLIGHT_REC_MAX_BYTES"
        fi
    else
        capture_mzdd_flight_recorder "$STAGE_DIR/logs/mzdd-flight-recorder.txt"
    fi
    # 7. Compatible User UI / Guest structured logs from `$MZD_GUEST_LOG_DIR` (non-symlink regular files only)
    sweep_guest_logs "$STAGE_DIR/logs/guest"
    for cr_f in "$LOG_SRC_DIR"/crash-*.txt; do
        [ -f "$cr_f" ] && [ ! -L "$cr_f" ] || continue
        copy_bounded_log "$cr_f" "$STAGE_DIR/logs/$(basename "$cr_f")" "$LOG_COPY_MAX_BYTES"
    done
    return 0
}

# Strip leading zeros purely in POSIX sh so neither BusyBox 1.35.0 awk ("010" + 0 == 8!)
# nor POSIX $((...)) arithmetic ever misparses 008/009/010/011 as octal.
strip_leading_zeros() {
    z_in="$1"
    while [ "${z_in#0}" != "$z_in" ] && [ "${#z_in}" -gt 1 ]; do
        z_in="${z_in#0}"
    done
    printf '%s\n' "$z_in"
}

is_valid_boot_session_id() {
    case "$1" in
        boot-[0-9]*)
            s_tail="${1#boot-}"
            case "$s_tail" in
                ''|*[!0-9]*) return 1 ;;
                *) return 0 ;;
            esac
            ;;
        *) return 1 ;;
    esac
}

load_boot_session_id() {
    [ -n "$SESSION_FILE" ] || return 1
    [ -f "$SESSION_FILE" ] && [ ! -L "$SESSION_FILE" ] && [ -r "$SESSION_FILE" ] || return 1
    s_cand=$(head -n 1 "$SESSION_FILE" 2>/dev/null | tr -d '\r\n ')
    if is_valid_boot_session_id "$s_cand"; then
        BOOT_SESSION_DIR="$s_cand"
        return 0
    fi
    return 1
}

save_boot_session_id() {
    [ -n "$SESSION_FILE" ] || return 0
    is_valid_boot_session_id "$BOOT_SESSION_DIR" || return 1
    [ ! -L "$SESSION_FILE" ] || return 1
    s_dir=$(dirname "$SESSION_FILE")
    mkdir -p "$s_dir" 2>/dev/null || return 1
    s_tmp="${SESSION_FILE}.tmp.$$"
    rm -f "$s_tmp" 2>/dev/null || true
    if printf '%s\n' "$BOOT_SESSION_DIR" > "$s_tmp" 2>/dev/null; then
        mv -f "$s_tmp" "$SESSION_FILE" 2>/dev/null || rm -f "$s_tmp" 2>/dev/null || true
    else
        rm -f "$s_tmp" 2>/dev/null || true
    fi
    return 0
}

list_boot_dirs_sorted() {
    lb_root="$1"
    for bd in "$lb_root"/boot-[0-9]*; do
        [ -d "$bd" ] && [ ! -L "$bd" ] || continue
        bname=$(basename "$bd")
        num=${bname#boot-}
        case "$num" in
            ''|*[!0-9]*) continue ;;
        esac
        num_dec=$(strip_leading_zeros "$num")
        printf '%09d %s\n' "$num_dec" "$bname"
    done | sort -n | awk '{ print $2 }'
}

get_free_kb() {
    _gf_dir="$1"
    _gf_kb=""
    if [ -n "${MZD_DIAG_TEST_DF_CMD:-}" ]; then
        _gf_kb=$("$MZD_DIAG_TEST_DF_CMD" "$_gf_dir" 2>/dev/null | head -n 1 | tr -d ' \t\r\n' || true)
    elif command -v df >/dev/null 2>&1; then
        _gf_kb=$(df -Pk "$_gf_dir" 2>/dev/null | awk 'NR==2 { print $4 }' || true)
    else
        return 1
    fi
    case "$_gf_kb" in
        ''|*[!0-9]*) return 1 ;;
    esac
    printf '%s\n' "$_gf_kb"
    return 0
}

# Enforce USB free-space floor (default 64 MiB): prune oldest `boot-*` directories (strictly
# excluding current BOOT_SESSION_DIR) until free space >= MIN_FREE_KB; fail-safe if `df` unavailable.
prune_for_disk_space() {
    _pf_root="$1"
    [ "$MIN_FREE_KB" -gt 0 ] || return 0
    _pf_guard=0
    while [ "$_pf_guard" -lt 256 ]; do
        _pf_guard=$((_pf_guard + 1))
        _pf_free=$(get_free_kb "$_pf_root") || return 0
        [ "$_pf_free" -ge "$MIN_FREE_KB" ] && return 0
        _pf_victim=""
        for _pf_cand in $(list_boot_dirs_sorted "$_pf_root"); do
            if [ -n "$_pf_cand" ] && [ "$_pf_cand" != "$BOOT_SESSION_DIR" ]; then
                _pf_victim="$_pf_cand"
                break
            fi
        done
        [ -n "$_pf_victim" ] || return 0
        rm -rf "${_pf_root:?}/${_pf_victim}" 2>/dev/null || return 0
    done
    return 0
}

# Allocate monotonic per-boot directory mzd-drive-logs/boot-<NNN>/ ONCE per CMU boot
# (persisted in SESSION_FILE outside STAGE_DIR) and prune oldest dirs beyond MAX_BOOT_DIRS
# (plus 64 MiB USB free-space floor).
ensure_boot_session_dir() {
    logs_root="$1"
    mkdir -p "$logs_root" 2>/dev/null || return 1

    if [ -z "$BOOT_SESSION_DIR" ]; then
        max_n=0
        for bd in "$logs_root"/boot-[0-9]*; do
            [ -d "$bd" ] && [ ! -L "$bd" ] || continue
            bname=$(basename "$bd")
            num=${bname#boot-}
            case "$num" in
                ''|*[!0-9]*) continue ;;
            esac
            num_clean=$(strip_leading_zeros "$num")
            if [ "$num_clean" -gt "$max_n" ]; then
                max_n="$num_clean"
            fi
        done
        next_n=$((max_n + 1))
        BOOT_SESSION_DIR=$(printf 'boot-%03d' "$next_n")
        mkdir -p "$logs_root/$BOOT_SESSION_DIR/logs" 2>/dev/null || return 1
        # Reset latest/ & cached flush offsets once per new boot so stale files never linger!
        rm -rf "${logs_root:?}/latest" 2>/dev/null || true
        reset_flush_offsets

        # Free-space safety first, then count-based retention (default MAX_BOOT_DIRS=50)
        prune_for_disk_space "$logs_root"

        case "$MAX_BOOT_DIRS" in
            ''|*[!0-9]*) MAX_BOOT_DIRS=50 ;;
        esac
        if [ "$MAX_BOOT_DIRS" -gt 0 ]; then
            boot_list=$(list_boot_dirs_sorted "$logs_root")
            b_cnt=$(printf '%s\n' "$boot_list" | awk 'NF { c++ } END { print c + 0 }')
            if [ "$b_cnt" -gt "$MAX_BOOT_DIRS" ]; then
                drop_n=$((b_cnt - MAX_BOOT_DIRS))
                printf '%s\n' "$boot_list" | head -n "$drop_n" | while IFS= read -r old_b; do
                    [ -n "$old_b" ] && [ "$old_b" != "$BOOT_SESSION_DIR" ] || continue
                    rm -rf "${logs_root:?}/${old_b}" 2>/dev/null || true
                done
            fi
        fi
        save_boot_session_id || true
    fi
    return 0
}

# Apply one append-only log plan entry to a single destination root (boot-NNN or latest).
# Writes ONLY delta bytes on steady growth and 0 B when unchanged; self-heals on missing/mismatch.
# Returns 0 only when the destination matches the target state so caches never advance on I/O error.
_apply_append_entry_to_dst() {
    _aa_dst_root="$1"
    _aa_mode="$2"
    _aa_rel="$3"
    _aa_p3="$4"
    _aa_p4="$5"
    _aa_max="$6"
    _aa_src="$7"
    _aa_dst="${_aa_dst_root}/${_aa_rel}"
    [ ! -L "$_aa_dst" ] || return 1
    mkdir -p "$(dirname "$_aa_dst")" 2>/dev/null || return 1

    if [ "$_aa_mode" = "skip" ]; then
        if [ -f "$_aa_dst" ] && [ "$(_file_size "$_aa_dst")" -eq "$_aa_p4" ]; then
            return 0
        fi
        copy_bounded_log "$_aa_src" "$_aa_dst" "$_aa_max"
        [ -f "$_aa_dst" ] && [ "$(_file_size "$_aa_dst")" -eq "$_aa_p4" ]
        return $?
    fi

    if [ "$_aa_mode" = "append" ]; then
        if [ -f "$_aa_dst" ] && [ "$(_file_size "$_aa_dst")" -eq "$_aa_p3" ] && [ -f "$STAGE_DIR/delta/$_aa_rel" ]; then
            cat "$STAGE_DIR/delta/$_aa_rel" >> "$_aa_dst" 2>/dev/null && return 0
        fi
        copy_bounded_log "$_aa_src" "$_aa_dst" "$_aa_max"
        [ -f "$_aa_dst" ] && [ "$(_file_size "$_aa_dst")" -eq "$_aa_p4" ]
        return $?
    fi

    if [ -f "$STAGE_DIR/full/$_aa_rel" ]; then
        cp -f "$STAGE_DIR/full/$_aa_rel" "$_aa_dst" 2>/dev/null
        return $?
    fi
    copy_bounded_log "$_aa_src" "$_aa_dst" "$_aa_max"
    [ -f "$_aa_dst" ]
    return $?
}

# Sync one staged snapshot file to BOTH boot-NNN and latest, skipping USB writes completely
# (0 B written!) whenever SHA-256 + byte size match the last flushed snapshot and both targets exist.
_sync_snapshot_file_pair() {
    _ss_src="$1"
    _ss_rel="$2"
    _ss_boot="$3"
    _ss_latest="$4"
    [ -f "$_ss_src" ] && [ ! -L "$_ss_src" ] || return 0
    _ss_key=$(_offset_key "$_ss_rel")
    _ss_sig=$(_file_sig "$_ss_src" 2>/dev/null || true)
    _ss_prev=$(_read_cached_sig "$_ss_key" 2>/dev/null || true)

    if [ -n "$_ss_sig" ] && [ "$_ss_sig" = "$_ss_prev" ]; then
        _ss_sz="${_ss_sig%%|*}"
        if [ -f "${_ss_boot}/${_ss_rel}" ] && [ ! -L "${_ss_boot}/${_ss_rel}" ] \
            && [ -f "${_ss_latest}/${_ss_rel}" ] && [ ! -L "${_ss_latest}/${_ss_rel}" ] \
            && [ "$(_file_size "${_ss_boot}/${_ss_rel}")" -eq "$_ss_sz" ] \
            && [ "$(_file_size "${_ss_latest}/${_ss_rel}")" -eq "$_ss_sz" ]; then
            return 0
        fi
    fi

    _ss_ok=1
    if [ ! -L "${_ss_boot}/${_ss_rel}" ]; then
        cp -f "$_ss_src" "${_ss_boot}/${_ss_rel}" 2>/dev/null || _ss_ok=0
    else
        _ss_ok=0
    fi
    if [ ! -L "${_ss_latest}/${_ss_rel}" ]; then
        cp -f "$_ss_src" "${_ss_latest}/${_ss_rel}" 2>/dev/null || _ss_ok=0
    else
        _ss_ok=0
    fi
    if [ "$_ss_ok" -eq 1 ] && [ -n "$_ss_sig" ]; then
        _write_cached_sig "$_ss_key" "$_ss_sig"
    fi
    return 0
}

flush_snapshot_to_dir() {
    dest_root="$1"
    logs_root="$dest_root/$DIAG_ROOT_NAME"
    ensure_boot_session_dir "$logs_root" || return 1
    prune_for_disk_space "$logs_root"

    boot_dst="$logs_root/$BOOT_SESSION_DIR"
    latest_dst="$logs_root/latest"
    mkdir -p "$boot_dst/logs" "$latest_dst/logs" 2>/dev/null || return 1

    # 1. Snapshot files (`dmesg`, `cmdline`, `interrupts`, `adv7180`, `camera-pipe`, `bt-wifi-alsa`, `wlcore-post90`):
    #    skipped completely (0 B written) when unchanged since last flush!
    for f in dmesg.txt cmdline.txt interrupts.txt adv7180-regs.txt camera-pipe.txt bt-wifi-alsa.txt wlcore-post90.txt; do
        _sync_snapshot_file_pair "$STAGE_DIR/$f" "$f" "$boot_dst" "$latest_dst"
    done

    # 2. Append-only logs + `telemetry.jsonl`: fast byte-offset delta append (0 B when unchanged!)
    if [ -f "$STAGE_DIR/.append-plan" ]; then
        while IFS='|' read -r _ap_mode _ap_rel _ap_key _ap_p3 _ap_p4 _ap_max _ap_src; do
            [ -n "$_ap_mode" ] && [ -n "$_ap_rel" ] || continue
            _ap_ok=1
            _apply_append_entry_to_dst "$boot_dst" "$_ap_mode" "$_ap_rel" "$_ap_p3" "$_ap_p4" "$_ap_max" "$_ap_src" || _ap_ok=0
            _apply_append_entry_to_dst "$latest_dst" "$_ap_mode" "$_ap_rel" "$_ap_p3" "$_ap_p4" "$_ap_max" "$_ap_src" || _ap_ok=0
            if [ "$_ap_ok" -eq 1 ]; then
                _write_cached_offset "$_ap_key" "$_ap_p4"
            else
                # Invalidate cached offset on partial/mismatched write or live-growth fallback so
                # the next flush performs one clean atomic `full` resync and re-locks delta append!
                _write_cached_offset "$_ap_key" "-1"
            fi
        done < "$STAGE_DIR/.append-plan"
    fi

    # 3. Non-append service snapshots (`.prev`, `mzdd-flight-recorder.txt`, `crash-*.txt`)
    for lf in "$STAGE_DIR"/logs/*; do
        [ -f "$lf" ] && [ ! -L "$lf" ] || continue
        _sync_snapshot_file_pair "$lf" "logs/$(basename "$lf")" "$boot_dst" "$latest_dst"
    done

    # 4. Guest structured logs (`$MZD_GUEST_LOG_DIR`)
    if [ -d "$STAGE_DIR/logs/guest" ] && [ ! -L "$STAGE_DIR/logs/guest" ]; then
        if [ ! -L "$boot_dst/logs/guest" ] && [ ! -L "$latest_dst/logs/guest" ]; then
            mkdir -p "$boot_dst/logs/guest" "$latest_dst/logs/guest" 2>/dev/null || true
            for glf in "$STAGE_DIR"/logs/guest/*; do
                [ -f "$glf" ] && [ ! -L "$glf" ] || continue
                _sync_snapshot_file_pair "$glf" "logs/guest/$(basename "$glf")" "$boot_dst" "$latest_dst"
            done
        fi
    fi
    return 0
}

flush_snapshot() {
    stage_ram_snapshot || return 1

    fl_rc=0
    if [ "$DIR_MODE" -eq 1 ]; then
        if [ -n "${MZD_USB_FAT32_LOCK:-}" ]; then
            if ! FAST_SHUTDOWN="${FAST_SHUTDOWN:-0}" MZD_DIAG_SESSION_FILE="$SESSION_FILE" MZD_DIAG_OFFSETS_DIR="$OFFSETS_DIR" \
                run_with_usb_fat32_lock "$USB_FAT32_LOCK" "$LOCK_TIMEOUT_S" sh "$0" --locked-dir-flush "$USB_DIR"; then
                echo "DRIVE_DIAG_WARN: locked dir flush failed or lock busy ($USB_FAT32_LOCK), skipping flush" >&2
                fl_rc=1
            fi
        else
            if ! acquire_cmuboot_rw_lock "$LOCK_DIR" 50; then
                echo "DRIVE_DIAG_WARN: lock busy ($LOCK_DIR), skipping flush" >&2
                fl_rc=1
            else
                LOCK_HELD=1
                dir_rc=0
                FAST_SHUTDOWN="${FAST_SHUTDOWN:-0}" MZD_DIAG_SESSION_FILE="$SESSION_FILE" MZD_DIAG_OFFSETS_DIR="$OFFSETS_DIR" sh "$0" --locked-dir-flush "$USB_DIR" || dir_rc=$?
                release_cmuboot_rw_lock "$LOCK_DIR"
                LOCK_HELD=0
                [ "$dir_rc" -eq 0 ] || fl_rc="$dir_rc"
            fi
        fi
        if [ "$fl_rc" -eq 0 ]; then
            load_boot_session_id || true
        fi
        cleanup_stage_dir
        return "$fl_rc"
    fi

    if [ -z "$BOOT_DEV" ] || [ ! -b "$BOOT_DEV" ]; then
        cleanup_stage_dir
        return 1
    fi
    if ! FAST_SHUTDOWN="${FAST_SHUTDOWN:-0}" MZD_DIAG_SESSION_FILE="$SESSION_FILE" MZD_DIAG_OFFSETS_DIR="$OFFSETS_DIR" \
        run_with_usb_fat32_lock "$USB_FAT32_LOCK" "$LOCK_TIMEOUT_S" sh "$0" --locked-flush "$BOOT_DEV"; then
        echo "DRIVE_DIAG_WARN: locked flush failed or lock busy ($USB_FAT32_LOCK), skipping flush" >&2
        fl_rc=1
    else
        load_boot_session_id || true
    fi
    cleanup_stage_dir
    return "$fl_rc"
}

_is_scan_dev_node() {
    if [ "${MZD_DIAG_TEST_ALLOW_REGULAR_DEV:-0}" = "1" ]; then
        { [ -b "$1" ] || [ -f "$1" ]; } && [ ! -L "$1" ]
    else
        [ -b "$1" ] && [ ! -L "$1" ]
    fi
}

_seen_file_has_exact() {
    _sf_file="$1"
    _sf_key="$2"
    [ -f "$_sf_file" ] && [ ! -L "$_sf_file" ] || return 1
    while IFS= read -r _sf_ln; do
        [ "$_sf_ln" = "$_sf_key" ] && return 0
    done < "$_sf_file"
    return 1
}

is_diag_target_present() {
    if [ "$DIR_MODE" -eq 1 ]; then
        has_diag_marker "$USB_DIR"
        return $?
    fi
    [ -n "$BOOT_DEV" ] && _is_scan_dev_node "$BOOT_DEV" || return 1
    if _sd_disk_name_into "$BOOT_DEV"; then
        _dev_sysfs_size "$BOOT_DEV" "$_DISK_NAME_OUT" "${BOOT_DEV##*/}" "$SYS_BLOCK_DIR"
        [ "$_DEV_SYSFS_SIZE" = "0" ] && return 1
    fi
    return 0
}

detach_diag_target() {
    dt_reason="${1:-unplugged}"
    echo "DRIVE_DIAG_DETACHED: target=${USB_DIR:-${BOOT_DEV:-none}} reason=${dt_reason}"
    DIAG_ATTACHED=0
    BOOT_SESSION_DIR=""
    if [ "$DIR_MODE" -eq 0 ]; then
        BOOT_DEV=""
    fi
    if [ -n "$SESSION_FILE" ] && [ ! -L "$SESSION_FILE" ]; then
        rm -f "$SESSION_FILE" 2>/dev/null || true
    fi
    reset_flush_offsets
    if [ -n "$PROBE_SEEN_FILE" ]; then
        rm -f "$PROBE_SEEN_FILE" 2>/dev/null || true
    fi
}

# Scan removable, writable `/dev/sd*` FAT16/FAT32 partitions strictly read-only for a regular
# non-symlink `MZD_DRIVE_DIAG` marker at root (NEVER touches `mmcblk*`/`ffx*`/`mtd*`, skips
# `size == 0` empty readers and read-only OEM Mazda Nav SD cards, and pure-shell negative-caches
# non-FAT / unformatted / non-diag sticks by `(dev, size, model)` until unplugged or swapped).
scan_removable_diag_dev() {
    _probe_cache_prune "$PROBE_SEEN_FILE" "$SYS_BLOCK_DIR"

    for cand in "$DEV_DIR"/sd[a-z][0-9]* "$DEV_DIR"/sd[a-z]; do
        _is_scan_dev_node "$cand" || continue
        c_base="${cand##*/}"
        case "$c_base" in
            sd[a-z])
                [ -e "${cand}1" ] && continue
                c_disk="$c_base"
                ;;
            sd[a-z][0-9]*)
                _sd_disk_name_into "$cand" || continue
                c_disk="$_DISK_NAME_OUT"
                ;;
            *)
                continue
                ;;
        esac
        is_removable_writable_sd_disk "$c_disk" "$c_base" "$SYS_BLOCK_DIR" || continue

        _dev_sysfs_size "$cand" "$c_disk" "$c_base" "$SYS_BLOCK_DIR"
        [ "$_DEV_SYSFS_SIZE" = "0" ] && continue
        c_sz="${_DEV_SYSFS_SIZE:-unknown}"

        c_mod=""
        if [ -r "${SYS_BLOCK_DIR}/${c_disk}/device/model" ]; then
            IFS= read -r c_mod < "${SYS_BLOCK_DIR}/${c_disk}/device/model" 2>/dev/null || c_mod=""
            c_mod="${c_mod%"$CR"}"
            while :; do
                case "$c_mod" in
                    *'|'*) c_mod="${c_mod%%|*}_${c_mod#*|}" ;;
                    *) break ;;
                esac
            done
        fi
        [ -n "$c_mod" ] || c_mod="nomodel"
        c_key="${cand}|${c_sz}|${c_mod}"
        if _seen_file_has_exact "$PROBE_SEEN_FILE" "$c_key"; then
            continue
        fi
        if ! read_fat_label "$cand" >/dev/null 2>&1; then
            printf '%s\n' "$c_key" >> "$PROBE_SEEN_FILE" 2>/dev/null || true
            continue
        fi
        probe_rc=0
        if [ -n "${MZD_DIAG_TEST_PROBE_CMD:-}" ]; then
            "$MZD_DIAG_TEST_PROBE_CMD" "$cand" || probe_rc=$?
        else
            run_with_usb_fat32_lock "$USB_FAT32_LOCK" "$LOCK_TIMEOUT_S" sh "$0" --locked-probe "$cand" || probe_rc=$?
        fi
        if [ "$probe_rc" -eq 0 ]; then
            BOOT_DEV="$cand"
            return 0
        fi
        # Keep transient lock contention (rc=75) retryable; negative-cache absent-marker sticks.
        if [ "$probe_rc" -ne 75 ]; then
            printf '%s\n' "$c_key" >> "$PROBE_SEEN_FILE" 2>/dev/null || true
        fi
    done
    return 1
}

try_attach_diag_target() {
    if [ "$DIR_MODE" -eq 1 ]; then
        has_diag_marker "$USB_DIR"
        return $?
    fi
    scan_removable_diag_dev
}

flush_if_attached() {
    [ "$DIAG_ATTACHED" -eq 1 ] || return 0
    if ! flush_snapshot; then
        if [ "$AUTO_SCAN" -eq 1 ] && ! is_diag_target_present; then
            detach_diag_target "io_error"
        fi
        return 1
    fi
    return 0
}

# Internal child dispatch executed strictly while parent holds shared `/run/mzd-init/usb-fat32.lock` flock!
if [ "$LOCKED_ACTION" = "probe" ]; then
    [ -n "$BOOT_DEV" ] && [ -b "$BOOT_DEV" ] || exit 1
    mkdir -p "$MNT_DIR" 2>/dev/null || true
    if is_mountpoint_active "$MNT_DIR"; then
        mount -o remount,ro "$MNT_DIR" 2>/dev/null || true
        umount "$MNT_DIR" 2>/dev/null || exit 1
    fi
    marker_ok=0
    if mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$BOOT_DEV" "$MNT_DIR" 2>/dev/null; then
        MOUNTED_BY_US=1
        MOUNTED_RW=0
        if has_diag_marker "$MNT_DIR"; then
            marker_ok=1
        fi
        cleanup_mount
    else
        cleanup_mount
    fi
    [ "$marker_ok" -eq 1 ] && exit 0
    exit 1
elif [ "$LOCKED_ACTION" = "flush" ]; then
    [ -n "$BOOT_DEV" ] && [ -b "$BOOT_DEV" ] || exit 1
    load_boot_session_id || true
    mkdir -p "$MNT_DIR" 2>/dev/null || true
    if is_mountpoint_active "$MNT_DIR"; then
        mount -o remount,ro "$MNT_DIR" 2>/dev/null || true
        umount "$MNT_DIR" 2>/dev/null || exit 1
    fi
    flush_rc=1
    if mount_diag_dev_rw "$BOOT_DEV"; then
        # Re-verify regular marker before writing (fail-closed if drive swapped!)
        if has_diag_marker "$MNT_DIR"; then
            if flush_snapshot_to_dir "$MNT_DIR"; then
                save_boot_session_id || true
                flush_rc=0
            fi
        fi
        cleanup_mount
        exit "$flush_rc"
    fi
    cleanup_mount
    exit 1
elif [ "$LOCKED_ACTION" = "dir-flush" ]; then
    [ -n "$USB_DIR" ] && [ -d "$USB_DIR" ] || exit 1
    load_boot_session_id || true
    if ! has_diag_marker "$USB_DIR"; then
        exit 1
    fi
    if flush_snapshot_to_dir "$USB_DIR"; then
        save_boot_session_id || true
        sync
        exit 0
    fi
    exit 1
fi

# 1. Fail-closed marker check:
#    - Fixed-target mode (AUTO_SCAN=0): strictly RO once; exits 0 with ZERO writes if absent!
#    - Hotplug mode (AUTO_SCAN=1, Path A): stays 100% DORMANT in a pure-shell `sleep 5` watch
#      (ZERO `dd|od|awk`, ZERO `iw`/`wlcore` debugfs, ZERO `bluetoothctl`/`i2cdump`, ZERO storage
#      writes!) until a removable FAT32 USB/SD carrying regular non-symlink `MZD_DRIVE_DIAG` is
#      plugged in at boot OR mid-drive!
prev_rev="0"
audio_heavy_done=0
rev_exit_heavy_done=0
rev_exit_heavy_countdown=0
wlcore_post90_done=0
last_crash_cnt=0
last_cprxd_audio_cnt=0

if [ "$AUTO_SCAN" -eq 0 ]; then
    if [ "$DIR_MODE" -eq 1 ]; then
        if ! has_diag_marker "$USB_DIR"; then
            echo "DRIVE_DIAG_SKIPPED: marker MZD_DRIVE_DIAG absent in $USB_DIR"
            exit 0
        fi
    else
        if [ -z "$BOOT_DEV" ] || [ ! -b "$BOOT_DEV" ]; then
            echo "DRIVE_DIAG_SKIPPED: no boot block device"
            exit 0
        fi
        if ! run_with_usb_fat32_lock "$USB_FAT32_LOCK" "$LOCK_TIMEOUT_S" sh "$0" --locked-probe "$BOOT_DEV"; then
            echo "DRIVE_DIAG_SKIPPED: marker MZD_DRIVE_DIAG absent or lock busy on $BOOT_DEV"
            exit 0
        fi
    fi
    DIAG_ATTACHED=1
    echo "DRIVE_DIAG_ARMED: target=${USB_DIR:-$BOOT_DEV} poll_us=$POLL_INTERVAL_US telem_ticks=$TELEM_TICKS flush_ticks=$FLUSH_TICKS active_flush_ticks=$ACTIVE_FLUSH_TICKS cprxd_check_ticks=$CPRXD_CHECK_TICKS rev_exit_delay_ticks=$REV_EXIT_HEAVY_DELAY_TICKS max_boots=$MAX_BOOT_DIRS wifi_1hz_ticks=$WIFI_1HZ_TICKS"
else
    echo "DRIVE_DIAG_AUTOSCAN_START: mode=dormant dormant_sleep_s=$DORMANT_SLEEP_S poll_us=$POLL_INTERVAL_US telem_ticks=$TELEM_TICKS flush_ticks=$FLUSH_TICKS active_flush_ticks=$ACTIVE_FLUSH_TICKS cprxd_check_ticks=$CPRXD_CHECK_TICKS rev_exit_delay_ticks=$REV_EXIT_HEAVY_DELAY_TICKS max_boots=$MAX_BOOT_DIRS wifi_1hz_ticks=$WIFI_1HZ_TICKS"
    if ! is_reverse_fast_active && try_attach_diag_target; then
        DIAG_ATTACHED=1
        echo "DRIVE_DIAG_ARMED: target=${USB_DIR:-$BOOT_DEV} mode=auto-scan"
    fi
fi

write_pid_file_atomic

# 2. Startup ADV7180 + heavy hardware snapshot + initial RAM telemetry row + flush
#    (STRICTLY ONLY when DIAG_ATTACHED=1 — zero probes & zero forks when dormant!
#    Heavy hardware probe is deferred until uptime >= STARTUP_HEAVY_MIN_UPTIME_S so
#    it never collides with cold Home boot or initial CarPlay connect!).
startup_heavy_pending=0
startup_heavy_reason="startup"
if [ "$DIAG_ATTACHED" -eq 1 ]; then
    is_reverse_fast_active || true
    prev_rev="$CUR_REV"
    audio_heavy_done=0
    rev_exit_heavy_done=0
    rev_exit_heavy_countdown=0
    wlcore_post90_done=0
    _reset_wifi_1hz_state
    _count_crash_files
    last_crash_cnt="$CUR_CRASH_CNT"
    _count_cprxd_audio_events
    last_cprxd_audio_cnt="$CUR_CPRXD_AUDIO_CNT"
    # 1-shot startup ADV7180 I2C2 dump only when NOT actively in Reverse (zero I2C2 race with mzd-cam!)
    if [ "$prev_rev" -eq 0 ]; then
        capture_adv7180 "startup"
    fi
    if startup_heavy_ready; then
        capture_heavy_snapshot "startup"
    else
        startup_heavy_pending=1
        startup_heavy_reason="startup"
    fi
    if [ "$prev_rev" -eq 0 ] && wlcore_post90_ready; then
        wlcore_post90_done=1
        capture_wlcore_post90_snapshot
    fi
    append_telemetry_sample
    if [ "$prev_rev" -eq 0 ]; then
        append_wifi_1hz_sample
    fi
    flush_if_attached || true
fi

if [ "$RUN_ONCE" = "1" ]; then
    echo "DRIVE_DIAG_ONCE_DONE"
    exit 0
fi

# 3. Main loop:
#    - Dormant mode (AUTO_SCAN=1 & DIAG_ATTACHED=0): pure-shell `sleep 5` watch (0.2 Hz;
#      zero `dd|od|awk`, zero `iw`/`wlcore`, zero `bluetoothctl`/`i2cdump`) until `MZD_DRIVE_DIAG`
#      attaches mid-drive, then arms immediately with an `attach` snapshot & flush!
#    - Active armed mode (DIAG_ATTACHED=1): 500 ms interruptible zero-fork Reverse watcher
#      (flag file + GPIO43 only; zero `dd|od|awk` in steady state!), 1 Hz Wi-Fi spike telemetry
#      (paused during Reverse), 10 s RAM telemetry, 30 s targeted USB flush (deferred while
#      Reverse active, zero periodic global `sync`), 1-shot post-90 s calm `wlcore-post90.txt`,
#      1-shot deferred (~2 s) post-Reverse heavy snapshot (ZERO `i2cdump` on Reverse edges!),
#      non-exiting `SIGUSR1` fast flush, final `SIGTERM` flush, and clean detach on unplug!
telem_ticks=0
flush_ticks=0
cprxd_ticks=0
wifi_1hz_ticks=0
while [ "$STOP_REQ" -eq 0 ]; do
    if [ "$FLUSH_REQ" -eq 1 ]; then
        handle_usr1_flush
        telem_ticks=0
        flush_ticks=0
        [ "$STOP_REQ" -eq 0 ] || break
    fi
    if [ "$AUTO_SCAN" -eq 1 ] && [ "$DIAG_ATTACHED" -eq 0 ]; then
        dormant_sleep
        [ "$STOP_REQ" -eq 0 ] || break
        if [ "$FLUSH_REQ" -eq 1 ]; then
            handle_usr1_flush
            continue
        fi
        if ! is_reverse_fast_active && try_attach_diag_target; then
            DIAG_ATTACHED=1
            echo "DRIVE_DIAG_HOTPLUG_ARMED: target=${USB_DIR:-$BOOT_DEV}"
            is_reverse_fast_active || true
            prev_rev="$CUR_REV"
            audio_heavy_done=0
            rev_exit_heavy_done=0
            rev_exit_heavy_countdown=0
            wlcore_post90_done=0
            _reset_wifi_1hz_state
            _count_crash_files
            last_crash_cnt="$CUR_CRASH_CNT"
            _count_cprxd_audio_events
            last_cprxd_audio_cnt="$CUR_CPRXD_AUDIO_CNT"
            if [ "$prev_rev" -eq 0 ]; then
                capture_adv7180 "attach"
            fi
            if startup_heavy_ready; then
                capture_heavy_snapshot "attach"
                startup_heavy_pending=0
            else
                startup_heavy_pending=1
                startup_heavy_reason="attach"
            fi
            if [ "$prev_rev" -eq 0 ] && wlcore_post90_ready; then
                wlcore_post90_done=1
                capture_wlcore_post90_snapshot
            fi
            append_telemetry_sample
            if [ "$prev_rev" -eq 0 ]; then
                append_wifi_1hz_sample
            fi
            flush_if_attached || true
            telem_ticks=0
            flush_ticks=0
            cprxd_ticks=0
            wifi_1hz_ticks=0
        fi
        continue
    fi

    active_sleep
    [ "$STOP_REQ" -eq 0 ] || break
    if [ "$FLUSH_REQ" -eq 1 ]; then
        handle_usr1_flush
        telem_ticks=0
        flush_ticks=0
        continue
    fi

    # Mid-drive unplug handling (AUTO_SCAN=1): detach & drop straight back to dormant mode!
    if [ "$AUTO_SCAN" -eq 1 ] && ! is_diag_target_present; then
        detach_diag_target "unplugged"
        startup_heavy_pending=0
        rev_exit_heavy_done=0
        rev_exit_heavy_countdown=0
        wlcore_post90_done=0
        _reset_wifi_1hz_state
        telem_ticks=0
        flush_ticks=0
        cprxd_ticks=0
        wifi_1hz_ticks=0
        continue
    fi

    force_flush=0

    is_reverse_fast_active || true
    cur_rev="$CUR_REV"
    if [ "$startup_heavy_pending" -eq 1 ] && [ "$cur_rev" -eq 0 ] && startup_heavy_ready; then
        startup_heavy_pending=0
        capture_heavy_snapshot "$startup_heavy_reason"
        force_flush=1
    fi
    if [ "$wlcore_post90_done" -eq 0 ] && [ "$cur_rev" -eq 0 ] && wlcore_post90_ready; then
        wlcore_post90_done=1
        capture_wlcore_post90_snapshot
        force_flush=1
    fi
    if [ "$cur_rev" != "$prev_rev" ]; then
        if [ "$cur_rev" = "1" ]; then
            # Never hammer I2C2 (`i2cdump`) or force a USB flush while Reverse is active!
            rev_exit_heavy_countdown=0
            wifi_1hz_ticks=0
            _reset_wifi_1hz_prev
        else
            # Defer 1-shot post-Reverse heavy snapshot by ~2 s so it never contends with
            # Reverse -> CarPlay exit animation, and cap strictly to ONCE per boot!
            if [ "$rev_exit_heavy_done" -eq 0 ]; then
                rev_exit_heavy_countdown="$REV_EXIT_HEAVY_DELAY_TICKS"
            fi
        fi
        prev_rev="$cur_rev"
    elif [ "$cur_rev" -eq 0 ] && [ "$rev_exit_heavy_countdown" -gt 0 ]; then
        rev_exit_heavy_countdown=$((rev_exit_heavy_countdown - 1))
        if [ "$rev_exit_heavy_countdown" -eq 0 ] && [ "$rev_exit_heavy_done" -eq 0 ]; then
            rev_exit_heavy_done=1
            capture_heavy_snapshot "reverse_exit"
            force_flush=1
        fi
    fi

    # Capture heavy hardware state ONCE when CarPlay/ALSA audio first transitions to RUNNING
    # (and clear startup_heavy_pending so heavy_probe never fires twice back-to-back!).
    audio_running=0
    if is_pcm_audio_running; then
        audio_running=1
        if [ "$audio_heavy_done" -eq 0 ]; then
            audio_heavy_done=1
            startup_heavy_pending=0
            capture_heavy_snapshot "first_audio_active"
            force_flush=1
        fi
    fi

    # Immediate early flush whenever `/tmp/cprxd.log` grows with audio open/setup-error markers
    # (captures `SETUP_AUDIO_FAILED` / `AUDIO_RX_ERR` even if ALSA never enters `RUNNING`;
    # deferred while Reverse is active).
    cprxd_ticks=$((cprxd_ticks + 1))
    if [ "$cur_rev" -eq 0 ] && [ "$cprxd_ticks" -ge "$CPRXD_CHECK_TICKS" ]; then
        cprxd_ticks=0
        _count_cprxd_audio_events
        if [ "$CUR_CPRXD_AUDIO_CNT" -gt "$last_cprxd_audio_cnt" ]; then
            last_cprxd_audio_cnt="$CUR_CPRXD_AUDIO_CNT"
            if [ "$audio_heavy_done" -eq 0 ]; then
                audio_heavy_done=1
                startup_heavy_pending=0
                capture_heavy_snapshot "cprxd_audio_event"
            fi
            force_flush=1
        elif [ "$CUR_CPRXD_AUDIO_CNT" -lt "$last_cprxd_audio_cnt" ]; then
            last_cprxd_audio_cnt="$CUR_CPRXD_AUDIO_CNT"
        fi
    fi

    # High-res 1 Hz Wi-Fi spike telemetry (strictly armed-only & paused while Reverse is active;
    # runs before `force_flush` so forced flushes include the current 1 Hz row!).
    if [ "$cur_rev" -eq 0 ]; then
        wifi_1hz_ticks=$((wifi_1hz_ticks + 1))
        if [ "$wifi_1hz_ticks" -ge "$WIFI_1HZ_TICKS" ]; then
            wifi_1hz_ticks=0
            append_wifi_1hz_sample
        fi
    fi

    # Immediate USB flush if any new supervise.sh crash archive appeared in LOG_SRC_DIR
    _count_crash_files
    if [ "$CUR_CRASH_CNT" -gt "$last_crash_cnt" ]; then
        last_crash_cnt="$CUR_CRASH_CNT"
        force_flush=1
    fi

    if [ "$force_flush" -eq 1 ]; then
        append_telemetry_sample
        flush_if_attached || true
        telem_ticks=0
        flush_ticks=0
        continue
    fi

    telem_ticks=$((telem_ticks + 1))
    flush_ticks=$((flush_ticks + 1))
    if [ "$telem_ticks" -ge "$TELEM_TICKS" ]; then
        append_telemetry_sample
        telem_ticks=0
    fi

    eff_flush_ticks="$FLUSH_TICKS"
    if [ "$audio_running" -eq 1 ] && [ "$ACTIVE_FLUSH_TICKS" -gt "$eff_flush_ticks" ]; then
        eff_flush_ticks="$ACTIVE_FLUSH_TICKS"
    fi
    if [ "$DIAG_ATTACHED" -eq 1 ] && [ "$cur_rev" -eq 0 ] && [ "$flush_ticks" -ge "$eff_flush_ticks" ]; then
        append_telemetry_sample
        flush_if_attached || true
        telem_ticks=0
        flush_ticks=0
    fi
done

# Fast SIGTERM shutdown flush (ACC OFF or pre-reboot): skip slow i2cdump/bluetoothctl heavy
# probes and live mzdctl IPC (use pre-dumped `/tmp/mzdd-flight-recorder.txt` instead) so
# attached flush finishes in ~150-250 ms (< 10 ms when dormant) with zero mzdd wait deadlock,
# and stamp `${RUN_DIR}/drive-diag-flushed` before exiting cleanly!
if [ "$DIAG_ATTACHED" -eq 1 ]; then
    FAST_SHUTDOWN=1
    append_telemetry_sample
    flush_if_attached || true
fi
stamp_flushed_marker
exit 0
