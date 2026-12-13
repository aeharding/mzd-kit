#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Lightweight POSIX Crash-Restart Supervisor
#
# Supervises long-running Layer-1, sidecar, and Guest services (mzdd, mzd-guest, mzd-vpu,
# mzd-cam, cprxd) with:
# - Immediate initial spawn (0 s startup penalty)
# - Bounded exponential backoff on rapid crashes (1 -> 2 -> 4 -> 8 -> 15 s; resets after 30 s uptime)
# - Bounded tmpfs log rotation (keeps at most 1 .prev backup; protects 1 GiB CMU RAM)
# - Clean SIGTERM/SIGINT forwarding and PID file cleanup
# - Optional crash-loop auto-rescue into factory Mazda Connect via kexec-stock (#52)
#
# Usage: supervise.sh <service-name> <log-file> <max-log-bytes> [--crash-rescue-stock <img_path> [window_s]] -- <cmd> [args...]

set -u

if [ "$#" -lt 5 ]; then
    echo "Usage: $0 <name> <log_file> <max_log_bytes> [--crash-rescue-stock <img_path> [window_s]] -- <cmd> [args...]" >&2
    exit 2
fi

SVC_NAME="$1"
LOG_FILE="$2"
MAX_LOG_BYTES="$3"
shift 3

RESCUE_STOCK_IMG=""
RESCUE_WINDOW_S=30
while [ "$#" -gt 0 ]; do
    case "$1" in
        --crash-rescue-stock)
            if [ "$#" -lt 2 ] || [ -z "$2" ]; then
                echo "supervise: --crash-rescue-stock requires a file path" >&2
                exit 2
            fi
            RESCUE_STOCK_IMG="$2"
            shift 2
            if [ "$#" -gt 0 ] && [ "$1" != "--" ]; then
                case "$1" in
                    ""|*[!0-9]*)
                        echo "supervise: invalid --crash-rescue-stock window_s: $1" >&2
                        exit 2
                        ;;
                esac
                if [ "$1" -le 0 ]; then
                    echo "supervise: --crash-rescue-stock window_s must be > 0: $1" >&2
                    exit 2
                fi
                RESCUE_WINDOW_S="$1"
                shift
            fi
            ;;
        --)
            shift
            break
            ;;
        *)
            echo "Usage: $0 <name> <log_file> <max_log_bytes> [--crash-rescue-stock <img_path> [window_s]] -- <cmd> [args...]" >&2
            exit 2
            ;;
    esac
done

if [ "$#" -lt 1 ]; then
    echo "Usage: $0 <name> <log_file> <max_log_bytes> [--crash-rescue-stock <img_path> [window_s]] -- <cmd> [args...]" >&2
    exit 2
fi

# When supervising `mzdd` with a resolved `--crash-rescue-stock` image (e.g. Path A
# `switch_root` where `/lib/stock/ffx00-stock.bin` was preserved onto `/run/mzd-boot/ffx00-stock.bin`),
# pass `--stock-backup <img_path>` unless already explicitly present. Never mutate other commands.
if [ -n "$RESCUE_STOCK_IMG" ]; then
    case "$1" in
        mzdd|*/mzdd)
            has_stock_backup=0
            for child_arg in "$@"; do
                case "$child_arg" in
                    --stock-backup|--stock-backup=*)
                        has_stock_backup=1
                        break
                        ;;
                esac
            done
            if [ "$has_stock_backup" -eq 0 ]; then
                set -- "$@" --stock-backup "$RESCUE_STOCK_IMG"
            fi
            ;;
    esac
fi

case "$SVC_NAME" in
    ""|*[!A-Za-z0-9._-]*)
        echo "supervise: invalid service name: $SVC_NAME" >&2
        exit 2
        ;;
esac
case "$MAX_LOG_BYTES" in
    ""|*[!0-9]*) MAX_LOG_BYTES=262144 ;;
esac

RUN_DIR="${MZD_SUPERVISE_RUN_DIR:-/run/mzd-init}"
CRASH_DIR="${MZD_SUPERVISE_CRASH_DIR:-/tmp}"
CRASH_MAX_FILES="${MZD_SUPERVISE_CRASH_MAX:-20}"
DMESG_CMD="${MZD_SUPERVISE_DMESG_CMD:-}"
MAX_RESTARTS="${MZD_SUPERVISE_MAX_RESTARTS:-0}"
BACKOFF_MAX="${MZD_SUPERVISE_BACKOFF_MAX:-15}"
HEALTHY_UPTIME_S="${MZD_SUPERVISE_HEALTHY_S:-30}"
RESCUE_BOOT_BIN="${MZD_BOOT_BIN:-/bin/mzd-carrier}"
RESCUE_MENU_BIN="${MZD_MENU_BIN:-/bin/mzd-boot}"

mkdir -p "$RUN_DIR" "$(dirname "$LOG_FILE")" 2>/dev/null || true
SUP_PID_FILE="$RUN_DIR/supervise-${SVC_NAME}.pid"
CHILD_PID_FILE="$RUN_DIR/${SVC_NAME}.pid"

echo "$$" > "$SUP_PID_FILE"

CHILD_PID=""
SLEEP_PID=""
STOPPING=0

mono_secs() {
    if [ -r /proc/uptime ]; then
        awk '{print int($1)}' /proc/uptime 2>/dev/null || date +%s
    else
        date +%s
    fi
}

rotate_log_if_needed() {
    [ -f "$LOG_FILE" ] && [ ! -L "$LOG_FILE" ] || return 0
    sz=$(wc -c < "$LOG_FILE" 2>/dev/null | tr -d ' ')
    case "$sz" in
        ""|*[!0-9]*) return 0 ;;
    esac
    if [ "$sz" -gt "$MAX_LOG_BYTES" ]; then
        mv -f "$LOG_FILE" "${LOG_FILE}.prev" 2>/dev/null || : > "$LOG_FILE"
    fi
}

archive_crash_report() {
    cr_rc="$1"
    cr_end_s="$2"
    cr_lived="$3"
    cr_restarts="$4"
    [ "$cr_rc" -ne 0 ] || return 0

    mkdir -p "$CRASH_DIR" 2>/dev/null || return 0
    cr_file="${CRASH_DIR}/crash-${SVC_NAME}-${cr_end_s}.txt"
    if [ -e "$cr_file" ]; then
        cr_file="${CRASH_DIR}/crash-${SVC_NAME}-${cr_end_s}-${cr_restarts}.txt"
    fi
    cr_sig="none"
    if [ "$cr_rc" -gt 128 ] && [ "$cr_rc" -le 192 ]; then
        cr_sig="$((cr_rc - 128))"
    fi
    cr_tmp="${cr_file}.tmp.$$"
    {
        printf 'CRASH_ARCHIVE: service=%s attempt=%d uptime_s=%s lived_s=%s exit_code=%d signal=%s\n' \
            "$SVC_NAME" "$cr_restarts" "$cr_end_s" "$cr_lived" "$cr_rc" "$cr_sig"
        printf '=== last 200 lines of %s ===\n' "$LOG_FILE"
        if [ -f "$LOG_FILE" ] && [ ! -L "$LOG_FILE" ] && [ -r "$LOG_FILE" ]; then
            tail -n 200 "$LOG_FILE" 2>/dev/null || true
        else
            echo "(log unavailable)"
        fi
        printf '=== last 60 lines of dmesg ===\n'
        if [ -n "$DMESG_CMD" ]; then
            "$DMESG_CMD" 2>&1 | tail -n 60 || true
        elif command -v dmesg >/dev/null 2>&1; then
            dmesg 2>&1 | tail -n 60 || true
        else
            echo "(dmesg unavailable)"
        fi
    } > "$cr_tmp" 2>/dev/null && mv -f "$cr_tmp" "$cr_file" 2>/dev/null || rm -f "$cr_tmp" 2>/dev/null || true

    # Bound crash archive count so a crash loop can never exhaust tmpfs RAM
    case "$CRASH_MAX_FILES" in
        ""|*[!0-9]*) CRASH_MAX_FILES=20 ;;
    esac
    if [ "$CRASH_MAX_FILES" -gt 0 ]; then
        cr_count=$(ls -1 "$CRASH_DIR"/crash-*.txt 2>/dev/null | wc -l | tr -d ' \t\r\n')
        case "$cr_count" in
            ""|*[!0-9]*) cr_count=0 ;;
        esac
        if [ "$cr_count" -gt "$CRASH_MAX_FILES" ]; then
            cr_drop=$((cr_count - CRASH_MAX_FILES))
            ls -1tr "$CRASH_DIR"/crash-*.txt 2>/dev/null | head -n "$cr_drop" | while IFS= read -r old_cr; do
                [ -f "$old_cr" ] && [ ! -L "$old_cr" ] && rm -f "$old_cr" 2>/dev/null || true
            done
        fi
    fi
}

cleanup_and_exit() {
    STOPPING=1
    if [ -n "$SLEEP_PID" ] && kill -0 "$SLEEP_PID" 2>/dev/null; then
        kill -TERM "$SLEEP_PID" 2>/dev/null || true
    fi
    if [ -n "$CHILD_PID" ] && kill -0 "$CHILD_PID" 2>/dev/null; then
        kill -TERM "$CHILD_PID" 2>/dev/null || true
        i=0
        while [ "$i" -lt 20 ]; do
            kill -0 "$CHILD_PID" 2>/dev/null || break
            if command -v usleep >/dev/null 2>&1; then
                usleep 100000
            else
                sleep 1
                i=$((i + 9))
            fi
            i=$((i + 1))
        done
        if kill -0 "$CHILD_PID" 2>/dev/null; then
            kill -KILL "$CHILD_PID" 2>/dev/null || true
        fi
        wait "$CHILD_PID" 2>/dev/null || true
    fi
    rm -f "$CHILD_PID_FILE" "$SUP_PID_FILE"
    exit 0
}

trap cleanup_and_exit TERM INT HUP

restarts=0
backoff=1
crash_t1=""
crash_t2=""

while [ "$STOPPING" -eq 0 ]; do
    rotate_log_if_needed
    start_s=$(mono_secs)
    printf '[supervise:%s] starting (attempt=%d): %s\n' "$SVC_NAME" "$((restarts + 1))" "$1" >> "$LOG_FILE"

    "$@" >> "$LOG_FILE" 2>&1 &
    CHILD_PID=$!
    echo "$CHILD_PID" > "$CHILD_PID_FILE"

    wait "$CHILD_PID"
    rc=$?
    CHILD_PID=""
    rm -f "$CHILD_PID_FILE"

    [ "$STOPPING" -eq 0 ] || break

    end_s=$(mono_secs)
    lived=$((end_s - start_s))
    restarts=$((restarts + 1))

    printf '[supervise:%s] exited rc=%d after %ds (restarts=%d)\n' "$SVC_NAME" "$rc" "$lived" "$restarts" >> "$LOG_FILE"
    if [ "$rc" -ne 0 ]; then
        archive_crash_report "$rc" "$end_s" "$lived" "$restarts"
    fi
    rotate_log_if_needed

    # Real-car crash-loop auto-rescue lifeline (#52): if the supervised service exits 3 times
    # within RESCUE_WINDOW_S monotonic seconds and the Split-TOOB Stock image exists, drop
    # cleanly back into factory Mazda Connect via kexec-stock so a daemon bug never strands a driver.
    if [ "$lived" -ge "$HEALTHY_UPTIME_S" ]; then
        backoff=1
        crash_t1=""
        crash_t2=""
    elif [ -n "$RESCUE_STOCK_IMG" ]; then
        if [ -n "$crash_t1" ] && [ $((end_s - crash_t1)) -le "$RESCUE_WINDOW_S" ]; then
            if [ -f "$RESCUE_STOCK_IMG" ] && [ ! -L "$RESCUE_STOCK_IMG" ]; then
                rescue_menu_ok=0
                if [ -x "$RESCUE_MENU_BIN" ] && [ ! -L "$RESCUE_MENU_BIN" ]; then
                    rescue_msg="CRASH_LOOP_RECOVERY_MENU: service=${SVC_NAME} crashes=3 window_s=${RESCUE_WINDOW_S} img=${RESCUE_STOCK_IMG} -> mzd-boot menu --recovery"
                    printf '[supervise:%s] %s\n' "$SVC_NAME" "$rescue_msg" >> "$LOG_FILE"
                    echo "$rescue_msg"
                    if "$RESCUE_MENU_BIN" menu --recovery --stock-toob "$RESCUE_STOCK_IMG" >> "$LOG_FILE" 2>&1; then
                        rescue_menu_ok=1
                    fi
                fi
                if [ "$rescue_menu_ok" -eq 0 ] && [ -x "$RESCUE_BOOT_BIN" ] && [ ! -L "$RESCUE_BOOT_BIN" ]; then
                    rescue_msg="CRASH_LOOP_AUTO_RESCUE: service=${SVC_NAME} crashes=3 window_s=${RESCUE_WINDOW_S} img=${RESCUE_STOCK_IMG} -> kexec-stock"
                    printf '[supervise:%s] %s\n' "$SVC_NAME" "$rescue_msg" >> "$LOG_FILE"
                    echo "$rescue_msg"
                    "$RESCUE_BOOT_BIN" kexec-stock --ffx00-image "$RESCUE_STOCK_IMG" >> "$LOG_FILE" 2>&1 || true
                fi
            fi
            crash_t1=""
            crash_t2=""
        else
            crash_t1="$crash_t2"
            crash_t2="$end_s"
        fi
    fi

    if [ "$MAX_RESTARTS" -gt 0 ] && [ "$restarts" -ge "$MAX_RESTARTS" ]; then
        break
    fi

    # Interruptible sleep so SIGTERM shuts down immediately
    sleep "$backoff" &
    SLEEP_PID=$!
    wait "$SLEEP_PID" 2>/dev/null || true
    SLEEP_PID=""

    next_backoff=$((backoff * 2))
    if [ "$next_backoff" -gt "$BACKOFF_MAX" ]; then
        backoff="$BACKOFF_MAX"
    else
        backoff="$next_backoff"
    fi
done

rm -f "$CHILD_PID_FILE" "$SUP_PID_FILE"
exit 0
