#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot Phase 4 — Stock Mazda Connect Gen-1 Native OEM Opera 3-Button USB Prompt
#
# Runs detached (via `setsid`) on Stock Mazda Connect 74.00.324A+ so `jci-autoupdate`
# returns immediately without blocking `L_jciUpdateS`.
#
# Safety & co-residency guarantees:
# - Strictly BusyBox 1.20 POSIX `/bin/sh` (zero `local`, zero `[[`, zero GNU-only flags).
# - Verifies USB `cmu-boot.toml` + SHA-256 via staged `mzd-carrier verify` BEFORE showing
#   any UI (music/charging/corrupt USB sticks stay 100% silent).
# - Displays Mazda's real native OEM Opera `Dialog3Ctrl` (`<Name> on USB` -> `Cancel` ·
#   `Try` · `Install`), supporting BOTH Commander knob (ghost-touch immune!) AND touch.
# - Never interrupts safety contexts (`backupparking` / `phone` / `mobile911`) and cleanly
#   brings Opera forward when Stock CarPlay / Android Auto is in foreground.
# - `Cancel` = zero writes, zero reboot; `Try` = warm-kexec live from USB (zero flash
#   writes, FMVSS 111 Reverse guarded); `Install` = parked + Reverse + voltage + factory
#   Sector-0 backup checks -> atomic Split-TOOB (with MZF1 + mandatory embedded Stock) or
#   reversible Mode-A bootstrap install -> restart into installed `<Name>`.

set -eu

LC_ALL=C
export LC_ALL
umask 077

SELF_DIR="$(cd "$(dirname "$0")" && pwd -P)"
SELF_SCRIPT="${SELF_DIR}/$(basename "$0")"

# ---------------------------------------------------------------------------
# Pure POSIX helpers (shared by both controller & per-connection HTTP handler)
# ---------------------------------------------------------------------------

trim_cr() {
    printf '%s' "$1" | tr -d '\r'
}

json_escape() {
    printf '%s' "$1" | awk '
        BEGIN { ORS = "" }
        {
            if (NR > 1) printf "\\n"
            gsub(/\\/, "\\\\")
            gsub(/"/, "\\\"")
            printf "%s", $0
        }
    '
}

compute_sha256() {
    target="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$target" | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$target" | awk '{print $NF}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$target" | awk '{print $1}'
    else
        return 1
    fi
}

file_size_bytes() {
    wc -c < "$1" 2>/dev/null | tr -d ' \t\r\n'
}

# Portable POSIX liveness check rejecting exited zombie ('Z') background children
# (since `kill -0` returns 0 on unwaited zombies on Linux and macOS!).
pid_alive() {
    p="$1"
    [ -n "$p" ] || return 1
    kill -0 "$p" 2>/dev/null || return 1
    if [ -r "/proc/${p}/stat" ]; then
        st=$(awk '{ sub(/.*\)[[:space:]]*/, ""); print $1; exit }' "/proc/${p}/stat" 2>/dev/null || true)
        [ "$st" != "Z" ] || return 1
    elif command -v ps >/dev/null 2>&1; then
        st=$(ps -o stat= -p "$p" 2>/dev/null | tr -d ' \t\r\n' || true)
        case "$st" in
            ""|Z*) return 1 ;;
        esac
    fi
    return 0
}

# FMVSS 111 Reverse check (returns 0 = Reverse engaged / fail-closed, 1 = NOT in Reverse).
# Exact polarity parity with mzd-bootstrap-hook.sh::is_reverse_clear & mzd-carrier:
#   - Stock `/sys/class/gpio/Reverse/value` & `/sys/devices/virtual/gpio/Reverse/value`: active_low=1
#   - Hardware `/sys/class/gpio/gpio43/value`: active_low=0 (honors sibling `active_low` if readable)
#   - Fails CLOSED (`return 0`) on corrupt values, and on live CMU (`fail_closed=1`) if missing!
is_reverse_engaged() {
    rev_override="${1:-}"
    rev_root="${2:-/}"
    rev_fail_closed="${3:-1}"
    rev_prefix="${rev_root%/}"
    if [ -n "$rev_override" ]; then
        gpio_cands="$rev_override"
    else
        gpio_cands="${rev_prefix}/sys/class/gpio/Reverse/value ${rev_prefix}/sys/devices/virtual/gpio/Reverse/value ${rev_prefix}/sys/class/gpio/gpio43/value"
    fi
    found_any=0
    for gval in $gpio_cands; do
        [ -r "$gval" ] || continue
        found_any=1
        raw_val=$(head -n 1 "$gval" 2>/dev/null | tr -d ' \t\r\n' || true)
        case "$raw_val" in
            0|1) ;;
            *) return 0 ;;
        esac
        gdir=$(dirname "$gval")
        al_file="${gdir}/active_low"
        active_low=""
        if [ -r "$al_file" ]; then
            al_raw=$(head -n 1 "$al_file" 2>/dev/null | tr -d ' \t\r\n' || true)
            case "$al_raw" in
                0|1) active_low="$al_raw" ;;
                *) return 0 ;;
            esac
        else
            gparent=$(basename "$gdir")
            case "$gparent" in
                gpio[0-9]*)
                    gnum=${gparent#gpio}
                    case "$gnum" in
                        ""|*[!0-9]*) active_low=1 ;;
                        *) active_low=0 ;;
                    esac
                    ;;
                *) active_low=1 ;;
            esac
        fi
        if [ "$active_low" = "1" ]; then
            [ "$raw_val" = "1" ] && return 1
            return 0
        else
            [ "$raw_val" = "0" ] && return 1
            return 0
        fi
    done
    if [ "$found_any" -eq 0 ] && [ "$rev_fail_closed" = "1" ]; then
        return 0
    fi
    return 1
}

# Battery voltage check (returns 0 = OK or unavailable, 1 = too low < 11.5 V).
check_battery_voltage() {
    v_override="${1:-}"
    v_root="${2:-/}"
    v_prefix="${v_root%/}"
    v_file=""
    if [ -n "$v_override" ]; then
        v_file="$v_override"
    else
        for cand in "${v_prefix}"/sys/class/power_supply/*/voltage_now; do
            if [ -r "$cand" ] && [ ! -L "$cand" ]; then
                v_file="$cand"
                break
            fi
        done
    fi
    [ -n "$v_file" ] || return 0
    [ -r "$v_file" ] || return 1
    uv=$(head -n 1 "$v_file" 2>/dev/null | tr -d ' \t\r\n' || true)
    case "$uv" in
        ""|*[!0-9]*) return 1 ;;
    esac
    # Minimum 11.50 V (11500000 uV) for safe internal flash writes.
    if [ "$uv" -lt 11500000 ]; then
        return 1
    fi
    return 0
}

# ---------------------------------------------------------------------------
# Per-connection 1-shot HTTP handler (invoked by BusyBox `tcpsvd` or offline test)
# ---------------------------------------------------------------------------
http_reply() {
    code="$1"
    status_txt="$2"
    ctype="$3"
    body="$4"
    printf 'HTTP/1.0 %s %s\r\nContent-Type: %s\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n%s' \
        "$code" "$status_txt" "$ctype" "$body" || true
}

run_http_handler() {
    h_work="$1"
    if [ ! -d "$h_work" ] || [ -L "$h_work" ]; then
        http_reply 500 "Internal Server Error" "application/json" '{"ok":false,"error":"bad_work"}'
        return 0
    fi
    if [ ! -f "$h_work/token" ] || [ -L "$h_work/token" ]; then
        http_reply 403 "Forbidden" "application/json" '{"ok":false,"error":"no_token"}'
        return 0
    fi
    exp_tok=$(head -n 1 "$h_work/token" 2>/dev/null | tr -d '\r\n' || true)
    case "$exp_tok" in
        *[!0-9a-f]*|"")
            http_reply 403 "Forbidden" "application/json" '{"ok":false,"error":"bad_token"}'
            return 0
            ;;
    esac
    if [ "${#exp_tok}" -ne 32 ]; then
        http_reply 403 "Forbidden" "application/json" '{"ok":false,"error":"bad_token"}'
        return 0
    fi

    # Read bounded HTTP request line + headers (<= 32 header lines).
    if ! IFS= read -r req_line; then
        return 0
    fi
    req_line=$(trim_cr "$req_line")
    hdr_n=0
    while [ "$hdr_n" -lt 32 ]; do
        IFS= read -r hline || break
        hline=$(trim_cr "$hline")
        [ -z "$hline" ] && break
        hdr_n=$((hdr_n + 1))
    done

    method=$(printf '%s\n' "$req_line" | awk '{print $1}')
    target=$(printf '%s\n' "$req_line" | awk '{print $2}')
    if [ "$method" != "GET" ] || [ -z "$target" ]; then
        http_reply 400 "Bad Request" "application/json" '{"ok":false,"error":"bad_method"}'
        return 0
    fi

    path="${target%%\?*}"
    query=""
    case "$target" in
        *\?*) query="${target#*\?}" ;;
    esac

    # Parse query parameters strictly (t, a, m) with noglob (`set -f`) to prevent expansion.
    q_tok=""
    q_act=""
    q_mov="0"
    old_ifs="$IFS"
    set -f
    IFS='&'
    for kv in $query; do
        case "$kv" in
            t=*) q_tok="${kv#t=}" ;;
            a=*) q_act="${kv#a=}" ;;
            m=*) q_mov="${kv#m=}" ;;
        esac
    done
    IFS="$old_ifs"
    set +f

    if [ "$q_tok" != "$exp_tok" ]; then
        http_reply 403 "Forbidden" "application/json" '{"ok":false,"error":"unauthorized"}'
        return 0
    fi

    case "$path" in
        /prompt.js)
            if [ ! -f "$h_work/prompt.cfg.json" ] || [ -L "$h_work/prompt.cfg.json" ] \
                || [ ! -f "$h_work/mzd-oem-prompt.js" ] || [ -L "$h_work/mzd-oem-prompt.js" ]; then
                http_reply 500 "Internal Server Error" "application/json" '{"ok":false,"error":"missing_js"}'
                return 0
            fi
            : > "$h_work/js_fetched" 2>/dev/null || true
            printf 'HTTP/1.0 200 OK\r\nContent-Type: application/javascript\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n' || true
            printf 'window.__mzdBootPromptCfg = ' || true
            tr -d '\r\n' < "$h_work/prompt.cfg.json" || true
            printf ';\n' || true
            cat "$h_work/mzd-oem-prompt.js" || true
            ;;
        /ping)
            alive="true"
            rebooting="false"
            if [ -f "$h_work/rebooting" ]; then
                rebooting="true"
            elif [ -f "$h_work/closed" ]; then
                alive="false"
            elif [ -f "$h_work/usb_dir" ] && [ ! -L "$h_work/usb_dir" ]; then
                u_dir=$(head -n 1 "$h_work/usb_dir" 2>/dev/null || true)
                if [ -z "$u_dir" ] || [ ! -d "$u_dir" ]; then
                    alive="false"
                elif [ ! -f "$h_work/choice" ]; then
                    if [ ! -f "$u_dir/cmu-boot.toml" ] && [ ! -f "$u_dir/MZD_RECOVERY/journal.toml" ]; then
                        alive="false"
                    fi
                fi
            fi
            prog_frag=""
            if [ -f "$h_work/progress.json" ] && [ ! -L "$h_work/progress.json" ]; then
                p_line=$(head -n 1 "$h_work/progress.json" 2>/dev/null | tr -d '\r\n' || true)
                case "$p_line" in
                    \{*\}) prog_frag=",\"progress\":${p_line}" ;;
                esac
            fi
            err_frag=""
            if [ -f "$h_work/error.json" ] && [ ! -L "$h_work/error.json" ]; then
                e_line=$(head -n 1 "$h_work/error.json" 2>/dev/null | tr -d '\r\n' || true)
                case "$e_line" in
                    \{*\})
                        err_frag=",\"status\":\"error\",\"error\":${e_line}"
                        : > "$h_work/error_ack" 2>/dev/null || true
                        ;;
                esac
            fi
            http_reply 200 "OK" "application/json" "{\"ok\":true,\"alive\":${alive},\"rebooting\":${rebooting}${prog_frag}${err_frag}}"
            ;;
        /choose)
            case "$q_mov" in
                0|1) ;;
                *)
                    http_reply 400 "Bad Request" "application/json" '{"ok":false,"error":"bad_motion"}'
                    return 0
                    ;;
            esac
            h_root="/"
            h_rev=""
            h_volt=""
            h_rev_fc="1"
            if [ -f "$h_work/ctx.env" ] && [ ! -L "$h_work/ctx.env" ]; then
                while IFS= read -r cl || [ -n "$cl" ]; do
                    case "$cl" in
                        ROOT=*) h_root="${cl#ROOT=}" ;;
                        REV=*) h_rev="${cl#REV=}" ;;
                        VOLT=*) h_volt="${cl#VOLT=}" ;;
                        REV_FAIL_CLOSED=*) h_rev_fc="${cl#REV_FAIL_CLOSED=}" ;;
                    esac
                done < "$h_work/ctx.env"
            fi
            case "$q_act" in
                cancel)
                    http_reply 200 "OK" "application/json" '{"ok":true,"choice":"cancel"}'
                    if (set -C; : > "$h_work/choice.lock") 2>/dev/null; then
                        printf '%s\n' "cancel" > "$h_work/choice.tmp" && mv "$h_work/choice.tmp" "$h_work/choice" 2>/dev/null || true
                    fi
                    ;;
                try)
                    if [ "$q_mov" != "0" ]; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Vehicle must be parked","message":"Stop the car and shift into Park before starting."}'
                        return 0
                    fi
                    if is_reverse_engaged "$h_rev" "$h_root" "$h_rev_fc"; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Cannot start","message":"Shift out of Reverse and try again."}'
                        return 0
                    fi
                    http_reply 200 "OK" "application/json" '{"ok":true,"choice":"try"}'
                    if (set -C; : > "$h_work/choice.lock") 2>/dev/null; then
                        printf '%s\n' "try" > "$h_work/choice.tmp" && mv "$h_work/choice.tmp" "$h_work/choice" 2>/dev/null || true
                    fi
                    ;;
                install|resume)
                    if [ "$q_mov" != "0" ]; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Vehicle must be parked","message":"Stop the car and shift into Park before continuing."}'
                        return 0
                    fi
                    if is_reverse_engaged "$h_rev" "$h_root" "$h_rev_fc"; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Cannot continue","message":"Shift out of Reverse and into Park before continuing."}'
                        return 0
                    fi
                    if ! check_battery_voltage "$h_volt" "$h_root"; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Battery voltage too low","message":"Start the engine and try again."}'
                        return 0
                    fi
                    http_reply 200 "OK" "application/json" "{\"ok\":true,\"choice\":\"${q_act}\"}"
                    if (set -C; : > "$h_work/choice.lock") 2>/dev/null; then
                        printf '%s\n' "$q_act" > "$h_work/choice.tmp" && mv "$h_work/choice.tmp" "$h_work/choice" 2>/dev/null || true
                    fi
                    ;;
                *)
                    http_reply 400 "Bad Request" "application/json" '{"ok":false,"error":"bad_action"}'
                    ;;
            esac
            ;;
        *)
            http_reply 404 "Not Found" "application/json" '{"ok":false,"error":"not_found"}'
            ;;
    esac
    return 0
}

if [ "${1:-}" = "--http-handler-only" ]; then
    [ $# -ge 2 ] || exit 2
    run_http_handler "$2"
    exit 0
fi

# ---------------------------------------------------------------------------
# Main controller mode
# ---------------------------------------------------------------------------
USB_DIR=""
ROOT_DIR="/"
USE_ROOT=0
NO_REMOUNT=0
NO_REBOOT=0
WORK_DIR=""
LOCK_DIR=""
BOOTSTRAP_CLI=""
BOOTSTRAP_HOOK=""
PROMPT_JS="${SELF_DIR}/mzd-oem-prompt.js"
STAMP_FILE=""
PORT="15567"
WAIT_TIMEOUT_S="120"

while [ $# -gt 0 ]; do
    case "$1" in
        --usb-dir)
            [ $# -ge 2 ] || { echo "ERROR: --usb-dir requires a path" >&2; exit 2; }
            USB_DIR="$2"
            shift 2
            ;;
        --root)
            [ $# -ge 2 ] || { echo "ERROR: --root requires a path" >&2; exit 2; }
            ROOT_DIR="$2"
            USE_ROOT=1
            NO_REMOUNT=1
            shift 2
            ;;
        --work-dir)
            [ $# -ge 2 ] || { echo "ERROR: --work-dir requires a path" >&2; exit 2; }
            WORK_DIR="$2"
            shift 2
            ;;
        --lock-dir)
            [ $# -ge 2 ] || { echo "ERROR: --lock-dir requires a path" >&2; exit 2; }
            LOCK_DIR="$2"
            shift 2
            ;;
        --bootstrap-cli)
            [ $# -ge 2 ] || { echo "ERROR: --bootstrap-cli requires a path" >&2; exit 2; }
            BOOTSTRAP_CLI="$2"
            shift 2
            ;;
        --bootstrap-hook)
            [ $# -ge 2 ] || { echo "ERROR: --bootstrap-hook requires a path" >&2; exit 2; }
            BOOTSTRAP_HOOK="$2"
            shift 2
            ;;
        --prompt-js)
            [ $# -ge 2 ] || { echo "ERROR: --prompt-js requires a path" >&2; exit 2; }
            PROMPT_JS="$2"
            shift 2
            ;;
        --stamp-file)
            [ $# -ge 2 ] || { echo "ERROR: --stamp-file requires a path" >&2; exit 2; }
            STAMP_FILE="$2"
            shift 2
            ;;
        --port)
            [ $# -ge 2 ] || { echo "ERROR: --port requires a port" >&2; exit 2; }
            PORT="$2"
            shift 2
            ;;
        --timeout-s)
            [ $# -ge 2 ] || { echo "ERROR: --timeout-s requires seconds" >&2; exit 2; }
            WAIT_TIMEOUT_S="$2"
            shift 2
            ;;
        --no-remount)
            NO_REMOUNT=1
            shift
            ;;
        --no-reboot)
            NO_REBOOT=1
            shift
            ;;
        *)
            shift
            ;;
    esac
done

case "$PORT" in
    ""|*[!0-9]*) PORT="15567" ;;
esac
case "$WAIT_TIMEOUT_S" in
    ""|*[!0-9]*) WAIT_TIMEOUT_S="120" ;;
esac

ROOT_PREFIX="${ROOT_DIR%/}"

# Lock down binary & hardware paths on live CMU (`USE_ROOT=0`), allowing offline mock
# overrides STRICTLY when `--root` is used (zero env-injection surface on live CMU).
if [ "$USE_ROOT" -eq 0 ]; then
    PATH="/sbin:/bin:/usr/sbin:/usr/bin"
    export PATH
    DBUS_SEND_BIN="/usr/bin/dbus-send"
    DBUS_SOCKET="/tmp/dbus_hmi_socket"
    TCPSVD_BIN="/bin/busybox"
    TCPSVD_IS_BB=1
    REV_OVERRIDE=""
    VOLT_OVERRIDE=""
    FFX00_DEV="/dev/ffx00"
    BOOT1_DEV="/dev/mmcblk0boot1"
    MBR_DEV="/dev/mmcblk0"
    P1_DEV="/dev/mmcblk0p1"
    P1_DIR="/tmp/mnt/resources"
    P3_DEV="/dev/mmcblk0p3"
    P3_DIR="/tmp/mzd-p3"
    MIN_SCRATCH_BYTES="3221225472"
    MOCK_CHOICE=""
    MOCK_MOVING="0"
    REBOOT_CMD=""
    OPERA_WAIT_S=60
    OPERA_FETCH_WAIT_S=4
    ERROR_HOLD_S=3
    REV_FAIL_CLOSED="1"
    LAST_RAM_LOG="/tmp/mzd-oem-prompt-last.log"
else
    DBUS_SEND_BIN="${MZD_OEM_DBUS_SEND:-}"
    DBUS_SOCKET="${MZD_OEM_DBUS_SOCKET:-${ROOT_PREFIX}/tmp/dbus_hmi_socket}"
    TCPSVD_BIN="${MZD_OEM_TCPSVD:-}"
    TCPSVD_IS_BB=0
    REV_OVERRIDE="${MZD_OEM_REVERSE_GPIO:-}"
    VOLT_OVERRIDE="${MZD_OEM_VOLTAGE_FILE:-}"
    FFX00_DEV="${MZD_OEM_FFX00_TARGET:-}"
    BOOT1_DEV="${MZD_OEM_BOOT1_TARGET:-}"
    MBR_DEV="${MZD_OEM_MBR_TARGET:-}"
    P1_DEV="${MZD_OEM_P1_TARGET:-/dev/mmcblk0p1}"
    P1_DIR="${MZD_OEM_P1_DIR:-}"
    P3_DEV="${MZD_OEM_P3_TARGET:-}"
    P3_DIR="${MZD_OEM_P3_DIR:-}"
    MIN_SCRATCH_BYTES="${MZD_OEM_MIN_SCRATCH_BYTES:-1048576}"
    MOCK_CHOICE="${MZD_OEM_MOCK_CHOICE:-}"
    MOCK_MOVING="${MZD_OEM_MOCK_MOVING:-0}"
    REBOOT_CMD="${MZD_USB_REBOOT_CMD:-}"
    OPERA_WAIT_S="${MZD_OEM_OPERA_WAIT_S:-0}"
    OPERA_FETCH_WAIT_S="${MZD_OEM_FETCH_WAIT_S:-0}"
    ERROR_HOLD_S="${MZD_OEM_ERROR_HOLD_S:-0}"
    REV_FAIL_CLOSED="${MZD_OEM_REV_FAIL_CLOSED:-0}"
    LAST_RAM_LOG="${MZD_OEM_LAST_LOG:-}"
fi
case "$OPERA_WAIT_S" in
    ""|*[!0-9]*) OPERA_WAIT_S=0 ;;
esac
case "$OPERA_FETCH_WAIT_S" in
    ""|*[!0-9]*) OPERA_FETCH_WAIT_S=0 ;;
esac
case "$ERROR_HOLD_S" in
    ""|*[!0-9]*) ERROR_HOLD_S=0 ;;
esac

LOG_FILE=""
RAM_LOG=""
TCPSVD_PID=""
USB_TRY_REMOUNTED=0
P3_MOUNTED_BY_PROMPT=0

mount_has_opt() {
    target="$1"
    opt="$2"
    [ -r /proc/mounts ] || return 1
    awk -v m="$target" -v o="$opt" '
        $2 == m {
            n = split($4, a, ",")
            for (i = 1; i <= n; i++) if (a[i] == o) { found = 1; exit }
        }
        END { exit(found ? 0 : 1) }
    ' /proc/mounts 2>/dev/null
}

# BusyBox 1.19.2 `/usr/bin/printf ... >/dev/null` on Stock 74.00.324A returns exit code 1!
# Always persist to `$RAM_LOG` (and `$LAST_RAM_LOG` on live CMU) FIRST and guard stdout
# with `|| true` so `set -e` never aborts.
log_msg() {
    if [ -n "$RAM_LOG" ] && [ ! -L "$RAM_LOG" ] && [ ! -d "$RAM_LOG" ]; then
        printf '%s\n' "$1" >> "$RAM_LOG" 2>/dev/null || true
    fi
    if [ -n "$LAST_RAM_LOG" ] && [ ! -L "$LAST_RAM_LOG" ] && [ ! -d "$LAST_RAM_LOG" ]; then
        printf '%s\n' "$1" >> "$LAST_RAM_LOG" 2>/dev/null || true
    fi
    printf '%s\n' "$1" || true
}

flush_usb_log() {
    [ -n "$RAM_LOG" ] && [ -s "$RAM_LOG" ] && [ ! -L "$RAM_LOG" ] || return 0
    if [ -n "$USB_DIR" ] && [ -d "$USB_DIR" ] && [ ! -L "$USB_DIR" ] \
        && [ -n "$LOG_FILE" ] && [ ! -L "$LOG_FILE" ] && [ ! -d "$LOG_FILE" ]; then
        usb_remounted=0
        usb_is_ro=0
        if [ "$USE_ROOT" -eq 0 ] && [ "$NO_REMOUNT" -eq 0 ] && [ -r /proc/mounts ]; then
            case "$USB_DIR" in
                /tmp/mnt/sd[a-d]1)
                    if mount_has_opt "$USB_DIR" "ro"; then
                        usb_is_ro=1
                    fi
                    ;;
            esac
        fi
        if [ "$usb_is_ro" -eq 1 ]; then
            if mount -o remount,rw "$USB_DIR" 2>/dev/null; then
                usb_remounted=1
            fi
        fi
        if [ ! -L "$LOG_FILE" ] && [ ! -d "$LOG_FILE" ]; then
            { cat "$RAM_LOG" >> "$LOG_FILE"; } 2>/dev/null || true
        fi
        if [ "$USE_ROOT" -eq 0 ]; then
            sync 2>/dev/null || true
        fi
        if [ "$usb_remounted" -eq 1 ]; then
            mount -o remount,ro "$USB_DIR" 2>/dev/null || true
        fi
    fi
    : > "$RAM_LOG" 2>/dev/null || true
}

cleanup_prompt() {
    trap '' EXIT TERM INT HUP
    if [ -n "$WORK_DIR" ] && [ -d "$WORK_DIR" ] && [ ! -L "$WORK_DIR" ]; then
        : > "$WORK_DIR/closed" 2>/dev/null || true
    fi
    if [ -n "$TCPSVD_PID" ]; then
        kill "$TCPSVD_PID" 2>/dev/null || true
        wait "$TCPSVD_PID" 2>/dev/null || true
        TCPSVD_PID=""
    fi
    if [ "$P3_MOUNTED_BY_PROMPT" -eq 1 ] && [ -n "$P3_DIR" ]; then
        sync 2>/dev/null || true
        umount "$P3_DIR" 2>/dev/null || true
        P3_MOUNTED_BY_PROMPT=0
    fi
    if [ "$USB_TRY_REMOUNTED" -eq 1 ] && [ -n "$USB_DIR" ]; then
        sync 2>/dev/null || true
        mount -o remount,ro "$USB_DIR" 2>/dev/null || true
        USB_TRY_REMOUNTED=0
    fi
    if [ "$USE_ROOT" -eq 0 ] && mount_has_opt "/tmp/mnt/data_persist" "ro"; then
        mount -o remount,rw /tmp/mnt/data_persist 2>/dev/null || true
    fi
    flush_usb_log
    if [ -n "$WORK_DIR" ] && [ ! -L "$WORK_DIR" ]; then
        rm -rf "$WORK_DIR" 2>/dev/null || true
    fi
    if [ -n "$LOCK_DIR" ] && [ ! -L "$LOCK_DIR" ]; then
        rm -f "$LOCK_DIR/run.log" 2>/dev/null || true
        rmdir "$LOCK_DIR" 2>/dev/null || true
    fi
}
trap cleanup_prompt EXIT TERM INT HUP

if [ -z "$USB_DIR" ] || [ ! -d "$USB_DIR" ] || [ -L "$USB_DIR" ]; then
    echo "OEM_PROMPT_ABORT: missing or symlinked --usb-dir" >&2
    exit 1
fi

if [ "$USE_ROOT" -eq 0 ]; then
    if [ "$(id -u)" != "0" ]; then
        echo "OEM_PROMPT_ABORT: requires UID 0 on live CMU" >&2
        exit 1
    fi
    case "$USB_DIR" in
        /tmp/mnt/sd[a-d]1) ;;
        *)
            echo "OEM_PROMPT_ABORT: refusing USB path outside /tmp/mnt/sd[a-d]1 ($USB_DIR)" >&2
            exit 1
            ;;
    esac
fi

if [ -z "$WORK_DIR" ]; then
    WORK_DIR="${TMPDIR:-/tmp}/mzd-oem-prompt.$$"
    rm -rf "$WORK_DIR" 2>/dev/null || true
    mkdir -p "$WORK_DIR"
    chmod 700 "$WORK_DIR"
else
    if [ ! -d "$WORK_DIR" ] || [ -L "$WORK_DIR" ]; then
        echo "OEM_PROMPT_ABORT: invalid --work-dir" >&2
        WORK_DIR=""
        exit 1
    fi
fi

LOG_FILE="${USB_DIR}/mzd-bootstrap-install.log"
RAM_LOG="${WORK_DIR}/oem-prompt.log"
( umask 077 && : > "$RAM_LOG" ) 2>/dev/null || true
if [ -n "$LAST_RAM_LOG" ] && [ ! -L "$LAST_RAM_LOG" ] && [ ! -d "$LAST_RAM_LOG" ]; then
    ( umask 077 && : > "$LAST_RAM_LOG" ) 2>/dev/null || true
fi

# ---------------------------------------------------------------------------
# 1. Auto-detect interrupted Path A `MZD_RECOVERY/journal.toml` OR verify OS bundle
# ---------------------------------------------------------------------------
parse_toml_string_from_file() {
    src_file="$1"
    key="$2"
    awk -v k="$key" '
        /^[[:space:]]*\[/ { exit }
        /^[[:space:]]*#/ { next }
        {
            line = $0
            sub(/^[[:space:]]+/, "", line)
            if (index(line, k) != 1) next
            rest = substr(line, length(k) + 1)
            sub(/^[[:space:]]*/, "", rest)
            if (substr(rest, 1, 1) != "=") next
            rest = substr(rest, 2)
            sub(/^[[:space:]]*/, "", rest)
            if (substr(rest, 1, 1) != "\"") next
            rest = substr(rest, 2)
            q = index(rest, "\"")
            if (q <= 0) next
            val = substr(rest, 1, q - 1)
            print val
            exit
        }
    ' "$src_file" 2>/dev/null || true
}

parse_toml_section_string_from_file() {
    src_file="$1"
    sec="$2"
    key="$3"
    awk -v target_sec="$sec" -v k="$key" '
        BEGIN { in_sec = 0 }
        /^[[:space:]]*#/ { next }
        /^[[:space:]]*\[/ {
            s = $0
            sub(/^[[:space:]]*\[[[:space:]]*/, "", s)
            sub(/[[:space:]]*\][[:space:]]*(#.*)?$/, "", s)
            in_sec = (s == target_sec) ? 1 : 0
            next
        }
        in_sec {
            line = $0
            sub(/^[[:space:]]+/, "", line)
            if (index(line, k) != 1) next
            rest = substr(line, length(k) + 1)
            sub(/^[[:space:]]*/, "", rest)
            if (substr(rest, 1, 1) != "=") next
            rest = substr(rest, 2)
            sub(/^[[:space:]]*/, "", rest)
            if (substr(rest, 1, 1) != "\"") next
            rest = substr(rest, 2)
            q = index(rest, "\"")
            if (q <= 0) next
            val = substr(rest, 1, q - 1)
            print val
            exit
        }
    ' "$src_file" 2>/dev/null || true
}

sanitize_label_part() {
    raw="$1"
    max_len="$2"
    printf '%s' "$raw" | awk -v maxn="$max_len" '
        {
            gsub(/^[[:space:]]+|[[:space:]]+$/, "")
            out = ""
            n = length($0)
            for (i = 1; i <= n; i++) {
                c = substr($0, i, 1)
                if (c ~ /[ -~]/ && c != "\"" && c != sprintf("%c", 39) && c != "\\" && c != "`" && c != "$" && c != ";" && c != "|" && c != "&") {
                    out = out c
                    if (length(out) >= maxn) break
                }
            }
            print out
            exit
        }
    '
}

# Locate optional static ARMv7 musl `option-a2-ffx00` for Path A / Split-TOOB operations.
OPTION_A2_SRC=""
if [ -f "${USB_DIR}/option-a2-ffx00" ] && [ ! -L "${USB_DIR}/option-a2-ffx00" ]; then
    OPTION_A2_SRC="${USB_DIR}/option-a2-ffx00"
elif [ -f "${USB_DIR}/boot/option-a2-ffx00" ] && [ ! -L "${USB_DIR}/boot/option-a2-ffx00" ]; then
    OPTION_A2_SRC="${USB_DIR}/boot/option-a2-ffx00"
fi

# Locate optional Path A `mmcblk0p3` rootfs payload on USB: prefer FAT32-safe `rootfs.tar`
# (or `boot/rootfs.tar`) preserving POSIX modes/symlinks, falling back to `rootfs/` / `boot/rootfs/`.
PATH_A_ROOTFS=""
PATH_A_ROOTFS_IS_TAR=0
PATH_A_ROOTFS_SHA256=""
if [ -f "${USB_DIR}/rootfs.tar" ] && [ ! -L "${USB_DIR}/rootfs.tar" ]; then
    PATH_A_ROOTFS="${USB_DIR}/rootfs.tar"
    PATH_A_ROOTFS_IS_TAR=1
elif [ -f "${USB_DIR}/boot/rootfs.tar" ] && [ ! -L "${USB_DIR}/boot/rootfs.tar" ]; then
    PATH_A_ROOTFS="${USB_DIR}/boot/rootfs.tar"
    PATH_A_ROOTFS_IS_TAR=1
elif [ -d "${USB_DIR}/rootfs" ] && [ ! -L "${USB_DIR}/rootfs" ]; then
    PATH_A_ROOTFS="${USB_DIR}/rootfs"
elif [ -d "${USB_DIR}/boot/rootfs" ] && [ ! -L "${USB_DIR}/boot/rootfs" ]; then
    PATH_A_ROOTFS="${USB_DIR}/boot/rootfs"
fi
if [ "$PATH_A_ROOTFS_IS_TAR" -eq 1 ] && [ -f "${USB_DIR}/SHA256SUMS" ] && [ ! -L "${USB_DIR}/SHA256SUMS" ]; then
    rf_rel_chk="${PATH_A_ROOTFS#${USB_DIR}/}"
    cand_rf_sha=$(awk -v target="$rf_rel_chk" '
        length($1) == 64 && $1 ~ /^[0-9a-fA-F]+$/ && NF >= 2 {
            f = $2
            sub(/\r$/, "", f)
            sub(/^\*/, "", f)
            sub(/^\.\//, "", f)
            if (f == target) { print tolower($1); exit }
        }
    ' "${USB_DIR}/SHA256SUMS" 2>/dev/null || true)
    if [ "${#cand_rf_sha}" -eq 64 ]; then
        PATH_A_ROOTFS_SHA256="$cand_rf_sha"
    fi
fi

RESUME_MODE=0
RESUME_OP=""
RESUME_STAGE=""
JOURNAL_FILE="${USB_DIR}/MZD_RECOVERY/journal.toml"
if [ -f "$JOURNAL_FILE" ] && [ ! -L "$JOURNAL_FILE" ]; then
    J_SZ=$(file_size_bytes "$JOURNAL_FILE")
    case "$J_SZ" in
        ""|*[!0-9]*) J_SZ=0 ;;
    esac
    if [ "$J_SZ" -gt 0 ] && [ "$J_SZ" -le 16384 ]; then
        J_OP=$(parse_toml_string_from_file "$JOURNAL_FILE" "operation")
        J_STAGE=$(parse_toml_string_from_file "$JOURNAL_FILE" "stage")
        J_OS=$(parse_toml_string_from_file "$JOURNAL_FILE" "os_name")
        case "$J_OP:$J_STAGE" in
            install:install_backup_p1_started|install:install_backup_p1_verified|install:install_mbr_patched|install:install_p1_restored_verified|install:install_p3_populated|install:install_mzd_boot_flashed|uninstall:uninstall_backup_p1_started|uninstall:uninstall_backup_p1_verified|uninstall:uninstall_sector0_restored|uninstall:uninstall_ffx_tail_cleared|uninstall:uninstall_mbr_restored|uninstall:uninstall_p1_restored_verified|uninstall:uninstall_boot1_scrubbed)
                RESUME_MODE=1
                RESUME_OP="$J_OP"
                RESUME_STAGE="$J_STAGE"
                CLEAN_NAME=$(sanitize_label_part "$J_OS" 48)
                [ -n "$CLEAN_NAME" ] || CLEAN_NAME="<unnamed>"
                CLEAN_VER=""
                OS_LABEL="$CLEAN_NAME"
                log_msg "OEM_RECOVERY_DETECTED: op=${RESUME_OP} stage=${RESUME_STAGE} os=${OS_LABEL}"
                ;;
        esac
    fi
fi

MANIFEST_FILE="${USB_DIR}/cmu-boot.toml"
KERNEL_REL=""
DTB_REL=""
INITRAMFS_REL=""
MZD_BOOT_INITRAMFS_REL=""
INSTALL_INITRAMFS_REL=""
INSTALL_INITRAMFS_SHA256=""
KEXEC_MODULE_REL=""
KEXEC_MODULE_SHA256=""
STAGE1_BIN_REL=""
STAGE2_OVERLAY_REL=""
STAGE2_OVERLAY_SHA256=""
TWO_STAGE_DIRECT_READY=0
CMDLINE_VAL=""
CLEAN_NAME="${CLEAN_NAME:-}"
CLEAN_VER="${CLEAN_VER:-}"

validate_rel_usb_file() {
    vruf_rel="$1"
    case "$vruf_rel" in
        ""|/*|*/|*..*|*\\*) return 1 ;;
    esac
    [ -f "${USB_DIR}/${vruf_rel}" ] && [ ! -L "${USB_DIR}/${vruf_rel}" ]
}

detect_two_stage_direct_payloads() {
    TWO_STAGE_DIRECT_READY=0
    KEXEC_MODULE_REL=$(parse_toml_string_from_file "$MANIFEST_FILE" "kexec_module")
    KEXEC_MODULE_SHA256=""
    cand_km_sha=$(parse_toml_section_string_from_file "$MANIFEST_FILE" "sha256" "kexec_module" | tr 'A-F' 'a-f')
    case "$cand_km_sha" in
        *[!0-9a-f]*|"") ;;
        *) [ "${#cand_km_sha}" -eq 64 ] && KEXEC_MODULE_SHA256="$cand_km_sha" ;;
    esac
    STAGE1_BIN_REL=$(parse_toml_string_from_file "$MANIFEST_FILE" "stage1_bin")
    STAGE2_OVERLAY_REL=$(parse_toml_string_from_file "$MANIFEST_FILE" "stage2_overlay")
    STAGE2_OVERLAY_SHA256=""
    cand_s2_sha=$(parse_toml_section_string_from_file "$MANIFEST_FILE" "sha256" "stage2_overlay" | tr 'A-F' 'a-f')
    case "$cand_s2_sha" in
        *[!0-9a-f]*|"") ;;
        *) [ "${#cand_s2_sha}" -eq 64 ] && STAGE2_OVERLAY_SHA256="$cand_s2_sha" ;;
    esac
    if [ -x "$WORK_DIR/mzd-carrier" ] && [ ! -L "$WORK_DIR/mzd-carrier" ] \
        && validate_rel_usb_file "$KEXEC_MODULE_REL" \
        && [ "${#KEXEC_MODULE_SHA256}" -eq 64 ] \
        && validate_rel_usb_file "$STAGE1_BIN_REL" \
        && validate_rel_usb_file "$STAGE2_OVERLAY_REL" \
        && [ "${#STAGE2_OVERLAY_SHA256}" -eq 64 ]; then
        TWO_STAGE_DIRECT_READY=1
    fi
}

if [ "$RESUME_MODE" -eq 0 ] || [ "$RESUME_OP" = "install" ]; then
    if [ ! -f "$MANIFEST_FILE" ] || [ -L "$MANIFEST_FILE" ]; then
        log_msg "OEM_PROMPT_ABORT: missing_manifest"
        exit 1
    fi
    MAN_SZ=$(file_size_bytes "$MANIFEST_FILE")
    case "$MAN_SZ" in
        ""|*[!0-9]*) log_msg "OEM_PROMPT_ABORT: unreadable_manifest"; exit 1 ;;
    esac
    if [ "$MAN_SZ" -le 0 ] || [ "$MAN_SZ" -gt 65536 ]; then
        log_msg "OEM_PROMPT_ABORT: invalid_manifest_size=$MAN_SZ"
        exit 1
    fi

    CARRIER_SRC=""
    if [ -f "${USB_DIR}/mzd-carrier" ] && [ ! -L "${USB_DIR}/mzd-carrier" ]; then
        CARRIER_SRC="${USB_DIR}/mzd-carrier"
    elif [ -f "${USB_DIR}/greenlight-boot" ] && [ ! -L "${USB_DIR}/greenlight-boot" ]; then
        CARRIER_SRC="${USB_DIR}/greenlight-boot"
    else
        log_msg "OEM_PROMPT_ABORT: missing_carrier"
        exit 1
    fi
    CAR_SZ=$(file_size_bytes "$CARRIER_SRC")
    case "$CAR_SZ" in
        ""|*[!0-9]*) log_msg "OEM_PROMPT_ABORT: unreadable_carrier"; exit 1 ;;
    esac
    if [ "$CAR_SZ" -le 0 ] || [ "$CAR_SZ" -gt 8388608 ]; then
        log_msg "OEM_PROMPT_ABORT: invalid_carrier_size=$CAR_SZ"
        exit 1
    fi

    cp -f "$CARRIER_SRC" "$WORK_DIR/mzd-carrier"
    chmod 700 "$WORK_DIR/mzd-carrier"

    if ! VERIFY_OUT=$("$WORK_DIR/mzd-carrier" verify --boot-dir "$USB_DIR" 2>&1); then
        log_msg "OEM_PROMPT_ABORT: bundle_verify_failed"
        log_msg "$VERIFY_OUT"
        exit 1
    fi
    log_msg "OEM_BUNDLE_VERIFY: PASS"

    RAW_NAME=$(parse_toml_string_from_file "$MANIFEST_FILE" "name")
    RAW_VER=$(parse_toml_string_from_file "$MANIFEST_FILE" "version")
    CLEAN_NAME=$(sanitize_label_part "$RAW_NAME" 32)
    CLEAN_VER=$(sanitize_label_part "$RAW_VER" 24)
    [ -n "$CLEAN_NAME" ] || CLEAN_NAME="<unnamed>"
    if [ -n "$CLEAN_VER" ]; then
        case "$CLEAN_NAME" in
            *"$CLEAN_VER"*) OS_LABEL="$CLEAN_NAME" ;;
            *) OS_LABEL="${CLEAN_NAME} ${CLEAN_VER}" ;;
        esac
    else
        OS_LABEL="$CLEAN_NAME"
    fi

    KERNEL_REL=$(parse_toml_string_from_file "$MANIFEST_FILE" "kernel")
    DTB_REL=$(parse_toml_string_from_file "$MANIFEST_FILE" "dtb")
    INITRAMFS_REL=$(parse_toml_string_from_file "$MANIFEST_FILE" "initramfs")
    MZD_BOOT_INITRAMFS_REL=$(parse_toml_string_from_file "$MANIFEST_FILE" "mzd_boot_initramfs")
    if [ -n "$MZD_BOOT_INITRAMFS_REL" ]; then
        INSTALL_INITRAMFS_REL="$MZD_BOOT_INITRAMFS_REL"
        cand_ir_sha=$(parse_toml_section_string_from_file "$MANIFEST_FILE" "sha256" "mzd_boot_initramfs" | tr 'A-F' 'a-f')
    else
        INSTALL_INITRAMFS_REL="$INITRAMFS_REL"
        cand_ir_sha=$(parse_toml_section_string_from_file "$MANIFEST_FILE" "sha256" "initramfs" | tr 'A-F' 'a-f')
    fi
    case "$cand_ir_sha" in
        *[!0-9a-f]*|"") ;;
        *) [ "${#cand_ir_sha}" -eq 64 ] && INSTALL_INITRAMFS_SHA256="$cand_ir_sha" ;;
    esac
    CMDLINE_VAL=$(parse_toml_string_from_file "$MANIFEST_FILE" "cmdline")
    detect_two_stage_direct_payloads
    log_msg "OEM_BUNDLE_LABEL: ${OS_LABEL}"
elif [ "$RESUME_MODE" -eq 1 ] && [ "$RESUME_OP" = "uninstall" ]; then
    # P1-3: When resuming an interrupted Option 2A uninstall from an OS USB stick that carries
    # `cmu-boot.toml` + `mzd-carrier`, verify and stage `$WORK_DIR/mzd-carrier` so live Stock
    # 74.00.324A routes uninstall resume through Stock 3.0.35 PID-1 Flash-Helper (avoiding live
    # `gracenote_server` EBUSY / `sm.conf:234 reset_board="yes"`). Scratch-only sticks skip cleanly.
    if [ -f "$MANIFEST_FILE" ] && [ ! -L "$MANIFEST_FILE" ]; then
        CARRIER_SRC=""
        if [ -f "${USB_DIR}/mzd-carrier" ] && [ ! -L "${USB_DIR}/mzd-carrier" ]; then
            CARRIER_SRC="${USB_DIR}/mzd-carrier"
        elif [ -f "${USB_DIR}/greenlight-boot" ] && [ ! -L "${USB_DIR}/greenlight-boot" ]; then
            CARRIER_SRC="${USB_DIR}/greenlight-boot"
        fi
        if [ -n "$CARRIER_SRC" ]; then
            CAR_SZ=$(file_size_bytes "$CARRIER_SRC")
            case "$CAR_SZ" in
                ""|*[!0-9]*) ;;
                *)
                    if [ "$CAR_SZ" -gt 0 ] && [ "$CAR_SZ" -le 8388608 ]; then
                        cp -f "$CARRIER_SRC" "$WORK_DIR/mzd-carrier"
                        chmod 700 "$WORK_DIR/mzd-carrier"
                        if VERIFY_OUT=$("$WORK_DIR/mzd-carrier" verify --boot-dir "$USB_DIR" 2>&1); then
                            log_msg "OEM_RESUME_CARRIER_VERIFY: PASS"
                            detect_two_stage_direct_payloads
                        else
                            log_msg "OEM_RESUME_CARRIER_VERIFY: SKIP ($VERIFY_OUT)"
                            rm -f "$WORK_DIR/mzd-carrier" 2>/dev/null || true
                        fi
                    fi
                    ;;
            esac
        fi
    fi
fi

# Detect whether Path A `mmcblk0p3` is already installed on this car for thrash-free A/B swap.
PATH_A_P3_PRESENT=0
if [ "$USE_ROOT" -eq 0 ]; then
    if [ -b "$P3_DEV" ] && [ ! -L "$P3_DEV" ]; then
        PATH_A_P3_PRESENT=1
    fi
elif [ -n "$P3_DIR" ] && [ -f "${P3_DIR}/mzd-boot/boot-state.toml" ] && [ ! -L "${P3_DIR}/mzd-boot/boot-state.toml" ]; then
    PATH_A_P3_PRESENT=1
fi

INSTALL_MODE="none"
ALLOW_INSTALL_JS="false"
if [ "$RESUME_MODE" -eq 1 ]; then
    if { [ -z "$OPTION_A2_SRC" ] && [ "$TWO_STAGE_DIRECT_READY" -ne 1 ]; } \
        || [ -z "$FFX00_DEV" ] || [ ! -e "$FFX00_DEV" ] \
        || [ -z "$MBR_DEV" ] || [ ! -e "$MBR_DEV" ] || [ -z "$P1_DIR" ] || [ -z "$P3_DIR" ]; then
        log_msg "OEM_RESUME_ABORT: missing_option_a2_or_devices"
        exit 1
    fi
    INSTALL_MODE="resume"
    ALLOW_INSTALL_JS="true"
elif [ -x "$WORK_DIR/mzd-carrier" ] \
    && { [ "$TWO_STAGE_DIRECT_READY" -eq 1 ] || [ -n "$PATH_A_ROOTFS" ] || [ -n "$OPTION_A2_SRC" ]; }; then
    # Reboot straight into standalone `mzd-boot` (`stage2-direct` when Two-Stage payloads exist,
    # or legacy `mzd_boot.confirm_install=1`) for 100% of Install confirms & flashing — ZERO car
    # flash writes on Stock Mazda Connect!
    INSTALL_MODE="mzd-boot-confirm"
    ALLOW_INSTALL_JS="true"
elif [ -n "$BOOTSTRAP_CLI" ] && [ -f "$BOOTSTRAP_CLI" ] && [ ! -L "$BOOTSTRAP_CLI" ]; then
    INSTALL_MODE="live-usb"
    ALLOW_INSTALL_JS="true"
fi

# ---------------------------------------------------------------------------
# 2. Prepare CSRF token, prompt config JSON, and localhost tcpsvd listener
# ---------------------------------------------------------------------------
gen_token32() {
    if [ -r /proc/sys/kernel/random/uuid ]; then
        awk '{ gsub(/-/, ""); gsub(/\r/, ""); print tolower(substr($0, 1, 32)); exit }' /proc/sys/kernel/random/uuid 2>/dev/null
        return 0
    fi
    if command -v openssl >/dev/null 2>&1; then
        openssl rand -hex 16 2>/dev/null | tr -d '\r\n'
        return 0
    fi
    if [ -r /dev/urandom ]; then
        od -An -tx1 -N 16 /dev/urandom 2>/dev/null | tr -d ' \t\r\n' | awk '{print tolower(substr($0, 1, 32))}'
        return 0
    fi
    return 1
}

TOKEN=$(gen_token32) || { log_msg "OEM_PROMPT_ABORT: token_gen_failed"; exit 1; }
if [ "${#TOKEN}" -ne 32 ]; then
    log_msg "OEM_PROMPT_ABORT: invalid_token_len"
    exit 1
fi
printf '%s\n' "$TOKEN" > "$WORK_DIR/token"
printf '%s\n' "$USB_DIR" > "$WORK_DIR/usb_dir"
cat > "$WORK_DIR/ctx.env" << EOF
ROOT=${ROOT_DIR}
REV=${REV_OVERRIDE}
VOLT=${VOLT_OVERRIDE}
REV_FAIL_CLOSED=${REV_FAIL_CLOSED}
EOF

if [ ! -f "$PROMPT_JS" ] || [ -L "$PROMPT_JS" ]; then
    log_msg "OEM_PROMPT_ABORT: missing_prompt_js"
    exit 1
fi
if [ "$PROMPT_JS" != "$WORK_DIR/mzd-oem-prompt.js" ]; then
    cp -f "$PROMPT_JS" "$WORK_DIR/mzd-oem-prompt.js"
fi

OS_LABEL_JSON=$(json_escape "$OS_LABEL")
if [ "$RESUME_MODE" -eq 1 ]; then
    RESUME_STAGE_JSON=$(json_escape "$RESUME_STAGE")
    printf '{"token":"%s","port":%s,"osName":"%s","allowInstall":true,"mode":"resume","resumeOp":"%s","resumeStage":"%s","installMode":"resume"}\n' \
        "$TOKEN" "$PORT" "$OS_LABEL_JSON" "$RESUME_OP" "$RESUME_STAGE_JSON" > "$WORK_DIR/prompt.cfg.json"
else
    printf '{"token":"%s","port":%s,"osName":"%s","allowInstall":%s,"mode":"usb","installMode":"%s"}\n' \
        "$TOKEN" "$PORT" "$OS_LABEL_JSON" "$ALLOW_INSTALL_JS" "$INSTALL_MODE" > "$WORK_DIR/prompt.cfg.json"
fi

# ---------------------------------------------------------------------------
# 3. Deliver Opera Dialog3Ctrl prompt & wait for choice (`cancel`|`try`|`install`)
# ---------------------------------------------------------------------------
is_usb_present() {
    [ -d "$USB_DIR" ] || return 1
    if [ "$RESUME_MODE" -eq 0 ]; then
        [ -f "$MANIFEST_FILE" ] || return 1
    else
        [ -f "$JOURNAL_FILE" ] || return 1
    fi
    return 0
}

CHOICE=""
if [ "$USE_ROOT" -eq 1 ] && [ -n "$MOCK_CHOICE" ]; then
    # Offline deterministic harness: exercise the EXACT real HTTP handler with a valid token!
    req_resp=$(printf 'GET /choose?t=%s&a=%s&m=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' \
        "$TOKEN" "$MOCK_CHOICE" "$MOCK_MOVING" | sh "$SELF_SCRIPT" --http-handler-only "$WORK_DIR")
    log_msg "OEM_HTTP_RESPONSE: $(printf '%s' "$req_resp" | tail -n 1)"
    if [ -f "$WORK_DIR/choice" ] && [ ! -L "$WORK_DIR/choice" ]; then
        CHOICE=$(head -n 1 "$WORK_DIR/choice" 2>/dev/null | tr -d '\r\n' || true)
    else
        CHOICE="rejected"
    fi
else
    # Wait bounded time for Opera DBus socket (real CMU may still be finishing GUI startup).
    waited=0
    while [ ! -e "$DBUS_SOCKET" ] && [ "$waited" -lt "$OPERA_WAIT_S" ]; do
        if ! is_usb_present; then
            log_msg "OEM_PROMPT_CLOSED: usb_unplugged_before_dbus"
            exit 0
        fi
        sleep 1
        waited=$((waited + 1))
    done
    if [ ! -e "$DBUS_SOCKET" ]; then
        log_msg "OEM_PROMPT_ABORT: opera_dbus_socket_unavailable"
        exit 0
    fi
    if [ -z "$DBUS_SEND_BIN" ] || [ ! -x "$DBUS_SEND_BIN" ] || [ -L "$DBUS_SEND_BIN" ]; then
        log_msg "OEM_PROMPT_ABORT: dbus_send_unavailable"
        exit 0
    fi

    # Start bounded localhost-only BusyBox tcpsvd callback server (never binds 0.0.0.0).
    if [ "$TCPSVD_IS_BB" -eq 1 ] && [ -x "$TCPSVD_BIN" ]; then
        "$TCPSVD_BIN" tcpsvd -E -c 4 127.0.0.1 "$PORT" \
            /bin/sh "$SELF_SCRIPT" --http-handler-only "$WORK_DIR" </dev/null >/dev/null 2>&1 &
        TCPSVD_PID=$!
    elif [ -n "$TCPSVD_BIN" ] && [ -x "$TCPSVD_BIN" ]; then
        "$TCPSVD_BIN" -E -c 4 127.0.0.1 "$PORT" \
            /bin/sh "$SELF_SCRIPT" --http-handler-only "$WORK_DIR" </dev/null >/dev/null 2>&1 &
        TCPSVD_PID=$!
    else
        log_msg "OEM_PROMPT_ABORT: tcpsvd_unavailable"
        exit 0
    fi

    # Wait briefly for tcpsvd startup/bind and fail closed before dbus-send if it died/zombied.
    port_hex=$(printf '%04X' "$PORT")
    bind_tries=0
    while [ "$bind_tries" -lt 20 ]; do
        if ! pid_alive "$TCPSVD_PID"; then
            wait "$TCPSVD_PID" 2>/dev/null || true
            log_msg "OEM_PROMPT_ABORT: tcpsvd_failed_to_bind"
            TCPSVD_PID=""
            exit 0
        fi
        if [ "$USE_ROOT" -eq 0 ] && [ -r /proc/net/tcp ]; then
            if awk -v want="0100007F:${port_hex}" '$2 == want && $4 == "0A" { found = 1; exit } END { exit(found ? 0 : 1) }' /proc/net/tcp 2>/dev/null; then
                break
            fi
        elif [ "$bind_tries" -ge 1 ]; then
            break
        fi
        if command -v usleep >/dev/null 2>&1; then
            usleep 100000 2>/dev/null || sleep 1
        else
            sleep 0.1 2>/dev/null || sleep 1
        fi
        bind_tries=$((bind_tries + 1))
    done
    if ! pid_alive "$TCPSVD_PID"; then
        wait "$TCPSVD_PID" 2>/dev/null || true
        log_msg "OEM_PROMPT_ABORT: tcpsvd_failed_to_bind"
        TCPSVD_PID=""
        exit 0
    fi

    # Cold-boot race guard: at t~12-15 s, /tmp/dbus_hmi_socket may already exist BEFORE Opera
    # finishes registering com.jci.OPERA_IHU_PRIMARY on DBus (t~20-35 s) or loading index.html.
    # Retry Navigate up to OPERA_WAIT_S seconds (and verify /prompt.js fetch on live CMU),
    # aborting immediately if USB is unplugged or tcpsvd dies.
    JS_NAV="javascript:void(setTimeout(function(){var old=document.getElementById('mzd-boot-oem-prompt');if(old&&old.parentNode)old.parentNode.removeChild(old);var s=document.createElement('script');s.id='mzd-boot-oem-prompt';s.src='http://127.0.0.1:${PORT}/prompt.js?t=${TOKEN}';(document.head||document.body).appendChild(s);},0))"
    nav_ok=0
    nav_dbus_ok=0
    nav_elapsed=0
    nav_attempt=0
    while :; do
        if ! is_usb_present; then
            log_msg "OEM_PROMPT_CLOSED: usb_unplugged_before_navigate"
            exit 0
        fi
        if ! pid_alive "$TCPSVD_PID"; then
            wait "$TCPSVD_PID" 2>/dev/null || true
            log_msg "OEM_PROMPT_ABORT: tcpsvd_exited_before_navigate"
            TCPSVD_PID=""
            exit 0
        fi
        nav_attempt=$((nav_attempt + 1))
        if "$DBUS_SEND_BIN" --address="unix:path=${DBUS_SOCKET}" --type=method_call \
            --print-reply --reply-timeout=3000 --dest=com.jci.OPERA_IHU_PRIMARY \
            /com/jci/OPERA_IHU_PRIMARY com.jci.opera_IHU_PRIMARY.Navigate \
            "string:${JS_NAV}" >/dev/null 2>&1; then
            nav_dbus_ok=1
            if [ "$OPERA_FETCH_WAIT_S" -le 0 ]; then
                nav_ok=1
                break
            fi
            fetch_w=0
            while [ "$fetch_w" -lt "$OPERA_FETCH_WAIT_S" ]; do
                if { [ -f "$WORK_DIR/js_fetched" ] && [ ! -L "$WORK_DIR/js_fetched" ]; } \
                    || { [ -f "$WORK_DIR/choice" ] && [ ! -L "$WORK_DIR/choice" ]; }; then
                    nav_ok=1
                    break
                fi
                if ! is_usb_present; then
                    log_msg "OEM_PROMPT_CLOSED: usb_unplugged_before_navigate"
                    exit 0
                fi
                if ! pid_alive "$TCPSVD_PID"; then
                    wait "$TCPSVD_PID" 2>/dev/null || true
                    log_msg "OEM_PROMPT_ABORT: tcpsvd_exited_before_navigate"
                    TCPSVD_PID=""
                    exit 0
                fi
                sleep 1
                fetch_w=$((fetch_w + 1))
                nav_elapsed=$((nav_elapsed + 1))
            done
            if [ "$nav_ok" -eq 1 ] \
                || { [ -f "$WORK_DIR/js_fetched" ] && [ ! -L "$WORK_DIR/js_fetched" ]; } \
                || { [ -f "$WORK_DIR/choice" ] && [ ! -L "$WORK_DIR/choice" ]; }; then
                nav_ok=1
                break
            fi
            if [ "$nav_elapsed" -ge "$OPERA_WAIT_S" ]; then
                break
            fi
            log_msg "OEM_PROMPT_RETRY: navigate_accepted_no_js_fetch attempt=${nav_attempt} elapsed=${nav_elapsed}s"
        else
            if [ "$nav_elapsed" -ge "$OPERA_WAIT_S" ]; then
                break
            fi
            if [ "$nav_attempt" -eq 1 ] || [ "$((nav_attempt % 5))" -eq 0 ]; then
                log_msg "OEM_PROMPT_RETRY: opera_dbus_not_ready attempt=${nav_attempt} elapsed=${nav_elapsed}s"
            fi
            sleep 1
            nav_elapsed=$((nav_elapsed + 1))
        fi
    done
    if [ "$nav_ok" -ne 1 ]; then
        if [ "$nav_dbus_ok" -eq 1 ]; then
            log_msg "OEM_PROMPT_ABORT: opera_js_fetch_timeout attempts=${nav_attempt}"
        else
            log_msg "OEM_PROMPT_ABORT: opera_navigate_failed attempts=${nav_attempt}"
        fi
        exit 0
    fi
    log_msg "OEM_PROMPT_SHOWN: label=${OS_LABEL} port=${PORT} attempts=${nav_attempt}"

    elapsed=0
    while [ "$elapsed" -lt "$WAIT_TIMEOUT_S" ]; do
        if [ -f "$WORK_DIR/choice" ] && [ ! -L "$WORK_DIR/choice" ]; then
            CHOICE=$(head -n 1 "$WORK_DIR/choice" 2>/dev/null | tr -d '\r\n' || true)
            break
        fi
        if ! is_usb_present; then
            log_msg "OEM_PROMPT_CLOSED: usb_unplugged"
            CHOICE="cancel"
            break
        fi
        if ! pid_alive "$TCPSVD_PID"; then
            wait "$TCPSVD_PID" 2>/dev/null || true
            if [ -f "$WORK_DIR/choice" ] && [ ! -L "$WORK_DIR/choice" ]; then
                CHOICE=$(head -n 1 "$WORK_DIR/choice" 2>/dev/null | tr -d '\r\n' || true)
            else
                log_msg "OEM_PROMPT_ABORT: tcpsvd_exited"
                CHOICE="cancel"
            fi
            TCPSVD_PID=""
            break
        fi
        sleep 1
        elapsed=$((elapsed + 1))
    done
    [ -n "$CHOICE" ] || CHOICE="cancel"
fi

log_msg "OEM_PROMPT_CHOICE: ${CHOICE}"

# ---------------------------------------------------------------------------
# 4. Execute selected action (`cancel` | `try` | `install`)
# ---------------------------------------------------------------------------
do_cmu_reboot() {
    : > "$WORK_DIR/rebooting" 2>/dev/null || true
    if [ "$NO_REBOOT" -eq 1 ]; then
        log_msg "OEM_REBOOT_SKIPPED: no_reboot_flag"
        return 0
    fi
    flush_usb_log
    if [ "$USE_ROOT" -eq 0 ]; then
        sync 2>/dev/null || true
        reboot 2>/dev/null || resetboard 2>/dev/null || true
        # Keep localhost tcpsvd alive serving `rebooting:true` while Stock init shuts down
        # Opera/JCI (~5-10s) so the blocking progress overlay never flashes a false error.
        sleep 15 2>/dev/null || true
    elif [ -n "$REBOOT_CMD" ] && [ -x "$REBOOT_CMD" ] && [ ! -L "$REBOOT_CMD" ]; then
        "$REBOOT_CMD" >/dev/null 2>&1 || true
    fi
}

# Extract and SHA-256-verify the 512 B factory Sector 0 from an MZF1 anchor in `boot1`
# (Slot A @ 1024 or Slot B @ 3072: magic[0..4]="MZF1", sector0_sha[44..76], factory_sector0[76..588]).
extract_mzf1_factory_sector0() {
    em_boot1="$1"
    em_out="$2"
    [ -n "$em_boot1" ] && [ -e "$em_boot1" ] || return 1
    for em_off in 1024 3072; do
        em_magic=$(dd if="$em_boot1" bs=1 skip="$em_off" count=4 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
        if [ "$em_magic" = "4d5a4631" ]; then
            em_exp_sha=$(dd if="$em_boot1" bs=1 skip="$((em_off + 44))" count=32 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
            dd if="$em_boot1" of="$em_out" bs=1 skip="$((em_off + 76))" count=512 2>/dev/null || continue
            em_s0_magic=$(dd if="$em_out" bs=4 count=1 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
            em_got_sha=$(compute_sha256 "$em_out" 2>/dev/null || true)
            if [ "$em_s0_magic" = "544f4f42" ] && [ "${#em_exp_sha}" -eq 64 ] && [ "$em_got_sha" = "$em_exp_sha" ]; then
                return 0
            fi
        fi
    done
    rm -f "$em_out" 2>/dev/null || true
    return 1
}

# Normalize internal `/dev/ffx00` `type=2` cmdline: strip transient Live-USB/PID-1 flags and
# guarantee `mzd.direct_ibc=1` or `greenlight.direct_ibc=1` (P1-2 Trap B).
ensure_direct_ibc_cmdline() {
    edc_out=""
    edc_has_ibc=0
    for edc_tok in $1; do
        case "$edc_tok" in
            mzd_boot.live_usb=1|mzd_boot.stock_pid1=1|mzd_boot.skip_p3=1|mzd_boot.confirm_install=1) continue ;;
            mzd.direct_ibc=1|greenlight.direct_ibc=1) edc_has_ibc=1 ;;
        esac
        if [ -n "$edc_out" ]; then
            edc_out="${edc_out} ${edc_tok}"
        else
            edc_out="$edc_tok"
        fi
    done
    if [ "$edc_has_ibc" -eq 0 ]; then
        if [ -n "$edc_out" ]; then
            edc_out="${edc_out} mzd.direct_ibc=1"
        else
            edc_out="mzd.direct_ibc=1"
        fi
    fi
    printf '%s\n' "$edc_out"
}

# Clear/settle any stale unsettled or exhausted `cmu-boot.state` on explicit interactive user
# clicks (`Try` / `Install` / `Resume`) so an already-poisoned USB stick recovers automatically.
reset_stale_bootloop_state_if_present() {
    r_dir="$1"
    r_st="${r_dir}/cmu-boot.state"
    [ -f "$r_st" ] && [ ! -L "$r_st" ] || return 0
    if grep -q '^status=settled$' "$r_st" 2>/dev/null \
        && ! grep -q '^remaining_attempts=0$' "$r_st" 2>/dev/null \
        && ! grep -q '^skip_next_boot=true$' "$r_st" 2>/dev/null; then
        return 0
    fi
    if [ -x "$WORK_DIR/mzd-carrier" ] && [ ! -L "$WORK_DIR/mzd-carrier" ] \
        && "$WORK_DIR/mzd-carrier" settle --boot-dir "$r_dir" >/dev/null 2>&1; then
        log_msg "OEM_BOOTLOOP_STATE_RESET: settled_via_carrier"
        return 0
    fi
    rm -f "$r_st" 2>/dev/null || true
    log_msg "OEM_BOOTLOOP_STATE_RESET: removed_stale_state"
    return 0
}

describe_carrier_error_message() {
    case "$1" in
        10) printf '%s' "USB manifest is missing or invalid." ;;
        11) printf '%s' "USB files failed integrity verification." ;;
        12) printf '%s' "Boot attempts limit reached on USB stick." ;;
        13) printf '%s' "Shift out of Reverse and try again." ;;
        14) printf '%s' "Boot was canceled." ;;
        15) printf '%s' "USB drive could not be prepared." ;;
        *) printf '%s' "No changes were applied. Check the USB log and try again." ;;
    esac
}

# Publish a structured `status=error` payload for Opera `/ping` and keep `tcpsvd` alive briefly
# (until Opera acknowledges via `/ping` or ERROR_HOLD_S elapses) so the error overlay displays
# the exact message and code instead of flashing away on immediate socket teardown.
report_prompt_error() {
    e_code="$1"
    e_title="$2"
    e_msg="$3"
    [ -n "$WORK_DIR" ] && [ -d "$WORK_DIR" ] && [ ! -L "$WORK_DIR" ] || return 0
    e_code_j=$(json_escape "$e_code")
    e_title_j=$(json_escape "$e_title")
    e_msg_j=$(json_escape "$e_msg")
    printf '{"code":"%s","title":"%s","message":"%s"}\n' \
        "$e_code_j" "$e_title_j" "$e_msg_j" > "$WORK_DIR/error.json.tmp" 2>/dev/null \
        && mv -f "$WORK_DIR/error.json.tmp" "$WORK_DIR/error.json" 2>/dev/null || true
    if [ -n "$TCPSVD_PID" ] && [ "$ERROR_HOLD_S" -gt 0 ]; then
        eh_w=0
        while [ "$eh_w" -lt "$ERROR_HOLD_S" ]; do
            [ -f "$WORK_DIR/error_ack" ] && break
            pid_alive "$TCPSVD_PID" || break
            sleep 1
            eh_w=$((eh_w + 1))
        done
    fi
}

# Stage `<src>` (regular non-symlink file in RAM) onto USB `<dst>` while avoiding unnecessary
# overwrite/truncation on dirty FAT32 sticks after a hard power cut (Stock 3.0.35 vfat can hit
# `fat_free_clusters: deleting FAT entry beyond EOF -> remount-ro` when truncating an already-
# staged multi-MiB file!).
# If `<dst>` already exists as a regular non-symlink with exact matching byte size AND SHA-256,
# reuses it in place with ZERO writes/cluster frees; otherwise copies atomically via `<dst>.tmp`
# and fail-closed verifies size + SHA-256 before `mv -f`.
stage_file_reuse_if_matching() {
    sf_src="$1"
    sf_dst="$2"
    sf_label="$3"
    if [ ! -f "$sf_src" ] || [ -L "$sf_src" ]; then
        return 1
    fi
    if [ -L "$sf_dst" ] || [ -d "$sf_dst" ]; then
        return 1
    fi
    sf_src_sz=$(file_size_bytes "$sf_src")
    case "$sf_src_sz" in
        ""|*[!0-9]*) return 1 ;;
    esac
    if [ "$sf_src_sz" -le 0 ]; then
        return 1
    fi
    sf_src_sha=$(compute_sha256 "$sf_src" 2>/dev/null | tr 'A-F' 'a-f' || true)
    case "$sf_src_sha" in
        *[!0-9a-f]*|"") return 1 ;;
    esac
    if [ "${#sf_src_sha}" -ne 64 ]; then
        return 1
    fi

    if [ -f "$sf_dst" ] && [ ! -L "$sf_dst" ]; then
        sf_dst_sz=$(file_size_bytes "$sf_dst")
        if [ "$sf_dst_sz" = "$sf_src_sz" ]; then
            sf_dst_sha=$(compute_sha256 "$sf_dst" 2>/dev/null | tr 'A-F' 'a-f' || true)
            if [ "$sf_dst_sha" = "$sf_src_sha" ]; then
                log_msg "OEM_STAGE_REUSED: file=${sf_label} bytes=${sf_src_sz} sha256=${sf_src_sha}"
                return 0
            fi
        fi
    fi

    sf_tmp="${sf_dst}.tmp"
    if [ -L "$sf_tmp" ] || [ -d "$sf_tmp" ]; then
        return 1
    fi
    rm -f "$sf_tmp" 2>/dev/null || true
    if ! cp -f "$sf_src" "$sf_tmp" 2>/dev/null; then
        rm -f "$sf_tmp" 2>/dev/null || true
        return 1
    fi
    sf_tmp_sz=$(file_size_bytes "$sf_tmp")
    sf_tmp_sha=$(compute_sha256 "$sf_tmp" 2>/dev/null | tr 'A-F' 'a-f' || true)
    if [ "$sf_tmp_sz" != "$sf_src_sz" ] || [ "$sf_tmp_sha" != "$sf_src_sha" ]; then
        rm -f "$sf_tmp" 2>/dev/null || true
        return 1
    fi
    if ! mv -f "$sf_tmp" "$sf_dst" 2>/dev/null; then
        rm -f "$sf_tmp" 2>/dev/null || true
        return 1
    fi
    return 0
}

# Pure-POSIX check whether sector 0 of `<path>` is a factory Stock `3.0.35` `TOOB`
# (magic "TOOB", 1..=22 entries, every entry strictly within Stock sectors `1..=7,788`).
sector0_is_factory_stock_toob() {
    s0_file="$1"
    s0_hex=$(dd if="$s0_file" bs=512 count=1 2>/dev/null | od -v -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
    [ "${#s0_hex}" -eq 1024 ] || return 1
    printf '%s\n' "$s0_hex" | awk '
        function hex2(s,   i, v) {
            v = 0
            for (i = 1; i <= length(s); i++) {
                v = v * 16 + (index("0123456789abcdef", substr(s, i, 1)) - 1)
            }
            return v
        }
        function u32le(str, byte_off,   p) {
            p = byte_off * 2 + 1
            return hex2(substr(str, p + 6, 2) substr(str, p + 4, 2) substr(str, p + 2, 2) substr(str, p, 2))
        }
        {
            if (substr($0, 1, 8) != "544f4f42") exit 1
            cnt = u32le($0, 4)
            if (cnt < 1 || cnt > 22) exit 1
            has_k = 0
            for (i = 0; i < cnt; i++) {
                off = 64 + i * 20
                kind = u32le($0, off)
                esz  = u32le($0, off + 4)
                st   = u32le($0, off + 12)
                nsec = u32le($0, off + 16)
                if (esz != 20 || st < 1 || nsec == 0 || (st + nsec) > 7789) exit 1
                if (kind == 0) has_k = 1
            }
            exit(has_k ? 0 : 1)
        }
    '
}

# Direct Bone-Stock 74.00.324A -> Pure-Stock-3.0.35 Stage 2 entry (`#37 + #38`):
# Snapshots THIS car's Stock 3.0.35 sectors 0..=7,783 strictly in RAM (`$WORK_DIR`, ZERO USB
# writes, ZERO car flash writes, ZERO Linux 7 hop!), copies verified `oc_kexec_jump.ko` +
# `stage2-overlay` into RAM, and executes ONE direct `mzd-carrier kexec-stock --via-kexec-module`
# jump straight into Stock 3.0.35 PID-1 `/mzd-boot`!
stage_direct_stage2_handoff_and_kexec() {
    s2_mode="$1"
    if [ ! -x "$WORK_DIR/mzd-carrier" ] || [ -L "$WORK_DIR/mzd-carrier" ]; then
        log_msg "OEM_STAGE2_DIRECT_ABORT: missing_carrier"
        return 1
    fi
    if [ "$TWO_STAGE_DIRECT_READY" -ne 1 ]; then
        log_msg "OEM_STAGE2_DIRECT_ABORT: two_stage_payloads_not_ready"
        return 1
    fi
    if [ -z "$FFX00_DEV" ] || [ ! -e "$FFX00_DEV" ]; then
        log_msg "OEM_STAGE2_DIRECT_ABORT: missing_ffx00_dev"
        return 1
    fi

    s2_stock_ram="${WORK_DIR}/stage2-stock-ffx00.ram.bin"
    s2_ko_ram="${WORK_DIR}/stage2-oc_kexec_jump.ko"
    s2_ov_ram="${WORK_DIR}/stage2-overlay.bin"
    rm -f "$s2_stock_ram" "$s2_ko_ram" "$s2_ov_ram" 2>/dev/null || true

    if ! dd if="$FFX00_DEV" of="$s2_stock_ram" bs=512 count=7784 2>/dev/null; then
        rm -f "$s2_stock_ram" 2>/dev/null || true
        log_msg "OEM_STAGE2_DIRECT_ABORT: read_ffx00_stock_failed"
        return 1
    fi
    s2_sz=$(file_size_bytes "$s2_stock_ram")
    case "$s2_sz" in
        ""|*[!0-9]*) s2_sz=0 ;;
    esac
    if [ "$USE_ROOT" -eq 0 ] && [ "$s2_sz" -ne 3985408 ]; then
        rm -f "$s2_stock_ram" 2>/dev/null || true
        log_msg "OEM_STAGE2_DIRECT_ABORT: truncated_ffx00_snapshot=${s2_sz}"
        return 1
    elif [ "$s2_sz" -lt 512 ]; then
        rm -f "$s2_stock_ram" 2>/dev/null || true
        log_msg "OEM_STAGE2_DIRECT_ABORT: truncated_ffx00_snapshot=${s2_sz}"
        return 1
    fi

    if ! sector0_is_factory_stock_toob "$s2_stock_ram"; then
        s2_s0=""
        s2_rec="${USB_DIR}/MZD_RECOVERY"
        if [ -f "${s2_rec}/ffx00-sector0.bin" ] && [ ! -L "${s2_rec}/ffx00-sector0.bin" ] \
            && [ "$(file_size_bytes "${s2_rec}/ffx00-sector0.bin")" = "512" ] \
            && sector0_is_factory_stock_toob "${s2_rec}/ffx00-sector0.bin"; then
            s2_s0="${s2_rec}/ffx00-sector0.bin"
        fi
        if [ -z "$s2_s0" ] && extract_mzf1_factory_sector0 "$BOOT1_DEV" "$WORK_DIR/stage2-mzf1-s0.bin" \
            && sector0_is_factory_stock_toob "$WORK_DIR/stage2-mzf1-s0.bin"; then
            s2_s0="$WORK_DIR/stage2-mzf1-s0.bin"
            log_msg "OEM_FACTORY_BACKUP: recovered_from_mzf1"
        fi
        if [ -z "$s2_s0" ] && [ -f "${USB_DIR}/factory-sector0.bin" ] && [ ! -L "${USB_DIR}/factory-sector0.bin" ] \
            && [ "$(file_size_bytes "${USB_DIR}/factory-sector0.bin")" = "512" ] \
            && sector0_is_factory_stock_toob "${USB_DIR}/factory-sector0.bin"; then
            s2_s0="${USB_DIR}/factory-sector0.bin"
        fi
        if [ -z "$s2_s0" ]; then
            rm -f "$s2_stock_ram" 2>/dev/null || true
            log_msg "OEM_STAGE2_DIRECT_ABORT: missing_factory_sector0_for_non_stock_ffx00"
            return 1
        fi
        if ! dd if="$s2_s0" of="$s2_stock_ram" bs=512 count=1 conv=notrunc 2>/dev/null; then
            rm -f "$s2_stock_ram" 2>/dev/null || true
            log_msg "OEM_STAGE2_DIRECT_ABORT: splice_factory_sector0_failed"
            return 1
        fi
    else
        log_msg "OEM_STOCK_SNAPSHOT: captured_ram_ro_0_7783"
    fi

    if ! sector0_is_factory_stock_toob "$s2_stock_ram"; then
        rm -f "$s2_stock_ram" 2>/dev/null || true
        log_msg "OEM_STAGE2_DIRECT_ABORT: invalid_stock_snapshot_toob"
        return 1
    fi

    if ! cp -f "${USB_DIR}/${KEXEC_MODULE_REL}" "$s2_ko_ram" 2>/dev/null \
        || ! cp -f "${USB_DIR}/${STAGE2_OVERLAY_REL}" "$s2_ov_ram" 2>/dev/null; then
        rm -f "$s2_stock_ram" "$s2_ko_ram" "$s2_ov_ram" 2>/dev/null || true
        log_msg "OEM_STAGE2_DIRECT_ABORT: ram_stage_payloads_failed"
        return 1
    fi
    s2_ko_got_sha=$(compute_sha256 "$s2_ko_ram" 2>/dev/null | tr 'A-F' 'a-f' || true)
    if [ "$s2_ko_got_sha" != "$KEXEC_MODULE_SHA256" ]; then
        rm -f "$s2_stock_ram" "$s2_ko_ram" "$s2_ov_ram" 2>/dev/null || true
        log_msg "OEM_STAGE2_DIRECT_ABORT: kexec_module_sha256_mismatch"
        return 1
    fi

    set -- "$WORK_DIR/mzd-carrier" kexec-stock \
        --ffx00-image "$s2_stock_ram" \
        --via-kexec-module "$s2_ko_ram" \
        --stage2-overlay "$s2_ov_ram" \
        --expected-stage2-overlay-sha256 "$STAGE2_OVERLAY_SHA256" \
        --quiesce-mount "$USB_DIR"
    if [ "$s2_mode" = "path-a-uninstall" ]; then
        set -- "$@" --stage2-action path-a-uninstall
        if [ -n "$CLEAN_NAME" ] && [ "$CLEAN_NAME" != "<unnamed>" ]; then
            set -- "$@" --os-name "$CLEAN_NAME"
        fi
    else
        set -- "$@" --initial-screen "$s2_mode"
    fi

    log_msg "OEM_STAGE2_DIRECT_EXEC: mode=${s2_mode} carrier=mzd-carrier"
    flush_usb_log
    [ "$USE_ROOT" -eq 0 ] && sync 2>/dev/null || true
    "$@"
}

# Snapshot read-only Stock 3.0.35 sectors 0..=7,783 onto USB (`MZD_RECOVERY/stock-ffx00.bin`,
# ZERO car flash writes, zero `journal.toml`, zero `pending-pid1.env`) and jump cleanly via
# `mzd-carrier boot --extra-cmdline mzd_boot.confirm_install=1` straight into standalone
# `mzd-boot`'s `Install <Name>?` confirm screen (~2.5 s, VIP SPI heartbeats owned by `mzd-boot`).
stage_confirm_install_handoff_and_kexec() {
    if [ ! -x "$WORK_DIR/mzd-carrier" ] || [ -L "$WORK_DIR/mzd-carrier" ]; then
        log_msg "OEM_CONFIRM_HANDOFF_ABORT: missing_carrier"
        return 1
    fi
    if [ "$USE_ROOT" -eq 0 ] && [ "$NO_REMOUNT" -eq 0 ] && mount_has_opt "$USB_DIR" "ro"; then
        if mount -o remount,rw "$USB_DIR" 2>/dev/null; then
            USB_TRY_REMOUNTED=1
        else
            log_msg "OEM_CONFIRM_HANDOFF_ABORT: usb_remount_rw_failed"
            return 15
        fi
    fi

    if [ -z "$FFX00_DEV" ] || [ ! -e "$FFX00_DEV" ]; then
        log_msg "OEM_CONFIRM_HANDOFF_ABORT: missing_ffx00_dev"
        return 1
    fi
    c_rec="${USB_DIR}/MZD_RECOVERY"
    if [ -L "$c_rec" ]; then
        log_msg "OEM_CONFIRM_HANDOFF_ABORT: symlink_recovery_dir"
        return 1
    fi
    mkdir -p "$c_rec" 2>/dev/null || { log_msg "OEM_CONFIRM_HANDOFF_ABORT: mkdir_recovery_failed"; return 1; }
    c_stock_dst="${c_rec}/stock-ffx00.bin"
    c_stock_tmp="${c_rec}/stock-ffx00.bin.tmp"
    c_stock_ram="${WORK_DIR}/confirm-stock-ffx00.ram.bin"
    if [ -L "$c_stock_dst" ] || [ -L "$c_stock_tmp" ]; then
        log_msg "OEM_CONFIRM_HANDOFF_ABORT: symlink_stock_dst"
        return 1
    fi
    rm -f "$c_stock_ram" 2>/dev/null || true

    # Build THIS car's verified snapshot in RAM first so matching USB snapshots on dirty FAT32
    # can be reused with 0 cluster frees, while any failed read still wipes stale Car-A files!
    if ! dd if="$FFX00_DEV" of="$c_stock_ram" bs=512 count=7784 2>/dev/null; then
        rm -f "$c_stock_ram" "$c_stock_dst" "$c_stock_tmp" 2>/dev/null || true
        log_msg "OEM_CONFIRM_HANDOFF_ABORT: read_ffx00_stock_failed"
        return 1
    fi
    c_sz=$(file_size_bytes "$c_stock_ram")
    case "$c_sz" in
        ""|*[!0-9]*) c_sz=0 ;;
    esac
    if [ "$USE_ROOT" -eq 0 ] && [ "$c_sz" -ne 3985408 ]; then
        rm -f "$c_stock_ram" "$c_stock_dst" "$c_stock_tmp" 2>/dev/null || true
        log_msg "OEM_CONFIRM_HANDOFF_ABORT: truncated_ffx00_snapshot=${c_sz}"
        return 1
    elif [ "$c_sz" -lt 512 ]; then
        rm -f "$c_stock_ram" "$c_stock_dst" "$c_stock_tmp" 2>/dev/null || true
        log_msg "OEM_CONFIRM_HANDOFF_ABORT: truncated_ffx00_snapshot=${c_sz}"
        return 1
    fi

    # If Sector 0 already points to mzd-boot, splice verified factory Sector 0 from
    # (1) MZD_RECOVERY/ffx00-sector0.bin, (2) boot1 MZF1 anchor, or (3) USB backup.
    c_is_stock=1
    if [ -n "$OPTION_A2_SRC" ] && [ -f "$OPTION_A2_SRC" ] && [ ! -L "$OPTION_A2_SRC" ]; then
        c_a2_sz=$(file_size_bytes "$OPTION_A2_SRC")
        case "$c_a2_sz" in
            ""|*[!0-9]*) c_a2_sz=0 ;;
        esac
        if [ "$c_a2_sz" -gt 0 ] && [ "$c_a2_sz" -le 16777216 ]; then
            cp -f "$OPTION_A2_SRC" "$WORK_DIR/option-a2-ffx00"
            chmod 700 "$WORK_DIR/option-a2-ffx00"
            c_insp=$("$WORK_DIR/option-a2-ffx00" inspect --target "$FFX00_DEV" 2>&1 || true)
            if ! printf '%s\n' "$c_insp" | awk '
                /end_excl=/ {
                    has_e = 1; s = $0; sub(/.*end_excl=/, "", s); sub(/[^0-9].*/, "", s)
                    if (s == "" || (s + 0) > 7789) bad = 1
                }
                END { exit((has_e && !bad) ? 0 : 1) }
            '; then
                c_is_stock=0
            fi
        fi
    fi
    if [ "$c_is_stock" -eq 0 ]; then
        c_s0=""
        if [ -f "${c_rec}/ffx00-sector0.bin" ] && [ ! -L "${c_rec}/ffx00-sector0.bin" ] \
            && [ "$(file_size_bytes "${c_rec}/ffx00-sector0.bin")" = "512" ]; then
            c_s0_magic=$(dd if="${c_rec}/ffx00-sector0.bin" bs=4 count=1 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
            [ "$c_s0_magic" = "544f4f42" ] && c_s0="${c_rec}/ffx00-sector0.bin"
        fi
        if [ -z "$c_s0" ] && extract_mzf1_factory_sector0 "$BOOT1_DEV" "$WORK_DIR/confirm-mzf1-s0.bin"; then
            c_s0="$WORK_DIR/confirm-mzf1-s0.bin"
            log_msg "OEM_FACTORY_BACKUP: recovered_from_mzf1"
        fi
        if [ -z "$c_s0" ] && [ -f "${USB_DIR}/factory-sector0.bin" ] && [ ! -L "${USB_DIR}/factory-sector0.bin" ] \
            && [ "$(file_size_bytes "${USB_DIR}/factory-sector0.bin")" = "512" ]; then
            c_s0_magic=$(dd if="${USB_DIR}/factory-sector0.bin" bs=4 count=1 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
            [ "$c_s0_magic" = "544f4f42" ] && c_s0="${USB_DIR}/factory-sector0.bin"
        fi
        if [ -z "$c_s0" ]; then
            rm -f "$c_stock_ram" "$c_stock_dst" "$c_stock_tmp" 2>/dev/null || true
            log_msg "OEM_CONFIRM_HANDOFF_ABORT: missing_factory_sector0_for_non_stock_ffx00"
            return 1
        fi
        if ! dd if="$c_s0" of="$c_stock_ram" bs=512 count=1 conv=notrunc 2>/dev/null; then
            rm -f "$c_stock_ram" "$c_stock_dst" "$c_stock_tmp" 2>/dev/null || true
            log_msg "OEM_CONFIRM_HANDOFF_ABORT: splice_factory_sector0_failed"
            return 1
        fi
    else
        log_msg "OEM_STOCK_SNAPSHOT: captured_ro_0_7783"
    fi

    c_magic=$(dd if="$c_stock_ram" bs=4 count=1 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
    if [ "$c_magic" != "544f4f42" ]; then
        rm -f "$c_stock_ram" "$c_stock_dst" "$c_stock_tmp" 2>/dev/null || true
        log_msg "OEM_CONFIRM_HANDOFF_ABORT: invalid_stock_snapshot_magic=${c_magic}"
        return 1
    fi
    if ! stage_file_reuse_if_matching "$c_stock_ram" "$c_stock_dst" "stock-ffx00.bin"; then
        rm -f "$c_stock_ram" "$c_stock_tmp" 2>/dev/null || true
        log_msg "OEM_CONFIRM_HANDOFF_ABORT: stage_stock_snapshot_failed"
        return 1
    fi
    rm -f "$c_stock_ram" 2>/dev/null || true

    reset_stale_bootloop_state_if_present "$USB_DIR"
    log_msg "OEM_CONFIRM_HANDOFF_EXEC: mzd-carrier boot --no-bootloop-track --extra-cmdline mzd_boot.confirm_install=1"
    flush_usb_log
    [ "$USE_ROOT" -eq 0 ] && sync 2>/dev/null || true
    "$WORK_DIR/mzd-carrier" boot --boot-dir "$USB_DIR" --quiesce-mount "$USB_DIR" --no-bootloop-track --extra-cmdline "mzd_boot.confirm_install=1"
}

# Stage a one-shot Stock OEM -> Stock 3.0.35 PID-1 Flash-Helper handoff on the USB stick
# (`MZD_RECOVERY/pending-pid1.env` + read-only Stock 0..=7,783 snapshot) and jump cleanly via
# `mzd-carrier boot --extra-cmdline mzd_boot.stock_pid1=1` so Path A `mmcblk0p1` shrink / restore
# executes completely outside Stock JCI/`sm`/`gracenote_server` (P0-2; zero car flash writes before
# PID-1 takes over!).
stage_pid1_helper_handoff_and_kexec() {
    h_act="$1"
    h_k_spliced="${2:-}"
    if [ ! -x "$WORK_DIR/mzd-carrier" ] || [ -L "$WORK_DIR/mzd-carrier" ]; then
        return 1
    fi
    if [ "$USE_ROOT" -eq 0 ] && [ "$NO_REMOUNT" -eq 0 ] && mount_has_opt "$USB_DIR" "ro"; then
        if mount -o remount,rw "$USB_DIR" 2>/dev/null; then
            USB_TRY_REMOUNTED=1
        else
            log_msg "OEM_PID1_HANDOFF_ABORT: usb_remount_rw_failed"
            return 15
        fi
    fi

    if [ -z "$FFX00_DEV" ] || [ ! -e "$FFX00_DEV" ]; then
        log_msg "OEM_PID1_HANDOFF_ABORT: missing_ffx00_dev"
        return 1
    fi
    h_rec="${USB_DIR}/MZD_RECOVERY"
    if [ -L "$h_rec" ]; then
        log_msg "OEM_PID1_HANDOFF_ABORT: symlink_recovery_dir"
        return 1
    fi
    mkdir -p "$h_rec" 2>/dev/null || { log_msg "OEM_PID1_HANDOFF_ABORT: mkdir_recovery_failed"; return 1; }

    # Read-only snapshot of THIS car's Stock 3.0.35 sectors 0..=7,783 (3,985,408 B; 0 car writes)
    # staged in RAM first so Resume on a dirty FAT32 stick reuses an already-verified USB
    # `stock-ffx00.bin` in place with ZERO cluster frees/truncation!
    h_stock_dst="${h_rec}/stock-ffx00.bin"
    h_stock_ram="${WORK_DIR}/pid1-stock-ffx00.ram.bin"
    if [ -L "$h_stock_dst" ]; then
        log_msg "OEM_PID1_HANDOFF_ABORT: symlink_stock_dst"
        return 1
    fi
    rm -f "$h_stock_ram" 2>/dev/null || true
    dd if="$FFX00_DEV" of="$h_stock_ram" bs=512 count=7784 2>/dev/null || {
        rm -f "$h_stock_ram" 2>/dev/null || true
        log_msg "OEM_PID1_HANDOFF_ABORT: read_ffx00_stock_failed"
        return 1
    }
    h_stock_sz=$(file_size_bytes "$h_stock_ram")
    case "$h_stock_sz" in
        ""|*[!0-9]*) h_stock_sz=0 ;;
    esac
    if [ "$USE_ROOT" -eq 0 ] && [ "$h_stock_sz" -ne 3985408 ]; then
        rm -f "$h_stock_ram" 2>/dev/null || true
        log_msg "OEM_PID1_HANDOFF_ABORT: truncated_ffx00_snapshot=${h_stock_sz}"
        return 1
    elif [ "$h_stock_sz" -lt 512 ]; then
        rm -f "$h_stock_ram" 2>/dev/null || true
        log_msg "OEM_PID1_HANDOFF_ABORT: truncated_ffx00_snapshot=${h_stock_sz}"
        return 1
    fi
    # If Sector 0 already points to mzd-boot (e.g. uninstall resume), splice verified factory
    # Sector 0 from (1) MZD_RECOVERY/ffx00-sector0.bin, (2) boot1 MZF1 anchor, or
    # (3) USB factory-sector0.bin — failing closed BEFORE kexec if none is valid (P2-2).
    h_insp=$("$WORK_DIR/option-a2-ffx00" inspect --target "$FFX00_DEV" 2>&1 || true)
    if ! printf '%s\n' "$h_insp" | awk '
        /end_excl=/ {
            has_e = 1; s = $0; sub(/.*end_excl=/, "", s); sub(/[^0-9].*/, "", s)
            if (s == "" || (s + 0) > 7789) bad = 1
        }
        END { exit((has_e && !bad) ? 0 : 1) }
    '; then
        h_s0=""
        if [ -f "${h_rec}/ffx00-sector0.bin" ] && [ ! -L "${h_rec}/ffx00-sector0.bin" ] \
            && [ "$(file_size_bytes "${h_rec}/ffx00-sector0.bin")" = "512" ]; then
            h_s0_magic=$(dd if="${h_rec}/ffx00-sector0.bin" bs=4 count=1 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
            [ "$h_s0_magic" = "544f4f42" ] && h_s0="${h_rec}/ffx00-sector0.bin"
        fi
        if [ -z "$h_s0" ] && extract_mzf1_factory_sector0 "$BOOT1_DEV" "$WORK_DIR/handoff-mzf1-s0.bin"; then
            h_s0="$WORK_DIR/handoff-mzf1-s0.bin"
        fi
        if [ -z "$h_s0" ] && [ -f "${USB_DIR}/factory-sector0.bin" ] && [ ! -L "${USB_DIR}/factory-sector0.bin" ] \
            && [ "$(file_size_bytes "${USB_DIR}/factory-sector0.bin")" = "512" ]; then
            h_s0_magic=$(dd if="${USB_DIR}/factory-sector0.bin" bs=4 count=1 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
            [ "$h_s0_magic" = "544f4f42" ] && h_s0="${USB_DIR}/factory-sector0.bin"
        fi
        if [ -z "$h_s0" ]; then
            rm -f "$h_stock_ram" 2>/dev/null || true
            log_msg "OEM_PID1_HANDOFF_ABORT: missing_factory_sector0_for_non_stock_ffx00"
            return 1
        fi
        dd if="$h_s0" of="$h_stock_ram" bs=512 count=1 conv=notrunc 2>/dev/null || {
            rm -f "$h_stock_ram" 2>/dev/null || true
            log_msg "OEM_PID1_HANDOFF_ABORT: splice_factory_sector0_failed"
            return 1
        }
    fi
    h_stock_magic=$(dd if="$h_stock_ram" bs=4 count=1 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
    if [ "$h_stock_magic" != "544f4f42" ]; then
        rm -f "$h_stock_ram" 2>/dev/null || true
        log_msg "OEM_PID1_HANDOFF_ABORT: invalid_stock_snapshot_magic=${h_stock_magic}"
        return 1
    fi
    if ! stage_file_reuse_if_matching "$h_stock_ram" "$h_stock_dst" "stock-ffx00.bin"; then
        rm -f "$h_stock_ram" 2>/dev/null || true
        log_msg "OEM_PID1_HANDOFF_ABORT: stage_stock_snapshot_failed"
        return 1
    fi
    rm -f "$h_stock_ram" 2>/dev/null || true

    h_kdtb_rel=""
    h_kdtb_sha=""
    if [ "$h_act" = "path-a-install" ] && [ -n "$h_k_spliced" ] && [ -f "$h_k_spliced" ]; then
        if ! stage_file_reuse_if_matching "$h_k_spliced" "${h_rec}/install-zImage.dtb" "install-zImage.dtb"; then
            log_msg "OEM_PID1_HANDOFF_ABORT: stage_kernel_dtb_failed"
            return 1
        fi
        h_kdtb_rel="MZD_RECOVERY/install-zImage.dtb"
        cand_k_sha=$(compute_sha256 "${h_rec}/install-zImage.dtb" 2>/dev/null | tr 'A-F' 'a-f' || true)
        case "$cand_k_sha" in
            *[!0-9a-f]*|"") ;;
            *) [ "${#cand_k_sha}" -eq 64 ] && h_kdtb_sha="$cand_k_sha" ;;
        esac
    fi

    h_rf_rel=""
    case "$PATH_A_ROOTFS" in
        "${USB_DIR}/"*) h_rf_rel="${PATH_A_ROOTFS#${USB_DIR}/}" ;;
    esac

    h_eff_cmd=$(ensure_direct_ibc_cmdline "$CMDLINE_VAL")

    h_env="${h_rec}/pending-pid1.env"
    h_env_ram="${WORK_DIR}/pending-pid1.env.ram"
    if [ -L "$h_env" ]; then
        log_msg "OEM_PID1_HANDOFF_ABORT: symlink_pending_env"
        return 1
    fi
    rm -f "$h_env_ram" 2>/dev/null || true
    {
        printf 'ACTION=%s\n' "$h_act"
        printf 'OS_NAME=%s\n' "$CLEAN_NAME"
        if [ -n "$CLEAN_VER" ]; then printf 'OS_VERSION=%s\n' "$CLEAN_VER"; fi
        if [ -n "$h_rf_rel" ]; then printf 'ROOTFS_REL=%s\n' "$h_rf_rel"; fi
        if [ "$PATH_A_ROOTFS_IS_TAR" -eq 1 ] && [ -n "$PATH_A_ROOTFS_SHA256" ]; then
            printf 'ROOTFS_SHA256=%s\n' "$PATH_A_ROOTFS_SHA256"
        fi
        if [ -n "$h_kdtb_rel" ]; then printf 'KERNEL_DTB_REL=%s\n' "$h_kdtb_rel"; fi
        if [ -n "$h_kdtb_sha" ]; then printf 'KERNEL_DTB_SHA256=%s\n' "$h_kdtb_sha"; fi
        if [ -n "$KERNEL_REL" ]; then printf 'KERNEL_REL=%s\n' "$KERNEL_REL"; fi
        if [ -n "$DTB_REL" ]; then printf 'DTB_REL=%s\n' "$DTB_REL"; fi
        if [ -n "$INSTALL_INITRAMFS_REL" ]; then printf 'INITRAMFS_REL=%s\n' "$INSTALL_INITRAMFS_REL"; fi
        if [ -n "$INSTALL_INITRAMFS_SHA256" ]; then printf 'INITRAMFS_SHA256=%s\n' "$INSTALL_INITRAMFS_SHA256"; fi
        if [ -n "$h_eff_cmd" ]; then printf 'CMDLINE=%s\n' "$h_eff_cmd"; fi
        printf 'STOCK_IMG_REL=MZD_RECOVERY/stock-ffx00.bin\n'
    } > "$h_env_ram" || {
        rm -f "$h_env_ram" 2>/dev/null || true
        log_msg "OEM_PID1_HANDOFF_ABORT: write_pending_env_failed"
        return 1
    }
    if ! stage_file_reuse_if_matching "$h_env_ram" "$h_env" "pending-pid1.env"; then
        rm -f "$h_env_ram" 2>/dev/null || true
        log_msg "OEM_PID1_HANDOFF_ABORT: write_pending_env_failed"
        return 1
    fi
    rm -f "$h_env_ram" 2>/dev/null || true

    reset_stale_bootloop_state_if_present "$USB_DIR"
    log_msg "OEM_PID1_HANDOFF_EXEC: action=${h_act} carrier=mzd-carrier"
    flush_usb_log
    [ "$USE_ROOT" -eq 0 ] && sync 2>/dev/null || true
    "$WORK_DIR/mzd-carrier" boot --boot-dir "$USB_DIR" --quiesce-mount "$USB_DIR" --no-bootloop-track --extra-cmdline "mzd_boot.stock_pid1=1"
}

# Validate ARM zImage header (`0x016f2818` at offset 0x24) & FDT magic (`0xd00dfeed`),
# then always splice the authoritative verified DTB cleanly at `zimage_end` (stripping any
# stale previously appended DTB in fast 4 KiB chunks).
prepare_install_kernel_dtb() {
    k_src="$1"
    d_src="$2"
    out_k="$3"
    k_sz=$(file_size_bytes "$k_src")
    d_sz=$(file_size_bytes "$d_src")
    case "$k_sz:$d_sz" in
        *:*[!0-9]*|:*|*:) return 1 ;;
    esac
    if [ "$k_sz" -lt 64 ] || [ "$d_sz" -lt 40 ]; then
        return 1
    fi
    dtb_magic=$(dd if="$d_src" bs=4 count=1 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
    if [ "$dtb_magic" != "d00dfeed" ]; then
        return 1
    fi
    hdr_hex=$(dd if="$k_src" bs=1 skip=36 count=12 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
    if [ "${#hdr_hex}" -ne 24 ]; then
        return 1
    fi
    # Magic bytes 0x24..0x27 == 18 28 6f 01 (ARM zImage little-endian)
    magic_le=$(printf '%s' "$hdr_hex" | awk '{print substr($0, 1, 8)}')
    if [ "$magic_le" != "18286f01" ]; then
        return 1
    fi
    # zImage start (0x28..0x2b) and end (0x2c..0x2f) little-endian -> payload length = end - start
    z_len=$(printf '%s' "$hdr_hex" | awk '
        function hex2(s,   i, c, v) {
            v = 0
            for (i = 1; i <= length(s); i++) {
                c = index("0123456789abcdef", substr(s, i, 1)) - 1
                v = v * 16 + c
            }
            return v
        }
        {
            s = hex2(substr($0, 15, 2) substr($0, 13, 2) substr($0, 11, 2) substr($0, 9, 2))
            e = hex2(substr($0, 23, 2) substr($0, 21, 2) substr($0, 19, 2) substr($0, 17, 2))
            if (e > s) print (e - s); else print 0
        }
    ')
    if [ "$z_len" -lt 64 ] || [ "$z_len" -gt "$k_sz" ]; then
        return 1
    fi
    if [ "$k_sz" -eq "$z_len" ]; then
        cat "$k_src" "$d_src" > "$out_k"
        return 0
    fi
    # Strip existing appended DTB cleanly at z_len (4 KiB blocks + remainder) and append verified DTB.
    z_blocks=$((z_len / 4096))
    z_rem=$((z_len % 4096))
    : > "$out_k"
    if [ "$z_blocks" -gt 0 ]; then
        dd if="$k_src" bs=4096 count="$z_blocks" 2>/dev/null > "$out_k"
    fi
    if [ "$z_rem" -gt 0 ]; then
        dd if="$k_src" bs=1 skip="$((z_blocks * 4096))" count="$z_rem" 2>/dev/null >> "$out_k"
    fi
    cat "$d_src" >> "$out_k"
    return 0
}

case "$CHOICE" in
    cancel|rejected)
        log_msg "OEM_PROMPT_DONE: action=${CHOICE} status=ok writes=0"
        exit 0
        ;;
    try)
        if is_reverse_engaged "$REV_OVERRIDE" "$ROOT_DIR" "$REV_FAIL_CLOSED"; then
            log_msg "OEM_TRY_REFUSED: reverse_engaged"
            report_prompt_error "13" "Cannot start" "Shift out of Reverse and try again."
            exit 13
        fi
        log_msg "OEM_TRY_EXEC: mzd-carrier boot --no-bootloop-track --extra-cmdline mzd_boot.live_usb=1 --boot-dir ${USB_DIR}"
        flush_usb_log
        # Stock 74.00.324A automounts FAT32 USB sticks read-only; remount RW if needed so any stale
        # poisoned `cmu-boot.state` can be cleared automatically before kexec (restored RO on exit).
        # NOTE: Do NOT create `$WORK_DIR/rebooting` here — `mzd-carrier boot` performs an atomic
        # in-kernel kexec on success, whereas latching `rebooting:true` before remount/verify/kexec
        # would permanently lock the Opera overlay if `Try` fails or defers (e.g. rc=13/15).
        if [ "$USE_ROOT" -eq 0 ] && [ "$NO_REMOUNT" -eq 0 ] && mount_has_opt "$USB_DIR" "ro"; then
            if mount -o remount,rw "$USB_DIR" 2>/dev/null; then
                USB_TRY_REMOUNTED=1
            else
                log_msg "OEM_PROMPT_DONE: action=try status=error reason=usb_remount_rw_failed writes=0"
                report_prompt_error "15" "Cannot start" "USB drive could not be prepared."
                exit 15
            fi
        fi
        reset_stale_bootloop_state_if_present "$USB_DIR"
        if "$WORK_DIR/mzd-carrier" boot --boot-dir "$USB_DIR" --quiesce-mount "$USB_DIR" --no-bootloop-track --extra-cmdline "mzd_boot.live_usb=1"; then
            log_msg "OEM_PROMPT_DONE: action=try status=ok writes=0"
            exit 0
        else
            trc=$?
            log_msg "OEM_PROMPT_DONE: action=try status=error rc=${trc} writes=0"
            report_prompt_error "$trc" "Could not start ${OS_LABEL}" "$(describe_carrier_error_message "$trc")"
            exit "$trc"
        fi
        ;;
    resume)
        if [ "$RESUME_MODE" -ne 1 ]; then
            log_msg "OEM_RESUME_ABORT: no_active_journal"
            exit 1
        fi
        if is_reverse_engaged "$REV_OVERRIDE" "$ROOT_DIR" "$REV_FAIL_CLOSED"; then
            log_msg "OEM_RESUME_REFUSED: reverse_engaged"
            exit 13
        fi
        if ! check_battery_voltage "$VOLT_OVERRIDE" "$ROOT_DIR"; then
            log_msg "OEM_RESUME_REFUSED: low_battery_voltage"
            exit 1
        fi
        if { [ "$USE_ROOT" -eq 0 ] || [ "${MZD_OEM_PID1_HANDOFF:-0}" = "1" ]; } \
            && [ "$TWO_STAGE_DIRECT_READY" -eq 1 ]; then
            if [ "$RESUME_OP" = "uninstall" ]; then
                if stage_direct_stage2_handoff_and_kexec "path-a-uninstall"; then
                    log_msg "OEM_PROMPT_DONE: action=resume op=uninstall mode=stage2-direct status=ok"
                    exit 0
                else
                    hrc=$?
                    log_msg "OEM_PROMPT_DONE: action=resume op=uninstall mode=stage2-direct status=error rc=${hrc}"
                    report_prompt_error "$hrc" "Action did not finish" "$(describe_carrier_error_message "$hrc")"
                    exit "$hrc"
                fi
            else
                if stage_direct_stage2_handoff_and_kexec "confirm-install"; then
                    log_msg "OEM_PROMPT_DONE: action=resume op=install mode=stage2-direct status=ok"
                    exit 0
                else
                    hrc=$?
                    log_msg "OEM_PROMPT_DONE: action=resume op=install mode=stage2-direct status=error rc=${hrc}"
                    report_prompt_error "$hrc" "Action did not finish" "$(describe_carrier_error_message "$hrc")"
                    exit "$hrc"
                fi
            fi
        fi

        a2_sz=$(file_size_bytes "$OPTION_A2_SRC")
        case "$a2_sz" in
            ""|*[!0-9]*) log_msg "OEM_RESUME_ABORT: unreadable_option_a2"; exit 1 ;;
        esac
        if [ "$a2_sz" -le 0 ] || [ "$a2_sz" -gt 16777216 ]; then
            log_msg "OEM_RESUME_ABORT: invalid_option_a2_size=$a2_sz"
            exit 1
        fi
        cp -f "$OPTION_A2_SRC" "$WORK_DIR/option-a2-ffx00"
        chmod 700 "$WORK_DIR/option-a2-ffx00"

        # P0-2: On live Stock 74.00.324A (`USE_ROOT=0`), `gracenote_server` holds open FDs on
        # `/tmp/mnt/resources` with `sm.conf:234 reset_board="yes"`. Route Path A resume through
        # Stock 3.0.35 PID-1 Flash-Helper via `mzd-carrier boot` whenever the USB carries the
        # chainloader bundle (scratch-only uninstall sticks fall back cleanly below).
        if { [ "$USE_ROOT" -eq 0 ] || [ "${MZD_OEM_PID1_HANDOFF:-0}" = "1" ]; } \
            && [ -x "$WORK_DIR/mzd-carrier" ]; then
            if [ "$RESUME_OP" = "uninstall" ]; then
                if stage_pid1_helper_handoff_and_kexec "path-a-uninstall" ""; then
                    log_msg "OEM_PROMPT_DONE: action=resume op=uninstall mode=pid1-handoff status=ok"
                    exit 0
                else
                    hrc=$?
                    log_msg "OEM_PROMPT_DONE: action=resume op=uninstall mode=pid1-handoff status=error rc=${hrc}"
                    report_prompt_error "$hrc" "Action did not finish" "$(describe_carrier_error_message "$hrc")"
                    exit "$hrc"
                fi
            else
                for r_rel in "$KERNEL_REL" "$DTB_REL" "$INSTALL_INITRAMFS_REL"; do
                    case "$r_rel" in
                        ""|/*|*..*) log_msg "OEM_RESUME_ABORT: invalid_payload_rel"; exit 1 ;;
                    esac
                done
                K_SRC="${USB_DIR}/${KERNEL_REL}"
                D_SRC="${USB_DIR}/${DTB_REL}"
                INSTALL_KERNEL="$WORK_DIR/install-zImage.dtb"
                if ! prepare_install_kernel_dtb "$K_SRC" "$D_SRC" "$INSTALL_KERNEL"; then
                    log_msg "OEM_RESUME_ABORT: kernel_dtb_splice_failed"
                    exit 1
                fi
                if stage_pid1_helper_handoff_and_kexec "path-a-install" "$INSTALL_KERNEL"; then
                    log_msg "OEM_PROMPT_DONE: action=resume op=install mode=pid1-handoff status=ok"
                    exit 0
                else
                    hrc=$?
                    log_msg "OEM_PROMPT_DONE: action=resume op=install mode=pid1-handoff status=error rc=${hrc}"
                    report_prompt_error "$hrc" "Action did not finish" "$(describe_carrier_error_message "$hrc")"
                    exit "$hrc"
                fi
            fi
        fi

        # Remount RO USB RW so option-a2-ffx00 can advance MZD_RECOVERY/journal.toml & clean up on completion.
        if [ "$USE_ROOT" -eq 0 ] && [ "$NO_REMOUNT" -eq 0 ] && mount_has_opt "$USB_DIR" "ro"; then
            if mount -o remount,rw "$USB_DIR" 2>/dev/null; then
                USB_TRY_REMOUNTED=1
            else
                log_msg "OEM_RESUME_ABORT: usb_remount_rw_failed"
                exit 15
            fi
        fi

        if [ "$RESUME_OP" = "uninstall" ]; then
            set -- "$WORK_DIR/option-a2-ffx00" path-a-uninstall \
                --target "$FFX00_DEV" \
                --mbr-dev "$MBR_DEV" \
                --p1-dev "$P1_DEV" \
                --p1-dir "$P1_DIR" \
                --p3-dir "$P3_DIR" \
                --scratch-dir "$USB_DIR" \
                --os-name "$OS_LABEL" \
                --min-scratch-bytes "$MIN_SCRATCH_BYTES" \
                --progress-file "$WORK_DIR/progress.json"
            if [ -n "$BOOT1_DEV" ] && [ -e "$BOOT1_DEV" ]; then
                set -- "$@" --boot1 "$BOOT1_DEV"
            fi
        else
            case "$KERNEL_REL" in
                ""|/*|*..*) log_msg "OEM_RESUME_ABORT: invalid_kernel_path"; exit 1 ;;
            esac
            case "$DTB_REL" in
                ""|/*|*..*) log_msg "OEM_RESUME_ABORT: invalid_dtb_path"; exit 1 ;;
            esac
            case "$INSTALL_INITRAMFS_REL" in
                ""|/*|*..*) log_msg "OEM_RESUME_ABORT: invalid_initramfs_path"; exit 1 ;;
            esac
            if [ -z "$PATH_A_ROOTFS" ] || [ -L "$PATH_A_ROOTFS" ] \
                || { [ "$PATH_A_ROOTFS_IS_TAR" -eq 1 ] && [ ! -f "$PATH_A_ROOTFS" ]; } \
                || { [ "$PATH_A_ROOTFS_IS_TAR" -eq 0 ] && [ ! -d "$PATH_A_ROOTFS" ]; }; then
                log_msg "OEM_RESUME_ABORT: missing_path_a_rootfs"
                exit 1
            fi
            K_SRC="${USB_DIR}/${KERNEL_REL}"
            D_SRC="${USB_DIR}/${DTB_REL}"
            IR_SRC="${USB_DIR}/${INSTALL_INITRAMFS_REL}"
            if [ ! -f "$K_SRC" ] || [ -L "$K_SRC" ] || [ ! -f "$D_SRC" ] || [ -L "$D_SRC" ] || [ ! -f "$IR_SRC" ] || [ -L "$IR_SRC" ]; then
                log_msg "OEM_RESUME_ABORT: missing_or_symlinked_mzd_boot_payload"
                exit 1
            fi
            INSTALL_KERNEL="$WORK_DIR/install-zImage.dtb"
            if ! prepare_install_kernel_dtb "$K_SRC" "$D_SRC" "$INSTALL_KERNEL"; then
                log_msg "OEM_RESUME_ABORT: kernel_dtb_splice_failed"
                exit 1
            fi
            set -- "$WORK_DIR/option-a2-ffx00" path-a-install \
                --target "$FFX00_DEV" \
                --mbr-dev "$MBR_DEV" \
                --p1-dev "$P1_DEV" \
                --p1-dir "$P1_DIR" \
                --p3-dev "$P3_DEV" \
                --p3-dir "$P3_DIR" \
                --scratch-dir "$USB_DIR" \
                --os-name "$CLEAN_NAME" \
                --mzd-boot-kernel "$INSTALL_KERNEL" \
                --mzd-boot-initramfs "$IR_SRC" \
                --min-scratch-bytes "$MIN_SCRATCH_BYTES" \
                --progress-file "$WORK_DIR/progress.json"
            if [ "$PATH_A_ROOTFS_IS_TAR" -eq 1 ]; then
                set -- "$@" --rootfs-tar "$PATH_A_ROOTFS"
                [ -n "$PATH_A_ROOTFS_SHA256" ] && set -- "$@" --rootfs-tar-sha256 "$PATH_A_ROOTFS_SHA256"
            else
                set -- "$@" --rootfs-dir "$PATH_A_ROOTFS"
            fi
            [ -n "$CLEAN_VER" ] && set -- "$@" --os-version "$CLEAN_VER"
            [ -n "$CMDLINE_VAL" ] && set -- "$@" --cmdline "$CMDLINE_VAL"
            if [ -n "$BOOT1_DEV" ] && [ -e "$BOOT1_DEV" ]; then
                set -- "$@" --boot1 "$BOOT1_DEV"
            fi
        fi

        if [ "$USE_ROOT" -eq 1 ]; then
            set -- "$@" --allow-regular-file
        else
            set -- "$@" --i-have-human-signoff-and-backup --confirm-device-size 22908928
        fi

        if RES_OUT=$("$@" 2>&1); then
            log_msg "$RES_OUT"
            log_msg "OEM_PROMPT_DONE: action=resume op=${RESUME_OP} status=ok"
            if [ -n "$STAMP_FILE" ] && [ ! -L "$STAMP_FILE" ]; then
                printf '%s\n' "resume_${RESUME_OP}" > "$STAMP_FILE" 2>/dev/null || true
            fi
            do_cmu_reboot
            exit 0
        else
            rrc=$?
            log_msg "$RES_OUT"
            log_msg "OEM_PROMPT_DONE: action=resume op=${RESUME_OP} status=error rc=${rrc}"
            report_prompt_error "$rrc" "Action did not finish" "No changes were applied. Check the USB log and try again."
            exit "$rrc"
        fi
        ;;
    install)
        if is_reverse_engaged "$REV_OVERRIDE" "$ROOT_DIR" "$REV_FAIL_CLOSED"; then
            log_msg "OEM_INSTALL_REFUSED: reverse_engaged"
            report_prompt_error "13" "Cannot continue" "Shift out of Reverse and into Park before continuing."
            exit 13
        fi
        if ! check_battery_voltage "$VOLT_OVERRIDE" "$ROOT_DIR"; then
            log_msg "OEM_INSTALL_REFUSED: low_battery_voltage"
            report_prompt_error "1" "Battery voltage too low" "Start the engine and try again."
            exit 1
        fi
        if [ "$INSTALL_MODE" = "mzd-boot-confirm" ]; then
            if [ "$TWO_STAGE_DIRECT_READY" -eq 1 ]; then
                # Direct Bone-Stock -> Pure-Stock-3.0.35 Stage 2 entry (`#37 + #38`, 1 kexec,
                # ZERO Linux 7 hop, ZERO USB writes, ZERO car flash writes!).
                if stage_direct_stage2_handoff_and_kexec "confirm-install"; then
                    log_msg "OEM_PROMPT_DONE: action=install mode=stage2-direct status=ok writes=0"
                    exit 0
                else
                    hrc=$?
                    log_msg "OEM_PROMPT_DONE: action=install mode=stage2-direct status=error rc=${hrc} writes=0"
                    report_prompt_error "$hrc" "Could not start installer" "$(describe_carrier_error_message "$hrc")"
                    exit "$hrc"
                fi
            else
                # Legacy non-Two-Stage sticks: jump into standalone Linux 7 `mzd-boot` confirm.
                if stage_confirm_install_handoff_and_kexec; then
                    log_msg "OEM_PROMPT_DONE: action=install mode=mzd-boot-confirm status=ok writes=0"
                    exit 0
                else
                    hrc=$?
                    log_msg "OEM_PROMPT_DONE: action=install mode=mzd-boot-confirm status=error rc=${hrc} writes=0"
                    report_prompt_error "$hrc" "Could not start installer" "$(describe_carrier_error_message "$hrc")"
                    exit "$hrc"
                fi
            fi
        elif [ -n "$BOOTSTRAP_CLI" ] && [ -f "$BOOTSTRAP_CLI" ] && [ ! -L "$BOOTSTRAP_CLI" ]; then
            # Mode-A reversible Live-USB install (zero raw flash writes) + restart into OS.
            set -- "$BOOTSTRAP_CLI" install --upgrade-legacy
            [ "$USE_ROOT" -eq 1 ] && set -- "$@" --root "$ROOT_DIR"
            [ "$NO_REMOUNT" -eq 1 ] && set -- "$@" --no-remount
            if OUT=$(sh "$@" 2>&1); then
                log_msg "$OUT"
                set -- "$BOOTSTRAP_CLI" verify
                [ "$USE_ROOT" -eq 1 ] && set -- "$@" --root "$ROOT_DIR"
                [ "$NO_REMOUNT" -eq 1 ] && set -- "$@" --no-remount
                if VOUT=$(sh "$@" 2>&1); then
                    log_msg "$VOUT"
                    log_msg "OEM_PROMPT_DONE: action=install mode=live-usb status=ok"
                    if [ -n "$STAMP_FILE" ] && [ ! -L "$STAMP_FILE" ]; then
                        printf '%s\n' "install" > "$STAMP_FILE" 2>/dev/null || true
                    fi
                    do_cmu_reboot
                    exit 0
                else
                    vrc=$?
                    log_msg "$VOUT"
                    log_msg "OEM_PROMPT_DONE: action=install mode=live-usb status=verify_failed rc=${vrc}"
                    report_prompt_error "$vrc" "Action did not finish" "Verification failed. Check the USB log and try again."
                    exit "$vrc"
                fi
            else
                irc=$?
                log_msg "$OUT"
                log_msg "OEM_PROMPT_DONE: action=install mode=live-usb status=error rc=${irc}"
                report_prompt_error "$irc" "Action did not finish" "No changes were applied. Check the USB log and try again."
                exit "$irc"
            fi
        else
            log_msg "OEM_INSTALL_ABORT: no_installer_available"
            exit 1
        fi
        ;;
    *)
        log_msg "OEM_PROMPT_ABORT: unexpected_choice=${CHOICE}"
        exit 1
        ;;
esac
