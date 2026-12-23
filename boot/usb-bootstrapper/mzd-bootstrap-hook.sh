#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot — Standalone OS-Agnostic Reversible Bootstrap Hook
#
# Runs on stock Mazda Connect Gen-1 Linux 3.0.35 (e.g. from /jci/scripts/stage_1.sh) and
# hands off cleanly to `<CMUBOOT>/mzd-carrier boot --boot-dir <CMUBOOT>` (or legacy
# `<CMUBOOT>/greenlight-boot` on pre-migration media). Zero dependency on mzdd or libmzd.
#
# Mandatory safety & co-residency guarantees:
# - ZERO writes to internal CMU flash (NOR, NAND, eMMC /dev/mmcblk*, /dev/mtd*, OCOTP).
# - Shared single-invocation state file (`/tmp/.mzd-boot-state`) so neither early-boot
#   hooks nor Open Connect can ever double-invoke the carrier in one boot.
# - Probes already-mounted removable SD paths + removable USB-hub `/dev/sd[a-d]1` ONLY.
# - Handles read-only (`remount,rw` -> restore `ro` on fall-through) and `noexec`/non-`+x`
#   FAT32 mounts (validates regular non-symlink <= 8 MiB binary, stages to `0700` `/tmp`).
# - Clean Fall-Through Invariant: if SD/USB is absent or carrier exits non-zero
#   (10..15: missing manifest, SHA-256 mismatch, exhausted attempts, FMVSS 111 Reverse 13,
#   hold-back / skip-once 14, or error 15), cleans up temp files, unmounts any hook mount,
#   restores RO on pre-mounted CMUBOOT, AND ensures `/tmp/mnt/data_persist` is left RW so
#   Open Connect and Stock Mazda Connect boot normally with zero interference.
# - Self-Updating Hook (Mode A Upgrade): before launching the carrier, if
#   `$BOOT_DIR/mzd-bootstrap/mzd-bootstrap-hook.sh` + `SHA256SUMS` exist and differ from
#   the installed hook (`! cmp -s`), stages to `0700` RAM `/tmp`, verifies exact SHA-256
#   + `sh -n` syntax + hook identity, atomically replaces the installed hook (remounting
#   `/` RW->RO only when live `/jci/scripts/` is RO), and re-execs once with
#   `MZD_HOOK_SELF_UPDATED=1` loop guard. Identical hooks incur 0 ms & zero flash writes.
# - Post-Reverse Deferred Boot Auto-Retry: when the carrier exits strictly `13`
#   (`defer_on_reverse`), immediately cleans up & returns `0` to Stock Mazda while spawning
#   a single detached RAM-only watcher (`/tmp/mzd-boot-defer.lock`, bounded 90 s max wait,
#   500 ms poll, 2 consecutive non-Reverse reads) that re-invokes the carrier automatically
#   once Reverse clears (if USB/SD is still present).

SELF_DIR=$(cd "$(dirname "$0")" 2>/dev/null && pwd)
SELF_SCRIPT="${SELF_DIR}/$(basename "$0")"

DEFER_WATCH_MODE=0
WATCH_BOOT_DIR=""
WATCH_BOOT_DEV=""
if [ "${1:-}" = "--defer-reverse-watch" ]; then
    DEFER_WATCH_MODE=1
    WATCH_BOOT_DIR="${2:-}"
    WATCH_BOOT_DEV="${3:-}"
fi

MOUNT_DIR="${MZD_HOOK_MOUNT_DIR:-/tmp/mnt/cmuboot}"
MOUNT_CANDIDATES="${MZD_HOOK_MOUNT_CANDIDATES:-/tmp/mnt/sd_nav /tmp/mnt/cmuboot /tmp/mnt/sda1 /tmp/mnt/sda}"
TMP_EXEC_DIR="${MZD_HOOK_TMP_DIR:-/tmp}"
STATE_FILE="${MZD_BOOT_STATE_FILE:-/tmp/.mzd-boot-state}"
LOCK_DIR="${MZD_HOOK_LOCK_DIR:-/tmp/.mzd-boot-hook.lock}"
DEFER_LOCK_DIR="${MZD_HOOK_DEFER_LOCK_DIR:-/tmp/mzd-boot-defer.lock}"
DEFER_LOG_FILE="${MZD_HOOK_DEFER_LOG:-/tmp/mzd-boot-defer.log}"
BOOT_LOG_FILE="${MZD_HOOK_BOOT_LOG:-/tmp/mzd-boot.log}"
SELF_UPDATE_LOG_FILE="${MZD_HOOK_SELF_UPDATE_LOG:-/tmp/mzd-boot-selfupdate.log}"
SELF_UPDATE_NO_REMOUNT="${MZD_HOOK_SELF_UPDATE_NO_REMOUNT:-0}"
DISABLE_SELF_UPDATE="${MZD_HOOK_DISABLE_SELF_UPDATE:-0}"
MAX_HOOK_BYTES=65536
PROC_MOUNTS="${MZD_HOOK_PROC_MOUNTS:-/proc/mounts}"
DATA_PERSIST_MP="${MZD_HOOK_DATA_PERSIST:-/tmp/mnt/data_persist}"
REVERSE_GPIO_OVERRIDE="${MZD_HOOK_REVERSE_GPIO:-}"
ESCAPE_FLAG_PATHS="${MZD_HOOK_ESCAPE_FLAGS:-/tmp/mzd-escape-hatch /run/mzd-escape-hatch /tmp/greenlight-escape-hatch /run/greenlight-escape-hatch}"
# Stock Mazda 74.00.324A stage_1.sh runs ~10s before the 0424:4040 USB SD reader enumerates
# (`/dev/sda1` appears at T=17.9-23.4s in dmesg); launched detached via `setsid` so stock boot
# incurs 0 ms delay while this wait loop catches `/dev/sda1` immediately on enumeration.
WAIT_S="${MZD_HOOK_WAIT_S:-25}"
case "$WAIT_S" in
    ""|*[!0-9]*) WAIT_S=25 ;;
esac
if [ "$WAIT_S" -gt 60 ]; then
    WAIT_S=60
fi
DEFER_MAX_S="${MZD_HOOK_DEFER_MAX_S:-90}"
case "$DEFER_MAX_S" in
    ""|*[!0-9]*) DEFER_MAX_S=90 ;;
esac
if [ "$DEFER_MAX_S" -gt 300 ]; then
    DEFER_MAX_S=300
fi
DEFER_POLL_US="${MZD_HOOK_DEFER_POLL_US:-500000}"
case "$DEFER_POLL_US" in
    ""|*[!0-9]*) DEFER_POLL_US=500000 ;;
esac
if [ "$DEFER_POLL_US" -lt 10000 ]; then
    DEFER_POLL_US=10000
elif [ "$DEFER_POLL_US" -gt 5000000 ]; then
    DEFER_POLL_US=5000000
fi
DEFER_CLEAR_READS=2
DEFER_MAX_RETRIES=3
SKIP_DEV_SCAN="${MZD_HOOK_SKIP_DEV_SCAN:-0}"
MAX_BOOT_BIN_BYTES=8388608

LOCK_ACQUIRED=0
DEFER_LOCK_OWNED=0
MOUNTED_BY_HOOK=0
REMOUNTED_RO_RESTORE=0
ROOT_REMOUNTED=0
UPD_TMP=""
UPD_DST_TMP=""
BOOT_DIR=""
BOOT_DEV=""
TMP_EXEC=""
EXEC_BIN=""
CARRIER_RC=0

mount_has_opt() {
    target="$1"
    opt="$2"
    [ -r "$PROC_MOUNTS" ] || return 1
    awk -v m="$target" -v o="$opt" '
        $2 == m {
            n = split($4, a, ",")
            for (i = 1; i <= n; i++) if (a[i] == o) { found = 1; exit }
        }
        END { exit(found ? 0 : 1) }
    ' "$PROC_MOUNTS" 2>/dev/null
}

ensure_data_persist_rw() {
    # Clean fall-through invariant: if carrier aborted after remounting stock
    # `/tmp/mnt/data_persist` read-only, restore RW so Open Connect / Stock Mazda boot cleanly.
    if [ -n "$DATA_PERSIST_MP" ] && mount_has_opt "$DATA_PERSIST_MP" "ro"; then
        mount -o remount,rw "$DATA_PERSIST_MP" 2>/dev/null || true
    fi
}

cleanup() {
    if [ -n "$UPD_DST_TMP" ]; then
        rm -f "$UPD_DST_TMP" 2>/dev/null || true
        UPD_DST_TMP=""
    fi
    if [ "$ROOT_REMOUNTED" -eq 1 ]; then
        sync
        mount -o remount,ro / 2>/dev/null || true
        ROOT_REMOUNTED=0
    fi
    if [ -n "$UPD_TMP" ]; then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
    fi
    if [ -n "$TMP_EXEC" ]; then
        rm -f "$TMP_EXEC" 2>/dev/null || true
        TMP_EXEC=""
    fi
    if [ "$REMOUNTED_RO_RESTORE" -eq 1 ] && [ -n "$BOOT_DIR" ]; then
        sync
        mount -o remount,ro "$BOOT_DIR" 2>/dev/null || true
        REMOUNTED_RO_RESTORE=0
    fi
    if [ "$MOUNTED_BY_HOOK" -eq 1 ]; then
        sync
        umount "$MOUNT_DIR" 2>/dev/null || true
        MOUNTED_BY_HOOK=0
    fi
    ensure_data_persist_rw
    if [ "$LOCK_ACQUIRED" -eq 1 ]; then
        rmdir "$LOCK_DIR" 2>/dev/null || true
        LOCK_ACQUIRED=0
    fi
}
# Ignore SIGHUP so detached async execution from `stage_1.sh` or defer watcher survives parent exit.
trap '' HUP

defer_log() {
    if [ -n "$DEFER_LOG_FILE" ] && [ ! -L "$DEFER_LOG_FILE" ] && [ ! -d "$DEFER_LOG_FILE" ]; then
        ( umask 077 && printf '%s\n' "$1" >> "$DEFER_LOG_FILE" ) 2>/dev/null || true
    fi
}

self_update_log() {
    if [ -n "$SELF_UPDATE_LOG_FILE" ] && [ ! -L "$SELF_UPDATE_LOG_FILE" ] && [ ! -d "$SELF_UPDATE_LOG_FILE" ]; then
        ( umask 077 && printf '%s\n' "$1" >> "$SELF_UPDATE_LOG_FILE" ) 2>/dev/null || true
    fi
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

# Mode A Bootstrap Upgrade:
# Returns 0 ONLY when `$SELF_SCRIPT` was atomically updated from a SHA-256 & syntax-verified
# copy on `$BOOT_DIR/mzd-bootstrap/` (caller must then `cleanup` and re-exec once with
# `MZD_HOOK_SELF_UPDATED=1`). Returns 1 on up-to-date no-op or any validation failure (leaving
# the existing installed hook 100% untouched).
maybe_self_update_hook() {
    [ "${MZD_HOOK_SELF_UPDATED:-0}" != "1" ] || return 1
    [ "$DISABLE_SELF_UPDATE" != "1" ] || return 1
    [ -n "$SELF_DIR" ] && [ -d "$SELF_DIR" ] && [ ! -L "$SELF_DIR" ] || return 1
    [ -n "$SELF_SCRIPT" ] && [ -f "$SELF_SCRIPT" ] && [ ! -L "$SELF_SCRIPT" ] || return 1
    [ -n "$BOOT_DIR" ] && [ -d "$BOOT_DIR" ] && [ ! -L "$BOOT_DIR" ] || return 1

    # Respect uninstall and escape-hatch markers (never mutate rootfs when escaping/uninstalling).
    if [ -e "$BOOT_DIR/UNINSTALL_MZD_BOOTSTRAP" ] || [ -L "$BOOT_DIR/UNINSTALL_MZD_BOOTSTRAP" ] \
        || [ -e "$BOOT_DIR/UNINSTALL_GREENLIGHT_BOOTSTRAP" ] || [ -L "$BOOT_DIR/UNINSTALL_GREENLIGHT_BOOTSTRAP" ]; then
        return 1
    fi
    if has_escape_hatch_flag; then
        return 1
    fi

    upd_dir="$BOOT_DIR/mzd-bootstrap"
    upd_hook="$upd_dir/mzd-bootstrap-hook.sh"
    upd_sums="$upd_dir/SHA256SUMS"
    [ -d "$upd_dir" ] && [ ! -L "$upd_dir" ] || return 1
    [ -f "$upd_hook" ] && [ ! -L "$upd_hook" ] || return 1
    [ -f "$upd_sums" ] && [ ! -L "$upd_sums" ] || return 1

    # Fast 0 ms identical check: already up to date -> zero flash writes.
    if cmp -s "$upd_hook" "$SELF_SCRIPT" 2>/dev/null; then
        return 1
    fi

    hook_sz=$(wc -c < "$upd_hook" 2>/dev/null | tr -d ' \t\r\n')
    sums_sz=$(wc -c < "$upd_sums" 2>/dev/null | tr -d ' \t\r\n')
    case "$hook_sz" in
        ""|*[!0-9]*) self_update_log "SELF_UPDATE_REJECT: bad_hook_size"; return 1 ;;
    esac
    case "$sums_sz" in
        ""|*[!0-9]*) self_update_log "SELF_UPDATE_REJECT: bad_sums_size"; return 1 ;;
    esac
    if [ "$hook_sz" -le 0 ] || [ "$hook_sz" -gt "$MAX_HOOK_BYTES" ] \
        || [ "$sums_sz" -le 0 ] || [ "$sums_sz" -gt "$MAX_HOOK_BYTES" ]; then
        self_update_log "SELF_UPDATE_REJECT: size_out_of_bounds hook=$hook_sz sums=$sums_sz"
        return 1
    fi

    # Stage BOTH files into private 0700 RAM temp dir FIRST (closes TOCTOU!).
    UPD_TMP="${TMP_EXEC_DIR}/mzd-hook-upd.$$"
    rm -rf "$UPD_TMP" 2>/dev/null || true
    if ! ( umask 077 && mkdir -p "$UPD_TMP" && chmod 700 "$UPD_TMP" \
        && cp -f "$upd_sums" "$UPD_TMP/SHA256SUMS" \
        && cp -f "$upd_hook" "$UPD_TMP/mzd-bootstrap-hook.sh" ); then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
        self_update_log "SELF_UPDATE_REJECT: stage_failed"
        return 1
    fi

    # Parse SHA256SUMS fail-closed for exact single `mzd-bootstrap-hook.sh` digest.
    exp_hash=""
    seen_hook=0
    bad_sums=0
    while IFS= read -r line || [ -n "$line" ]; do
        [ -n "$line" ] || continue
        h=$(printf '%s\n' "$line" | awk '{print $1}')
        f=$(printf '%s\n' "$line" | awk '{print $2}')
        extra=$(printf '%s\n' "$line" | awk '{print $3}')
        if [ -n "$extra" ] || [ "${#h}" -ne 64 ]; then
            bad_sums=1
            break
        fi
        case "$h" in
            *[!0-9a-f]*) bad_sums=1; break ;;
        esac
        if [ "$f" = "mzd-bootstrap-hook.sh" ]; then
            exp_hash="$h"
            seen_hook=$((seen_hook + 1))
        fi
    done < "$UPD_TMP/SHA256SUMS"

    if [ "$bad_sums" -ne 0 ] || [ "$seen_hook" -ne 1 ] || [ -z "$exp_hash" ]; then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
        self_update_log "SELF_UPDATE_REJECT: invalid_sha256sums seen=$seen_hook"
        return 1
    fi

    if ! got_hash=$(compute_sha256 "$UPD_TMP/mzd-bootstrap-hook.sh"); then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
        self_update_log "SELF_UPDATE_REJECT: no_sha256_tool"
        return 1
    fi
    if [ "$got_hash" != "$exp_hash" ]; then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
        self_update_log "SELF_UPDATE_REJECT: sha256_mismatch exp=$exp_hash got=$got_hash"
        return 1
    fi

    # Validate POSIX syntax and hook identity sentinel before touching installed hook.
    if ! sh -n "$UPD_TMP/mzd-bootstrap-hook.sh" >/dev/null 2>&1; then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
        self_update_log "SELF_UPDATE_REJECT: syntax_check_failed"
        return 1
    fi
    first_line=$(head -n 1 "$UPD_TMP/mzd-bootstrap-hook.sh" 2>/dev/null || true)
    if [ "$first_line" != "#!/bin/sh" ] \
        || ! awk 'index($0, "has_valid_cmuboot") > 0 { ok = 1; exit } END { exit(ok ? 0 : 1) }' "$UPD_TMP/mzd-bootstrap-hook.sh" 2>/dev/null; then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
        self_update_log "SELF_UPDATE_REJECT: sentinel_check_failed"
        return 1
    fi

    # Remount `/` RW ONLY on live CMU `/jci/scripts/` when `/` is RO and remount is enabled.
    ROOT_REMOUNTED=0
    if [ "$SELF_UPDATE_NO_REMOUNT" != "1" ]; then
        case "$SELF_SCRIPT" in
            /jci/scripts/*)
                if mount_has_opt "/" "ro"; then
                    if mount -o remount,rw / 2>/dev/null; then
                        ROOT_REMOUNTED=1
                    else
                        rm -rf "$UPD_TMP" 2>/dev/null || true
                        UPD_TMP=""
                        self_update_log "SELF_UPDATE_REJECT: root_remount_rw_failed"
                        return 1
                    fi
                fi
                ;;
        esac
    fi

    UPD_DST_TMP="${SELF_SCRIPT}.upd.$$"
    upd_ok=0
    if [ ! -L "$UPD_DST_TMP" ] && [ ! -L "$SELF_SCRIPT" ]; then
        if cp -f "$UPD_TMP/mzd-bootstrap-hook.sh" "$UPD_DST_TMP" 2>/dev/null \
            && chmod 755 "$UPD_DST_TMP" 2>/dev/null \
            && sync \
            && mv -f "$UPD_DST_TMP" "$SELF_SCRIPT" 2>/dev/null \
            && sync \
            && cmp -s "$UPD_TMP/mzd-bootstrap-hook.sh" "$SELF_SCRIPT" 2>/dev/null; then
            upd_ok=1
            UPD_DST_TMP=""
        else
            rm -f "$UPD_DST_TMP" 2>/dev/null || true
            UPD_DST_TMP=""
        fi
    else
        UPD_DST_TMP=""
    fi

    if [ "$ROOT_REMOUNTED" -eq 1 ]; then
        sync
        mount -o remount,ro / 2>/dev/null || true
        ROOT_REMOUNTED=0
    fi
    rm -rf "$UPD_TMP" 2>/dev/null || true
    UPD_TMP=""

    if [ "$upd_ok" -eq 1 ]; then
        self_update_log "SELF_UPDATE_OK: sha256=$exp_hash"
        return 0
    fi
    self_update_log "SELF_UPDATE_REJECT: atomic_replace_failed"
    return 1
}

release_defer_lock() {
    if [ "$DEFER_LOCK_OWNED" -eq 1 ]; then
        rm -f "$DEFER_LOCK_DIR/pid" 2>/dev/null || true
        rmdir "$DEFER_LOCK_DIR" 2>/dev/null || true
        DEFER_LOCK_OWNED=0
    fi
}

cleanup_defer() {
    cleanup
    release_defer_lock
}

# Atomic single-watcher lock guard (`/tmp/mzd-boot-defer.lock`) with single bounded
# dead-PID stale reclaim (zero infinite loop; never disturbs a live watcher).
acquire_defer_lock() {
    [ ! -L "$DEFER_LOCK_DIR" ] || return 1
    if mkdir "$DEFER_LOCK_DIR" 2>/dev/null; then
        return 0
    fi
    if [ -d "$DEFER_LOCK_DIR" ] && [ -f "$DEFER_LOCK_DIR/pid" ] && [ ! -L "$DEFER_LOCK_DIR/pid" ]; then
        old_pid=$(head -n 1 "$DEFER_LOCK_DIR/pid" 2>/dev/null | tr -d ' \t\r\n')
        case "$old_pid" in
            ""|*[!0-9]*) ;;
            *)
                if ! kill -0 "$old_pid" 2>/dev/null; then
                    rm -f "$DEFER_LOCK_DIR/pid" 2>/dev/null || true
                    rmdir "$DEFER_LOCK_DIR" 2>/dev/null || true
                    if mkdir "$DEFER_LOCK_DIR" 2>/dev/null; then
                        return 0
                    fi
                fi
                ;;
        esac
    fi
    return 1
}

resolve_usb_carrier_bin() {
    d="$1"
    if [ -f "$d/mzd-carrier" ] && [ ! -L "$d/mzd-carrier" ]; then
        printf '%s\n' "$d/mzd-carrier" || true
        return 0
    fi
    if [ -f "$d/greenlight-boot" ] && [ ! -L "$d/greenlight-boot" ]; then
        printf '%s\n' "$d/greenlight-boot" || true
        return 0
    fi
    return 1
}

has_valid_cmuboot() {
    d="$1"
    # Regular non-symlink files only (-f, not -x: stock FAT32 mounts may use fmask/noexec)
    [ -d "$d" ] && [ ! -L "$d" ] \
        && [ -f "$d/cmu-boot.toml" ] && [ ! -L "$d/cmu-boot.toml" ] \
        && resolve_usb_carrier_bin "$d" >/dev/null 2>&1
}

has_escape_hatch_flag() {
    for ef in $ESCAPE_FLAG_PATHS; do
        [ -n "$ef" ] || continue
        if [ -e "$ef" ] || [ -L "$ef" ]; then
            return 0
        fi
    done
    return 1
}

# Returns 0 ONLY when Reverse GPIO is demonstrably CLEAR (Park/Drive).
# Returns 1 (fail-closed) when Reverse is engaged, unreadable, missing, or corrupt.
# Exact polarity parity with boot/crates/mzd-carrier/src/platform.rs::resolve_gpio_active_low:
#   - Stock 3.0.35 `/sys/class/gpio/Reverse` & `/sys/devices/virtual/gpio/Reverse`: active_low=1 (1=Clear, 0=Reverse)
#   - Raw hardware `/sys/class/gpio/gpio43`: active_low=0 (0=Clear, 1=Reverse)
is_reverse_clear() {
    if [ -n "$REVERSE_GPIO_OVERRIDE" ]; then
        gpio_cands="$REVERSE_GPIO_OVERRIDE"
    else
        gpio_cands="/sys/class/gpio/Reverse/value /sys/devices/virtual/gpio/Reverse/value /sys/class/gpio/gpio43/value"
    fi
    for gval in $gpio_cands; do
        [ -r "$gval" ] || continue
        raw_val=$(head -n 1 "$gval" 2>/dev/null | tr -d ' \t\r\n')
        case "$raw_val" in
            0|1) ;;
            *) return 1 ;;
        esac
        gdir=$(dirname "$gval")
        al_file="${gdir}/active_low"
        active_low=""
        if [ -r "$al_file" ]; then
            al_raw=$(head -n 1 "$al_file" 2>/dev/null | tr -d ' \t\r\n')
            case "$al_raw" in
                0|1) active_low="$al_raw" ;;
                *) return 1 ;;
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
            [ "$raw_val" = "1" ] && return 0
            return 1
        else
            [ "$raw_val" = "0" ] && return 0
            return 1
        fi
    done
    return 1
}

prepare_carrier_exec() {
    # If stock mounted CMUBOOT read-only (e.g. /tmp/mnt/sd_nav), briefly remount RW for state updates
    if [ "$MOUNTED_BY_HOOK" -eq 0 ] && mount_has_opt "$BOOT_DIR" "ro"; then
        if mount -o remount,rw "$BOOT_DIR" 2>/dev/null; then
            REMOUNTED_RO_RESTORE=1
        else
            return 1
        fi
    fi

    # Validate carrier binary (regular non-symlink <= 8 MiB) & stage into 0700 /tmp if noexec/non-+x
    boot_src=$(resolve_usb_carrier_bin "$BOOT_DIR") || return 1
    bin_sz=$(wc -c < "$boot_src" 2>/dev/null | tr -d ' \t\r\n')
    case "$bin_sz" in
        ""|*[!0-9]*) return 1 ;;
    esac
    if [ "$bin_sz" -le 0 ] || [ "$bin_sz" -gt "$MAX_BOOT_BIN_BYTES" ]; then
        return 1
    fi

    EXEC_BIN="$boot_src"
    if [ ! -x "$boot_src" ] || mount_has_opt "$BOOT_DIR" "noexec"; then
        TMP_EXEC="${TMP_EXEC_DIR}/mzd-carrier.run.$$"
        rm -f "$TMP_EXEC" 2>/dev/null || true
        if ( umask 077 && cp -f "$boot_src" "$TMP_EXEC" && chmod 700 "$TMP_EXEC" ) \
            && [ -f "$TMP_EXEC" ] && [ ! -L "$TMP_EXEC" ]; then
            EXEC_BIN="$TMP_EXEC"
        else
            return 1
        fi
    fi
    return 0
}

run_carrier_bin() {
    append_mode="${1:-0}"
    CARRIER_RC=0
    if [ -n "$BOOT_LOG_FILE" ] && [ ! -L "$BOOT_LOG_FILE" ] && [ ! -d "$BOOT_LOG_FILE" ]; then
        if [ "$append_mode" -eq 1 ]; then
            "$EXEC_BIN" boot --boot-dir "$BOOT_DIR" --quiesce-mount "$BOOT_DIR" >>"$BOOT_LOG_FILE" 2>&1 || CARRIER_RC=$?
        else
            "$EXEC_BIN" boot --boot-dir "$BOOT_DIR" --quiesce-mount "$BOOT_DIR" >"$BOOT_LOG_FILE" 2>&1 || CARRIER_RC=$?
        fi
    else
        echo "MZD_HOOK_WARN: unsafe BOOT_LOG_FILE='${BOOT_LOG_FILE}'; carrier output redirected to stderr" >&2
        "$EXEC_BIN" boot --boot-dir "$BOOT_DIR" --quiesce-mount "$BOOT_DIR" >&2 || CARRIER_RC=$?
    fi
}

watch_usb_present() {
    if [ -n "$WATCH_BOOT_DIR" ]; then
        has_valid_cmuboot "$WATCH_BOOT_DIR"
        return $?
    fi
    for cand in $MOUNT_CANDIDATES; do
        if has_valid_cmuboot "$cand"; then
            return 0
        fi
    done
    if [ -n "$WATCH_BOOT_DEV" ] && [ -b "$WATCH_BOOT_DEV" ]; then
        return 0
    fi
    return 1
}

reacquire_watch_boot_dir() {
    BOOT_DIR=""
    if [ -n "$WATCH_BOOT_DIR" ]; then
        if has_valid_cmuboot "$WATCH_BOOT_DIR"; then
            BOOT_DIR="$WATCH_BOOT_DIR"
            return 0
        fi
        return 1
    fi
    for cand in $MOUNT_CANDIDATES; do
        if has_valid_cmuboot "$cand"; then
            BOOT_DIR="$cand"
            return 0
        fi
    done
    if [ -n "$WATCH_BOOT_DEV" ] && [ -b "$WATCH_BOOT_DEV" ]; then
        mkdir -p "$MOUNT_DIR" 2>/dev/null || true
        if mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$WATCH_BOOT_DEV" "$MOUNT_DIR" 2>/dev/null; then
            if has_valid_cmuboot "$MOUNT_DIR"; then
                if mount -o remount,rw,noatime,sync,nosuid,nodev "$MOUNT_DIR" 2>/dev/null; then
                    MOUNTED_BY_HOOK=1
                    BOOT_DIR="$MOUNT_DIR"
                    return 0
                fi
            fi
            umount "$MOUNT_DIR" 2>/dev/null || true
        fi
    fi
    return 1
}

# ---------------------------------------------------------------------------
# Detached Post-Reverse Deferred Boot Watcher Mode (--defer-reverse-watch)
# ---------------------------------------------------------------------------
if [ "$DEFER_WATCH_MODE" -eq 1 ]; then
    trap cleanup_defer EXIT TERM INT
    if [ "${MZD_HOOK_DEFER_HANDED_OFF:-0}" = "1" ]; then
        if [ ! -d "$DEFER_LOCK_DIR" ] || [ -L "$DEFER_LOCK_DIR" ]; then
            exit 0
        fi
        DEFER_LOCK_OWNED=1
    else
        if ! acquire_defer_lock; then
            exit 0
        fi
        DEFER_LOCK_OWNED=1
    fi
    ( umask 077 && printf '%s\n' "$$" > "$DEFER_LOCK_DIR/pid" ) 2>/dev/null || true

    if [ -z "$WATCH_BOOT_DIR" ] && [ -z "$WATCH_BOOT_DEV" ]; then
        defer_log "DEFER_ABORT: missing_watch_target"
        exit 0
    fi

    defer_log "DEFER_WATCH_START: max_s=$DEFER_MAX_S poll_us=$DEFER_POLL_US boot_dir=${WATCH_BOOT_DIR:-none} boot_dev=${WATCH_BOOT_DEV:-none}"

    use_usleep=0
    if command -v usleep >/dev/null 2>&1; then
        use_usleep=1
        poll_ms=$((DEFER_POLL_US / 1000))
        [ "$poll_ms" -lt 10 ] && poll_ms=10
        max_ticks=$(( (DEFER_MAX_S * 1000 + poll_ms - 1) / poll_ms ))
    else
        max_ticks="$DEFER_MAX_S"
    fi
    [ "$max_ticks" -lt 1 ] && max_ticks=1

    tick=0
    clear_streak=0
    retries=0
    while [ "$tick" -lt "$max_ticks" ]; do
        if [ "$use_usleep" -eq 1 ]; then
            usleep "$DEFER_POLL_US" 2>/dev/null || sleep 1
        else
            sleep 1
        fi
        tick=$((tick + 1))

        if ! watch_usb_present; then
            defer_log "DEFER_ABORT: usb_removed tick=$tick"
            exit 0
        fi
        if has_escape_hatch_flag; then
            defer_log "DEFER_ABORT: escape_hatch tick=$tick"
            exit 0
        fi

        if is_reverse_clear; then
            clear_streak=$((clear_streak + 1))
        else
            clear_streak=0
            continue
        fi
        if [ "$clear_streak" -lt "$DEFER_CLEAR_READS" ]; then
            continue
        fi

        # 2 consecutive clear reads (~1.0s settle): acquire hook lock and re-invoke mzd-carrier
        lk_try=0
        while [ "$lk_try" -lt 4 ]; do
            if mkdir "$LOCK_DIR" 2>/dev/null; then
                LOCK_ACQUIRED=1
                break
            fi
            if [ "$use_usleep" -eq 1 ]; then
                usleep 250000 2>/dev/null || sleep 1
            else
                sleep 1
            fi
            lk_try=$((lk_try + 1))
        done
        if [ "$LOCK_ACQUIRED" -ne 1 ]; then
            clear_streak=0
            continue
        fi

        if ! reacquire_watch_boot_dir; then
            cleanup
            defer_log "DEFER_ABORT: usb_removed tick=$tick"
            exit 0
        fi
        if ! prepare_carrier_exec; then
            cleanup
            defer_log "DEFER_ABORT: prepare_failed tick=$tick"
            exit 0
        fi
        # Final pre-exec FMVSS 111 check: if Reverse re-asserted during mount/stage, yield immediately
        if ! is_reverse_clear; then
            cleanup
            clear_streak=0
            continue
        fi

        retries=$((retries + 1))
        defer_log "DEFER_RETRY: attempt=$retries boot_dir=$BOOT_DIR tick=$tick"
        run_carrier_bin 1
        cleanup

        if [ "$CARRIER_RC" -eq 0 ]; then
            defer_log "DEFER_RETRY_OK: attempt=$retries"
            exit 0
        elif [ "$CARRIER_RC" -eq 13 ]; then
            defer_log "DEFER_RETRY_DEFERRED: attempt=$retries rc=13"
            if [ "$retries" -ge "$DEFER_MAX_RETRIES" ]; then
                defer_log "DEFER_MAX_RETRIES: exhausted=$retries"
                exit 0
            fi
            clear_streak=0
            continue
        else
            defer_log "DEFER_ABORT: non_defer_exit rc=$CARRIER_RC"
            exit 0
        fi
    done

    defer_log "DEFER_TIMEOUT: max_s=$DEFER_MAX_S ticks=$tick"
    exit 0
fi

trap cleanup EXIT TERM INT

# Atomic single-instance guard (prevents concurrent async hook invocations from racing on mount).
if ! mkdir "$LOCK_DIR" 2>/dev/null; then
    exit 0
fi
LOCK_ACQUIRED=1

# Co-residency guard: never double-invoke carrier if an early-boot hook or
# Open Connect carrier already ran during this ignition cycle.
if [ -f "$STATE_FILE" ] && [ ! -L "$STATE_FILE" ]; then
    prev_state=$(head -n 1 "$STATE_FILE" 2>/dev/null || true)
    if [ "$prev_state" = "ran" ]; then
        exit 0
    fi
fi

# 1. Check already-mounted removable SD/USB paths first
for cand in $MOUNT_CANDIDATES; do
    if has_valid_cmuboot "$cand"; then
        BOOT_DIR="$cand"
        break
    fi
done

# 2. If not yet mounted, wait for removable USB-hub partitions (/dev/sd[a-d]1 — NEVER mmcblk/mtd!)
#    and re-check auto-mounted candidates on every tick (catches stock mdev/udev mounts too).
if [ -z "$BOOT_DIR" ] && [ "$SKIP_DEV_SCAN" != "1" ]; then
    mkdir -p "$MOUNT_DIR" 2>/dev/null || true
    ticks=0
    max_ticks=$((WAIT_S * 4))
    while [ "$ticks" -lt "$max_ticks" ] && [ -z "$BOOT_DIR" ]; do
        for cand in $MOUNT_CANDIDATES; do
            if has_valid_cmuboot "$cand"; then
                BOOT_DIR="$cand"
                break
            fi
        done
        [ -n "$BOOT_DIR" ] && break
        for dev in /dev/sda1 /dev/sdb1 /dev/sdc1 /dev/sdd1; do
            [ -b "$dev" ] || continue
            # Probe unknown removable USB/SD partitions READ-ONLY first so unrelated user
            # media drives are never mounted RW; remount RW ONLY after confirming CMUBOOT!
            if mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$dev" "$MOUNT_DIR" 2>/dev/null; then
                if has_valid_cmuboot "$MOUNT_DIR"; then
                    if mount -o remount,rw,noatime,sync,nosuid,nodev "$MOUNT_DIR" 2>/dev/null; then
                        MOUNTED_BY_HOOK=1
                        BOOT_DIR="$MOUNT_DIR"
                        BOOT_DEV="$dev"
                        break
                    fi
                fi
                umount "$MOUNT_DIR" 2>/dev/null || true
            fi
        done
        [ -n "$BOOT_DIR" ] && break
        if command -v usleep >/dev/null 2>&1; then
            usleep 250000
            ticks=$((ticks + 1))
        else
            sleep 1
            ticks=$((ticks + 4))
        fi
    done
fi

# 3. Pull-SD/USB-to-Stock guarantee: no bootable CMUBOOT drive present -> exit 0 cleanly
if [ -z "$BOOT_DIR" ]; then
    exit 0
fi

# 3b. Mode A Bootstrap Upgrade: if the USB/SD ships a newer SHA-256-verified
#     `mzd-bootstrap/mzd-bootstrap-hook.sh`, atomically update `$SELF_SCRIPT` and
#     re-exec once (`MZD_HOOK_SELF_UPDATED=1`) BEFORE writing `$STATE_FILE` or running carrier.
if maybe_self_update_hook; then
    cleanup
    MZD_HOOK_SELF_UPDATED=1
    export MZD_HOOK_SELF_UPDATED
    exec sh "$SELF_SCRIPT"
fi

# 4 & 5. Remount RO CMUBOOT briefly if needed, validate <= 8 MiB regular binary & stage to 0700 /tmp
if ! prepare_carrier_exec; then
    exit 0
fi

# 6. Mark single-invocation state and invoke verified static ARMv7 carrier chainloader.
#    Passing `--quiesce-mount "$BOOT_DIR"` locks CMUBOOT RO cleanly before kexec.
if [ ! -L "$STATE_FILE" ]; then
    ( umask 077 && printf 'ran\n' > "$STATE_FILE" ) 2>/dev/null || true
fi
run_carrier_bin 0

# Snapshot USB mount target BEFORE cleanup unmounts/restores RO!
watch_boot_dir=""
watch_boot_dev=""
if [ "$MOUNTED_BY_HOOK" -eq 0 ]; then
    watch_boot_dir="$BOOT_DIR"
else
    watch_boot_dev="$BOOT_DEV"
fi

# Fall-through (exit 10..15: Reverse 13, hold-back / skip-once 14, exhausted 12, SHA mismatch 11):
# restore mounts, clean tmp binary & ensure /tmp/mnt/data_persist RW immediately!
cleanup

# 7. Post-Reverse Deferred Boot Auto-Retry: ONLY on exact exit code 13 (defer_on_reverse)
#    spawn a single detached background watcher (redirected to $DEFER_LOG_FILE, never >/dev/null
#    2>&1 &) so Stock UI & FMVSS 111 backup camera incur 0 ms delay while preserving diagnostics.
if [ "$CARRIER_RC" -eq 13 ] && [ "$DEFER_MAX_S" -gt 0 ] \
    && [ -f "$SELF_SCRIPT" ] && [ ! -L "$SELF_SCRIPT" ] \
    && { [ -n "$watch_boot_dir" ] || [ -n "$watch_boot_dev" ]; }; then
    if [ -n "$REVERSE_GPIO_OVERRIDE" ] || [ -d /sys/class/gpio ] || [ -d /sys/devices/virtual/gpio ]; then
        if acquire_defer_lock; then
            if [ -n "$DEFER_LOG_FILE" ] && [ ! -L "$DEFER_LOG_FILE" ] && [ ! -d "$DEFER_LOG_FILE" ]; then
                MZD_HOOK_DEFER_HANDED_OFF=1 \
                    sh "$SELF_SCRIPT" --defer-reverse-watch "$watch_boot_dir" "$watch_boot_dev" </dev/null >>"$DEFER_LOG_FILE" 2>&1 &
            else
                echo "MZD_HOOK_WARN: unsafe DEFER_LOG_FILE='${DEFER_LOG_FILE}'; watcher inheriting stderr" >&2
                MZD_HOOK_DEFER_HANDED_OFF=1 \
                    sh "$SELF_SCRIPT" --defer-reverse-watch "$watch_boot_dir" "$watch_boot_dev" </dev/null >&2 &
            fi
            w_pid=$!
            if [ -n "$w_pid" ]; then
                ( umask 077 && printf '%s\n' "$w_pid" > "$DEFER_LOCK_DIR/pid" ) 2>/dev/null || true
            else
                DEFER_LOCK_OWNED=1
                release_defer_lock
            fi
        fi
    fi
fi
exit 0
