#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Zero-Write Steady-State DHCP Static-Lease Persistence Hook (`udhcpd` `notify_file`).
#
# Invoked automatically by BusyBox `udhcpd` (`notify_file /etc/mzd/init/udhcpd-lease-sync.sh`)
# whenever `/var/lib/misc/udhcpd.leases` is flushed, and triggered once post-`p4-rw-ready` by
# `/init` so leases granted during early RO `p4` boot persist durably to
# `/var/lib/greenlight/carplay/dhcp-leases.txt` (`<mac> <ip>`).
#
# Guarantees:
# - Strictly zero writes on Live-USB Try (`live-usb-zero-write`), on RO `p4` (before
#   `p4-rw-ready` or non-writable dest dir), and on steady-state boots where `dhcp-leases.txt`
#   already contains the exact same validated MAC->IP mappings!
# - Fail-closed symlink/non-regular rejection on lease file, destination dir, and target file.
# - Atomic `0600` temp + `mv` + `sync` write when changed; caps entries at `max_entries` (default 8).
#
# Usage: udhcpd-lease-sync.sh [lease_file] [dst_file] [max_entries]

PATH="${PATH:+${PATH}:}/bin:/sbin:/usr/bin:/usr/sbin"
export PATH
set -f

LEASE_FILE="${1:-${MZD_UDHCPD_LEASE_FILE:-/var/lib/misc/udhcpd.leases}}"
DST_FILE="${2:-${MZD_DHCP_LEASES_DST:-/var/lib/greenlight/carplay/dhcp-leases.txt}}"
MAX_ENTRIES="${3:-8}"
RUN_INIT_DIR="${MZD_DHCP_SYNC_RUN_DIR:-/run/mzd-init}"

case "$MAX_ENTRIES" in
    ""|0|*[!0-9]*) MAX_ENTRIES=8 ;;
esac

# Strict Live-USB zero-write guard.
if [ "${MZD_LIVE_USB_BOOT:-0}" = "1" ] || [ -f "${RUN_INIT_DIR}/live-usb-zero-write" ]; then
    exit 0
fi

# On Path A (`p3-persist-active` present), wait cleanly until `p4-rw-ready` before writing.
if [ "${MZD_DHCP_SYNC_SKIP_RW_MARKER:-0}" != "1" ] \
    && [ -f "${RUN_INIT_DIR}/p3-persist-active" ] && [ ! -L "${RUN_INIT_DIR}/p3-persist-active" ]; then
    if [ ! -f "${RUN_INIT_DIR}/p4-rw-ready" ] || [ -L "${RUN_INIT_DIR}/p4-rw-ready" ]; then
        exit 0
    fi
fi

# Reject symlinked lease source fail-closed; skip cleanly if absent/empty.
if [ -L "$LEASE_FILE" ]; then
    exit 1
fi
if [ ! -f "$LEASE_FILE" ] || [ ! -r "$LEASE_FILE" ] || [ ! -s "$LEASE_FILE" ]; then
    exit 0
fi

# Reject symlinked destination directory or target file fail-closed; skip cleanly if missing/RO.
DST_DIR="${DST_FILE%/*}"
[ "$DST_DIR" = "$DST_FILE" ] && DST_DIR="."
if [ -L "$DST_DIR" ]; then
    exit 1
fi
if [ ! -d "$DST_DIR" ]; then
    exit 0
fi
if [ -L "$DST_FILE" ] || { [ -e "$DST_FILE" ] && [ ! -f "$DST_FILE" ]; }; then
    exit 1
fi
if [ ! -w "$DST_DIR" ]; then
    exit 0
fi

_norm_unicast_mac() {
    _m=$(printf '%s' "$1" | tr 'A-F' 'a-f')
    case "$_m" in
        [0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]) ;;
        *) return 1 ;;
    esac
    case "$_m" in
        00:00:00:00:00:00|ff:ff:ff:ff:ff:ff) return 1 ;;
    esac
    _first="${_m%%:*}"
    [ $(( (0x$_first) & 1 )) -eq 0 ] || return 1
    printf '%s\n' "$_m"
    return 0
}

_valid_carplay_ip() {
    case "$1" in
        192.168.100.[0-9]*)
            _oct="${1#192.168.100.}"
            case "$_oct" in
                *[!0-9]*|0[0-9]*) return 1 ;;
            esac
            [ "$_oct" -ge 100 ] && [ "$_oct" -le 200 ] && return 0
            ;;
    esac
    return 1
}

_dump_leases() {
    if [ -n "${MZD_DUMPLEASES_BIN:-}" ] && [ -x "$MZD_DUMPLEASES_BIN" ] && [ ! -L "$MZD_DUMPLEASES_BIN" ]; then
        "$MZD_DUMPLEASES_BIN" -f "$1" 2>/dev/null || return 1
        return 0
    fi
    if [ -x /bin/busybox ] && [ ! -L /bin/busybox ]; then
        if _out=$(/bin/busybox dumpleases -f "$1" 2>/dev/null); then
            printf '%s\n' "$_out"
            return 0
        fi
    fi
    if command -v dumpleases >/dev/null 2>&1; then
        dumpleases -f "$1" 2>/dev/null || return 1
        return 0
    fi
    return 1
}

DUMP_OUT=$(_dump_leases "$LEASE_FILE") || exit 0
[ -n "$DUMP_OUT" ] || exit 0

ACTIVE_LINES=""
EXPIRED_LINES=""
_nl='
'

# Split active vs expired leases so active leases always win IP/MAC deduplication.
_old_ifs=$IFS
IFS="$_nl"
for _raw_ln in $DUMP_OUT; do
    IFS="$_old_ifs"
    set -- $_raw_ln
    _raw_mac="${1:-}"
    _raw_ip="${2:-}"
    case "$_raw_mac" in
        ""|Mac|MAC|"#"*) IFS="$_nl"; continue ;;
    esac
    _mac=$(_norm_unicast_mac "$_raw_mac" 2>/dev/null || true)
    if [ -n "$_mac" ] && _valid_carplay_ip "$_raw_ip"; then
        _is_exp=0
        for _tok in "$@"; do
            if [ "$_tok" = "expired" ]; then
                _is_exp=1
                break
            fi
        done
        if [ "$_is_exp" -eq 1 ]; then
            EXPIRED_LINES="${EXPIRED_LINES}${_mac} ${_raw_ip}${_nl}"
        else
            ACTIVE_LINES="${ACTIVE_LINES}${_mac} ${_raw_ip}${_nl}"
        fi
    fi
    IFS="$_nl"
done
IFS="$_old_ifs"

[ -n "$ACTIVE_LINES" ] || [ -n "$EXPIRED_LINES" ] || exit 0

# Build merged deduplicated output: active leases -> expired leases -> existing persisted entries.
SEEN_MACS=" "
SEEN_IPS=" "
MERGED=""
CNT=0

_append_entry() {
    [ "$CNT" -lt "$MAX_ENTRIES" ] || return 0
    _ae_mac=$(_norm_unicast_mac "$1" 2>/dev/null || true)
    [ -n "$_ae_mac" ] || return 0
    _valid_carplay_ip "$2" || return 0
    case "$SEEN_MACS" in
        *" $_ae_mac "*) return 0 ;;
    esac
    case "$SEEN_IPS" in
        *" $2 "*) return 0 ;;
    esac
    MERGED="${MERGED}${_ae_mac} $2${_nl}"
    SEEN_MACS="${SEEN_MACS}${_ae_mac} "
    SEEN_IPS="${SEEN_IPS}$2 "
    CNT=$((CNT + 1))
}

IFS="$_nl"
for _e in $ACTIVE_LINES $EXPIRED_LINES; do
    IFS="$_old_ifs"
    set -- $_e
    [ -n "${1:-}" ] && [ -n "${2:-}" ] && _append_entry "$1" "$2"
    IFS="$_nl"
done
IFS="$_old_ifs"

if [ -f "$DST_FILE" ] && [ ! -L "$DST_FILE" ] && [ -r "$DST_FILE" ]; then
    while read -r _emac _eip _erest; do
        [ "$CNT" -lt "$MAX_ENTRIES" ] || break
        case "$_emac" in
            ""|"#"*) continue ;;
        esac
        _append_entry "$_emac" "$_eip"
    done < "$DST_FILE"
fi

[ "$CNT" -gt 0 ] || exit 0

# Zero-write steady-state fast path: skip disk write & sync if target file is already byte-identical!
if [ -f "$DST_FILE" ] && [ ! -L "$DST_FILE" ] && [ -r "$DST_FILE" ]; then
    EXISTING=""
    while IFS= read -r _xln || [ -n "$_xln" ]; do
        EXISTING="${EXISTING}${_xln}${_nl}"
    done < "$DST_FILE"
    if [ "$EXISTING" = "$MERGED" ]; then
        exit 0
    fi
fi

# Atomic durable write (0600 temp -> chmod -> mv -> sync).
TMP_OUT="${DST_FILE}.tmp.$$"
rm -f "$TMP_OUT" 2>/dev/null || true
if ( umask 077 && printf '%s' "$MERGED" > "$TMP_OUT" && chmod 600 "$TMP_OUT" ) 2>/dev/null; then
    if mv -f "$TMP_OUT" "$DST_FILE" 2>/dev/null; then
        if [ "${MZD_DHCP_SYNC_NO_SYNC:-0}" != "1" ]; then
            sync 2>/dev/null || true
        fi
        exit 0
    fi
fi
rm -f "$TMP_OUT" 2>/dev/null || true
exit 1
