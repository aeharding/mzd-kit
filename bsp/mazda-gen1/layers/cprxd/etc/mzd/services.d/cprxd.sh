#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Reference declarative mzd-pack sidecar service hook for optional `cprxd` layer.
#
# Installed into `/etc/mzd/services.d/cprxd.sh` ONLY when a Guest composes the optional
# `cprxd` sidecar layer via `mzd-pack` (NEVER bundled inside `mzd-kit-base`).
#
# Fork A / Fork B invariants:
# - Quarantines `cprxd` sockets inside `/run/cprxd` (`0750`, `CPRX_RUN_DIR=/run/cprxd`) so
#   `/run/mzd` remains 100% pure zero-JSON Layer-1 binary C-ABI (`0750 root:mzd`).
# - Persists CarPlay HAP pairings (`homekit.bin`) and fast-reconnect cache (`bt-last.txt`)
#   strictly inside the vaulted CarPlay directory `/var/lib/greenlight/carplay` (`0700`,
#   matching `init`, `mzd-carrier`, and `mzd-persist`), migrating any legacy `/var/lib/mzd/cprxd`
#   files on upgrade rather than writing fresh pairings to unpersisted RAM.
# - Synchronizes `cprxd`'s AirPlay `/info` & BlueZ friendly name (`CPRX_NAME` / `--name` /
#   `CPRX_BT_ALIAS`) with `mzdd`'s canonical `/run/mzd-init/bt-name` export (single source of truth).
# - Feeds raw H.264 directly into Layer-1 `mzd-vpu` via `--vpu-sock /run/mzd/vpu-stream.sock`.
# - Passes `--bt-coex-path=none` so Layer-1 `mzdd` remains sole writer of `wl12xx/bt_coex_state`.
# - Leaves `CPRX_BOSE_SPLIT` (`bose_nav_split`) at `cprxd`'s safe default `false` (opt-in only).

CPRX_ROOT="${CPRX_ROOT:-}"
case "$CPRX_ROOT" in
    *".."*)
        printf 'CPRXD_FATAL: refusing CPRX_ROOT containing traversal: %s\n' "$CPRX_ROOT" >&2 || true
        exit 1
        ;;
esac

CPRXD_LOG="${CPRX_ROOT}/tmp/cprxd.log"

cprxd_log() {
    printf '%s\n' "$1" >&2 || true
    if [ -d "${CPRX_ROOT}/tmp" ] && [ ! -L "${CPRX_ROOT}/tmp" ] && [ ! -L "$CPRXD_LOG" ]; then
        printf '%s\n' "$1" >> "$CPRXD_LOG" 2>/dev/null || true
    fi
}

cprxd_fatal() {
    cprxd_log "CPRXD_FATAL: $1"
    exit 1
}

# Sanitize a single-line BT alias: first non-empty trimmed line, strip ASCII control chars,
# collapse runs of spaces/tabs, bounded to <= 64 bytes.
cprxd_sanitize_single_line() {
    printf '%s\n' "$1" | LC_ALL=C tr -d '\000-\010\013-\037\177' | LC_ALL=C awk '
        {
            s = $0
            gsub(/[ \t]+/, " ", s)
            sub(/^ /, "", s)
            sub(/ $/, "", s)
            if (s != "") {
                if (length(s) > 64) {
                    s = substr(s, 1, 64)
                    sub(/ +$/, "", s)
                }
                if (s != "") {
                    print s
                    exit
                }
            }
        }
    '
}

# Read a regular non-symlink file and return its sanitized first non-empty line.
cprxd_read_regular_single_line() {
    _f="$1"
    [ -f "$_f" ] && [ ! -L "$_f" ] && [ -r "$_f" ] || return 1
    _raw=$(cprxd_sanitize_single_line "$(head -n 8 "$_f" 2>/dev/null || true)")
    [ -n "$_raw" ] || return 1
    printf '%s\n' "$_raw"
}

# Resolve canonical BT / AirPlay friendly alias using `mzdd`'s single source of truth:
#   1. env `MZD_BT_NAME`
#   2. `/run/mzd-init/bt-name` (exported atomically by `mzdd` before binding `/run/mzd/state.shm`)
#   3. `/etc/mzd/bt-name` (explicit override when `mzdd` is disabled)
#   4. Fallback: `"Mazda Connect"`
resolve_cprx_bt_alias() {
    _run_init="${1:-${MZD_INIT_RUN_DIR:-${CPRX_ROOT}/run/mzd-init}}"
    _etc_mzd="${2:-${CPRX_ROOT}/etc/mzd}"

    if [ -n "${MZD_BT_NAME:-}" ]; then
        _cand=$(cprxd_sanitize_single_line "$MZD_BT_NAME")
        if [ -n "$_cand" ]; then
            printf '%s\n' "$_cand"
            return 0
        fi
    fi

    if _cand=$(cprxd_read_regular_single_line "${_run_init}/bt-name"); then
        printf '%s\n' "$_cand"
        return 0
    fi

    if _cand=$(cprxd_read_regular_single_line "${_etc_mzd}/bt-name"); then
        printf '%s\n' "$_cand"
        return 0
    fi

    printf '%s\n' "Mazda Connect"
    return 0
}

# Support unit-testing pure helper functions without launching `cprxd`.
if [ "${CPRXD_SOURCE_ONLY:-0}" = "1" ]; then
    return 0 2>/dev/null || exit 0
fi

INIT_DIR="${MZD_INIT_DIR:-/etc/mzd/init}"
if [ -L "$INIT_DIR/lib-runtime.sh" ] || [ ! -r "$INIT_DIR/lib-runtime.sh" ]; then
    cprxd_fatal "missing or symlinked runtime library: $INIT_DIR/lib-runtime.sh"
fi
# shellcheck source=bsp/mazda-gen1/init/lib-runtime.sh
. "$INIT_DIR/lib-runtime.sh"

# Fail loudly if `cprxd` binary is missing, non-executable, or a symlink.
CPRXD_BIN=""
if [ -L "${CPRX_ROOT}/usr/bin/cprxd" ]; then
    cprxd_fatal "refusing symlinked cprxd binary: ${CPRX_ROOT}/usr/bin/cprxd"
elif [ -f "${CPRX_ROOT}/usr/bin/cprxd" ] && [ -x "${CPRX_ROOT}/usr/bin/cprxd" ]; then
    CPRXD_BIN="${CPRX_ROOT}/usr/bin/cprxd"
elif [ -L "${CPRX_ROOT}/bin/cprxd" ]; then
    cprxd_fatal "refusing symlinked cprxd binary: ${CPRX_ROOT}/bin/cprxd"
elif [ -f "${CPRX_ROOT}/bin/cprxd" ] && [ -x "${CPRX_ROOT}/bin/cprxd" ]; then
    CPRXD_BIN="${CPRX_ROOT}/bin/cprxd"
else
    cprxd_fatal "cprxd binary missing or not executable (${CPRX_ROOT}/usr/bin/cprxd, ${CPRX_ROOT}/bin/cprxd)"
fi

if [ -L "$INIT_DIR/supervise.sh" ] || [ ! -f "$INIT_DIR/supervise.sh" ] || [ ! -x "$INIT_DIR/supervise.sh" ]; then
    cprxd_fatal "missing, non-executable, or symlinked supervisor: $INIT_DIR/supervise.sh"
fi

# Quarantine `cprxd` sockets inside `/run/cprxd` (fail closed on symlinks).
RUN_DIR="${CPRX_ROOT}/run/cprxd"
if [ -L "${CPRX_ROOT}/run" ] || [ -L "$RUN_DIR" ] || { [ -e "$RUN_DIR" ] && [ ! -d "$RUN_DIR" ]; }; then
    cprxd_fatal "refusing symlinked or non-directory socket dir: $RUN_DIR"
fi
if ! mkdir -p "$RUN_DIR"; then
    cprxd_fatal "failed to create socket dir: $RUN_DIR"
fi
if ! chmod 750 "$RUN_DIR"; then
    cprxd_log "CPRXD_WARN: failed to chmod 750 $RUN_DIR"
fi

# Always store CarPlay HAP pairings (`homekit.bin`) and fast-reconnect cache (`bt-last.txt`)
# inside the vaulted CarPlay state directory `/var/lib/greenlight/carplay` (NEVER unpersisted
# `/var/lib/mzd/cprxd`), rejecting any symlinks along the vault path fail-closed.
STATE_DIR="${CPRX_ROOT}/var/lib/greenlight/carplay"
if [ -L "${CPRX_ROOT}/var" ] || [ -L "${CPRX_ROOT}/var/lib" ] || [ -L "${CPRX_ROOT}/var/lib/greenlight" ] \
    || [ -L "$STATE_DIR" ] || { [ -e "$STATE_DIR" ] && [ ! -d "$STATE_DIR" ]; }; then
    cprxd_fatal "refusing symlinked or non-directory vaulted CarPlay dir: $STATE_DIR"
fi
if ! mkdir -p "$STATE_DIR"; then
    cprxd_fatal "failed to create vaulted CarPlay dir: $STATE_DIR"
fi
if ! chmod 700 "$STATE_DIR"; then
    cprxd_fatal "failed to chmod 700 vaulted CarPlay dir: $STATE_DIR"
fi
if [ -L "$STATE_DIR/homekit.bin" ] || [ -L "$STATE_DIR/bt-last.txt" ] \
    || { [ -e "$STATE_DIR/homekit.bin" ] && [ ! -f "$STATE_DIR/homekit.bin" ]; } \
    || { [ -e "$STATE_DIR/bt-last.txt" ] && [ ! -f "$STATE_DIR/bt-last.txt" ]; }; then
    cprxd_fatal "refusing symlinked or non-regular state file inside $STATE_DIR"
fi

# One-way upgrade migration: if a pre-fix install left non-empty regular files in legacy
# `/var/lib/mzd/cprxd` and the vaulted file is absent/empty, migrate atomically (`0600`).
LEGACY_STATE_DIR="${CPRX_ROOT}/var/lib/mzd/cprxd"
if [ -d "$LEGACY_STATE_DIR" ] && [ ! -L "$LEGACY_STATE_DIR" ]; then
    if [ ! -s "$STATE_DIR/homekit.bin" ] \
        && [ -f "$LEGACY_STATE_DIR/homekit.bin" ] \
        && [ ! -L "$LEGACY_STATE_DIR/homekit.bin" ] \
        && [ -s "$LEGACY_STATE_DIR/homekit.bin" ]; then
        _mig_tmp="$STATE_DIR/homekit.bin.mig.$$"
        if ( umask 077 && cp "$LEGACY_STATE_DIR/homekit.bin" "$_mig_tmp" && chmod 600 "$_mig_tmp" && mv -f "$_mig_tmp" "$STATE_DIR/homekit.bin" ); then
            cprxd_log "CPRXD_VAULT_MIGRATE: migrated legacy homekit.bin -> $STATE_DIR/homekit.bin"
        else
            rm -f "$_mig_tmp" 2>/dev/null || true
            cprxd_fatal "failed to migrate legacy homekit.bin into $STATE_DIR"
        fi
    fi
    if [ ! -s "$STATE_DIR/bt-last.txt" ] \
        && [ -f "$LEGACY_STATE_DIR/bt-last.txt" ] \
        && [ ! -L "$LEGACY_STATE_DIR/bt-last.txt" ] \
        && [ -s "$LEGACY_STATE_DIR/bt-last.txt" ]; then
        _leg_bt=$(head -n 1 "$LEGACY_STATE_DIR/bt-last.txt" 2>/dev/null | tr -d '\r\n ')
        if [ -n "$_leg_bt" ] && validate_bt_mac "$_leg_bt"; then
            _bt_tmp="$STATE_DIR/bt-last.txt.mig.$$"
            if ( umask 077 && printf '%s\n' "$_leg_bt" > "$_bt_tmp" && chmod 600 "$_bt_tmp" && mv -f "$_bt_tmp" "$STATE_DIR/bt-last.txt" ); then
                cprxd_log "CPRXD_VAULT_MIGRATE: migrated legacy bt-last.txt -> $STATE_DIR/bt-last.txt"
            else
                rm -f "$_bt_tmp" 2>/dev/null || true
                cprxd_log "CPRXD_WARN: failed to migrate legacy bt-last.txt into $STATE_DIR"
            fi
        fi
    fi
fi

# Seed BT fast-reconnect cache in the vaulted CarPlay dir if absent.
BLUEZ_DIR="${CPRX_ROOT}/var/lib/bluetooth"
if [ ! -s "$STATE_DIR/bt-last.txt" ]; then
    last_bt=$(find_last_paired_bt_mac "" "$BLUEZ_DIR" 2>/dev/null || true)
    if [ -n "$last_bt" ] && validate_bt_mac "$last_bt"; then
        _seed_tmp="$STATE_DIR/bt-last.txt.seed.$$"
        if ! ( umask 077 && printf '%s\n' "$last_bt" > "$_seed_tmp" && chmod 600 "$_seed_tmp" && mv -f "$_seed_tmp" "$STATE_DIR/bt-last.txt" ); then
            rm -f "$_seed_tmp" 2>/dev/null || true
            cprxd_log "CPRXD_WARN: failed to seed $STATE_DIR/bt-last.txt"
        fi
    fi
fi

# Bounded <= 3.0 s wait for wlan0 MAC (10 ms poll)
WLAN_ADDR_PATH="${CPRX_ROOT}/sys/class/net/wlan0/address"
WLAN_WAIT_TICKS="${CPRX_WLAN_WAIT_TICKS:-300}"
cp_bssid=""
b_i=0
while [ "$b_i" -lt "$WLAN_WAIT_TICKS" ]; do
    if [ -r "$WLAN_ADDR_PATH" ]; then
        cand_bssid=$(tr -d '\r\n ' < "$WLAN_ADDR_PATH" 2>/dev/null || true)
        if [ -n "$cand_bssid" ] && validate_bt_mac "$cand_bssid"; then
            cp_bssid="$cand_bssid"
            break
        fi
    fi
    usleep 10000 2>/dev/null || sleep 1
    b_i=$((b_i + 1))
done

cp_bt_mac=$(find_expected_bt_adapter_mac "$BLUEZ_DIR" "$WLAN_ADDR_PATH" 2>/dev/null || true)
validate_bt_mac "$cp_bt_mac" || cp_bt_mac=""

cp_channel="11"
cp_channel_src="default"
WIFI_CH_PATH="${CPRX_ROOT}/run/mzd-init/wifi-channel"
HOSTAPD_CONF_PATH="${CPRX_ROOT}/tmp/hostapd.conf"
if [ -n "${CPRX_WIFI_CH_WAIT_TICKS:-}" ]; then
    WIFI_CH_WAIT_TICKS="$CPRX_WIFI_CH_WAIT_TICKS"
elif [ -n "${CPRX_WLAN_WAIT_TICKS:-}" ]; then
    WIFI_CH_WAIT_TICKS="$CPRX_WLAN_WAIT_TICKS"
else
    # Cover worst-case 2x 3 s WIFI_AUTO_CHANNEL scan retries before falling back.
    WIFI_CH_WAIT_TICKS="700"
fi
ch_i=0
while [ "$ch_i" -lt "$WIFI_CH_WAIT_TICKS" ]; do
    if [ -f "$WIFI_CH_PATH" ] && [ ! -L "$WIFI_CH_PATH" ] && [ -r "$WIFI_CH_PATH" ]; then
        cand_ch=$(head -n 1 "$WIFI_CH_PATH" 2>/dev/null | tr -d '\r\n ')
        case "$cand_ch" in
            1|6|11)
                cp_channel="$cand_ch"
                cp_channel_src="wifi-channel"
                break
                ;;
        esac
    fi
    if [ -f "$HOSTAPD_CONF_PATH" ] && [ ! -L "$HOSTAPD_CONF_PATH" ] && [ -r "$HOSTAPD_CONF_PATH" ]; then
        cand_ch=$(awk -F= '/^channel=[0-9]+$/ { print $2; exit }' "$HOSTAPD_CONF_PATH" 2>/dev/null | tr -d '\r\n ')
        case "$cand_ch" in
            1|6|11)
                cp_channel="$cand_ch"
                cp_channel_src="hostapd.conf"
                break
                ;;
        esac
    fi
    usleep 10000 2>/dev/null || sleep 1
    ch_i=$((ch_i + 1))
done

cp_psk=$(ensure_atomic_wifi_psk "${CPRX_ROOT}/run/mzd-init/wifi-psk" "" "${CPRX_ROOT}/run/mzd-init/wifi-psk.lock" 2>/dev/null || true)
cp_ssid=""
for ssid_file in "${CPRX_ROOT}/tmp/mzd-wifi-ssid" "${CPRX_ROOT}/etc/mzd/wifi-ssid"; do
    if [ -f "$ssid_file" ] && [ ! -L "$ssid_file" ] && [ -r "$ssid_file" ]; then
        cand_ssid=$(head -n 1 "$ssid_file" 2>/dev/null | tr -d '\r\n')
        if [ -n "$cand_ssid" ]; then
            cp_ssid="$cand_ssid"
            break
        fi
    fi
done
[ -n "$cp_ssid" ] || cp_ssid="MZD-AP"

cp_bt_alias=$(resolve_cprx_bt_alias "${CPRX_ROOT}/run/mzd-init" "${CPRX_ROOT}/etc/mzd")
[ -n "$cp_bt_alias" ] || cp_bt_alias="Mazda Connect"

if [ -z "$CPRX_ROOT" ]; then
    export CPRX_RUN_DIR=/run/cprxd
    export CPRX_CONTROL_SOCK=/run/cprxd/control.sock
    export CPRX_HID_SOCK=/run/cprxd/hid.sock
else
    export CPRX_RUN_DIR="$RUN_DIR"
    export CPRX_CONTROL_SOCK="$RUN_DIR/control.sock"
    export CPRX_HID_SOCK="$RUN_DIR/hid.sock"
fi
export CPRX_VPU_SOCK=/run/mzd/vpu-stream.sock
export CPRX_HOMEKIT="$STATE_DIR/homekit.bin"
export CPRX_BT_CACHE="$STATE_DIR/bt-last.txt"
export CPRX_NAME="$cp_bt_alias"
export CPRX_BT_ALIAS="$cp_bt_alias"
[ -n "$cp_bssid" ] && export CPRX_BSSID="$cp_bssid"
[ -n "$cp_bt_mac" ] && export CPRX_BT_MAC="$cp_bt_mac"
export CPRX_CHANNEL="$cp_channel"
export CPRX_IFACE=wlan0
export CPRX_SSID="$cp_ssid"
export CPRX_PASS="$cp_psk"
export CPRX_PRIMARY_INPUT=knob
export CPRX_OEM_RETURN_TAKE_SCREEN=0

cprxd_log "CPRXD_LAUNCH: ssid=${cp_ssid} channel=${cp_channel} source=${cp_channel_src} bssid=${cp_bssid:-none} bt_mac=${cp_bt_mac:-none} alias=${cp_bt_alias}"

if [ -z "$CPRX_ROOT" ]; then
    exec "$INIT_DIR/supervise.sh" cprxd /tmp/cprxd.log 4194304 -- \
        "$CPRXD_BIN" \
        --run-dir /run/cprxd \
        --vpu-sock /run/mzd/vpu-stream.sock \
        --bt-coex-path=none \
        --name "$cp_bt_alias"
else
    exec "$INIT_DIR/supervise.sh" cprxd "$CPRXD_LOG" 4194304 -- \
        "$CPRXD_BIN" \
        --run-dir "$RUN_DIR" \
        --vpu-sock /run/mzd/vpu-stream.sock \
        --bt-coex-path=none \
        --name "$cp_bt_alias"
fi
