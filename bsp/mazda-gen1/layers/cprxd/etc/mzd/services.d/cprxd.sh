#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Reference declarative mzd-pack sidecar service hook for optional `cprxd` layer.
#
# Installed into `/etc/mzd/services.d/cprxd.sh` ONLY when a Guest composes the optional
# `cprxd` sidecar layer via `mzd-pack` (NEVER bundled inside `mzd-kit-base`).
#
# Wave 13A ultra-lean self-contained launcher (ZERO 148 KiB `lib-runtime.sh` re-parse,
# minimal forks, RO-`p4` zero-write steady-state fast path):
# - Quarantines `cprxd` sockets inside `/run/cprxd` (`0750`, `CPRX_RUN_DIR=/run/cprxd`) so
#   `/run/mzd` remains 100% pure zero-JSON Layer-1 binary C-ABI (`0750 root:mzd`).
# - Persists CarPlay HAP pairings (`homekit.bin`) and fast-reconnect cache (`bt-last.txt`)
#   strictly inside the vaulted CarPlay directory `/var/lib/greenlight/carplay` (`0700`,
#   matching `init`, `mzd-carrier`, and `mzd-persist`), skipping redundant `mkdir`/`chmod`
#   when already a non-symlink `0700` directory so steady-state RO `p4` boot performs 0 writes!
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

# Pure-shell MAC syntax & non-zero/non-broadcast validation (0 forks).
_cprx_validate_mac() {
    case "$1" in
        [0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]) ;;
        *) return 1 ;;
    esac
    case "$1" in
        00:00:00:00:00:00|ff:ff:ff:ff:ff:ff|FF:FF:FF:FF:FF:FF) return 1 ;;
    esac
    return 0
}

# Pure-shell WPA2-PSK validation (8..63 printable ASCII chars; 0 forks on alphanumeric PSKs).
_cprx_validate_psk() {
    _vp_len=${#1}
    [ "$_vp_len" -ge 8 ] && [ "$_vp_len" -le 63 ] || return 1
    case "$1" in
        *[!0-9A-Za-z_-]*)
            _vp_clean=$(printf '%s' "$1" | tr -cd '\040-\176')
            [ "$_vp_clean" = "$1" ] || return 1
            ;;
    esac
    return 0
}

# Sanitize a single-line BT alias: first non-empty trimmed line, strip ASCII control chars,
# collapse runs of spaces/tabs, bounded to <= 64 bytes. Fast zero-fork path for clean ASCII.
cprxd_sanitize_single_line() {
    _sl="$1"
    case "$_sl" in
        ""|*"  "*|" "*|*" "|*[!0-9A-Za-z' '_.,:+/@-]*)
            ;;
        *)
            if [ "${#_sl}" -le 64 ]; then
                printf '%s\n' "$_sl"
                return 0
            fi
            ;;
    esac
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

# Strip trailing CR / control chars only when present (0 forks on clean LF Linux files).
_cprx_clean_line() {
    case "$1" in
        *[!0-9A-Za-z' ':._,@/+-]*) printf '%s' "$1" | tr -d '\r\n' ;;
        *) printf '%s' "$1" ;;
    esac
}

# Read a regular non-symlink file and return its sanitized first non-empty line.
cprxd_read_regular_single_line() {
    _f="$1"
    [ -f "$_f" ] && [ ! -L "$_f" ] && [ -r "$_f" ] || return 1
    _n=0
    while [ "$_n" -lt 8 ] && { IFS= read -r _cand_ln || [ -n "$_cand_ln" ]; }; do
        _n=$((_n + 1))
        case "$_cand_ln" in
            *[!0-9A-Za-z' ':._,@/+-]*) _cand_ln=$(_cprx_clean_line "$_cand_ln") ;;
        esac
        _raw=$(cprxd_sanitize_single_line "$_cand_ln")
        if [ -n "$_raw" ]; then
            printf '%s\n' "$_raw"
            return 0
        fi
    done < "$_f" 2>/dev/null || true
    return 1
}

# Pure-shell semver token check matching `^[vV]?[0-9]+\.[0-9]` (0 forks).
_cprx_is_semver_tok() {
    _sv="$1"
    case "$_sv" in
        [vV]*) _sv="${_sv#?}" ;;
    esac
    case "$_sv" in
        *.*)
            _sv_maj="${_sv%%.*}"
            _sv_min="${_sv#*.}"
            case "$_sv_maj" in
                ""|*[!0-9]*) return 1 ;;
            esac
            case "$_sv_min" in
                [0-9]*) return 0 ;;
                *) return 1 ;;
            esac
            ;;
        *) return 1 ;;
    esac
}

# Pure-shell `[guest]` -> `name = "..."` reader for `/etc/mzd/guest.toml` (0 forks on LF Linux
# files; skips comments before inspecting characters; rejects symlinks fail-closed; matches
# `lib-boot-fast.sh` & `mzdd` `bt_worker.rs` 1:1).
_cprx_read_guest_name() {
    _gn_file="$1"
    [ -f "$_gn_file" ] && [ ! -L "$_gn_file" ] && [ -r "$_gn_file" ] || return 1
    _gn_ing=0
    while IFS= read -r _gn_ln || [ -n "$_gn_ln" ]; do
        _gn_ln="${_gn_ln#"${_gn_ln%%[! 	]*}"}"
        case "$_gn_ln" in
            ""|"#"*) continue ;;
            "["*)
                case "$_gn_ln" in
                    *[!]0-9A-Za-z' 	'\#\[._:/+@,-]*)
                        _gn_ln=$(printf '%s' "$_gn_ln" | tr -d '\r')
                        ;;
                esac
                _gn_hdr="${_gn_ln%%#*}"
                _gn_hdr="${_gn_hdr%"${_gn_hdr##*[! 	]}"}"
                if [ "$_gn_hdr" = "[guest]" ]; then
                    _gn_ing=1
                else
                    _gn_ing=0
                fi
                continue
                ;;
        esac
        [ "$_gn_ing" -eq 1 ] || continue
        case "$_gn_ln" in
            *=*)
                _gn_key="${_gn_ln%%=*}"
                _gn_key="${_gn_key%"${_gn_key##*[! 	]}"}"
                [ "$_gn_key" = "name" ] || continue
                _gn_val="${_gn_ln#*=}"
                case "$_gn_val" in
                    *[!0-9A-Za-z' 	'\"\'\#=._:/+@,-]*)
                        _gn_val=$(printf '%s' "$_gn_val" | tr -d '\r')
                        ;;
                esac
                _gn_val="${_gn_val#"${_gn_val%%[! 	]*}"}"
                _gn_val="${_gn_val%"${_gn_val##*[! 	]}"}"
                case "$_gn_val" in
                    \"*)
                        _gn_val="${_gn_val#\"}"
                        _gn_val="${_gn_val%%\"*}"
                        ;;
                    \'*)
                        _gn_val="${_gn_val#\'}"
                        _gn_val="${_gn_val%%\'*}"
                        ;;
                    *)
                        _gn_val="${_gn_val%%#*}"
                        _gn_val="${_gn_val%"${_gn_val##*[! 	]}"}"
                        ;;
                esac
                if [ -n "$_gn_val" ]; then
                    printf '%s\n' "$_gn_val"
                    return 0
                fi
                ;;
        esac
    done < "$_gn_file" 2>/dev/null || true
    return 1
}

# Derive `"Mazda <BaseName>"` bounded to `<= $2` bytes (`32` for Wi-Fi SSID, `64` for BT alias),
# stripping trailing semver tokens and trailing `" OS"` (1:1 parity with `lib-boot-fast.sh` &
# `mzdd` `bt_worker.rs`). Pure-shell zero-fork fast path on clean ASCII; exact `tr | awk`
# fallback handles control chars, tabs, glob metacharacters, repeated spaces, and truncation.
_cprx_derive_mazda_name() {
    _dm_in="$1"
    _dm_max="${2:-32}"
    case "$_dm_in" in
        ""|" "*|*" "|*"  "*|*[!0-9A-Za-z' '._+-]*)
            ;;
        *)
            _dm_b="$_dm_in"
            while :; do
                case "$_dm_b" in
                    *" "*)
                        _dm_tok="${_dm_b##* }"
                        if _cprx_is_semver_tok "$_dm_tok"; then
                            _dm_b="${_dm_b% *}"
                            continue
                        fi
                        ;;
                esac
                break
            done
            case "$_dm_b" in
                *" "*)
                    _dm_tok="${_dm_b##* }"
                    case "$_dm_tok" in
                        [Oo][Ss]) _dm_b="${_dm_b% *}" ;;
                    esac
                    ;;
            esac
            case "$_dm_b" in
                ""|[Mm][Aa][Zz][Dd][Aa]) return 1 ;;
                [Mm][Aa][Zz][Dd][Aa]" "*)
                    _dm_r="${_dm_b#[Mm][Aa][Zz][Dd][Aa] }"
                    [ -n "$_dm_r" ] || return 1
                    _dm_f="Mazda ${_dm_r}"
                    ;;
                *)
                    _dm_f="Mazda ${_dm_b}"
                    ;;
            esac
            if [ "${#_dm_f}" -le "$_dm_max" ]; then
                printf '%s\n' "$_dm_f"
                return 0
            fi
            ;;
    esac
    _ds=$(printf '%s\n' "$_dm_in" | LC_ALL=C tr -cd '\040-\176\011\012' | LC_ALL=C awk -v maxl="$_dm_max" '
        function is_sv(t) { return (t ~ /^[vV]?[0-9]+\.[0-9]/) }
        {
            gsub(/[ \t]+/, " "); sub(/^ /, ""); sub(/ $/, "")
            if ($0 == "") next
            n = split($0, a, " ")
            while (n > 1 && is_sv(a[n])) n--
            if (n > 1 && tolower(a[n]) == "os") n--
            b = a[1]; for (i = 2; i <= n; i++) b = b " " a[i]
            if (b == "" || tolower(b) == "mazda") exit
            if (tolower(substr(b, 1, 6)) == "mazda ") {
                r = substr(b, 7); sub(/^ +/, "", r)
                if (r == "") exit
                f = "Mazda " r
            } else { f = "Mazda " b }
            s = substr(f, 1, maxl); sub(/ +$/, "", s)
            if (s != "") print s
            exit
        }')
    [ -n "$_ds" ] || return 1
    printf '%s\n' "$_ds"
}

# Derive local OS-based BT alias (`<= 64` B) from `MZD_INSTALLED_OS_NAME` -> `/etc/mzd/os-name`
# -> `/etc/mzd/guest.toml` `[guest] name` (1:1 parity with `mzdd` `bt_worker.rs`; 0 forks on clean ASCII).
_cprx_resolve_local_os_bt_alias() {
    _lo_etc="${1:-${CPRX_ROOT}/etc/mzd}"
    _lo_os=""
    if [ -n "${MZD_INSTALLED_OS_NAME:-}" ]; then
        _lo_os=$(cprxd_sanitize_single_line "$MZD_INSTALLED_OS_NAME")
    fi
    if [ -z "$_lo_os" ]; then
        _lo_os=$(cprxd_read_regular_single_line "${_lo_etc}/os-name" 2>/dev/null || true)
    fi
    if [ -z "$_lo_os" ]; then
        _lo_os=$(_cprx_read_guest_name "${_lo_etc}/guest.toml" 2>/dev/null || true)
    fi
    if [ -n "$_lo_os" ]; then
        if _lo_d=$(_cprx_derive_mazda_name "$_lo_os" 64); then
            printf '%s\n' "$_lo_d"
            return 0
        fi
    fi
    return 1
}

# Resolve canonical BT / AirPlay friendly alias (1:1 parity with `mzdd` `bt_worker.rs`):
#   1. env `MZD_BT_NAME`
#   2. `/run/mzd-init/bt-name` (exported atomically by `mzdd` before binding `/run/mzd/state.shm`)
#   3. `/etc/mzd/bt-name` (explicit override when `mzdd` is disabled or not yet ready)
#   4. OS-derived (`MZD_INSTALLED_OS_NAME` -> `/etc/mzd/os-name` -> `/etc/mzd/guest.toml`)
#   5. Fallback: `"Mazda Connect"`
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

    if _cand=$(_cprx_resolve_local_os_bt_alias "$_etc_mzd"); then
        printf '%s\n' "$_cand"
        return 0
    fi

    printf '%s\n' "Mazda Connect"
    return 0
}

# Pure-shell single-line printable SSID reader (<= 32 bytes; 0 forks on clean ASCII files;
# exact `tr | awk` fallback for control chars, tabs, leading/trailing/double spaces, >32 B).
_cprx_read_ssid_file() {
    _sf="$1"
    [ -f "$_sf" ] && [ ! -L "$_sf" ] && [ -r "$_sf" ] || return 1
    _sf_n=0
    while [ "$_sf_n" -lt 8 ] && { IFS= read -r _sf_ln || [ -n "$_sf_ln" ]; }; do
        _sf_n=$((_sf_n + 1))
        case "$_sf_ln" in
            "") continue ;;
            " "*|*" "|*"  "*|*[!0-9A-Za-z' '_.,:+/@-]*)
                break
                ;;
            *)
                if [ "${#_sf_ln}" -le 32 ]; then
                    printf '%s\n' "$_sf_ln"
                    return 0
                fi
                break
                ;;
        esac
    done < "$_sf" 2>/dev/null || true
    _sf_s=$(LC_ALL=C tr -cd '\040-\176\011\012' < "$_sf" 2>/dev/null | LC_ALL=C awk '
        { gsub(/[ \t]+/, " "); sub(/^ /, ""); sub(/ $/, "");
          if ($0 != "") { s = substr($0, 1, 32); sub(/ +$/, "", s); if (s != "") { print s; exit } } }')
    [ -n "$_sf_s" ] || return 1
    printf '%s\n' "$_sf_s"
}

# Compact OS-agnostic Wi-Fi AP SSID helpers (1:1 parity with `lib-boot-fast.sh` & `bt_worker.rs`).
_cprx_derive_wifi_ssid_from_os_name() {
    _cprx_derive_mazda_name "$1" 32
}

_cprx_resolve_wifi_ssid() {
    _rs_tmp="${1:-${CPRX_ROOT}/tmp/mzd-wifi-ssid}"
    _rs_etc="${2:-${CPRX_ROOT}/etc/mzd}"

    for _rs_f in "$_rs_tmp" "${_rs_etc}/wifi-ssid"; do
        if _rs_s=$(_cprx_read_ssid_file "$_rs_f"); then
            printf '%s\n' "$_rs_s"
            return 0
        fi
    done

    if _rs_os=$(_cprx_read_guest_name "${_rs_etc}/guest.toml"); then
        if _rs_s=$(_cprx_derive_wifi_ssid_from_os_name "$_rs_os"); then
            printf '%s\n' "$_rs_s"
            return 0
        fi
    fi

    printf '%s\n' "Mazda Connect"
}

# Check whether a non-symlink directory already has exact mode 0700 (avoids EROFS chmod on RO p4!).
_cprx_dir_is_0700() {
    [ -d "$1" ] && [ ! -L "$1" ] || return 1
    _dm=$(stat -c '%a' "$1" 2>/dev/null || stat -f '%Lp' "$1" 2>/dev/null || true)
    case "$_dm" in
        700|0700) return 0 ;;
    esac
    return 1
}

# Normalize a validated MAC address to uppercase (0 forks when already uppercase; locale-safe!).
_cprx_upper_mac() {
    case "$1" in
        *[abcdef]*) printf '%s\n' "$1" | tr 'a-f' 'A-F' ;;
        *) printf '%s\n' "$1" ;;
    esac
}

# Exact 1:1 pure-shell parity with `compute_bt_mac_from_wlan_mac()` in `lib-boot-fast.sh`:
# sets IEEE LAA bit on octet 0 and subtracts 1 across the lower 32 bits with full borrow!
_cprx_compute_bt_mac_from_wlan_mac() {
    _cw="$1"
    _cprx_validate_mac "$_cw" || return 1
    _cw_ifs="$IFS"
    IFS=":"
    # shellcheck disable=SC2086
    set -- $_cw
    IFS="$_cw_ifs"
    [ "$#" -eq 6 ] || return 1
    _cb0=$(( (0x$1 | 0x02) & 0xfe ))
    _cb1=$((0x$2))
    _cb2=$((0x$3))
    _cb3=$((0x$4))
    _cb4=$((0x$5))
    _cb5=$((0x$6))
    if [ "$_cb5" -gt 0 ]; then
        _cb5=$((_cb5 - 1))
    else
        _cb5=255
        if [ "$_cb4" -gt 0 ]; then
            _cb4=$((_cb4 - 1))
        else
            _cb4=255
            if [ "$_cb3" -gt 0 ]; then
                _cb3=$((_cb3 - 1))
            else
                _cb3=255
                if [ "$_cb2" -gt 0 ]; then
                    _cb2=$((_cb2 - 1))
                else
                    _cb2=255
                fi
            fi
        fi
    fi
    _cres=$(printf '%02X:%02X:%02X:%02X:%02X:%02X' "$_cb0" "$_cb1" "$_cb2" "$_cb3" "$_cb4" "$_cb5")
    _cprx_validate_mac "$_cres" || return 1
    printf '%s\n' "$_cres"
}

# Exact 1:1 pure-shell parity with `find_expected_bt_adapter_mac()` (0 forks on steady state!):
#   1. Bonded adapter directory under `<bluez_dir>/<ADAPTER>/<PEER>/info` (`[LinkKey]` / `Paired=true`)
#   2. Sole valid-MAC adapter directory under `<bluez_dir>/<ADAPTER>` (only when `adapter_count == 1`)
#   3. Factory `wlan0` MAC - 1 (with LAA bit + full borrow) from `<wlan_addr_file>`
_cprx_find_bt_adapter_mac() {
    _fb_dir="$1"
    _fb_wpath="$2"
    _fb_fallback=""
    _fb_count=0
    if [ -d "$_fb_dir" ] && [ ! -L "$_fb_dir" ]; then
        for _fb_ad in "$_fb_dir"/*; do
            [ -d "$_fb_ad" ] && [ ! -L "$_fb_ad" ] || continue
            _fb_bn="${_fb_ad##*/}"
            _cprx_validate_mac "$_fb_bn" || continue
            _fb_upper=$(_cprx_upper_mac "$_fb_bn")
            _fb_count=$((_fb_count + 1))
            _fb_fallback="$_fb_upper"
            for _fb_peer in "$_fb_ad"/*; do
                [ -d "$_fb_peer" ] && [ ! -L "$_fb_peer" ] || continue
                _fb_info="${_fb_peer}/info"
                [ -f "$_fb_info" ] && [ ! -L "$_fb_info" ] && [ -r "$_fb_info" ] || continue
                while IFS= read -r _fb_ln || [ -n "$_fb_ln" ]; do
                    case "$_fb_ln" in
                        "[LinkKey]"|"Paired=true")
                            printf '%s\n' "$_fb_upper"
                            return 0
                            ;;
                    esac
                done < "$_fb_info"
            done
        done
        if [ "$_fb_count" -eq 1 ] && [ -n "$_fb_fallback" ]; then
            printf '%s\n' "$_fb_fallback"
            return 0
        fi
    fi
    if [ -f "$_fb_wpath" ] && [ ! -L "$_fb_wpath" ] && [ -r "$_fb_wpath" ]; then
        IFS= read -r _fb_w < "$_fb_wpath" 2>/dev/null || _fb_w=""
        case "$_fb_w" in *[!0-9A-Za-z:]*) _fb_w=$(_cprx_clean_line "$_fb_w") ;; esac
        _fb_w="${_fb_w#"${_fb_w%%[! ]*}"}"
        _fb_w="${_fb_w%"${_fb_w##*[! ]}"}"
        if _fb_bmac=$(_cprx_compute_bt_mac_from_wlan_mac "$_fb_w"); then
            printf '%s\n' "$_fb_bmac"
            return 0
        fi
    fi
    return 1
}

# Pure-shell lookup of last-paired peer MAC: vault `last-bt-mac` first, then bonded BlueZ `info` (0 forks!).
_cprx_find_last_paired_bt_mac() {
    _lp_dir="$1"
    _lp_vault="${2:-${CPRX_ROOT}/run/mzd-init/last-bt-mac}"
    if [ -f "$_lp_vault" ] && [ ! -L "$_lp_vault" ] && [ -r "$_lp_vault" ]; then
        IFS= read -r _lp_vmac < "$_lp_vault" 2>/dev/null || _lp_vmac=""
        case "$_lp_vmac" in *[!0-9A-Za-z:]*) _lp_vmac=$(_cprx_clean_line "$_lp_vmac") ;; esac
        _lp_vmac="${_lp_vmac#"${_lp_vmac%%[! ]*}"}"
        _lp_vmac="${_lp_vmac%"${_lp_vmac##*[! ]}"}"
        if _cprx_validate_mac "$_lp_vmac"; then
            _cprx_upper_mac "$_lp_vmac"
            return 0
        fi
    fi
    [ -d "$_lp_dir" ] && [ ! -L "$_lp_dir" ] || return 1
    for _lp_ad in "$_lp_dir"/*; do
        [ -d "$_lp_ad" ] && [ ! -L "$_lp_ad" ] || continue
        for _lp_peer in "$_lp_ad"/*; do
            [ -d "$_lp_peer" ] && [ ! -L "$_lp_peer" ] || continue
            _lp_bn="${_lp_peer##*/}"
            _cprx_validate_mac "$_lp_bn" || continue
            _lp_info="${_lp_peer}/info"
            [ -f "$_lp_info" ] && [ ! -L "$_lp_info" ] && [ -r "$_lp_info" ] || continue
            while IFS= read -r _lp_ln || [ -n "$_lp_ln" ]; do
                case "$_lp_ln" in
                    "[LinkKey]"|"Paired=true")
                        _cprx_upper_mac "$_lp_bn"
                        return 0
                        ;;
                esac
            done < "$_lp_info"
        done
    done
    return 1
}

# Support unit-testing pure helper functions without launching `cprxd`.
if [ "${CPRXD_SOURCE_ONLY:-0}" = "1" ]; then
    return 0 2>/dev/null || exit 0
fi

INIT_DIR="${MZD_INIT_DIR:-/etc/mzd/init}"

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
if [ ! -d "$RUN_DIR" ]; then
    if ! mkdir -p "$RUN_DIR"; then
        cprxd_fatal "failed to create socket dir: $RUN_DIR"
    fi
fi
if ! chmod 750 "$RUN_DIR"; then
    cprxd_log "CPRXD_WARN: failed to chmod 750 $RUN_DIR"
fi

# Always store CarPlay HAP pairings (`homekit.bin`) and fast-reconnect cache (`bt-last.txt`)
# inside the vaulted CarPlay state directory `/var/lib/greenlight/carplay` (NEVER unpersisted
# `/var/lib/mzd/cprxd`), rejecting any symlinks along the vault path fail-closed.
# On steady-state RO `p4` boot where `$STATE_DIR` is already a non-symlink `0700` directory,
# skip redundant `mkdir`/`chmod` so zero writes occur before `p4 remount,rw`!
STATE_DIR="${CPRX_ROOT}/var/lib/greenlight/carplay"
if [ -L "${CPRX_ROOT}/var" ] || [ -L "${CPRX_ROOT}/var/lib" ] || [ -L "${CPRX_ROOT}/var/lib/greenlight" ] \
    || [ -L "$STATE_DIR" ] || { [ -e "$STATE_DIR" ] && [ ! -d "$STATE_DIR" ]; }; then
    cprxd_fatal "refusing symlinked or non-directory vaulted CarPlay dir: $STATE_DIR"
fi
if ! _cprx_dir_is_0700 "$STATE_DIR"; then
    if ! mkdir -p "$STATE_DIR"; then
        cprxd_fatal "failed to create vaulted CarPlay dir: $STATE_DIR"
    fi
    if ! chmod 700 "$STATE_DIR"; then
        cprxd_fatal "failed to chmod 700 vaulted CarPlay dir: $STATE_DIR"
    fi
fi
if [ -L "$STATE_DIR/homekit.bin" ] || [ -L "$STATE_DIR/bt-last.txt" ] \
    || { [ -e "$STATE_DIR/homekit.bin" ] && [ ! -f "$STATE_DIR/homekit.bin" ]; } \
    || { [ -e "$STATE_DIR/bt-last.txt" ] && [ ! -f "$STATE_DIR/bt-last.txt" ]; }; then
    cprxd_fatal "refusing symlinked or non-regular state file inside $STATE_DIR"
fi

# One-way upgrade migration: ONLY inspect legacy `/var/lib/mzd/cprxd` when a vaulted file is
# absent/empty (0 checks & 0 writes on steady-state paired boots!).
if [ ! -s "$STATE_DIR/homekit.bin" ] || [ ! -s "$STATE_DIR/bt-last.txt" ]; then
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
            IFS= read -r _leg_bt < "$LEGACY_STATE_DIR/bt-last.txt" 2>/dev/null || _leg_bt=""
            case "$_leg_bt" in *[!0-9A-Za-z:]*) _leg_bt=$(_cprx_clean_line "$_leg_bt") ;; esac
            _leg_bt="${_leg_bt#"${_leg_bt%%[! ]*}"}"
            _leg_bt="${_leg_bt%"${_leg_bt##*[! ]}"}"
            if [ -n "$_leg_bt" ] && _cprx_validate_mac "$_leg_bt"; then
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
fi

# Seed BT fast-reconnect cache in the vaulted CarPlay dir only if absent (0 writes on steady state!).
BLUEZ_DIR="${CPRX_ROOT}/var/lib/bluetooth"
if [ ! -s "$STATE_DIR/bt-last.txt" ]; then
    last_bt=$(_cprx_find_last_paired_bt_mac "$BLUEZ_DIR" "${CPRX_ROOT}/run/mzd-init/last-bt-mac" 2>/dev/null || true)
    if [ -n "$last_bt" ] && _cprx_validate_mac "$last_bt"; then
        _seed_tmp="$STATE_DIR/bt-last.txt.seed.$$"
        if ! ( umask 077 && printf '%s\n' "$last_bt" > "$_seed_tmp" && chmod 600 "$_seed_tmp" && mv -f "$_seed_tmp" "$STATE_DIR/bt-last.txt" ); then
            rm -f "$_seed_tmp" 2>/dev/null || true
            cprxd_log "CPRXD_WARN: failed to seed $STATE_DIR/bt-last.txt"
        fi
    fi
fi

# Bounded <= 3.0 s wait for wlan0 MAC (10 ms poll; 0 forks on steady state!).
WLAN_ADDR_PATH="${CPRX_ROOT}/sys/class/net/wlan0/address"
WLAN_WAIT_TICKS="${CPRX_WLAN_WAIT_TICKS:-300}"
cp_bssid=""
b_i=0
while [ "$b_i" -lt "$WLAN_WAIT_TICKS" ]; do
    if [ -r "$WLAN_ADDR_PATH" ]; then
        IFS= read -r cand_bssid < "$WLAN_ADDR_PATH" 2>/dev/null || cand_bssid=""
        case "$cand_bssid" in *[!0-9A-Za-z:]*) cand_bssid=$(_cprx_clean_line "$cand_bssid") ;; esac
        cand_bssid="${cand_bssid#"${cand_bssid%%[! ]*}"}"
        cand_bssid="${cand_bssid%"${cand_bssid##*[! ]}"}"
        if [ -n "$cand_bssid" ] && _cprx_validate_mac "$cand_bssid"; then
            cp_bssid="$cand_bssid"
            break
        fi
    fi
    usleep 10000 2>/dev/null || sleep 1
    b_i=$((b_i + 1))
done

cp_bt_mac=$(_cprx_find_bt_adapter_mac "$BLUEZ_DIR" "$WLAN_ADDR_PATH" 2>/dev/null || true)
_cprx_validate_mac "$cp_bt_mac" || cp_bt_mac=""

cp_channel="11"
cp_channel_src="default"
WIFI_CH_PATH="${CPRX_ROOT}/run/mzd-init/wifi-channel"
HOSTAPD_CONF_PATH="${CPRX_ROOT}/tmp/hostapd.conf"
if [ -n "${CPRX_WIFI_CH_WAIT_TICKS:-}" ]; then
    WIFI_CH_WAIT_TICKS="$CPRX_WIFI_CH_WAIT_TICKS"
elif [ -n "${CPRX_WLAN_WAIT_TICKS:-}" ]; then
    WIFI_CH_WAIT_TICKS="$CPRX_WLAN_WAIT_TICKS"
else
    # Cover worst-case 2x 3 s opt-in WIFI_AUTO_CHANNEL scan retries before falling back.
    WIFI_CH_WAIT_TICKS="700"
fi
ch_i=0
while [ "$ch_i" -lt "$WIFI_CH_WAIT_TICKS" ]; do
    if [ -f "$WIFI_CH_PATH" ] && [ ! -L "$WIFI_CH_PATH" ] && [ -r "$WIFI_CH_PATH" ]; then
        IFS= read -r cand_ch < "$WIFI_CH_PATH" 2>/dev/null || cand_ch=""
        case "$cand_ch" in *[!0-9]*) cand_ch=$(_cprx_clean_line "$cand_ch") ;; esac
        cand_ch="${cand_ch#"${cand_ch%%[! ]*}"}"
        cand_ch="${cand_ch%"${cand_ch##*[! ]}"}"
        case "$cand_ch" in
            1|6|11)
                cp_channel="$cand_ch"
                cp_channel_src="wifi-channel"
                break
                ;;
        esac
    fi
    if [ -f "$HOSTAPD_CONF_PATH" ] && [ ! -L "$HOSTAPD_CONF_PATH" ] && [ -r "$HOSTAPD_CONF_PATH" ]; then
        cand_ch=""
        while IFS= read -r _hln || [ -n "$_hln" ]; do
            case "$_hln" in
                channel=1|channel=6|channel=11)
                    cand_ch="${_hln#channel=}"
                    break
                    ;;
            esac
        done < "$HOSTAPD_CONF_PATH" 2>/dev/null || true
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

# Fast zero-fork read of pre-staged `/run/mzd-init/wifi-psk`; lazy fallback only if missing!
cp_psk=""
WIFI_PSK_PATH="${CPRX_ROOT}/run/mzd-init/wifi-psk"
if [ -f "$WIFI_PSK_PATH" ] && [ ! -L "$WIFI_PSK_PATH" ] && [ -r "$WIFI_PSK_PATH" ]; then
    IFS= read -r _cand_psk < "$WIFI_PSK_PATH" 2>/dev/null || _cand_psk=""
    case "$_cand_psk" in *[!0-9A-Za-z_-]*) _cand_psk=$(_cprx_clean_line "$_cand_psk") ;; esac
    if _cprx_validate_psk "$_cand_psk"; then
        cp_psk="$_cand_psk"
    fi
fi
if [ -z "$cp_psk" ]; then
    for _psk_lib in "$INIT_DIR/lib-boot-fast.sh" "$INIT_DIR/lib-runtime.sh"; do
        if [ -r "$_psk_lib" ] && [ ! -L "$_psk_lib" ]; then
            # shellcheck source=bsp/mazda-gen1/init/lib-boot-fast.sh
            . "$_psk_lib"
            cp_psk=$(ensure_atomic_wifi_psk "$WIFI_PSK_PATH" "" "${CPRX_ROOT}/run/mzd-init/wifi-psk.lock" 2>/dev/null || true)
            break
        fi
    done
fi

cp_ssid=$(_cprx_resolve_wifi_ssid "${CPRX_ROOT}/tmp/mzd-wifi-ssid" "${CPRX_ROOT}/etc/mzd")
[ -n "$cp_ssid" ] || cp_ssid="Mazda Connect"

# Wave 25C: Eliminate the 200 ms cold-boot sleep waiting for `mzdd`'s `/run/mzd-init/bt-name`
# whenever a deterministic local alias is already readable (`MZD_BT_NAME`, `/run/mzd-init/bt-name`,
# `/etc/mzd/bt-name`, or OS-derived `/etc/mzd/os-name` / `/etc/mzd/guest.toml` — 1:1 parity with
# `mzdd` `bt_worker.rs`!). Only poll `/run/mzd-init/bt-name` when `CPRX_BT_NAME_WAIT_TICKS` is
# explicitly set or when NO local alias source is readable yet (bounded to <= 30 ms / 3 x 10 ms).
_bt_wait_explicit=0
if [ -n "${CPRX_BT_NAME_WAIT_TICKS:-}" ]; then
    BT_NAME_WAIT_TICKS="$CPRX_BT_NAME_WAIT_TICKS"
    _bt_wait_explicit=1
else
    BT_NAME_WAIT_TICKS="3"
    if [ -n "${CPRX_WLAN_WAIT_TICKS:-}" ]; then
        case "$CPRX_WLAN_WAIT_TICKS" in
            ''|*[!0-9]*) ;;
            *) [ "$CPRX_WLAN_WAIT_TICKS" -lt "$BT_NAME_WAIT_TICKS" ] && BT_NAME_WAIT_TICKS="$CPRX_WLAN_WAIT_TICKS" ;;
        esac
    fi
fi
case "$BT_NAME_WAIT_TICKS" in
    ''|*[!0-9]*) BT_NAME_WAIT_TICKS=3 ;;
esac
BT_NAME_PATH="${CPRX_ROOT}/run/mzd-init/bt-name"
cp_bt_alias=""
if [ -n "${MZD_BT_NAME:-}" ]; then
    cp_bt_alias=$(cprxd_sanitize_single_line "$MZD_BT_NAME")
fi
if [ -z "$cp_bt_alias" ] && [ ! -L "$BT_NAME_PATH" ] && [ -f "$BT_NAME_PATH" ] && [ -r "$BT_NAME_PATH" ]; then
    cp_bt_alias=$(cprxd_read_regular_single_line "$BT_NAME_PATH" 2>/dev/null || true)
fi
if [ -z "$cp_bt_alias" ] && [ "$_bt_wait_explicit" -eq 0 ] && [ ! -L "$BT_NAME_PATH" ]; then
    cp_bt_alias=$(cprxd_read_regular_single_line "${CPRX_ROOT}/etc/mzd/bt-name" 2>/dev/null || true)
    if [ -z "$cp_bt_alias" ]; then
        cp_bt_alias=$(_cprx_resolve_local_os_bt_alias "${CPRX_ROOT}/etc/mzd" 2>/dev/null || true)
    fi
fi
if [ -z "$cp_bt_alias" ]; then
    bt_n_i=0
    while [ "$bt_n_i" -lt "$BT_NAME_WAIT_TICKS" ]; do
        if [ -L "$BT_NAME_PATH" ]; then
            break
        fi
        if [ -f "$BT_NAME_PATH" ] && [ -r "$BT_NAME_PATH" ]; then
            break
        fi
        usleep 10000 2>/dev/null || sleep 0.01 2>/dev/null || sleep 1
        bt_n_i=$((bt_n_i + 1))
    done
    cp_bt_alias=$(resolve_cprx_bt_alias "${CPRX_ROOT}/run/mzd-init" "${CPRX_ROOT}/etc/mzd")
fi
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
