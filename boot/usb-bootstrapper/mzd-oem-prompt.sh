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

# FMVSS 111 Reverse check (returns 0 = Reverse engaged / fail-closed, 1 = NOT in Reverse).
is_reverse_engaged() {
    rev_override="${1:-}"
    rev_root="${2:-/}"
    rev_prefix="${rev_root%/}"
    if [ -n "$rev_override" ]; then
        if [ ! -r "$rev_override" ]; then
            return 0
        fi
        rv=$(head -n 1 "$rev_override" 2>/dev/null | tr -d ' \t\r\n' || true)
        # Stock /sys/class/gpio/Reverse/value is active-low ('0'=Reverse);
        # allow explicit '1'/'true' on gpio43 or override path ending in gpio43/value.
        case "$rev_override" in
            *gpio43/value|*reverse-active)
                case "$rv" in
                    0|false|off) return 1 ;;
                    *) return 0 ;;
                esac
                ;;
            *)
                case "$rv" in
                    1|false|off) return 1 ;;
                    *) return 0 ;;
                esac
                ;;
        esac
    fi
    if [ -r "${rev_prefix}/sys/class/gpio/Reverse/value" ]; then
        rv=$(head -n 1 "${rev_prefix}/sys/class/gpio/Reverse/value" 2>/dev/null | tr -d ' \t\r\n' || true)
        case "$rv" in
            1) return 1 ;;
            *) return 0 ;;
        esac
    fi
    if [ -r "${rev_prefix}/sys/class/gpio/gpio43/value" ]; then
        rv=$(head -n 1 "${rev_prefix}/sys/class/gpio/gpio43/value" 2>/dev/null | tr -d ' \t\r\n' || true)
        case "$rv" in
            0) return 1 ;;
            *) return 0 ;;
        esac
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
        "$code" "$status_txt" "$ctype" "$body"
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

    # Parse query parameters strictly (t, a, m).
    q_tok=""
    q_act=""
    q_mov="0"
    old_ifs="$IFS"
    IFS='&'
    for kv in $query; do
        case "$kv" in
            t=*) q_tok="${kv#t=}" ;;
            a=*) q_act="${kv#a=}" ;;
            m=*) q_mov="${kv#m=}" ;;
        esac
    done
    IFS="$old_ifs"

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
            printf 'HTTP/1.0 200 OK\r\nContent-Type: application/javascript\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n'
            printf 'window.__mzdBootPromptCfg = '
            tr -d '\r\n' < "$h_work/prompt.cfg.json"
            printf ';\n'
            cat "$h_work/mzd-oem-prompt.js"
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
                if [ -z "$u_dir" ] || [ ! -f "$u_dir/cmu-boot.toml" ]; then
                    alive="false"
                fi
            fi
            http_reply 200 "OK" "application/json" "{\"ok\":true,\"alive\":${alive},\"rebooting\":${rebooting}}"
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
            if [ -f "$h_work/ctx.env" ] && [ ! -L "$h_work/ctx.env" ]; then
                while IFS= read -r cl || [ -n "$cl" ]; do
                    case "$cl" in
                        ROOT=*) h_root="${cl#ROOT=}" ;;
                        REV=*) h_rev="${cl#REV=}" ;;
                        VOLT=*) h_volt="${cl#VOLT=}" ;;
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
                    if is_reverse_engaged "$h_rev" "$h_root"; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Cannot start","message":"Shift out of Reverse and try again."}'
                        return 0
                    fi
                    http_reply 200 "OK" "application/json" '{"ok":true,"choice":"try"}'
                    if (set -C; : > "$h_work/choice.lock") 2>/dev/null; then
                        printf '%s\n' "try" > "$h_work/choice.tmp" && mv "$h_work/choice.tmp" "$h_work/choice" 2>/dev/null || true
                    fi
                    ;;
                install)
                    if [ "$q_mov" != "0" ]; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Vehicle must be parked","message":"Stop the car and shift into Park before installing."}'
                        return 0
                    fi
                    if is_reverse_engaged "$h_rev" "$h_root"; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Cannot install","message":"Shift out of Reverse and into Park before installing."}'
                        return 0
                    fi
                    if ! check_battery_voltage "$h_volt" "$h_root"; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Battery voltage too low","message":"Start the engine and try again."}'
                        return 0
                    fi
                    http_reply 200 "OK" "application/json" '{"ok":true,"choice":"install"}'
                    if (set -C; : > "$h_work/choice.lock") 2>/dev/null; then
                        printf '%s\n' "install" > "$h_work/choice.tmp" && mv "$h_work/choice.tmp" "$h_work/choice" 2>/dev/null || true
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
OWN_WORK_DIR=1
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
            OWN_WORK_DIR=0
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
    MOCK_CHOICE=""
    MOCK_MOVING="0"
    REBOOT_CMD=""
    OPERA_WAIT_S=30
else
    DBUS_SEND_BIN="${MZD_OEM_DBUS_SEND:-}"
    DBUS_SOCKET="${MZD_OEM_DBUS_SOCKET:-${ROOT_PREFIX}/tmp/dbus_hmi_socket}"
    TCPSVD_BIN="${MZD_OEM_TCPSVD:-}"
    TCPSVD_IS_BB=0
    REV_OVERRIDE="${MZD_OEM_REVERSE_GPIO:-}"
    VOLT_OVERRIDE="${MZD_OEM_VOLTAGE_FILE:-}"
    FFX00_DEV="${MZD_OEM_FFX00_TARGET:-}"
    BOOT1_DEV="${MZD_OEM_BOOT1_TARGET:-}"
    MOCK_CHOICE="${MZD_OEM_MOCK_CHOICE:-}"
    MOCK_MOVING="${MZD_OEM_MOCK_MOVING:-0}"
    REBOOT_CMD="${MZD_USB_REBOOT_CMD:-}"
    OPERA_WAIT_S="${MZD_OEM_OPERA_WAIT_S:-0}"
fi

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
    OWN_WORK_DIR=1
else
    if [ ! -d "$WORK_DIR" ] || [ -L "$WORK_DIR" ]; then
        echo "OEM_PROMPT_ABORT: invalid --work-dir" >&2
        exit 1
    fi
fi

LOG_FILE="${USB_DIR}/mzd-bootstrap-install.log"
RAM_LOG="${WORK_DIR}/oem-prompt.log"
: > "$RAM_LOG" 2>/dev/null || true
TCPSVD_PID=""

log_msg() {
    printf '%s\n' "$1"
    if [ -n "$RAM_LOG" ] && [ ! -L "$RAM_LOG" ]; then
        printf '%s\n' "$1" >> "$RAM_LOG" 2>/dev/null || true
    fi
}

flush_usb_log() {
    [ -n "$RAM_LOG" ] && [ -s "$RAM_LOG" ] && [ ! -L "$RAM_LOG" ] || return 0
    [ -d "$USB_DIR" ] && [ ! -L "$USB_DIR" ] || return 0
    [ ! -L "$LOG_FILE" ] && [ ! -d "$LOG_FILE" ] || return 0

    usb_remounted=0
    usb_is_ro=0
    if [ "$USE_ROOT" -eq 0 ] && [ "$NO_REMOUNT" -eq 0 ] && [ -r /proc/mounts ]; then
        case "$USB_DIR" in
            /tmp/mnt/sd[a-d]1)
                usb_opts=$(awk -v mp="$USB_DIR" '$2 == mp { opts = $4 } END { print opts }' /proc/mounts 2>/dev/null || true)
                case ",$usb_opts," in
                    *,ro,*) usb_is_ro=1 ;;
                esac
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
    : > "$RAM_LOG" 2>/dev/null || true
}

cleanup_prompt() {
    trap '' EXIT TERM INT HUP
    : > "$WORK_DIR/closed" 2>/dev/null || true
    if [ -n "$TCPSVD_PID" ]; then
        kill "$TCPSVD_PID" 2>/dev/null || true
        wait "$TCPSVD_PID" 2>/dev/null || true
        TCPSVD_PID=""
    fi
    flush_usb_log
    if [ -n "$WORK_DIR" ]; then
        rm -rf "$WORK_DIR" 2>/dev/null || true
    fi
    if [ -n "$LOCK_DIR" ]; then
        rm -f "$LOCK_DIR/run.log" 2>/dev/null || true
        rmdir "$LOCK_DIR" 2>/dev/null || true
    fi
}
trap cleanup_prompt EXIT TERM INT HUP

# ---------------------------------------------------------------------------
# 1. Verify cmu-boot.toml & USB OS bundle fail-closed BEFORE showing any UI
# ---------------------------------------------------------------------------
MANIFEST_FILE="${USB_DIR}/cmu-boot.toml"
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

# Parse top-level `name`, optional `version`, `kernel`, `dtb`, `initramfs`, `cmdline` from cmu-boot.toml.
parse_toml_top_string() {
    key="$1"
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
    ' "$MANIFEST_FILE" 2>/dev/null || true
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

RAW_NAME=$(parse_toml_top_string "name")
RAW_VER=$(parse_toml_top_string "version")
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

KERNEL_REL=$(parse_toml_top_string "kernel")
DTB_REL=$(parse_toml_top_string "dtb")
INITRAMFS_REL=$(parse_toml_top_string "initramfs")
CMDLINE_VAL=$(parse_toml_top_string "cmdline")
log_msg "OEM_BUNDLE_LABEL: ${OS_LABEL}"

# Locate optional static ARMv7 musl `option-a2-ffx00` for Fast-Boot Split-TOOB install.
OPTION_A2_SRC=""
if [ -f "${USB_DIR}/option-a2-ffx00" ] && [ ! -L "${USB_DIR}/option-a2-ffx00" ]; then
    OPTION_A2_SRC="${USB_DIR}/option-a2-ffx00"
elif [ -f "${USB_DIR}/boot/option-a2-ffx00" ] && [ ! -L "${USB_DIR}/boot/option-a2-ffx00" ]; then
    OPTION_A2_SRC="${USB_DIR}/boot/option-a2-ffx00"
fi

ALLOW_INSTALL_JS="false"
if [ -n "$OPTION_A2_SRC" ] && [ -n "$FFX00_DEV" ] && [ -e "$FFX00_DEV" ]; then
    ALLOW_INSTALL_JS="true"
elif [ -n "$BOOTSTRAP_CLI" ] && [ -f "$BOOTSTRAP_CLI" ] && [ ! -L "$BOOTSTRAP_CLI" ]; then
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
EOF

if [ ! -f "$PROMPT_JS" ] || [ -L "$PROMPT_JS" ]; then
    log_msg "OEM_PROMPT_ABORT: missing_prompt_js"
    exit 1
fi
if [ "$PROMPT_JS" != "$WORK_DIR/mzd-oem-prompt.js" ]; then
    cp -f "$PROMPT_JS" "$WORK_DIR/mzd-oem-prompt.js"
fi

OS_LABEL_JSON=$(json_escape "$OS_LABEL")
printf '{"token":"%s","port":%s,"osName":"%s","allowInstall":%s}\n' \
    "$TOKEN" "$PORT" "$OS_LABEL_JSON" "$ALLOW_INSTALL_JS" > "$WORK_DIR/prompt.cfg.json"

# ---------------------------------------------------------------------------
# 3. Deliver Opera Dialog3Ctrl prompt & wait for choice (`cancel`|`try`|`install`)
# ---------------------------------------------------------------------------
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

    JS_NAV="javascript:void(setTimeout(function(){var old=document.getElementById('mzd-boot-oem-prompt');if(old&&old.parentNode)old.parentNode.removeChild(old);var s=document.createElement('script');s.id='mzd-boot-oem-prompt';s.src='http://127.0.0.1:${PORT}/prompt.js?t=${TOKEN}';(document.head||document.body).appendChild(s);},0))"
    if ! "$DBUS_SEND_BIN" --address="unix:path=${DBUS_SOCKET}" --type=method_call \
        --print-reply --reply-timeout=3000 --dest=com.jci.OPERA_IHU_PRIMARY \
        /com/jci/OPERA_IHU_PRIMARY com.jci.opera_IHU_PRIMARY.Navigate \
        "string:${JS_NAV}" >/dev/null 2>&1; then
        log_msg "OEM_PROMPT_ABORT: opera_navigate_failed"
        exit 0
    fi
    log_msg "OEM_PROMPT_SHOWN: label=${OS_LABEL} port=${PORT}"

    elapsed=0
    while [ "$elapsed" -lt "$WAIT_TIMEOUT_S" ]; do
        if [ -f "$WORK_DIR/choice" ] && [ ! -L "$WORK_DIR/choice" ]; then
            CHOICE=$(head -n 1 "$WORK_DIR/choice" 2>/dev/null | tr -d '\r\n' || true)
            break
        fi
        if [ ! -f "$MANIFEST_FILE" ]; then
            log_msg "OEM_PROMPT_CLOSED: usb_unplugged"
            CHOICE="cancel"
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
    elif [ -n "$REBOOT_CMD" ] && [ -x "$REBOOT_CMD" ] && [ ! -L "$REBOOT_CMD" ]; then
        "$REBOOT_CMD" >/dev/null 2>&1 || true
    fi
}

save_usb_factory_backup() {
    src_bin="$1"
    dst_bin="${USB_DIR}/factory-sector0.bin"
    if [ -e "$dst_bin" ] || [ -L "$dst_bin" ]; then
        return 0
    fi
    usb_rw=0
    if [ "$USE_ROOT" -eq 0 ] && [ "$NO_REMOUNT" -eq 0 ] && [ -r /proc/mounts ]; then
        case "$USB_DIR" in
            /tmp/mnt/sd[a-d]1)
                opts=$(awk -v mp="$USB_DIR" '$2 == mp { o = $4 } END { print o }' /proc/mounts 2>/dev/null || true)
                case ",$opts," in
                    *,ro,*)
                        if mount -o remount,rw "$USB_DIR" 2>/dev/null; then
                            usb_rw=1
                        fi
                        ;;
                esac
                ;;
        esac
    fi
    cp -f "$src_bin" "$dst_bin" 2>/dev/null || true
    [ "$USE_ROOT" -eq 0 ] && sync 2>/dev/null || true
    if [ "$usb_rw" -eq 1 ]; then
        mount -o remount,ro "$USB_DIR" 2>/dev/null || true
    fi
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
        if is_reverse_engaged "$REV_OVERRIDE" "$ROOT_DIR"; then
            log_msg "OEM_TRY_REFUSED: reverse_engaged"
            exit 13
        fi
        log_msg "OEM_TRY_EXEC: mzd-carrier boot --boot-dir ${USB_DIR}"
        : > "$WORK_DIR/rebooting" 2>/dev/null || true
        flush_usb_log
        if "$WORK_DIR/mzd-carrier" boot --boot-dir "$USB_DIR"; then
            log_msg "OEM_PROMPT_DONE: action=try status=ok writes=0"
            exit 0
        else
            trc=$?
            log_msg "OEM_PROMPT_DONE: action=try status=error rc=${trc} writes=0"
            exit "$trc"
        fi
        ;;
    install)
        if is_reverse_engaged "$REV_OVERRIDE" "$ROOT_DIR"; then
            log_msg "OEM_INSTALL_REFUSED: reverse_engaged"
            exit 13
        fi
        if ! check_battery_voltage "$VOLT_OVERRIDE" "$ROOT_DIR"; then
            log_msg "OEM_INSTALL_REFUSED: low_battery_voltage"
            exit 1
        fi
        if [ -n "$OPTION_A2_SRC" ] && [ -n "$FFX00_DEV" ] && [ -e "$FFX00_DEV" ]; then
            # Fast-Boot Split-TOOB atomic install via staged option-a2-ffx00 (writes MZF1 +
            # mandatory embedded Stock 3.0.35 + SHA-256 readback verify).
            a2_sz=$(file_size_bytes "$OPTION_A2_SRC")
            case "$a2_sz" in
                ""|*[!0-9]*) log_msg "OEM_INSTALL_ABORT: unreadable_option_a2"; exit 1 ;;
            esac
            if [ "$a2_sz" -le 0 ] || [ "$a2_sz" -gt 4194304 ]; then
                log_msg "OEM_INSTALL_ABORT: invalid_option_a2_size=$a2_sz"
                exit 1
            fi
            cp -f "$OPTION_A2_SRC" "$WORK_DIR/option-a2-ffx00"
            chmod 700 "$WORK_DIR/option-a2-ffx00"

            if ! INSP_OUT=$("$WORK_DIR/option-a2-ffx00" inspect --target "$FFX00_DEV" 2>&1); then
                log_msg "OEM_INSTALL_ABORT: inspect_failed"
                log_msg "$INSP_OUT"
                exit 1
            fi
            set -- "$WORK_DIR/option-a2-ffx00" preflight --target "$FFX00_DEV" --allow-upgrade
            if [ -n "$BOOT1_DEV" ] && [ -e "$BOOT1_DEV" ]; then
                set -- "$@" --boot1 "$BOOT1_DEV"
            fi
            if ! PRE_OUT=$("$@" 2>&1); then
                log_msg "OEM_INSTALL_ABORT: preflight_failed"
                log_msg "$PRE_OUT"
                exit 1
            fi
            log_msg "OEM_INSTALL_PREFLIGHT: PASS"

            # Factory Sector-0 backup:
            # 1) Reuse valid 512 B USB backup if present.
            # 2) Else if inspect proves Sector 0 is pure factory Stock (all entries end_excl <= 7789),
            #    capture 512 B RO from ffx00 and save a USB backup copy.
            # 3) Else if boot1 carries a valid MZF1 anchor (0x00400 or 0x00C00), extract its 512 B
            #    factory Sector 0 (verified by option-a2-ffx00 before any write!).
            FACTORY_S0="$WORK_DIR/factory-sector0.bin"
            if [ -f "${USB_DIR}/factory-sector0.bin" ] && [ ! -L "${USB_DIR}/factory-sector0.bin" ] \
                && [ "$(file_size_bytes "${USB_DIR}/factory-sector0.bin")" = "512" ]; then
                cp -f "${USB_DIR}/factory-sector0.bin" "$FACTORY_S0"
                log_msg "OEM_FACTORY_BACKUP: reused_usb_backup"
            elif printf '%s\n' "$INSP_OUT" | awk '
                /end_excl=/ {
                    has_e = 1
                    s = $0
                    sub(/.*end_excl=/, "", s)
                    sub(/[^0-9].*/, "", s)
                    if (s == "" || (s + 0) > 7789) bad = 1
                }
                END { exit((has_e && !bad) ? 0 : 1) }
            '; then
                dd if="$FFX00_DEV" of="$FACTORY_S0" bs=512 count=1 2>/dev/null
                s0_magic=$(dd if="$FACTORY_S0" bs=4 count=1 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
                if [ "$s0_magic" != "544f4f42" ]; then
                    log_msg "OEM_INSTALL_ABORT: invalid_factory_sector0_magic=${s0_magic}"
                    exit 1
                fi
                save_usb_factory_backup "$FACTORY_S0"
                log_msg "OEM_FACTORY_BACKUP: captured_512b"
            elif [ -n "$BOOT1_DEV" ] && [ -e "$BOOT1_DEV" ]; then
                # Extract from MZF1 Slot A (offset 1024, payload at +80) or Slot B (offset 3072, +80)
                mzf_ok=0
                for slot_off in 1024 3072; do
                    m_magic=$(dd if="$BOOT1_DEV" bs=1 skip="$slot_off" count=4 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
                    if [ "$m_magic" = "4d5a4631" ]; then
                        dd if="$BOOT1_DEV" of="$FACTORY_S0" bs=1 skip="$((slot_off + 80))" count=512 2>/dev/null
                        s0_magic=$(dd if="$FACTORY_S0" bs=4 count=1 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
                        if [ "$s0_magic" = "544f4f42" ]; then
                            mzf_ok=1
                            break
                        fi
                    fi
                done
                if [ "$mzf_ok" -ne 1 ]; then
                    log_msg "OEM_INSTALL_ABORT: no_factory_sector0_backup_available"
                    exit 1
                fi
                save_usb_factory_backup "$FACTORY_S0"
                log_msg "OEM_FACTORY_BACKUP: recovered_from_mzf1"
            else
                log_msg "OEM_INSTALL_ABORT: no_factory_sector0_backup_available"
                exit 1
            fi

            case "$KERNEL_REL" in
                ""|/*|*..*) log_msg "OEM_INSTALL_ABORT: invalid_kernel_path"; exit 1 ;;
            esac
            case "$DTB_REL" in
                ""|/*|*..*) log_msg "OEM_INSTALL_ABORT: invalid_dtb_path"; exit 1 ;;
            esac
            if [ -n "$INITRAMFS_REL" ]; then
                case "$INITRAMFS_REL" in
                    /*|*..*) log_msg "OEM_INSTALL_ABORT: invalid_initramfs_path"; exit 1 ;;
                esac
            fi
            K_SRC="${USB_DIR}/${KERNEL_REL}"
            D_SRC="${USB_DIR}/${DTB_REL}"
            if [ ! -f "$K_SRC" ] || [ -L "$K_SRC" ] || [ ! -f "$D_SRC" ] || [ -L "$D_SRC" ]; then
                log_msg "OEM_INSTALL_ABORT: missing_or_symlinked_kernel_or_dtb"
                exit 1
            fi
            INSTALL_KERNEL="$WORK_DIR/install-zImage.dtb"
            if ! prepare_install_kernel_dtb "$K_SRC" "$D_SRC" "$INSTALL_KERNEL"; then
                log_msg "OEM_INSTALL_ABORT: kernel_dtb_splice_failed"
                exit 1
            fi
            K_SHA=$(compute_sha256 "$INSTALL_KERNEL") || { log_msg "OEM_INSTALL_ABORT: sha256_failed"; exit 1; }

            ACTION_ENV="$WORK_DIR/action.env"
            cat > "$ACTION_ENV" << EOF
GL_FH_ACTION=update
GL_FH_FACTORY_SECTOR0=${FACTORY_S0}
GL_FH_KERNEL_PATH=${INSTALL_KERNEL}
GL_FH_KERNEL_SHA256=${K_SHA}
GL_FH_EMBED_STOCK=1
GL_FH_OS_NAME=${OS_LABEL}
EOF
            if [ -n "$CMDLINE_VAL" ]; then
                printf 'GL_FH_CMDLINE=%s\n' "$CMDLINE_VAL" >> "$ACTION_ENV"
            fi
            if [ -n "$BOOT1_DEV" ] && [ -e "$BOOT1_DEV" ]; then
                printf 'GL_FH_BOOT1_PATH=%s\n' "$BOOT1_DEV" >> "$ACTION_ENV"
            fi
            if [ -n "$INITRAMFS_REL" ]; then
                IR_SRC="${USB_DIR}/${INITRAMFS_REL}"
                if [ ! -f "$IR_SRC" ] || [ -L "$IR_SRC" ]; then
                    log_msg "OEM_INSTALL_ABORT: missing_or_symlinked_initramfs"
                    exit 1
                fi
                IR_SHA=$(compute_sha256 "$IR_SRC") || { log_msg "OEM_INSTALL_ABORT: ir_sha256_failed"; exit 1; }
                printf 'GL_FH_INITRAMFS_PATH=%s\n' "$IR_SRC" >> "$ACTION_ENV"
                printf 'GL_FH_INITRAMFS_SHA256=%s\n' "$IR_SHA" >> "$ACTION_ENV"
            fi

            set -- "$WORK_DIR/option-a2-ffx00" flash-helper-exec --target "$FFX00_DEV" --action-env "$ACTION_ENV"
            if [ "$USE_ROOT" -eq 1 ]; then
                set -- "$@" --allow-regular-file
            else
                set -- "$@" --i-have-human-signoff-and-backup --confirm-device-size 22908928
            fi
            if INST_OUT=$("$@" 2>&1); then
                log_msg "$INST_OUT"
                log_msg "OEM_PROMPT_DONE: action=install mode=split-toob status=ok"
                if [ -n "$STAMP_FILE" ] && [ ! -L "$STAMP_FILE" ]; then
                    printf '%s\n' "install" > "$STAMP_FILE" 2>/dev/null || true
                fi
                do_cmu_reboot
                exit 0
            else
                irc=$?
                log_msg "$INST_OUT"
                log_msg "OEM_PROMPT_DONE: action=install mode=split-toob status=error rc=${irc}"
                exit "$irc"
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
                    exit "$vrc"
                fi
            else
                irc=$?
                log_msg "$OUT"
                log_msg "OEM_PROMPT_DONE: action=install mode=live-usb status=error rc=${irc}"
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
