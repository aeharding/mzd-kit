#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Full Offline Init Runtime Library (Wave 13A lazy-loaded deferred/Step-5 helpers).
#
# Auto-sources `lib-boot-fast.sh` (hot-boot subset) idempotently so every legacy caller
# sourcing `lib-runtime.sh` continues to see the complete single-source helper library.

if [ "${_MZD_LIB_BOOT_FAST_LOADED:-0}" != "1" ]; then
    _mzd_lbf=""
    for _mzd_lbf_cand in \
        "${MZD_INIT_DIR:-}/lib-boot-fast.sh" \
        "${INIT_DIR:-}/lib-boot-fast.sh" \
        "${SCRIPT_DIR:-}/lib-boot-fast.sh" \
        "${0%/*}/lib-boot-fast.sh" \
        "./bsp/mazda-gen1/init/lib-boot-fast.sh" \
        "/etc/mzd/init/lib-boot-fast.sh"; do
        if [ -n "$_mzd_lbf_cand" ] && [ -r "$_mzd_lbf_cand" ] && [ ! -L "$_mzd_lbf_cand" ]; then
            _mzd_lbf="$_mzd_lbf_cand"
            break
        fi
    done
    if [ -n "$_mzd_lbf" ]; then
        # shellcheck source=bsp/mazda-gen1/init/lib-boot-fast.sh
        . "$_mzd_lbf"
    fi
    unset _mzd_lbf _mzd_lbf_cand
fi

if [ "${_MZD_LIB_RUNTIME_LOADED:-0}" = "1" ]; then
    return 0 2>/dev/null || exit 0
fi
_MZD_LIB_RUNTIME_LOADED=1

# Bounded wait for the Two-Stage `/dev/mmcblk0p4` eMMC data partition on Stage 1 (`#38`) cold boots.
# Stage 1 quiesces uSDHC3 (`CMD0 + RSTA`), so Linux 7's `sdhci-esdhc-imx` probes eMMC
# asynchronously while a compact `slot_initramfs` runs `/init` immediately:
# - Strictly 0 ms fast-path when `MZD_P3_DEV` is set or `/dev/mmcblk0p4` is already present.
# - Never falls back to `/dev/mmcblk0p3` (16 MiB kernel-RO Stage 2 partition).
# - Emits an explicit `PATH_A_DISPATCH_FAIL` log and returns 1 on timeout (fail loud!).
# Usage: wait_for_stage1_data_dev [p4_dev] [max_ticks] [tick_us] [test_allow_nonblock]
wait_for_stage1_data_dev() {
    w_p4="${1:-/dev/mmcblk0p4}"
    w_max_ticks="${2:-${MZD_STAGE1_DEV_WAIT_TICKS:-150}}"
    w_tick_us="${3:-${MZD_STAGE1_DEV_WAIT_US:-20000}}"
    w_allow_nb="${4:-0}"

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
    while [ "$w_tick" -lt "$w_max_ticks" ]; do
        if [ -n "$w_p4" ] && [ ! -L "$w_p4" ]; then
            if [ -b "$w_p4" ] || { [ "$w_allow_nb" = "1" ] && [ -e "$w_p4" ]; }; then
                printf '%s\n' "$w_p4"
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
    done

    if [ -n "$w_p4" ] && [ ! -L "$w_p4" ]; then
        if [ -b "$w_p4" ] || { [ "$w_allow_nb" = "1" ] && [ -e "$w_p4" ]; }; then
            printf '%s\n' "$w_p4"
            return 0
        fi
    fi

    echo "PATH_A_DISPATCH_FAIL: stage1 timed out waiting for eMMC data partition (${w_p4})" >&2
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
# (`target`, `OS_ID`, `OS_VERSION`, `ROOTFS_TAR_SHA256`) onto writable `/run` BEFORE
# `exec switch_root` wipes the initramfs (P0-1 / P1-2).
# Usage: prepare_p3_switch_root_handoff <stock_toob> <run_boot_dir> <target_name> [os_id] [os_version] [rootfs_tar_sha256]
prepare_p3_switch_root_handoff() {
    psh_stock="$1"
    psh_dir="$2"
    psh_target="$3"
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
        printf 'target=%s\n' "$psh_target" || return 1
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
        mb_p3_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 2>/dev/null || printf '/dev/mmcblk0p4')
    fi
    mb_p3_mnt_cfg="${6:-/mnt/p3}"
    mb_cmdline="${7:-/proc/cmdline}"
    mb_p3_dir_mode="${MZD_P3_DIR_MODE:-0}"

    if [ "$MZD_SKIP_BOOT_MENU" = "1" ]; then
        return 0
    fi
    # Stage 1 (#38) already handled Back-key & MZB1 next_action before jumping directly into Linux 7.
    if [ -n "${MZD_STAGE1_VER:-}" ] && [ "${MZD_STAGE1_TARGET:-}" = "os" ]; then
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
        if [ -f "${mb_p3_mnt}/mzd-boot/os/meta.toml" ] && [ ! -L "${mb_p3_mnt}/mzd-boot/os/meta.toml" ]; then
            mb_bs_arg="${mb_p3_mnt}/mzd-boot/os/meta.toml"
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
    [ -n "$mb_bs_arg" ] && set -- "$@" --os-meta "$mb_bs_arg"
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

# Two-Stage internal `mmcblk0p4` (`ext4`) single-slot OS boot dispatcher (used when running
# full `/init` rather than the slim `slot-init` fast-path).
#
# Safety & performance invariants:
# - Strictly 0 ms no-op when not booted by Stage 1 (`mzd_boot.stage1_ver=...` +
#   `mzd_boot.target=os`), when `mzd_boot.live_usb=1` / `mzd_boot.skip_p3=1` is set, or when
#   `/run/mzd-boot/p3-booted` is already present.
# - Mounts `mmcblk0p4` strictly READ-ONLY (zero ext4 writes during boot — mutable boot-control
#   state lives exclusively in `MZB1 v2` on `/dev/mmcblk0boot1`).
# - Supports offline host test mode via `MZD_P3_DIR_MODE=1` (skips mount/switch_root and prints
#   exact dispatch decision `PATH_A_DISPATCH: ...` for deterministic unit testing).
# Usage: try_path_a_mmcblk0p3_boot [p3_dev] [p3_mnt] [mzd_boot_bin] [stock_toob] [drm_node] [menu_run_dir] [cmdline_file]
try_path_a_mmcblk0p3_boot() {
    p3_dev="${1:-}"
    if [ -z "$p3_dev" ]; then
        p3_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 2>/dev/null || printf '/dev/mmcblk0p4')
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

    # Stage 1 (#38) single-slot fast-path: Stage 1 ALREADY validated `MZB1 v2` and incremented
    # `boot_attempts` (when `trial_pending=1`) in `/dev/mmcblk0boot1` -> mount `p4` strictly
    # READ-ONLY (zero ext4 writes on boot!), read immutable OS identity from `os/meta.toml`,
    # stamp `p3-booted`, and `exec switch_root` straight into `p4:/mzd-boot/os/rootfs`!
    if [ -n "${MZD_STAGE1_VER:-}" ] && [ "${MZD_STAGE1_TARGET:-}" = "os" ]; then
        s1_mounted=0
        if [ "$p3_dir_mode" != "1" ]; then
            if { [ -z "$p3_dev" ] || [ ! -b "$p3_dev" ] || [ -L "$p3_dev" ]; } \
                && [ "${MZD_STAGE1_DEV_WAITED:-0}" != "1" ] && [ -z "${MZD_P3_DEV:-}" ]; then
                s1_waited=$(wait_for_stage1_data_dev /dev/mmcblk0p4 || true)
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
        s1_rootfs="${p3_mnt}/mzd-boot/os/rootfs"
        if [ -L "$s1_rootfs" ] || [ ! -d "$s1_rootfs" ]; then
            echo "PATH_A_DISPATCH_FAIL: stage1 missing OS rootfs ${s1_rootfs}" >&2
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
        s1_meta_file="${p3_mnt}/mzd-boot/os/meta.toml"
        if [ -f "$s1_meta_file" ] && [ ! -L "$s1_meta_file" ] && [ -r "$s1_meta_file" ]; then
            while IFS= read -r _ml || [ -n "$_ml" ]; do
                _ml="${_ml%%#*}"
                _ml="${_ml#"${_ml%%[! 	]*}"}"
                _ml="${_ml%"${_ml##*[! 	]}"}"
                case "$_ml" in
                    ""|\[*\]) continue ;;
                    *=*)
                        _mk="${_ml%%=*}"
                        _mv="${_ml#*=}"
                        _mk="${_mk%"${_mk##*[! 	]}"}"
                        _mv="${_mv#"${_mv%%[! 	]*}"}"
                        case "$_mv" in
                            \"*\") _mv="${_mv#\"}"; _mv="${_mv%\"}" ;;
                        esac
                        case "$_mk" in
                            id) s1_os_id="$_mv" ;;
                            version) s1_os_version="$_mv" ;;
                            rootfs_tar_sha256) s1_rf_sha="$_mv" ;;
                            name) s1_os_label="$_mv" ;;
                        esac
                        ;;
                esac
            done < "$s1_meta_file"
        fi
        echo "PATH_A_DISPATCH: action=stage1_boot_os target=${MZD_STAGE1_TARGET} stage1_ver=${MZD_STAGE1_VER} mode=switch_root rootfs=${s1_rootfs} init=${s1_init} os=${s1_os_label}"
        if [ "$p3_dir_mode" = "1" ]; then
            prepare_p3_switch_root_handoff \
                "$p3_stock" "$p3_menu_run_dir" "$MZD_STAGE1_TARGET" \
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
                "$p3_stock" "$p3_menu_run_dir" "$MZD_STAGE1_TARGET" \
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

    # Legacy `boot-state.toml` A/B dispatcher is retired (`MZB1 v2` Stage 1 is mandatory).
    return 1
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
                        rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
                        echo "MZD_MESA_CACHE_SYNC_FAIL: malformed stat line in $ms_src" >&2
                        return 1
                        ;;
                esac
                ;;
            *)
                rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
                echo "MZD_MESA_CACHE_SYNC_FAIL: refusing symlink or special entry in source ${_ms_line}" >&2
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

# Atomically settle `#38` Stage 1 `MZB1 v2` boot-control state in `/dev/mmcblk0boot1` (sectors 1/5):
# clears `trial_pending` and resets `boot_attempts = 0` (0 writes when already settled).
# Returns:
#   0 = MZB1 v2 was present and settled cleanly
#   2 = MZB1 v2 not present (e.g. legacy CMUBOOT test; caller falls through cleanly)
#   1 = MZB1 v2 present but settle failed loudly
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

# Return parent disk basename for a removable USB-mass-storage partition path, strictly
# rejecting ALL internal flash / MMC controllers (Zero-Brick defense-in-depth: on Mazda Gen-1,
# internal eMMC usdhc3 IS mmcblk0 while removable SD & USB ports sit behind usbh1 as /dev/sd*).
# Examples: /dev/sda1 -> sda, /dev/sdb12 -> sdb
# Rejects:  mmcblk*, mtd*, ubi*, loop*, ram*, zram*
disk_name_of_part() {
    base="${1##*/}"
    case "$base" in
        mmcblk*|mtd*|ubi*|loop*|ram*|zram*)
            return 1
            ;;
        sd[a-z][0-9]*)
            # Strip trailing digits (sd[a-z] is 3 chars) using pure POSIX parameter expansion
            _dnp_suf="${base#???}"
            printf '%s\n' "${base%"$_dnp_suf"}"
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

# Pure-shell disk-name extraction into _DISK_NAME_OUT (ZERO subshell or external forks).
_sd_disk_name_into() {
    _sdi_base="${1##*/}"
    _DISK_NAME_OUT=""
    case "$_sdi_base" in
        sd[a-z][0-9]*)
            _sdi_suf="${_sdi_base#???}"
            _DISK_NAME_OUT="${_sdi_base%"$_sdi_suf"}"
            return 0
            ;;
        sd[a-z])
            _DISK_NAME_OUT="$_sdi_base"
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

# Pure-shell sysfs sector-count lookup into _DEV_SYSFS_SIZE ("0", "499744768", or "" if absent).
# Only reads default `/sys/block` for real block devices (`-b`) so offline unit tests on Linux CI
# hosts (which have a real `/sys/block/sda`) never mix host sysfs with mock files!
_dev_sysfs_size() {
    _dss_dev="$1"
    _dss_disk="$2"
    _dss_base="$3"
    _dss_sys="${4:-}"
    _DEV_SYSFS_SIZE=""
    if [ -z "$_dss_sys" ]; then
        [ -b "$_dss_dev" ] || return 0
        _dss_sys="/sys/block"
    fi
    if [ "$_dss_base" != "$_dss_disk" ] && [ -r "${_dss_sys}/${_dss_disk}/${_dss_base}/size" ]; then
        read -r _DEV_SYSFS_SIZE < "${_dss_sys}/${_dss_disk}/${_dss_base}/size" 2>/dev/null || _DEV_SYSFS_SIZE=""
    elif [ -r "${_dss_sys}/${_dss_disk}/size" ]; then
        read -r _DEV_SYSFS_SIZE < "${_dss_sys}/${_dss_disk}/size" 2>/dev/null || _DEV_SYSFS_SIZE=""
    fi
    case "$_DEV_SYSFS_SIZE" in
        *[!0-9]*) _DEV_SYSFS_SIZE="" ;;
    esac
    return 0
}

# Pure-shell lookup in a `|`-delimited `(dev, size[, kind])` probe cache file (ZERO forks).
_probe_cache_lookup() {
    _pcl_file="$1"
    _pcl_dev="$2"
    _pcl_sz="$3"
    _SEEN_CACHE_KIND=""
    [ -n "$_pcl_file" ] && [ -f "$_pcl_file" ] && [ ! -L "$_pcl_file" ] || return 1
    while IFS='|' read -r _pcl_d _pcl_s _pcl_k; do
        if [ "$_pcl_d" = "$_pcl_dev" ] && [ "$_pcl_s" = "$_pcl_sz" ]; then
            _SEEN_CACHE_KIND="${_pcl_k:-seen}"
            return 0
        fi
    done < "$_pcl_file"
    return 1
}

# Pure-shell prune of stale entries from a `|`-delimited `(dev, size[, extra])` probe cache.
# Evicts entries whose device disappeared, dropped to `size == 0`, or changed `size` (hot-swap!).
# Preserves surviving lines verbatim; steady-state polls perform ZERO writes and ZERO forks.
_probe_cache_prune() {
    _pcp_file="$1"
    _pcp_sys="${2:-}"
    [ -n "$_pcp_file" ] && [ -f "$_pcp_file" ] && [ ! -L "$_pcp_file" ] || return 0
    _pcp_dirty=0
    while IFS= read -r _pcp_line; do
        case "$_pcp_line" in
            *'|'*) ;;
            *) _pcp_dirty=1; break ;;
        esac
        _pcp_d="${_pcp_line%%|*}"
        _pcp_tail="${_pcp_line#*|}"
        _pcp_s="${_pcp_tail%%|*}"
        if [ -z "$_pcp_d" ] || [ -z "$_pcp_s" ] || [ ! -e "$_pcp_d" ] || [ -L "$_pcp_d" ]; then
            _pcp_dirty=1
            break
        fi
        if ! _sd_disk_name_into "$_pcp_d"; then
            _pcp_dirty=1
            break
        fi
        _dev_sysfs_size "$_pcp_d" "$_DISK_NAME_OUT" "${_pcp_d##*/}" "$_pcp_sys"
        _pcp_cur="${_DEV_SYSFS_SIZE:-unknown}"
        if [ "$_pcp_cur" = "0" ] || [ "$_pcp_cur" != "$_pcp_s" ]; then
            _pcp_dirty=1
            break
        fi
    done < "$_pcp_file"
    [ "$_pcp_dirty" -eq 0 ] && return 0

    _pcp_tmp="${_pcp_file}.tmp.$$"
    : > "$_pcp_tmp" 2>/dev/null || return 0
    while IFS= read -r _pcp_line; do
        case "$_pcp_line" in
            *'|'*) ;;
            *) continue ;;
        esac
        _pcp_d="${_pcp_line%%|*}"
        _pcp_tail="${_pcp_line#*|}"
        _pcp_s="${_pcp_tail%%|*}"
        [ -n "$_pcp_d" ] && [ -n "$_pcp_s" ] && [ -e "$_pcp_d" ] && [ ! -L "$_pcp_d" ] || continue
        _sd_disk_name_into "$_pcp_d" || continue
        _dev_sysfs_size "$_pcp_d" "$_DISK_NAME_OUT" "${_pcp_d##*/}" "$_pcp_sys"
        _pcp_cur="${_DEV_SYSFS_SIZE:-unknown}"
        [ "$_pcp_cur" = "0" ] && continue
        [ "$_pcp_cur" = "$_pcp_s" ] || continue
        printf '%s\n' "$_pcp_line" >> "$_pcp_tmp" 2>/dev/null || true
    done < "$_pcp_file"
    mv -f "$_pcp_tmp" "$_pcp_file" 2>/dev/null || rm -f "$_pcp_tmp" 2>/dev/null || true
    return 0
}

# Fail-closed check whether a disk basename is a removable, writable USB/SD mass-storage disk
# (`sd[a-z]` ONLY — strictly rejects internal `mmcblk*`/`ffx*`/`mtd*`, non-removable disks,
# and read-only Mazda OEM Nav SD cards via `/sys/block/<disk>/{removable,ro}`).
# Pure-shell `read -r` (ZERO external `head`/`tr` forks!).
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
        rw_rem=""
        read -r rw_rem < "${rw_sys}/${rw_disk}/removable" 2>/dev/null || rw_rem=""
        [ "$rw_rem" = "1" ] || return 1
    else
        return 1
    fi
    if [ -r "${rw_sys}/${rw_disk}/ro" ]; then
        rw_ro=""
        read -r rw_ro < "${rw_sys}/${rw_disk}/ro" 2>/dev/null || rw_ro=""
        [ "$rw_ro" = "1" ] && return 1
    fi
    if [ -n "$rw_part" ] && [ -r "${rw_sys}/${rw_disk}/${rw_part}/ro" ]; then
        rw_pro=""
        read -r rw_pro < "${rw_sys}/${rw_disk}/${rw_part}/ro" 2>/dev/null || rw_pro=""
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
# Skips `size == 0` empty readers and caches `(dev, size, kind)` results (including unformatted /
# non-FAT / ext4 / non-boot FAT32 sticks) so repeated polls incur ZERO `dd` or `mount` calls
# until a device is unplugged or its `size` changes!
# Usage: discover_storage_partitions [/dev] [probe_seen_file] [sys_block_dir]
discover_storage_partitions() {
    dev_dir="${1:-/dev}"
    probe_seen="${2:-}"
    dsp_sys="${3:-${MZD_SYS_BLOCK_DIR:-}}"
    MZD_BOOT_DEV=""
    MZD_BOOT_DISK=""
    MZD_USB_MEDIA_DEV=""
    MZD_USB_MEDIA_FSTYPE=""

    _probe_cache_prune "$probe_seen" "$dsp_sys"

    # Per-call in-memory sets avoid re-running `dd` across Pass 1a -> 1b -> 2 even when
    # `probe_seen` is omitted.
    _dsp_fat_parts="|"
    _dsp_ext4_parts="|"
    _dsp_nonfs_parts="|"

    # Pass 1a: Lock onto a labeled FAT32 CMUBOOT Live USB partition first.
    for dev in "$dev_dir"/sd[a-z][0-9]*; do
        [ -e "$dev" ] && [ ! -L "$dev" ] || continue
        _sd_disk_name_into "$dev" || continue
        disk="$_DISK_NAME_OUT"
        base="${dev##*/}"
        _dev_sysfs_size "$dev" "$disk" "$base" "$dsp_sys"
        [ "$_DEV_SYSFS_SIZE" = "0" ] && continue
        d_sz="${_DEV_SYSFS_SIZE:-unknown}"
        if _probe_cache_lookup "$probe_seen" "$dev" "$d_sz"; then
            continue
        fi
        if lbl=$(read_fat_label "$dev"); then
            if [ "$lbl" = "CMUBOOT" ]; then
                MZD_BOOT_DEV="$dev"
                MZD_BOOT_DISK="$disk"
                break
            fi
            _dsp_fat_parts="${_dsp_fat_parts}${dev}|"
        else
            if read_ext4_label "$dev" >/dev/null 2>&1; then
                _dsp_ext4_parts="${_dsp_ext4_parts}${dev}|"
                [ -n "$probe_seen" ] && printf '%s|%s|ext4\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
            else
                _dsp_nonfs_parts="${_dsp_nonfs_parts}${dev}|"
                [ -n "$probe_seen" ] && printf '%s|%s|non_fs\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
            fi
        fi
    done

    # Pass 1b (unlabeled Live-USB stick, e.g. "NO NAME"): probe removable /dev/sd* FAT partitions
    # strictly RO once (with `(dev, size)` negative cache so music sticks & unformatted SD cards
    # are never re-read or re-mounted) looking for regular non-symlink cmu-boot.toml + mzd-carrier.
    if [ -z "$MZD_BOOT_DEV" ]; then
        for dev in "$dev_dir"/sd[a-z][0-9]* "$dev_dir"/sd[a-z]; do
            [ -e "$dev" ] && [ ! -L "$dev" ] || continue
            base="${dev##*/}"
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
            _sd_disk_name_into "$dev" || continue
            disk="$_DISK_NAME_OUT"
            _dev_sysfs_size "$dev" "$disk" "$base" "$dsp_sys"
            [ "$_DEV_SYSFS_SIZE" = "0" ] && continue
            d_sz="${_DEV_SYSFS_SIZE:-unknown}"
            if _probe_cache_lookup "$probe_seen" "$dev" "$d_sz"; then
                continue
            fi
            case "$_dsp_nonfs_parts" in *"|${dev}|"*) continue ;; esac
            case "$_dsp_ext4_parts" in *"|${dev}|"*) continue ;; esac
            p1b_lbl=""
            case "$_dsp_fat_parts" in
                *"|${dev}|"*) ;;
                *)
                    if p1b_lbl=$(read_fat_label "$dev"); then
                        if [ "$p1b_lbl" != "CMUBOOT" ]; then
                            _dsp_fat_parts="${_dsp_fat_parts}${dev}|"
                        fi
                    else
                        if read_ext4_label "$dev" >/dev/null 2>&1; then
                            _dsp_ext4_parts="${_dsp_ext4_parts}${dev}|"
                            [ -n "$probe_seen" ] && printf '%s|%s|ext4\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
                        else
                            _dsp_nonfs_parts="${_dsp_nonfs_parts}${dev}|"
                            [ -n "$probe_seen" ] && printf '%s|%s|non_fs\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
                        fi
                        continue
                    fi
                    ;;
            esac
            if probe_fat_has_cmuboot "$dev" "${MZD_CMUBOOT_PROBE_MNT:-/tmp/cmuboot-probe}"; then
                MZD_BOOT_DEV="$dev"
                MZD_BOOT_DISK="$disk"
                break
            elif [ -n "$probe_seen" ]; then
                if [ "$p1b_lbl" = "CMUBOOT" ]; then
                    printf '%s|%s|cmuboot_nonboot\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
                else
                    printf '%s|%s|vfat_nonboot\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
                fi
            fi
        done
    fi

    # Pass 2: Pick first non-boot removable USB media partition (NEVER on MZD_BOOT_DISK!).
    for dev in "$dev_dir"/sd[a-z][0-9]* "$dev_dir"/sd[a-z]; do
        [ -e "$dev" ] && [ ! -L "$dev" ] || continue
        _sd_disk_name_into "$dev" || continue
        disk="$_DISK_NAME_OUT"

        # Skip the entire Live USB disk
        if [ -n "$MZD_BOOT_DISK" ] && [ "$disk" = "$MZD_BOOT_DISK" ]; then
            continue
        fi

        # If scanning a whole disk (/dev/sdb), skip it if partitioned (/dev/sdb1 exists)
        base="${dev##*/}"
        case "$base" in
            sd[a-z])
                [ -e "${dev}1" ] && continue
                ;;
        esac
        _dev_sysfs_size "$dev" "$disk" "$base" "$dsp_sys"
        [ "$_DEV_SYSFS_SIZE" = "0" ] && continue
        d_sz="${_DEV_SYSFS_SIZE:-unknown}"

        if _probe_cache_lookup "$probe_seen" "$dev" "$d_sz"; then
            case "$_SEEN_CACHE_KIND" in
                non_fs|cmuboot_nonboot) continue ;;
                vfat_nonboot)
                    MZD_USB_MEDIA_DEV="$dev"
                    MZD_USB_MEDIA_FSTYPE="vfat"
                    break
                    ;;
                ext4)
                    MZD_USB_MEDIA_DEV="$dev"
                    MZD_USB_MEDIA_FSTYPE="ext4"
                    break
                    ;;
            esac
        fi
        case "$_dsp_nonfs_parts" in *"|${dev}|"*) continue ;; esac
        case "$_dsp_fat_parts" in
            *"|${dev}|"*)
                MZD_USB_MEDIA_DEV="$dev"
                MZD_USB_MEDIA_FSTYPE="vfat"
                break
                ;;
        esac
        case "$_dsp_ext4_parts" in
            *"|${dev}|"*)
                MZD_USB_MEDIA_DEV="$dev"
                MZD_USB_MEDIA_FSTYPE="ext4"
                break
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
            [ -n "$probe_seen" ] && printf '%s|%s|ext4\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
            MZD_USB_MEDIA_DEV="$dev"
            MZD_USB_MEDIA_FSTYPE="ext4"
            break
        fi
        [ -n "$probe_seen" ] && printf '%s|%s|non_fs\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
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
# Uses a dedicated mountpoint (default /tmp/usb-escape, never colliding with /mnt/usb), skips
# `size == 0` empty readers, and caches `(dev, size)` on first probe (including non-FAT /
# unformatted SD cards and mount failures) so repeated polls incur ZERO `dd` or `mount` calls
# until unplugged or `size` changes!
# Usage: scan_usb_boot_stock_escape [dev_dir] [mount_dir] [stock_img] [boot_bin] [seen_file] [sys_block_dir]
scan_usb_boot_stock_escape() {
    e_dev_dir="${1:-/dev}"
    e_mnt="${2:-/tmp/usb-escape}"
    e_stock="${3:-/lib/stock/ffx00-stock.bin}"
    e_boot="${4:-${MZD_BOOT_BIN:-/bin/mzd-carrier}}"
    e_seen="${5:-}"
    e_sys="${6:-${MZD_SYS_BLOCK_DIR:-}}"

    [ -f "$e_stock" ] && [ ! -L "$e_stock" ] || return 1
    [ -x "$e_boot" ] || return 1
    mkdir -p "$e_mnt" 2>/dev/null || return 1

    _probe_cache_prune "$e_seen" "$e_sys"

    for e_dev in "$e_dev_dir"/sd[a-z][0-9]* "$e_dev_dir"/sd[a-z]; do
        if [ "${MZD_USB_ESCAPE_ALLOW_REGULAR:-0}" = "1" ]; then
            { [ -b "$e_dev" ] || [ -f "$e_dev" ]; } && [ ! -L "$e_dev" ] || continue
        else
            [ -b "$e_dev" ] && [ ! -L "$e_dev" ] || continue
        fi
        _sd_disk_name_into "$e_dev" || continue
        e_disk="$_DISK_NAME_OUT"
        e_base="${e_dev##*/}"
        case "$e_base" in
            sd[a-z]) [ -e "${e_dev}1" ] && continue ;;
        esac
        _dev_sysfs_size "$e_dev" "$e_disk" "$e_base" "$e_sys"
        [ "$_DEV_SYSFS_SIZE" = "0" ] && continue
        e_sz="${_DEV_SYSFS_SIZE:-unknown}"
        if _probe_cache_lookup "$e_seen" "$e_dev" "$e_sz"; then
            continue
        fi
        if ! read_fat_label "$e_dev" >/dev/null 2>&1; then
            [ -n "$e_seen" ] && printf '%s|%s\n' "$e_dev" "$e_sz" >> "$e_seen" 2>/dev/null || true
            continue
        fi
        if mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$e_dev" "$e_mnt" 2>/dev/null; then
            if [ -n "$e_seen" ]; then
                printf '%s|%s\n' "$e_dev" "$e_sz" >> "$e_seen" 2>/dev/null || true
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
        else
            [ -n "$e_seen" ] && printf '%s|%s\n' "$e_dev" "$e_sz" >> "$e_seen" 2>/dev/null || true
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
