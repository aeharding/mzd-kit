#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Hot-Boot POSIX Runtime Library (Wave 13A fast-path subset of lib-runtime.sh).
#
# Sourced at T=0 by `/init` (and auto-sourced by `lib-runtime.sh` with an idempotent guard)
# so cold Path A boots parse strictly the early-boot / RO-persist / Mesa-stage / early-radio
# functions instead of the full 150 KiB USB/menu/camera/diag library (~65% smaller at T=0!).

if [ "${_MZD_LIB_BOOT_FAST_LOADED:-0}" = "1" ]; then
    return 0 2>/dev/null || exit 0
fi
_MZD_LIB_BOOT_FAST_LOADED=1

# mzd-kit — Offline Runtime POSIX Shell Library
#
# Strict POSIX sh (BusyBox ash / dash / macOS sh compatible) helpers for:
# - Fail-closed kernel cmdline parsing (production defaults: ZERO bench HTTP, ZERO telnetd)
# - Sector-aligned FAT32/ext4 volume discovery (1-partition FAT32 Live USB + external USB media; zero blkid/udev)
# - Validated POSIX TZ resolution (never hardcoded to CST6CDT)
# - Validated last-paired iPhone Bluetooth MAC extraction for Warm Fast-Connect

MZD_BENCH=0
MZD_TELNET=0
MZD_VERBOSE=0
MZD_TZ_CMDLINE=""
MZD_BENCH_IP=""
MZD_BENCH_GW=""
MZD_WIFI_CHANNEL="11"
MZD_WIFI_CHANNEL_EXPLICIT=0
MZD_WIFI_AUTO_CHANNEL=0
MZD_CAM_VDIC=0
MZD_ENABLE_MZDD=1
MZD_CMDLINE_MZDD=""
MZD_SKIP_BOOT_MENU=0
MZD_BOOT_MENU_PROBE_MS=0
MZD_LIVE_USB_BOOT=0
MZD_SKIP_P3_BOOT=0
MZD_CONFIRM_INSTALL=0

MZD_BOOT_DEV=""
MZD_BOOT_DISK=""
MZD_USB_MEDIA_DEV=""
MZD_USB_MEDIA_FSTYPE=""

# Emit CLOCK_MONOTONIC microsecond milestone aligned with greenlight-boot-prof (#3).
boot_stage() {
    stage_name="$1"
    if [ -r /proc/uptime ]; then
        us=$(awk '{printf "%.0f", $1 * 1000000}' /proc/uptime 2>/dev/null || echo 0)
    else
        us=0
    fi
    _bs_line="BOOT_STAGE ${stage_name} ${us}"
    echo "$_bs_line"
    if [ -n "${MZD_INIT_LOG:-}" ] && [ ! -L "$MZD_INIT_LOG" ]; then
        printf '%s\n' "$_bs_line" >> "$MZD_INIT_LOG" 2>/dev/null || true
    fi
}

validate_posix_tz() {
    tz="$1"
    [ -n "$tz" ] || return 1
    [ "${#tz}" -le 64 ] || return 1
    case "$tz" in
        /*|-*|*..*|*[!A-Za-z0-9_+,.:/-]*)
            return 1
            ;;
    esac
    return 0
}

validate_ipv4() {
    ip_part="$1"
    old_ifs="$IFS"
    IFS="."
    # shellcheck disable=SC2086
    set -- $ip_part
    IFS="$old_ifs"
    [ "$#" -eq 4 ] || return 1
    for oct in "$1" "$2" "$3" "$4"; do
        case "$oct" in
            ""|*[!0-9]*) return 1 ;;
        esac
        [ "$oct" -ge 0 ] && [ "$oct" -le 255 ] || return 1
    done
    return 0
}

validate_ipv4_cidr() {
    cidr="$1"
    case "$cidr" in
        */*)
            ip_part="${cidr%%/*}"
            pfx="${cidr#*/}"
            ;;
        *)
            return 1
            ;;
    esac
    case "$pfx" in
        ""|*[!0-9]*) return 1 ;;
    esac
    [ "$pfx" -ge 1 ] && [ "$pfx" -le 32 ] || return 1
    validate_ipv4 "$ip_part"
}

validate_bt_mac() {
    mac="$1"
    [ "${#mac}" -eq 17 ] || return 1
    case "$mac" in
        [0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f])
            ;;
        *)
            return 1
            ;;
    esac
    upper=$(printf '%s' "$mac" | tr 'a-f' 'A-F')
    case "$upper" in
        00:00:00:00:00:00|FF:FF:FF:FF:FF:FF)
            return 1
            ;;
    esac
    return 0
}

validate_wifi_psk() {
    psk="$1"
    len="${#psk}"
    [ "$len" -ge 8 ] && [ "$len" -le 63 ] || return 1
    # Reject control chars, newlines, and non-ASCII bytes
    cleaned=$(printf '%s' "$psk" | tr -cd '\040-\176')
    [ "$cleaned" = "$psk" ] || return 1
    return 0
}

# Parse kernel cmdline with strict fail-closed production defaults.
# Usage: parse_cmdline [/proc/cmdline]
parse_cmdline() {
    cmdline_file="${1:-/proc/cmdline}"
    MZD_BENCH=0
    MZD_TELNET=0
    MZD_VERBOSE=0
    MZD_TZ_CMDLINE=""
    MZD_BENCH_IP=""
    MZD_BENCH_GW=""
    MZD_WIFI_CHANNEL="11"
    MZD_WIFI_CHANNEL_EXPLICIT=0
    MZD_WIFI_AUTO_CHANNEL=0
    MZD_CAM_VDIC=0
    MZD_ENABLE_MZDD=1
    MZD_CMDLINE_MZDD=""
    MZD_SKIP_BOOT_MENU=0
    MZD_BOOT_MENU_PROBE_MS=0
    MZD_LIVE_USB_BOOT=0
    MZD_SKIP_P3_BOOT=0
    MZD_CONFIRM_INSTALL=0
    MZD_STAGE1_VER=""
    MZD_STAGE1_TARGET=""

    [ -r "$cmdline_file" ] || return 0
    raw_cmd=$(cat "$cmdline_file" 2>/dev/null || true)

    for tok in $raw_cmd; do
        case "$tok" in
            mzd.bench=1|greenlight.bench=1)
                MZD_BENCH=1
                ;;
            mzd.telnet=1|greenlight.telnet=1)
                MZD_TELNET=1
                ;;
            mzd.verbose=1|greenlight.verbose=1)
                MZD_VERBOSE=1
                ;;
            mzd.wifi_auto_channel=1|greenlight.wifi_auto_channel=1|MZD_WIFI_AUTO_CHANNEL=1)
                MZD_WIFI_AUTO_CHANNEL=1
                ;;
            mzd.wifi_auto_channel=0|greenlight.wifi_auto_channel=0|MZD_WIFI_AUTO_CHANNEL=0)
                MZD_WIFI_AUTO_CHANNEL=0
                ;;
            mzd.wifi_channel=*|greenlight.wifi_channel=*|MZD_WIFI_CHANNEL=*)
                val="${tok#*=}"
                case "$val" in
                    1|6|11)
                        MZD_WIFI_CHANNEL="$val"
                        MZD_WIFI_CHANNEL_EXPLICIT=1
                        ;;
                esac
                ;;
            mzd.cam_vdic=0|greenlight.cam_vdic=0|MZD_CAM_VDIC=0)
                MZD_CAM_VDIC=0
                ;;
            mzd.cam_vdic=1|greenlight.cam_vdic=1|MZD_CAM_VDIC=1)
                MZD_CAM_VDIC=1
                ;;
            mzd.mzdd=0|MZD_MZDD=0)
                MZD_ENABLE_MZDD=0
                MZD_CMDLINE_MZDD="0"
                ;;
            mzd.mzdd=1|MZD_MZDD=1)
                MZD_ENABLE_MZDD=1
                MZD_CMDLINE_MZDD="1"
                ;;
            mzd_boot.skip_menu=1)
                MZD_SKIP_BOOT_MENU=1
                ;;
            mzd_boot.live_usb=1)
                MZD_LIVE_USB_BOOT=1
                ;;
            mzd_boot.stage1_ver=*)
                val="${tok#*=}"
                if [ -n "$val" ] && [ "${#val}" -le 32 ]; then
                    cleaned=$(printf '%s' "$val" | tr -cd '0-9A-Za-z._+-')
                    [ "$cleaned" = "$val" ] && MZD_STAGE1_VER="$val"
                fi
                ;;
            mzd_boot.target=os|mzd_boot.target=stage2|mzd_boot.target=bench)
                MZD_STAGE1_TARGET="${tok#*=}"
                ;;
            mzd_boot.skip_p3=1)
                MZD_SKIP_P3_BOOT=1
                ;;
            mzd_boot.confirm_install=1)
                MZD_CONFIRM_INSTALL=1
                ;;
            mzd_boot.menu_probe_ms=*)
                val="${tok#*=}"
                case "$val" in
                    ''|*[!0-9]*) ;;
                    *)
                        if [ "$val" -le 5000 ]; then
                            MZD_BOOT_MENU_PROBE_MS="$val"
                        fi
                        ;;
                esac
                ;;
            mzd.tz=*|greenlight.tz=*)
                val="${tok#*=}"
                if validate_posix_tz "$val"; then
                    MZD_TZ_CMDLINE="$val"
                fi
                ;;
            mzd.bench_ip=*|greenlight.bench_ip=*)
                val="${tok#*=}"
                if validate_ipv4_cidr "$val"; then
                    MZD_BENCH_IP="$val"
                fi
                ;;
            mzd.bench_gw=*|greenlight.bench_gw=*)
                val="${tok#*=}"
                if validate_ipv4 "$val"; then
                    MZD_BENCH_GW="$val"
                fi
                ;;
        esac
    done
}

# Decide whether optional Layer-1 `mzdd` should be launched at boot.
# Precedence:
#   1. Explicit kernel cmdline `mzd.mzdd=0` -> disabled (return 1)
#   2. Explicit kernel cmdline `mzd.mzdd=1` -> enabled  (return 0, overrides marker)
#   3. Regular non-symlink marker `/etc/mzd/mzdd-disabled` (staged by `[runtime] mzdd = false`) -> disabled (return 1)
#   4. Default -> enabled (return 0)
should_launch_mzdd() {
    mzdd_marker="${1:-/etc/mzd/mzdd-disabled}"
    if [ "$MZD_CMDLINE_MZDD" = "0" ]; then
        return 1
    fi
    if [ "$MZD_CMDLINE_MZDD" = "1" ]; then
        return 0
    fi
    if [ -f "$mzdd_marker" ] && [ ! -L "$mzdd_marker" ]; then
        return 1
    fi
    return 0
}

# Check whether a mountpoint path is already mounted in /proc/mounts.
# Usage: mount_is_mounted <mountpoint> [proc_mounts_file]
mount_is_mounted() {
    mim_mp="$1"
    mim_file="${2:-/proc/mounts}"
    [ -r "$mim_file" ] || return 1
    awk -v mp="$mim_mp" '$2 == mp { found = 1; exit } END { exit(found ? 0 : 1) }' "$mim_file" 2>/dev/null
}

# Resolve Stock 3.0.35 0..=7,783 backup image across both RAM initramfs and post-switch_root boots.
# Usage: resolve_stock_toob_path [primary] [fallback]
resolve_stock_toob_path() {
    rst_pri="${1:-/lib/stock/ffx00-stock.bin}"
    rst_fb="${2:-/run/mzd-boot/ffx00-stock.bin}"
    if [ -f "$rst_pri" ] && [ ! -L "$rst_pri" ]; then
        printf '%s\n' "$rst_pri"
        return 0
    fi
    if [ -f "$rst_fb" ] && [ ! -L "$rst_fb" ]; then
        printf '%s\n' "$rst_fb"
        return 0
    fi
    printf '%s\n' "$rst_pri"
    return 1
}

# Return 0 iff this boot entered via Path A internal slot (`p3-booted` stamp present).
# Usage: is_path_a_p3_booted [run_boot_dir]
is_path_a_p3_booted() {
    ip3_dir="${1:-/run/mzd-boot}"
    [ -f "${ip3_dir}/p3-booted" ] && [ ! -L "${ip3_dir}/p3-booted" ]
}

# Resolve the active Two-Stage writable OS/persist ext4 block device (`/dev/mmcblk0p4`).
# Legacy 3-partition (`p3` data) fallback is retired — `p3` is strictly the 16 MiB kernel-RO Stage 2
# partition. Honors explicit `MZD_P3_DEV` override when set (offline unit tests / custom paths).
# Usage: resolve_path_a_data_dev [p4_dev] [test_allow_nonblock]
resolve_path_a_data_dev() {
    rpd_p4="${1:-/dev/mmcblk0p4}"
    rpd_allow_nb="${2:-0}"
    if [ -n "${MZD_P3_DEV:-}" ]; then
        printf '%s\n' "$MZD_P3_DEV"
        return 0
    fi
    if [ -n "$rpd_p4" ] && [ ! -L "$rpd_p4" ]; then
        if [ -b "$rpd_p4" ] || { [ "$rpd_allow_nb" = "1" ] && [ -e "$rpd_p4" ]; }; then
            printf '%s\n' "$rpd_p4"
            return 0
        fi
    fi
    return 1
}

# Check whether a Path A `mmcblk0p4`/`mmcblk0p3` ext4 persistence mountpoint (default
# `/mnt/p3-persist`) is currently mounted as `ext4` (either `ro` or `rw`) from the expected block
# device in `/proc/mounts` (non-symlink directory, exact device match, fstype `ext4`).
# Usage: is_p3_persist_mounted [persist_mnt] [proc_mounts] [p3_dev]
is_p3_persist_mounted() {
    pm_mnt="${1:-${MZD_P3_PERSIST_MNT:-/mnt/p3-persist}}"
    pm_proc="${2:-${MZD_PROC_MOUNTS:-/proc/mounts}}"
    pm_dev="${3:-}"
    if [ -z "$pm_dev" ]; then
        pm_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 2>/dev/null || printf '/dev/mmcblk0p4')
    fi
    while [ "$pm_mnt" != "/" ]; do
        case "$pm_mnt" in
            */) pm_mnt="${pm_mnt%/}" ;;
            *) break ;;
        esac
    done
    [ -n "$pm_mnt" ] && [ -n "$pm_dev" ] && [ ! -L "$pm_mnt" ] && [ -d "$pm_mnt" ] || return 1
    [ -r "$pm_proc" ] || return 1
    while read -r _pm_d _pm_m _pm_fs _pm_opts _; do
        if [ "$_pm_d" = "$pm_dev" ] && [ "$_pm_m" = "$pm_mnt" ] && [ "$_pm_fs" = "ext4" ]; then
            return 0
        fi
    done < "$pm_proc"
    return 1
}

# Check whether a Path A `mmcblk0p3` ext4 persistence mountpoint (default `/mnt/p3-persist`) is
# currently mounted read-write from the expected block device in `/proc/mounts` (non-symlink
# directory, exact device match, fstype `ext4`, exact `rw` option token).
# Usage: is_p3_persist_mounted_rw [persist_mnt] [proc_mounts] [p3_dev]
is_p3_persist_mounted_rw() {
    pm_mnt="${1:-${MZD_P3_PERSIST_MNT:-/mnt/p3-persist}}"
    pm_proc="${2:-${MZD_PROC_MOUNTS:-/proc/mounts}}"
    pm_dev="${3:-}"
    if [ -z "$pm_dev" ]; then
        pm_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 2>/dev/null || printf '/dev/mmcblk0p4')
    fi
    while [ "$pm_mnt" != "/" ]; do
        case "$pm_mnt" in
            */) pm_mnt="${pm_mnt%/}" ;;
            *) break ;;
        esac
    done
    [ -n "$pm_mnt" ] && [ -n "$pm_dev" ] && [ ! -L "$pm_mnt" ] && [ -d "$pm_mnt" ] || return 1
    [ -r "$pm_proc" ] || return 1
    # Zero-fork pure POSIX shell scan of `/proc/mounts`.
    while read -r _pm_d _pm_m _pm_fs _pm_opts _; do
        if [ "$_pm_d" = "$pm_dev" ] && [ "$_pm_m" = "$pm_mnt" ] && [ "$_pm_fs" = "ext4" ]; then
            case ",${_pm_opts}," in
                *,rw,*) return 0 ;;
            esac
        fi
    done < "$pm_proc"
    return 1
}

# Validate and create a non-symlink directory with strict permissions for Path A `p3` persistence.
# Sets `P3_ENSURE_DIR_CREATED=1` when `mkdir` actually created the directory (so steady-state
# boots can skip redundant blocking `sync` calls).
_p3_ensure_dir() {
    ed_path="$1"
    ed_mode="${2:-0700}"
    P3_ENSURE_DIR_CREATED=0
    if [ -L "$ed_path" ]; then
        echo "MZD_P3_PERSIST_FAIL: refusing symlink directory $ed_path" >&2
        return 1
    fi
    if [ -e "$ed_path" ] && [ ! -d "$ed_path" ]; then
        echo "MZD_P3_PERSIST_FAIL: refusing non-directory $ed_path" >&2
        return 1
    fi
    if [ ! -d "$ed_path" ]; then
        if ! mkdir "$ed_path" 2>/dev/null; then
            echo "MZD_P3_PERSIST_FAIL: mkdir failed for $ed_path" >&2
            return 1
        fi
        P3_ENSURE_DIR_CREATED=1
    fi
    if [ -L "$ed_path" ] || [ ! -d "$ed_path" ]; then
        echo "MZD_P3_PERSIST_FAIL: post-create validation failed for $ed_path" >&2
        return 1
    fi
    chmod "$ed_mode" "$ed_path" 2>/dev/null || true
    return 0
}

# Atomically write a small regular non-symlink file (`umask`, temp file + `mv -f`).
_p3_write_file_atomic() {
    wa_dst="$1"
    wa_val="$2"
    wa_umask="${3:-077}"
    if [ -L "$wa_dst" ] || [ -d "$wa_dst" ]; then
        echo "MZD_P3_PERSIST_FAIL: refusing non-regular target $wa_dst" >&2
        return 1
    fi
    wa_parent=$(dirname "$wa_dst")
    if [ -L "$wa_parent" ] || [ ! -d "$wa_parent" ]; then
        echo "MZD_P3_PERSIST_FAIL: invalid parent directory for $wa_dst" >&2
        return 1
    fi
    wa_tmp="${wa_dst}.tmp.$$"
    rm -f "$wa_tmp" 2>/dev/null || true
    if ! ( umask "$wa_umask" && printf '%s\n' "$wa_val" > "$wa_tmp" ) 2>/dev/null; then
        rm -f "$wa_tmp" 2>/dev/null || true
        echo "MZD_P3_PERSIST_FAIL: write failed for $wa_dst" >&2
        return 1
    fi
    if ! mv -f "$wa_tmp" "$wa_dst" 2>/dev/null; then
        rm -f "$wa_tmp" 2>/dev/null || true
        echo "MZD_P3_PERSIST_FAIL: rename failed for $wa_dst" >&2
        return 1
    fi
    return 0
}

# Mount Path A `mmcblk0p4`/`mmcblk0p3` ext4 strictly read-only for zero-write steady-state boot.
# Usage: mount_ext4_p3_ro_persist <dev> <mnt>
mount_ext4_p3_ro_persist() {
    mp_dev="$1"
    mp_mnt="$2"
    mount -t ext4 -o ro,noatime,nodiratime,nosuid,nodev,noexec "$mp_dev" "$mp_mnt" 2>/dev/null
}

# Remount an already-mounted `/mnt/p3-persist` ext4 superblock read-write (`commit=1` with
# fallback), preserving `noatime,nodiratime,nosuid,nodev,noexec` while keeping `/` `MNT_READONLY`.
# Usage: remount_ext4_p3_persist_rw <mnt>
remount_ext4_p3_persist_rw() {
    rm_mnt="$1"
    if mount -o remount,rw,noatime,nodiratime,nosuid,nodev,noexec,commit=1 "$rm_mnt" 2>/dev/null; then
        return 0
    fi
    mount -o remount,rw,noatime,nodiratime,nosuid,nodev,noexec "$rm_mnt" 2>/dev/null
}

# Run a background bring-up command at reduced CPU scheduling priority (+10 nice) whenever a
# working `nice` or `renice` binary is available, falling back cleanly to direct execution if
# absent so minimal initramfs builds never crash-loop.
# Run a command at a specified positive nice level (`0..19`, e.g. `+5` for early parallel radio
# bring-up while `mzd-guest` runs at `nice -5`, or `+10` for batch jobs via `run_low_prio`).
# Handles BusyBox `renice`-only builds (no `nice` applet) cleanly by spawning a child shell so
# `$$` is strictly the child PID (NEVER mutating `/init`'s own nice=0) and `exec`s `"$@"`.
# Usage: run_at_nice <nice_0_to_19> <cmd> [args...]
run_at_nice() {
    _ran_n="$1"
    shift
    case "$_ran_n" in
        0)
            "$@"
            return $?
            ;;
        ''|*[!0-9]*)
            _ran_n=10
            ;;
    esac
    if [ "$_ran_n" -gt 19 ]; then
        _ran_n=19
    fi
    if [ -x /usr/bin/nice ] && [ ! -L /usr/bin/nice ]; then
        /usr/bin/nice -n "$_ran_n" "$@"
    elif [ -x /bin/nice ] && /bin/nice -n "$_ran_n" true 2>/dev/null; then
        /bin/nice -n "$_ran_n" "$@"
    elif [ -x /bin/renice ] && [ -x /bin/sh ]; then
        /bin/sh -c '_n="$1"; shift; /bin/renice "$_n" "$$" >/dev/null 2>&1 || true; exec "$@"' _ "$_ran_n" "$@"
    elif command -v nice >/dev/null 2>&1 && nice -n "$_ran_n" true 2>/dev/null; then
        nice -n "$_ran_n" "$@"
    elif command -v renice >/dev/null 2>&1 && command -v sh >/dev/null 2>&1; then
        sh -c '_n="$1"; shift; renice "$_n" "$$" >/dev/null 2>&1 || true; exec "$@"' _ "$_ran_n" "$@"
    else
        "$@"
    fi
}

# Run a background bring-up command at reduced CPU scheduling priority (+10 nice).
run_low_prio() {
    run_at_nice 10 "$@"
}

# Promote early-boot `nice +5` radio daemons back to normal `nice 0` immediately on `guest_warmed`.
# Accepts pidfile paths (starting with `/`, symlinks rejected) or numeric PIDs; refuses PID 1.
# On Linux, expands `/proc/<pid>/task/*` so every worker thread of multi-threaded daemons (e.g.
# `cprxd`) is promoted to `nice 0` (Linux `setpriority(PRIO_PROCESS)` is per-thread!).
# Usage: promote_pids_nice0 [pidfile_or_pid...]
promote_pids_nice0() {
    _p0_pids=""
    for _p0_arg in "$@"; do
        _p0_val=""
        case "$_p0_arg" in
            /*)
                if [ -f "$_p0_arg" ] && [ ! -L "$_p0_arg" ] && [ -r "$_p0_arg" ]; then
                    IFS= read -r _p0_val < "$_p0_arg" 2>/dev/null || _p0_val=""
                    _p0_val="${_p0_val%%[!0-9]*}"
                fi
                ;;
            *)
                _p0_val="$_p0_arg"
                ;;
        esac
        case "$_p0_val" in
            ''|0|1|*[!0-9]*) continue ;;
        esac
        if [ -d "/proc/${_p0_val}/task" ] && [ ! -L "/proc/${_p0_val}/task" ]; then
            _p0_added_tid=0
            for _p0_td in "/proc/${_p0_val}/task"/*; do
                _p0_tid="${_p0_td##*/}"
                case "$_p0_tid" in
                    ''|0|1|*[!0-9]*) continue ;;
                esac
                _p0_pids="${_p0_pids} ${_p0_tid}"
                _p0_added_tid=1
            done
            if [ "$_p0_added_tid" -eq 0 ]; then
                _p0_pids="${_p0_pids} ${_p0_val}"
            fi
        else
            _p0_pids="${_p0_pids} ${_p0_val}"
        fi
    done
    [ -n "$_p0_pids" ] || return 0
    # IMPORTANT: pass absolute priority `0` WITHOUT `-n`! In BusyBox & BSD `renice`, `-n 0`
    # means relative increment `+0` (leaving `nice +5` daemons stuck at +5!), whereas `renice 0`
    # sets absolute priority 0 across BusyBox, GNU util-linux, and BSD.
    if [ -n "${MZD_RENICE_BIN:-}" ] && [ -x "$MZD_RENICE_BIN" ] && [ ! -L "$MZD_RENICE_BIN" ]; then
        # shellcheck disable=SC2086
        "$MZD_RENICE_BIN" 0 $_p0_pids >/dev/null 2>&1 || true
    elif [ -x /bin/renice ]; then
        # shellcheck disable=SC2086
        /bin/renice 0 $_p0_pids >/dev/null 2>&1 || true
    elif command -v renice >/dev/null 2>&1; then
        # shellcheck disable=SC2086
        renice 0 $_p0_pids >/dev/null 2>&1 || true
    fi
    return 0
}

# Lower scheduling priority of the CURRENT shell/subshell process (+10 nice) without ever
# touching PID 1 (`$$` inside a POSIX subshell expands to the parent shell's PID!).
# On Linux, pure-shell `read -r _pid _ < /proc/self/stat` obtains the subshell's own kernel PID
# with ZERO forks; falls back cleanly to `sh -c 'echo "$PPID"'` when `/proc/self/stat` is absent.
renice_self_low_prio() {
    _r_pid=""
    if [ -r /proc/self/stat ]; then
        read -r _r_pid _ < /proc/self/stat 2>/dev/null || _r_pid=""
    fi
    if [ -z "$_r_pid" ]; then
        _r_pid=$(sh -c 'echo "$PPID"' 2>/dev/null || echo "")
    fi
    case "$_r_pid" in
        ''|1|*[!0-9]*) return 0 ;;
    esac
    if [ -x /bin/renice ]; then
        /bin/renice -n 10 "$_r_pid" >/dev/null 2>&1 || /bin/renice 10 "$_r_pid" >/dev/null 2>&1 || true
    elif command -v renice >/dev/null 2>&1; then
        renice -n 10 "$_r_pid" >/dev/null 2>&1 || renice 10 "$_r_pid" >/dev/null 2>&1 || true
    fi
    return 0
}

# Portable regular-file byte size (GNU/BusyBox stat -> BSD/macOS stat -> POSIX wc -c).
_file_size_bytes() {
    _fs_sz=$(stat -c %s "$1" 2>/dev/null || stat -f %z "$1" 2>/dev/null || wc -c < "$1" 2>/dev/null || echo "")
    printf '%s' "$_fs_sz" | tr -d ' \t\r\n'
}

# Enumerate ALL entries under <dir> in ONE single batched `find -exec stat ... {} +` pass
# (`<mode_str> <bytes> <path>`, e.g. `-rw-r--r-- 1234 /path/file` or `drwxr-xr-x 4096 /path/dir`,
# zero per-file forks and zero separate symlink-validation `find` walk!).
# Portable across BusyBox/GNU (`stat -c '%A %s %n'`) and BSD/macOS (`stat -f '%Sp %z %N'`).
# Callers skip `d*`, account `-*` regular files, and fail closed on any other type (`l*`/`p*`/`s*`/`c*`/`b*`).
_mesa_cache_stat_files() {
    _mcs_dir="$1"
    _mcs_out="$2"
    if stat -c '%A %s' "$_mcs_dir" >/dev/null 2>&1; then
        find "$_mcs_dir" -exec stat -c '%A %s %n' {} + > "$_mcs_out" 2>/dev/null
    elif stat -f '%Sp %z' "$_mcs_dir" >/dev/null 2>&1; then
        find "$_mcs_dir" -exec stat -f '%Sp %z %N' {} + > "$_mcs_out" 2>/dev/null
    else
        return 1
    fi
}

# Stage persisted Mesa 24.0.9 shader cache from RO `p4:/mzd-boot/persist/shaders` (or fallback
# `/var/cache/mesa-shader-cache`) into writable tmpfs `/tmp/mesa-shader-cache` BEFORE `mzd-guest`
# spawns (~35 ms RO read, ZERO eMMC writes!).
# Mesa 24.0.9's `disk_cache_mmap_cache_index` opens `<dir>/mesa_shader_cache/index` with
# `O_RDWR|O_CREAT` + `mmap(PROT_READ|PROT_WRITE, MAP_SHARED)` during `eglInitialize()`, so pointing
# Mesa at RO `p4` hits `-EROFS` and silently disables the disk cache for the entire boot. Staging
# into RW tmpfs gives instant warm cache hits from Frame 1 AND ensures `greenlightd` never holds an
# `O_RDWR` fd on `p4` (keeping ACC-OFF `MS_REMOUNT|MS_RDONLY` 100% `-EBUSY`-free!).
# Usage: stage_mesa_shader_cache_tmpfs <src_dir> <dst_tmpfs_dir> [max_bytes]
stage_mesa_shader_cache_tmpfs() {
    ms_src="$1"
    ms_dst="$2"
    ms_max="${3:-33554432}"
    while [ "$ms_src" != "/" ] && [ "${ms_src%/}" != "$ms_src" ]; do ms_src="${ms_src%/}"; done
    while [ "$ms_dst" != "/" ] && [ "${ms_dst%/}" != "$ms_dst" ]; do ms_dst="${ms_dst%/}"; done

    if [ -L "$ms_dst" ] || { [ -e "$ms_dst" ] && [ ! -d "$ms_dst" ]; }; then
        echo "MZD_MESA_CACHE_STAGE_FAIL: refusing symlink or non-directory destination $ms_dst" >&2
        return 1
    fi
    if ! mkdir -p "$ms_dst" 2>/dev/null; then
        echo "MZD_MESA_CACHE_STAGE_FAIL: mkdir failed for $ms_dst" >&2
        return 1
    fi
    chmod 700 "$ms_dst" 2>/dev/null || true

    if [ -L "$ms_src" ]; then
        echo "MZD_MESA_CACHE_STAGE_FAIL: refusing symlink source $ms_src" >&2
        return 1
    fi
    if [ ! -e "$ms_src" ]; then
        return 0
    fi
    if [ ! -d "$ms_src" ]; then
        echo "MZD_MESA_CACHE_STAGE_FAIL: refusing non-directory source $ms_src" >&2
        return 1
    fi

    _ms_list="${ms_dst}/.stage-list.$$"
    rm -f "$_ms_list" 2>/dev/null || true
    if ! _mesa_cache_stat_files "$ms_src" "$_ms_list"; then
        rm -f "$_ms_list" 2>/dev/null || true
        echo "MZD_MESA_CACHE_STAGE_FAIL: failed enumerating $ms_src" >&2
        return 1
    fi

    _ms_files=0
    _ms_total=0
    _ms_has_tmp=0
    while IFS= read -r _ms_line; do
        [ -n "$_ms_line" ] || continue
        case "$_ms_line" in
            d*' '*)
                continue
                ;;
            -*' '*)
                _ms_rest="${_ms_line#* }"
                case "$_ms_rest" in
                    *' '*)
                        _ms_sz="${_ms_rest%% *}"
                        _ms_f="${_ms_rest#* }"
                        ;;
                    *)
                        rm -f "$_ms_list" 2>/dev/null || true
                        echo "MZD_MESA_CACHE_STAGE_FAIL: malformed stat line in $ms_src" >&2
                        return 1
                        ;;
                esac
                ;;
            *)
                rm -f "$_ms_list" 2>/dev/null || true
                echo "MZD_MESA_CACHE_STAGE_FAIL: refusing symlink or special entry ${_ms_line}" >&2
                return 1
                ;;
        esac
        case "$_ms_sz" in
            ''|*[!0-9]*)
                rm -f "$_ms_list" 2>/dev/null || true
                echo "MZD_MESA_CACHE_STAGE_FAIL: could not stat size of $_ms_f" >&2
                return 1
                ;;
        esac
        # Count EVERY regular file (including stale *.tmp*) toward `_ms_total` BEFORE `cp -a` so
        # an oversized leftover temp file can never bypass the tmpfs cap!
        _ms_total=$((_ms_total + _ms_sz))
        if [ "$_ms_total" -gt "$ms_max" ]; then
            rm -f "$_ms_list" 2>/dev/null || true
            echo "MZD_MESA_CACHE_STAGE_FAIL: source $ms_src exceeds cap ${ms_max} bytes (seen ${_ms_total})" >&2
            return 1
        fi
        case "${_ms_f##*/}" in
            *.tmp|*.tmp.*)
                _ms_has_tmp=1
                continue
                ;;
        esac
        _ms_files=$((_ms_files + 1))
    done < "$_ms_list"
    rm -f "$_ms_list" 2>/dev/null || true

    if [ "$_ms_files" -eq 0 ]; then
        return 0
    fi

    if ! cp -a "${ms_src}/." "${ms_dst}/" 2>/dev/null; then
        echo "MZD_MESA_CACHE_STAGE_FAIL: cp -a ${ms_src} -> ${ms_dst} failed" >&2
        return 1
    fi
    # Clean any stale temp files copied from an interrupted prior sync (skip extra find if none seen).
    if [ "$_ms_has_tmp" -eq 1 ]; then
        find "$ms_dst" -type f \( -name '*.tmp' -o -name '*.tmp.*' \) -exec rm -f {} + 2>/dev/null || true
    fi
    chmod 700 "$ms_dst" 2>/dev/null || true
    echo "MZD_MESA_CACHE_STAGED: src=${ms_src} dst=${ms_dst} files=${_ms_files} bytes=${_ms_total}"
    return 0
}

# Bounded wait for Guest Frame-1 (`/run/mzd/guest-ready` or `/run/mzd/healthy`) or cold-boot
# Reverse (`/run/mzd/reverse-early`, preserving FMVSS 111 zero-delay camera bring-up) so
# `mzdd` + `mzd-guest` own 100% of single-eMMC + 2-core CPU bandwidth until Frame 1 paints.
# - When `on_ready_hook` (arg 7, optional shell function name) is supplied, invokes it immediately
#   when `guest_ready`, `healthy`, `reverse_early`, or `reverse_during_reveal` fires — allowing
#   `/init` to overlap RO `dbus-daemon` + `0 ms` `p4 remount,rw` + `bluetoothd` across the
#   `guest-ready -> guest-warmed` window (and promote `mzd-cam` to `nice 0` within `<= 25 ms` on
#   Reverse!) while keeping heavy Step 4e–5 jobs strictly post-`guest-warmed`.
# - When `guest_warmed_path` (arg 6, e.g. `/run/mzd/guest-warmed`) is supplied and `guest_ready`
#   triggered (NEVER on `reverse_early`, `healthy`, or `timeout`!), waits up to `reveal_hold_us`
#   (e.g. `1100000` us = `1,100 ms` cap) in 25 ms slices for the Guest to finish deferred shader/FBO/VBO
#   warming and stamp `guest_warmed_path`, releasing immediately on stamp.
# - When `guest_warmed_path` is omitted, preserves the fixed `reveal_hold_us` reveal quiet window.
# - Preempts mid-wait within `<= 25 ms` on `/run/mzd/reverse-early` for FMVSS 111 compliance!
# Rejects symlinks and caps initial wait strictly at `max_ticks * 25 ms` (default 48 = 1,200 ms).
# Usage: wait_for_guest_first_frame [guest_ready_path] [healthy_path] [reverse_early_path] [max_ticks_25ms] [reveal_hold_us] [guest_warmed_path] [on_ready_hook]
wait_for_guest_first_frame() {
    wg_ready="${1:-/run/mzd/guest-ready}"
    wg_healthy="${2:-/run/mzd/healthy}"
    wg_rev="${3:-/run/mzd/reverse-early}"
    wg_max="${4:-48}"
    wg_hold_us="${5:-350000}"
    wg_warmed="${6:-}"
    wg_on_ready="${7:-}"
    wg_i=0
    wg_reason=""
    while [ "$wg_i" -lt "$wg_max" ]; do
        if [ -f "$wg_rev" ] && [ ! -L "$wg_rev" ]; then
            if [ -n "$wg_on_ready" ]; then
                "$wg_on_ready" "reverse_early" || true
            fi
            boot_stage "guest_first_frame_gate_reverse"
            echo "MZD_GUEST_FIRST_FRAME_GATE: reason=reverse_early wait_ms=$((wg_i * 25)) reveal_hold_ms=0"
            return 0
        fi
        if [ -f "$wg_ready" ] && [ ! -L "$wg_ready" ]; then
            wg_reason="guest_ready"
            break
        fi
        if [ -f "$wg_healthy" ] && [ ! -L "$wg_healthy" ]; then
            wg_reason="healthy"
            break
        fi
        usleep 25000 2>/dev/null || sleep 0.025 2>/dev/null || sleep 1
        wg_i=$((wg_i + 1))
    done
    if [ -n "$wg_reason" ]; then
        if [ -n "$wg_on_ready" ]; then
            "$wg_on_ready" "$wg_reason" || true
        fi
        wg_hold_ticks=0
        if [ -n "$wg_hold_us" ] && [ "$wg_hold_us" -gt 0 ] 2>/dev/null; then
            # When guest-warmed handoff is configured, only wait for guest-warmed on
            # `reason=guest_ready` (third-party `healthy`-only guests skip the warm wait).
            if [ -z "$wg_warmed" ] || [ "$wg_reason" = "guest_ready" ]; then
                wg_hold_ticks=$((wg_hold_us / 25000))
                [ "$wg_hold_ticks" -eq 0 ] && wg_hold_ticks=1
            fi
        fi
        wg_h=0
        wg_warmed_hit=0
        while [ "$wg_h" -lt "$wg_hold_ticks" ]; do
            if [ -f "$wg_rev" ] && [ ! -L "$wg_rev" ]; then
                if [ -n "$wg_on_ready" ]; then
                    "$wg_on_ready" "reverse_during_reveal" || true
                fi
                boot_stage "guest_first_frame_gate_reverse"
                echo "MZD_GUEST_FIRST_FRAME_GATE: reason=reverse_during_reveal wait_ms=$((wg_i * 25)) reveal_hold_ms=$((wg_h * 25))"
                return 0
            fi
            if [ -n "$wg_warmed" ] && [ -f "$wg_warmed" ] && [ ! -L "$wg_warmed" ]; then
                wg_warmed_hit=1
                break
            fi
            usleep 25000 2>/dev/null || sleep 0.025 2>/dev/null || sleep 1
            wg_h=$((wg_h + 1))
        done
        if [ -n "$wg_warmed" ] && [ "$wg_reason" = "guest_ready" ] && [ "$wg_hold_ticks" -gt 0 ]; then
            if [ "$wg_warmed_hit" -eq 1 ]; then
                boot_stage "guest_first_frame_gate_warmed"
                echo "MZD_GUEST_FIRST_FRAME_GATE: reason=guest_warmed wait_ms=$((wg_i * 25)) reveal_hold_ms=$((wg_h * 25))"
            else
                boot_stage "guest_first_frame_gate_warm_timeout"
                echo "MZD_GUEST_FIRST_FRAME_GATE: reason=guest_warm_timeout wait_ms=$((wg_i * 25)) reveal_hold_ms=$((wg_h * 25))"
            fi
            return 0
        fi
        boot_stage "guest_first_frame_gate_ready"
        echo "MZD_GUEST_FIRST_FRAME_GATE: reason=${wg_reason} wait_ms=$((wg_i * 25)) reveal_hold_ms=$((wg_h * 25))"
        return 0
    fi
    boot_stage "guest_first_frame_gate_timeout"
    echo "MZD_GUEST_FIRST_FRAME_GATE: reason=timeout wait_ms=$((wg_max * 25)) reveal_hold_ms=0 (continuing background bring-up)" >&2
    return 1
}

# Mount Path A `mmcblk0p3` ext4 read-write for persistent bind-mounts (`/mnt/p3-persist`).
# After Path A `switch_root`, `/` is a `MNT_READONLY` bind-mount sharing `mmcblk0p3`'s `SB_RDONLY`
# ext4 superblock, so a direct `rw` mount returns `-EBUSY`. Falling back to `ro` -> `remount,rw`
# with `commit=1` clears `SB_RDONLY` while keeping `/` strictly read-only (`MNT_READONLY`).
# Usage: mount_ext4_p3_rw_persist <dev> <mnt>
mount_ext4_p3_rw_persist() {
    mp_dev="$1"
    mp_mnt="$2"
    if mount -t ext4 -o rw,noatime,nodiratime,nosuid,nodev,noexec,commit=1 "$mp_dev" "$mp_mnt" 2>/dev/null; then
        return 0
    fi
    if mount -t ext4 -o rw,noatime,nodiratime,nosuid,nodev,noexec "$mp_dev" "$mp_mnt" 2>/dev/null; then
        return 0
    fi
    if mount -t ext4 -o ro,noatime,nodiratime,nosuid,nodev,noexec "$mp_dev" "$mp_mnt" 2>/dev/null; then
        if mount -o remount,rw,noatime,nodiratime,nosuid,nodev,noexec,commit=1 "$mp_mnt" 2>/dev/null; then
            return 0
        fi
        if mount -o remount,rw,noatime,nodiratime,nosuid,nodev,noexec "$mp_mnt" 2>/dev/null; then
            return 0
        fi
        umount "$mp_mnt" 2>/dev/null || umount -l "$mp_mnt" 2>/dev/null || true
    fi
    return 1
}

# Unwind partial mounts on `init_path_a_p3_persistence` error (never leaves half-mounted state).
_p3_persist_unwind() {
    uw_mnt="$1"
    uw_mounted="$2"
    uw_bt="$3"
    uw_bt_ok="$4"
    uw_cp="$5"
    uw_cp_ok="$6"
    uw_mzd="$7"
    uw_mzd_ok="$8"
    uw_sh="$9"
    shift 9
    uw_sh_ok="${1:-0}"
    if [ "$uw_sh_ok" -eq 1 ]; then
        umount "$uw_sh" 2>/dev/null || umount -l "$uw_sh" 2>/dev/null || true
    fi
    if [ "$uw_mzd_ok" -eq 1 ]; then
        umount "$uw_mzd" 2>/dev/null || umount -l "$uw_mzd" 2>/dev/null || true
    fi
    if [ "$uw_cp_ok" -eq 1 ]; then
        umount "$uw_cp" 2>/dev/null || umount -l "$uw_cp" 2>/dev/null || true
    fi
    if [ "$uw_bt_ok" -eq 1 ]; then
        umount "$uw_bt" 2>/dev/null || umount -l "$uw_bt" 2>/dev/null || true
    fi
    if [ "$uw_mounted" -eq 1 ]; then
        sync
        umount "$uw_mnt" 2>/dev/null || umount -l "$uw_mnt" 2>/dev/null || true
    fi
    return 0
}

# Initialize Two-Stage direct `mmcblk0p4:/mzd-boot/persist/` ext4 bind-mount persistence.
# Strictly activates ONLY on internal Two-Stage boots (`MZD_LIVE_USB_BOOT != 1`, valid non-symlink
# `/run/mzd-boot/p3-booted`, and valid non-symlink `/dev/mmcblk0p4` block device — or
# `MZD_P3_DIR_MODE=1` for unprivileged offline host tests).
# Preserves `/` strictly `MNT_READONLY` while bind-mounting:
#   - `p4:/mzd-boot/persist/bluetooth` -> `/var/lib/bluetooth`
#   - `p4:/mzd-boot/persist/carplay`   -> `/var/lib/greenlight/carplay`
#   - `p4:/mzd-boot/persist/mzd`       -> `/var/lib/mzd` (covers `system/hw-prefs.cfg` & `guest/`)
#   - `p4:/mzd-boot/persist/shaders`   -> `/var/cache/mesa-shader-cache`
# Pins a stable per-car CSPRNG Wi-Fi PSK + timezone under `p4:/mzd-boot/persist/init/`.
# Usage: init_path_a_p3_persistence [p4_dev] [p3_mnt] [run_boot_dir] [run_init_dir] [bt_dir] [cp_dir] [mzd_dir] [shader_dir]
init_path_a_p3_persistence() {
    p3p_dev="${1:-}"
    if [ -z "$p3p_dev" ]; then
        p3p_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 2>/dev/null || printf '/dev/mmcblk0p4')
    fi
    p3p_mnt="${2:-/mnt/p3-persist}"
    p3p_run_boot="${3:-/run/mzd-boot}"
    p3p_run_init="${4:-/run/mzd-init}"
    p3p_bt_dst="${5:-/var/lib/bluetooth}"
    p3p_cp_dst="${6:-/var/lib/greenlight/carplay}"
    p3p_mzd_dst="${7:-/var/lib/mzd}"
    p3p_sh_dst="${8:-/var/cache/mesa-shader-cache}"
    p3p_dir_mode="${MZD_P3_DIR_MODE:-0}"
    p3p_proc_mounts="${MZD_PROC_MOUNTS:-/proc/mounts}"

    # Hard fail-closed gate: NEVER touch mmcblk0p3 during Live-USB Try or non-Path-A boots!
    if [ "${MZD_LIVE_USB_BOOT:-0}" = "1" ]; then
        return 1
    fi
    if ! is_path_a_p3_booted "$p3p_run_boot"; then
        return 1
    fi

    # Reject symlinked mountpoint or runtime destinations before touching anything.
    for p3p_chk in "$p3p_mnt" "$p3p_run_init" "$p3p_bt_dst" "$p3p_cp_dst" "$p3p_mzd_dst" "$p3p_sh_dst"; do
        if [ -L "$p3p_chk" ]; then
            echo "MZD_P3_PERSIST_FAIL: refusing symlink path $p3p_chk" >&2
            return 1
        fi
    done

    p3p_mounted=0
    p3p_dirty=0
    p3p_bm_bt=0
    p3p_bm_cp=0
    p3p_bm_mzd=0
    p3p_bm_sh=0
    p3p_is_rw=0
    MZD_P3_PERSIST_DEFERRED_RW=0

    if [ "$p3p_dir_mode" != "1" ]; then
        if [ ! -b "$p3p_dev" ] || [ -L "$p3p_dev" ]; then
            echo "MZD_P3_PERSIST_FAIL: invalid block device $p3p_dev" >&2
            return 1
        fi
        if ! _p3_ensure_dir "$p3p_mnt" 0700; then
            return 1
        fi
        if is_p3_persist_mounted_rw "$p3p_mnt" "$p3p_proc_mounts" "$p3p_dev"; then
            p3p_is_rw=1
        elif is_p3_persist_mounted "$p3p_mnt" "$p3p_proc_mounts" "$p3p_dev"; then
            p3p_is_rw=0
        else
            # Fast-path: adopt `/run/mzd-boot/p4-root` pre-mounted by `slot-init` (< 1 ms,
            # zero duplicate ext4 mount / `-EBUSY` retries!), applying `noexec` while preserving
            # `noatime,nodiratime` (and cleanly unmounting `$p3p_mnt` if remount fails!).
            p3p_handoff="${p3p_run_boot}/p4-root"
            p3p_adopted=0
            if is_p3_persist_mounted_rw "$p3p_handoff" "$p3p_proc_mounts" "$p3p_dev"; then
                if mount --bind "$p3p_handoff" "$p3p_mnt" 2>/dev/null; then
                    if mount -o remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec "$p3p_mnt" 2>/dev/null; then
                        umount "$p3p_handoff" 2>/dev/null || umount -l "$p3p_handoff" 2>/dev/null || true
                        rmdir "$p3p_handoff" 2>/dev/null || true
                        p3p_mounted=1
                        p3p_is_rw=1
                        p3p_adopted=1
                    else
                        umount "$p3p_mnt" 2>/dev/null || umount -l "$p3p_mnt" 2>/dev/null || true
                    fi
                fi
            elif is_p3_persist_mounted "$p3p_handoff" "$p3p_proc_mounts" "$p3p_dev"; then
                # IMPORTANT (BusyBox `mount` + Linux VFS): MUST pass explicit `rw` alongside `bind`!
                # BusyBox `mount` reads existing `/proc/mounts` options (which show `ro` whenever
                # `SB_RDONLY=1`) and prepends them before `-o`. Omitting `rw` causes BusyBox to
                # re-inject `MS_RDONLY=1` into `mount(2)`, setting per-vfsmount `MNT_READONLY=1`
                # on `$p3p_mnt` and breaking subsequent non-bind `remount,rw`! Passing explicit
                # `remount,rw,bind,...` sends `MS_REMOUNT|MS_BIND` with `MS_RDONLY=0`, which
                # routes strictly to Linux `do_reconfigure_mnt()` — preventing `MNT_READONLY=1`
                # while leaving `SB_RDONLY=1` completely untouched (0 eMMC writes, still EROFS!).
                if mount --bind "$p3p_handoff" "$p3p_mnt" 2>/dev/null; then
                    if mount -o remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec "$p3p_mnt" 2>/dev/null; then
                        umount "$p3p_handoff" 2>/dev/null || umount -l "$p3p_handoff" 2>/dev/null || true
                        rmdir "$p3p_handoff" 2>/dev/null || true
                        p3p_mounted=1
                        p3p_is_rw=0
                        p3p_adopted=1
                    else
                        umount "$p3p_mnt" 2>/dev/null || umount -l "$p3p_mnt" 2>/dev/null || true
                    fi
                fi
            fi

            if [ "$p3p_adopted" -eq 0 ]; then
                if [ -d "$p3p_handoff" ] && [ ! -L "$p3p_handoff" ]; then
                    umount "$p3p_handoff" 2>/dev/null || umount -l "$p3p_handoff" 2>/dev/null || true
                fi
                if mount_ext4_p3_ro_persist "$p3p_dev" "$p3p_mnt"; then
                    p3p_mounted=1
                    p3p_is_rw=0
                elif mount_ext4_p3_rw_persist "$p3p_dev" "$p3p_mnt"; then
                    p3p_mounted=1
                    p3p_is_rw=1
                else
                    echo "MZD_P3_PERSIST_FAIL: mount failed for $p3p_dev on $p3p_mnt" >&2
                    return 1
                fi
            fi
        fi
    else
        if [ ! -d "$p3p_mnt" ]; then
            echo "MZD_P3_PERSIST_FAIL: missing dir-mode root $p3p_mnt" >&2
            return 1
        fi
        p3p_is_rw=1
    fi

    # Verify genuine Two-Stage partition (`/mzd-boot/os/meta.toml` must exist as regular non-symlink).
    p3p_mb="${p3p_mnt}/mzd-boot"
    p3p_os_dir="${p3p_mb}/os"
    p3p_meta="${p3p_os_dir}/meta.toml"
    if [ -L "$p3p_mb" ] || [ ! -d "$p3p_mb" ] \
        || [ -L "$p3p_os_dir" ] || [ ! -d "$p3p_os_dir" ] \
        || [ -L "$p3p_meta" ] || [ ! -f "$p3p_meta" ]; then
        echo "MZD_P3_PERSIST_FAIL: missing valid Two-Stage os/meta.toml under $p3p_mnt" >&2
        _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
        return 1
    fi

    p3p_root="${p3p_mb}/persist"
    p3p_bt_src="${p3p_root}/bluetooth"
    p3p_cp_src="${p3p_root}/carplay"
    p3p_mzd_src="${p3p_root}/mzd"
    p3p_mzd_sys="${p3p_mzd_src}/system"
    p3p_mzd_guest="${p3p_mzd_src}/guest"
    p3p_sh_src="${p3p_root}/shaders"
    p3p_init_src="${p3p_root}/init"
    p3p_psk_persist="${p3p_init_src}/wifi-psk"
    p3p_tz_persist="${p3p_init_src}/timezone"
    p3p_wch_persist="${p3p_init_src}/wifi-channel"

    # Pre-check symlink/type safety and determine whether early RW writes are required (e.g.
    # Boot #1 creating persist dirs or generating permanent Wi-Fi PSK).
    # Steady-state Boot #2+ needs ZERO writes on `p4` before `mzdd` + `mzd-guest` spawn!
    p3p_need_early_rw=0
    for _p3p_d in "$p3p_root" "$p3p_bt_src" "$p3p_cp_src" "$p3p_mzd_src" "$p3p_mzd_sys" "$p3p_mzd_guest" "$p3p_sh_src" "$p3p_init_src"; do
        if [ -L "$_p3p_d" ] || { [ -e "$_p3p_d" ] && [ ! -d "$_p3p_d" ]; }; then
            echo "MZD_P3_PERSIST_FAIL: refusing symlink or non-directory $_p3p_d" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
            return 1
        fi
        if [ ! -d "$_p3p_d" ]; then
            p3p_need_early_rw=1
        fi
    done
    if [ -L "$p3p_psk_persist" ] || [ -d "$p3p_psk_persist" ] \
        || [ -L "$p3p_tz_persist" ] || [ -d "$p3p_tz_persist" ] \
        || [ -L "$p3p_wch_persist" ] || [ -d "$p3p_wch_persist" ]; then
        echo "MZD_P3_PERSIST_FAIL: refusing symlink or directory metadata under $p3p_root" >&2
        _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
        return 1
    fi
    p3p_psk_val=""
    if [ -f "$p3p_psk_persist" ] && [ -r "$p3p_psk_persist" ]; then
        p3p_cand_psk=$(head -n 1 "$p3p_psk_persist" 2>/dev/null | tr -d '\r\n')
        if validate_wifi_psk "$p3p_cand_psk"; then
            p3p_psk_val="$p3p_cand_psk"
        fi
    fi
    if [ -z "$p3p_psk_val" ]; then
        p3p_need_early_rw=1
    fi

    # Boot #1 (or missing persist metadata): synchronously promote RW before creating dirs /
    # migrating boot1 / pinning Wi-Fi PSK so bind mounts inherit RW immediately.
    if [ "$p3p_dir_mode" != "1" ] && [ "$p3p_is_rw" -eq 0 ] && [ "$p3p_need_early_rw" -eq 1 ]; then
        if ! remount_ext4_p3_persist_rw "$p3p_mnt"; then
            echo "MZD_P3_PERSIST_FAIL: early remount RW failed for $p3p_dev on $p3p_mnt" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
            return 1
        fi
        # Defense-in-depth: also clear any pre-existing per-vfsmount `MNT_READONLY=1` on `$p3p_mnt`.
        if ! is_p3_persist_mounted_rw "$p3p_mnt" "$p3p_proc_mounts" "$p3p_dev"; then
            if ! mount -o remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec "$p3p_mnt" 2>/dev/null \
                || ! is_p3_persist_mounted_rw "$p3p_mnt" "$p3p_proc_mounts" "$p3p_dev"; then
                echo "MZD_P3_PERSIST_FAIL: early bind remount RW failed for $p3p_dev on $p3p_mnt" >&2
                _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
                return 1
            fi
        fi
        p3p_is_rw=1
    fi

    if [ "$p3p_is_rw" -eq 1 ]; then
        for _p3p_d in "$p3p_root" "$p3p_bt_src" "$p3p_cp_src" "$p3p_mzd_src" "$p3p_mzd_sys" "$p3p_mzd_guest" "$p3p_sh_src" "$p3p_init_src"; do
            if ! _p3_ensure_dir "$_p3p_d" 0700; then
                _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
                return 1
            fi
            [ "$P3_ENSURE_DIR_CREATED" -eq 1 ] && p3p_dirty=1
        done
    fi

    if ! mkdir -p "$p3p_run_init" "$p3p_bt_dst" "$p3p_cp_dst" "$p3p_mzd_dst" "$p3p_sh_dst" 2>/dev/null; then
        echo "MZD_P3_PERSIST_FAIL: failed creating runtime mount destinations" >&2
        _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
        return 1
    fi

    # Bind-mount persistent ext4 subtrees directly onto volatile /var runtime targets.
    if [ "$p3p_dir_mode" != "1" ]; then
        if mount --bind "$p3p_bt_src" "$p3p_bt_dst" 2>/dev/null; then
            p3p_bm_bt=1
        else
            echo "MZD_P3_PERSIST_FAIL: bind-mount $p3p_bt_src -> $p3p_bt_dst failed" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
            return 1
        fi
        if mount --bind "$p3p_cp_src" "$p3p_cp_dst" 2>/dev/null; then
            p3p_bm_cp=1
        else
            echo "MZD_P3_PERSIST_FAIL: bind-mount $p3p_cp_src -> $p3p_cp_dst failed" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
            return 1
        fi
        if mount --bind "$p3p_mzd_src" "$p3p_mzd_dst" 2>/dev/null; then
            p3p_bm_mzd=1
        else
            echo "MZD_P3_PERSIST_FAIL: bind-mount $p3p_mzd_src -> $p3p_mzd_dst failed" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
            return 1
        fi
        if mount --bind "$p3p_sh_src" "$p3p_sh_dst" 2>/dev/null; then
            p3p_bm_sh=1
        else
            echo "MZD_P3_PERSIST_FAIL: bind-mount $p3p_sh_src -> $p3p_sh_dst failed" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" "$p3p_bm_mzd" "$p3p_sh_dst" 0
            return 1
        fi
    fi

    # Restore or permanently pin per-car CSPRNG Wi-Fi WPA2-PSK on p4 (never log the PSK value!).
    p3p_psk_mode="generated"
    if [ -z "$p3p_psk_val" ] && [ -f "$p3p_psk_persist" ] && [ ! -L "$p3p_psk_persist" ] && [ -r "$p3p_psk_persist" ]; then
        p3p_cand_psk=$(head -n 1 "$p3p_psk_persist" 2>/dev/null | tr -d '\r\n')
        if validate_wifi_psk "$p3p_cand_psk"; then
            p3p_psk_val="$p3p_cand_psk"
        fi
    fi
    if [ -n "$p3p_psk_val" ]; then
        p3p_psk_mode="restored"
        if ! _p3_write_file_atomic "${p3p_run_init}/wifi-psk" "$p3p_psk_val" 077; then
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" "$p3p_bm_mzd" "$p3p_sh_dst" "$p3p_bm_sh"
            return 1
        fi
    else
        p3p_psk_val=$(ensure_atomic_wifi_psk "${p3p_run_init}/wifi-psk" "" "${p3p_run_init}/wifi-psk.lock" || true)
        if validate_wifi_psk "$p3p_psk_val"; then
            if ! _p3_write_file_atomic "$p3p_psk_persist" "$p3p_psk_val" 077; then
                _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" "$p3p_bm_mzd" "$p3p_sh_dst" "$p3p_bm_sh"
                return 1
            fi
            p3p_dirty=1
        else
            echo "MZD_P3_PERSIST_FAIL: failed generating per-car CSPRNG Wi-Fi PSK" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" "$p3p_bm_mzd" "$p3p_sh_dst" "$p3p_bm_sh"
            return 1
        fi
    fi

    # Restore persisted POSIX timezone if present and valid.
    if [ -f "$p3p_tz_persist" ] && [ ! -L "$p3p_tz_persist" ] && [ -r "$p3p_tz_persist" ]; then
        p3p_tz_val=$(head -n 1 "$p3p_tz_persist" 2>/dev/null | tr -d '\r\n ')
        if validate_posix_tz "$p3p_tz_val"; then
            _p3_write_file_atomic "${p3p_run_init}/timezone" "$p3p_tz_val" 022 || true
        fi
    fi

    # Restore persisted 2.4 GHz Wi-Fi AP channel (`1`/`6`/`11`, RO read, 0 eMMC writes) if present,
    # unless an explicit cmdline channel override or opt-in auto-scan (`mzd.wifi_auto_channel=1`)
    # is active. Avoids cold-boot `iw dev wlan0 scan` double-firmware-boot (~2.3 s) while preserving
    # explicit per-car channel preference (default Ch 11 off Apple AWDL Ch 6).
    if [ "${MZD_WIFI_AUTO_CHANNEL:-0}" != "1" ] && [ "${MZD_WIFI_CHANNEL_EXPLICIT:-0}" != "1" ] \
        && [ -f "$p3p_wch_persist" ] && [ ! -L "$p3p_wch_persist" ] && [ -r "$p3p_wch_persist" ]; then
        p3p_wch_val=$(head -n 1 "$p3p_wch_persist" 2>/dev/null | tr -d '\r\n ')
        case "$p3p_wch_val" in
            1|6|11)
                _p3_write_file_atomic "${p3p_run_init}/wifi-channel" "$p3p_wch_val" 022 || true
                ;;
        esac
    fi

    # Skip blocking whole-FS `sync` on clean steady-state boots (`migrated=0`, `wifi_psk=restored`,
    # all persist directories already present — saves ~110 ms before `mzdd` + `mzd-guest`!).
    if [ "$p3p_dir_mode" != "1" ] && [ "$p3p_dirty" -eq 1 ]; then
        sync
    fi

    # Publish active marker atomically for mzdd, settle-boot.sh, and diagnostics.
    p3p_marker="${p3p_run_init}/p3-persist-active"
    p3p_marker_tmp="${p3p_marker}.tmp.$$"
    rm -f "$p3p_marker_tmp" 2>/dev/null || true
    if [ -L "$p3p_marker" ] || [ -d "$p3p_marker" ]; then
        echo "MZD_P3_PERSIST_FAIL: refusing non-regular marker $p3p_marker" >&2
        _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" "$p3p_bm_mzd" "$p3p_sh_dst" "$p3p_bm_sh"
        return 1
    fi
    if ! (
        umask 022
        printf 'mnt=%s\npersist_dir=%s\ndev=%s\n' "$p3p_mnt" "$p3p_root" "$p3p_dev" > "$p3p_marker_tmp"
    ) 2>/dev/null || ! mv -f "$p3p_marker_tmp" "$p3p_marker" 2>/dev/null; then
        rm -f "$p3p_marker_tmp" 2>/dev/null || true
        echo "MZD_P3_PERSIST_FAIL: failed stamping $p3p_marker" >&2
        _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" "$p3p_bm_mzd" "$p3p_sh_dst" "$p3p_bm_sh"
        return 1
    fi

    if [ "$p3p_is_rw" -eq 1 ]; then
        _p3_write_file_atomic "${p3p_run_init}/p4-rw-ready" "dev=${p3p_dev} mnt=${p3p_mnt}" 022 || true
        MZD_P3_PERSIST_DEFERRED_RW=0
        p3p_mode_lbl="rw"
    else
        MZD_P3_PERSIST_DEFERRED_RW=1
        p3p_mode_lbl="ro_deferred_rw"
    fi

    echo "MZD_P3_PERSIST_OK: dev=${p3p_dev} mnt=${p3p_mnt} mode=${p3p_mode_lbl} wifi_psk=${p3p_psk_mode}"
    return 0
}

# Resolve POSIX TZ cleanly: cmdline -> persisted data_dir file -> UTC0.
# NEVER hardcodes Madison / CST6CDT.
resolve_timezone() {
    cmdline_tz="$1"
    data_dir="$2"

    if validate_posix_tz "$cmdline_tz"; then
        printf '%s\n' "$cmdline_tz"
        return 0
    fi

    if [ -n "$data_dir" ]; then
        for cand in "$data_dir/greenlight-data/timezone" "$data_dir/etc/TZ"; do
            if [ -f "$cand" ] && [ ! -L "$cand" ] && [ -r "$cand" ]; then
                val=$(head -n 1 "$cand" 2>/dev/null | tr -d '\r\n ')
                if validate_posix_tz "$val"; then
                    printf '%s\n' "$val"
                    return 0
                fi
            fi
        done
    fi

    printf 'UTC0\n'
}

# Read per-car CSPRNG WPA2 PSK from /run/mzd-init/wifi-psk or optional data_dir, falling back
# to a fresh BusyBox-universal CSPRNG passphrase (NEVER a hardcoded static passphrase!).
read_wifi_psk() {
    data_dir="$1"
    for cand in "/run/mzd-init/wifi-psk" "/run/mzd-init/wifi.psk" "$data_dir/greenlight-data/wifi_psk"; do
        if [ -f "$cand" ] && [ ! -L "$cand" ] && [ -r "$cand" ]; then
            val=$(head -n 1 "$cand" 2>/dev/null | tr -d '\r\n')
            if validate_wifi_psk "$val"; then
                printf '%s\n' "$val"
                return 0
            fi
        fi
    done
    # BusyBox + POSIX-universal CSPRNG fallback (zero hardcoded PSK, works without GNU/DESKTOP od)
    fallback=$(LC_ALL=C tr -dc 'A-Za-z0-9' < /dev/urandom 2>/dev/null | head -c 20 || true)
    if validate_wifi_psk "$fallback"; then
        printf '%s\n' "$fallback"
        return 0
    fi
    return 1
}

# Dynamically discover the authoritative `imx-drm` KMS device node via sysfs (never hardcodes
# a card index; skips renderD* and etnaviv GPU-only nodes).
# Usage: discover_imx_drm_node [sys_drm_root] [dev_dri_root]
discover_imx_drm_node() {
    drm_sys="${1:-/sys/class/drm}"
    drm_dev="${2:-/dev/dri}"
    [ -d "$drm_sys" ] || return 1
    for card_dir in "$drm_sys"/card[0-9]*; do
        [ -d "$card_dir" ] || continue
        card_name="${card_dir##*/}"
        case "$card_name" in
            *-*) continue ;;
        esac
        uevent="$card_dir/device/uevent"
        [ -r "$uevent" ] || continue
        while IFS= read -r _drm_line || [ -n "$_drm_line" ]; do
            case "$_drm_line" in
                DRIVER=imx-drm|OF_COMPATIBLE_0=fsl,imx-drm)
                    printf '%s/%s\n' "$drm_dev" "$card_name"
                    return 0
                    ;;
            esac
        done < "$uevent"
    done
    return 1
}

# Atomically acquire a directory-based lock with PID tracking & stale-lock recovery.
# Used to serialize all brief RW mounts of MZD_BOOT_DEV (settle-boot.sh <-> drive-diag.sh)
# and concurrent PSK initialization across init subshells.
# Usage: acquire_cmuboot_rw_lock <lock_dir> [max_wait_ds]
acquire_cmuboot_rw_lock() {
    lk_dir="${1:-${MZD_CMUBOOT_LOCK_DIR:-/run/mzd-init/cmuboot-rw.lock}}"
    lk_wait="${2:-50}"
    case "$lk_wait" in
        ''|*[!0-9]*) lk_wait=50 ;;
    esac
    mkdir -p "$(dirname "$lk_dir")" 2>/dev/null || true
    lk_reclaim="${lk_dir}.reclaim"
    lk_i=0
    lk_dead_pid=""
    lk_dead_ticks=0
    lk_nopid_ticks=0
    while [ "$lk_i" -lt "$lk_wait" ]; do
        if mkdir "$lk_dir" 2>/dev/null; then
            # Double-guard with POSIX shell noclobber (kernel O_CREAT|O_EXCL in builtin) so
            # non-atomic external `mkdir` implementations (e.g. uutils-coreutils 0.10.0 on
            # Ubuntu 26.04, which can return 0 to multiple racing callers) can NEVER grant
            # the lock to two concurrent processes!
            if ( set -C; umask 077; printf '%s\n' "$$" > "$lk_dir/.owner" ) 2>/dev/null; then
                # Publish PID atomically via temp file + rename so contenders never see a 0-byte pid file.
                ( umask 077 && printf '%s\n' "$$" > "$lk_dir/.pid.$$" && mv -f "$lk_dir/.pid.$$" "$lk_dir/pid" ) 2>/dev/null || true
                return 0
            fi
        fi
        # Stale lock check: require consecutive observations of the SAME dead PID (or prolonged missing
        # pid) AND serialize reclamation via an atomic O_CREAT|O_EXCL reclaim token so a contender can
        # never destroy a freshly-acquired live holder's lock under multi-contender scheduling races.
        lk_pid=""
        if [ -f "$lk_dir/pid" ] && [ ! -L "$lk_dir/pid" ]; then
            lk_pid=$(head -n 1 "$lk_dir/pid" 2>/dev/null | tr -d '\r\n ')
        fi
        case "$lk_pid" in
            ''|*[!0-9]*)
                lk_dead_pid=""
                lk_dead_ticks=0
                if [ -d "$lk_dir" ]; then
                    lk_nopid_ticks=$((lk_nopid_ticks + 1))
                    if [ "$lk_nopid_ticks" -ge 15 ]; then
                        # Orphaned empty/corrupt lock dir left by hard kill before pid file write
                        if ( set -C; umask 077; printf '%s\n' "$$" > "$lk_reclaim" ) 2>/dev/null; then
                            lk_pid_now=""
                            if [ -f "$lk_dir/pid" ] && [ ! -L "$lk_dir/pid" ]; then
                                lk_pid_now=$(head -n 1 "$lk_dir/pid" 2>/dev/null | tr -d '\r\n ')
                            fi
                            case "$lk_pid_now" in
                                ''|*[!0-9]*)
                                    lk_stale="${lk_dir}.stale.$$"
                                    rm -rf "$lk_stale" 2>/dev/null || true
                                    if mv "$lk_dir" "$lk_stale" 2>/dev/null; then
                                        rm -rf "$lk_stale" 2>/dev/null || true
                                    fi
                                    ;;
                            esac
                            rm -f "$lk_reclaim" 2>/dev/null || true
                        fi
                        lk_nopid_ticks=0
                        lk_i=$((lk_i + 1))
                        continue
                    fi
                else
                    lk_nopid_ticks=0
                    lk_i=$((lk_i + 1))
                    continue
                fi
                ;;
            *)
                lk_nopid_ticks=0
                if ! kill -0 "$lk_pid" 2>/dev/null; then
                    if [ "$lk_pid" = "$lk_dead_pid" ]; then
                        lk_dead_ticks=$((lk_dead_ticks + 1))
                    else
                        lk_dead_pid="$lk_pid"
                        lk_dead_ticks=1
                    fi
                    if [ "$lk_dead_ticks" -ge 2 ]; then
                        if ( set -C; umask 077; printf '%s\n' "$$" > "$lk_reclaim" ) 2>/dev/null; then
                            lk_pid_now=""
                            if [ -f "$lk_dir/pid" ] && [ ! -L "$lk_dir/pid" ]; then
                                lk_pid_now=$(head -n 1 "$lk_dir/pid" 2>/dev/null | tr -d '\r\n ')
                            fi
                            if [ "$lk_pid_now" = "$lk_pid" ] && ! kill -0 "$lk_pid" 2>/dev/null; then
                                lk_stale="${lk_dir}.stale.$$"
                                rm -rf "$lk_stale" 2>/dev/null || true
                                if mv "$lk_dir" "$lk_stale" 2>/dev/null; then
                                    rm -rf "$lk_stale" 2>/dev/null || true
                                fi
                            fi
                            rm -f "$lk_reclaim" 2>/dev/null || true
                        fi
                        lk_dead_pid=""
                        lk_dead_ticks=0
                        lk_i=$((lk_i + 1))
                        continue
                    fi
                else
                    lk_dead_pid=""
                    lk_dead_ticks=0
                fi
                ;;
        esac
        usleep 100000 2>/dev/null || sleep 0.1 2>/dev/null || sleep 1
        lk_i=$((lk_i + 1))
    done
    return 1
}

# Release an acquired cmuboot RW lock directory (only if proven owned by current PID).
release_cmuboot_rw_lock() {
    lk_dir="${1:-${MZD_CMUBOOT_LOCK_DIR:-/run/mzd-init/cmuboot-rw.lock}}"
    [ -d "$lk_dir" ] || return 0
    lk_owned=0
    if [ -f "$lk_dir/.owner" ] && [ ! -L "$lk_dir/.owner" ]; then
        lk_owner=$(head -n 1 "$lk_dir/.owner" 2>/dev/null | tr -d '\r\n ')
        [ "$lk_owner" = "$$" ] || return 0
        lk_owned=1
    fi
    if [ -f "$lk_dir/pid" ] && [ ! -L "$lk_dir/pid" ]; then
        lk_pid=$(head -n 1 "$lk_dir/pid" 2>/dev/null | tr -d '\r\n ')
        [ "$lk_pid" = "$$" ] || return 0
        lk_owned=1
    fi
    [ "$lk_owned" -eq 1 ] || return 0
    # Atomically move lock dir aside before recursive delete so contenders never observe a half-deleted dir.
    # Never fall back to a blind `rm -rf "$lk_dir"` if `mv` loses a race against another remover/acquirer!
    lk_rel="${lk_dir}.rel.$$"
    rm -rf "$lk_rel" 2>/dev/null || true
    if mv "$lk_dir" "$lk_rel" 2>/dev/null; then
        rm -rf "$lk_rel" 2>/dev/null || true
    fi
    return 0
}

# Race-free single-writer WPA2-PSK initializer:
# Serializes concurrent hostapd / sidecar / persist callers via atomic lock + .tmp -> mv,
# guaranteeing every consumer observes the exact same per-boot/per-car CSPRNG PSK!
# Usage: ensure_atomic_wifi_psk [psk_file] [data_dir] [lock_dir]
ensure_atomic_wifi_psk() {
    ep_file="${1:-/run/mzd-init/wifi-psk}"
    ep_data="${2:-}"
    ep_lock="${3:-/run/mzd-init/wifi-psk.lock}"

    if [ -f "$ep_file" ] && [ ! -L "$ep_file" ] && [ -r "$ep_file" ]; then
        ep_cur=$(head -n 1 "$ep_file" 2>/dev/null | tr -d '\r\n')
        if validate_wifi_psk "$ep_cur"; then
            printf '%s\n' "$ep_cur"
            return 0
        fi
    fi

    if ! acquire_cmuboot_rw_lock "$ep_lock" 30; then
        # Fail closed if lock acquisition timed out: return already-published PSK if present,
        # otherwise refuse to write unlocked so two callers can never diverge.
        if [ -f "$ep_file" ] && [ ! -L "$ep_file" ] && [ -r "$ep_file" ]; then
            ep_cur=$(head -n 1 "$ep_file" 2>/dev/null | tr -d '\r\n')
            if validate_wifi_psk "$ep_cur"; then
                printf '%s\n' "$ep_cur"
                return 0
            fi
        fi
        return 1
    fi

    # Re-check inside lock in case a concurrent caller just published the PSK
    if [ -f "$ep_file" ] && [ ! -L "$ep_file" ] && [ -r "$ep_file" ]; then
        ep_cur=$(head -n 1 "$ep_file" 2>/dev/null | tr -d '\r\n')
        if validate_wifi_psk "$ep_cur"; then
            release_cmuboot_rw_lock "$ep_lock"
            printf '%s\n' "$ep_cur"
            return 0
        fi
    fi

    ep_val=$(read_wifi_psk "$ep_data" || true)
    if validate_wifi_psk "$ep_val"; then
        ep_dir=$(dirname "$ep_file")
        mkdir -p "$ep_dir" 2>/dev/null || true
        ep_tmp="${ep_file}.tmp.$$"
        rm -f "$ep_tmp" 2>/dev/null || true
        if ( umask 077 && printf '%s\n' "$ep_val" > "$ep_tmp" ) 2>/dev/null; then
            mv -f "$ep_tmp" "$ep_file" 2>/dev/null || rm -f "$ep_tmp" 2>/dev/null || true
        fi
        release_cmuboot_rw_lock "$ep_lock"
        printf '%s\n' "$ep_val"
        return 0
    fi

    release_cmuboot_rw_lock "$ep_lock"
    return 1
}

# Derive deterministic dual-boot-isolated Bluetooth BD_ADDR from wlan0 MAC:
# 48-bit subtract-1 with borrow PLUS IEEE locally-administered unicast bit (b0 = (b0 | 0x02) & 0xfe)
# so fresh cars never collide with Stock Mazda's factory BT BD_ADDR or clobber Stock's iOS LinkKey!
compute_bt_mac_from_wlan_mac() {
    wmac="$1"
    validate_bt_mac "$wmac" || return 1
    old_ifs="$IFS"
    IFS=":"
    # shellcheck disable=SC2086
    set -- $wmac
    IFS="$old_ifs"
    [ "$#" -eq 6 ] || return 1
    b0=$(( (0x$1 | 0x02) & 0xfe ))
    b1=$((0x$2))
    b2=$((0x$3))
    b3=$((0x$4))
    b4=$((0x$5))
    b5=$((0x$6))
    if [ "$b5" -gt 0 ]; then
        b5=$((b5 - 1))
    else
        b5=255
        if [ "$b4" -gt 0 ]; then
            b4=$((b4 - 1))
        else
            b4=255
            if [ "$b3" -gt 0 ]; then
                b3=$((b3 - 1))
            else
                b3=255
                if [ "$b2" -gt 0 ]; then
                    b2=$((b2 - 1))
                else
                    b2=255
                fi
            fi
        fi
    fi
    res=$(printf '%02X:%02X:%02X:%02X:%02X:%02X' "$b0" "$b1" "$b2" "$b3" "$b4" "$b5")
    validate_bt_mac "$res" || return 1
    printf '%s\n' "$res"
}

# Resolve expected local Bluetooth adapter BD_ADDR for cold-boot WL1285Q 0xFC06 programming (#41/#42):
#   1. Bonded adapter directory under <bluez_dir>/<ADAPTER_MAC>/<PEER>/info (instant from vault/Live-USB/boot1)
#   2. Sole valid-MAC adapter directory under <bluez_dir>/<ADAPTER_MAC>
#   3. Factory wlan0 MAC - 1 read from <wlan_addr_file>
find_expected_bt_adapter_mac() {
    bluez_dir="${1:-/var/lib/bluetooth}"
    wlan_addr_file="${2:-/sys/class/net/wlan0/address}"
    fallback_adapter=""
    adapter_count=0

    if [ -d "$bluez_dir" ]; then
        for ad in "$bluez_dir"/*; do
            [ -d "$ad" ] && [ ! -L "$ad" ] || continue
            cand=$(basename "$ad")
            validate_bt_mac "$cand" || continue
            upper=$(printf '%s' "$cand" | tr 'a-f' 'A-F')
            adapter_count=$((adapter_count + 1))
            fallback_adapter="$upper"
            for info in "$ad"/*/info; do
                [ -f "$info" ] && [ ! -L "$info" ] && [ -r "$info" ] || continue
                if grep -Eq '^(\[LinkKey\]|Paired=true)$' "$info" 2>/dev/null; then
                    printf '%s\n' "$upper"
                    return 0
                fi
            done
        done
        if [ "$adapter_count" -eq 1 ] && [ -n "$fallback_adapter" ]; then
            printf '%s\n' "$fallback_adapter"
            return 0
        fi
    fi

    if [ -f "$wlan_addr_file" ] && [ ! -L "$wlan_addr_file" ] && [ -r "$wlan_addr_file" ]; then
        wmac=$(head -n 1 "$wlan_addr_file" 2>/dev/null | tr -d '\r\n ')
        if bmac=$(compute_bt_mac_from_wlan_mac "$wmac"); then
            printf '%s\n' "$bmac"
            return 0
        fi
    fi

    return 1
}

# Deterministically program TI WL1285Q BD_ADDR via in-tree `mzd-carrier bt-addr` (#47/#50):
#   1. Resolve expected Mazda adapter BD_ADDR (/var/lib/bluetooth bonded dir or wlan0 MAC - 1).
#   2. Invoke pure-libc AF_BLUETOOTH MGMT helper `mzd-carrier bt-addr --index 0 --timeout-ms 8000 <MAC>`
#      (handles absent hci0 poll, HCI_UNCONFIGURED serdev, configured HCI_AUTO_OFF, and warm 0 ms no-op
#      with zero btmgmt/libreadline/libtinfo/mkfifo dependencies!).
sync_bt_public_addr() {
    s_bluez_dir="${1:-/var/lib/bluetooth}"
    s_wlan_addr="${2:-/sys/class/net/wlan0/address}"
    s_boot_bin="${MZD_BOOT_BIN:-/bin/mzd-carrier}"
    s_no_sleep="${MZD_BT_TEST_NO_SLEEP:-0}"
    s_bt_log="${TMPDIR:-/tmp}/bt-addr.log"

    [ -x "$s_boot_bin" ] || return 0

    s_target_bt=$(find_expected_bt_adapter_mac "$s_bluez_dir" "$s_wlan_addr" 2>/dev/null || true)
    if [ -z "$s_target_bt" ]; then
        s_j=0
        while [ "$s_j" -lt 75 ]; do
            [ -r "$s_wlan_addr" ] && break
            [ "$s_no_sleep" = "1" ] && break
            usleep 20000
            s_j=$((s_j + 1))
        done
        s_target_bt=$(find_expected_bt_adapter_mac "$s_bluez_dir" "$s_wlan_addr" 2>/dev/null || true)
    fi

    if [ -z "$s_target_bt" ] || ! validate_bt_mac "$s_target_bt"; then
        echo "BT_ADDR_SYNC_WARN: target MAC unavailable (bluez=${s_bluez_dir} wlan_addr=${s_wlan_addr})" >&2
        return 0
    fi

    s_bt_rc=0
    s_bt_out=$("$s_boot_bin" bt-addr --index 0 --timeout-ms 8000 "$s_target_bt" 2>"$s_bt_log") || s_bt_rc=$?
    if [ "$s_bt_rc" -eq 0 ]; then
        [ -n "$s_bt_out" ] && printf '%s\n' "$s_bt_out"
        case "$s_bt_out" in
            *changed=1*)
                echo "BT_BDADDR_PROGRAMMED: hci0 addr=${s_target_bt} target=${s_target_bt}"
                ;;
        esac
    else
        s_bt_err=$(head -n 2 "$s_bt_log" 2>/dev/null | tr '\r\n' '  ' || true)
        echo "BT_ADDR_SYNC_FAIL: target=${s_target_bt} rc=${s_bt_rc} detail=${s_bt_err:-<no stderr>}" >&2
    fi
    return 0
}

# Portable microsecond sleep helper (uses BusyBox usleep on target; no-op when 0 or absent on host tests).
_sleep_us() {
    s_us="$1"
    case "$s_us" in
        ""|0|*[!0-9]*) return 0 ;;
    esac
    if command -v usleep >/dev/null 2>&1; then
        usleep "$s_us" 2>/dev/null || true
    fi
}

# Pulse DO_WDI (gpio-84 = GPIO3_IO20) once: 1 -> 500 us -> 0 (matches SmWatchdog::touch).
pulse_hw_wdi() {
    w_gpio_root="${1:-/sys/class/gpio}"
    w_pulse_us="${2:-500}"
    w_val="${w_gpio_root}/gpio84/value"
    if [ -w "$w_val" ]; then
        printf '1\n' > "$w_val" 2>/dev/null || true
        _sleep_us "$w_pulse_us"
        printf '0\n' > "$w_val" 2>/dev/null || true
        return 0
    fi
    return 1
}

_gnss_init_log() {
    _gg_line="$1"
    printf '%s\n' "$_gg_line"
    if [ -n "${MZD_INIT_LOG:-}" ] && [ ! -L "$MZD_INIT_LOG" ]; then
        printf '%s\n' "$_gg_line" >> "$MZD_INIT_LOG" 2>/dev/null || true
    fi
}

_gnss_export_pin() {
    _ge_root="$1"
    _ge_pin="$2"
    if [ ! -d "${_ge_root}/gpio${_ge_pin}" ] \
        && [ -f "${_ge_root}/export" ] \
        && [ ! -L "${_ge_root}/export" ] \
        && [ -w "${_ge_root}/export" ]; then
        printf '%s\n' "$_ge_pin" > "${_ge_root}/export" 2>/dev/null || true
    fi
}

_gnss_write_attr() {
    _gw_path="$1"
    _gw_val="$2"
    if [ ! -f "$_gw_path" ] || [ -L "$_gw_path" ] || [ ! -w "$_gw_path" ]; then
        return 1
    fi
    printf '%s\n' "$_gw_val" > "$_gw_path" 2>/dev/null
}

# Runtime board-revision strap-aware GNSS GPIO initialization (Legacy ST Teseo II vs WCP u-blox NEO-M8L):
# - Reads hardware straps DI_TP1056 (gpio-115 = GPIO4_IO19, DI0_PIN3) and DI_TP1029
#   (gpio-135 = GPIO5_IO07, DISP0_DAT13), left muxed ALT5 GPIO inputs by IBC 1.68.21,
#   explicitly forcing both directions to `in` before reading.
# - Legacy ST Teseo II (tp1056=0 && tp1029=0): gpio-161 (reset) -> low, gpio-83 (power) -> high.
# - WCP u-blox NEO-M8L (tp1056=1 || tp1029=1): gpio-83 (reset) -> low, gpio-161 (power) -> high.
# - Fail-safe: if either strap is missing, unreadable, non-binary, or control pins cannot be
#   driven, logs clearly and returns 0 without touching gpio-83 or gpio-161.
# Usage: init_gnss_board_gpio [gpio_root]
init_gnss_board_gpio() {
    gg_root="${1:-/sys/class/gpio}"

    _gnss_export_pin "$gg_root" 115
    _gnss_export_pin "$gg_root" 135

    gg_d115="${gg_root}/gpio115/direction"
    gg_d135="${gg_root}/gpio135/direction"
    gg_v115="${gg_root}/gpio115/value"
    gg_v135="${gg_root}/gpio135/value"

    if [ ! -d "${gg_root}/gpio115" ] || [ ! -d "${gg_root}/gpio135" ] \
        || [ ! -f "$gg_v115" ] || [ -L "$gg_v115" ] || [ ! -r "$gg_v115" ] \
        || [ ! -f "$gg_v135" ] || [ -L "$gg_v135" ] || [ ! -r "$gg_v135" ]; then
        _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (missing or unreadable straps gpio115/gpio135 under ${gg_root})"
        return 0
    fi

    if ! _gnss_write_attr "$gg_d115" "in" || ! _gnss_write_attr "$gg_d135" "in"; then
        _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (unable to set direction=in on gpio115/gpio135 under ${gg_root})"
        return 0
    fi

    gg_tp1056=$(tr -d ' \t\r\n' < "$gg_v115" 2>/dev/null || true)
    gg_tp1029=$(tr -d ' \t\r\n' < "$gg_v135" 2>/dev/null || true)

    case "$gg_tp1056" in
        0|1) ;;
        *)
            _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (invalid non-binary strap value for tp1056/tp1029)"
            return 0
            ;;
    esac
    case "$gg_tp1029" in
        0|1) ;;
        *)
            _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (invalid non-binary strap value for tp1056/tp1029)"
            return 0
            ;;
    esac

    _gnss_export_pin "$gg_root" 83
    _gnss_export_pin "$gg_root" 161

    gg_d83="${gg_root}/gpio83/direction"
    gg_d161="${gg_root}/gpio161/direction"

    if [ ! -d "${gg_root}/gpio83" ] || [ ! -d "${gg_root}/gpio161" ] \
        || [ ! -f "$gg_d83" ] || [ -L "$gg_d83" ] || [ ! -w "$gg_d83" ] \
        || [ ! -f "$gg_d161" ] || [ -L "$gg_d161" ] || [ ! -w "$gg_d161" ]; then
        _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (missing or unwritable gpio83/gpio161 under ${gg_root})"
        return 0
    fi

    if [ "$gg_tp1056" = "0" ] && [ "$gg_tp1029" = "0" ]; then
        if ! _gnss_write_attr "$gg_d161" "low" || ! _gnss_write_attr "$gg_d83" "high"; then
            _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (failed driving gpio83/gpio161 for rev=legacy-teseo2)"
            return 0
        fi
        _gnss_init_log "mzd-init: GNSS_GPIO_INIT rev=legacy-teseo2 tp1056=0 tp1029=0 gpio83=high gpio161=low"
    else
        if ! _gnss_write_attr "$gg_d83" "low" || ! _gnss_write_attr "$gg_d161" "high"; then
            _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (failed driving gpio83/gpio161 for rev=wcp-ublox-m8l)"
            return 0
        fi
        _gnss_init_log "mzd-init: GNSS_GPIO_INIT rev=wcp-ublox-m8l tp1056=${gg_tp1056} tp1029=${gg_tp1029} gpio83=low gpio161=high"
    fi
    return 0
}

# Cold Direct-IBC GPIO safety initialization (Issue #46):
# - DI_ACC_SENSE (gpio-106 = GPIO4_IO10): IBC 1.68.21 leaves GDIR=1, DR=0 (OUTPUT-LOW!).
#   Export via sysfs and switch to direction=in BEFORE mzdd starts (NOT DTS gpio-hog,
#   which would claim the line exclusively and return -EBUSY to sysfs/prewake.rs).
# - MFi 2.0C Reset (gpio-16 = GPIO1_IO16): IBC 1.68.21 leaves GDIR=1, DR=0 (HELD IN RESET!)
#   for ~700 ms from power-on; release to output-high at T=0 so MFi wakes before CarPlay auth.
# - DO_WDI (gpio-84 = GPIO3_IO20): export as output-low and emit one immediate watchdog pulse
#   at T=0 so external hardware WDI never approaches its ~4.7 s reset ceiling.
# - Onboard GNSS (gpio-83 / gpio-161): detect board revision via straps gpio-115 (DI_TP1056)
#   and gpio-135 (DI_TP1029) and release reset / assert power for Legacy Teseo II or WCP NEO-M8L.
init_cold_gpio_safety() {
    g_root="${1:-/sys/class/gpio}"
    g_pulse_us="${2:-500}"

    if [ ! -d "${g_root}/gpio106" ] && [ -w "${g_root}/export" ]; then
        printf '106\n' > "${g_root}/export" 2>/dev/null || true
    fi
    if [ -w "${g_root}/gpio106/direction" ]; then
        printf 'in\n' > "${g_root}/gpio106/direction" 2>/dev/null || true
    fi

    if [ ! -d "${g_root}/gpio16" ] && [ -w "${g_root}/export" ]; then
        printf '16\n' > "${g_root}/export" 2>/dev/null || true
    fi
    if [ -w "${g_root}/gpio16/direction" ]; then
        printf 'high\n' > "${g_root}/gpio16/direction" 2>/dev/null || true
    fi

    if [ ! -d "${g_root}/gpio84" ] && [ -w "${g_root}/export" ]; then
        printf '84\n' > "${g_root}/export" 2>/dev/null || true
    fi
    if [ -w "${g_root}/gpio84/direction" ]; then
        printf 'low\n' > "${g_root}/gpio84/direction" 2>/dev/null || true
    fi
    pulse_hw_wdi "$g_root" "$g_pulse_us" || true
    init_gnss_board_gpio "$g_root" || true
}

# Early DO_WDI background safety kicker:
# Keeps pulsing gpio-84 every ~1.0 s until `mzdd` publishes a regular non-symlink
# healthy marker (/run/mzd/healthy), proving the daemon's own 400 ms WDI + VIP loop is live.
# Usage: run_early_wdi_kicker [gpio_root] [health_file] [interval_us] [max_ticks] [pulse_us]
run_early_wdi_kicker() {
    k_gpio_root="${1:-/sys/class/gpio}"
    k_health="${2:-/run/mzd/healthy}"
    k_interval_us="${3:-1000000}"
    k_max_ticks="${4:-0}"
    k_pulse_us="${5:-500}"
    k_tick=0

    while true; do
        if [ -f "$k_health" ] && [ ! -L "$k_health" ] && [ -s "$k_health" ]; then
            return 0
        fi
        pulse_hw_wdi "$k_gpio_root" "$k_pulse_us" || true
        k_tick=$((k_tick + 1))
        if [ "$k_max_ticks" -gt 0 ] && [ "$k_tick" -ge "$k_max_ticks" ]; then
            return 0
        fi
        _sleep_us "$k_interval_us"
    done
}

# Validate an IPv4 address strictly inside the CarPlay AP DHCP pool (192.168.100.100..200).
# Rejects gateway (.1), out-of-range octets, leading zeroes, and non-numeric strings.
validate_carplay_dhcp_ip() {
    dip="$1"
    case "$dip" in
        192.168.100.*) ;;
        *) return 1 ;;
    esac
    d_last="${dip#192.168.100.}"
    case "$d_last" in
        ""|0*|*[!0-9]*) return 1 ;;
    esac
    [ "$d_last" -ge 100 ] && [ "$d_last" -le 200 ] || return 1
    return 0
}

# Validate a unicast client MAC address for udhcpd static_lease (non-zero, non-broadcast,
# multicast bit 0 clear). Prints normalized lowercase aa:bb:cc:dd:ee:ff on success.
validate_unicast_client_mac() {
    umac="$1"
    validate_bt_mac "$umac" || return 1
    u_first="${umac%%:*}"
    [ $(( (0x$u_first) & 1 )) -eq 0 ] || return 1
    printf '%s\n' "$(printf '%s' "$umac" | tr 'A-F' 'a-f')"
    return 0
}

# Disable IPv6 Duplicate Address Detection strictly on the isolated local CarPlay AP interface
# (default /proc/sys/net/ipv6/conf/wlan0) BEFORE bringing the link UP so fe80:: transitions
# non-tentative in <1 ms instead of waiting 1.0-1.5 s for DAD expiry.
# Usage: configure_wlan0_ipv6_nodad [proc_ipv6_conf_dir]
configure_wlan0_ipv6_nodad() {
    nd_dir="${1:-/proc/sys/net/ipv6/conf/wlan0}"
    [ -d "$nd_dir" ] || return 0
    for nd_knob in disable_ipv6 accept_dad dad_transmits enhanced_dad autoconf; do
        nd_file="${nd_dir}/${nd_knob}"
        if [ -w "$nd_file" ]; then
            printf '0\n' > "$nd_file" 2>/dev/null || true
        fi
    done
    return 0
}

# Detect BusyBox udhcpd `-a MSEC` support: on our isolated 1-hop CarPlay AP, passing `-a 0`
# eliminates the default 2000 ms arpping() stall on cold DHCPDISCOVER -> DHCPOFFER (~7 ms!).
# Usage: udhcpd_fast_args [udhcpd_bin]
udhcpd_fast_args() {
    uf_bin="${1:-/bin/udhcpd}"
    [ -x "$uf_bin" ] || return 0
    uf_help=$("$uf_bin" --help 2>&1 || true)
    case "$uf_help" in
        *"-a "*) printf '%s\n' "-a 0" ;;
    esac
    return 0
}

# Return 0 iff this is a steady-state paired Path A boot safe for RO-first early direct-MGMT radio
# launch (ZERO forks, strictly fail-closed on symlinks):
#   - Not Live-USB Try (`MZD_LIVE_USB_BOOT != 1`)
#   - Non-symlink regular non-empty `homekit.bin` & `bt-last.txt` under `$cp_dir`
#   - At least one non-symlink `<ADAPTER>/<PEER>/info` containing `[LinkKey]` under `$bt_dir`
# Unpaired Boot #1 (no `homekit.bin` or no bonded `[LinkKey]`) returns 1 and stays on the standard
# post-`p4-rw-ready` `dbus` -> `bluetoothd` -> `cprxd` bring-up path.
# Usage: is_steady_state_paired_boot [bluez_dir] [carplay_dir] [live_usb_flag]
is_steady_state_paired_boot() {
    _sp_bt="${1:-/var/lib/bluetooth}"
    _sp_cp="${2:-/var/lib/greenlight/carplay}"
    _sp_live="${3:-${MZD_LIVE_USB_BOOT:-0}}"
    [ "$_sp_live" != "1" ] || return 1
    [ -d "$_sp_cp" ] && [ ! -L "$_sp_cp" ] || return 1
    [ -s "${_sp_cp}/homekit.bin" ] && [ ! -L "${_sp_cp}/homekit.bin" ] || return 1
    [ -s "${_sp_cp}/bt-last.txt" ] && [ ! -L "${_sp_cp}/bt-last.txt" ] || return 1
    [ -d "$_sp_bt" ] && [ ! -L "$_sp_bt" ] || return 1

    for _sp_ad in "$_sp_bt"/*; do
        [ -d "$_sp_ad" ] && [ ! -L "$_sp_ad" ] || continue
        for _sp_peer in "$_sp_ad"/*; do
            [ -d "$_sp_peer" ] && [ ! -L "$_sp_peer" ] || continue
            _sp_info="${_sp_peer}/info"
            [ -f "$_sp_info" ] && [ ! -L "$_sp_info" ] && [ -r "$_sp_info" ] || continue
            while IFS= read -r _sp_ln || [ -n "$_sp_ln" ]; do
                case "$_sp_ln" in
                    "[LinkKey]"*) return 0 ;;
                esac
            done < "$_sp_info"
        done
    done
    return 1
}

# Build runtime udhcpd.conf atomically with validated persisted `static_lease <mac> <ip>` lines
# restored from /var/lib/greenlight/carplay/dhcp-leases.txt and an authoritative `notify_file`
# hook (`udhcpd-lease-sync.sh`) so BusyBox udhcpd persists new client leases automatically and
# replies DHCP ACK in ~30 ms on iOS INIT-REBOOT instead of DHCP NAK (+2.5 s backoff)!
# Usage: generate_udhcpd_conf <out_conf> [leases_txt] [base_conf] [max_entries] [notify_file]
generate_udhcpd_conf() {
    gu_out="$1"
    gu_leases="${2:-/var/lib/greenlight/carplay/dhcp-leases.txt}"
    gu_base="${3:-/etc/udhcpd.conf}"
    gu_max="${4:-8}"
    gu_notify="${5:-/etc/mzd/init/udhcpd-lease-sync.sh}"

    [ -n "$gu_out" ] || return 1
    case "$gu_max" in
        ""|0|*[!0-9]*) gu_max=8 ;;
    esac

    gu_dir=$(dirname "$gu_out")
    mkdir -p "$gu_dir" 2>/dev/null || return 1
    gu_tmp="${gu_out}.tmp.$$"
    rm -f "$gu_tmp" 2>/dev/null || true

    if ! (
        umask 022
        if [ -f "$gu_base" ] && [ ! -L "$gu_base" ] && [ -r "$gu_base" ]; then
            # Copy base config excluding stale static_lease/auto_time/pidfile/notify_file so runtime config is authoritative.
            grep -Ev '^[[:space:]]*(static_lease|auto_time|pidfile|notify_file)[[:space:]]+' "$gu_base" > "$gu_tmp" 2>/dev/null || true
            printf 'auto_time 15\npidfile /run/mzd-init/udhcpd.pid\n' >> "$gu_tmp"
        else
            cat > "$gu_tmp" << 'UEOF'
interface wlan0
start 192.168.100.100
end 192.168.100.200
opt subnet 255.255.255.0
opt lease 86400
auto_time 15
pidfile /run/mzd-init/udhcpd.pid
lease_file /var/lib/misc/udhcpd.leases
UEOF
        fi

        if [ -n "$gu_notify" ] && [ "$gu_notify" != "none" ]; then
            printf 'notify_file %s\n' "$gu_notify" >> "$gu_tmp"
        fi

        if [ -f "$gu_leases" ] && [ ! -L "$gu_leases" ] && [ -r "$gu_leases" ]; then
            gu_seen_macs=" "
            gu_seen_ips=" "
            gu_cnt=0
            while read -r gu_raw_mac gu_raw_ip gu_extra; do
                [ "$gu_cnt" -lt "$gu_max" ] || break
                case "$gu_raw_mac" in
                    ""|"#"*) continue ;;
                esac
                gu_mac=$(validate_unicast_client_mac "$gu_raw_mac" 2>/dev/null || true)
                [ -n "$gu_mac" ] || continue
                validate_carplay_dhcp_ip "$gu_raw_ip" || continue
                case "$gu_seen_macs" in
                    *" $gu_mac "*) continue ;;
                esac
                case "$gu_seen_ips" in
                    *" $gu_raw_ip "*) continue ;;
                esac
                printf 'static_lease %s %s\n' "$gu_mac" "$gu_raw_ip" >> "$gu_tmp"
                gu_seen_macs="${gu_seen_macs}${gu_mac} "
                gu_seen_ips="${gu_seen_ips}${gu_raw_ip} "
                gu_cnt=$((gu_cnt + 1))
            done < "$gu_leases"
        fi
    ); then
        rm -f "$gu_tmp" 2>/dev/null || true
        return 1
    fi

    mv -f "$gu_tmp" "$gu_out" 2>/dev/null || {
        rm -f "$gu_tmp" 2>/dev/null || true
        return 1
    }
    return 0
}

# Trigger immediate udhcpd lease flush (SIGUSR1 -> write_leases + notify_file) and direct
# belt-and-suspenders `udhcpd-lease-sync.sh` run after `p4-rw-ready` so leases granted while `p4`
# was RO persist cleanly to `/var/lib/greenlight/carplay/dhcp-leases.txt` (0 writes if unchanged!).
# Usage: trigger_udhcpd_lease_sync [pidfile] [lease_file] [sync_script] [dst_file]
trigger_udhcpd_lease_sync() {
    _tu_pidfile="${1:-/run/mzd-init/udhcpd.pid}"
    _tu_lease="${2:-/var/lib/misc/udhcpd.leases}"
    _tu_sync="${3:-/etc/mzd/init/udhcpd-lease-sync.sh}"
    _tu_dst="${4:-/var/lib/greenlight/carplay/dhcp-leases.txt}"

    if [ -f "$_tu_pidfile" ] && [ ! -L "$_tu_pidfile" ] && [ -r "$_tu_pidfile" ]; then
        IFS= read -r _tu_pid < "$_tu_pidfile" 2>/dev/null || _tu_pid=""
        _tu_pid="${_tu_pid%%[!0-9]*}"
        case "$_tu_pid" in
            ''|0|1|*[!0-9]*) ;;
            *)
                kill -USR1 "$_tu_pid" 2>/dev/null || true
                _sleep_us 50000
                ;;
        esac
    fi
    if [ -x "$_tu_sync" ] && [ ! -L "$_tu_sync" ]; then
        if ! "$_tu_sync" "$_tu_lease" "$_tu_dst" >/dev/null 2>&1; then
            echo "UDHCPD_LEASE_SYNC_WARN: $_tu_sync $_tu_lease -> $_tu_dst failed" >&2
        fi
    fi
    return 0
}

# Sanitize a single-line IEEE 802.11 AP SSID: printable ASCII (0x20..=0x7E) only,
# collapsed single spaces, trimmed, bounded to <= 32 bytes.
sanitize_wifi_ssid() {
    _ws=$(printf '%s\n' "$1" | LC_ALL=C tr -cd '\040-\176\011\012' | LC_ALL=C awk '
        { gsub(/[ \t]+/, " "); sub(/^ /, ""); sub(/ $/, "");
          if ($0 != "") { s = substr($0, 1, 32); sub(/ +$/, "", s); if (s != "") { print s; exit } } }')
    [ -n "$_ws" ] || return 1
    printf '%s\n' "$_ws"
}

# Derive an OS-agnostic 802.11 AP SSID (`<= 32` printable ASCII bytes) from an OS display name,
# mirroring `mzdd` `bt_worker.rs::derive_bt_name_from_os_name`.
derive_wifi_ssid_from_os_name() {
    _ds=$(printf '%s\n' "$1" | LC_ALL=C tr -cd '\040-\176\011\012' | LC_ALL=C awk '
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
            s = substr(f, 1, 32); sub(/ +$/, "", s)
            if (s != "") print s
            exit
        }')
    [ -n "$_ds" ] || return 1
    printf '%s\n' "$_ds"
}

# Resolve Layer-1 Wi-Fi AP SSID (`/etc/mzd/wifi-ssid` -> `/etc/mzd/guest.toml` -> `"Mazda Connect"`).
resolve_wifi_ssid() {
    _rw_etc="${1:-/etc/mzd}"
    if [ -f "${_rw_etc}/wifi-ssid" ] && [ ! -L "${_rw_etc}/wifi-ssid" ] && [ -r "${_rw_etc}/wifi-ssid" ]; then
        _rw_s=$(LC_ALL=C tr -cd '\040-\176\011\012' < "${_rw_etc}/wifi-ssid" 2>/dev/null | LC_ALL=C awk '
            { gsub(/[ \t]+/, " "); sub(/^ /, ""); sub(/ $/, "");
              if ($0 != "") { s = substr($0, 1, 32); sub(/ +$/, "", s); if (s != "") { print s; exit } } }')
        if [ -n "$_rw_s" ]; then printf '%s\n' "$_rw_s"; return 0; fi
    fi
    if [ -f "${_rw_etc}/guest.toml" ] && [ ! -L "${_rw_etc}/guest.toml" ] && [ -r "${_rw_etc}/guest.toml" ]; then
        _rw_os=$(LC_ALL=C awk '
            { sub(/\015$/, ""); sub(/^[ \t]+/, ""); sub(/[ \t]+$/, "") }
            /^$/ || /^#/ { next }
            /^\[/ { h = $0; sub(/#.*$/, "", h); sub(/[ \t]+$/, "", h); ing = (h == "[guest]"); next }
            ing && /^name[ \t]*=/ {
                v = $0; sub(/^name[ \t]*=[ \t]*/, "", v)
                if (substr(v, 1, 1) == "\"") { v = substr(v, 2); sub(/".*$/, "", v) }
                else if (substr(v, 1, 1) == "\047") { v = substr(v, 2); sub(/\047.*$/, "", v) }
                else { sub(/#.*$/, "", v); sub(/[ \t]+$/, "", v) }
                if (v != "") { print v; exit }
            }' "${_rw_etc}/guest.toml" 2>/dev/null)
        if [ -n "$_rw_os" ]; then
            if _rw_s=$(derive_wifi_ssid_from_os_name "$_rw_os"); then
                printf '%s\n' "$_rw_s"; return 0
            fi
        fi
    fi
    printf '%s\n' "Mazda Connect"
}

# Promote `/mnt/p3-persist` AND its 4 `/var` persist bind mounts from `ro` -> `rw` while keeping
# `/` strictly kernel-locked `MNT_READONLY`.
# On Linux 6.x/7.x, bind mounts cloned from an `ro` mount inherit their own per-vfsmount
# `MNT_READONLY` flag, so clearing `SB_RDONLY` on `/mnt/p3-persist` MUST be followed by clearing
# `MNT_READONLY` on each of the 4 persist bind mounts (`remount,rw,bind,noatime,nodiratime,...`).
# Usage: promote_p3_persist_bind_mounts_rw <dev> <mnt> <bt_dst> <cp_dst> <mzd_dst> <sh_dst> [proc_mounts]
promote_p3_persist_bind_mounts_rw() {
    pr_dev="$1"
    pr_mnt="$2"
    pr_bt="$3"
    pr_cp="$4"
    pr_mzd="$5"
    pr_sh="$6"
    pr_proc="${7:-${MZD_PROC_MOUNTS:-/proc/mounts}}"

    if ! is_p3_persist_mounted_rw "$pr_mnt" "$pr_proc" "$pr_dev"; then
        if ! remount_ext4_p3_persist_rw "$pr_mnt"; then
            echo "MZD_P4_RW_PROMOTE_FAIL: superblock remount RW failed for $pr_dev on $pr_mnt" >&2
            return 1
        fi
    fi
    # Defense-in-depth: if `$pr_mnt` ever carried per-vfsmount `MNT_READONLY=1`, clearing
    # `SB_RDONLY` above still leaves it `ro` until `MS_REMOUNT|MS_BIND` with `MS_RDONLY=0` runs.
    if ! is_p3_persist_mounted_rw "$pr_mnt" "$pr_proc" "$pr_dev"; then
        if ! mount -o remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec "$pr_mnt" 2>/dev/null; then
            echo "MZD_P4_RW_PROMOTE_FAIL: bind remount RW failed for $pr_dev on $pr_mnt" >&2
            return 1
        fi
    fi
    if ! is_p3_persist_mounted_rw "$pr_mnt" "$pr_proc" "$pr_dev"; then
        echo "MZD_P4_RW_PROMOTE_FAIL: $pr_mnt not RW in $pr_proc after remount" >&2
        return 1
    fi

    for _pr_bm in "$pr_bt" "$pr_cp" "$pr_mzd" "$pr_sh"; do
        [ -n "$_pr_bm" ] || continue
        if [ -L "$_pr_bm" ] || [ ! -d "$_pr_bm" ]; then
            echo "MZD_P4_RW_PROMOTE_FAIL: refusing non-directory/symlink bind mount $_pr_bm" >&2
            return 1
        fi
        if ! is_p3_persist_mounted_rw "$_pr_bm" "$pr_proc" "$pr_dev"; then
            if ! mount -o remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec "$_pr_bm" 2>/dev/null; then
                echo "MZD_P4_RW_PROMOTE_FAIL: bind remount RW failed for $_pr_bm" >&2
                return 1
            fi
        fi
    done
    return 0
}

# Background worker spawned once Frame-1 (`guest-ready`) paints on steady-state paired RO `p4`
# boots (`0 ms` delay, overlapping `guest-ready -> guest-warmed`!) or after `guest-warmed` on
# unpaired boots (`150 ms` stagger): promotes `/mnt/p3-persist` + 4 bind mounts RW (absorbing
# Toshiba MMC04G's cold-12V first-write FTL stall off the UI critical path) and atomically stamps
# `/run/mzd-init/p4-rw-ready`. Fails loudly (NEVER stamps marker on failure!).
# Usage: promote_p3_persist_rw_async <dev> <mnt> <run_init> <bt_dst> <cp_dst> <mzd_dst> <sh_dst> [proc_mounts] [delay_us]
promote_p3_persist_rw_async() {
    pa_dev="$1"
    pa_mnt="$2"
    pa_run_init="$3"
    pa_bt="$4"
    pa_cp="$5"
    pa_mzd="$6"
    pa_sh="$7"
    pa_proc="${8:-${MZD_PROC_MOUNTS:-/proc/mounts}}"
    pa_delay_us="${9:-200000}"

    if [ -n "$pa_delay_us" ] && [ "$pa_delay_us" -gt 0 ] 2>/dev/null; then
        usleep "$pa_delay_us" 2>/dev/null || true
    fi

    if ! promote_p3_persist_bind_mounts_rw "$pa_dev" "$pa_mnt" "$pa_bt" "$pa_cp" "$pa_mzd" "$pa_sh" "$pa_proc"; then
        return 1
    fi

    pa_ready="${pa_run_init}/p4-rw-ready"
    if ! _p3_write_file_atomic "$pa_ready" "dev=${pa_dev} mnt=${pa_mnt}" 022; then
        echo "MZD_P4_RW_PROMOTE_FAIL: failed stamping $pa_ready" >&2
        return 1
    fi
    boot_stage "p4_rw_ready"
    echo "MZD_P4_RW_PROMOTED_OK: dev=${pa_dev} mnt=${pa_mnt}"
    return 0
}

# Bounded wait for `/run/mzd-init/p4-rw-ready` before starting RW-requiring services
# (`bluetoothd`, unpaired `cprxd`). Rejects symlinks and logs a loud timeout diagnostic (NEVER silent!).
# Usage: wait_for_p4_rw_ready [marker_path] [max_ticks_10ms]
wait_for_p4_rw_ready() {
    wr_marker="${1:-/run/mzd-init/p4-rw-ready}"
    wr_max="${2:-800}"
    wr_i=0
    while [ "$wr_i" -lt "$wr_max" ]; do
        if [ -f "$wr_marker" ] && [ ! -L "$wr_marker" ]; then
            return 0
        fi
        usleep 10000 2>/dev/null || sleep 1
        wr_i=$((wr_i + 1))
    done
    echo "MZD_P4_RW_WAIT_TIMEOUT: ${wr_marker} not ready after $((wr_max * 10)) ms; continuing with current mount state" >&2
    return 1
}

# Verify that `media-ctl -p` topology has the i.MX6Q/D IPU2 VDIC direct 60p deinterlacer graph
# cleanly enabled:
#   ipu2_csi1:1 -> ipu2_vdic:0 [ENABLED] (and /dev/video7 IDMAC + direct weave bypass disabled)
#   ipu2_vdic:0 (720x480 field:seq-bt) -> ipu2_vdic:2 (720x480 field:none) -> ipu2_ic_prp:0 [ENABLED]
#   ipu2_ic_prpvf:0 (720x480 field:none)
# Reads `media-ctl -p` output on stdin; returns 0 iff every invariant holds.
verify_vdic_camera_topology() {
    awk '
        /^- entity [0-9]+:/ {
            cur = ""
            pad = -1
            if ($0 ~ /: ipu2_csi1 \(/) cur = "csi1"
            else if ($0 ~ /: ipu2_vdic \(/) cur = "vdic"
            else if ($0 ~ /: ipu2_ic_prp \(/) cur = "prp"
            else if ($0 ~ /: ipu2_ic_prpvf \(/) cur = "prpvf"
            next
        }
        /^[[:space:]]*pad[0-9]+:/ {
            p = $1
            sub(/^pad/, "", p)
            sub(/:.*/, "", p)
            pad = p + 0
            next
        }
        cur == "csi1" && pad == 1 && /-> "ipu2_vdic":0 \[ENABLED\]/ { csi_to_vdic = 1 }
        cur == "csi1" && pad == 1 && /-> "ipu2_ic_prp":0 \[ENABLED\]/ { csi_to_prp = 1 }
        cur == "csi1" && pad == 2 && /-> "ipu2_csi1 capture":0 \[ENABLED\]/ { csi_to_idmac = 1 }
        cur == "vdic" && pad == 0 && /720x480/ && /field:seq-bt/ { vdic_in_ok = 1 }
        cur == "vdic" && pad == 2 && /720x480/ && /field:none/ { vdic_out_ok = 1 }
        cur == "vdic" && pad == 2 && /-> "ipu2_ic_prp":0 \[ENABLED\]/ { vdic_to_prp = 1 }
        cur == "prp" && pad == 1 && /-> "ipu2_ic_prpenc":0 \[ENABLED\]/ { prp_to_prpenc = 1 }
        cur == "prp" && pad == 2 && /-> "ipu2_ic_prpvf":0 \[ENABLED\]/ { prp_to_prpvf = 1 }
        cur == "prpvf" && pad == 0 && /720x480/ && /field:none/ { prpvf_in_ok = 1 }
        cur == "prpvf" && pad == 1 && /-> "ipu2_ic_prpvf capture":0 \[ENABLED\]/ { prpvf_to_cap = 1 }
        END {
            ok = (csi_to_vdic && !csi_to_prp && !csi_to_idmac \
                  && vdic_in_ok && vdic_out_ok && vdic_to_prp \
                  && !prp_to_prpenc && prp_to_prpvf \
                  && prpvf_in_ok && prpvf_to_cap)
            exit(ok ? 0 : 1)
        }
    '
}

# Atomically publish the active backup camera pipeline mode ("vdic_60p" or "weave_30i").
write_camera_pipeline_mode() {
    cm_file="${1:-/run/mzd-init/camera-pipeline-mode}"
    cm_val="$2"
    [ -n "$cm_file" ] || return 0
    [ ! -L "$cm_file" ] || return 0
    cm_dir=$(dirname "$cm_file")
    mkdir -p "$cm_dir" 2>/dev/null || return 0
    cm_tmp="${cm_file}.tmp.$$"
    rm -f "$cm_tmp" 2>/dev/null || true
    if ( umask 022 && printf '%s\n' "$cm_val" > "$cm_tmp" ) 2>/dev/null; then
        mv -f "$cm_tmp" "$cm_file" 2>/dev/null || rm -f "$cm_tmp" 2>/dev/null || true
    else
        rm -f "$cm_tmp" 2>/dev/null || true
    fi
    return 0
}

# Configure the ADV7182 -> IPU2 CSI1 -> /dev/video6 backup camera media-controller pipeline (#68).
# Safe default (MZD_CAM_VDIC=0, Wave 19A): proven zero-roll CSI1 -> IC_PRP -> IC_PRPVF weave 30i
#   (Drive #9a zero-roll pipeline; paired with Reverse-gated mzd-cam DMA = 0 MB/s DMA in Drive):
#     adv7182/adv7180:0 -> ipu2_csi1_mux -> ipu2_csi1:1 -> ipu2_ic_prp:0 -> ipu2_ic_prpvf:0 -> /dev/video6
# Opt-in VDIC 60p path (mzd.cam_vdic=1 / MZD_CAM_VDIC=1): direct hardware VDIC 60p deinterlacer:
#     adv7182/adv7180:0 -> ipu2_csi1_mux -> ipu2_csi1:1 -> ipu2_vdic:0 -> ipu2_vdic:2
#       -> ipu2_ic_prp:0 -> ipu2_ic_prp:2 -> ipu2_ic_prpvf:0 -> ipu2_ic_prpvf:1 -> /dev/video6
# Always keeps /dev/video7 (`ipu2_csi1`:2 -> `ipu2_csi1 capture`:0) explicitly disabled!
# Usage: configure_camera_media_pipeline [auto|vdic|weave] [media_ctl_bin] [mode_out_file]
configure_camera_media_pipeline() {
    cmp_req="${1:-auto}"
    cmp_mctl="${2:-${MZD_MEDIA_CTL_BIN:-/usr/bin/media-ctl}}"
    cmp_mode_file="${3:-${MZD_CAM_MODE_FILE:-/run/mzd-init/camera-pipeline-mode}}"

    [ -x "$cmp_mctl" ] || return 1

    cmp_topo=$("$cmp_mctl" -p 2>/dev/null || true)
    cmp_ent="adv7182 1-0020"
    case "$cmp_topo" in
        *"adv7182 1-0020"*) cmp_ent="adv7182 1-0020" ;;
        *) cmp_ent="adv7180 1-0020" ;;
    esac

    cmp_has_vdic=0
    case "$cmp_topo" in
        *"ipu2_vdic"*) cmp_has_vdic=1 ;;
    esac

    cmp_try_vdic=1
    cmp_fallback_reason="vdic_setup_failed"
    if [ "$cmp_req" = "weave" ]; then
        cmp_try_vdic=0
        cmp_fallback_reason="requested_weave"
    elif [ "$cmp_req" = "auto" ] && [ "${MZD_CAM_VDIC:-0}" != "1" ]; then
        cmp_try_vdic=0
        cmp_fallback_reason="disabled_cmdline"
    elif [ "$cmp_has_vdic" -ne 1 ]; then
        cmp_try_vdic=0
        cmp_fallback_reason="no_vdic_entity"
    fi

    if [ "$cmp_try_vdic" -eq 1 ]; then
        if "$cmp_mctl" -r >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'${cmp_ent}':0->'ipu2_csi1_mux':1[1]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_csi1_mux':2->'ipu2_csi1':0[1]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_csi1':2->'ipu2_csi1 capture':0[0]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_csi1':1->'ipu2_ic_prp':0[0]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_csi1':1->'ipu2_vdic':0[1]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_vdic':2->'ipu2_ic_prp':0[1]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_ic_prp':2->'ipu2_ic_prpvf':0[1]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_ic_prpvf':1->'ipu2_ic_prpvf capture':0[1]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'${cmp_ent}':0[fmt:UYVY8_2X8/720x240 field:alternate]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_csi1_mux':2[fmt:UYVY8_2X8/720x240 field:alternate]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_csi1':0[fmt:UYVY8_2X8/720x240@1001/30000 field:alternate]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_csi1':1[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_vdic':0[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_vdic':2[fmt:AYUV8_1X32/720x480@1001/60000 field:none]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_ic_prp':0[fmt:AYUV8_1X32/720x480@1001/60000 field:none]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_ic_prpvf':0[fmt:AYUV8_1X32/720x480@1001/60000 field:none]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_ic_prpvf':1[fmt:AYUV8_1X32/720x480@1001/60000 field:none]" >/dev/null 2>&1; then
            cmp_verify=$("$cmp_mctl" -p 2>/dev/null || true)
            if printf '%s\n' "$cmp_verify" | verify_vdic_camera_topology; then
                write_camera_pipeline_mode "$cmp_mode_file" "vdic_60p"
                echo "CAMERA_PIPELINE_MODE: mode=vdic_60p field=none fps=59.94 sensor=${cmp_ent}"
                return 0
            fi
            cmp_fallback_reason="vdic_verify_failed"
        fi
    fi

    # Clean fail-safe fallback: reset links & wire proven zero-roll CSI1 -> IC_PRP -> IC_PRPVF (/dev/video6) weave 30i.
    "$cmp_mctl" -r >/dev/null 2>&1 || true
    "$cmp_mctl" -l "'${cmp_ent}':0->'ipu2_csi1_mux':1[1]" >/dev/null 2>&1 || true
    "$cmp_mctl" -l "'ipu2_csi1_mux':2->'ipu2_csi1':0[1]" >/dev/null 2>&1 || true
    # Explicitly disable direct IDMAC/SMFC (/dev/video7) which rolls whenever NTSC active lines != 480 + VSC.
    "$cmp_mctl" -l "'ipu2_csi1':2->'ipu2_csi1 capture':0[0]" >/dev/null 2>&1 || true
    # Route unconditionally zero-roll CSI1 -> IC_PRP -> IC_PRPVF -> /dev/video6 (CSI_DATA_DEST=IC).
    "$cmp_mctl" -l "'ipu2_csi1':1->'ipu2_ic_prp':0[1]" >/dev/null 2>&1 || true
    "$cmp_mctl" -l "'ipu2_ic_prp':2->'ipu2_ic_prpvf':0[1]" >/dev/null 2>&1 || true
    "$cmp_mctl" -l "'ipu2_ic_prpvf':1->'ipu2_ic_prpvf capture':0[1]" >/dev/null 2>&1 || true
    "$cmp_mctl" -V "'${cmp_ent}':0[fmt:UYVY8_2X8/720x240 field:alternate]" >/dev/null 2>&1 || true
    "$cmp_mctl" -V "'ipu2_csi1_mux':2[fmt:UYVY8_2X8/720x240 field:alternate]" >/dev/null 2>&1 || true
    # Propagate exact NTSC-M 1001/30000 (33,367 us) frame interval onto ipu2_csi1:0 -> :1 -> IC_PRP -> IC_PRPVF.
    "$cmp_mctl" -V "'ipu2_csi1':0[fmt:UYVY8_2X8/720x240@1001/30000 field:alternate]" >/dev/null 2>&1 || true
    "$cmp_mctl" -V "'ipu2_csi1':1[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]" >/dev/null 2>&1 || true
    "$cmp_mctl" -V "'ipu2_ic_prp':0[fmt:AYUV8_1X32/720x480 field:seq-bt]" >/dev/null 2>&1 || true
    "$cmp_mctl" -V "'ipu2_ic_prpvf':0[fmt:AYUV8_1X32/720x480 field:seq-bt]" >/dev/null 2>&1 || true
    "$cmp_mctl" -V "'ipu2_ic_prpvf':1[fmt:AYUV8_1X32/720x480 field:seq-bt]" >/dev/null 2>&1 || true
    write_camera_pipeline_mode "$cmp_mode_file" "weave_30i"
    echo "CAMERA_PIPELINE_MODE: mode=weave_30i field=seq-bt fps=29.97 reason=${cmp_fallback_reason} sensor=${cmp_ent}"
    return 0
}

