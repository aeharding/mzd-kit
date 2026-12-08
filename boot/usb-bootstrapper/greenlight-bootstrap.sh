#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Greenlight OS — First-Party Standalone Bootstrap Installer, Uninstaller & Verifier (#32 Track A)
#
# Installs, inspects, verifies, or cleanly removes the minimal reversible Greenlight OS boot hook
# on stock Mazda Connect Gen-1 (Linux 3.0.35) with ZERO Open Connect dependency and 100%
# non-destructive side-by-side co-residency with Open Connect and Mazda AIO!
#
# Commands:
#   greenlight-bootstrap.sh install [--root <DIR>] [--no-remount] [--force-hook] [--upgrade-legacy]
#   greenlight-bootstrap.sh uninstall [--root <DIR>] [--no-remount]
#   greenlight-bootstrap.sh status [--root <DIR>]
#   greenlight-bootstrap.sh verify [--root <DIR>]
#
# Zero-brick & co-residency invariants:
# - Never writes to bootloader, NOR, NAND, OCOTP eFuses, sm.conf, or OEM binaries.
# - Hooks ONLY `/jci/scripts/stage_1.sh` via an isolated `# BEGIN GREENLIGHT BOOTSTRAP` ..
#   `# END GREENLIGHT BOOTSTRAP` marker block and `/jci/scripts/greenlight-bootstrap-hook.sh`.
# - Detects existing Open Connect hooks: if Open Connect already dispatches `greenlight-boot`,
#   `install` defers cleanly without double-hooking or modifying Open Connect (unless `--force-hook`).
# - `uninstall` removes ONLY our isolated marker block + hook script, leaving Open Connect / AIO
#   edits 100% intact (and restoring exact byte-identical `.greenlight-bootstrap-orig` backup when
#   no other tool modified `stage_1.sh`!).

set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
HOOK_SRC="${SCRIPT_DIR}/greenlight-bootstrap-hook.sh"

CMD=""
ROOT_DIR="/"
DO_REMOUNT=1
FORCE_HOOK=0
UPGRADE_LEGACY=0

usage() {
    cat << 'EOF'
Usage: greenlight-bootstrap.sh <command> [options]

Commands:
  install     Install the reversible Greenlight bootstrap hook (Open Connect aware)
  uninstall   Remove ONLY the Greenlight bootstrap hook (leaves Open Connect & stock intact)
  status      Inspect installation & Open Connect co-residency state (read-only)
  verify      Validate hook syntax, marker integrity & backup state (read-only)

Options:
  --root <DIR>       Operate against a mock/staged rootfs directory (disables mount remount)
  --no-remount       Skip `mount -o remount,rw/ro /` (e.g. when caller already manages `/`)
  --force-hook       Install co-resident hook even when Open Connect already dispatches greenlight-boot
  --upgrade-legacy   Migrate a legacy `# BEGIN GREENLIGHT CARRIER HOOK` block to greenlight-bootstrap
  -h, --help         Show this help text
EOF
}

if [ $# -lt 1 ]; then
    usage >&2
    exit 2
fi

case "$1" in
    install|uninstall|status|verify)
        CMD="$1"
        shift
        ;;
    -h|--help)
        usage
        exit 0
        ;;
    *)
        echo "ERROR: Unknown command '$1' (expected install|uninstall|status|verify)" >&2
        usage >&2
        exit 2
        ;;
esac

while [ $# -gt 0 ]; do
    case "$1" in
        --root)
            [ $# -ge 2 ] || { echo "ERROR: --root requires a directory path" >&2; exit 2; }
            ROOT_DIR="$2"
            DO_REMOUNT=0
            shift 2
            ;;
        --no-remount)
            DO_REMOUNT=0
            shift
            ;;
        --force-hook)
            FORCE_HOOK=1
            shift
            ;;
        --upgrade-legacy)
            UPGRADE_LEGACY=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "ERROR: Unknown option '$1'" >&2
            exit 2
            ;;
    esac
done

ROOT_PREFIX="${ROOT_DIR%/}"
STAGE1="${ROOT_PREFIX}/jci/scripts/stage_1.sh"
BACKUP="${ROOT_PREFIX}/jci/scripts/stage_1.sh.greenlight-bootstrap-orig"
HOOK_DST="${ROOT_PREFIX}/jci/scripts/greenlight-bootstrap-hook.sh"
LEGACY_HOOK="${ROOT_PREFIX}/jci/scripts/greenlight-carrier-hook.sh"
LEGACY_BACKUP="${ROOT_PREFIX}/jci/scripts/stage_1.sh.greenlight-orig"

MARKER_BEGIN="# BEGIN GREENLIGHT BOOTSTRAP"
MARKER_END="# END GREENLIGHT BOOTSTRAP"
LEGACY_BEGIN="# BEGIN GREENLIGHT CARRIER HOOK"
LEGACY_END="# END GREENLIGHT CARRIER HOOK"

# Detect Open Connect presence and whether it already dispatches `greenlight-boot`.
# Sets global vars: OC_PRESENT (0|1), OC_DISPATCHES_GREENLIGHT (0|1), OC_EVIDENCE (string)
detect_open_connect() {
    OC_PRESENT=0
    OC_DISPATCHES_GREENLIGHT=0
    OC_EVIDENCE=""

    # 1. Check standard Mazda Gen-1 Open Connect installation directories & scripts (read-only)
    for p in \
        "${ROOT_PREFIX}/usr/bin/open-connect-boot-select" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/open-connect" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/openconnect" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/open-connect" \
        "${ROOT_PREFIX}/tmp/open-connect" \
        "${ROOT_PREFIX}/jci/scripts/openconnect" \
        "${ROOT_PREFIX}/jci/scripts/startup-hook.sh" \
        "${ROOT_PREFIX}/jci/scripts/startup-join.sh" \
        "${ROOT_PREFIX}/jci/scripts/boot-select.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/bin/boot-select" \
        "${ROOT_PREFIX}/usr/bin/boot-select"
    do
        if [ -e "$p" ] && [ ! -L "$p" ]; then
            OC_PRESENT=1
            OC_EVIDENCE="${OC_EVIDENCE}${OC_EVIDENCE:+, }${p#${ROOT_PREFIX}}"
        fi
    done

    # 2. Scan existing stock init hooks for Open Connect markers (excluding our own files/blocks)
    for f in \
        "${ROOT_PREFIX}/usr/bin/autostart" \
        "${ROOT_PREFIX}/jci/scripts/stage_wifi.sh" \
        "${ROOT_PREFIX}/jci/scripts/stage_1.sh"
    do
        [ -f "$f" ] && [ ! -L "$f" ] || continue
        if awk '{ l = tolower($0); if (l ~ /open[-_]?connect|boot[-_]select|startup-hook\.sh/) { found = 1; exit } } END { exit(found ? 0 : 1) }' "$f" 2>/dev/null; then
            OC_PRESENT=1
            OC_EVIDENCE="${OC_EVIDENCE}${OC_EVIDENCE:+, }${f#${ROOT_PREFIX}}"
        fi
    done

    # 3. Check if an Open Connect script or binary already dispatches `greenlight-boot` (docs/boot-spec.md):
    #    - For `.sh` scripts: ignore `#` comment lines so comments like `# no greenlight-boot` never false-defer.
    #    - For non-`.sh` binaries/scripts (e.g. `/usr/bin/open-connect-boot-select`): BusyBox-safe literal probe.
    for f in \
        "${ROOT_PREFIX}/usr/bin/open-connect-boot-select" \
        "${ROOT_PREFIX}/usr/bin/boot-select" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/bin/boot-select" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/open-connect/boot-select.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/open-connect/startup-hook.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/open-connect/startup-join.sh" \
        "${ROOT_PREFIX}/jci/scripts/boot-select.sh" \
        "${ROOT_PREFIX}/jci/scripts/startup-hook.sh" \
        "${ROOT_PREFIX}/jci/scripts/startup-join.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/openconnect/boot-select.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/openconnect/startup-hook.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/open-connect/boot-select.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/open-connect/startup-hook.sh"
    do
        [ -f "$f" ] && [ ! -L "$f" ] || continue
        dispatches=0
        case "$f" in
            *.sh)
                if awk '!/^[[:space:]]*#/ && index($0, "greenlight-boot") > 0 { found = 1; exit } END { exit(found ? 0 : 1) }' "$f" 2>/dev/null; then
                    dispatches=1
                fi
                ;;
            *)
                # May be an ELF binary or shell wrapper without .sh suffix (avoid `head -c` & `grep -F` for BusyBox 3.0.35!)
                if dd if="$f" bs=2 count=1 2>/dev/null | awk '$0 == "#!" { found = 1; exit } END { exit(found ? 0 : 1) }'; then
                    if awk '!/^[[:space:]]*#/ && index($0, "greenlight-boot") > 0 { found = 1; exit } END { exit(found ? 0 : 1) }' "$f" 2>/dev/null; then
                        dispatches=1
                    fi
                elif binary_contains_literal 'greenlight-boot' "$f"; then
                    dispatches=1
                fi
                ;;
        esac
        if [ "$dispatches" -eq 1 ]; then
            OC_PRESENT=1
            OC_DISPATCHES_GREENLIGHT=1
            OC_EVIDENCE="${OC_EVIDENCE}${OC_EVIDENCE:+, }${f#${ROOT_PREFIX}}(greenlight-boot)"
        fi
    done

    # Also check if stage_1.sh already invokes greenlight-boot OUTSIDE our own marker blocks
    if [ -f "$STAGE1" ] && [ ! -L "$STAGE1" ]; then
        if awk -v b1="$MARKER_BEGIN" -v e1="$MARKER_END" -v b2="$LEGACY_BEGIN" -v e2="$LEGACY_END" '
            $0 == b1 || $0 == b2 { skip = 1; next }
            $0 == e1 || $0 == e2 { skip = 0; next }
            !skip && !/^[[:space:]]*#/ && index($0, "greenlight-boot") > 0 { found = 1; exit }
            END { exit(found ? 0 : 1) }
        ' "$STAGE1" 2>/dev/null; then
            OC_PRESENT=1
            OC_DISPATCHES_GREENLIGHT=1
            OC_EVIDENCE="${OC_EVIDENCE}${OC_EVIDENCE:+, }/jci/scripts/stage_1.sh(external-greenlight-boot)"
        fi
    fi
}

# Portable exact-line match (works identically on Stock Mazda Linux 3.0.35 BusyBox,
# macOS BSD, and GNU coreutils without relying on `grep -Fxq`!).
file_has_exact_line() {
    needle="$1"
    target="$2"
    [ -f "$target" ] && [ ! -L "$target" ] || return 1
    awk -v n="$needle" '$0 == n { found = 1; exit } END { exit(found ? 0 : 1) }' "$target" 2>/dev/null
}

# BusyBox-safe literal byte-string search for non-.sh binaries (no BRE metacharacters in needle).
binary_contains_literal() {
    needle="$1"
    target="$2"
    if LC_ALL=C grep -a -q "$needle" "$target" 2>/dev/null; then
        return 0
    fi
    if LC_ALL=C grep -q "$needle" "$target" 2>/dev/null; then
        return 0
    fi
    if command -v strings >/dev/null 2>&1; then
        strings "$target" 2>/dev/null | awk -v n="$needle" 'index($0, n) > 0 { found = 1; exit } END { exit(found ? 0 : 1) }'
        return $?
    fi
    return 1
}

strip_block_to_file() {
    src="$1"
    dst="$2"
    begin_m="$3"
    end_m="$4"
    awk -v b="$begin_m" -v e="$end_m" '
        $0 == b { skip = 1; next }
        $0 == e { skip = 0; next }
        !skip { print }
    ' "$src" > "$dst"
}

has_bootstrap_marker() {
    file_has_exact_line "$MARKER_BEGIN" "$STAGE1"
}

has_legacy_marker() {
    file_has_exact_line "$LEGACY_BEGIN" "$STAGE1"
}

bootstrap_block_is_async() {
    [ -f "$STAGE1" ] && [ ! -L "$STAGE1" ] || return 1
    awk -v b="$MARKER_BEGIN" -v e="$MARKER_END" '
        $0 == b { inside = 1; next }
        $0 == e { inside = 0; next }
        inside && !/^[[:space:]]*#/ && index($0, "greenlight-bootstrap-hook.sh") > 0 && $0 ~ /&[[:space:]]*(\)|;|$)/ {
            found = 1; exit
        }
        END { exit(found ? 0 : 1) }
    ' "$STAGE1" 2>/dev/null
}

insert_bootstrap_block() {
    src_file="$1"
    dst_file="$2"
    awk -v mb="$MARKER_BEGIN" -v me="$MARKER_END" '
        function emit_hook() {
            print mb
            print "if [ -x /jci/scripts/greenlight-bootstrap-hook.sh ]; then"
            print "    if command -v setsid >/dev/null 2>&1; then"
            print "        setsid /jci/scripts/greenlight-bootstrap-hook.sh </dev/null >/dev/null 2>&1 &"
            print "    else"
            print "        ( /jci/scripts/greenlight-bootstrap-hook.sh </dev/null >/dev/null 2>&1 & )"
            print "    fi"
            print "fi"
            print me
        }
        NR == 1 && /^#!/ {
            print
            emit_hook()
            inserted = 1
            next
        }
        NR == 1 {
            emit_hook()
            print
            inserted = 1
            next
        }
        { print }
        END {
            if (!inserted) {
                print "#!/bin/sh"
                emit_hook()
            }
        }
    ' "$src_file" > "$dst_file"
}

cmd_status() {
    detect_open_connect
    installed="no"
    has_bootstrap_marker && [ -f "$HOOK_DST" ] && [ ! -L "$HOOK_DST" ] && installed="yes"
    legacy="no"
    has_legacy_marker && legacy="yes"
    backup_state="absent"
    [ -f "$BACKUP" ] && [ ! -L "$BACKUP" ] && backup_state="present"
    root_mode="unknown"
    if [ "$ROOT_DIR" = "/" ] && [ -r /proc/mounts ]; then
        root_mode=$(awk '$2 == "/" && $3 != "rootfs" { opts = $4 } END { if (opts != "") print opts; else print "unknown" }' /proc/mounts 2>/dev/null || echo "unknown")
    elif [ "$ROOT_DIR" != "/" ] && [ -n "${GL_BOOTSTRAP_TEST_PROC_MOUNTS:-}" ] && [ -r "$GL_BOOTSTRAP_TEST_PROC_MOUNTS" ]; then
        root_mode=$(awk '$2 == "/" && $3 != "rootfs" { opts = $4 } END { if (opts != "") print opts; else print "unknown" }' "$GL_BOOTSTRAP_TEST_PROC_MOUNTS" 2>/dev/null || echo "unknown")
    else
        root_mode="mock-root"
    fi
    echo "GREENLIGHT_BOOTSTRAP_STATUS:"
    echo "  installed:                $installed"
    echo "  legacy_carrier_hook:      $legacy"
    echo "  stage1_path:              $STAGE1"
    echo "  hook_script:              $HOOK_DST"
    echo "  orig_backup:              $backup_state"
    echo "  open_connect_detected:    $( [ "$OC_PRESENT" -eq 1 ] && echo yes || echo no )"
    echo "  open_connect_dispatches:  $( [ "$OC_DISPATCHES_GREENLIGHT" -eq 1 ] && echo yes || echo no )"
    if [ -n "$OC_EVIDENCE" ]; then
        echo "  open_connect_evidence:    $OC_EVIDENCE"
    fi
    echo "  root_mount_opts:          $root_mode"
}

cmd_verify() {
    errs=0
    if [ -L "${ROOT_PREFIX}/jci" ] || [ -L "${ROOT_PREFIX}/jci/scripts" ]; then
        echo "ERROR: Refusing symlinked /jci or /jci/scripts directory" >&2
        exit 1
    fi
    if [ ! -f "$STAGE1" ] || [ -L "$STAGE1" ]; then
        echo "VERIFY_FAIL: $STAGE1 missing or symlink" >&2
        errs=$((errs + 1))
    else
        if ! sh -n "$STAGE1" 2>/dev/null; then
            echo "VERIFY_FAIL: $STAGE1 failed POSIX sh -n syntax check" >&2
            errs=$((errs + 1))
        fi
    fi

    if has_bootstrap_marker; then
        if ! file_has_exact_line "$MARKER_END" "$STAGE1"; then
            echo "VERIFY_FAIL: $STAGE1 has unbalanced $MARKER_BEGIN without $MARKER_END" >&2
            errs=$((errs + 1))
        fi
        if [ ! -f "$HOOK_DST" ] || [ -L "$HOOK_DST" ] || [ ! -x "$HOOK_DST" ]; then
            echo "VERIFY_FAIL: $HOOK_DST missing, symlink, or non-executable" >&2
            errs=$((errs + 1))
        elif ! sh -n "$HOOK_DST" 2>/dev/null; then
            echo "VERIFY_FAIL: $HOOK_DST failed POSIX sh -n syntax check" >&2
            errs=$((errs + 1))
        fi
    else
        detect_open_connect
        if [ "$OC_DISPATCHES_GREENLIGHT" -eq 1 ]; then
            echo "VERIFY_OK: deferred cleanly to co-resident Open Connect carrier ($OC_EVIDENCE)"
            return 0
        fi
        echo "VERIFY_FAIL: greenlight-bootstrap marker not installed in $STAGE1" >&2
        errs=$((errs + 1))
    fi

    if [ "$errs" -gt 0 ]; then
        return 1
    fi
    echo "VERIFY_OK: stage1=$STAGE1 hook=$HOOK_DST"
    return 0
}

REMOUNTED_RW=0
TMP_BACKUP=""
TMP_HOOK=""
TMP_STAGE1=""
TMP_STRIP=""

cleanup_rw() {
    [ -n "$TMP_BACKUP" ] && rm -f "$TMP_BACKUP" 2>/dev/null || true
    [ -n "$TMP_HOOK" ] && rm -f "$TMP_HOOK" 2>/dev/null || true
    [ -n "$TMP_STAGE1" ] && rm -f "$TMP_STAGE1" 2>/dev/null || true
    [ -n "$TMP_STRIP" ] && rm -f "$TMP_STRIP" 2>/dev/null || true
    if [ "$REMOUNTED_RW" -eq 1 ]; then
        sync
        mount -o remount,ro / 2>/dev/null || true
        REMOUNTED_RW=0
    fi
}

cmd_install() {
    if [ ! -f "$HOOK_SRC" ] || [ -L "$HOOK_SRC" ]; then
        echo "ERROR: Missing hook script source: $HOOK_SRC" >&2
        exit 1
    fi
    if [ -L "${ROOT_PREFIX}/jci" ] || [ -L "${ROOT_PREFIX}/jci/scripts" ]; then
        echo "ERROR: Refusing symlinked /jci or /jci/scripts directory" >&2
        exit 1
    fi
    if [ ! -f "$STAGE1" ] || [ -L "$STAGE1" ]; then
        echo "ERROR: Target $STAGE1 does not exist or is a symlink (aborting cleanly)" >&2
        exit 1
    fi
    if [ -L "$BACKUP" ] || [ -L "$HOOK_DST" ]; then
        echo "ERROR: Refusing symlink at $BACKUP or $HOOK_DST" >&2
        exit 1
    fi

    if has_bootstrap_marker; then
        # Upgrade any older synchronous `# BEGIN GREENLIGHT BOOTSTRAP` block to async detached
        # launch (0 ms stock delay while catching 0424:4040 SD enumeration at T=17.9-23.4s!).
        if ! bootstrap_block_is_async; then
            if ! file_has_exact_line "$MARKER_END" "$STAGE1"; then
                echo "ERROR: Unbalanced $MARKER_BEGIN without $MARKER_END in $STAGE1 (refusing destructive upgrade)" >&2
                exit 1
            fi
            trap cleanup_rw EXIT TERM INT HUP
            if [ "$DO_REMOUNT" -eq 1 ]; then
                mount -o remount,rw /
                REMOUNTED_RW=1
            fi
            TMP_HOOK="${HOOK_DST}.tmp.$$"
            cp -f "$HOOK_SRC" "$TMP_HOOK"
            chmod 755 "$TMP_HOOK"
            sh -n "$TMP_HOOK"
            mv -f "$TMP_HOOK" "$HOOK_DST"
            TMP_HOOK=""
            TMP_STRIP="${STAGE1}.strip.$$"
            strip_block_to_file "$STAGE1" "$TMP_STRIP" "$MARKER_BEGIN" "$MARKER_END"
            TMP_STAGE1="${STAGE1}.tmp.$$"
            insert_bootstrap_block "$TMP_STRIP" "$TMP_STAGE1"
            chmod 755 "$TMP_STAGE1"
            sh -n "$TMP_STAGE1"
            mv -f "$TMP_STAGE1" "$STAGE1"
            TMP_STAGE1=""
            sync
            cleanup_rw
            echo "GREENLIGHT_BOOTSTRAP_UPGRADED: migrated $STAGE1 hook to async detached launch & refreshed $HOOK_DST"
            exit 0
        fi
        # P2-3 & P2-1: Report ALREADY_INSTALLED only if HOOK_DST is healthy (+x regular non-symlink,
        # valid sh) AND byte-identical to HOOK_SRC; otherwise atomically refresh/repair HOOK_DST!
        hook_healthy=0
        if [ -f "$HOOK_DST" ] && [ ! -L "$HOOK_DST" ] && [ -x "$HOOK_DST" ] && sh -n "$HOOK_DST" 2>/dev/null; then
            hook_healthy=1
            if cmp -s "$HOOK_SRC" "$HOOK_DST" 2>/dev/null; then
                echo "ALREADY_INSTALLED: $STAGE1 already contains greenlight-bootstrap hook (no changes made)"
                exit 0
            fi
        fi
        # Refresh outdated or self-heal missing/non-+x/corrupt hook script without duplicating marker block!
        trap cleanup_rw EXIT TERM INT HUP
        if [ "$DO_REMOUNT" -eq 1 ]; then
            mount -o remount,rw /
            REMOUNTED_RW=1
        fi
        TMP_HOOK="${HOOK_DST}.tmp.$$"
        cp -f "$HOOK_SRC" "$TMP_HOOK"
        chmod 755 "$TMP_HOOK"
        sh -n "$TMP_HOOK"
        mv -f "$TMP_HOOK" "$HOOK_DST"
        TMP_HOOK=""
        sync
        cleanup_rw
        if [ "$hook_healthy" -eq 1 ]; then
            echo "GREENLIGHT_BOOTSTRAP_HOOK_UPDATED: refreshed $HOOK_DST (async marker already present in $STAGE1)"
        else
            echo "GREENLIGHT_BOOTSTRAP_REPAIRED: restored $HOOK_DST (marker already present in $STAGE1)"
        fi
        exit 0
    fi

    if has_legacy_marker && [ "$UPGRADE_LEGACY" -ne 1 ]; then
        echo "LEGACY_HOOK_PRESENT: $STAGE1 already contains legacy greenlight-carrier-hook; re-run with --upgrade-legacy to migrate cleanly"
        exit 0
    fi

    detect_open_connect
    if [ "$OC_DISPATCHES_GREENLIGHT" -eq 1 ] && [ "$FORCE_HOOK" -ne 1 ]; then
        echo "OPEN_CONNECT_COEXIST_DEFER: Open Connect already dispatches greenlight-boot ($OC_EVIDENCE)."
        echo "  No changes made to stock or Open Connect files (100% docs/boot-spec.md compatible)."
        echo "  Insert your Greenlight SD card and drive, or pass --force-hook to co-install."
        exit 0
    fi

    trap cleanup_rw EXIT TERM INT HUP
    if [ "$DO_REMOUNT" -eq 1 ]; then
        mount -o remount,rw /
        REMOUNTED_RW=1
    fi

    # Atomically preserve exact pre-install stage_1.sh ONLY if backup does not already exist
    if [ ! -e "$BACKUP" ]; then
        TMP_BACKUP="${BACKUP}.tmp.$$"
        if [ "$UPGRADE_LEGACY" -eq 1 ] && [ -f "$LEGACY_BACKUP" ] && [ ! -L "$LEGACY_BACKUP" ]; then
            cp -p "$LEGACY_BACKUP" "$TMP_BACKUP"
        else
            cp -p "$STAGE1" "$TMP_BACKUP"
        fi
        sync
        mv -f "$TMP_BACKUP" "$BACKUP"
        TMP_BACKUP=""
    fi

    # Install standalone bootstrap hook script atomically
    TMP_HOOK="${HOOK_DST}.tmp.$$"
    cp -f "$HOOK_SRC" "$TMP_HOOK"
    chmod 755 "$TMP_HOOK"
    sh -n "$TMP_HOOK"
    mv -f "$TMP_HOOK" "$HOOK_DST"
    TMP_HOOK=""

    # Prepare base stage_1.sh (strip legacy block cleanly only if --upgrade-legacy & markers balanced; P2-1)
    BASE_STAGE1="$STAGE1"
    if [ "$UPGRADE_LEGACY" -eq 1 ] && has_legacy_marker; then
        if ! file_has_exact_line "$LEGACY_END" "$STAGE1"; then
            echo "ERROR: Unbalanced $LEGACY_BEGIN without $LEGACY_END in $STAGE1 (refusing destructive strip)" >&2
            exit 1
        fi
        TMP_STRIP="${STAGE1}.strip.$$"
        strip_block_to_file "$STAGE1" "$TMP_STRIP" "$LEGACY_BEGIN" "$LEGACY_END"
        BASE_STAGE1="$TMP_STRIP"
    fi

    # Insert isolated async marker block right after shebang (so any trailing `exit 0` never
    # shadows it, stock boot incurs 0 ms delay, and existing Open Connect / AIO lines stay untouched!).
    TMP_STAGE1="${STAGE1}.tmp.$$"
    insert_bootstrap_block "$BASE_STAGE1" "$TMP_STAGE1"
    chmod 755 "$TMP_STAGE1"
    sh -n "$TMP_STAGE1"
    mv -f "$TMP_STAGE1" "$STAGE1"
    TMP_STAGE1=""

    if [ "$UPGRADE_LEGACY" -eq 1 ]; then
        rm -f "$LEGACY_HOOK" "$LEGACY_BACKUP" 2>/dev/null || true
    fi

    sync
    cleanup_rw
    if [ "$OC_PRESENT" -eq 1 ]; then
        echo "GREENLIGHT_BOOTSTRAP_INSTALLED (co-resident with Open Connect: $OC_EVIDENCE): stage1=$STAGE1 hook=$HOOK_DST"
    else
        echo "GREENLIGHT_BOOTSTRAP_INSTALLED: stage1=$STAGE1 backup=$BACKUP hook=$HOOK_DST"
    fi
}

cmd_uninstall() {
    if [ -L "${ROOT_PREFIX}/jci" ] || [ -L "${ROOT_PREFIX}/jci/scripts" ] \
        || [ -L "$STAGE1" ] || [ -L "$BACKUP" ] || [ -L "$HOOK_DST" ]; then
        echo "ERROR: Refusing symlink at /jci, /jci/scripts, $STAGE1, $BACKUP, or $HOOK_DST" >&2
        exit 1
    fi

    trap cleanup_rw EXIT TERM INT HUP
    if [ "$DO_REMOUNT" -eq 1 ]; then
        mount -o remount,rw /
        REMOUNTED_RW=1
    fi

    if [ -f "$STAGE1" ]; then
        # Refuse destructive strip if markers are unbalanced (prevents truncating stage_1.sh!)
        if file_has_exact_line "$MARKER_BEGIN" "$STAGE1" \
            && ! file_has_exact_line "$MARKER_END" "$STAGE1"; then
            if [ -f "$BACKUP" ]; then
                sh -n "$BACKUP"
                mv -f "$BACKUP" "$STAGE1"
                echo "RESTORED_STAGE1_FROM_BACKUP_AFTER_UNBALANCED_MARKERS: $STAGE1"
            else
                echo "ERROR: Unbalanced $MARKER_BEGIN without $MARKER_END in $STAGE1 and no backup present" >&2
                exit 1
            fi
        else
            # Non-destructive co-resident uninstall (#32):
            # 1. Strip ONLY our `# BEGIN GREENLIGHT BOOTSTRAP` .. `# END GREENLIGHT BOOTSTRAP` block.
            # 2. If the stripped result is byte-identical to `.greenlight-bootstrap-orig`, restore from
            #    the backup (preserving exact factory permissions/timestamps) and delete the backup.
            # 3. If another tool (Open Connect / AIO) ALSO edited `stage_1.sh` outside our block after
            #    install, install the stripped version so third-party edits stay 100% intact!
            TMP_STAGE1="${STAGE1}.tmp.$$"
            strip_block_to_file "$STAGE1" "$TMP_STAGE1" "$MARKER_BEGIN" "$MARKER_END"
            sh -n "$TMP_STAGE1"

            if [ -f "$BACKUP" ] && cmp -s "$TMP_STAGE1" "$BACKUP" 2>/dev/null; then
                sh -n "$BACKUP"
                mv -f "$BACKUP" "$STAGE1"
                rm -f "$TMP_STAGE1"
                TMP_STAGE1=""
                echo "RESTORED_STAGE1_EXACT_BACKUP: $STAGE1"
            else
                chmod 755 "$TMP_STAGE1"
                mv -f "$TMP_STAGE1" "$STAGE1"
                TMP_STAGE1=""
                rm -f "$BACKUP" 2>/dev/null || true
                echo "REMOVED_GREENLIGHT_BOOTSTRAP_BLOCK_ONLY: $STAGE1 (preserved all other edits)"
            fi
        fi
    else
        rm -f "$BACKUP" 2>/dev/null || true
    fi

    rm -f "$HOOK_DST"
    sync
    cleanup_rw
    echo "GREENLIGHT_BOOTSTRAP_UNINSTALLED: clean (Open Connect and Stock Mazda left intact)"
}

case "$CMD" in
    status)    cmd_status ;;
    verify)    cmd_verify ;;
    install)   cmd_install ;;
    uninstall) cmd_uninstall ;;
esac
