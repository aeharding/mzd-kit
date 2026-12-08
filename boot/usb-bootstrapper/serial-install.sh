#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Greenlight OS — Guided One-Time Serial Installer & USB Stager for Stock v70 / v74 (#32 Track A)
#
# Provides a zero-Open-Connect-dependency path for bone-stock Mazda Connect Gen-1 v70 / v74
# CMUs where factory USB autorun is locked:
# 1. Optional `--stage-usb <DIR>`: copies `greenlight-bootstrap.sh` + `greenlight-bootstrap-hook.sh`
#    + `SHA256SUMS` cleanly onto a FAT32 USB stick (refusing symlinks and host system paths).
# 2. Prints the exact, honest, copy-pasteable 3-wire 3.3 V TTL UART (`115200 8N1`) instructions
#    and minimal CMU shell commands (install, verify, and 1-command uninstall).
# 3. Optional `--connect <TTY>`: opens a live interactive serial console (`screen` or `cu`)
#    after displaying the exact commands (never runs silent unprompted flash writes!).
#
# Usage:
#   ./scripts/bootstrap/serial-install.sh --stage-usb /Volumes/USB_STICK
#   ./scripts/bootstrap/serial-install.sh --print-only
#   ./scripts/bootstrap/serial-install.sh --connect /dev/cu.usbserial-XXXX

set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
BOOTSTRAP_CLI="${SCRIPT_DIR}/greenlight-bootstrap.sh"
BOOTSTRAP_HOOK="${SCRIPT_DIR}/greenlight-bootstrap-hook.sh"

STAGE_USB=""
SERIAL_DEV=""
PRINT_ONLY=0

usage() {
    cat << 'EOF'
Usage: serial-install.sh [--stage-usb <DIR>] [--connect <TTY>] [--print-only]

Guided one-time reversible bootstrap installer for stock Mazda Connect Gen-1 v70 / v74 CMUs
(zero Open Connect dependency; 100% side-by-side compatible if Open Connect is also installed).

Options:
  --stage-usb <DIR>  Stage greenlight-bootstrap/ + SHA256SUMS onto a FAT32 USB directory
  --connect <TTY>    After printing instructions, open an interactive 115200 8N1 console
                     on <TTY> (e.g. /dev/cu.usbserial-* on macOS or /dev/ttyUSB0 on Linux)
  --print-only       Print the guided serial install & uninstall checklist without connecting
  -h, --help         Show this help text
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --stage-usb)
            [ $# -ge 2 ] || { echo "ERROR: --stage-usb requires a directory path" >&2; exit 2; }
            STAGE_USB="$2"
            shift 2
            ;;
        --connect)
            [ $# -ge 2 ] || { echo "ERROR: --connect requires a serial device path" >&2; exit 2; }
            SERIAL_DEV="$2"
            shift 2
            ;;
        --print-only)
            PRINT_ONLY=1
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

if [ ! -f "$BOOTSTRAP_CLI" ] || [ -L "$BOOTSTRAP_CLI" ] \
    || [ ! -f "$BOOTSTRAP_HOOK" ] || [ -L "$BOOTSTRAP_HOOK" ]; then
    echo "ERROR: Missing bootstrap scripts in $SCRIPT_DIR" >&2
    exit 1
fi

sha256_file() {
    f="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$f" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$f" | awk '{print $1}'
    elif command -v python3 >/dev/null 2>&1; then
        python3 - "$f" << 'PYEOF'
import hashlib, sys
print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())
PYEOF
    else
        echo "ERROR: No SHA-256 tool found (need sha256sum, shasum, or python3)" >&2
        exit 1
    fi
}

if [ -n "$STAGE_USB" ]; then
    # P1-3: Strip trailing '/', walk ALL components checking symlinks (allowing macOS OS-root
    # /tmp and /var), canonicalize with `cd --`, and refuse protected dirs & output symlinks.
    while [ "$STAGE_USB" != "/" ] && [ "${STAGE_USB%/}" != "$STAGE_USB" ]; do
        STAGE_USB="${STAGE_USB%/}"
    done
    if [ -L "$STAGE_USB" ]; then
        echo "ERROR: Refusing symlink --stage-usb: $STAGE_USB" >&2
        exit 1
    fi
    walk="$STAGE_USB"
    while [ -n "$walk" ] && [ "$walk" != "/" ] && [ "$walk" != "." ]; do
        if [ "$walk" != "/tmp" ] && [ "$walk" != "/var" ] && [ -L "$walk" ]; then
            echo "ERROR: Refusing symlink path component ($walk) for --stage-usb: $STAGE_USB" >&2
            exit 1
        fi
        parent="$(dirname "$walk")"
        [ "$parent" = "$walk" ] && break
        walk="$parent"
    done
    probe="$STAGE_USB"
    while [ ! -e "$probe" ]; do
        parent="$(dirname "$probe")"
        [ "$parent" = "$probe" ] && break
        probe="$parent"
    done
    canon="$(cd -- "$probe" 2>/dev/null && pwd -P || echo "$probe")"
    for check in "$STAGE_USB" "$canon"; do
        case "$check" in
            /|/bin|/bin/*|/sbin|/sbin/*|/usr|/usr/*|/etc|/etc/*|/private/etc|/private/etc/*|/System|/System/*|/jci|/jci/*|/dev|/dev/*|/proc|/proc/*|/sys|/sys/*)
                echo "ERROR: Refusing protected system directory --stage-usb: $STAGE_USB (resolved: $canon)" >&2
                exit 1
                ;;
        esac
    done

    DEST="${STAGE_USB}/greenlight-bootstrap"
    for p in "$DEST" "$DEST/greenlight-bootstrap.sh" "$DEST/greenlight-bootstrap-hook.sh" "$DEST/SHA256SUMS"; do
        if [ -L "$p" ]; then
            echo "ERROR: Refusing to follow pre-existing symlink at output path: $p" >&2
            exit 1
        fi
    done
    mkdir -p "$DEST"
    cp -f "$BOOTSTRAP_CLI" "$DEST/greenlight-bootstrap.sh"
    cp -f "$BOOTSTRAP_HOOK" "$DEST/greenlight-bootstrap-hook.sh"
    chmod 755 "$DEST/greenlight-bootstrap.sh" "$DEST/greenlight-bootstrap-hook.sh"
    HASH_CLI=$(sha256_file "$DEST/greenlight-bootstrap.sh")
    HASH_HOOK=$(sha256_file "$DEST/greenlight-bootstrap-hook.sh")
    cat > "$DEST/SHA256SUMS" << EOF
${HASH_CLI}  greenlight-bootstrap.sh
${HASH_HOOK}  greenlight-bootstrap-hook.sh
EOF
    echo "SERIAL_USB_STAGED: $DEST"
    echo "  greenlight-bootstrap.sh      sha256=$HASH_CLI"
    echo "  greenlight-bootstrap-hook.sh sha256=$HASH_HOOK"
    echo "  SHA256SUMS"
    echo ""
fi

cat << 'GUIDE_EOF'
==============================================================================
Greenlight OS — Guided One-Time Serial Bootstrap Install (Stock Mazda v70/v74)
==============================================================================

Wiring (3.3 V TTL UART ONLY — NEVER connect 5 V or RS-232 +/-12 V!):
  - Adapter TX -> CMU RX (UART2 console pad)
  - Adapter RX -> CMU TX (UART2 console pad)
  - Adapter GND -> CMU GND
  - Serial settings: 115200 baud, 8N1, no hardware/software flow control

Honest Firmware Credential Note (v70 vs 74.00.324A):
  - Older stock v70 units with serial login enabled accept root shell access once
    logged in. On hardened 74.00.324A+, stock Linux locked legacy `user`/`jci`
    serial logins; owners without existing shell/SSH access either install Open
    Connect first (100% side-by-side compatible carrier — zero serial needed on
    supported 74.00.324A+ units) or use an existing shell session.

One-Time Commands on the CMU Shell (with staged FAT32 USB drive plugged in):
  1. Locate your staged bootstrap folder on USB (typically under /tmp/mnt/sda1 or /tmp/mnt/sdb1):
       BS_DIR=$(dirname "$(ls /tmp/mnt/sd*/greenlight-bootstrap/greenlight-bootstrap.sh 2>/dev/null | head -n 1)")
       echo "BS_DIR=$BS_DIR"

  2. Verify SHA-256 checksums and copy to a 0700 tmpdir (FAT32 may be noexec):
       (cd "$BS_DIR" && sha256sum -c SHA256SUMS)
       mkdir -p /tmp/gl-bs && chmod 700 /tmp/gl-bs
       cp "$BS_DIR/"*.sh /tmp/gl-bs/ && chmod 700 /tmp/gl-bs/*.sh

  3. Run the reversible installer (auto-detects & preserves Open Connect if present):
       sh /tmp/gl-bs/greenlight-bootstrap.sh install

  4. Verify installation and confirm rootfs `/` is back to read-only (`ro`):
       sh /tmp/gl-bs/greenlight-bootstrap.sh verify
       sh /tmp/gl-bs/greenlight-bootstrap.sh status
       rm -rf /tmp/gl-bs

  5. Power OFF ignition, unplug the bootstrapper USB stick, plug in your plain
     1-partition FAT32 Greenlight Live USB (staged via `greenlight-boot pack`),
     and turn ignition ACC ON!

Forever After (Zero Flash Writes):
  - Plug Greenlight Live USB -> boots Greenlight OS (zero internal flash writes).
  - Pull Greenlight Live USB -> boots 100% stock Mazda Connect (or Open Connect).

One-Command Clean Uninstall (Restores Stock & Preserves Open Connect):
  sh /tmp/gl-bs/greenlight-bootstrap.sh uninstall
==============================================================================
GUIDE_EOF

if [ -n "$SERIAL_DEV" ] && [ "$PRINT_ONLY" -ne 1 ]; then
    if [ ! -c "$SERIAL_DEV" ]; then
        echo "ERROR: Serial device $SERIAL_DEV does not exist or is not a character device" >&2
        exit 1
    fi
    if command -v screen >/dev/null 2>&1; then
        echo "Opening interactive 115200 8N1 serial console via screen (exit with Ctrl-A then k)..."
        exec screen "$SERIAL_DEV" 115200
    elif command -v cu >/dev/null 2>&1; then
        echo "Opening interactive 115200 8N1 serial console via cu (exit with ~.)..."
        exec cu -l "$SERIAL_DEV" -s 115200
    else
        echo "ERROR: Neither 'screen' nor 'cu' found on PATH; connect manually to $SERIAL_DEV at 115200 8N1." >&2
        exit 1
    fi
fi
