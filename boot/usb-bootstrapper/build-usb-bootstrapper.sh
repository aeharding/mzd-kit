#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot — Universal Zero-Serial OS-Agnostic FAT32 USB Bootstrapper Builder
#
# Packages a clean, self-contained FAT32 USB root supporting BOTH Mazda Connect Gen-1 eras
# with ZERO serial wires and ZERO Open Connect dependency (while remaining 100% side-by-side
# compatible with Open Connect):
#
#   1. Bone-Stock `74.00.324A+` (Zero-Serial `jci-autoupdate` + 0-byte `.up` trigger,
#      MIT-licensed mechanism adapted from Kenatia / `mazda-cmu150-wcp-mod` by Loc Le Van;
#      see `LICENSES/MIT-Kenatia.txt` & `NOTICE`):
#      - `jci-autoupdate` (0-byte marker)
#      - `$(S=${HOME%root}; N=0; for D in sda1 sdb1 sdc1 sdd1; do P=${S}tmp${S}mnt${S}$D; I=$P${S}mzd-bootstrap${S}run.sh; [ -f $I ] && { N=$((N+1)); F=$I; }; done; [ $N = 1 ] && sh $F).up`
#      - `mzd-bootstrap/run.sh` (strict N=1 USB match, atomic lock, per-boot double-run
#        guard, TOCTOU-free RAM staging + fail-closed SHA256SUMS via sha256sum or openssl!)
#   2. Pre-`59.00.502` (`v55` – `59.00.449`, native USB `tweaks.sh` autorun):
#      - `tweaks.sh`
#
# Also supports clean plug-and-play UNINSTALL by passing `--uninstall-mode` (or dropping a
# 0-byte `UNINSTALL_MZD_BOOTSTRAP` file on the USB root), and optional `--zip <FILE.zip>`
# output so Windows/macOS/Linux users can extract straight onto a FAT32 USB flash drive.
#
# Usage:
#   ./boot/usb-bootstrapper/build-usb-bootstrapper.sh --out-dir /Volumes/USB_BOOT [--uninstall-mode]
#   ./boot/usb-bootstrapper/build-usb-bootstrapper.sh --zip ./dist/mzd-usb-bootstrapper.zip [--uninstall-mode]
#   ./boot/usb-bootstrapper/build-usb-bootstrapper.sh --out-dir ./usb-stage --zip ./usb.zip [--uninstall-mode]

set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/../.." && pwd)"
BOOTSTRAP_CLI="${SCRIPT_DIR}/mzd-bootstrap.sh"
BOOTSTRAP_HOOK="${SCRIPT_DIR}/mzd-bootstrap-hook.sh"
OEM_PROMPT_SH="${SCRIPT_DIR}/mzd-oem-prompt.sh"
OEM_PROMPT_JS="${SCRIPT_DIR}/mzd-oem-prompt.js"
KENATIA_LICENSE="${REPO_DIR}/LICENSES/MIT-Kenatia.txt"

# Kenatia MIT-licensed zero-serial 74.00.324A+ jci-autoupdate trigger filename (178 chars;
# 100% valid on FAT32, NTFS, APFS, ext4 — zero /\:*?"<>| characters; strict N=1 USB match).
V74_UP_TRIGGER='$(S=${HOME%root}; N=0; for D in sda1 sdb1 sdc1 sdd1; do P=${S}tmp${S}mnt${S}$D; I=$P${S}mzd-bootstrap${S}run.sh; [ -f $I ] && { N=$((N+1)); F=$I; }; done; [ $N = 1 ] && sh $F).up'

OUT_DIR=""
ZIP_OUT=""
UNINSTALL_MODE=0

usage() {
    cat << 'EOF'
Usage:
  build-usb-bootstrapper.sh --out-dir <DIR> [--zip <FILE.zip>] [--uninstall-mode]
  build-usb-bootstrapper.sh --zip <FILE.zip> [--uninstall-mode]

Builds a ready-to-copy FAT32 USB folder (and/or extract-to-USB-root .zip) for BOTH
bone-stock 74.00.324A+ (zero-serial jci-autoupdate) and pre-59.00.502 (tweaks.sh) CMUs:
  <DIR>/jci-autoupdate
  <DIR>/$(S=...mzd-bootstrap/run.sh...[ $N = 1 ] && sh $F).up
  <DIR>/tweaks.sh
  <DIR>/mzd-bootstrap/run.sh
  <DIR>/mzd-bootstrap/mzd-bootstrap.sh
  <DIR>/mzd-bootstrap/mzd-bootstrap-hook.sh
  <DIR>/mzd-bootstrap/mzd-oem-prompt.sh
  <DIR>/mzd-bootstrap/mzd-oem-prompt.js
  <DIR>/mzd-bootstrap/SHA256SUMS
  <DIR>/LICENSE-MIT-Kenatia.txt
  <DIR>/README.txt

Options:
  --out-dir <DIR>    Destination directory (or mounted FAT32 USB volume); refuses symlinks
                     and host system directories (/etc, /System, /jci, etc.)
  --zip <FILE.zip>   Also (or only) create a deterministic extract-to-USB-root .zip archive
                     (atomically written; refuses symlinks and protected host paths)
  --uninstall-mode   Also create 0-byte UNINSTALL_MZD_BOOTSTRAP marker so inserting
                     the USB drive cleanly uninstalls mzd-bootstrap (leaving Open Connect
                     and Stock Mazda 100% intact)
  -h, --help         Show this help text
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --out-dir)
            [ $# -ge 2 ] || { echo "ERROR: --out-dir requires a path" >&2; exit 2; }
            OUT_DIR="$2"
            shift 2
            ;;
        --zip)
            [ $# -ge 2 ] || { echo "ERROR: --zip requires a file path" >&2; exit 2; }
            ZIP_OUT="$2"
            shift 2
            ;;
        --uninstall-mode)
            UNINSTALL_MODE=1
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

if [ -z "$OUT_DIR" ] && [ -z "$ZIP_OUT" ]; then
    echo "ERROR: specify --out-dir <DIR> and/or --zip <FILE.zip>" >&2
    usage >&2
    exit 2
fi

if [ ! -f "$BOOTSTRAP_CLI" ] || [ -L "$BOOTSTRAP_CLI" ] \
    || [ ! -f "$BOOTSTRAP_HOOK" ] || [ -L "$BOOTSTRAP_HOOK" ] \
    || [ ! -f "$OEM_PROMPT_SH" ] || [ -L "$OEM_PROMPT_SH" ] \
    || [ ! -f "$OEM_PROMPT_JS" ] || [ -L "$OEM_PROMPT_JS" ]; then
    echo "ERROR: Missing bootstrap source scripts in $SCRIPT_DIR" >&2
    exit 1
fi
if [ ! -f "$KENATIA_LICENSE" ] || [ -L "$KENATIA_LICENSE" ]; then
    echo "ERROR: Missing MIT license file: $KENATIA_LICENSE" >&2
    exit 1
fi

# Zero-Brick host path guard (P1-3):
# - Strips trailing '/' so POSIX doesn't resolve a leaf symlink via trailing slash.
# - Walks ALL path components up to '/' checking `[ -L ]` (allowing macOS's OS-root `/tmp` and
#   `/var` symlinks while rejecting any user/leaf/intermediate symlink).
# - Canonicalizes deepest existing ancestor with `cd --` and forbids all host/CMU system dirs.
check_safe_target_path() {
    cand="$1"
    flag="$2"
    while [ "$cand" != "/" ] && [ "${cand%/}" != "$cand" ]; do
        cand="${cand%/}"
    done
    if [ -L "$cand" ]; then
        echo "ERROR: Refusing symlink $flag: $cand" >&2
        exit 1
    fi
    walk="$cand"
    while [ -n "$walk" ] && [ "$walk" != "/" ] && [ "$walk" != "." ]; do
        if [ "$walk" != "/tmp" ] && [ "$walk" != "/var" ] && [ -L "$walk" ]; then
            echo "ERROR: Refusing symlink path component ($walk) for $flag: $cand" >&2
            exit 1
        fi
        parent="$(dirname "$walk")"
        [ "$parent" = "$walk" ] && break
        walk="$parent"
    done
    probe="$cand"
    while [ ! -e "$probe" ]; do
        parent="$(dirname "$probe")"
        [ "$parent" = "$probe" ] && break
        probe="$parent"
    done
    canon="$(cd -- "$probe" 2>/dev/null && pwd -P || echo "$probe")"
    for check in "$cand" "$canon"; do
        case "$check" in
            /|/bin|/bin/*|/sbin|/sbin/*|/usr|/usr/*|/etc|/etc/*|/private/etc|/private/etc/*|/System|/System/*|/Library|/Library/*|/jci|/jci/*|/dev|/dev/*|/proc|/proc/*|/sys|/sys/*|/tmp/mnt/data_persist|/tmp/mnt/data_persist/*|/private/tmp/mnt/data_persist|/private/tmp/mnt/data_persist/*)
                echo "ERROR: Refusing protected system path $flag: $cand (resolved: $canon)" >&2
                exit 1
                ;;
        esac
    done
}

TMP_STAGE=""
cleanup_builder() {
    [ -n "$TMP_STAGE" ] && rm -rf "$TMP_STAGE" 2>/dev/null || true
}
trap cleanup_builder EXIT TERM INT HUP

if [ -n "$OUT_DIR" ]; then
    while [ "$OUT_DIR" != "/" ] && [ "${OUT_DIR%/}" != "$OUT_DIR" ]; do
        OUT_DIR="${OUT_DIR%/}"
    done
    check_safe_target_path "$OUT_DIR" "--out-dir"
    STAGE_DIR="$OUT_DIR"
else
    TMP_STAGE="$(mktemp -d "${TMPDIR:-/tmp}/mzd-usb-zip-stage.XXXXXX")"
    STAGE_DIR="$TMP_STAGE"
fi

if [ -n "$ZIP_OUT" ]; then
    case "$ZIP_OUT" in
        */)
            echo "ERROR: --zip must be a file path, not a directory: $ZIP_OUT" >&2
            exit 1
            ;;
    esac
    check_safe_target_path "$ZIP_OUT" "--zip"
    if [ -d "$ZIP_OUT" ] || [ -L "$ZIP_OUT" ]; then
        echo "ERROR: Refusing directory or symlink at --zip target: $ZIP_OUT" >&2
        exit 1
    fi
    if ! command -v python3 >/dev/null 2>&1; then
        echo "ERROR: python3 is required for deterministic --zip archive creation" >&2
        exit 1
    fi
fi

# Refuse any pre-existing symlink at destination subdir or output files (P1-3)
refuse_symlink_target() {
    if [ -L "$1" ]; then
        echo "ERROR: Refusing to follow pre-existing symlink at output path: $1" >&2
        exit 1
    fi
}
refuse_symlink_target "$STAGE_DIR/mzd-bootstrap"
refuse_symlink_target "$STAGE_DIR/mzd-bootstrap/run.sh"
refuse_symlink_target "$STAGE_DIR/mzd-bootstrap/mzd-bootstrap.sh"
refuse_symlink_target "$STAGE_DIR/mzd-bootstrap/mzd-bootstrap-hook.sh"
refuse_symlink_target "$STAGE_DIR/mzd-bootstrap/mzd-oem-prompt.sh"
refuse_symlink_target "$STAGE_DIR/mzd-bootstrap/mzd-oem-prompt.js"
refuse_symlink_target "$STAGE_DIR/mzd-bootstrap/SHA256SUMS"
refuse_symlink_target "$STAGE_DIR/jci-autoupdate"
refuse_symlink_target "$STAGE_DIR/$V74_UP_TRIGGER"
refuse_symlink_target "$STAGE_DIR/tweaks.sh"
refuse_symlink_target "$STAGE_DIR/LICENSE-MIT-Kenatia.txt"
refuse_symlink_target "$STAGE_DIR/README.txt"
refuse_symlink_target "$STAGE_DIR/UNINSTALL_MZD_BOOTSTRAP"

if [ -d "$STAGE_DIR/jci-autoupdate" ] || [ -d "$STAGE_DIR/$V74_UP_TRIGGER" ] \
    || [ -d "$STAGE_DIR/tweaks.sh" ] || [ -d "$STAGE_DIR/mzd-bootstrap/run.sh" ] \
    || [ -d "$STAGE_DIR/LICENSE-MIT-Kenatia.txt" ] || [ -d "$STAGE_DIR/README.txt" ] \
    || [ -d "$STAGE_DIR/UNINSTALL_MZD_BOOTSTRAP" ]; then
    echo "ERROR: Unexpected directory colliding with USB bootstrapper output file in $STAGE_DIR" >&2
    exit 1
fi
if [ -e "$STAGE_DIR/mzd-bootstrap" ] && [ ! -d "$STAGE_DIR/mzd-bootstrap" ]; then
    echo "ERROR: Existing non-directory collides with $STAGE_DIR/mzd-bootstrap" >&2
    exit 1
fi

mkdir -p "$STAGE_DIR/mzd-bootstrap"

sha256_file() {
    f="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$f" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$f" | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$f" | awk '{print $NF}'
    elif command -v python3 >/dev/null 2>&1; then
        python3 -B - "$f" << 'PYEOF'
import hashlib, sys
print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())
PYEOF
    else
        echo "ERROR: No SHA-256 tool found (need sha256sum, shasum, openssl, or python3)" >&2
        exit 1
    fi
}

cp -f "$BOOTSTRAP_CLI" "$STAGE_DIR/mzd-bootstrap/mzd-bootstrap.sh"
cp -f "$BOOTSTRAP_HOOK" "$STAGE_DIR/mzd-bootstrap/mzd-bootstrap-hook.sh"
cp -f "$OEM_PROMPT_SH" "$STAGE_DIR/mzd-bootstrap/mzd-oem-prompt.sh"
cp -f "$OEM_PROMPT_JS" "$STAGE_DIR/mzd-bootstrap/mzd-oem-prompt.js"
cp -f "$KENATIA_LICENSE" "$STAGE_DIR/LICENSE-MIT-Kenatia.txt"
chmod 755 "$STAGE_DIR/mzd-bootstrap/mzd-bootstrap.sh" \
          "$STAGE_DIR/mzd-bootstrap/mzd-bootstrap-hook.sh" \
          "$STAGE_DIR/mzd-bootstrap/mzd-oem-prompt.sh"
chmod 644 "$STAGE_DIR/mzd-bootstrap/mzd-oem-prompt.js" \
          "$STAGE_DIR/LICENSE-MIT-Kenatia.txt"

HASH_CLI=$(sha256_file "$STAGE_DIR/mzd-bootstrap/mzd-bootstrap.sh")
HASH_HOOK=$(sha256_file "$STAGE_DIR/mzd-bootstrap/mzd-bootstrap-hook.sh")
HASH_OEM_SH=$(sha256_file "$STAGE_DIR/mzd-bootstrap/mzd-oem-prompt.sh")
HASH_OEM_JS=$(sha256_file "$STAGE_DIR/mzd-bootstrap/mzd-oem-prompt.js")
cat > "$STAGE_DIR/mzd-bootstrap/SHA256SUMS" << EOF
${HASH_CLI}  mzd-bootstrap.sh
${HASH_HOOK}  mzd-bootstrap-hook.sh
${HASH_OEM_SH}  mzd-oem-prompt.sh
${HASH_OEM_JS}  mzd-oem-prompt.js
EOF

# 1. Zero-serial 74.00.324A+ jci-autoupdate trigger files (MIT-licensed Kenatia mechanism)
: > "$STAGE_DIR/jci-autoupdate"
: > "$STAGE_DIR/$V74_UP_TRIGGER"
chmod 644 "$STAGE_DIR/jci-autoupdate" "$STAGE_DIR/$V74_UP_TRIGGER"

# 2. Hardened zero-serial 74.00.324A+ USB entry point (`mzd-bootstrap/run.sh`)
cat > "$STAGE_DIR/mzd-bootstrap/run.sh" << 'RUN_EOF'
#!/bin/sh
# mzd-boot — Zero-Serial 74.00.324A+ OS-Agnostic FAT32 USB Bootstrap Entry Point
#
# Invoked automatically by stock Mazda Connect 74.00.324A+ via the MIT-licensed Kenatia
# `jci-autoupdate` + 0-byte `.up` trigger (strict N=1 USB partition match).
# Also supports `--root <DIR>` (or `MZD_USB_ROOT_DIR`), `--no-remount`, and `--no-reboot`
# (or `MZD_USB_NO_REBOOT=1`) for offline testing.
#
# Safety & co-residency guarantees:
# - Refuses execution on non-CMU hosts (requires `/jci/scripts/stage_1.sh` & `/jci/version.ini`).
# - On real CMU (`/`), requires UID 0 and removable `/tmp/mnt/sd[a-d]1/mzd-bootstrap` path.
# - Atomic single-instance lock + per-boot double-trigger suppression (safe if USB stays plugged in).
# - TOCTOU-free staging into 0700 RAM `/tmp` followed by fail-closed SHA256SUMS verification
#   (supports both `sha256sum` and stock 74.00.324A `openssl dgst -sha256`).
# - 100% side-by-side compatible with Open Connect (defers cleanly without modifying Open Connect
#   when Open Connect already dispatches `mzd-carrier`; clean `UNINSTALL_MZD_BOOTSTRAP`).
# - Zero writes to bootloader, NOR, NAND, eMMC partitions, or OCOTP eFuses.

set -eu

LC_ALL=C
export LC_ALL
umask 077

BOOTSTRAP_DIR="$(cd "$(dirname "$0")" && pwd -P)"
USB_DIR="$(dirname "$BOOTSTRAP_DIR")"
ROOT_DIR="${MZD_USB_ROOT_DIR:-/}"
USE_ROOT=0
NO_REMOUNT=0
NO_REBOOT="${MZD_USB_NO_REBOOT:-0}"
NO_PROMPT=0
PROMPT_FOREGROUND=0

if [ "$ROOT_DIR" != "/" ]; then
    USE_ROOT=1
    NO_REMOUNT=1
fi

while [ $# -gt 0 ]; do
    case "$1" in
        --root)
            [ $# -ge 2 ] || { echo "ERROR: --root requires a path" >&2; exit 2; }
            ROOT_DIR="$2"
            USE_ROOT=1
            NO_REMOUNT=1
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
        --no-prompt|--non-interactive)
            NO_PROMPT=1
            shift
            ;;
        --foreground)
            PROMPT_FOREGROUND=1
            shift
            ;;
        *)
            shift
            ;;
    esac
done

# Lock down PATH & system binaries strictly on live CMU (`/`), while allowing isolated
# mock hooks ONLY in offline `--root` tests (zero env-injection surface on live CMU).
if [ "$USE_ROOT" -eq 0 ]; then
    PATH="/sbin:/bin:/usr/sbin:/usr/bin"
    export PATH
    JCI_DIALOG_BIN="/jci/tools/jci-dialog"
    BOOT_STATE_FILE="/tmp/.mzd-boot-state"
    REBOOT_SLEEP_S=2
    REBOOT_CMD=""
    PROMPT_MODE="auto"
else
    JCI_DIALOG_BIN="${MZD_USB_JCI_DIALOG:-}"
    BOOT_STATE_FILE="${MZD_USB_BOOT_STATE_FILE:-${ROOT_DIR%/}/tmp/.mzd-boot-state}"
    REBOOT_SLEEP_S="${MZD_USB_REBOOT_SLEEP_S:-0}"
    REBOOT_CMD="${MZD_USB_REBOOT_CMD:-}"
    PROMPT_MODE="${MZD_USB_PROMPT_MODE:-auto}"
    if [ "${MZD_USB_PROMPT_FOREGROUND:-0}" = "1" ]; then
        PROMPT_FOREGROUND=1
    fi
fi
case "$REBOOT_SLEEP_S" in
    ""|*[!0-9]*) REBOOT_SLEEP_S=0 ;;
esac

ROOT_PREFIX="${ROOT_DIR%/}"
LOG_FILE="${USB_DIR}/mzd-bootstrap-install.log"
BOOTSTRAP_CLI="${BOOTSTRAP_DIR}/mzd-bootstrap.sh"
BOOTSTRAP_HOOK="${BOOTSTRAP_DIR}/mzd-bootstrap-hook.sh"
OEM_PROMPT_SH="${BOOTSTRAP_DIR}/mzd-oem-prompt.sh"
OEM_PROMPT_JS="${BOOTSTRAP_DIR}/mzd-oem-prompt.js"
SUMS_FILE="${BOOTSTRAP_DIR}/SHA256SUMS"
LOCK_DIR="${MZD_USB_LOCK_DIR:-/tmp/.mzd-usb-bootstrap.lock}"
LOCK_ACQUIRED=0
RUN_TMP=""
RAM_LOG=""

# BusyBox 1.19.2 `/usr/bin/printf ... >/dev/null` on Stock 74.00.324A returns exit code 1!
# Always persist to `$RAM_LOG` FIRST and guard stdout with `|| true` so `set -e` never aborts.
log_msg() {
    if [ -n "$RAM_LOG" ] && [ ! -L "$RAM_LOG" ]; then
        printf '%s\n' "$1" >> "$RAM_LOG" 2>/dev/null || true
    fi
    printf '%s\n' "$1" || true
}

# Flush buffered RAM log to USB stick. On Stock 74.00.324A, FAT32 USB drives automount
# read-only (`/tmp/mnt/sd[a-d]1`, `ro,noatime`), so briefly remount rw -> flush -> sync -> ro
# strictly on verified `/tmp/mnt/sd[a-d]1` when USE_ROOT=0 && NO_REMOUNT=0.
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
}

notify_cmu() {
    msg="$1"
    [ -n "$JCI_DIALOG_BIN" ] && [ -x "$JCI_DIALOG_BIN" ] && [ ! -L "$JCI_DIALOG_BIN" ] || return 0
    if [ "$USE_ROOT" -eq 0 ]; then
        killall jci-dialog >/dev/null 2>&1 || true
        if [ ! -L /tmp/mzd-jci-dialog.log ] && [ ! -d /tmp/mzd-jci-dialog.log ]; then
            XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}" \
                "$JCI_DIALOG_BIN" --info --title="mzd-boot" --text="$msg" --no-cancel </dev/null >/tmp/mzd-jci-dialog.log 2>&1 &
        else
            XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}" \
                "$JCI_DIALOG_BIN" --info --title="mzd-boot" --text="$msg" --no-cancel </dev/null >&2 &
        fi
    else
        XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}" \
            "$JCI_DIALOG_BIN" --info --title="mzd-boot" --text="$msg" --no-cancel </dev/null >/dev/null 2>&1 || true
    fi
}

has_live_cd_payloads() {
    [ -f "${USB_DIR}/cmu-boot.toml" ] && [ ! -L "${USB_DIR}/cmu-boot.toml" ] \
        && { { [ -f "${USB_DIR}/mzd-carrier" ] && [ ! -L "${USB_DIR}/mzd-carrier" ]; } \
             || { [ -f "${USB_DIR}/greenlight-boot" ] && [ ! -L "${USB_DIR}/greenlight-boot" ]; }; }
}

has_unfinished_recovery_journal() {
    rj="${USB_DIR}/MZD_RECOVERY/journal.toml"
    [ -f "$rj" ] && [ ! -L "$rj" ] || return 1
    rj_sz=$(wc -c < "$rj" 2>/dev/null | tr -d ' \t\r\n')
    case "$rj_sz" in
        ""|*[!0-9]*) return 1 ;;
    esac
    [ "$rj_sz" -gt 0 ] && [ "$rj_sz" -le 16384 ] || return 1
    awk '
        /^[[:space:]]*#/ { next }
        /^[[:space:]]*stage[[:space:]]*=[[:space:]]*"/ {
            s = $0
            sub(/^[[:space:]]*stage[[:space:]]*=[[:space:]]*"/, "", s)
            sub(/".*/, "", s)
            if (s ~ /^(install|uninstall)_[a-z0-9_]+$/) found = 1
            exit
        }
        END { exit(found ? 0 : 1) }
    ' "$rj" 2>/dev/null
}

is_fresh_install_output() {
    case "$1" in
        *MZD_BOOTSTRAP_INSTALLED*|*MZD_BOOTSTRAP_UPGRADED*|*MZD_BOOTSTRAP_REPAIRED*)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

is_already_installed_output() {
    case "$1" in
        *ALREADY_INSTALLED*)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

boot_state_absent() {
    [ ! -f "$BOOT_STATE_FILE" ] && [ ! -L "$BOOT_STATE_FILE" ]
}

do_cmu_reboot() {
    if [ "$USE_ROOT" -eq 0 ]; then
        sync 2>/dev/null || true
        reboot 2>/dev/null || resetboard 2>/dev/null || true
    elif [ -n "$REBOOT_CMD" ] && [ -x "$REBOOT_CMD" ] && [ ! -L "$REBOOT_CMD" ]; then
        "$REBOOT_CMD" >/dev/null 2>&1 || true
    fi
}

cleanup_run() {
    trap '' EXIT TERM INT HUP
    flush_usb_log
    if [ -n "$RAM_LOG" ]; then
        rm -f "$RAM_LOG" 2>/dev/null || true
        RAM_LOG=""
    fi
    [ -n "$RUN_TMP" ] && rm -rf "$RUN_TMP" 2>/dev/null || true
    RUN_TMP=""
    if [ "$LOCK_ACQUIRED" -eq 1 ]; then
        rmdir "$LOCK_DIR" 2>/dev/null || true
        LOCK_ACQUIRED=0
    fi
}
trap cleanup_run EXIT TERM INT HUP

# Atomic single-instance guard (POSIX `mkdir` — works on every BusyBox without flock)
if ! mkdir "$LOCK_DIR" 2>/dev/null; then
    exit 0
fi
LOCK_ACQUIRED=1

# Determine install vs uninstall action (accepts neutral UNINSTALL_MZD_BOOTSTRAP and legacy marker)
ACTION="install"
if { [ -f "${USB_DIR}/UNINSTALL_MZD_BOOTSTRAP" ] && [ ! -L "${USB_DIR}/UNINSTALL_MZD_BOOTSTRAP" ]; } \
    || { [ -f "${USB_DIR}/UNINSTALL_GREENLIGHT_BOOTSTRAP" ] && [ ! -L "${USB_DIR}/UNINSTALL_GREENLIGHT_BOOTSTRAP" ]; }; then
    ACTION="uninstall"
fi

# Per-boot double-trigger suppression (prevents jci-autoupdate re-scans while USB remains plugged in)
STAMP_FILE="${MZD_USB_RUN_STAMP:-}"
if [ -z "$STAMP_FILE" ] && [ "$USE_ROOT" -eq 0 ]; then
    STAMP_FILE="/tmp/.mzd-usb-bootstrap.${ACTION}.done"
fi
if [ -n "$STAMP_FILE" ] && [ -f "$STAMP_FILE" ] && [ ! -L "$STAMP_FILE" ]; then
    exit 0
fi

# Initialize private 0600 RAM log inside the atomic 0700 LOCK_DIR only after double-trigger check passes
RAM_LOG="${LOCK_DIR}/run.log"
: > "$RAM_LOG" 2>/dev/null || RAM_LOG=""

log_msg "=== mzd-boot Zero-Serial USB Bootstrapper (jci-autoupdate) ==="

# 1. On real CMU (`/`), enforce root UID 0 and removable `/tmp/mnt/sd[a-d]1/mzd-bootstrap` path
if [ "$USE_ROOT" -eq 0 ]; then
    if [ "$(id -u)" != "0" ]; then
        log_msg "ABORT: Requires root UID 0 on live CMU"
        exit 1
    fi
    case "$BOOTSTRAP_DIR" in
        /tmp/mnt/sd[a-d]1/mzd-bootstrap) ;;
        *)
            log_msg "ABORT: Refusing execution outside /tmp/mnt/sd[a-d]1/mzd-bootstrap ($BOOTSTRAP_DIR)"
            exit 1
            ;;
    esac
fi

# 2. Refuse execution outside a verified Mazda Connect CMU rootfs
if [ ! -f "${ROOT_PREFIX}/jci/scripts/stage_1.sh" ] || [ -L "${ROOT_PREFIX}/jci/scripts/stage_1.sh" ]; then
    log_msg "ABORT: Not a Mazda Connect CMU rootfs (missing ${ROOT_PREFIX}/jci/scripts/stage_1.sh)"
    exit 1
fi
if [ ! -f "${ROOT_PREFIX}/jci/version.ini" ] || [ -L "${ROOT_PREFIX}/jci/version.ini" ]; then
    log_msg "ABORT: Missing ${ROOT_PREFIX}/jci/version.ini (refusing to run on unknown host)"
    exit 1
fi

FW_VER=$(awk -F= '
    /^[[:space:]]*(JCI_SW_VER|JCI_SWI_VERSION)[[:space:]]*=/ {
        v = $2
        gsub(/[[:space:]"\r]/, "", v)
        if (v != "") { print v; exit }
    }
' "${ROOT_PREFIX}/jci/version.ini" 2>/dev/null || true)
[ -n "$FW_VER" ] || FW_VER="unknown"
log_msg "DETECTED_FIRMWARE: $FW_VER"

if [ ! -f "$BOOTSTRAP_CLI" ] || [ -L "$BOOTSTRAP_CLI" ] \
    || [ ! -f "$BOOTSTRAP_HOOK" ] || [ -L "$BOOTSTRAP_HOOK" ] \
    || [ ! -f "$SUMS_FILE" ] || [ -L "$SUMS_FILE" ]; then
    log_msg "ABORT: Missing or symlinked mzd-bootstrap scripts or SHA256SUMS in $BOOTSTRAP_DIR"
    exit 1
fi

SUMS_SZ=$(wc -c < "$SUMS_FILE" 2>/dev/null | tr -d ' \t\r\n')
case "$SUMS_SZ" in
    ""|*[!0-9]*) log_msg "ABORT: Unreadable SHA256SUMS size"; exit 1 ;;
esac
if [ "$SUMS_SZ" -le 0 ] || [ "$SUMS_SZ" -gt 65536 ]; then
    log_msg "ABORT: Invalid SHA256SUMS size ($SUMS_SZ bytes)"
    exit 1
fi

# 3. Copy payloads into 0700 RAM temp dir FIRST (FAT32 USB may be noexec; closes TOCTOU!)
RUN_TMP="${TMPDIR:-/tmp}/mzd-usb-run.$$"
rm -rf "$RUN_TMP" 2>/dev/null || true
mkdir -p "$RUN_TMP"
chmod 700 "$RUN_TMP"
cp -f "$SUMS_FILE" "$RUN_TMP/SHA256SUMS"
cp -f "$BOOTSTRAP_CLI" "$RUN_TMP/mzd-bootstrap.sh"
cp -f "$BOOTSTRAP_HOOK" "$RUN_TMP/mzd-bootstrap-hook.sh"
if [ -f "$OEM_PROMPT_SH" ] && [ ! -L "$OEM_PROMPT_SH" ]; then
    cp -f "$OEM_PROMPT_SH" "$RUN_TMP/mzd-oem-prompt.sh"
fi
if [ -f "$OEM_PROMPT_JS" ] && [ ! -L "$OEM_PROMPT_JS" ]; then
    cp -f "$OEM_PROMPT_JS" "$RUN_TMP/mzd-oem-prompt.js"
fi

# 4. Fail-closed SHA-256 verification on the staged RAM copies (supports sha256sum, openssl, shasum)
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

SEEN_CLI=0
SEEN_HOOK=0
SEEN_OEM_SH=0
SEEN_OEM_JS=0
while IFS= read -r line || [ -n "$line" ]; do
    [ -n "$line" ] || continue
    exp_hash=$(printf '%s\n' "$line" | awk '{print $1}')
    fname=$(printf '%s\n' "$line" | awk '{print $2}')
    extra=$(printf '%s\n' "$line" | awk '{print $3}')
    if [ -n "$extra" ] || [ "${#exp_hash}" -ne 64 ]; then
        log_msg "ABORT: Malformed SHA256SUMS entry"
        exit 1
    fi
    case "$exp_hash" in
        *[!0-9a-f]*) log_msg "ABORT: Invalid hex digest in SHA256SUMS"; exit 1 ;;
    esac
    case "$fname" in
        mzd-bootstrap.sh) SEEN_CLI=$((SEEN_CLI + 1)) ;;
        mzd-bootstrap-hook.sh) SEEN_HOOK=$((SEEN_HOOK + 1)) ;;
        mzd-oem-prompt.sh) SEEN_OEM_SH=$((SEEN_OEM_SH + 1)) ;;
        mzd-oem-prompt.js) SEEN_OEM_JS=$((SEEN_OEM_JS + 1)) ;;
        *) log_msg "ABORT: Unexpected filename in SHA256SUMS: $fname"; exit 1 ;;
    esac
    if [ ! -f "$RUN_TMP/$fname" ] || [ -L "$RUN_TMP/$fname" ]; then
        log_msg "ABORT: Missing staged payload for SHA256SUMS entry: $fname"
        exit 1
    fi
    if ! got_hash=$(compute_sha256 "$RUN_TMP/$fname"); then
        log_msg "ABORT: No SHA-256 verifier (sha256sum/openssl/shasum) available; failing closed"
        exit 1
    fi
    if [ "$got_hash" != "$exp_hash" ]; then
        log_msg "ABORT: SHA-256 mismatch for $fname (expected=$exp_hash got=$got_hash)"
        exit 1
    fi
done < "$RUN_TMP/SHA256SUMS"

if [ "$SEEN_CLI" -ne 1 ] || [ "$SEEN_HOOK" -ne 1 ]; then
    log_msg "ABORT: SHA256SUMS missing required mzd-bootstrap scripts"
    exit 1
fi
if [ "$SEEN_OEM_SH" -gt 1 ] || [ "$SEEN_OEM_JS" -gt 1 ] || [ "$SEEN_OEM_SH" -ne "$SEEN_OEM_JS" ]; then
    log_msg "ABORT: SHA256SUMS inconsistent OEM prompt entries"
    exit 1
fi
log_msg "SHA256_VERIFY: PASS"

chmod 700 "$RUN_TMP/mzd-bootstrap.sh" "$RUN_TMP/mzd-bootstrap-hook.sh"
if [ "$SEEN_OEM_SH" -eq 1 ]; then
    chmod 700 "$RUN_TMP/mzd-oem-prompt.sh"
    chmod 600 "$RUN_TMP/mzd-oem-prompt.js"
fi
log_msg "ACTION: $ACTION"

# 4b. Phase 4 Stock Mazda Native OEM Opera 3-Button Prompt (`Cancel` · `Try` · `Install`)
#     Activates on verified OS USB sticks (`cmu-boot.toml` + carrier) when Opera DBus is
#     available (always on Stock 74.00.324A live CMU, or in offline `--root` tests when
#     `MZD_USB_PROMPT_MODE=oem` or `${ROOT_PREFIX}/tmp/dbus_hmi_socket` is present).
#     Detaches cleanly via `/usr/bin/setsid` so `jci-autoupdate` (`L_jciUpdateS`) returns
#     immediately without blocking future USB events!
should_launch_oem_prompt() {
    [ "$ACTION" = "install" ] || return 1
    [ "$NO_PROMPT" -eq 0 ] || return 1
    [ "$SEEN_OEM_SH" -eq 1 ] && [ "$SEEN_OEM_JS" -eq 1 ] || return 1
    if ! has_live_cd_payloads && ! has_unfinished_recovery_journal; then
        return 1
    fi
    if [ "$PROMPT_MODE" = "none" ]; then
        return 1
    fi
    if [ "$USE_ROOT" -eq 0 ]; then
        [ -x /usr/bin/dbus-send ] && [ ! -L /usr/bin/dbus-send ] && return 0
        return 1
    fi
    if [ "$PROMPT_MODE" = "oem" ] || [ -e "${ROOT_PREFIX}/tmp/dbus_hmi_socket" ]; then
        return 0
    fi
    return 1
}

if should_launch_oem_prompt; then
    set -- "$RUN_TMP/mzd-oem-prompt.sh" \
        --usb-dir "$USB_DIR" \
        --work-dir "$RUN_TMP" \
        --lock-dir "$LOCK_DIR" \
        --bootstrap-cli "$RUN_TMP/mzd-bootstrap.sh" \
        --bootstrap-hook "$RUN_TMP/mzd-bootstrap-hook.sh" \
        --prompt-js "$RUN_TMP/mzd-oem-prompt.js"
    [ -n "$STAMP_FILE" ] && set -- "$@" --stamp-file "$STAMP_FILE"
    [ "$USE_ROOT" -eq 1 ] && set -- "$@" --root "$ROOT_DIR"
    [ "$NO_REMOUNT" -eq 1 ] && set -- "$@" --no-remount
    [ "$NO_REBOOT" -eq 1 ] && set -- "$@" --no-reboot

    if [ "$PROMPT_FOREGROUND" -eq 1 ]; then
        log_msg "OEM_PROMPT_LAUNCH: mode=foreground"
        flush_usb_log
        if [ -n "$RAM_LOG" ]; then
            rm -f "$RAM_LOG" 2>/dev/null || true
            RAM_LOG=""
        fi
        # Child owns RUN_TMP and LOCK_DIR cleanup cleanly.
        RUN_TMP=""
        LOCK_ACQUIRED=0
        sh "$@"
        exit $?
    fi

    log_msg "OEM_PROMPT_LAUNCH: mode=detached_setsid"
    flush_usb_log
    if [ -n "$RAM_LOG" ]; then
        rm -f "$RAM_LOG" 2>/dev/null || true
        RAM_LOG=""
    fi
    # Redirect detached child to a regular 0600 file inside $RUN_TMP (NOT >/dev/null, where
    # Stock BusyBox 1.19.2 `printf` returns rc=1!) and hand off RUN_TMP & LOCK_DIR ownership.
    DETACHED_OUT="${RUN_TMP}/detached.out"
    ( umask 077 && : > "$DETACHED_OUT" ) 2>/dev/null || true
    RUN_TMP=""
    LOCK_ACQUIRED=0
    trap - EXIT
    trap ':' HUP INT TERM
    if command -v setsid >/dev/null 2>&1; then
        setsid sh "$@" </dev/null >"$DETACHED_OUT" 2>&1 &
    else
        sh "$@" </dev/null >"$DETACHED_OUT" 2>&1 &
    fi
    exit 0
fi

# 5. Execute reversible installer / uninstaller + strict post-install verify
run_bootstrap() {
    subcmd="$1"
    set -- "$RUN_TMP/mzd-bootstrap.sh" "$subcmd"
    [ "$subcmd" = "install" ] && set -- "$@" --upgrade-legacy
    [ "$USE_ROOT" -eq 1 ] && set -- "$@" --root "$ROOT_DIR"
    [ "$NO_REMOUNT" -eq 1 ] && set -- "$@" --no-remount
    sh "$@" 2>&1
}

if OUT=$(run_bootstrap "$ACTION"); then
    log_msg "$OUT"
    SHOULD_REBOOT=0
    if [ "$ACTION" = "install" ]; then
        if VERIFY_OUT=$(run_bootstrap verify); then
            log_msg "$VERIFY_OUT"
            if has_live_cd_payloads; then
                if is_fresh_install_output "$OUT"; then
                    if boot_state_absent && [ "$NO_REBOOT" != "1" ]; then
                        SHOULD_REBOOT=1
                    else
                        if ! boot_state_absent; then
                            log_msg "AUTO_REBOOT_SKIPPED: boot_state_present"
                        else
                            log_msg "AUTO_REBOOT_SKIPPED: no_reboot_flag"
                        fi
                        notify_cmu "mzd-boot is ready. Hold Back+Nav+Mute for 10s, or restart after 60s off, to boot."
                    fi
                elif is_already_installed_output "$OUT"; then
                    if boot_state_absent; then
                        notify_cmu "mzd-boot is ready. Hold Back+Nav+Mute for 10s, or restart after 60s off, to boot."
                    else
                        log_msg "NOTIFY_SKIPPED: already_installed and boot_state_present"
                    fi
                else
                    if boot_state_absent; then
                        notify_cmu "mzd-boot is ready. Hold Back+Nav+Mute for 10s, or restart after 60s off, to boot."
                    fi
                fi
            else
                if boot_state_absent; then
                    notify_cmu "mzd-boot installed! Unplug USB, insert your mzd-boot SD/USB drive & restart after 60s off."
                fi
            fi
        else
            VRC=$?
            log_msg "$VERIFY_OUT"
            log_msg "USB_BOOTSTRAP_DONE: action=install status=verify_failed rc=$VRC"
            sync
            exit "$VRC"
        fi
    else
        notify_cmu "mzd-boot uninstalled. Stock Mazda Connect restored."
    fi
    if [ -n "$STAMP_FILE" ] && [ ! -L "$STAMP_FILE" ]; then
        printf '%s\n' "$ACTION" > "$STAMP_FILE" 2>/dev/null || true
    fi
    if [ "$SHOULD_REBOOT" -eq 1 ]; then
        log_msg "AUTO_REBOOT: fresh_install=1 live_cd=1 -> rebooting into mzd-boot OS"
        log_msg "USB_BOOTSTRAP_DONE: action=$ACTION status=ok"
        notify_cmu "mzd-boot installed! Rebooting..."
        flush_usb_log
        if [ -n "$RAM_LOG" ]; then
            rm -f "$RAM_LOG" 2>/dev/null || true
            RAM_LOG=""
        fi
        if [ "$REBOOT_SLEEP_S" -gt 0 ] && command -v sleep >/dev/null 2>&1; then
            sleep "$REBOOT_SLEEP_S"
        fi
        sync 2>/dev/null || true
        do_cmu_reboot
        exit 0
    fi
    sync
    log_msg "USB_BOOTSTRAP_DONE: action=$ACTION status=ok"
    exit 0
else
    RC=$?
    log_msg "$OUT"
    log_msg "USB_BOOTSTRAP_DONE: action=$ACTION status=error rc=$RC"
    sync
    exit "$RC"
fi
RUN_EOF
chmod 755 "$STAGE_DIR/mzd-bootstrap/run.sh"
sh -n "$STAGE_DIR/mzd-bootstrap/run.sh"

# 3. Pre-59.00.502 native USB autorun entry point (`tweaks.sh`)
cat > "$STAGE_DIR/tweaks.sh" << 'TWEAKS_EOF'
#!/bin/sh
# mzd-boot — Pre-59.00.502 Plug-and-Play USB Bootstrapper
#
# Automatically invoked by stock Mazda Connect Gen-1 firmware < 59.00.502 when placed on
# the root of a FAT32 USB flash drive. Supports `--root <DIR>` for host offline testing.
#
# Safety guarantees:
# - Refuses to execute on non-CMU systems (requires `/jci/scripts/stage_1.sh` and `/jci/version.ini`).
# - Stages payloads into 0700 RAM `/tmp` and verifies SHA256SUMS fail-closed (`sha256sum`, `openssl`,
#   or `shasum`) before running installer.
# - 100% side-by-side compatible with Open Connect (defers cleanly if Open Connect already
#   dispatches `mzd-carrier`; never clobbers Open Connect or Mazda AIO).
# - Zero writes to bootloader, NOR, NAND, eMMC partitions, or OCOTP eFuses.

set -eu

USB_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT_DIR="/"
USE_ROOT=0
NO_REMOUNT=0

while [ $# -gt 0 ]; do
    case "$1" in
        --root)
            [ $# -ge 2 ] || { echo "ERROR: --root requires a path" >&2; exit 2; }
            ROOT_DIR="$2"
            USE_ROOT=1
            shift 2
            ;;
        --no-remount)
            NO_REMOUNT=1
            shift
            ;;
        *)
            shift
            ;;
    esac
done

ROOT_PREFIX="${ROOT_DIR%/}"
LOG_FILE="${USB_DIR}/mzd-bootstrap-install.log"
BOOTSTRAP_DIR="${USB_DIR}/mzd-bootstrap"
BOOTSTRAP_CLI="${BOOTSTRAP_DIR}/mzd-bootstrap.sh"
BOOTSTRAP_HOOK="${BOOTSTRAP_DIR}/mzd-bootstrap-hook.sh"
SUMS_FILE="${BOOTSTRAP_DIR}/SHA256SUMS"

log_msg() {
    if [ ! -L "$LOG_FILE" ] && [ ! -d "$LOG_FILE" ]; then
        printf '%s\n' "$1" >> "$LOG_FILE" 2>/dev/null || true
    fi
    printf '%s\n' "$1" || true
}

notify_cmu() {
    msg="$1"
    if [ "$ROOT_DIR" = "/" ] && [ -x /jci/tools/jci-dialog ] && [ ! -L /jci/tools/jci-dialog ]; then
        killall jci-dialog >/dev/null 2>&1 || true
        if [ ! -L /tmp/mzd-jci-dialog.log ] && [ ! -d /tmp/mzd-jci-dialog.log ]; then
            XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}" \
                /jci/tools/jci-dialog --info --title="mzd-boot" --text="$msg" --no-cancel </dev/null >/tmp/mzd-jci-dialog.log 2>&1 &
        else
            XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}" \
                /jci/tools/jci-dialog --info --title="mzd-boot" --text="$msg" --no-cancel </dev/null >&2 &
        fi
    fi
}

log_msg "=== mzd-boot Pre-59.00.502 USB Bootstrapper ==="

# 1. Refuse execution outside a verified Mazda Connect CMU rootfs
if [ ! -f "${ROOT_PREFIX}/jci/scripts/stage_1.sh" ] || [ -L "${ROOT_PREFIX}/jci/scripts/stage_1.sh" ]; then
    log_msg "ABORT: Not a Mazda Connect CMU rootfs (missing ${ROOT_PREFIX}/jci/scripts/stage_1.sh)"
    exit 1
fi
if [ ! -f "${ROOT_PREFIX}/jci/version.ini" ] || [ -L "${ROOT_PREFIX}/jci/version.ini" ]; then
    log_msg "ABORT: Missing ${ROOT_PREFIX}/jci/version.ini (refusing to run on unknown host)"
    exit 1
fi

FW_VER=$(awk -F= '
    /^[[:space:]]*(JCI_SW_VER|JCI_SWI_VERSION)[[:space:]]*=/ {
        v = $2
        gsub(/[[:space:]"\r]/, "", v)
        if (v != "") { print v; exit }
    }
' "${ROOT_PREFIX}/jci/version.ini" 2>/dev/null || true)
[ -n "$FW_VER" ] || FW_VER="unknown"
log_msg "DETECTED_FIRMWARE: $FW_VER"

if [ ! -f "$BOOTSTRAP_CLI" ] || [ -L "$BOOTSTRAP_CLI" ] \
    || [ ! -f "$BOOTSTRAP_HOOK" ] || [ -L "$BOOTSTRAP_HOOK" ] \
    || [ ! -f "$SUMS_FILE" ] || [ -L "$SUMS_FILE" ]; then
    log_msg "ABORT: Missing or symlinked mzd-bootstrap scripts or SHA256SUMS in $BOOTSTRAP_DIR"
    exit 1
fi

# 2. Copy scripts into a 0700 tmpdir (FAT32 USB is often mounted noexec; closes TOCTOU!)
RUN_TMP="${TMPDIR:-/tmp}/mzd-usb-bootstrap.$$"
cleanup_usb() {
    rm -rf "$RUN_TMP" 2>/dev/null || true
}
trap cleanup_usb EXIT TERM INT HUP
umask 077
mkdir -p "$RUN_TMP"
cp -f "$SUMS_FILE" "$RUN_TMP/SHA256SUMS"
cp -f "$BOOTSTRAP_CLI" "$RUN_TMP/mzd-bootstrap.sh"
cp -f "$BOOTSTRAP_HOOK" "$RUN_TMP/mzd-bootstrap-hook.sh"
if [ -f "${BOOTSTRAP_DIR}/mzd-oem-prompt.sh" ] && [ ! -L "${BOOTSTRAP_DIR}/mzd-oem-prompt.sh" ]; then
    cp -f "${BOOTSTRAP_DIR}/mzd-oem-prompt.sh" "$RUN_TMP/mzd-oem-prompt.sh"
fi
if [ -f "${BOOTSTRAP_DIR}/mzd-oem-prompt.js" ] && [ ! -L "${BOOTSTRAP_DIR}/mzd-oem-prompt.js" ]; then
    cp -f "${BOOTSTRAP_DIR}/mzd-oem-prompt.js" "$RUN_TMP/mzd-oem-prompt.js"
fi

# 3. Verify payload SHA-256 checksums fail-closed on RAM copies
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

SEEN_CLI=0
SEEN_HOOK=0
while IFS= read -r line || [ -n "$line" ]; do
    [ -n "$line" ] || continue
    exp_hash=$(printf '%s\n' "$line" | awk '{print $1}')
    fname=$(printf '%s\n' "$line" | awk '{print $2}')
    extra=$(printf '%s\n' "$line" | awk '{print $3}')
    if [ -n "$extra" ] || [ "${#exp_hash}" -ne 64 ]; then
        log_msg "ABORT: Malformed SHA256SUMS entry"
        exit 1
    fi
    case "$fname" in
        mzd-bootstrap.sh) SEEN_CLI=$((SEEN_CLI + 1)) ;;
        mzd-bootstrap-hook.sh) SEEN_HOOK=$((SEEN_HOOK + 1)) ;;
        mzd-oem-prompt.sh|mzd-oem-prompt.js) ;;
        *) log_msg "ABORT: Unexpected filename in SHA256SUMS: $fname"; exit 1 ;;
    esac
    if [ ! -f "$RUN_TMP/$fname" ] || [ -L "$RUN_TMP/$fname" ]; then
        log_msg "ABORT: Missing staged payload for SHA256SUMS entry: $fname"
        exit 1
    fi
    if ! got_hash=$(compute_sha256 "$RUN_TMP/$fname"); then
        log_msg "ABORT: No SHA-256 verifier (sha256sum/openssl/shasum) available; failing closed"
        exit 1
    fi
    if [ "$got_hash" != "$exp_hash" ]; then
        log_msg "ABORT: SHA-256 mismatch for $fname"
        exit 1
    fi
done < "$RUN_TMP/SHA256SUMS"
if [ "$SEEN_CLI" -ne 1 ] || [ "$SEEN_HOOK" -ne 1 ]; then
    log_msg "ABORT: SHA256SUMS missing required scripts"
    exit 1
fi
log_msg "SHA256_VERIFY: PASS"

chmod 700 "$RUN_TMP/mzd-bootstrap.sh" "$RUN_TMP/mzd-bootstrap-hook.sh"

# 4. Run install or uninstall cleanly (zero word-splitting on paths with spaces)
ACTION="install"
if { [ -f "${USB_DIR}/UNINSTALL_MZD_BOOTSTRAP" ] && [ ! -L "${USB_DIR}/UNINSTALL_MZD_BOOTSTRAP" ]; } \
    || { [ -f "${USB_DIR}/UNINSTALL_GREENLIGHT_BOOTSTRAP" ] && [ ! -L "${USB_DIR}/UNINSTALL_GREENLIGHT_BOOTSTRAP" ]; }; then
    ACTION="uninstall"
fi
log_msg "ACTION: $ACTION"

run_bootstrap() {
    subcmd="$1"
    set -- "$RUN_TMP/mzd-bootstrap.sh" "$subcmd"
    [ "$subcmd" = "install" ] && set -- "$@" --upgrade-legacy
    [ "$USE_ROOT" -eq 1 ] && set -- "$@" --root "$ROOT_DIR"
    [ "$NO_REMOUNT" -eq 1 ] && set -- "$@" --no-remount
    sh "$@" 2>&1
}

if OUT=$(run_bootstrap "$ACTION"); then
    log_msg "$OUT"
    if [ "$ACTION" = "install" ]; then
        if VERIFY_OUT=$(run_bootstrap verify); then
            log_msg "$VERIFY_OUT"
            notify_cmu "mzd-boot installed. Remove USB, insert your mzd-boot SD/USB drive, and restart."
        else
            VRC=$?
            log_msg "$VERIFY_OUT"
            log_msg "USB_BOOTSTRAP_DONE: action=install status=verify_failed rc=$VRC"
            sync
            exit "$VRC"
        fi
    else
        notify_cmu "mzd-boot uninstalled. Stock Mazda Connect restored."
    fi
    sync
    log_msg "USB_BOOTSTRAP_DONE: action=$ACTION status=ok"
    exit 0
else
    RC=$?
    log_msg "$OUT"
    log_msg "USB_BOOTSTRAP_DONE: action=$ACTION status=error rc=$RC"
    sync
    exit "$RC"
fi
TWEAKS_EOF

chmod 755 "$STAGE_DIR/tweaks.sh"
sh -n "$STAGE_DIR/tweaks.sh"

if [ "$UNINSTALL_MODE" -eq 1 ]; then
    : > "$STAGE_DIR/UNINSTALL_MZD_BOOTSTRAP"
fi

cat > "$STAGE_DIR/README.txt" << 'README_EOF'
mzd-boot — Universal Zero-Serial FAT32 USB Bootstrapper
=======================================================

Supports BOTH bone-stock 74.00.324A+ (via MIT-licensed Kenatia `jci-autoupdate`
trigger) AND pre-59.00.502 (via `tweaks.sh`) Mazda Connect Gen-1 CMUs with ZERO
serial wires, ZERO Open Connect dependency, and 100% Open Connect co-residency.

One-Time Setup (~30 seconds):
1. Format a standard USB flash drive as FAT32 and copy ALL files in this folder
   to the root of the USB drive (including the 0-byte `jci-autoupdate` file and
   the 0-byte `$(S=...).up` trigger file — do NOT rename them!).
2. Unplug any other mzd-boot USB bootstrapper sticks from the car.
3. Turn ignition to ACC ON and wait for the Mazda Connect home screen to finish
   loading.
4. Plug this USB drive into a center-console USB port and wait ~15 seconds
   (an on-screen notification appears and `mzd-bootstrap-install.log` is
   written to the USB root). If this USB also contains Live-CD payloads
   (`cmu-boot.toml` + `mzd-carrier`), the CMU automatically reboots straight
   into your OS on fresh install.
5. For bootstrap-only USB drives: unplug the USB drive, turn ignition OFF for
   >60 seconds (or hold Back+Nav+Mute for 10s), insert your bootable SD/USB
   drive, and restart.

Pull-USB/SD-to-Stock Guarantee:
- Ejecting your bootable SD/USB drive always boots 100% stock Mazda Connect
  (or Open Connect if installed side-by-side).

One-Step Plug-and-Play Uninstall:
- Create an empty file named UNINSTALL_MZD_BOOTSTRAP on the root of this
  USB drive (or use `--uninstall-mode`) and plug it in with ACC ON. It strips
  ONLY the mzd-boot hook block (and any legacy greenlight bootstrap/carrier
  hooks) and restores byte-identical factory /jci/scripts/stage_1.sh.

Attribution:
- The `jci-autoupdate` + `.up` zero-serial 74.00.324A+ USB trigger mechanism is
  adapted from Kenatia / `mazda-cmu150-wcp-mod` (Copyright (c) 2026 Loc Le Van,
  MIT License — full text in LICENSE-MIT-Kenatia.txt).
README_EOF

if [ -n "$ZIP_OUT" ]; then
    python3 -B - "$STAGE_DIR" "$ZIP_OUT" << 'PYEOF'
import os, pathlib, stat, sys, tempfile, zipfile

stage = pathlib.Path(sys.argv[1])
zip_out = pathlib.Path(sys.argv[2])
zip_out.parent.mkdir(parents=True, exist_ok=True)

entries = []
for root, dirs, files in os.walk(stage, followlinks=False):
    dirs.sort()
    files.sort()
    rp = pathlib.Path(root)
    for d in dirs:
        p = rp / d
        st = os.lstat(p)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            raise SystemExit(f"ERROR: refusing symlink/non-dir in zip stage: {p}")
        entries.append((p.relative_to(stage).as_posix(), p, True))
    for f in files:
        p = rp / f
        st = os.lstat(p)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
            raise SystemExit(f"ERROR: refusing symlink/non-file in zip stage: {p}")
        entries.append((p.relative_to(stage).as_posix(), p, False))
entries.sort(key=lambda item: item[0])

fixed_date = (2026, 1, 1, 0, 0, 0)
fd, tmp_name = tempfile.mkstemp(prefix=f".{zip_out.name}.", suffix=".tmp", dir=str(zip_out.parent))
tmp_path = pathlib.Path(tmp_name)
try:
    os.fchmod(fd, 0o644)
    with os.fdopen(fd, "wb") as raw_f:
        fd = -1
        with zipfile.ZipFile(raw_f, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
            for rel, full, is_dir in entries:
                if is_dir:
                    zi = zipfile.ZipInfo(filename=f"{rel}/", date_time=fixed_date)
                    zi.create_system = 3
                    zi.external_attr = (stat.S_IFDIR | 0o755) << 16
                    zf.writestr(zi, b"")
                else:
                    perm = 0o755 if (os.lstat(full).st_mode & 0o100) else 0o644
                    zi = zipfile.ZipInfo(filename=rel, date_time=fixed_date)
                    zi.create_system = 3
                    zi.external_attr = (stat.S_IFREG | perm) << 16
                    zf.writestr(zi, full.read_bytes())
        raw_f.flush()
        os.fsync(raw_f.fileno())
    os.replace(tmp_path, zip_out)
    dfd = os.open(zip_out.parent, os.O_RDONLY)
    try:
        os.fsync(dfd)
    finally:
        os.close(dfd)
except Exception:
    if fd >= 0:
        os.close(fd)
    try:
        os.unlink(tmp_path)
    except OSError:
        pass
    raise
PYEOF
fi

echo "USB_BOOTSTRAPPER_BUILT: dir=${OUT_DIR:-<zip-only>}${ZIP_OUT:+ zip=$ZIP_OUT} mode=$( [ "$UNINSTALL_MODE" -eq 1 ] && echo uninstall || echo install )"
echo "  jci-autoupdate + $(printf '%s' "$V74_UP_TRIGGER") (0-byte v74 zero-serial trigger, MIT Kenatia)"
echo "  tweaks.sh (pre-59.00.502 autorun)"
echo "  mzd-bootstrap/run.sh (v74 entry point)"
echo "  mzd-bootstrap/mzd-bootstrap.sh      (sha256=$HASH_CLI)"
echo "  mzd-bootstrap/mzd-bootstrap-hook.sh (sha256=$HASH_HOOK)"
echo "  mzd-bootstrap/mzd-oem-prompt.sh     (sha256=$HASH_OEM_SH)"
echo "  mzd-bootstrap/mzd-oem-prompt.js     (sha256=$HASH_OEM_JS)"
echo "  mzd-bootstrap/SHA256SUMS + LICENSE-MIT-Kenatia.txt + README.txt"
