#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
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
MZD_WIFI_AUTO_CHANNEL=1
MZD_CAM_VDIC=1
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
    echo "BOOT_STAGE ${stage_name} ${us}"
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
    MZD_WIFI_AUTO_CHANNEL=1
    MZD_CAM_VDIC=1
    MZD_ENABLE_MZDD=1
    MZD_CMDLINE_MZDD=""
    MZD_SKIP_BOOT_MENU=0
    MZD_BOOT_MENU_PROBE_MS=0
    MZD_LIVE_USB_BOOT=0
    MZD_SKIP_P3_BOOT=0
    MZD_CONFIRM_INSTALL=0
    MZD_STAGE1_VER=""
    MZD_STAGE1_SLOT=""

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
                    1|6|11) MZD_WIFI_CHANNEL="$val" ;;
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
            mzd_boot.slot=a|mzd_boot.slot=b)
                MZD_STAGE1_SLOT="${tok#*=}"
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

# Resolve the active Path A writable OS/persist ext4 block device:
# - Two-stage 4-partition MBR (p3=16 MiB kernel-RO Stage 2, p4=~1.97 GiB OS/persist):
#   prefers `/dev/mmcblk0p4` whenever it exists as a non-symlink block device.
# - Legacy 3-partition Path A MBR (p1+p2+p3, no p4): falls back seamlessly to `/dev/mmcblk0p3`.
# - Honors explicit `MZD_P3_DEV` override when set (offline unit tests / custom paths).
# Usage: resolve_path_a_data_dev [p4_dev] [p3_dev] [test_allow_nonblock]
resolve_path_a_data_dev() {
    rpd_p4="${1:-/dev/mmcblk0p4}"
    rpd_p3="${2:-/dev/mmcblk0p3}"
    rpd_allow_nb="${3:-0}"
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
    if [ -n "$rpd_p3" ] && [ ! -L "$rpd_p3" ]; then
        if [ -b "$rpd_p3" ] || { [ "$rpd_allow_nb" = "1" ] && [ -e "$rpd_p3" ]; }; then
            printf '%s\n' "$rpd_p3"
            return 0
        fi
    fi
    return 1
}

# Bounded wait for the active Path A eMMC data partition on Stage 1 (`#38`) cold boots.
# Stage 1 quiesces uSDHC3 (`CMD0 + RSTA`), so Linux 7's `sdhci-esdhc-imx` probes eMMC
# asynchronously while a compact `slot_initramfs` runs `/init` immediately:
# - Strictly 0 ms fast-path when `MZD_P3_DEV` is set or `/dev/mmcblk0p4` is already present.
# - If `/dev/mmcblk0p3` appears before `/dev/mmcblk0p4`, waits a short grace window (and keeps
#   waiting whenever `/sys/block/mmcblk0/mmcblk0p4` is present) so `p3` (16 MiB factory Stage 2)
#   can NEVER hijack a 4-partition Two-Stage boot!
# - Emits an explicit `PATH_A_DISPATCH_FAIL` log and returns 1 on timeout (fail loud!).
# Usage: wait_for_stage1_data_dev [p4_dev] [p3_dev] [max_ticks] [tick_us] [p3_grace_ticks] [sys_mmc0_dir] [test_allow_nonblock]
wait_for_stage1_data_dev() {
    w_p4="${1:-/dev/mmcblk0p4}"
    w_p3="${2:-/dev/mmcblk0p3}"
    w_max_ticks="${3:-${MZD_STAGE1_DEV_WAIT_TICKS:-150}}"
    w_tick_us="${4:-${MZD_STAGE1_DEV_WAIT_US:-20000}}"
    w_p3_grace="${5:-${MZD_STAGE1_P3_GRACE_TICKS:-10}}"
    w_sys_mmc0="${6:-${MZD_SYS_MMC0_DIR:-/sys/block/mmcblk0}}"
    w_allow_nb="${7:-0}"

    if [ -n "${MZD_P3_DEV:-}" ]; then
        printf '%s\n' "$MZD_P3_DEV"
        return 0
    fi
    # 0 ms fast-path when p4 is already enumerated.
    if [ -n "$w_p4" ] && [ ! -L "$w_p4" ]; then
        if [ -b "$w_p4" ] || { [ "$w_allow_nb" = "1" ] && [ -e "$w_p4" ]; }; then
            printf '%s\n' "$w_p4"
            return 0
        fi
    fi

    w_tick=0
    w_p3_seen=0
    while [ "$w_tick" -lt "$w_max_ticks" ]; do
        if [ -n "$w_p4" ] && [ ! -L "$w_p4" ]; then
            if [ -b "$w_p4" ] || { [ "$w_allow_nb" = "1" ] && [ -e "$w_p4" ]; }; then
                printf '%s\n' "$w_p4"
                return 0
            fi
        fi
        w_p3_ready=0
        if [ -n "$w_p3" ] && [ ! -L "$w_p3" ]; then
            if [ -b "$w_p3" ] || { [ "$w_allow_nb" = "1" ] && [ -e "$w_p3" ]; }; then
                w_p3_ready=1
            fi
        fi
        if [ "$w_p3_ready" -eq 1 ]; then
            if [ -e "${w_sys_mmc0}/mmcblk0p4" ]; then
                # Partition 4 is already registered in sysfs; keep waiting for its device node.
                w_p3_seen=0
            elif [ "$w_p3_seen" -ge "$w_p3_grace" ]; then
                printf '%s\n' "$w_p3"
                return 0
            fi
        fi

        w_step=1
        if command -v usleep >/dev/null 2>&1; then
            usleep "$w_tick_us" 2>/dev/null || { sleep 1; w_step=50; }
        elif sleep 0.02 2>/dev/null; then
            w_step=1
        else
            sleep 1
            w_step=50
        fi
        w_tick=$((w_tick + w_step))
        if [ "$w_p3_ready" -eq 1 ] && [ ! -e "${w_sys_mmc0}/mmcblk0p4" ]; then
            w_p3_seen=$((w_p3_seen + w_step))
        fi
    done

    if [ -n "$w_p4" ] && [ ! -L "$w_p4" ]; then
        if [ -b "$w_p4" ] || { [ "$w_allow_nb" = "1" ] && [ -e "$w_p4" ]; }; then
            printf '%s\n' "$w_p4"
            return 0
        fi
    fi
    if [ -n "$w_p3" ] && [ ! -L "$w_p3" ] && [ ! -e "${w_sys_mmc0}/mmcblk0p4" ]; then
        if [ -b "$w_p3" ] || { [ "$w_allow_nb" = "1" ] && [ -e "$w_p3" ]; }; then
            printf '%s\n' "$w_p3"
            return 0
        fi
    fi

    echo "PATH_A_DISPATCH_FAIL: stage1 timed out waiting for eMMC data partition (${w_p4} / ${w_p3})" >&2
    return 1
}

# Decide whether background legacy Split-TOOB Live-USB Dev Override (`mzd-boot live-usb-boot --scan-dev`)
# should launch. Strictly disabled on Path A `mmcblk0p3` boots (`p3-booted` present) and on
# `mzd_boot.live_usb=1` boots so leaving an install USB stick plugged in after `path-a-install` /
# `path-a-swap` never hijacks internal boot into Live-USB Try mode!
# Usage: should_run_legacy_live_usb_override [cmdline_file] [run_boot_dir]
should_run_legacy_live_usb_override() {
    sl_cmd="${1:-/proc/cmdline}"
    sl_run="${2:-/run/mzd-boot}"
    if is_path_a_p3_booted "$sl_run"; then
        return 1
    fi
    [ -r "$sl_cmd" ] && [ ! -L "$sl_cmd" ] || return 1
    sl_raw=$(tr '\t\r\n' '   ' < "$sl_cmd" 2>/dev/null || true)
    case " ${sl_raw} " in
        *" mzd.direct_ibc=1 "*|*" greenlight.direct_ibc=1 "*)
            case " ${sl_raw} " in
                *" mzd_boot.live_usb=1 "*) return 1 ;;
                *) return 0 ;;
            esac
            ;;
        *) return 1 ;;
    esac
}

# Preserve embedded Stock 3.0.35 image and stamp post-switch_root guard + booted OS identity
# (`slot`, `OS_ID`, `OS_VERSION`, `ROOTFS_TAR_SHA256`) onto writable `/run` BEFORE
# `exec switch_root` wipes the initramfs (P0-1 / P1-2).
# Usage: prepare_p3_switch_root_handoff <stock_toob> <run_boot_dir> <slot_name> [os_id] [os_version] [rootfs_tar_sha256]
prepare_p3_switch_root_handoff() {
    psh_stock="$1"
    psh_dir="$2"
    psh_slot="$3"
    psh_os_id="${4:-}"
    psh_os_ver="${5:-}"
    psh_rf_sha="${6:-}"
    mkdir -p "$psh_dir" 2>/dev/null || return 1
    if [ -n "$psh_stock" ] && [ -f "$psh_stock" ] && [ ! -L "$psh_stock" ] \
        && [ ! -e "${psh_dir}/ffx00-stock.bin" ]; then
        cp -f "$psh_stock" "${psh_dir}/ffx00-stock.bin.tmp" 2>/dev/null \
            && chmod 444 "${psh_dir}/ffx00-stock.bin.tmp" 2>/dev/null \
            && mv -f "${psh_dir}/ffx00-stock.bin.tmp" "${psh_dir}/ffx00-stock.bin" 2>/dev/null || true
    fi
    {
        printf 'slot=%s\n' "$psh_slot" || return 1
        if [ -n "$psh_os_id" ]; then
            printf 'OS_ID=%s\n' "$psh_os_id" || return 1
        fi
        if [ -n "$psh_os_ver" ]; then
            printf 'OS_VERSION=%s\n' "$psh_os_ver" || return 1
        fi
        if [ -n "$psh_rf_sha" ]; then
            printf 'ROOTFS_TAR_SHA256=%s\n' "$psh_rf_sha" || return 1
        fi
    } > "${psh_dir}/p3-booted.tmp" 2>/dev/null \
        && mv -f "${psh_dir}/p3-booted.tmp" "${psh_dir}/p3-booted" 2>/dev/null || return 1
    return 0
}

# Normalize a target `/dev/ffx00` `type=2` internal Fast-Boot cmdline (P1-2 Trap B):
# strips transient Live-USB/PID-1 flags and guarantees `mzd.direct_ibc=1` or `greenlight.direct_ibc=1`.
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

# Fail-closed check whether kernel cmdline explicitly contains the exact token `mzd.bench=1`.
# Strictly rejects partial/prefixed tokens, `greenlight.bench=1`, symlinks, and unreadable files.
# Used ONLY to gate opt-in HIL/bench `--bench-stdin` on `mzd-boot menu` (always OFF on car boots).
# Usage: cmdline_has_mzd_bench [/proc/cmdline]
cmdline_has_mzd_bench() {
    cb_file="${1:-/proc/cmdline}"
    [ -r "$cb_file" ] && [ ! -L "$cb_file" ] || return 1
    cb_raw=$(tr '\t\r\n' '   ' < "$cb_file" 2>/dev/null || true)
    case " ${cb_raw} " in
        *" mzd.bench=1 "*) return 0 ;;
        *) return 1 ;;
    esac
}

# Early-boot Commander-only `mzd-boot menu` hook (0 ms DRM overhead on normal Fast-Boot).
# Runs strictly BEFORE `mzdd` starts so there is zero SPI/WDI/LVDS/DRM contention.
# Supports three explicit triggers in priority order:
#   1. `/proc/cmdline` `mzd_boot.confirm_install=1` (Stock Mazda Connect 1-screen Install handoff)
#   2. One-shot `mmcblk0p3:/mzd-boot/next-action` (`boot-stock` | `menu` | `confirm-install` |
#      `confirm-restore`, immediately unlinked + synced BEFORE acting so power cuts never boot-loop!)
#   3. Normal early-boot `--check-trigger` (Commander `Back` held or Live-USB bundle)
# Usage: maybe_run_early_boot_menu [mzd_boot_bin] [stock_img] [drm_node] [marker_dir] [p3_dev] [p3_mnt] [cmdline_file]
maybe_run_early_boot_menu() {
    mb_bin="${1:-/bin/mzd-boot}"
    mb_stock="${2:-/lib/stock/ffx00-stock.bin}"
    mb_drm="${3:-}"
    mb_run_dir="${4:-/run/mzd-boot}"
    mb_p3_dev="${5:-}"
    if [ -z "$mb_p3_dev" ]; then
        mb_p3_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 /dev/mmcblk0p3 2>/dev/null || printf '/dev/mmcblk0p3')
    fi
    mb_p3_mnt_cfg="${6:-/mnt/p3}"
    mb_cmdline="${7:-/proc/cmdline}"
    mb_p3_dir_mode="${MZD_P3_DIR_MODE:-0}"

    if [ "$MZD_SKIP_BOOT_MENU" = "1" ]; then
        return 0
    fi
    # Stage 1 (#38) already handled Back-key & MZB1 next_action before jumping directly into Linux 7.
    if [ -n "${MZD_STAGE1_VER:-}" ] && { [ "${MZD_STAGE1_SLOT:-}" = "a" ] || [ "${MZD_STAGE1_SLOT:-}" = "b" ]; }; then
        return 0
    fi
    if [ -f "${mb_run_dir}/p3-booted" ] && [ ! -L "${mb_run_dir}/p3-booted" ]; then
        return 0
    fi
    if [ ! -x "$mb_bin" ] || [ -L "$mb_bin" ]; then
        return 0
    fi

    mb_initial_screen=""
    mb_p3_mnt=""
    mb_p3_mounted=0
    mb_p3_avail=0
    mb_bs_arg=""

    if [ "$MZD_CONFIRM_INSTALL" = "1" ]; then
        mb_initial_screen="confirm-install"
    fi

    if [ "$mb_p3_dir_mode" = "1" ]; then
        if [ -d "$mb_p3_mnt_cfg" ] && [ ! -L "$mb_p3_mnt_cfg" ]; then
            mb_p3_mnt="$mb_p3_mnt_cfg"
            mb_p3_avail=1
        fi
    elif [ -b "$mb_p3_dev" ] && [ ! -L "$mb_p3_dev" ]; then
        mkdir -p "$mb_p3_mnt_cfg" 2>/dev/null || true
        if mount -t ext4 -o ro,noatime,nodiratime,nosuid,nodev "$mb_p3_dev" "$mb_p3_mnt_cfg" 2>/dev/null; then
            mb_p3_mnt="$mb_p3_mnt_cfg"
            mb_p3_mounted=1
            mb_p3_avail=1
        fi
    fi

    if [ "$mb_p3_avail" -eq 1 ]; then
        mb_next_file="${mb_p3_mnt}/mzd-boot/next-action"
        if [ -e "$mb_next_file" ] || [ -L "$mb_next_file" ]; then
            mb_next_val=""
            if [ -f "$mb_next_file" ] && [ ! -L "$mb_next_file" ]; then
                IFS= read -r mb_next_raw < "$mb_next_file" 2>/dev/null || mb_next_raw=""
                mb_next_val=$(printf '%s' "$mb_next_raw" | tr -d ' \t\r\n')
            fi
            # Consume one-shot intent file IMMEDIATELY before launching mzd-boot (crash-loop proof).
            if [ "$mb_p3_mounted" -eq 1 ]; then
                if mount -o remount,rw,noatime,nodiratime,sync "$mb_p3_mnt" 2>/dev/null; then
                    rm -f "$mb_next_file" 2>/dev/null || true
                    sync 2>/dev/null || true
                    mount -o remount,ro "$mb_p3_mnt" 2>/dev/null || true
                fi
            else
                rm -f "$mb_next_file" 2>/dev/null || true
            fi
            if [ -z "$mb_initial_screen" ]; then
                case "$mb_next_val" in
                    boot-stock)
                        echo "MZD_BOOT_NEXT_ACTION: boot-stock"
                        [ "$mb_p3_mounted" -eq 1 ] && umount "$mb_p3_mnt" 2>/dev/null || true
                        if [ -f "$mb_stock" ] && [ ! -L "$mb_stock" ]; then
                            if ! "$mb_bin" reboot-stock --stock-toob "$mb_stock"; then
                                if [ -x /bin/mzd-carrier ] && [ ! -L /bin/mzd-carrier ]; then
                                    /bin/mzd-carrier kexec-stock --ffx00-image "$mb_stock" || true
                                fi
                            fi
                        else
                            echo "MZD_BOOT_NEXT_ACTION_FAIL: boot-stock missing stock backup ($mb_stock)" >&2
                        fi
                        return 0
                        ;;
                    menu|confirm-install|confirm-restore)
                        mb_initial_screen="$mb_next_val"
                        ;;
                esac
            fi
        fi
        if [ -f "${mb_p3_mnt}/mzd-boot/boot-state.toml" ] && [ ! -L "${mb_p3_mnt}/mzd-boot/boot-state.toml" ]; then
            mb_bs_arg="${mb_p3_mnt}/mzd-boot/boot-state.toml"
        fi
    fi

    if [ -z "$mb_initial_screen" ]; then
        mb_trig_ok=0
        if [ "$MZD_BOOT_MENU_PROBE_MS" -gt 0 ] 2>/dev/null; then
            if "$mb_bin" menu --check-trigger --probe-ms "$MZD_BOOT_MENU_PROBE_MS" >/dev/null 2>&1; then
                mb_trig_ok=1
            fi
        else
            if "$mb_bin" menu --check-trigger >/dev/null 2>&1; then
                mb_trig_ok=1
            fi
        fi
        if [ "$mb_trig_ok" -ne 1 ]; then
            [ "$mb_p3_mounted" -eq 1 ] && umount "$mb_p3_mnt" 2>/dev/null || true
            return 0
        fi
    fi

    mkdir -p "$mb_run_dir" 2>/dev/null || true
    set -- "$mb_bin" menu
    [ -n "$mb_initial_screen" ] && set -- "$@" --initial-screen "$mb_initial_screen"
    [ -n "$mb_bs_arg" ] && set -- "$@" --boot-state "$mb_bs_arg"
    set -- "$@" --stock-toob "$mb_stock"
    [ -n "$mb_drm" ] && set -- "$@" --drm-device "$mb_drm"
    if cmdline_has_mzd_bench "$mb_cmdline"; then
        set -- "$@" --bench-stdin
    fi
    mb_rc=0
    "$@" || mb_rc=$?
    if [ "$mb_p3_mounted" -eq 1 ]; then
        umount "$mb_p3_mnt" 2>/dev/null || true
    fi
    if [ "$mb_rc" -eq 0 ]; then
        : > "${mb_run_dir}/menu-ran" 2>/dev/null || true
        if [ "$MZD_CONFIRM_INSTALL" = "1" ] && [ "$mb_p3_avail" -eq 1 ]; then
            MZD_LIVE_USB_BOOT=0
        fi
    fi
    return 0
}

# Path A internal `mmcblk0p3` (`ext4`) A/B slot boot dispatcher (~2.0 s cold boot via `switch_root`,
# or warm `kexec` for 3rd-party OSes bringing their own distinct kernel).
#
# Safety & performance invariants:
# - Strictly 0 ms no-op when `/dev/mmcblk0p3` is absent (SD-only / legacy Split-TOOB) or when
#   `mzd_boot.live_usb=1` / `mzd_boot.skip_p3=1` is set on cmdline.
# - Mounts `mmcblk0p3` RW strictly for atomic `boot-state.toml` attempt/rollback update, then
#   IMMEDIATELY remounts `ro` before handing off via `switch_root` or `kexec` (zero dirty ext4
#   journal during normal driving!).
# - Supports offline host test mode via `MZD_P3_DIR_MODE=1` (skips mount/switch_root and prints
#   exact dispatch decision `PATH_A_DISPATCH: ...` for deterministic unit testing).
# Usage: try_path_a_mmcblk0p3_boot [p3_dev] [p3_mnt] [mzd_boot_bin] [stock_toob] [drm_node] [menu_run_dir] [cmdline_file]
try_path_a_mmcblk0p3_boot() {
    p3_dev="${1:-}"
    if [ -z "$p3_dev" ]; then
        p3_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 /dev/mmcblk0p3 2>/dev/null || printf '/dev/mmcblk0p3')
    fi
    p3_mnt="${2:-/mnt/p3}"
    p3_bin="${3:-/bin/mzd-boot}"
    p3_stock="${4:-/lib/stock/ffx00-stock.bin}"
    p3_drm="${5:-}"
    p3_menu_run_dir="${6:-/run/mzd-boot}"
    p3_proc_cmdline="${7:-/proc/cmdline}"
    p3_dir_mode="${MZD_P3_DIR_MODE:-0}"

    if [ "$MZD_LIVE_USB_BOOT" = "1" ] || [ "$MZD_SKIP_P3_BOOT" = "1" ]; then
        return 1
    fi
    if [ -f "${p3_menu_run_dir}/p3-booted" ] && [ ! -L "${p3_menu_run_dir}/p3-booted" ]; then
        return 1
    fi

    # Stage 1 (#38) fast-path: Stage 1 ALREADY selected slot `a`/`b` and atomically updated
    # `MZB1.boot_attempts` in `/dev/mmcblk0boot1` -> mount `p4` strictly READ-ONLY (zero ext4
    # writes on boot!), read optional OS identity from `boot-state.toml`, stamp `p3-booted`, and
    # `exec switch_root` straight into `p4:/mzd-boot/slots/{a|b}/rootfs`!
    if [ -n "${MZD_STAGE1_VER:-}" ] && { [ "${MZD_STAGE1_SLOT:-}" = "a" ] || [ "${MZD_STAGE1_SLOT:-}" = "b" ]; }; then
        s1_mounted=0
        if [ "$p3_dir_mode" != "1" ]; then
            if { [ -z "$p3_dev" ] || [ ! -b "$p3_dev" ] || [ -L "$p3_dev" ]; } \
                && [ "${MZD_STAGE1_DEV_WAITED:-0}" != "1" ] && [ -z "${MZD_P3_DEV:-}" ]; then
                s1_waited=$(wait_for_stage1_data_dev /dev/mmcblk0p4 /dev/mmcblk0p3 || true)
                [ -n "$s1_waited" ] && p3_dev="$s1_waited"
            fi
            if [ -z "$p3_dev" ] || [ ! -b "$p3_dev" ] || [ -L "$p3_dev" ]; then
                echo "PATH_A_DISPATCH_FAIL: stage1 eMMC data device unavailable (${p3_dev:-<empty>})" >&2
                return 1
            fi
            mkdir -p "$p3_mnt" 2>/dev/null || return 1
            if ! mount -t ext4 -o ro,noatime,nodiratime,nosuid,nodev "$p3_dev" "$p3_mnt" 2>/dev/null; then
                echo "PATH_A_DISPATCH_FAIL: stage1 mount RO $p3_dev failed" >&2
                return 1
            fi
            s1_mounted=1
        fi
        s1_rootfs="${p3_mnt}/mzd-boot/slots/${MZD_STAGE1_SLOT}/rootfs"
        if [ -L "$s1_rootfs" ] || [ ! -d "$s1_rootfs" ]; then
            echo "PATH_A_DISPATCH_FAIL: stage1 missing slot rootfs ${s1_rootfs}" >&2
            [ "$s1_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
            return 1
        fi
        s1_init=""
        for cand in /sbin/init /init; do
            if [ -x "${s1_rootfs}${cand}" ] && [ ! -L "${s1_rootfs}${cand}" ]; then
                s1_init="$cand"
                break
            fi
        done
        if [ -z "$s1_init" ]; then
            echo "PATH_A_DISPATCH_FAIL: stage1 missing executable init under ${s1_rootfs}" >&2
            [ "$s1_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
            return 1
        fi
        s1_os_id=""
        s1_os_version=""
        s1_rf_sha=""
        s1_os_label=""
        s1_state="${p3_mnt}/mzd-boot/boot-state.toml"
        if [ -f "$s1_state" ] && [ ! -L "$s1_state" ] && [ -r "$s1_state" ]; then
            s1_meta=$(awk -v target="slot_${MZD_STAGE1_SLOT}" '
                /^[[:space:]]*\[/ {
                    sec = $0
                    gsub(/^[[:space:]]*\[|\][[:space:]]*$/, "", sec)
                    next
                }
                sec == target {
                    line = $0
                    sub(/[[:space:]]*#.*$/, "", line)
                    eq = index(line, "=")
                    if (eq == 0) next
                    k = substr(line, 1, eq - 1); gsub(/^[[:space:]]+|[[:space:]]+$/, "", k)
                    v = substr(line, eq + 1); gsub(/^[[:space:]]+|[[:space:]]+$/, "", v)
                    if (substr(v, 1, 1) == "\"" && substr(v, length(v), 1) == "\"") {
                        v = substr(v, 2, length(v) - 2)
                    }
                    if (k == "os_id") print "OS_ID=" v
                    else if (k == "os_version") print "OS_VERSION=" v
                    else if (k == "rootfs_tar_sha256") print "ROOTFS_TAR_SHA256=" v
                    else if (k == "os_name") print "OS_LABEL=" v
                }
            ' "$s1_state" 2>/dev/null || true)
            while IFS='=' read -r sk sv; do
                case "$sk" in
                    OS_ID) s1_os_id="$sv" ;;
                    OS_VERSION) s1_os_version="$sv" ;;
                    ROOTFS_TAR_SHA256) s1_rf_sha="$sv" ;;
                    OS_LABEL) s1_os_label="$sv" ;;
                esac
            done <<EOF_S1_META
$s1_meta
EOF_S1_META
        fi
        echo "PATH_A_DISPATCH: action=stage1_boot_slot slot=${MZD_STAGE1_SLOT} stage1_ver=${MZD_STAGE1_VER} mode=switch_root rootfs=${s1_rootfs} init=${s1_init} os=${s1_os_label}"
        if [ "$p3_dir_mode" = "1" ]; then
            prepare_p3_switch_root_handoff \
                "$p3_stock" "$p3_menu_run_dir" "$MZD_STAGE1_SLOT" \
                "$s1_os_id" "$s1_os_version" "$s1_rf_sha" || true
            return 0
        fi
        mkdir -p /newroot 2>/dev/null || {
            [ "$s1_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
            return 1
        }
        if mount --bind "$s1_rootfs" /newroot 2>/dev/null \
            && mount -o remount,ro,bind /newroot 2>/dev/null; then
            if [ ! -x /bin/busybox ] && ! command -v switch_root >/dev/null 2>&1; then
                echo "PATH_A_DISPATCH_FAIL: switch_root unavailable (no /bin/busybox or switch_root in PATH)" >&2
                umount /newroot 2>/dev/null || umount -l /newroot 2>/dev/null || true
                [ "$s1_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
                return 1
            fi
            prepare_p3_switch_root_handoff \
                "$p3_stock" "$p3_menu_run_dir" "$MZD_STAGE1_SLOT" \
                "$s1_os_id" "$s1_os_version" "$s1_rf_sha" || true
            if [ "$s1_mounted" -eq 1 ]; then
                umount "$p3_mnt" 2>/dev/null || umount -l "$p3_mnt" 2>/dev/null || true
                s1_mounted=0
            fi
            mkdir -p /newroot/proc /newroot/sys /newroot/dev /newroot/run 2>/dev/null || true
            mount --move /proc /newroot/proc 2>/dev/null || umount /proc 2>/dev/null || true
            mount --move /sys /newroot/sys 2>/dev/null || umount /sys 2>/dev/null || true
            mount --move /run /newroot/run 2>/dev/null || true
            mount --move /dev /newroot/dev 2>/dev/null || umount /dev 2>/dev/null || true
            if [ -x /bin/busybox ]; then
                exec /bin/busybox switch_root /newroot "$s1_init"
            fi
            exec switch_root /newroot "$s1_init"
        fi
        [ "$s1_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
        return 1
    fi

    if [ ! -x "$p3_bin" ] || [ -L "$p3_bin" ]; then
        return 1
    fi

    p3_mounted=0
    if [ "$p3_dir_mode" != "1" ]; then
        [ -b "$p3_dev" ] && [ ! -L "$p3_dev" ] || return 1
        mkdir -p "$p3_mnt" 2>/dev/null || return 1
        if ! mount -t ext4 -o rw,noatime,nodiratime,nosuid,nodev "$p3_dev" "$p3_mnt" 2>/dev/null; then
            return 1
        fi
        p3_mounted=1
    fi

    p3_state="${p3_mnt}/mzd-boot/boot-state.toml"
    if [ ! -f "$p3_state" ] || [ -L "$p3_state" ]; then
        [ "$p3_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
        return 1
    fi

    if [ -f "${p3_menu_run_dir}/menu-ran" ] && [ ! -L "${p3_menu_run_dir}/menu-ran" ]; then
        p3_sel=$("$p3_bin" boot-state select --state "$p3_state" --force-custom 2>/dev/null || true)
    else
        p3_sel=$("$p3_bin" boot-state select --state "$p3_state" 2>/dev/null || true)
    fi
    # Immediately drop p3 back to strictly read-only BEFORE booting any OS!
    if [ "$p3_mounted" -eq 1 ]; then
        sync
        mount -o remount,ro "$p3_mnt" 2>/dev/null || true
    fi

    p3_action=""
    p3_slot=""
    p3_mode=""
    p3_rootfs_rel=""
    p3_os_id=""
    p3_os_version=""
    p3_rootfs_tar_sha256=""
    p3_os_label=""
    p3_failed_slot=""
    p3_kernel_rel=""
    p3_dtb_rel=""
    p3_initramfs_rel=""
    p3_cmdline=""

    while IFS='=' read -r k v; do
        case "$k" in
            ACTION) p3_action="$v" ;;
            SLOT) p3_slot="$v" ;;
            BOOT_MODE) p3_mode="$v" ;;
            ROOTFS_DIR) p3_rootfs_rel="$v" ;;
            OS_ID) p3_os_id="$v" ;;
            OS_VERSION) p3_os_version="$v" ;;
            ROOTFS_TAR_SHA256) p3_rootfs_tar_sha256="$v" ;;
            OS_LABEL) p3_os_label="$v" ;;
            FAILED_SLOT) p3_failed_slot="$v" ;;
            KERNEL) p3_kernel_rel="$v" ;;
            DTB) p3_dtb_rel="$v" ;;
            INITRAMFS) p3_initramfs_rel="$v" ;;
            CMDLINE) p3_cmdline="$v" ;;
        esac
    done <<EOF_P3_SEL
$p3_sel
EOF_P3_SEL

    case "$p3_action" in
        stock_default)
            echo "PATH_A_DISPATCH: action=stock_default"
            if [ "$p3_dir_mode" = "1" ]; then
                return 0
            fi
            [ "$p3_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
            if [ -f "$p3_stock" ] && [ ! -L "$p3_stock" ]; then
                "$p3_bin" reboot-stock --stock-toob "$p3_stock" || true
            fi
            return 1
            ;;
        recovery_menu)
            echo "PATH_A_DISPATCH: action=recovery_menu failed_slot=${p3_failed_slot} os=${p3_os_label}"
            if [ "$p3_dir_mode" = "1" ]; then
                return 0
            fi
            set -- "$p3_bin" menu --recovery --boot-state "$p3_state" --installed-name "$p3_os_label" --stock-toob "$p3_stock"
            [ -n "$p3_drm" ] && set -- "$@" --drm-device "$p3_drm"
            if cmdline_has_mzd_bench "$p3_proc_cmdline"; then
                set -- "$@" --bench-stdin
            fi
            "$@" || true
            [ "$p3_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
            return 1
            ;;
        boot_slot|rolled_back)
            if [ "$p3_mode" = "kexec" ]; then
                p3_slot_boot_dir="${p3_mnt}/mzd-boot/slots/${p3_slot}/boot"
                echo "PATH_A_DISPATCH: action=${p3_action} slot=${p3_slot} mode=kexec boot_dir=${p3_slot_boot_dir} kernel=${p3_kernel_rel} dtb=${p3_dtb_rel} os=${p3_os_label}"
                if [ "$p3_dir_mode" = "1" ]; then
                    return 0
                fi
                if [ -f "${p3_slot_boot_dir}/cmu-boot.toml" ] && [ ! -L "${p3_slot_boot_dir}/cmu-boot.toml" ]; then
                    "$p3_bin" live-usb-boot --usb-dir "$p3_slot_boot_dir" --cmdline-file /dev/null --stock-toob "$p3_stock" --no-evdev || true
                fi
                [ "$p3_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
                return 1
            fi

            # Default same-kernel Path A boot: ~2.0 s `switch_root` onto strictly read-only slot rootfs!
            p3_rootfs="${p3_mnt}/${p3_rootfs_rel}"
            p3_init=""
            for cand in /sbin/init /init; do
                if [ -x "${p3_rootfs}${cand}" ] && [ ! -L "${p3_rootfs}${cand}" ]; then
                    p3_init="$cand"
                    break
                fi
            done
            if [ -z "$p3_init" ]; then
                echo "PATH_A_DISPATCH_FAIL: missing executable init under ${p3_rootfs}" >&2
                [ "$p3_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
                return 1
            fi
            echo "PATH_A_DISPATCH: action=${p3_action} slot=${p3_slot} mode=switch_root rootfs=${p3_rootfs} init=${p3_init} os=${p3_os_label}"
            if [ "$p3_dir_mode" = "1" ]; then
                return 0
            fi
            mkdir -p /newroot 2>/dev/null || return 1
            if mount --bind "$p3_rootfs" /newroot 2>/dev/null \
                && mount -o remount,ro,bind /newroot 2>/dev/null; then
                # Verify switch_root is actually invocable BEFORE moving /proc, /sys, /run, /dev so
                # a missing symlink can never exit PID 1 with 127 (kernel panic 0x00007f00).
                if [ ! -x /bin/busybox ] && ! command -v switch_root >/dev/null 2>&1; then
                    echo "PATH_A_DISPATCH_FAIL: switch_root unavailable (no /bin/busybox or switch_root in PATH)" >&2
                    umount /newroot 2>/dev/null || umount -l /newroot 2>/dev/null || true
                    [ "$p3_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
                    return 1
                fi
                # Preserve embedded Stock 3.0.35 backup & stamp post-switch_root guard + booted OS
                # identity (`OS_ID`, `OS_VERSION`, `ROOTFS_TAR_SHA256`) onto writable `/run` BEFORE
                # `switch_root` destroys the initramfs (P0-1 / P1-2)!
                prepare_p3_switch_root_handoff \
                    "$p3_stock" "$p3_menu_run_dir" "$p3_slot" \
                    "$p3_os_id" "$p3_os_version" "$p3_rootfs_tar_sha256" || true
                # Release `/mnt/p3` before switch_root (`/newroot` owns its own bind mount).
                if [ "$p3_mounted" -eq 1 ]; then
                    umount "$p3_mnt" 2>/dev/null || umount -l "$p3_mnt" 2>/dev/null || true
                    p3_mounted=0
                fi
                mkdir -p /newroot/proc /newroot/sys /newroot/dev /newroot/run 2>/dev/null || true
                mount --move /proc /newroot/proc 2>/dev/null || umount /proc 2>/dev/null || true
                mount --move /sys /newroot/sys 2>/dev/null || umount /sys 2>/dev/null || true
                mount --move /run /newroot/run 2>/dev/null || true
                mount --move /dev /newroot/dev 2>/dev/null || umount /dev 2>/dev/null || true
                if [ -x /bin/busybox ]; then
                    exec /bin/busybox switch_root /newroot "$p3_init"
                fi
                exec switch_root /newroot "$p3_init"
            fi
            [ "$p3_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
            return 1
            ;;
        *)
            [ "$p3_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
            return 1
            ;;
    esac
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
        pm_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 /dev/mmcblk0p3 2>/dev/null || printf '/dev/mmcblk0p3')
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
        pm_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 /dev/mmcblk0p3 2>/dev/null || printf '/dev/mmcblk0p3')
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

# Background worker spawned after `mzdd` + `mzd-guest` launch on steady-state RO `p4` boots:
# waits briefly (`delay_us`, default 200 ms) so Guest ELF/shared-lib page-in reads uncontested
# DDR52 eMMC bandwidth, then promotes `/mnt/p3-persist` + 4 bind mounts RW (absorbing Toshiba
# MMC04G's ~600 ms cold-12V first-write FTL stall 100% off the UI critical path!) and atomically
# stamps `/run/mzd-init/p4-rw-ready`. Fails loudly (NEVER stamps marker on failure!).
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

# Run a background bring-up command at reduced CPU scheduling priority (+10 nice) whenever a
# working `nice` or `renice` binary is available, falling back cleanly to direct execution if
# absent so minimal initramfs builds never crash-loop.
# Note: Debian Bookworm `busybox-static` compiles `renice` (NOT `nice`); the `renice` path spawns
# a fresh child shell so `$$` is strictly the child PID (NEVER mutating `/init`'s own nice=0) and
# `exec`s `"$@"` with zero extra resident shell process.
run_low_prio() {
    if [ -x /usr/bin/nice ] && [ ! -L /usr/bin/nice ]; then
        /usr/bin/nice -n 10 "$@"
    elif [ -x /bin/nice ] && /bin/nice -n 10 true 2>/dev/null; then
        /bin/nice -n 10 "$@"
    elif [ -x /bin/renice ] && [ -x /bin/sh ]; then
        /bin/sh -c '/bin/renice -n 10 "$$" >/dev/null 2>&1 || /bin/renice 10 "$$" >/dev/null 2>&1 || true; exec "$@"' _ "$@"
    elif command -v nice >/dev/null 2>&1 && nice -n 10 true 2>/dev/null; then
        nice -n 10 "$@"
    elif command -v renice >/dev/null 2>&1 && command -v sh >/dev/null 2>&1; then
        sh -c 'renice -n 10 "$$" >/dev/null 2>&1 || renice 10 "$$" >/dev/null 2>&1 || true; exec "$@"' _ "$@"
    else
        "$@"
    fi
}

# Portable regular-file byte size (GNU/BusyBox stat -> BSD/macOS stat -> POSIX wc -c).
_file_size_bytes() {
    _fs_sz=$(stat -c %s "$1" 2>/dev/null || stat -f %z "$1" 2>/dev/null || wc -c < "$1" 2>/dev/null || echo "")
    printf '%s' "$_fs_sz" | tr -d ' \t\r\n'
}

# Enumerate all regular files under <dir> with exact byte sizes (`<bytes> <path>`) using ONE
# batched `find -exec stat ... {} +` invocation (zero per-file forks; cuts 36-file cold-boot Mesa
# cache staging on i.MX6Q from ~640 ms to <50 ms). Portable across BusyBox/GNU (`stat -c`) and
# BSD/macOS (`stat -f`).
_mesa_cache_stat_files() {
    _mcs_dir="$1"
    _mcs_out="$2"
    if stat -c '%s' "$_mcs_dir" >/dev/null 2>&1; then
        find "$_mcs_dir" -type f -exec stat -c '%s %n' {} + > "$_mcs_out" 2>/dev/null
    elif stat -f '%z' "$_mcs_dir" >/dev/null 2>&1; then
        find "$_mcs_dir" -type f -exec stat -f '%z %N' {} + > "$_mcs_out" 2>/dev/null
    else
        return 1
    fi
}

# Ensure a relative directory chain under a trusted root contains zero symlinks or non-dirs.
_mesa_cache_ensure_subpath() {
    _mc_root="$1"
    _mc_rel="$2"
    [ -n "$_mc_rel" ] && [ "$_mc_rel" != "." ] || return 0
    _mc_cur="$_mc_root"
    _mc_rest="$_mc_rel"
    while [ -n "$_mc_rest" ]; do
        _mc_part="${_mc_rest%%/*}"
        if [ "$_mc_part" = "$_mc_rest" ]; then
            _mc_rest=""
        else
            _mc_rest="${_mc_rest#*/}"
        fi
        case "$_mc_part" in
            ""|"."|"..")
                echo "MZD_MESA_CACHE_SYNC_FAIL: refusing unsafe relative path component '$_mc_part' in '$_mc_rel'" >&2
                return 1
                ;;
        esac
        _mc_cur="${_mc_cur}/${_mc_part}"
        if ! _p3_ensure_dir "$_mc_cur" 0700; then
            return 1
        fi
    done
    return 0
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

    _ms_bad=$(find "$ms_src" ! -type d ! -type f 2>/dev/null | head -n 1)
    if [ -n "$_ms_bad" ]; then
        echo "MZD_MESA_CACHE_STAGE_FAIL: refusing symlink or special entry $_ms_bad" >&2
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
            *' '*)
                _ms_sz="${_ms_line%% *}"
                _ms_f="${_ms_line#* }"
                ;;
            *)
                rm -f "$_ms_list" 2>/dev/null || true
                echo "MZD_MESA_CACHE_STAGE_FAIL: malformed stat line in $ms_src" >&2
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

# Zero-write steady-state sync-back of RW tmpfs Mesa shader cache -> persisted `p4` shaders dir.
# Copies ONLY new/changed shader blobs (skipping already-persisted content-addressed blobs) and
# atomically updates `index` strictly when at least 1 new blob was written or `index` is missing /
# resized on `p4`. Steady-state Boot #2+ warm boots perform LITERALLY 0 eMMC writes!
# Usage: sync_mesa_shader_cache_to_persist <tmpfs_dir> <persist_dir> [max_bytes]
sync_mesa_shader_cache_to_persist() {
    ms_src="$1"
    ms_dst="$2"
    ms_max="${3:-33554432}"
    while [ "$ms_src" != "/" ] && [ "${ms_src%/}" != "$ms_src" ]; do ms_src="${ms_src%/}"; done
    while [ "$ms_dst" != "/" ] && [ "${ms_dst%/}" != "$ms_dst" ]; do ms_dst="${ms_dst%/}"; done

    if [ -L "$ms_src" ] || [ ! -d "$ms_src" ]; then
        echo "MZD_MESA_CACHE_SYNC_FAIL: invalid tmpfs source dir $ms_src" >&2
        return 1
    fi
    if [ -L "$ms_dst" ] || [ ! -d "$ms_dst" ]; then
        echo "MZD_MESA_CACHE_SYNC_FAIL: invalid persist destination dir $ms_dst" >&2
        return 1
    fi

    _ms_bad=$(find "$ms_src" ! -type d ! -type f 2>/dev/null | head -n 1)
    if [ -n "$_ms_bad" ]; then
        echo "MZD_MESA_CACHE_SYNC_FAIL: refusing symlink or special entry in source $_ms_bad" >&2
        return 1
    fi
    _ms_bad_dst=$(find "$ms_dst" ! -type d ! -type f 2>/dev/null | head -n 1)
    if [ -n "$_ms_bad_dst" ]; then
        echo "MZD_MESA_CACHE_SYNC_FAIL: refusing symlink or special entry in persist $_ms_bad_dst" >&2
        return 1
    fi

    _ms_list="${ms_src}/.sync-list.$$"
    _ms_idx_list="${ms_src}/.sync-idx.$$"
    rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
    if ! _mesa_cache_stat_files "$ms_src" "$_ms_list"; then
        rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
        echo "MZD_MESA_CACHE_SYNC_FAIL: failed enumerating $ms_src" >&2
        return 1
    fi

    _ms_total=0
    _ms_copied=0
    _ms_idx_updated=0

    while IFS= read -r _ms_line; do
        [ -n "$_ms_line" ] || continue
        case "$_ms_line" in
            *' '*)
                _ms_sz="${_ms_line%% *}"
                _ms_f="${_ms_line#* }"
                ;;
            *)
                rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
                echo "MZD_MESA_CACHE_SYNC_FAIL: malformed stat line in $ms_src" >&2
                return 1
                ;;
        esac
        _ms_base="${_ms_f##*/}"
        case "$_ms_base" in
            .stage-list.*|.sync-list.*|.sync-idx.*|*.tmp|*.tmp.*) continue ;;
        esac
        case "$_ms_sz" in
            ''|*[!0-9]*)
                rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
                echo "MZD_MESA_CACHE_SYNC_FAIL: failed reading size of $_ms_f" >&2
                return 1
                ;;
        esac
        _ms_total=$((_ms_total + _ms_sz))
        if [ "$_ms_total" -gt "$ms_max" ]; then
            rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
            echo "MZD_MESA_CACHE_SYNC_FAIL: cache size ${_ms_total} exceeds cap ${ms_max} bytes" >&2
            return 1
        fi
        if [ "$_ms_base" = "index" ]; then
            printf '%s\n' "$_ms_f" >> "$_ms_idx_list"
            continue
        fi
        _ms_rel="${_ms_f#"$ms_src"/}"
        _ms_dst_f="${ms_dst}/${_ms_rel}"
        if [ -L "$_ms_dst_f" ] || [ -d "$_ms_dst_f" ]; then
            rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
            echo "MZD_MESA_CACHE_SYNC_FAIL: refusing non-regular destination $_ms_dst_f" >&2
            return 1
        fi
        if [ -f "$_ms_dst_f" ]; then
            _ms_dst_sz=$(_file_size_bytes "$_ms_dst_f")
            if [ "$_ms_dst_sz" = "$_ms_sz" ]; then
                continue
            fi
        fi
        case "$_ms_rel" in
            */*) _ms_rel_dir="${_ms_rel%/*}" ;;
            *) _ms_rel_dir="." ;;
        esac
        if ! _mesa_cache_ensure_subpath "$ms_dst" "$_ms_rel_dir"; then
            rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
            return 1
        fi
        _ms_tmp="${_ms_dst_f}.tmp.$$"
        rm -f "$_ms_tmp" 2>/dev/null || true
        if ! cp -f "$_ms_f" "$_ms_tmp" 2>/dev/null \
            || ! chmod 600 "$_ms_tmp" 2>/dev/null \
            || ! mv -f "$_ms_tmp" "$_ms_dst_f" 2>/dev/null; then
            rm -f "$_ms_tmp" "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
            echo "MZD_MESA_CACHE_SYNC_FAIL: atomic copy failed for $_ms_rel" >&2
            return 1
        fi
        _ms_copied=$((_ms_copied + 1))
    done < "$_ms_list"

    if [ -f "$_ms_idx_list" ]; then
        while IFS= read -r _ms_idx; do
            [ -n "$_ms_idx" ] || continue
            _ms_rel="${_ms_idx#"$ms_src"/}"
            _ms_dst_idx="${ms_dst}/${_ms_rel}"
            if [ -L "$_ms_dst_idx" ] || [ -d "$_ms_dst_idx" ]; then
                rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
                echo "MZD_MESA_CACHE_SYNC_FAIL: refusing non-regular index destination $_ms_dst_idx" >&2
                return 1
            fi
            _ms_need_idx=0
            if [ "$_ms_copied" -gt 0 ] || [ ! -f "$_ms_dst_idx" ]; then
                _ms_need_idx=1
            else
                _ms_src_isz=$(_file_size_bytes "$_ms_idx")
                _ms_dst_isz=$(_file_size_bytes "$_ms_dst_idx")
                if [ "$_ms_src_isz" != "$_ms_dst_isz" ]; then
                    _ms_need_idx=1
                fi
            fi
            if [ "$_ms_need_idx" -eq 1 ]; then
                case "$_ms_rel" in
                    */*) _ms_rel_dir="${_ms_rel%/*}" ;;
                    *) _ms_rel_dir="." ;;
                esac
                if ! _mesa_cache_ensure_subpath "$ms_dst" "$_ms_rel_dir"; then
                    rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
                    return 1
                fi
                _ms_tmp="${_ms_dst_idx}.tmp.$$"
                rm -f "$_ms_tmp" 2>/dev/null || true
                if ! cp -f "$_ms_idx" "$_ms_tmp" 2>/dev/null \
                    || ! chmod 600 "$_ms_tmp" 2>/dev/null \
                    || ! mv -f "$_ms_tmp" "$_ms_dst_idx" 2>/dev/null; then
                    rm -f "$_ms_tmp" "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
                    echo "MZD_MESA_CACHE_SYNC_FAIL: atomic index copy failed for $_ms_rel" >&2
                    return 1
                fi
                _ms_idx_updated=$((_ms_idx_updated + 1))
            fi
        done < "$_ms_idx_list"
    fi
    rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true

    if [ "$_ms_copied" -eq 0 ] && [ "$_ms_idx_updated" -eq 0 ]; then
        echo "MZD_MESA_CACHE_SYNC_CLEAN: unchanged=1 dst=${ms_dst}"
        return 0
    fi
    sync
    echo "MZD_MESA_CACHE_SYNCED: copied=${_ms_copied} index_updated=${_ms_idx_updated} dst=${ms_dst}"
    return 0
}

# Bounded wait for Guest Frame-1 (`/run/mzd/guest-ready` or `/run/mzd/healthy`) or cold-boot
# Reverse (`/run/mzd/reverse-early`, preserving FMVSS 111 zero-delay camera bring-up) so
# `mzdd` + `mzd-guest` own 100% of single-eMMC + 2-core CPU bandwidth until Frame 1 paints.
# Strictly when released via `guest_ready`/`healthy` (NEVER on `reverse_early` or `timeout`!),
# holds an additional quiet window (`reveal_hold_us`, default `350000` = 350 ms) in 25 ms slices
# polling `reverse_early` on every slice so the ~280 ms First Breath reveal animation runs
# uncontested at 60 fps while preserving `< 25 ms` FMVSS 111 Reverse preemption!
# Rejects symlinks and caps initial wait strictly at `max_ticks * 25 ms` (default 48 = 1,200 ms).
# Usage: wait_for_guest_first_frame [guest_ready_path] [healthy_path] [reverse_early_path] [max_ticks_25ms] [reveal_hold_us]
wait_for_guest_first_frame() {
    wg_ready="${1:-/run/mzd/guest-ready}"
    wg_healthy="${2:-/run/mzd/healthy}"
    wg_rev="${3:-/run/mzd/reverse-early}"
    wg_max="${4:-48}"
    wg_hold_us="${5:-350000}"
    wg_i=0
    wg_reason=""
    while [ "$wg_i" -lt "$wg_max" ]; do
        if [ -f "$wg_rev" ] && [ ! -L "$wg_rev" ]; then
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
        wg_hold_ticks=0
        if [ -n "$wg_hold_us" ] && [ "$wg_hold_us" -gt 0 ] 2>/dev/null; then
            wg_hold_ticks=$((wg_hold_us / 25000))
            [ "$wg_hold_ticks" -eq 0 ] && wg_hold_ticks=1
        fi
        wg_h=0
        while [ "$wg_h" -lt "$wg_hold_ticks" ]; do
            if [ -f "$wg_rev" ] && [ ! -L "$wg_rev" ]; then
                boot_stage "guest_first_frame_gate_reverse"
                echo "MZD_GUEST_FIRST_FRAME_GATE: reason=reverse_during_reveal wait_ms=$((wg_i * 25)) reveal_hold_ms=$((wg_h * 25))"
                return 0
            fi
            usleep 25000 2>/dev/null || sleep 0.025 2>/dev/null || sleep 1
            wg_h=$((wg_h + 1))
        done
        boot_stage "guest_first_frame_gate_ready"
        echo "MZD_GUEST_FIRST_FRAME_GATE: reason=${wg_reason} wait_ms=$((wg_i * 25)) reveal_hold_ms=$((wg_h * 25))"
        return 0
    fi
    boot_stage "guest_first_frame_gate_timeout"
    echo "MZD_GUEST_FIRST_FRAME_GATE: reason=timeout wait_ms=$((wg_max * 25)) reveal_hold_ms=0 (continuing background bring-up)" >&2
    return 1
}

# Bounded wait for `/run/mzd-init/p4-rw-ready` before starting RW-requiring services
# (`bluetoothd`, `cprxd`). Rejects symlinks and logs a loud timeout diagnostic (NEVER silent!).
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

# Initialize Path A direct `mmcblk0p3:/mzd-boot/persist/` ext4 bind-mount persistence.
# Strictly activates ONLY on internal Path A boots (`MZD_LIVE_USB_BOOT != 1`, valid non-symlink
# `/run/mzd-boot/p3-booted`, and valid non-symlink `/dev/mmcblk0p3` block device — or
# `MZD_P3_DIR_MODE=1` for unprivileged offline host tests).
# Preserves `/` strictly `MNT_READONLY` while bind-mounting:
#   - `p3:/mzd-boot/persist/bluetooth` -> `/var/lib/bluetooth`
#   - `p3:/mzd-boot/persist/carplay`   -> `/var/lib/greenlight/carplay`
#   - `p3:/mzd-boot/persist/mzd`       -> `/var/lib/mzd` (covers `system/hw-prefs.cfg` & `guest/`)
#   - `p3:/mzd-boot/persist/shaders`   -> `/var/cache/mesa-shader-cache`
# Also performs one-time upgrade migration from legacy `/dev/mmcblk0boot1` when `p3` persist is
# empty, and pins a stable per-car CSPRNG Wi-Fi PSK + timezone under `p3:/mzd-boot/persist/init/`.
# Usage: init_path_a_p3_persistence [p3_dev] [p3_mnt] [run_boot_dir] [run_init_dir] [bt_dir] [cp_dir] [mzd_dir] [shader_dir] [boot1_dev] [persist_bin]
init_path_a_p3_persistence() {
    p3p_dev="${1:-}"
    if [ -z "$p3p_dev" ]; then
        p3p_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 /dev/mmcblk0p3 2>/dev/null || printf '/dev/mmcblk0p3')
    fi
    p3p_mnt="${2:-/mnt/p3-persist}"
    p3p_run_boot="${3:-/run/mzd-boot}"
    p3p_run_init="${4:-/run/mzd-init}"
    p3p_bt_dst="${5:-/var/lib/bluetooth}"
    p3p_cp_dst="${6:-/var/lib/greenlight/carplay}"
    p3p_mzd_dst="${7:-/var/lib/mzd}"
    p3p_sh_dst="${8:-/var/cache/mesa-shader-cache}"
    p3p_boot1_dev="${9:-/dev/mmcblk0boot1}"
    p3p_persist_bin="${10:-}"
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

    # Verify genuine Path A partition (`/mzd-boot/boot-state.toml` must exist as regular non-symlink).
    p3p_mb="${p3p_mnt}/mzd-boot"
    p3p_state="${p3p_mb}/boot-state.toml"
    if [ -L "$p3p_mb" ] || [ ! -d "$p3p_mb" ] || [ -L "$p3p_state" ] || [ ! -f "$p3p_state" ]; then
        echo "MZD_P3_PERSIST_FAIL: missing valid Path A boot-state.toml under $p3p_mnt" >&2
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
    p3p_migrated_stamp="${p3p_root}/.boot1-migrated"

    # Pre-check symlink/type safety and determine whether early RW writes are required (e.g.
    # Boot #1 creating persist dirs, migrating boot1, or generating permanent Wi-Fi PSK).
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
        || [ -L "$p3p_migrated_stamp" ] || [ -d "$p3p_migrated_stamp" ]; then
        echo "MZD_P3_PERSIST_FAIL: refusing symlink or directory metadata under $p3p_root" >&2
        _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
        return 1
    fi
    if [ ! -f "$p3p_migrated_stamp" ]; then
        p3p_need_early_rw=1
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

    # One-time seamless upgrade migration from legacy mmcblk0boot1 -> p3:/mzd-boot/persist/.
    p3p_migrated=0
    if [ ! -f "$p3p_migrated_stamp" ]; then
        p3p_has_data=0
        if [ -s "$p3p_psk_persist" ]; then
            p3p_has_data=1
        fi
        if [ -s "${p3p_cp_src}/homekit.bin" ] && [ ! -L "${p3p_cp_src}/homekit.bin" ]; then
            p3p_has_data=1
        fi
        if [ "$p3p_has_data" -eq 0 ]; then
            for p3p_info in "${p3p_bt_src}"/*/*/info; do
                if [ -f "$p3p_info" ] && [ ! -L "$p3p_info" ]; then
                    p3p_has_data=1
                    break
                fi
            done
        fi

        if [ "$p3p_has_data" -eq 0 ] && [ -n "$p3p_boot1_dev" ]; then
            p3p_tmp_psk="${p3p_run_init}/.boot1-migrate-psk.$$"
            p3p_tmp_tz="${p3p_run_init}/.boot1-migrate-tz.$$"
            rm -f "$p3p_tmp_psk" "$p3p_tmp_tz" 2>/dev/null || true
            if restore_boot1_persistence "$p3p_boot1_dev" "$p3p_sh_src" "$p3p_tmp_psk" "$p3p_tmp_tz" "$p3p_persist_bin" "$p3p_bt_src" "$p3p_cp_src" >/dev/null 2>&1; then
                p3p_migrated=1
                if [ -f "$p3p_tmp_psk" ] && [ ! -L "$p3p_tmp_psk" ] && [ -r "$p3p_tmp_psk" ]; then
                    p3p_m_psk=$(head -n 1 "$p3p_tmp_psk" 2>/dev/null | tr -d '\r\n')
                    if validate_wifi_psk "$p3p_m_psk"; then
                        _p3_write_file_atomic "$p3p_psk_persist" "$p3p_m_psk" 077 || true
                    fi
                fi
                if [ -f "$p3p_tmp_tz" ] && [ ! -L "$p3p_tmp_tz" ] && [ -r "$p3p_tmp_tz" ]; then
                    p3p_m_tz=$(head -n 1 "$p3p_tmp_tz" 2>/dev/null | tr -d '\r\n ')
                    if validate_posix_tz "$p3p_m_tz"; then
                        _p3_write_file_atomic "$p3p_tz_persist" "$p3p_m_tz" 022 || true
                    fi
                fi
                echo "MZD_P3_BOOT1_MIGRATED_OK: dev=${p3p_boot1_dev}"
            fi
            rm -f "$p3p_tmp_psk" "$p3p_tmp_tz" 2>/dev/null || true
        fi
        _p3_write_file_atomic "$p3p_migrated_stamp" "migrated=${p3p_migrated}" 077 || true
        p3p_dirty=1
    fi

    # Restore or permanently pin per-car CSPRNG Wi-Fi WPA2-PSK on p3 (never log the PSK value!).
    p3p_psk_mode="generated"
    if [ -z "$p3p_psk_val" ] && [ -f "$p3p_psk_persist" ] && [ ! -L "$p3p_psk_persist" ] && [ -r "$p3p_psk_persist" ]; then
        p3p_cand_psk=$(head -n 1 "$p3p_psk_persist" 2>/dev/null | tr -d '\r\n')
        if validate_wifi_psk "$p3p_cand_psk"; then
            p3p_psk_val="$p3p_cand_psk"
        fi
    fi
    if [ -n "$p3p_psk_val" ]; then
        if [ "$p3p_migrated" -eq 1 ]; then
            p3p_psk_mode="migrated"
        else
            p3p_psk_mode="restored"
        fi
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

    echo "MZD_P3_PERSIST_OK: dev=${p3p_dev} mnt=${p3p_mnt} mode=${p3p_mode_lbl} wifi_psk=${p3p_psk_mode} migrated=${p3p_migrated}"
    return 0
}

# Mount an ext4 `mmcblk0p3` block device RW for atomic `boot-state settle`.
# After Path A `switch_root`, `mmcblk0p3`'s ext4 superblock is already live as `/` with `SB_RDONLY`,
# so a fresh direct `rw` mount returns `-EBUSY` (`sget_fc` RO mismatch). Falling back to a fresh
# `ro` mount followed by `mount -o remount,rw,sync` clears `SB_RDONLY` while keeping `/` strictly
# `MNT_READONLY`.
# Usage: mount_ext4_p3_rw_for_settle <dev> <mnt>
mount_ext4_p3_rw_for_settle() {
    ms_dev="$1"
    ms_mnt="$2"
    if mount -t ext4 -o rw,noatime,sync,nosuid,nodev,noexec "$ms_dev" "$ms_mnt" 2>/dev/null; then
        return 0
    fi
    if mount -t ext4 -o ro,noatime,nosuid,nodev,noexec "$ms_dev" "$ms_mnt" 2>/dev/null; then
        if mount -o remount,rw,sync "$ms_mnt" 2>/dev/null; then
            return 0
        fi
        umount "$ms_mnt" 2>/dev/null || true
    fi
    return 1
}

# Atomically settle Path A `mmcblk0p3:/mzd-boot/boot-state.toml` once `/run/mzd/healthy` is up.
# When `/mnt/p3-persist` is already mounted RW (`ext4`), settles directly in-place (+ `sync`) and
# NEVER remounts the shared `mmcblk0p3` ext4 superblock read-only (which would turn live
# `/var/lib/bluetooth`, `/var/lib/greenlight/carplay`, `/var/lib/mzd`, and shaders `EROFS`!).
# Usage: settle_path_a_boot_state [p3_dev] [p3_mnt] [mzd_boot_bin] [persist_mnt] [proc_mounts]
settle_path_a_boot_state() {
    sp3_dev="${1:-}"
    if [ -z "$sp3_dev" ]; then
        sp3_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 /dev/mmcblk0p3 2>/dev/null || printf '/dev/mmcblk0p3')
    fi
    sp3_mnt="${2:-/mnt/p3-settle}"
    sp3_bin="${3:-/bin/mzd-boot}"
    sp3_persist_mnt="${4:-${MZD_P3_PERSIST_MNT:-/mnt/p3-persist}}"
    sp3_proc_mounts="${5:-${MZD_PROC_MOUNTS:-/proc/mounts}}"
    sp3_dir_mode="${MZD_P3_DIR_MODE:-0}"

    [ -x "$sp3_bin" ] && [ ! -L "$sp3_bin" ] || return 1

    # Fast-path & shared-superblock safety: whenever `/mnt/p3-persist` is mounted (RW, or RO
    # awaiting async promotion), settle directly in-place (promoting RW if needed) and NEVER
    # mount a second copy + `remount,ro` (which would flip `SB_RDONLY` across `/var`!).
    if is_p3_persist_mounted "$sp3_persist_mnt" "$sp3_proc_mounts" "$sp3_dev"; then
        if ! is_p3_persist_mounted_rw "$sp3_persist_mnt" "$sp3_proc_mounts" "$sp3_dev"; then
            if ! remount_ext4_p3_persist_rw "$sp3_persist_mnt"; then
                echo "PATH_A_BOOT_SETTLE_FAIL: remount RW failed on live persist mount $sp3_persist_mnt" >&2
                return 1
            fi
            if ! is_p3_persist_mounted_rw "$sp3_persist_mnt" "$sp3_proc_mounts" "$sp3_dev"; then
                if ! mount -o remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec "$sp3_persist_mnt" 2>/dev/null; then
                    echo "PATH_A_BOOT_SETTLE_FAIL: bind remount RW failed on live persist mount $sp3_persist_mnt" >&2
                    return 1
                fi
            fi
        fi
        sp3_live_mb="${sp3_persist_mnt}/mzd-boot"
        sp3_live_state="${sp3_live_mb}/boot-state.toml"
        if [ -L "$sp3_live_mb" ] || [ ! -d "$sp3_live_mb" ] || [ -L "$sp3_live_state" ] || [ ! -f "$sp3_live_state" ]; then
            echo "PATH_A_BOOT_SETTLE_FAIL: live persist mount $sp3_persist_mnt missing valid boot-state.toml" >&2
            return 1
        fi
        sp3_err=""
        if sp3_err=$("$sp3_bin" boot-state settle --state "$sp3_live_state" 2>&1 >/dev/null); then
            sync
            return 0
        fi
        echo "PATH_A_BOOT_SETTLE_FAIL: boot-state settle failed on live $sp3_live_state (${sp3_err:-no stderr})" >&2
        return 1
    fi

    sp3_mounted=0
    if [ "$sp3_dir_mode" != "1" ]; then
        [ -b "$sp3_dev" ] && [ ! -L "$sp3_dev" ] || return 1
        mkdir -p "$sp3_mnt" 2>/dev/null || return 1
        if ! mount_ext4_p3_rw_for_settle "$sp3_dev" "$sp3_mnt"; then
            return 1
        fi
        sp3_mounted=1
    fi

    sp3_state="${sp3_mnt}/mzd-boot/boot-state.toml"
    sp3_rc=1
    if [ -f "$sp3_state" ] && [ ! -L "$sp3_state" ]; then
        sp3_err=""
        if sp3_err=$("$sp3_bin" boot-state settle --state "$sp3_state" 2>&1 >/dev/null); then
            sp3_rc=0
        else
            echo "PATH_A_BOOT_SETTLE_FAIL: boot-state settle failed on $sp3_state (${sp3_err:-no stderr})" >&2
        fi
    fi

    if [ "$sp3_mounted" -eq 1 ]; then
        sync
        mount -o remount,ro "$sp3_mnt" 2>/dev/null || true
        umount "$sp3_mnt" 2>/dev/null || true
    fi
    return "$sp3_rc"
}

# Atomically settle `#38` Stage 1 `MZB1` boot-control state in `/dev/mmcblk0boot1` (sectors 1/5):
# promotes `pending_slot -> active_slot` and resets `boot_attempts = 0`.
# Returns:
#   0 = MZB1 was present and settled cleanly
#   2 = MZB1 not present (legacy pre-Two-Stage install; caller should fall through cleanly)
#   1 = MZB1 present but settle failed loudly
# Usage: settle_mzb1_boot_state [mzd_boot_bin] [boot1_dev] [allow_regular_file]
settle_mzb1_boot_state() {
    sm_bin="${1:-/bin/mzd-boot}"
    sm_boot1="${2:-/dev/mmcblk0boot1}"
    sm_allow_reg="${3:-0}"

    [ -x "$sm_bin" ] && [ ! -L "$sm_bin" ] || return 2
    if [ "$sm_allow_reg" = "1" ]; then
        [ -f "$sm_boot1" ] && [ ! -L "$sm_boot1" ] || return 2
    else
        [ -b "$sm_boot1" ] && [ ! -L "$sm_boot1" ] || return 2
    fi

    if [ "$sm_allow_reg" = "1" ]; then
        if ! "$sm_bin" mzb1 read --boot1 "$sm_boot1" --allow-regular-file >/dev/null 2>&1; then
            return 2
        fi
        sm_err=""
        if sm_err=$("$sm_bin" mzb1 settle --boot1 "$sm_boot1" --allow-regular-file 2>&1 >/dev/null); then
            sync
            echo "MZB1_BOOT_SETTLE_OK: boot1=$sm_boot1"
            return 0
        fi
    else
        if ! "$sm_bin" mzb1 read --boot1 "$sm_boot1" >/dev/null 2>&1; then
            return 2
        fi
        sm_err=""
        if sm_err=$("$sm_bin" mzb1 settle --boot1 "$sm_boot1" 2>&1 >/dev/null); then
            sync
            echo "MZB1_BOOT_SETTLE_OK: boot1=$sm_boot1"
            return 0
        fi
    fi

    echo "MZB1_BOOT_SETTLE_FAIL: mzb1 settle failed on $sm_boot1 (${sm_err:-no stderr})" >&2
    return 1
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

# Locate executable non-symlink `mzd-persist` binary (RAM-resident in initramfs).
resolve_persist_bin() {
    if [ -n "${MZD_PERSIST_BIN:-}" ] && [ -f "$MZD_PERSIST_BIN" ] && [ -x "$MZD_PERSIST_BIN" ] && [ ! -L "$MZD_PERSIST_BIN" ]; then
        printf '%s\n' "$MZD_PERSIST_BIN"
        return 0
    fi
    for pbin in /bin/mzd-persist /usr/bin/mzd-persist; do
        if [ -f "$pbin" ] && [ -x "$pbin" ] && [ ! -L "$pbin" ]; then
            printf '%s\n' "$pbin"
            return 0
        fi
    done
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

# Execute a command while holding the shared cross-process FAT32 USB kernel `flock(2)` lock
# (`/run/mzd-init/usb-fat32.lock`), serializing `/init`, `mzd-persist`, `settle-boot.sh`, and
# `drive-diag.sh` so NO two processes ever mount/unmount the FAT32 USB concurrently!
# Priority:
#   1. `mzd-persist usb-lock --lock-file <lock_file> --timeout-ms <ms> -- <cmd...>`
#      (always RAM-resident in CMU initramfs; bounded timeout, returns 75 on lock busy)
#   2. util-linux `flock -w <timeout_s> [-E 75] <lock_file> <cmd...>` (when `-w` is supported)
#   3. Atomic directory lock fallback (unprivileged macOS host unit tests only; returns 75 on busy)
# Usage: run_with_usb_fat32_lock <lock_file> <timeout_s> <cmd> [args...]
run_with_usb_fat32_lock() {
    ul_file="${1:-${MZD_USB_FAT32_LOCK:-/run/mzd-init/usb-fat32.lock}}"
    ul_timeout_s="${2:-10}"
    shift 2
    [ "$#" -gt 0 ] || return 2
    case "$ul_timeout_s" in
        ''|*[!0-9]*) ul_timeout_s=10 ;;
    esac

    ul_parent=$(dirname "$ul_file")
    mkdir -p "$ul_parent" 2>/dev/null || true

    ul_pbin=$(resolve_persist_bin 2>/dev/null || true)
    if [ -n "$ul_pbin" ]; then
        ul_timeout_ms=$((ul_timeout_s * 1000))
        "$ul_pbin" usb-lock --lock-file "$ul_file" --timeout-ms "$ul_timeout_ms" -- "$@"
        return $?
    fi

    if command -v flock >/dev/null 2>&1; then
        ul_flock_help=$(flock --help 2>&1 || true)
        case "$ul_flock_help" in
            *-w*)
                case "$ul_flock_help" in
                    *-E*) flock -E 75 -w "$ul_timeout_s" "$ul_file" "$@" ;;
                    *) flock -w "$ul_timeout_s" "$ul_file" "$@" ;;
                esac
                return $?
                ;;
        esac
    fi

    ul_dir="${ul_file}.dir"
    ul_ds=$((ul_timeout_s * 10))
    [ "$ul_ds" -lt 1 ] && ul_ds=1
    if ! acquire_cmuboot_rw_lock "$ul_dir" "$ul_ds"; then
        return 75
    fi
    "$@"
    ul_rc=$?
    release_cmuboot_rw_lock "$ul_dir"
    return "$ul_rc"
}

# Boot-time on-demand FAT32 Live-USB persistence bootstrap (1-partition FAT32 Live USB):
#   1. Acquires shared `/run/mzd-init/usb-fat32.lock` inside `mzd-persist` and mounts
#      `boot_dev` strictly RO (<20 ms) to verify removable USB + `cmu-boot.toml` + `mzd-carrier`
#      and restore on-disk `greenlight-data/` (`wifi_psk`, `timezone`, `last_paired_iphone_mac`,
#      `vaults/bluez.vault`, `vaults/carplay-homekit.vault`) when Stage-1 RAM vault did not already
#      complete restore (`vault_complete == 0`).
#   2. On first boot ever (when `<run_dir>/wifi-psk` is still absent), performs ONE brief `rw,sync`
#      burst via `mzd-persist wifi-psk --live-usb` to pin CSPRNG WPA2-PSK + `mzd-vault.bin`
#      across restarts and immediately unmounts!
#   3. ONLY after verification & first-boot PSK pinning succeed, atomically publishes `boot_dev` to
#      `<run_dir>/live-usb-dev`.
# Usage: init_live_usb_persistence <boot_dev_or_dir> [run_dir] [bluez_dir] [carplay_dir] [mnt_dir] [lock_file] [vault_complete]
init_live_usb_persistence() {
    lu_target="$1"
    lu_run="${2:-/run/mzd-init}"
    lu_bluez="${3:-/var/lib/bluetooth}"
    lu_carplay="${4:-/var/lib/greenlight/carplay}"
    lu_mnt="${5:-/mnt/liveusb}"
    lu_lock="${6:-${MZD_USB_FAT32_LOCK:-/run/mzd-init/usb-fat32.lock}}"
    lu_vault_complete="${7:-0}"
    lu_log="${MZD_PERSIST_INIT_LOG:-/tmp/persist-init.log}"

    [ -n "$lu_target" ] || return 1
    lu_pbin=$(resolve_persist_bin 2>/dev/null || true)
    [ -n "$lu_pbin" ] || return 1

    lu_flag="--live-usb"
    if [ -d "$lu_target" ] && [ ! -L "$lu_target" ]; then
        lu_flag="--live-usb-dir"
    elif [ ! -b "$lu_target" ] || [ -L "$lu_target" ]; then
        return 1
    fi

    mkdir -p "$lu_run" "$lu_mnt" 2>/dev/null || true

    # Step 1: Strictly RO verification + restore (skip overwriting live /var/lib/bluetooth when
    # Stage-1 RAM vault already restored everything before Step 4 started bluetoothd!).
    if [ "$lu_vault_complete" = "1" ]; then
        if ! "$lu_pbin" status "$lu_flag" "$lu_target" \
            --live-usb-mount "$lu_mnt" \
            --usb-lock-file "$lu_lock" >>"$lu_log" 2>&1; then
            return 1
        fi
    else
        if ! "$lu_pbin" restore "$lu_flag" "$lu_target" \
            --live-usb-mount "$lu_mnt" \
            --usb-lock-file "$lu_lock" \
            --bluez-dir "$lu_bluez" \
            --carplay-dir "$lu_carplay" \
            --wifi-psk-out "$lu_run/wifi-psk" \
            --timezone-out "$lu_run/timezone" \
            --last-bt-mac-out "$lu_run/last-bt-mac" >>"$lu_log" 2>&1; then
            return 1
        fi
    fi

    # Step 2: First boot ever (no persisted Wi-Fi PSK yet) -> ONE brief rw,sync burst to pin
    # CSPRNG PSK + GLV1 BEFORE publishing live-usb-dev!
    if [ ! -s "$lu_run/wifi-psk" ] || [ -L "$lu_run/wifi-psk" ]; then
        "$lu_pbin" wifi-psk "$lu_flag" "$lu_target" \
            --live-usb-mount "$lu_mnt" \
            --usb-lock-file "$lu_lock" \
            --out "$lu_run/wifi-psk" >>"$lu_log" 2>&1 || true
    fi

    # Step 3: Publish verified removable Live-USB device atomically for on-demand persistence!
    lu_dev_file="$lu_run/live-usb-dev"
    lu_dev_tmp="${lu_dev_file}.tmp.$$"
    rm -f "$lu_dev_tmp" 2>/dev/null || true
    if ( umask 022 && printf '%s\n' "$lu_target" > "$lu_dev_tmp" ) 2>/dev/null; then
        mv -f "$lu_dev_tmp" "$lu_dev_file" 2>/dev/null || rm -f "$lu_dev_tmp" 2>/dev/null || true
    fi

    echo "MZD_LIVE_USB_PERSIST_OK: target=$lu_target vault_complete=$lu_vault_complete"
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

# Discover the most recently paired iPhone Bluetooth MAC for Warm Fast-Connect (#3 / #41).
# Sources (highest priority first):
#   1. ${MZD_INIT_RUN_DIR:-/run/mzd-init}/last-bt-mac (pre-staged RAM vault from mzd-carrier)
#   2. ${CPRX_STATE_DIR:-/var/lib/mzd/cprxd}/bt-last.txt & /var/lib/greenlight/carplay/bt-last.txt
#   3. <data_dir>/greenlight-data/last_paired_iphone_mac (plain single MAC)
#   4. <data_dir>/greenlight-data/carplay_pairings.glp (highest last_seen_epoch_s with bt_mac)
#   5. <bluez_dir>/*/*/info (restored BlueZ bonded device with [LinkKey] or Paired=true)
find_last_paired_bt_mac() {
    data_dir="$1"
    bluez_dir="${2:-/var/lib/bluetooth}"
    run_dir="${MZD_INIT_RUN_DIR:-/run/mzd-init}"
    carplay_dir="${CPRX_STATE_DIR:-/var/lib/mzd/cprxd}"

    for mac_file in "$run_dir/last-bt-mac" "$carplay_dir/bt-last.txt" "/var/lib/greenlight/carplay/bt-last.txt"; do
        if [ -f "$mac_file" ] && [ ! -L "$mac_file" ] && [ -r "$mac_file" ]; then
            cand=$(head -n 1 "$mac_file" 2>/dev/null | tr -d '\r\n ')
            if validate_bt_mac "$cand"; then
                printf '%s\n' "$(printf '%s' "$cand" | tr 'a-f' 'A-F')"
                return 0
            fi
        fi
    done

    mac_file="$data_dir/greenlight-data/last_paired_iphone_mac"
    if [ -n "$data_dir" ] && [ -f "$mac_file" ] && [ ! -L "$mac_file" ] && [ -r "$mac_file" ]; then
        cand=$(head -n 1 "$mac_file" 2>/dev/null | tr -d '\r\n ')
        if validate_bt_mac "$cand"; then
            printf '%s\n' "$(printf '%s' "$cand" | tr 'a-f' 'A-F')"
            return 0
        fi
    fi

    if [ -n "$data_dir" ]; then
        for glp_file in "$data_dir/greenlight-data/carplay_pairings.glp" "$data_dir/greenlight-data/carplay_pairings.glp.bak"; do
            [ -f "$glp_file" ] && [ ! -L "$glp_file" ] && [ -r "$glp_file" ] || continue
            # Strip binary GLP1 header bytes AND newlines (mzd-persist writes pretty-printed
            # multi-line JSON via serde_json::to_vec_pretty) so bt_mac and last_seen_epoch_s stay
            # inside the same '{' object chunk.
            cand=$( (LC_ALL=C tr -cd '\040-\176' < "$glp_file" 2>/dev/null; printf '\n') | awk '
                BEGIN { best_ts = -1; best_mac = "" }
                {
                    n = split($0, parts, "{")
                    for (i = 1; i <= n; i++) {
                        seg = parts[i]
                        mac = ""
                        ts = 0
                        if (match(seg, /"bt_mac"[[:space:]]*:[[:space:]]*"[0-9A-Fa-f:]+"/)) {
                            m = substr(seg, RSTART, RLENGTH)
                            sub(/.*"bt_mac"[[:space:]]*:[[:space:]]*"/, "", m)
                            sub(/".*/, "", m)
                            mac = m
                        }
                        if (match(seg, /"last_seen_epoch_s"[[:space:]]*:[[:space:]]*[0-9]+/)) {
                            t = substr(seg, RSTART, RLENGTH)
                            sub(/.*"last_seen_epoch_s"[[:space:]]*:[[:space:]]*/, "", t)
                            ts = t + 0
                        }
                        if (mac != "" && ts >= best_ts) {
                            best_ts = ts
                            best_mac = mac
                        }
                    }
                }
                END { if (best_mac != "") print best_mac }
            ' 2>/dev/null || true)
            if validate_bt_mac "$cand"; then
                printf '%s\n' "$(printf '%s' "$cand" | tr 'a-f' 'A-F')"
                return 0
            fi
        done
    fi

    if [ -d "$bluez_dir" ]; then
        for info in "$bluez_dir"/*/*/info; do
            [ -f "$info" ] && [ ! -L "$info" ] && [ -r "$info" ] || continue
            if grep -Eq '^(\[LinkKey\]|Paired=true)$' "$info" 2>/dev/null; then
                dev_dir=$(dirname "$info")
                cand=$(basename "$dev_dir")
                if validate_bt_mac "$cand"; then
                    printf '%s\n' "$(printf '%s' "$cand" | tr 'a-f' 'A-F')"
                    return 0
                fi
            fi
        done
    fi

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

# Return parent disk basename for a removable USB-mass-storage partition path, strictly
# rejecting ALL internal flash / MMC controllers (Zero-Brick defense-in-depth: on Mazda Gen-1,
# internal eMMC usdhc3 IS mmcblk0 while removable SD & USB ports sit behind usbh1 as /dev/sd*).
# Examples: /dev/sda1 -> sda, /dev/sdb12 -> sdb
# Rejects:  mmcblk*, mtd*, ubi*, loop*, ram*, zram*
disk_name_of_part() {
    base=$(basename "$1")
    case "$base" in
        mmcblk*|mtd*|ubi*|loop*|ram*|zram*)
            return 1
            ;;
        sd[a-z][0-9]*)
            # Strip trailing digits (sd[a-z] is 3 chars)
            printf '%s\n' "$(printf '%s' "$base" | cut -c1-3)"
            return 0
            ;;
        sd[a-z])
            printf '%s\n' "$base"
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

# Fail-closed check whether a disk basename is a removable, writable USB/SD mass-storage disk
# (`sd[a-z]` ONLY — strictly rejects internal `mmcblk*`/`ffx*`/`mtd*`, non-removable disks,
# and read-only Mazda OEM Nav SD cards via `/sys/block/<disk>/{removable,ro}`).
# Usage: is_removable_writable_sd_disk <disk_name> [part_name] [sys_block_dir]
is_removable_writable_sd_disk() {
    rw_disk="$1"
    rw_part="${2:-}"
    rw_sys="${3:-/sys/block}"
    case "$rw_disk" in
        sd[a-z]) ;;
        *) return 1 ;;
    esac
    [ -d "${rw_sys}/${rw_disk}" ] || return 1
    if [ -r "${rw_sys}/${rw_disk}/removable" ]; then
        rw_rem=$(head -n 1 "${rw_sys}/${rw_disk}/removable" 2>/dev/null | tr -d '\r\n ')
        [ "$rw_rem" = "1" ] || return 1
    else
        return 1
    fi
    if [ -r "${rw_sys}/${rw_disk}/ro" ]; then
        rw_ro=$(head -n 1 "${rw_sys}/${rw_disk}/ro" 2>/dev/null | tr -d '\r\n ')
        [ "$rw_ro" = "1" ] && return 1
    fi
    if [ -n "$rw_part" ] && [ -r "${rw_sys}/${rw_disk}/${rw_part}/ro" ]; then
        rw_pro=$(head -n 1 "${rw_sys}/${rw_disk}/${rw_part}/ro" 2>/dev/null | tr -d '\r\n ')
        [ "$rw_pro" = "1" ] && return 1
    fi
    return 0
}

# Read ext4 volume label (s_volume_name[16]) using sector-aligned dd (zero blkid dependency).
# Stops at the first NUL byte so stale bytes after '\0' in s_volume_name[16] never corrupt matching.
# Prints label and returns 0 if ext4 superblock magic 0xEF53 (LE: 53 ef) matches; else returns 1.
read_ext4_label() {
    dev="$1"
    [ -r "$dev" ] || return 1
    magic=$(dd if="$dev" bs=512 skip=2 count=1 2>/dev/null | dd bs=1 skip=56 count=2 2>/dev/null | od -An -tx1 2>/dev/null | tr -d ' \t\n\r')
    [ "$magic" = "53ef" ] || return 1
    lbl=$(dd if="$dev" bs=512 skip=2 count=1 2>/dev/null | dd bs=1 skip=120 count=16 2>/dev/null | LC_ALL=C tr '\000' '\n' | head -n 1 | LC_ALL=C tr -cd '\040-\176' | sed 's/[[:space:]]*$//')
    printf '%s\n' "$lbl"
    return 0
}

# Read FAT32/FAT16 BPB volume label using sector-aligned dd (zero blkid dependency).
# Prints label (may be empty if unlabeled) and returns 0 if valid FAT boot sector; else returns 1.
read_fat_label() {
    dev="$1"
    [ -r "$dev" ] || return 1
    sig=$(dd if="$dev" bs=512 count=1 2>/dev/null | dd bs=1 skip=510 count=2 2>/dev/null | od -An -tx1 2>/dev/null | tr -d ' \t\n\r')
    [ "$sig" = "55aa" ] || return 1
    fs32=$(dd if="$dev" bs=512 count=1 2>/dev/null | dd bs=1 skip=82 count=5 2>/dev/null | LC_ALL=C tr -cd 'A-Z0-9')
    if [ "$fs32" = "FAT32" ]; then
        lbl=$(dd if="$dev" bs=512 count=1 2>/dev/null | dd bs=1 skip=71 count=11 2>/dev/null | LC_ALL=C tr -cd '\040-\176' | sed 's/[[:space:]]*$//')
        printf '%s\n' "$lbl"
        return 0
    fi
    fs16=$(dd if="$dev" bs=512 count=1 2>/dev/null | dd bs=1 skip=54 count=4 2>/dev/null | LC_ALL=C tr -cd 'A-Z0-9')
    if [ "$fs16" = "FAT1" ]; then
        lbl=$(dd if="$dev" bs=512 count=1 2>/dev/null | dd bs=1 skip=43 count=11 2>/dev/null | LC_ALL=C tr -cd '\040-\176' | sed 's/[[:space:]]*$//')
        printf '%s\n' "$lbl"
        return 0
    fi
    return 1
}

# Strictly read-only probe checking whether a FAT16/FAT32 removable partition holds a
# valid mzd-boot Live-CD / CMUBOOT root (regular non-symlink cmu-boot.toml AND mzd-carrier,
# or legacy greenlight-boot).
# Overridable via MZD_CMUBOOT_PROBE_CMD in offline unit tests (never mounts when non-block mock).
probe_fat_has_cmuboot() {
    pf_dev="$1"
    pf_mnt="${2:-/tmp/cmuboot-probe}"

    if [ -n "${MZD_CMUBOOT_PROBE_CMD:-}" ]; then
        "$MZD_CMUBOOT_PROBE_CMD" "$pf_dev"
        return $?
    fi

    [ -b "$pf_dev" ] || return 1
    mkdir -p "$pf_mnt" 2>/dev/null || return 1
    if ! mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$pf_dev" "$pf_mnt" 2>/dev/null; then
        return 1
    fi
    pf_ok=1
    if [ -f "$pf_mnt/cmu-boot.toml" ] && [ ! -L "$pf_mnt/cmu-boot.toml" ] \
        && { { [ -f "$pf_mnt/mzd-carrier" ] && [ ! -L "$pf_mnt/mzd-carrier" ]; } \
             || { [ -f "$pf_mnt/greenlight-boot" ] && [ ! -L "$pf_mnt/greenlight-boot" ]; }; }; then
        pf_ok=0
    fi
    umount "$pf_mnt" 2>/dev/null || umount -l "$pf_mnt" 2>/dev/null || true
    return "$pf_ok"
}

# Discover the 1-partition FAT32 mzd-boot Live USB (`CMUBOOT` label or unlabeled FAT16/FAT32
# containing regular non-symlink `cmu-boot.toml` + `mzd-carrier`) AND any separate removable
# USB media partition (strictly excluding MZD_BOOT_DISK so Live USB never collides with /mnt/usb,
# and strictly scanning USB /dev/sd* so internal eMMC /dev/mmcblk* is NEVER touched).
# Usage: discover_storage_partitions [/dev] [probe_seen_file]
discover_storage_partitions() {
    dev_dir="${1:-/dev}"
    probe_seen="${2:-}"
    MZD_BOOT_DEV=""
    MZD_BOOT_DISK=""
    MZD_USB_MEDIA_DEV=""
    MZD_USB_MEDIA_FSTYPE=""

    # Pass 1a: Lock onto a labeled FAT32 CMUBOOT Live USB partition first.
    for dev in "$dev_dir"/sd[a-z][0-9]*; do
        [ -e "$dev" ] || continue
        disk=$(disk_name_of_part "$dev") || continue
        if lbl=$(read_fat_label "$dev") && [ "$lbl" = "CMUBOOT" ]; then
            MZD_BOOT_DEV="$dev"
            MZD_BOOT_DISK="$disk"
            break
        fi
    done

    # Pass 1b (unlabeled Live-USB stick, e.g. "NO NAME"): probe removable /dev/sd* FAT partitions
    # strictly RO once (with optional negative-cache seen file so music sticks are never re-mounted)
    # looking for regular non-symlink cmu-boot.toml + mzd-carrier at root.
    if [ -z "$MZD_BOOT_DEV" ]; then
        for dev in "$dev_dir"/sd[a-z][0-9]* "$dev_dir"/sd[a-z]; do
            [ -e "$dev" ] || continue
            base=$(basename "$dev")
            case "$base" in
                sd[a-z])
                    [ -e "${dev}1" ] && continue
                    ;;
                sd[a-z][0-9]*)
                    ;;
                *)
                    continue
                    ;;
            esac
            disk=$(disk_name_of_part "$dev") || continue
            read_fat_label "$dev" >/dev/null 2>&1 || continue
            if [ -n "$probe_seen" ] && [ -f "$probe_seen" ] && grep -Fxq "$dev" "$probe_seen" 2>/dev/null; then
                continue
            fi
            if probe_fat_has_cmuboot "$dev" "${MZD_CMUBOOT_PROBE_MNT:-/tmp/cmuboot-probe}"; then
                MZD_BOOT_DEV="$dev"
                MZD_BOOT_DISK="$disk"
                break
            elif [ -n "$probe_seen" ]; then
                printf '%s\n' "$dev" >> "$probe_seen" 2>/dev/null || true
            fi
        done
    fi

    # Pass 2: Pick first non-boot removable USB media partition (NEVER on MZD_BOOT_DISK!).
    for dev in "$dev_dir"/sd[a-z][0-9]* "$dev_dir"/sd[a-z]; do
        [ -e "$dev" ] || continue
        disk=$(disk_name_of_part "$dev") || continue

        # Skip the entire Live USB disk
        if [ -n "$MZD_BOOT_DISK" ] && [ "$disk" = "$MZD_BOOT_DISK" ]; then
            continue
        fi

        # If scanning a whole disk (/dev/sdb), skip it if partitioned (/dev/sdb1 exists)
        base=$(basename "$dev")
        case "$base" in
            sd[a-z])
                [ -e "${dev}1" ] && continue
                ;;
        esac

        if lbl=$(read_fat_label "$dev"); then
            case "$lbl" in
                CMUBOOT) continue ;;
            esac
            MZD_USB_MEDIA_DEV="$dev"
            MZD_USB_MEDIA_FSTYPE="vfat"
            break
        fi
        if read_ext4_label "$dev" >/dev/null 2>&1; then
            MZD_USB_MEDIA_DEV="$dev"
            MZD_USB_MEDIA_FSTYPE="ext4"
            break
        fi
    done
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

# Cold Direct-IBC GPIO safety initialization (Issue #46):
# - DI_ACC_SENSE (gpio-106 = GPIO4_IO10): IBC 1.68.21 leaves GDIR=1, DR=0 (OUTPUT-LOW!).
#   Export via sysfs and switch to direction=in BEFORE mzdd starts (NOT DTS gpio-hog,
#   which would claim the line exclusively and return -EBUSY to sysfs/prewake.rs).
# - MFi 2.0C Reset (gpio-16 = GPIO1_IO16): IBC 1.68.21 leaves GDIR=1, DR=0 (HELD IN RESET!)
#   for ~700 ms from power-on; release to output-high at T=0 so MFi wakes before CarPlay auth.
# - DO_WDI (gpio-84 = GPIO3_IO20): export as output-low and emit one immediate watchdog pulse
#   at T=0 so external hardware WDI never approaches its ~4.7 s reset ceiling.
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

# Unpack a regular, non-symlink CMUBOOT/mzd-vault.bin (or legacy greenlight-vault.bin, <= 8192 B)
# under Direct-IBC where Stage-1 RAM vault handoff (0x37ff2000) did not run.
# Usage: unpack_cmuboot_vault_file <vault_file> [run_dir] [bluez_dir] [carplay_dir]
unpack_cmuboot_vault_file() {
    u_src="$1"
    u_run="${2:-/run/mzd-init}"
    u_bluez="${3:-/var/lib/bluetooth}"
    u_carplay="${4:-/var/lib/greenlight/carplay}"
    u_boot_bin="${MZD_BOOT_BIN:-/bin/mzd-carrier}"
    u_tmp="${TMPDIR:-/tmp}/.cmuboot-vault.$$.bin"

    [ -x "$u_boot_bin" ] || return 1
    [ -f "$u_src" ] && [ ! -L "$u_src" ] && [ -s "$u_src" ] || return 1

    u_sz=$(wc -c < "$u_src" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
    case "$u_sz" in
        ""|*[!0-9]*) return 1 ;;
    esac
    if [ "$u_sz" -lt 16 ] || [ "$u_sz" -gt 8192 ]; then
        return 1
    fi

    rm -f "$u_tmp" 2>/dev/null || true
    if ! (
        umask 077
        dd if=/dev/zero bs=8192 count=1 of="$u_tmp" 2>/dev/null \
            && dd if="$u_src" of="$u_tmp" bs=8192 count=1 conv=notrunc 2>/dev/null
    ); then
        rm -f "$u_tmp" 2>/dev/null || true
        return 1
    fi

    u_out=$("$u_boot_bin" vault-unpack --dev "$u_tmp" --phys 0 --scrub \
        --run-dir "$u_run" --bluez-dir "$u_bluez" --carplay-dir "$u_carplay" \
        2>"${TMPDIR:-/tmp}/vault-cmuboot-unpack.log" || true)
    rm -f "$u_tmp" 2>/dev/null || true

    case "$u_out" in
        *VAULT_UNPACKED*)
            return 0
            ;;
    esac
    return 1
}

# Opt-in Phase 2B Fast-Boot eMMC boot1 persistence restore:
# Invokes mzd-persist in strict read-only restore mode against /dev/mmcblk0boot1
# (GLC1/GLB1/GLM1 layout) at T~0.15 s so Frame 1 gets warm Mesa shaders and T=0 wireless
# bring-up gets PSK/BlueZ/CarPlay/TZ with zero SD card wait.
# Fail-closed: rejects any non-boot1 block device path (mmcblk0, mmcblk0p*, mmcblk0boot0,
# mmcblk0rpmb, mtd*, ffx*) and is a 0-ns no-op on SD-only builds where boot1 does not exist.
# Usage: restore_boot1_persistence [boot1_dev] [shader_dir] [wifi_psk_out] [timezone_out] [persist_bin] [bluez_dir] [carplay_dir]
restore_boot1_persistence() {
    b1_dev="${1:-/dev/mmcblk0boot1}"
    b1_shader_dir="${2:-/var/cache/mesa-shader-cache}"
    b1_psk_out="${3:-/run/mzd-init/wifi-psk}"
    b1_tz_out="${4:-/run/mzd-init/timezone}"
    b1_bin="${5:-}"
    b1_bluez_dir="${6:-}"
    b1_carplay_dir="${7:-}"
    b1_flag="--boot1"

    case "$b1_dev" in
        /dev/mmcblk0boot1)
            [ -b "$b1_dev" ] && [ ! -L "$b1_dev" ] || return 1
            ;;
        *)
            # Allow regular test image files strictly when basename matches mmcblk0boot1*
            # and NEVER permit mmcblk0, mmcblk0p*, mmcblk0boot0, mmcblk0rpmb, mtd*, or ffx*.
            b1_base=$(basename "$b1_dev")
            case "$b1_base" in
                mmcblk0boot1|mmcblk0boot1.*)
                    [ -f "$b1_dev" ] && [ ! -L "$b1_dev" ] || return 1
                    b1_flag="--boot1-image"
                    ;;
                *)
                    return 1
                    ;;
            esac
            ;;
    esac

    if [ -z "$b1_bin" ]; then
        b1_bin=$(resolve_persist_bin 2>/dev/null || true)
    fi
    [ -n "$b1_bin" ] && [ -x "$b1_bin" ] || return 1

    set -- "$b1_bin" restore "$b1_flag" "$b1_dev" --shader-dir "$b1_shader_dir" --wifi-psk-out "$b1_psk_out" --timezone-out "$b1_tz_out"
    if [ -n "$b1_bluez_dir" ]; then
        set -- "$@" --bluez-dir "$b1_bluez_dir"
    fi
    if [ -n "$b1_carplay_dir" ]; then
        set -- "$@" --carplay-dir "$b1_carplay_dir"
    fi
    b1_out=$("$@" 2>"${TMPDIR:-/tmp}/boot1-restore.log" || true)
    case "$b1_out" in
        *BOOT1_RESTORE_OK*|*RESTORE_OK*|*BOOT1_RESTORED*)
            printf '%s\n' "$b1_out"
            return 0
            ;;
    esac
    if [ -s "$b1_psk_out" ] && [ ! -L "$b1_psk_out" ]; then
        return 0
    fi
    return 1
}

# Real-car headless USB escape-hatch lifeline (#52):
# Inspects a mounted read-only directory (or scans removable FAT32 /dev/sd* partitions
# mounted strictly RO `nosuid,nodev,noexec`, NEVER touching internal mmcblk*/mtd*!) for a
# regular non-symlink `boot-stock` or `greenlight-boot-stock` trigger file at root.
# When found and the Split-TOOB Stock image exists, invokes `mzd-carrier kexec-stock`.
# Strictly 0-ns no-op when stock_img is absent (e.g. default SD-only builds).
# Usage: check_usb_dir_boot_stock <mounted_dir> [stock_img] [boot_bin] [source_label]
check_usb_dir_boot_stock() {
    u_dir="$1"
    u_stock="${2:-/lib/stock/ffx00-stock.bin}"
    u_boot="${3:-${MZD_BOOT_BIN:-/bin/mzd-carrier}}"
    u_label="${4:-$u_dir}"

    [ -d "$u_dir" ] && [ ! -L "$u_dir" ] || return 1
    [ -f "$u_stock" ] && [ ! -L "$u_stock" ] || return 1
    [ -x "$u_boot" ] || return 1

    for u_trig in boot-stock greenlight-boot-stock; do
        u_path="${u_dir}/${u_trig}"
        if [ -f "$u_path" ] && [ ! -L "$u_path" ]; then
            echo "USB_ESCAPE_HATCH_TRIGGERED: src=${u_label} trigger=${u_trig} img=${u_stock} -> kexec-stock"
            return 0
        fi
    done
    return 1
}

# Scan removable FAT32 /dev/sd* partitions strictly RO (nosuid,nodev,noexec) for headless
# `boot-stock` / `greenlight-boot-stock` escape hatch and invoke `kexec-stock` if triggered.
# Uses a dedicated mountpoint (default /tmp/usb-escape, never colliding with /mnt/usb) and
# optional seen-device cache file so newly-enumerated USB Port 2/3 drives are always checked
# across the boot window without re-mounting already-checked drives.
# Usage: scan_usb_boot_stock_escape [dev_dir] [mount_dir] [stock_img] [boot_bin] [seen_file]
scan_usb_boot_stock_escape() {
    e_dev_dir="${1:-/dev}"
    e_mnt="${2:-/tmp/usb-escape}"
    e_stock="${3:-/lib/stock/ffx00-stock.bin}"
    e_boot="${4:-${MZD_BOOT_BIN:-/bin/mzd-carrier}}"
    e_seen="${5:-}"

    [ -f "$e_stock" ] && [ ! -L "$e_stock" ] || return 1
    [ -x "$e_boot" ] || return 1
    mkdir -p "$e_mnt" 2>/dev/null || return 1

    for e_dev in "$e_dev_dir"/sd[a-z][0-9]* "$e_dev_dir"/sd[a-z]; do
        [ -b "$e_dev" ] || continue
        disk_name_of_part "$e_dev" >/dev/null 2>&1 || continue
        case "$(basename "$e_dev")" in
            sd[a-z]) [ -e "${e_dev}1" ] && continue ;;
        esac
        if [ -n "$e_seen" ] && [ -f "$e_seen" ] && grep -Fxq "$e_dev" "$e_seen" 2>/dev/null; then
            continue
        fi
        read_fat_label "$e_dev" >/dev/null 2>&1 || continue
        if mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$e_dev" "$e_mnt" 2>/dev/null; then
            if [ -n "$e_seen" ]; then
                printf '%s\n' "$e_dev" >> "$e_seen" 2>/dev/null || true
            fi
            e_hit=0
            if check_usb_dir_boot_stock "$e_mnt" "$e_stock" "$e_boot" "$e_dev"; then
                e_hit=1
            fi
            umount "$e_mnt" 2>/dev/null || umount -l "$e_mnt" 2>/dev/null || true
            if [ "$e_hit" -eq 1 ]; then
                "$e_boot" kexec-stock --ffx00-image "$e_stock" 2>/tmp/usb-escape-kexec.log || true
                return 0
            fi
        fi
    done
    return 1
}

# Score 2.4 GHz non-overlapping Wi-Fi channels (1=2412, 6=2437, 11=2462 MHz) from full
# `iw dev <if> scan` text using linear signal-power interference summation (zero libm
# dependency for BusyBox awk) with exact ±20 MHz channel overlap weighting (`|df| <= 20 MHz`)
# and deterministic tie-break 6 -> 11 -> 1 (center Ch 6 preferred over band-edge channels,
# matching Stock Mazda / Open Connect).
# Usage: select_quiet_wifi_channel [scan_file]   (reads stdin when scan_file omitted)
# Output: selected=<1|6|11> ch1=<count>/<max_dbm|none> ch6=<count>/<max_dbm|none> ch11=<count>/<max_dbm|none>
select_quiet_wifi_channel() {
    sq_src="${1:-}"
    sq_awk='
        BEGIN {
            m[0]=100; m[1]=126; m[2]=158; m[3]=200; m[4]=251;
            m[5]=316; m[6]=398; m[7]=501; m[8]=631; m[9]=794;
            cands[1]=1;  cfreq[1]=2412;
            cands[2]=6;  cfreq[6]=2437;
            cands[3]=11; cfreq[11]=2462;
            for (k = 1; k <= 3; k++) {
                c = cands[k]
                score[c] = 0
                cnt[c] = 0
                has_max[c] = 0
                max_dbm[c] = -200
            }
            in_bss = 0
            freq_mhz = 0
            ds_ch = 0
            sig = -95
            has_sig = 0
        }
        function flush_bss(    eff_freq, db, dec, rem, p, i, k, c, df) {
            if (!in_bss) return
            eff_freq = (ds_ch >= 1 && ds_ch <= 13) ? (2407 + ds_ch * 5) : freq_mhz
            if (eff_freq < 2412 || eff_freq > 2472) return
            db = int(sig + 100.5)
            if (db < 0) db = 0
            if (db > 90) db = 90
            dec = int(db / 10)
            rem = db - dec * 10
            p = m[rem]
            for (i = 0; i < dec; i++) p = p * 10
            for (k = 1; k <= 3; k++) {
                c = cands[k]
                df = eff_freq - cfreq[c]
                if (df < 0) df = -df
                if (df <= 20) {
                    score[c] += p * (25.0 - df) / 25.0
                    cnt[c]++
                    if (has_sig && (!has_max[c] || sig > max_dbm[c])) {
                        max_dbm[c] = sig
                        has_max[c] = 1
                    }
                }
            }
        }
        /^BSS[[:space:]]+/ {
            flush_bss()
            in_bss = 1
            freq_mhz = 0
            ds_ch = 0
            sig = -95
            has_sig = 0
            next
        }
        in_bss && /^[[:space:]]*freq:[[:space:]]*[0-9]+/ {
            f = $0
            sub(/^[[:space:]]*freq:[[:space:]]*/, "", f)
            sub(/[^0-9.].*$/, "", f)
            fv = int(f + 0.5)
            if (fv >= 2412 && fv <= 2472) {
                freq_mhz = fv
            }
            next
        }
        in_bss && /^[[:space:]]*DS Parameter set:[[:space:]]*channel[[:space:]]+[0-9]+/ {
            d = $0
            sub(/.*channel[[:space:]]+/, "", d)
            sub(/[^0-9].*$/, "", d)
            dv = d + 0
            if (dv >= 1 && dv <= 13) ds_ch = dv
            next
        }
        in_bss && /^[[:space:]]*\*[[:space:]]*primary channel:[[:space:]]*[0-9]+/ {
            d = $0
            sub(/.*primary channel:[[:space:]]*/, "", d)
            sub(/[^0-9].*$/, "", d)
            dv = d + 0
            if (dv >= 1 && dv <= 13) ds_ch = dv
            next
        }
        in_bss && /^[[:space:]]*signal:[[:space:]]*-?[0-9]+/ {
            s = $0
            sub(/^[[:space:]]*signal:[[:space:]]*/, "", s)
            sub(/[^0-9.-].*$/, "", s)
            sig = s + 0
            has_sig = 1
            next
        }
        END {
            flush_bss()
            best = 11
            best_score = score[11]
            if (score[1] < best_score) {
                best = 1
                best_score = score[1]
            }
            if (score[6] < best_score) {
                best = 6
                best_score = score[6]
            }
            s1  = cnt[1]  "/" (has_max[1]  ? sprintf("%.0f", max_dbm[1])  : "none")
            s6  = cnt[6]  "/" (has_max[6]  ? sprintf("%.0f", max_dbm[6])  : "none")
            s11 = cnt[11] "/" (has_max[11] ? sprintf("%.0f", max_dbm[11]) : "none")
            printf "selected=%d ch1=%s ch6=%s ch11=%s\n", best, s1, s6, s11
        }
    '
    if [ -n "$sq_src" ]; then
        if [ -f "$sq_src" ] && [ -r "$sq_src" ]; then
            awk "$sq_awk" "$sq_src" 2>/dev/null || echo "selected=11 ch1=0/none ch6=0/none ch11=0/none"
        else
            echo "selected=11 ch1=0/none ch6=0/none ch11=0/none"
        fi
    else
        awk "$sq_awk" 2>/dev/null || echo "selected=11 ch1=0/none ch6=0/none ch11=0/none"
    fi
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

# Build runtime udhcpd.conf atomically with validated persisted `static_lease <mac> <ip>` lines
# restored from /var/lib/greenlight/carplay/dhcp-leases.txt (part of carplay-homekit vault +
# GLV1 mzd-vault.bin + boot1 GLB1). Lets BusyBox udhcpd reply DHCP ACK in <5 ms on iOS
# INIT-REBOOT instead of DHCP NAK (+2.66 s teardown/backoff/rediscover), independent of RTC drift!
# Usage: generate_udhcpd_conf <out_conf> [leases_txt] [base_conf] [max_entries]
generate_udhcpd_conf() {
    gu_out="$1"
    gu_leases="${2:-/var/lib/greenlight/carplay/dhcp-leases.txt}"
    gu_base="${3:-/etc/udhcpd.conf}"
    gu_max="${4:-8}"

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
            # Copy base config excluding stale static_lease/auto_time/pidfile so runtime config is authoritative.
            grep -Ev '^[[:space:]]*(static_lease|auto_time|pidfile)[[:space:]]+' "$gu_base" > "$gu_tmp" 2>/dev/null || true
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
# Primary path: direct hardware VDIC 60p deinterlacer (CSI_DATA_DEST_IC preserved -> zero roll,
#   zero motion combing, zero CPU/GPU cost, 59.94 fps progressive field:none):
#     adv7182/adv7180:0 -> ipu2_csi1_mux -> ipu2_csi1:1 -> ipu2_vdic:0 -> ipu2_vdic:2
#       -> ipu2_ic_prp:0 -> ipu2_ic_prp:2 -> ipu2_ic_prpvf:0 -> ipu2_ic_prpvf:1 -> /dev/video6
# Fail-safe fallback (automatic on MZD_CAM_VDIC=0, absent ipu2_vdic, or ANY link/format/verify error):
#   resets links (`media-ctl -r`) and wires the proven weave 30i pipeline:
#     adv7182/adv7180:0 -> ipu2_csi1_mux -> ipu2_csi1:1 -> ipu2_ic_prp:0 -> ipu2_ic_prpvf:0 -> /dev/video6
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
    elif [ "$cmp_req" = "auto" ] && [ "${MZD_CAM_VDIC:-1}" = "0" ]; then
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
