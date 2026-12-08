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
# - Feeds raw H.264 directly into Layer-1 `mzd-vpu` via `--vpu-sock /run/mzd/vpu-stream.sock`.
# - Passes `--bt-coex-path=none` so Layer-1 `mzdd` remains sole writer of `wl12xx/bt_coex_state`.

INIT_DIR="${MZD_INIT_DIR:-/etc/mzd/init}"
if [ -r "$INIT_DIR/lib-runtime.sh" ]; then
    # shellcheck source=bsp/mazda-gen1/init/lib-runtime.sh
    . "$INIT_DIR/lib-runtime.sh"
fi

CPRXD_BIN=""
if [ -x /usr/bin/cprxd ] && [ ! -L /usr/bin/cprxd ]; then
    CPRXD_BIN=/usr/bin/cprxd
elif [ -x /bin/cprxd ] && [ ! -L /bin/cprxd ]; then
    CPRXD_BIN=/bin/cprxd
elif [ -x /usr/bin/greenlight-carplay-rx ] && [ ! -L /usr/bin/greenlight-carplay-rx ]; then
    CPRXD_BIN=/usr/bin/greenlight-carplay-rx
else
    exit 0
fi

mkdir -p /run/cprxd /var/lib/mzd/cprxd 2>/dev/null || true
chmod 750 /run/cprxd 2>/dev/null || true
chmod 700 /var/lib/mzd/cprxd 2>/dev/null || true

STATE_DIR=/var/lib/mzd/cprxd
if [ -d /var/lib/greenlight/carplay ] && [ ! -L /var/lib/greenlight/carplay ] \
    && [ -s /var/lib/greenlight/carplay/homekit.bin ]; then
    STATE_DIR=/var/lib/greenlight/carplay
fi

# Seed BT fast-reconnect cache if absent
if [ ! -s "$STATE_DIR/bt-last.txt" ]; then
    last_bt=$(find_last_paired_bt_mac "" /var/lib/bluetooth 2>/dev/null || true)
    if [ -n "$last_bt" ] && validate_bt_mac "$last_bt"; then
        (
            umask 077
            printf '%s\n' "$last_bt" > "$STATE_DIR/bt-last.txt"
        ) 2>/dev/null || true
    fi
fi

# Bounded <= 3.0 s wait for wlan0 MAC (10 ms poll)
cp_bssid=""
b_i=0
while [ "$b_i" -lt 300 ]; do
    if [ -r /sys/class/net/wlan0/address ]; then
        cand_bssid=$(tr -d '\r\n ' < /sys/class/net/wlan0/address 2>/dev/null || true)
        if [ -n "$cand_bssid" ] && validate_bt_mac "$cand_bssid"; then
            cp_bssid="$cand_bssid"
            break
        fi
    fi
    usleep 10000
    b_i=$((b_i + 1))
done

cp_bt_mac=$(find_expected_bt_adapter_mac /var/lib/bluetooth /sys/class/net/wlan0/address 2>/dev/null || true)
validate_bt_mac "$cp_bt_mac" || cp_bt_mac=""

cp_channel="6"
if [ -f /run/greenlight/wifi-channel ] && [ ! -L /run/greenlight/wifi-channel ] && [ -r /run/greenlight/wifi-channel ]; then
    cand_ch=$(head -n 1 /run/greenlight/wifi-channel 2>/dev/null | tr -d '\r\n ')
    case "$cand_ch" in
        1|6|11) cp_channel="$cand_ch" ;;
    esac
fi

cp_psk=$(ensure_atomic_wifi_psk /run/greenlight/wifi-psk "" /run/greenlight/wifi-psk.lock 2>/dev/null || true)
cp_ssid=""
for ssid_file in /tmp/mzd-wifi-ssid /etc/mzd/wifi-ssid; do
    if [ -f "$ssid_file" ] && [ ! -L "$ssid_file" ] && [ -r "$ssid_file" ]; then
        cand_ssid=$(head -n 1 "$ssid_file" 2>/dev/null | tr -d '\r\n')
        if [ -n "$cand_ssid" ]; then
            cp_ssid="$cand_ssid"
            break
        fi
    fi
done
[ -n "$cp_ssid" ] || cp_ssid="MZD-AP"

export CPRX_RUN_DIR=/run/cprxd
export CPRX_CONTROL_SOCK=/run/cprxd/control.sock
export CPRX_HID_SOCK=/run/cprxd/hid.sock
export CPRX_VPU_SOCK=/run/mzd/vpu-stream.sock
export CPRX_HOMEKIT="$STATE_DIR/homekit.bin"
export CPRX_BT_CACHE="$STATE_DIR/bt-last.txt"
[ -n "$cp_bssid" ] && export CPRX_BSSID="$cp_bssid"
[ -n "$cp_bt_mac" ] && export CPRX_BT_MAC="$cp_bt_mac"
export CPRX_CHANNEL="$cp_channel"
export CPRX_IFACE=wlan0
export CPRX_SSID="$cp_ssid"
export CPRX_PASS="$cp_psk"
export CPRX_PRIMARY_INPUT=knob
export CPRX_OEM_RETURN_TAKE_SCREEN=0

case "$CPRXD_BIN" in
    /usr/bin/cprxd|/bin/cprxd)
        exec "$INIT_DIR/supervise.sh" cprxd /tmp/cprxd.log 524288 -- \
            "$CPRXD_BIN" \
            --run-dir /run/cprxd \
            --vpu-sock /run/mzd/vpu-stream.sock \
            --bt-coex-path=none
        ;;
    *)
        exec "$INIT_DIR/supervise.sh" cprxd /tmp/cprxd.log 524288 -- "$CPRXD_BIN"
        ;;
esac
