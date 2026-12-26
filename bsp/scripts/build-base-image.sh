#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Reproducible Single-Stage Mazda Connect Gen-1 CMU Base Image Builder
#
# Builds:
#   1. `mzdd`, `mzdctl`, `mzd-check`, `mzd-persist`, `mzd-boot`, `mzd-carrier` (ARMv7 Rust release)
#   2. `mzd-vpu` & `mzd-cam` (in-repo C/C++ CODA960 VPU + ADV7182/IPU2 VDIC zero-copy DMABUF daemons)
#   3. Fast-boot single-stage RAM-resident `initramfs` (uncompressed `.cpio` compressed ONCE by
#      `CONFIG_KERNEL_LZ4=y` — carries static `mzd-carrier` (with native `bt-addr`), `mzd-boot`,
#      slim `hostapd`/`dbus-daemon`/`bluetoothd`, `iw`, `amixer`, `aplay`, `mzd-vpu`, `mzd-cam`,
#      `mzd-persist`, `mzdd`, `mzdctl`, `mzd-check` (100% CarPlay-free base; guest OSes and optional
#      sidecars such as `cprxd` compose via `mzd-pack` into `/bin/mzd-guest` & `/etc/mzd/services.d/`).
#      & offline `/init` for both 1-partition FAT32 Live USB and `mzd-boot` Phase 2B!)
#   4. Mainline Linux 7.3.7 LZ4 `zImage + DTB` (imx-drm KMS + imx-ldb + panel-lvds + CODA960 + CAAM TRNG + PM/GPC)
#      and RAM-only `oc_kexec_jump-hw11.ko` soft-kexec module (ZERO flash writes!).
#
# Runtime-only proprietary blobs (NXP VPU firmware, TI WL1285 firmware, Bookworm/Trixie armhf sysroot)
# are supplied from external host paths and NEVER committed to git.
#
# Usage:
#   ./bsp/scripts/build-base-image.sh --check-deps            # Verify Docker images, volumes, and host blobs
#   ./bsp/scripts/build-base-image.sh                         # Production 100% offline Live-USB build (ZERO telnetd/HTTP!)
#   ./bsp/scripts/build-base-image.sh --fastboot-emmc-boot1   # Opt-in mzd-boot Phase 2B Split-TOOB build
#   ./bsp/scripts/build-base-image.sh --bench                 # Opt-in bench/lab build (appends bench/telnet cmdline)
#
# See docs/BUILD_AN_OS.md for environment variables, 1-partition FAT32 Live USB packing, and mzd-boot.

set -euo pipefail

REPO_DIR="${REPO_DIR:-$(cd "$(dirname "$0")/../.." && pwd)}"
MZD_KIT_VERSION="${MZD_KIT_VERSION:-0.2.0}"
MZD_MZDD_BIN="${MZD_MZDD_BIN:-}"
MZD_GUEST_OVERLAY_DIR="${MZD_GUEST_OVERLAY_DIR:-}"
MZD_EMIT_BASE_TARBALL="${MZD_EMIT_BASE_TARBALL:-}"
PACK_BASE_BUNDLE_ONLY=0
PACK_BUNDLE_PROFILE="sd-only"
PACK_BUNDLE_ZIMAGE=""
PACK_BUNDLE_DTB=""
PACK_BUNDLE_INITRAMFS=""
PACK_BUNDLE_KEXEC_KO=""
PACK_BUNDLE_STAGE1_BIN=""
PACK_BUNDLE_STAGE2_OVERLAY=""
PACK_BUNDLE_SLOT_INITRAMFS=""
PACK_BUNDLE_OUT=""
EMIT_STAGE2_OVERLAY_ONLY=0
EMIT_STAGE2_OVERLAY_OUT=""
EMIT_SLOT_INITRAMFS_ONLY=0
EMIT_SLOT_INITRAMFS_OUT=""
SLOT_INITRAMFS_BASE_SRC=""
SLOT_INITRAMFS_BUSYBOX_BIN=""
SLOT_INITRAMFS_FW_DIR=""
SLOT_INITRAMFS_INIT_SCRIPT=""
MZD_STAGE1_BIN="${MZD_STAGE1_BIN:-}"
MZD_STAGE2_OVERLAY="${MZD_STAGE2_OVERLAY:-}"
MZD_SLOT_INITRAMFS="${MZD_SLOT_INITRAMFS:-}"
GREENLIGHT_SYSROOT_DIR="${GREENLIGHT_SYSROOT_DIR:-${SCRATCH_DIR:-$REPO_DIR/work/sysroot}}"
GREENLIGHT_KEXEC_DIR="${GREENLIGHT_KEXEC_DIR:-${KEXEC_DIR:-$REPO_DIR/work/kexec}}"
GREENLIGHT_OUT_DIR="${GREENLIGHT_OUT_DIR:-${OUT_DIR:-$REPO_DIR/dist}}"
GREENLIGHT_BLOBS_DIR="${GREENLIGHT_BLOBS_DIR:-}"
MZD_CARRIER_BIN="${MZD_CARRIER_BIN:-${GREENLIGHT_BOOT_BIN:-}}"
GREENLIGHT_OPTION_A2_BIN="${GREENLIGHT_OPTION_A2_BIN:-}"
GREENLIGHT_MZD_BOOT_BIN="${GREENLIGHT_MZD_BOOT_BIN:-}"
GREENLIGHT_BENCH_MODE="${GREENLIGHT_BENCH_MODE:-0}"
GREENLIGHT_BENCH_ETH0_IP="${GREENLIGHT_BENCH_ETH0_IP:-}"
GREENLIGHT_BENCH_ETH0_GW="${GREENLIGHT_BENCH_ETH0_GW:-}"
GREENLIGHT_CMDLINE_EXTRA="${GREENLIGHT_CMDLINE_EXTRA:-}"
GREENLIGHT_ENABLE_OPENH264="${GREENLIGHT_ENABLE_OPENH264:-0}"
GREENLIGHT_IMAGE_TAG="${GREENLIGHT_IMAGE_TAG:-${IMAGE_TAG:-hw11}}"
IMAGE_TAG="$GREENLIGHT_IMAGE_TAG"
GREENLIGHT_KEXEC_MODE="${GREENLIGHT_KEXEC_MODE:-staged}"
GREENLIGHT_INITRAMFS_COMPRESS="${GREENLIGHT_INITRAMFS_COMPRESS:-none}"
GREENLIGHT_KEXEC_MAX_BYTES="${GREENLIGHT_KEXEC_MAX_BYTES:-12435456}"
GREENLIGHT_SYSROOT_PROFILE="${GREENLIGHT_SYSROOT_PROFILE:-bookworm}"
GREENLIGHT_STAGE_POSTDRIVE_STA="${GREENLIGHT_STAGE_POSTDRIVE_STA:-0}"
GREENLIGHT_FASTBOOT_PROFILE="${GREENLIGHT_FASTBOOT_PROFILE:-0}"
GREENLIGHT_KERNEL_COMP="${GREENLIGHT_KERNEL_COMP:-lz4}"
INCLUDE_ETNAVIV="${INCLUDE_ETNAVIV:-1}"
ETNAVIV_OVERLAY_DIR="${ETNAVIV_OVERLAY_DIR:-}"
ALLOW_STALE_MESA_NO_SHADER_CACHE="${ALLOW_STALE_MESA_NO_SHADER_CACHE:-0}"
CHECK_MESA_OVERLAY_ONLY=0
CHECK_MESA_OVERLAY_DIR=""
INCLUDE_SLIM_RADIO="${INCLUDE_SLIM_RADIO:-1}"
SLIM_RADIO_OVERLAY_DIR="${SLIM_RADIO_OVERLAY_DIR:-$REPO_DIR/build/slim-radio-overlay}"

GREENLIGHT_RUST_IMAGE="${GREENLIGHT_RUST_IMAGE:-greenlight-rust-armhf:latest}"
GREENLIGHT_KERNEL_IMAGE="${GREENLIGHT_KERNEL_IMAGE:-mazda-linux6-builder:latest}"
GREENLIGHT_KERNEL_VOL="${GREENLIGHT_KERNEL_VOL:-linux7-build}"
GREENLIGHT_CARGO_REG_VOL="${GREENLIGHT_CARGO_REG_VOL:-greenlight-cargo-reg}"
GREENLIGHT_CARGO_GIT_VOL="${GREENLIGHT_CARGO_GIT_VOL:-greenlight-cargo-git}"
MZD_ALLOW_NO_PROPRIETARY_FIRMWARE="${MZD_ALLOW_NO_PROPRIETARY_FIRMWARE:-0}"
MZD_CARGO_OFFLINE="${MZD_CARGO_OFFLINE:-0}"
MZD_CARGO_TARGET_DIR="${MZD_CARGO_TARGET_DIR:-}"

CHECK_DEPS_ONLY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --check-deps) CHECK_DEPS_ONLY=1 ;;
    --bench) GREENLIGHT_BENCH_MODE=1 ;;
    --carplay-rx-bin)
      echo "Error: --carplay-rx-bin was removed from mzd-kit-base (Fork B: mzd-kit-base is 100% CarPlay-free)." >&2
      echo "       Compose cprxd as an optional [[layers]] sidecar in mzd-pack instead." >&2
      exit 2
      ;;
    --boot-cmdline-extra)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --boot-cmdline-extra requires a bootargs string" >&2
        exit 2
      fi
      GREENLIGHT_CMDLINE_EXTRA="$2"
      shift
      ;;
    --sysroot-profile)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --sysroot-profile requires 'bookworm' or 'trixie'" >&2
        exit 2
      fi
      GREENLIGHT_SYSROOT_PROFILE="$2"
      shift
      ;;
    --with-postdrive-sta) GREENLIGHT_STAGE_POSTDRIVE_STA=1 ;;
    --fastboot-emmc-boot1) GREENLIGHT_FASTBOOT_PROFILE=1 ;;
    --allow-no-proprietary-firmware) MZD_ALLOW_NO_PROPRIETARY_FIRMWARE=1 ;;
    --option-a2-bin)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --option-a2-bin requires a file path" >&2
        exit 2
      fi
      GREENLIGHT_OPTION_A2_BIN="$2"
      shift
      ;;
    --mzd-boot-bin)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --mzd-boot-bin requires a file path" >&2
        exit 2
      fi
      GREENLIGHT_MZD_BOOT_BIN="$2"
      shift
      ;;
    --mzdd-bin)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --mzdd-bin requires a file path" >&2
        exit 2
      fi
      MZD_MZDD_BIN="$2"
      shift
      ;;
    --guest-overlay)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --guest-overlay requires a directory path" >&2
        exit 2
      fi
      MZD_GUEST_OVERLAY_DIR="$2"
      shift
      ;;
    --kit-version)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --kit-version requires a version string" >&2
        exit 2
      fi
      MZD_KIT_VERSION="$2"
      shift
      ;;
    --emit-base-tarball)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --emit-base-tarball requires an output path" >&2
        exit 2
      fi
      MZD_EMIT_BASE_TARBALL="$2"
      shift
      ;;
    --pack-base-bundle)
      PACK_BASE_BUNDLE_ONLY=1
      ;;
    --profile)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --profile requires sd-only or fastboot-emmc-boot1" >&2
        exit 2
      fi
      PACK_BUNDLE_PROFILE="$2"
      shift
      ;;
    --zimage)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --zimage requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_ZIMAGE="$2"
      shift
      ;;
    --dtb)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --dtb requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_DTB="$2"
      shift
      ;;
    --initramfs)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --initramfs requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_INITRAMFS="$2"
      shift
      ;;
    --kexec-ko)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --kexec-ko requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_KEXEC_KO="$2"
      shift
      ;;
    --carrier-bin)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --carrier-bin requires a file path" >&2
        exit 2
      fi
      MZD_CARRIER_BIN="$2"
      shift
      ;;
    --stage1-bin)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --stage1-bin requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_STAGE1_BIN="$2"
      MZD_STAGE1_BIN="$2"
      shift
      ;;
    --stage2-overlay)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --stage2-overlay requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_STAGE2_OVERLAY="$2"
      MZD_STAGE2_OVERLAY="$2"
      shift
      ;;
    --slot-initramfs)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --slot-initramfs requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_SLOT_INITRAMFS="$2"
      MZD_SLOT_INITRAMFS="$2"
      shift
      ;;
    --emit-stage2-overlay)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --emit-stage2-overlay requires an output path" >&2
        exit 2
      fi
      EMIT_STAGE2_OVERLAY_ONLY=1
      EMIT_STAGE2_OVERLAY_OUT="$2"
      shift
      ;;
    --emit-slot-initramfs)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --emit-slot-initramfs requires an output path" >&2
        exit 2
      fi
      EMIT_SLOT_INITRAMFS_ONLY=1
      EMIT_SLOT_INITRAMFS_OUT="$2"
      shift
      ;;
    --check-mesa-overlay)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --check-mesa-overlay requires an overlay directory path" >&2
        exit 2
      fi
      CHECK_MESA_OVERLAY_ONLY=1
      CHECK_MESA_OVERLAY_DIR="$2"
      shift
      ;;
    --base-initramfs)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --base-initramfs requires a file path" >&2
        exit 2
      fi
      SLOT_INITRAMFS_BASE_SRC="$2"
      shift
      ;;
    --busybox-bin)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --busybox-bin requires a file path" >&2
        exit 2
      fi
      SLOT_INITRAMFS_BUSYBOX_BIN="$2"
      shift
      ;;
    --firmware-dir)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --firmware-dir requires a directory path" >&2
        exit 2
      fi
      SLOT_INITRAMFS_FW_DIR="$2"
      shift
      ;;
    --slot-init)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --slot-init requires a file path" >&2
        exit 2
      fi
      SLOT_INITRAMFS_INIT_SCRIPT="$2"
      shift
      ;;
    --out-bundle)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --out-bundle requires an output path" >&2
        exit 2
      fi
      PACK_BUNDLE_OUT="$2"
      shift
      ;;
    --kernel-comp)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --kernel-comp requires 'lz4' or 'gzip'" >&2
        exit 2
      fi
      GREENLIGHT_KERNEL_COMP="$2"
      shift
      ;;
    -h|--help)
      cat <<EOF
Usage: $(basename "$0") [--check-deps] [--bench] [--fastboot-emmc-boot1] [--kernel-comp lz4|gzip] [--sysroot-profile bookworm|trixie] [--with-postdrive-sta] [--boot-cmdline-extra <STR>]

Options:
  --check-deps                 Verify all required Docker images, volumes, and host blobs without building.
  --bench                      Opt-in lab/bench build: appends 'greenlight.bench=1 greenlight.telnet=1' to
                               built DTB /chosen/bootargs (NEVER set in default production builds!).
  --fastboot-emmc-boot1        Opt-in Phase 2B Split-TOOB Fast-Boot build (Issue #52): builds kernel-only
                               type=0 zImage + imx6q-mazda-cmu-fastboot.dtb (usdhc3 guarded by kernel-hard-RO
                               mazda,boot1-only-rw) + external type=1 Zstd initrd (.cpio.zst). Default SD-only
                               builds NEVER enable usdhc3 or CONFIG_ARM_ATAG_DTB_COMPAT.
  --option-a2-bin <PATH>       Optional prebuilt static ARMv7 musl option-a2-ffx00 binary staged into
                               /bin/option-a2-ffx00 for --fastboot-emmc-boot1 (else auto-built from boot/crates/mzd-option-a2-ffx00).
  --mzd-boot-bin <PATH>        Optional prebuilt ARMv7 mzd-boot binary staged into /bin/mzd-boot (else built from boot/crates/mzd-boot-cli).
  --mzdd-bin <PATH>            Optional prebuilt ARMv7 mzdd HAL daemon staged into /bin/mzdd (else built if mzdd/crates/mzdd exists).
  --guest-overlay <DIR>        Optional guest rootfs overlay directory staged into the base initramfs.
  --kit-version <VER>          mzd-kit base release version tag (default: 0.2.0).
  --emit-base-tarball <PATH>   Emit reproducible mzd-kit-base-<ver>.tar.zst (or .tar.gz) bundle at end of build.
  --pack-base-bundle           Offline reproducible pack mode: bundle existing --zimage, --dtb, --initramfs,
                               optional --kexec-ko, --stage1-bin, --stage2-overlay, --slot-initramfs,
                               manifest.json & SHA256SUMS into --out-bundle (0 kernel compile).
  --emit-stage2-overlay <OUT>  Offline reproducible Stage 2 overlay pack mode: package static ARMv7 musl
                               --option-a2-bin (/mzd-boot), --carrier-bin (/bin/mzd-carrier), and --kexec-ko
                               (/lib/mzd-boot/oc_kexec_jump.ko) into deterministic stage2-overlay.cpio.gz.
  --emit-slot-initramfs <OUT>  Offline reproducible Stage 1 slot-initramfs pack mode: package static ARMv7
                               /bin/busybox, minimal bsp/mazda-gen1/init/slot-init (/init), and early-probe
                               /lib/firmware/** (WL1285Q Wi-Fi/BT, CODA960 VPU, SDMA, regulatory.db) from
                               --base-initramfs / --initramfs (or --busybox-bin + --firmware-dir) into
                               deterministic slot-initramfs.cpio.{zst,gz,} (fail-closed on missing firmware!).
  --stage1-bin <PATH>          Optional verified MZD1 Stage 1 binary (paired with --stage2-overlay).
  --stage2-overlay <PATH>      Optional verified Pure-Stock-3.0.35 Stage 2 overlay (.cpio.gz or .cpio).
  --slot-initramfs <PATH>      Optional minimal Stage 1 slot initramfs (.cpio.zst/.gz/.cpio).
  --kernel-comp <COMP>         Kernel piggy compressor: 'lz4' (default) or 'gzip' (Split-TOOB comparison).
  --sysroot-profile <PROFILE>  Userspace sysroot & Mesa profile: 'bookworm' (default, v1.0 baseline:
                               Debian 12 + Mesa 22.3.6) or 'trixie' (opt-in Post-1.0 evergreen:
                               Debian 13 armhf + lean Mesa 26.x/25.x direct-Gallium; Issue #34).
  --with-postdrive-sta         Opt-in Post-1.0 (#4) STA/OTA overlay staging: stages wpa_supplicant,
                               iptables (+ xtables conntrack/state plugins), curl, ca-certificates.crt,
                               greenlight-sync, and greenlight-mazda-atod (default OFF for v1.0 baseline).
  --boot-cmdline-extra <STR>   Append extra validated tokens to built DTB /chosen/bootargs (e.g. greenlight.tz=...).
  -h, --help                   Show this help message.

Environment variables (defaults contain zero personal/scratch paths):
  GREENLIGHT_SYSROOT_PROFILE  bookworm (default v1.0) | trixie (opt-in Post-1.0 evergreen; #34)
  GREENLIGHT_SYSROOT_DIR      ARMv7 armhf sysroot + firmware root (default: \$REPO_DIR/work/sysroot)
  GREENLIGHT_KEXEC_DIR     Optional external kexec source dir    (default: \$REPO_DIR/work/kexec; staged mode uses in-repo bsp/mazda-gen1/kexec/)
  GREENLIGHT_KEXEC_MODE    staged | embedded | both              (default: staged -> ~5.1 KiB oc_kexec_jump.ko, breaks 11.86 MiB ceiling)
  GREENLIGHT_INITRAMFS_COMPRESS  none | gzip | xz                (default: none -> single-pass CONFIG_KERNEL_LZ4=y with zero double-compression)
  GREENLIGHT_KEXEC_MAX_BYTES     Monolithic .ko hard ceiling     (default: 12435456 = 11.86 MiB stock Linux 3.0.35 MODULES_VADDR)
  GREENLIGHT_OUT_DIR       Build artifact output dir             (default: \$REPO_DIR/dist)
  GREENLIGHT_BLOBS_DIR     Optional dir holding vpu_fw_imx6q_311.bin & optional libopenh264.so.7
  MZD_CARRIER_BIN          Optional prebuilt static ARMv7 musl mzd-carrier binary (else built fresh from source)
  GREENLIGHT_BENCH_MODE    0 (production offline, default) | 1 (opt-in bench eth0 + telnetd:2323)
  GREENLIGHT_BENCH_ETH0_IP Optional opt-in bench eth0 CIDR       (e.g. 192.0.2.12/24; only used when BENCH_MODE=1)
  GREENLIGHT_BENCH_ETH0_GW Optional opt-in bench eth0 gateway    (e.g. 192.0.2.1; only used when BENCH_MODE=1)
  GREENLIGHT_ENABLE_OPENH264  Compile SW OpenH264 VPU fallback   (default: 0 — CODA960 HW decode only, saves 673 KiB)
  GREENLIGHT_CMDLINE_EXTRA Optional extra DTB bootargs tokens (rejected if containing control chars/quotes)
  GREENLIGHT_IMAGE_TAG     Output artifact tag                   (default: hw11)
  INCLUDE_ETNAVIV          Stage lean Mesa etnaviv GLES2 (1/0)   (default: 1)
  ETNAVIV_OVERLAY_DIR      Cached lean Mesa etnaviv overlay dir  (default: \$REPO_DIR/build/etnaviv-overlay-lean)
  ALLOW_STALE_MESA_NO_SHADER_CACHE  Debug-only override (0/1) to allow Mesa 22.3.x or shader_cache!=enabled (default: 0)
  INCLUDE_SLIM_RADIO       Stage slim dbus/bluez/hostapd (1/0)   (default: 1; drops systemd/gcrypt/dw/OpenSSL deps)
  SLIM_RADIO_OVERLAY_DIR   Cached slim radio/dbus overlay dir    (default: \$REPO_DIR/build/slim-radio-overlay)
  GREENLIGHT_RUST_IMAGE    ARMv7 Rust builder image              (default: greenlight-rust-armhf:latest)
  GREENLIGHT_KERNEL_IMAGE  ARMv7 Linux kernel builder image      (default: mazda-linux6-builder:latest)
  GREENLIGHT_KERNEL_VOL    Docker volume holding Linux 7 tree    (default: linux7-build)
  GREENLIGHT_CARGO_REG_VOL Docker volume for Cargo registry      (default: greenlight-cargo-reg)
  GREENLIGHT_CARGO_GIT_VOL Docker volume for Cargo git cache     (default: greenlight-cargo-git)

See docs/building.md and docs/boot-spec.md for full setup instructions.
EOF
      exit 0
      ;;
    *)
      echo "Unknown argument: $1 (try --help)" >&2
      exit 2
      ;;
  esac
  shift
done

if [ -z "$ETNAVIV_OVERLAY_DIR" ]; then
  if [ "$GREENLIGHT_SYSROOT_PROFILE" = "trixie" ]; then
    ETNAVIV_OVERLAY_DIR="$REPO_DIR/build/etnaviv-overlay-trixie-lean"
  else
    ETNAVIV_OVERLAY_DIR="$REPO_DIR/build/etnaviv-overlay-lean"
  fi
fi

# Reproducible Pure-Stock-3.0.35 Stage 2 overlay builder (`#37 + #38`):
# Packs static ARMv7 musl `option-a2-ffx00` (/mzd-boot), static ARMv7 musl `mzd-carrier`
# (/bin/mzd-carrier), and `oc_kexec_jump.ko` (/lib/mzd-boot/oc_kexec_jump.ko) into a deterministic
# uid=0/gid=0/mtime=0 SVR4 newc CPIO compressed with gzip mtime=0 (`<= 12 MiB`).
build_stage2_overlay_cpio_gz() {
  local opt_a2="$1"
  local carrier="$2"
  local kexec_ko="$3"
  local out_path="$4"

  for req_f in "$opt_a2" "$carrier" "$kexec_ko"; do
    if [ -z "$req_f" ] || [ ! -f "$req_f" ] || [ -L "$req_f" ] || [ ! -s "$req_f" ]; then
      echo "ERROR: stage2-overlay input must be an existing non-empty regular non-symlink file: ${req_f:-<empty>}" >&2
      return 2
    fi
  done
  if [ -z "$out_path" ]; then
    echo "ERROR: stage2-overlay output path is required" >&2
    return 2
  fi
  mkdir -p "$(dirname "$out_path")"
  local tmp_out="${out_path}.tmp.$$"
  rm -f "$tmp_out"

  python3 - "$opt_a2" "$carrier" "$kexec_ko" "$tmp_out" "$out_path" << 'S2_OVL_PYEOF'
import gzip, hashlib, os, struct, sys

opt_a2_p, carrier_p, kexec_p, out_p, final_p = sys.argv[1:6]
MAX_OVERLAY_BYTES = 12 * 1024 * 1024

def verify_static_arm32_elf(data: bytes, label: str):
    if len(data) < 52 or data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
        raise SystemExit(f"ERROR: {label} is not a 32-bit little-endian ELF")
    e_type, e_machine, _, _, e_phoff, _, _, _, e_phentsize, e_phnum = struct.unpack_from("<HHIIIIIHHH", data, 16)
    if e_machine != 40 or e_type not in (2, 3):
        raise SystemExit(f"ERROR: {label} is not an ARMv7 executable/PIE ELF (e_machine={e_machine}, e_type={e_type})")
    if e_phnum > 0 and e_phoff + e_phnum * e_phentsize <= len(data):
        for i in range(e_phnum):
            p_type = struct.unpack_from("<I", data, e_phoff + i * e_phentsize)[0]
            if p_type == 3:
                raise SystemExit(f"ERROR: {label} has PT_INTERP (must be static ARMv7 musl ELF)")
            if p_type == 2:
                # PT_DYNAMIC: check DT_NEEDED == 0
                _, p_off, _, _, p_fsz = struct.unpack_from("<5I", data, e_phoff + i * e_phentsize)
                pos = p_off
                end = min(len(data), p_off + p_fsz)
                while pos + 8 <= end:
                    d_tag, _ = struct.unpack_from("<II", data, pos)
                    pos += 8
                    if d_tag == 0:
                        break
                    if d_tag == 1:
                        raise SystemExit(f"ERROR: {label} has DT_NEEDED (must be static ARMv7 musl ELF)")

with open(opt_a2_p, "rb") as fh:
    opt_a2 = fh.read()
with open(carrier_p, "rb") as fh:
    carrier = fh.read()
with open(kexec_p, "rb") as fh:
    kexec_ko = fh.read()

verify_static_arm32_elf(opt_a2, "option-a2-ffx00 (/mzd-boot)")
verify_static_arm32_elf(carrier, "mzd-carrier (/bin/mzd-carrier)")
if len(kexec_ko) < 52 or kexec_ko[:4] != b"\x7fELF":
    raise SystemExit("ERROR: oc_kexec_jump.ko is not an ELF object")
if b"glkx_abi=v2_cached" not in kexec_ko or b"glkx_stock_pid1=1" not in kexec_ko:
    raise SystemExit("ERROR: oc_kexec_jump.ko missing required glkx_abi=v2_cached / glkx_stock_pid1=1 ABI markers")

buf = bytearray()
ino = 1
def add_entry(name: str, mode: int, nlink: int, data: bytes):
    global ino
    nb = name.encode("ascii") + b"\x00"
    hdr = (
        f"070701{ino:08x}{mode:08x}{0:08x}{0:08x}{nlink:08x}{0:08x}"
        f"{len(data):08x}{0:08x}{0:08x}{0:08x}{0:08x}{len(nb):08x}{0:08x}"
    ).encode("ascii")
    ino += 1
    buf.extend(hdr)
    buf.extend(nb)
    while len(buf) % 4:
        buf.append(0)
    buf.extend(data)
    while len(buf) % 4:
        buf.append(0)

add_entry("bin", 0o040755, 2, b"")
add_entry("bin/mzd-carrier", 0o100755, 1, carrier)
add_entry("lib", 0o040755, 2, b"")
add_entry("lib/mzd-boot", 0o040755, 2, b"")
add_entry("lib/mzd-boot/oc_kexec_jump.ko", 0o100644, 1, kexec_ko)
add_entry("mzd-boot", 0o100755, 1, opt_a2)
ino = 0
add_entry("TRAILER!!!", 0, 1, b"")

if final_p.endswith(".cpio"):
    final_bytes = bytes(buf)
else:
    final_bytes = gzip.compress(bytes(buf), compresslevel=9, mtime=0)

if len(final_bytes) > MAX_OVERLAY_BYTES:
    raise SystemExit(f"ERROR: stage2-overlay ({len(final_bytes)} B) exceeds 12 MiB cap")

with open(out_p, "wb") as fh:
    fh.write(final_bytes)

print(f"MZD_STAGE2_OVERLAY_OK: bytes={len(final_bytes)} raw_cpio={len(buf)} sha256={hashlib.sha256(final_bytes).hexdigest()}")
S2_OVL_PYEOF
  mv -f "$tmp_out" "$out_path"
}

# Reproducible Stage 1 (#38) minimal `slot-initramfs.cpio.{lz4,zst,gz,}` builder:
# Supports TWO modes (auto-detected from `--slot-init`):
#   1. Static ARMv7 ELF (`bsp/mazda-gen1/init/slot-init-c/slot-init.c` compiled freestanding ~8.5 KiB):
#      omits 1.28 MiB `/bin/busybox` + userspace-only `wl128x-fw-5-sr.bin`, packing ONLY `/init`
#      and the true early-probe `/lib/firmware/**` blobs (SDMA, CODA960 VPU, regulatory.db,
#      WL1285Q NVS + BT `.bts`) into a ~145 KiB `.cpio.lz4` (~5 ms Stage 1 read, ~2.5 ms unpack).
#   2. Legacy POSIX shell script (`bsp/mazda-gen1/init/slot-init`):
#      bundles static ARMv7 `/bin/busybox` (+ applets) and full `/lib/firmware/**`.
# Fails closed if any static ELF is dynamically linked or ANY required early-probe firmware is absent.
build_slot_initramfs_cpio() {
  local base_src="$1"
  local busybox_bin="$2"
  local fw_dir="$3"
  local slot_init="$4"
  local out_path="$5"

  [ -n "$slot_init" ] || slot_init="$REPO_DIR/bsp/mazda-gen1/init/slot-init"
  if [ -z "$out_path" ]; then
    echo "ERROR: build_slot_initramfs_cpio requires output path" >&2
    return 1
  fi
  if [ ! -f "$slot_init" ] || [ -L "$slot_init" ]; then
    echo "ERROR: non-symlink slot-init missing at ${slot_init}" >&2
    return 1
  fi
  local slot_init_is_elf=0
  if [ "$(head -c 4 "$slot_init" | od -An -tx1 | tr -d ' \n')" = "7f454c46" ]; then
    slot_init_is_elf=1
  fi
  if [ -z "$base_src" ]; then
    if [ "$slot_init_is_elf" -eq 1 ]; then
      if [ -z "$fw_dir" ]; then
        echo "ERROR: --emit-slot-initramfs with static ELF --slot-init requires --base-initramfs/--initramfs OR --firmware-dir" >&2
        return 1
      fi
    elif [ -z "$busybox_bin" ] || [ -z "$fw_dir" ]; then
      echo "ERROR: --emit-slot-initramfs requires --base-initramfs/--initramfs OR both --busybox-bin and --firmware-dir" >&2
      return 1
    fi
  fi
  if [ -n "$base_src" ] && { [ ! -f "$base_src" ] || [ -L "$base_src" ]; }; then
    echo "ERROR: non-symlink --base-initramfs missing at ${base_src}" >&2
    return 1
  fi
  if [ -n "$busybox_bin" ] && { [ ! -f "$busybox_bin" ] || [ -L "$busybox_bin" ]; }; then
    echo "ERROR: non-symlink --busybox-bin missing at ${busybox_bin}" >&2
    return 1
  fi
  if [ -n "$fw_dir" ] && { [ ! -d "$fw_dir" ] || [ -L "$fw_dir" ]; }; then
    echo "ERROR: non-symlink --firmware-dir missing at ${fw_dir}" >&2
    return 1
  fi

  mkdir -p "$(dirname "$out_path")"
  local tmp_raw="${out_path}.raw.tmp.$$"
  local tmp_out="${out_path}.tmp.$$"
  rm -f "$tmp_raw" "$tmp_out"

  python3 - "$base_src" "$busybox_bin" "$fw_dir" "$slot_init" "$tmp_raw" << 'SLOT_IR_PYEOF'
import gzip, hashlib, io, os, posixpath, stat, struct, subprocess, sys, tarfile, zlib

base_src, bb_bin, fw_dir, slot_init_p, out_raw_p = sys.argv[1:6]
MAX_SLOT_RAW_BYTES = 16 * 1024 * 1024

DEFAULT_BB_APPLETS = (
    "[", "ash", "cat", "chmod", "cp", "dd", "dmesg", "echo", "head", "ln", "ls",
    "mkdir", "mknod", "mount", "mv", "printf", "reboot", "rm", "rmdir", "sh",
    "sleep", "switch_root", "sync", "test", "tr", "umount", "usleep",
)

def verify_static_arm32_elf(data: bytes, label: str):
    if len(data) < 52 or data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
        raise SystemExit(f"ERROR: {label} is not a 32-bit little-endian ELF")
    e_type, e_machine, _, _, e_phoff, _, _, _, e_phentsize, e_phnum = struct.unpack_from("<HHIIIIIHHH", data, 16)
    if e_machine != 40 or e_type not in (2, 3):
        raise SystemExit(f"ERROR: {label} is not an ARMv7 executable/PIE ELF (e_machine={e_machine}, e_type={e_type})")
    if e_phnum > 0 and e_phoff + e_phnum * e_phentsize <= len(data):
        for i in range(e_phnum):
            p_type = struct.unpack_from("<I", data, e_phoff + i * e_phentsize)[0]
            if p_type == 3:
                raise SystemExit(f"ERROR: {label} has PT_INTERP (must be static ARMv7 busybox)")
            if p_type == 2:
                _, p_off, _, _, p_fsz = struct.unpack_from("<5I", data, e_phoff + i * e_phentsize)
                pos = p_off
                end = min(len(data), p_off + p_fsz)
                while pos + 8 <= end:
                    d_tag, _ = struct.unpack_from("<II", data, pos)
                    pos += 8
                    if d_tag == 0:
                        break
                    if d_tag == 1:
                        raise SystemExit(f"ERROR: {label} has DT_NEEDED (must be static ARMv7 busybox)")

def norm_rel(name: str) -> str:
    n = name.lstrip("./")
    while n.startswith("/"):
        n = n[1:]
    n = posixpath.normpath(n)
    if n in ("", ".") or n.startswith("../") or n == "..":
        return ""
    return n

def skip_zstd_frame(raw: bytes, pos: int) -> int:
    """RFC 8878 exact frame boundary parser so concatenated initramfs members parse cleanly."""
    n = len(raw)
    if pos + 5 > n or raw[pos:pos + 4] != b"\x28\xb5\x2f\xfd":
        raise ValueError(f"bad zstd frame magic at offset {pos}")
    p = pos + 4
    fhd = raw[p]
    p += 1
    single_seg = (fhd >> 5) & 1
    checksum_flag = (fhd >> 2) & 1
    dict_id_flag = fhd & 3
    fcs_flag = (fhd >> 6) & 3
    if not single_seg:
        p += 1
    dict_id_len = (0, 1, 2, 4)[dict_id_flag]
    p += dict_id_len
    fcs_len = (1 if single_seg else 0) if fcs_flag == 0 else (2, 4, 8)[fcs_flag - 1]
    p += fcs_len
    if p > n:
        raise ValueError("truncated zstd frame header")
    while True:
        if p + 3 > n:
            raise ValueError("truncated zstd block header")
        bh = raw[p] | (raw[p + 1] << 8) | (raw[p + 2] << 16)
        p += 3
        last_block = bh & 1
        block_type = (bh >> 1) & 3
        block_size = bh >> 3
        if block_type == 0 or block_type == 2:
            p += block_size
        elif block_type == 1:
            p += 1
        else:
            raise ValueError(f"reserved zstd block_type=3 at offset {p}")
        if p > n:
            raise ValueError("truncated zstd block payload")
        if last_block:
            break
    if checksum_flag:
        p += 4
        if p > n:
            raise ValueError("truncated zstd content checksum")
    return p

def iter_cpio_members(raw: bytes):
    """Yield uncompressed SVR4 newc CPIO byte chunks from a (possibly concatenated) initramfs."""
    n = len(raw)
    pos = 0
    while pos < n:
        while pos < n and raw[pos] == 0:
            pos += 1
        if pos >= n:
            break
        if raw[pos:pos + 4] == b"\x28\xb5\x2f\xfd":
            end = skip_zstd_frame(raw, pos)
            frame = raw[pos:end]
            proc = subprocess.run(["zstd", "-dc"], input=frame, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True)
            yield proc.stdout
            pos = end
        elif raw[pos:pos + 2] == b"\x1f\x8b":
            decomp = zlib.decompressobj(16 + zlib.MAX_WBITS)
            chunk = decomp.decompress(raw[pos:])
            chunk += decomp.flush()
            if not decomp.eof:
                raise ValueError(f"truncated gzip member at offset {pos}")
            yield chunk
            consumed = len(raw) - pos - len(decomp.unused_data)
            if consumed <= 0:
                raise ValueError(f"gzip parser made no progress at offset {pos}")
            pos += consumed
        elif raw[pos:pos + 4] == b"\x02\x21\x4c\x18":
            proc = subprocess.run(["lz4", "-dc"], input=raw[pos:], stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True)
            yield proc.stdout
            break
        elif raw[pos:pos + 6] in (b"070701", b"070702"):
            yield raw[pos:]
            break
        else:
            raise ValueError(f"unsupported initramfs stream magic {raw[pos:pos + 6]!r} at offset {pos}")

files = {}    # rel -> (mode_perm, bytes)
symlinks = {} # rel -> target_str

def want_src_rel(rel: str) -> bool:
    if rel == "bin/busybox":
        return True
    if rel.startswith("bin/") and "/" not in rel[4:]:
        return True
    if rel.startswith("lib/firmware/"):
        return True
    return False

def parse_cpio_chunk(chunk: bytes):
    pos = 0
    nlen_total = len(chunk)
    while pos + 110 <= nlen_total:
        magic = chunk[pos:pos + 6]
        if magic not in (b"070701", b"070702"):
            while pos < nlen_total and chunk[pos] == 0:
                pos += 1
            if pos + 6 <= nlen_total and chunk[pos:pos + 6] in (b"070701", b"070702"):
                continue
            break
        mode = int(chunk[pos + 14:pos + 22], 16)
        fsz = int(chunk[pos + 54:pos + 62], 16)
        nsz = int(chunk[pos + 94:pos + 102], 16)
        name_raw = chunk[pos + 110:pos + 110 + nsz]
        name = name_raw.rstrip(b"\x00").decode("utf-8", errors="replace")
        dpos = (pos + 110 + nsz + 3) & ~3
        data = chunk[dpos:dpos + fsz]
        pos = (dpos + fsz + 3) & ~3
        if name == "TRAILER!!!":
            continue
        rel = norm_rel(name)
        if not rel or not want_src_rel(rel):
            continue
        ftype = stat.S_IFMT(mode)
        if ftype == stat.S_IFREG:
            if rel == "bin/busybox" or rel.startswith("lib/firmware/"):
                files[rel] = (stat.S_IMODE(mode) or 0o644, data)
                symlinks.pop(rel, None)
        elif ftype == stat.S_IFLNK:
            tgt = data.decode("utf-8", errors="strict")
            if (rel.startswith("bin/") and tgt == "busybox") or rel.startswith("lib/firmware/"):
                symlinks[rel] = tgt
                files.pop(rel, None)

if base_src:
    with open(base_src, "rb") as fh:
        raw_src = fh.read()
    is_tar = base_src.endswith((".tar", ".tar.gz", ".tgz", ".tar.zst"))
    if not is_tar and raw_src[:6] not in (b"070701", b"070702") and raw_src[:4] not in (b"\x28\xb5\x2f\xfd", b"\x02\x21\x4c\x18") and raw_src[:2] != b"\x1f\x8b":
        is_tar = True
    if not is_tar:
        for chunk in iter_cpio_members(raw_src):
            parse_cpio_chunk(chunk)
    else:
        tar_bytes = raw_src
        if raw_src[:4] == b"\x28\xb5\x2f\xfd":
            tar_bytes = subprocess.check_output(["zstd", "-dc", base_src])
        elif raw_src[:2] == b"\x1f\x8b":
            tar_bytes = gzip.decompress(raw_src)
        with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode="r:*") as tf:
            for m in tf.getmembers():
                rel = norm_rel(m.name)
                if not rel or not want_src_rel(rel):
                    continue
                if m.isfile():
                    if rel == "bin/busybox" or rel.startswith("lib/firmware/"):
                        ex = tf.extractfile(m)
                        if ex is not None:
                            files[rel] = (m.mode & 0o777 or 0o644, ex.read())
                            symlinks.pop(rel, None)
                elif m.issym():
                    if (rel.startswith("bin/") and m.linkname == "busybox") or rel.startswith("lib/firmware/"):
                        symlinks[rel] = m.linkname
                        files.pop(rel, None)

if bb_bin:
    with open(bb_bin, "rb") as fh:
        files["bin/busybox"] = (0o755, fh.read())
        symlinks.pop("bin/busybox", None)

if fw_dir:
    for root, _dirs, fnames in os.walk(fw_dir):
        for fn in sorted(fnames):
            full = os.path.join(root, fn)
            rel_sub = os.path.relpath(full, fw_dir).replace(os.sep, "/")
            rel = norm_rel(f"lib/firmware/{rel_sub}")
            if not rel:
                continue
            if os.path.islink(full):
                symlinks[rel] = os.readlink(full)
                files.pop(rel, None)
            elif os.path.isfile(full):
                with open(full, "rb") as fh:
                    files[rel] = (0o644, fh.read())
                    symlinks.pop(rel, None)

with open(slot_init_p, "rb") as fh:
    init_bytes = fh.read()
if not init_bytes:
    raise SystemExit("ERROR: slot-init is empty")
init_is_elf = init_bytes[:4] == b"\x7fELF"
if init_is_elf:
    verify_static_arm32_elf(init_bytes, "init")
    # Static C `/init` requires zero busybox and zero userspace-only Wi-Fi FW
    # (`wl128x-fw-5-sr.bin` loads from mounted p4 when hostapd opens wlan0).
    for k in [k for k in list(files.keys()) if k == "bin/busybox" or k.startswith("bin/")]:
        files.pop(k, None)
    for k in [k for k in list(symlinks.keys()) if k.startswith("bin/")]:
        symlinks.pop(k, None)
    files.pop("lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin", None)
    symlinks.pop("lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin", None)
else:
    if "bin/busybox" not in files or not files["bin/busybox"][1]:
        raise SystemExit("ERROR: slot-initramfs missing static /bin/busybox")
    verify_static_arm32_elf(files["bin/busybox"][1], "bin/busybox")
    files["bin/busybox"] = (0o755, files["bin/busybox"][1])

    # Ensure core applets exist as busybox symlinks even when building from --busybox-bin
    for app in DEFAULT_BB_APPLETS:
        symlinks.setdefault(f"bin/{app}", "busybox")

files["init"] = (0o755, init_bytes)

# Guarantee both `vpu_fw_imx6q.bin` and `v4l-coda960-imx6q.bin` resolve if either is supplied
def has_entry(rel: str) -> bool:
    return rel in files or rel in symlinks

if has_entry("lib/firmware/vpu_fw_imx6q.bin") and not has_entry("lib/firmware/v4l-coda960-imx6q.bin"):
    symlinks["lib/firmware/v4l-coda960-imx6q.bin"] = "vpu_fw_imx6q.bin"
elif has_entry("lib/firmware/v4l-coda960-imx6q.bin") and not has_entry("lib/firmware/vpu_fw_imx6q.bin"):
    symlinks["lib/firmware/vpu_fw_imx6q.bin"] = "v4l-coda960-imx6q.bin"
if has_entry("lib/firmware/vpu_fw_imx6q.bin") and not has_entry("lib/firmware/vpu/vpu_fw_imx6q.bin"):
    symlinks["lib/firmware/vpu/vpu_fw_imx6q.bin"] = "../vpu_fw_imx6q.bin"
if has_entry("lib/firmware/ti-connectivity/TI128x_INIT.bts") and not has_entry("lib/firmware/ti-connectivity/TIInit_10.6.15.bts"):
    symlinks["lib/firmware/ti-connectivity/TIInit_10.6.15.bts"] = "TI128x_INIT.bts"

def resolve_in_archive(rel: str, required_prefix: str = ""):
    cur = rel
    for _ in range(8):
        if required_prefix and not cur.startswith(required_prefix):
            return None, None
        if cur in files:
            return cur, files[cur][1]
        if cur not in symlinks:
            return None, None
        tgt = symlinks[cur]
        if tgt.startswith("/"):
            cur = norm_rel(tgt)
        else:
            cur = norm_rel(posixpath.join(posixpath.dirname(cur), tgt))
        if not cur:
            return None, None
    return None, None

# Confine every staged `lib/firmware/` symlink strictly inside `lib/firmware/` so a rogue
# symlink (e.g. `../../bin/busybox` or `/init`) can never escape the firmware tree (`P2-2`).
for sym_rel, sym_tgt in sorted(symlinks.items()):
    if not sym_rel.startswith("lib/firmware/"):
        continue
    if sym_tgt.startswith("/"):
        next_rel = norm_rel(sym_tgt)
    else:
        next_rel = norm_rel(posixpath.join(posixpath.dirname(sym_rel), sym_tgt))
    if not next_rel or not next_rel.startswith("lib/firmware/"):
        raise SystemExit(
            f"ERROR: slot-initramfs firmware symlink escapes lib/firmware/: {sym_rel} -> {sym_tgt}"
        )

WL128X_NVS = "lib/firmware/ti-connectivity/wl128x-nvs.bin"
REQUIRED_FW = (
    WL128X_NVS,
    "lib/firmware/ti-connectivity/TIInit_10.6.15.bts",
    "lib/firmware/v4l-coda960-imx6q.bin",
    "lib/firmware/regulatory.db",
)
if not init_is_elf:
    REQUIRED_FW = REQUIRED_FW + ("lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin",)
missing_fw = []
for req in REQUIRED_FW:
    tgt, blob = resolve_in_archive(req, required_prefix="lib/firmware/")
    if tgt is None or not blob:
        missing_fw.append(req)
    elif req == WL128X_NVS and len(blob) != 1113:
        raise SystemExit(f"ERROR: slot-initramfs {req} resolves to {tgt} ({len(blob)} bytes, expected 1113)")
if missing_fw:
    raise SystemExit(
        "ERROR: slot-initramfs missing required early-probe firmware blob(s): "
        + ", ".join(missing_fw)
    )

# Collect all needed directories deterministically
dirs = {
    "bin", "dev", "lib", "lib/firmware", "mnt", "newroot",
    "proc", "run", "sbin", "sys", "tmp", "var",
}
for rel in list(files.keys()) + list(symlinks.keys()):
    d = posixpath.dirname(rel)
    while d:
        dirs.add(d)
        d = posixpath.dirname(d)

buf = bytearray()
ino = 1
def add_entry(name: str, mode: int, nlink: int, data: bytes):
    global ino
    nb = name.encode("ascii") + b"\x00"
    hdr = (
        f"070701{ino:08x}{mode:08x}{0:08x}{0:08x}{nlink:08x}{0:08x}"
        f"{len(data):08x}{0:08x}{0:08x}{0:08x}{0:08x}{len(nb):08x}{0:08x}"
    ).encode("ascii")
    ino += 1
    buf.extend(hdr)
    buf.extend(nb)
    while len(buf) % 4:
        buf.append(0)
    buf.extend(data)
    while len(buf) % 4:
        buf.append(0)

for d in sorted(dirs):
    add_entry(d, 0o040755, 2, b"")
for rel in sorted(set(files.keys()) | set(symlinks.keys())):
    if rel in files:
        perm, blob = files[rel]
        add_entry(rel, 0o100000 | (perm & 0o777), 1, blob)
    else:
        add_entry(rel, 0o120777, 1, symlinks[rel].encode("utf-8"))

ino = 0
add_entry("TRAILER!!!", 0, 1, b"")

if len(buf) > MAX_SLOT_RAW_BYTES:
    raise SystemExit(f"ERROR: raw slot-initramfs ({len(buf)} B) exceeds {MAX_SLOT_RAW_BYTES} B cap")

with open(out_raw_p, "wb") as fh:
    fh.write(buf)

fw_count = sum(1 for k in files if k.startswith("lib/firmware/"))
fw_symlinks = sum(1 for k in symlinks if k.startswith("lib/firmware/"))
print(f"SLOT_INITRAMFS_RAW_OK: raw_cpio={len(buf)} fw_files={fw_count} fw_symlinks={fw_symlinks}")
SLOT_IR_PYEOF

  case "$out_path" in
    *.cpio.lz4)
      if ! command -v lz4 >/dev/null 2>&1; then
        rm -f "$tmp_raw"
        echo "ERROR: lz4 required to emit ${out_path}" >&2
        return 1
      fi
      # Linux CONFIG_RD_LZ4 requires legacy LZ4 framing (`-l`, magic 02 21 4c 18)
      lz4 -l -9 -q -f "$tmp_raw" "$tmp_out"
      rm -f "$tmp_raw"
      ;;
    *.cpio.zst)
      if ! command -v zstd >/dev/null 2>&1; then
        rm -f "$tmp_raw"
        echo "ERROR: zstd required to emit ${out_path}" >&2
        return 1
      fi
      zstd -19 -T1 -q -f "$tmp_raw" -o "$tmp_out"
      rm -f "$tmp_raw"
      ;;
    *.cpio.gz)
      gzip -n -9 -c "$tmp_raw" > "$tmp_out"
      rm -f "$tmp_raw"
      ;;
    *.cpio)
      mv -f "$tmp_raw" "$tmp_out"
      ;;
    *)
      if command -v zstd >/dev/null 2>&1; then
        zstd -19 -T1 -q -f "$tmp_raw" -o "$tmp_out"
        rm -f "$tmp_raw"
      else
        gzip -n -9 -c "$tmp_raw" > "$tmp_out"
        rm -f "$tmp_raw"
      fi
      ;;
  esac

  mv -f "$tmp_out" "$out_path"
  local out_sz out_sha
  out_sz=$(wc -c < "$out_path" | tr -d ' ')
  out_sha=$(python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$out_path")
  echo "MZD_SLOT_INITRAMFS_OK: out=${out_path} bytes=${out_sz} sha256=${out_sha}"
}

# Reproducible mzd-kit-base-<ver>.tar.zst (or .tar.gz / .tar) packager:
# Bundles kernel zImage + DTB + base initramfs + optional kexec .ko + optional Two-Stage Stage 1/2
# payloads + manifest.json + SHA256SUMS with deterministic uid/gid=0, mtime=0, sorted order.
pack_mzd_kit_base_tarball() {
  local kit_ver="$1"
  local profile="$2"
  local zimage="$3"
  local dtb="$4"
  local initramfs="$5"
  local kexec_ko="$6"
  local out_bundle="$7"
  local stage1_bin="${8:-}"
  local stage2_overlay="${9:-}"
  local slot_initramfs="${10:-}"

  case "$kit_ver" in
    ""|*[!A-Za-z0-9._+-]*)
      echo "ERROR: invalid --kit-version '$kit_ver'" >&2
      return 2
      ;;
  esac
  case "$profile" in
    sd-only|fastboot-emmc-boot1) ;;
    *)
      echo "ERROR: invalid --profile '$profile' (expected sd-only or fastboot-emmc-boot1)" >&2
      return 2
      ;;
  esac
  for req_f in "$zimage" "$dtb" "$initramfs"; do
    if [ -z "$req_f" ] || [ ! -f "$req_f" ] || [ -L "$req_f" ] || [ ! -s "$req_f" ]; then
      echo "ERROR: base bundle component must be an existing non-empty regular non-symlink file: ${req_f:-<empty>}" >&2
      return 2
    fi
  done
  if [ -n "$kexec_ko" ] && { [ ! -f "$kexec_ko" ] || [ -L "$kexec_ko" ] || [ ! -s "$kexec_ko" ]; }; then
    echo "ERROR: --kexec-ko must be an existing non-empty regular non-symlink file: $kexec_ko" >&2
    return 2
  fi
  if { [ -n "$stage1_bin" ] && [ -z "$stage2_overlay" ]; } || { [ -z "$stage1_bin" ] && [ -n "$stage2_overlay" ]; }; then
    echo "ERROR: --stage1-bin and --stage2-overlay must be supplied together" >&2
    return 2
  fi
  for opt_f in "$stage1_bin" "$stage2_overlay" "$slot_initramfs"; do
    if [ -n "$opt_f" ] && { [ ! -f "$opt_f" ] || [ -L "$opt_f" ] || [ ! -s "$opt_f" ]; }; then
      echo "ERROR: optional Two-Stage component must be an existing non-empty regular non-symlink file: $opt_f" >&2
      return 2
    fi
  done
  if [ -z "$out_bundle" ]; then
    echo "ERROR: --out-bundle path is required" >&2
    return 2
  fi
  mkdir -p "$(dirname "$out_bundle")"

  local tmp_tar=""
  local use_zstd=0
  local use_gzip=0
  case "$out_bundle" in
    *.tar.zst)
      if ! command -v zstd >/dev/null 2>&1; then
        echo "ERROR: zstd CLI is required to emit .tar.zst bundles: $out_bundle" >&2
        return 1
      fi
      use_zstd=1
      tmp_tar="${out_bundle}.tmp.$$.tar"
      ;;
    *.tar.gz)
      use_gzip=1
      tmp_tar="${out_bundle}.tmp.$$.tar"
      ;;
    *.tar)
      tmp_tar="${out_bundle}.tmp.$$.tar"
      ;;
    *)
      echo "ERROR: --out-bundle must end with .tar.zst, .tar.gz, or .tar: $out_bundle" >&2
      return 2
      ;;
  esac

  python3 - "$kit_ver" "$profile" "$zimage" "$dtb" "$initramfs" "$kexec_ko" "$tmp_tar" "${MZD_ALLOW_NO_PROPRIETARY_FIRMWARE:-0}" "$stage1_bin" "$stage2_overlay" "$slot_initramfs" << 'PACK_BASE_PYEOF'
import hashlib, io, json, os, struct, sys, tarfile, zlib

kit_ver, profile, zimage, dtb, initramfs, kexec_ko, out_tar, no_prop_fw, stage1_bin, stage2_overlay, slot_initramfs = sys.argv[1:12]
prefix = f"mzd-kit-base-{kit_ver}"

def sha256_bytes(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()

def load_file(path: str) -> bytes:
    with open(path, "rb") as fh:
        return fh.read()

def verify_mzd1_stage1(data: bytes):
    n = len(data)
    if n < 0x240 or n > 256 * 1024 or (n % 4) != 0:
        raise SystemExit(f"ERROR: stage1_bin invalid MZD1 length {n}")
    zmagic, zstart, zend = struct.unpack_from("<III", data, 0x24)
    if zmagic != 0x016F2818 or zstart != 0 or zend != n:
        raise SystemExit("ERROR: stage1_bin invalid ARM32 zImage preamble")
    hdr = data[0x40:0x80]
    if hdr[:4] != b"MZD1":
        raise SystemExit("ERROR: stage1_bin missing MZD1 magic at 0x40")
    abi_ver, hdr_len, _, _, _, _, _, payload_len, payload_crc = struct.unpack_from("<HHHHHHIII", hdr, 4)
    hdr_crc = struct.unpack_from("<I", hdr, 60)[0]
    if hdr_len != 64 or abi_ver == 0 or payload_len != n:
        raise SystemExit("ERROR: stage1_bin invalid MZD1 header fields")
    if (zlib.crc32(hdr[:60]) & 0xFFFFFFFF) != hdr_crc:
        raise SystemExit("ERROR: stage1_bin MZD1 hdr_crc32 mismatch")
    if (zlib.crc32(data[0x80:]) & 0xFFFFFFFF) != payload_crc:
        raise SystemExit("ERROR: stage1_bin MZD1 payload_crc32 mismatch")

entries = []
components = {}

def add_component(key: str, rel_subpath: str, src_path: str):
    data = load_file(src_path)
    if key == "stage1_bin":
        verify_mzd1_stage1(data)
    digest = sha256_bytes(data)
    components[key] = {
        "path": rel_subpath,
        "bytes": len(data),
        "sha256": digest,
    }
    entries.append((rel_subpath, data, 0o644))

add_component("zimage", "zImage", zimage)
add_component("dtb", f"dtb/{os.path.basename(dtb)}", dtb)
add_component("initramfs", f"initramfs/{os.path.basename(initramfs)}", initramfs)
if kexec_ko:
    add_component("kexec_ko", f"kexec/{os.path.basename(kexec_ko)}", kexec_ko)
if stage1_bin:
    add_component("stage1_bin", "stage1/mzd-stage1.bin", stage1_bin)
if stage2_overlay:
    ov_name = "stage2-overlay.cpio.gz" if stage2_overlay.endswith(".gz") else "stage2-overlay.cpio"
    add_component("stage2_overlay", f"stage2/{ov_name}", stage2_overlay)
if slot_initramfs:
    add_component("slot_initramfs", f"stage2/{os.path.basename(slot_initramfs)}", slot_initramfs)

manifest = {
    "schema_version": 1,
    "kit_version": kit_ver,
    "board": "mazda-gen1",
    "arch": "armv7-unknown-linux-gnueabihf",
    "profile": profile,
    "proprietary_firmware_included": (no_prop_fw != "1"),
    "kexec_initrd_addr": "0x1C000000",
    "runtime_dir": "/run/mzd",
    "guest_persist_root": "/var/lib/mzd/guest",
    "components": components,
}
manifest_bytes = (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode("utf-8")
entries.append(("manifest.json", manifest_bytes, 0o644))

sums_lines = []
for rel, data, _ in sorted(entries, key=lambda item: item[0]):
    sums_lines.append(f"{sha256_bytes(data)}  {rel}\n")
sums_bytes = "".join(sums_lines).encode("utf-8")
entries.append(("SHA256SUMS", sums_bytes, 0o644))

with tarfile.open(out_tar, "w", format=tarfile.PAX_FORMAT) as tf:
    for rel, data, mode in sorted(entries, key=lambda item: item[0]):
        ti = tarfile.TarInfo(name=f"{prefix}/{rel}")
        ti.size = len(data)
        ti.mode = mode
        ti.mtime = 0
        ti.uid = 0
        ti.gid = 0
        ti.uname = "root"
        ti.gname = "root"
        tf.addfile(ti, io.BytesIO(data))
PACK_BASE_PYEOF

  if [ "$use_zstd" -eq 1 ]; then
    zstd -19 -T1 -q -f "$tmp_tar" -o "${out_bundle}.tmp.$$"
    rm -f "$tmp_tar"
    mv -f "${out_bundle}.tmp.$$" "$out_bundle"
  elif [ "$use_gzip" -eq 1 ]; then
    gzip -n -9 -c "$tmp_tar" > "${out_bundle}.tmp.$$"
    rm -f "$tmp_tar"
    mv -f "${out_bundle}.tmp.$$" "$out_bundle"
  else
    mv -f "$tmp_tar" "$out_bundle"
  fi
  echo "MZD_KIT_BASE_BUNDLE_OK: out=${out_bundle} ver=${kit_ver} profile=${profile}"
}

# Fail-loud Mesa shader-cache contract gate (`AGENTS.md §5`):
# Refuses stale Mesa overlays (e.g. legacy Mesa 22.3.6 built with `-Dshader-cache=disabled` or
# missing `mesa-profile.txt`) unless explicit debug escape hatch `ALLOW_STALE_MESA_NO_SHADER_CACHE=1`
# is set. Always rejects symlinked `mesa-profile.txt` files.
validate_mesa_overlay_dir() {
  local ov_dir="$1"
  local ctx="${2:-mesa-overlay}"
  local allow_stale="${ALLOW_STALE_MESA_NO_SHADER_CACHE:-0}"

  if [ -z "$ov_dir" ] || [ -L "$ov_dir" ] || [ ! -d "$ov_dir" ]; then
    echo "ERROR (${ctx}): Mesa overlay dir must be an existing non-symlink directory: ${ov_dir:-<empty>}" >&2
    return 1
  fi

  local profs=()
  local cand=""
  for cand in "$ov_dir/usr/share/mzd/mesa-profile.txt" "$ov_dir/usr/share/greenlight/mesa-profile.txt"; do
    if [ -L "$cand" ]; then
      echo "ERROR (${ctx}): refusing symlinked Mesa profile ${cand}" >&2
      return 1
    fi
    if [ -e "$cand" ] && [ ! -f "$cand" ]; then
      echo "ERROR (${ctx}): refusing non-regular Mesa profile ${cand}" >&2
      return 1
    fi
    if [ -f "$cand" ]; then
      profs+=("$cand")
    fi
  done

  if [ "${#profs[@]}" -eq 0 ]; then
    if [ "$allow_stale" = "1" ]; then
      echo "WARNING (${ctx}): ALLOW_STALE_MESA_NO_SHADER_CACHE=1 overriding missing usr/share/{mzd,greenlight}/mesa-profile.txt in ${ov_dir}!" >&2
      return 0
    fi
    echo "ERROR (${ctx}): Mesa overlay at ${ov_dir} is missing usr/share/{mzd,greenlight}/mesa-profile.txt (stale/unverified Mesa without verified shader_cache=enabled!). Rebuild via bsp/scripts/build-etnaviv-userspace.sh or set ALLOW_STALE_MESA_NO_SHADER_CACHE=1 only for debugging." >&2
    return 1
  fi

  local prof=""
  for prof in "${profs[@]}"; do
    local sc_val=""
    local ver_val=""
    local line=""
    local sc_count=0
    local ver_count=0
    local fail_reasons=()
    while IFS= read -r line || [ -n "$line" ]; do
      line="${line%$'\r'}"
      case "$line" in
        shader_cache=*)
          sc_val="${line#shader_cache=}"
          sc_count=$((sc_count + 1))
          ;;
        mesa_ver=*)
          ver_val="${line#mesa_ver=}"
          ver_count=$((ver_count + 1))
          case "$ver_val" in
            22.3|22.3.*)
              fail_reasons+=("stale mesa_ver='${ver_val}' (Mesa 22.3.x lacks verified etnaviv disk shader cache; require 24.0.9+)")
              ;;
          esac
          ;;
      esac
    done < "$prof"

    if [ "$sc_count" -ne 1 ] || [ "$sc_val" != "enabled" ]; then
      fail_reasons+=("shader_cache='${sc_val:-<missing>}' (must be exactly 'enabled')")
    fi
    if [ "$ver_count" -gt 1 ]; then
      fail_reasons+=("duplicate mesa_ver entries (${ver_count})")
    fi

    if [ "${#fail_reasons[@]}" -gt 0 ]; then
      local joined
      joined=$(IFS='; '; echo "${fail_reasons[*]}")
      if [ "$allow_stale" = "1" ]; then
        echo "WARNING (${ctx}): ALLOW_STALE_MESA_NO_SHADER_CACHE=1 overriding Mesa gate on ${prof}: ${joined}" >&2
        continue
      fi
      echo "ERROR (${ctx}): Mesa overlay ${prof} failed shader-cache gate: ${joined}. Point ETNAVIV_OVERLAY_DIR at a Mesa 24.0.9+ build (or set ALLOW_STALE_MESA_NO_SHADER_CACHE=1 only for debugging)." >&2
      return 1
    fi

    echo "MESA_OVERLAY_GATE_OK (${ctx}): profile=${prof} mesa_ver=${ver_val:-unknown} shader_cache=${sc_val}"
  done
  return 0
}

if [ "$CHECK_MESA_OVERLAY_ONLY" = "1" ]; then
  validate_mesa_overlay_dir "$CHECK_MESA_OVERLAY_DIR" "cli --check-mesa-overlay"
  exit $?
fi

if [ "$EMIT_STAGE2_OVERLAY_ONLY" = "1" ]; then
  build_stage2_overlay_cpio_gz \
    "$GREENLIGHT_OPTION_A2_BIN" \
    "$MZD_CARRIER_BIN" \
    "$PACK_BUNDLE_KEXEC_KO" \
    "$EMIT_STAGE2_OVERLAY_OUT"
  exit $?
fi

if [ "$EMIT_SLOT_INITRAMFS_ONLY" = "1" ]; then
  build_slot_initramfs_cpio \
    "${SLOT_INITRAMFS_BASE_SRC:-$PACK_BUNDLE_INITRAMFS}" \
    "$SLOT_INITRAMFS_BUSYBOX_BIN" \
    "$SLOT_INITRAMFS_FW_DIR" \
    "$SLOT_INITRAMFS_INIT_SCRIPT" \
    "$EMIT_SLOT_INITRAMFS_OUT"
  exit $?
fi

if [ "$PACK_BASE_BUNDLE_ONLY" = "1" ]; then
  pack_mzd_kit_base_tarball \
    "$MZD_KIT_VERSION" \
    "$PACK_BUNDLE_PROFILE" \
    "$PACK_BUNDLE_ZIMAGE" \
    "$PACK_BUNDLE_DTB" \
    "$PACK_BUNDLE_INITRAMFS" \
    "$PACK_BUNDLE_KEXEC_KO" \
    "$PACK_BUNDLE_OUT" \
    "$PACK_BUNDLE_STAGE1_BIN" \
    "$PACK_BUNDLE_STAGE2_OVERLAY" \
    "$PACK_BUNDLE_SLOT_INITRAMFS"
  exit $?
fi

check_deps() {
  local missing=0
  local ok_count=0

  report_ok()   { printf '  [OK]      %s\n' "$1"; ok_count=$((ok_count + 1)); }
  report_miss() { printf '  [MISSING] %s\n' "$1"; missing=$((missing + 1)); }

  echo "=== Greenlight OS Build Preflight (--check-deps) ==="
  echo "  REPO_DIR               = $REPO_DIR"
  echo "  GREENLIGHT_SYSROOT_DIR = $GREENLIGHT_SYSROOT_DIR"
  echo "  GREENLIGHT_KEXEC_DIR   = $GREENLIGHT_KEXEC_DIR"
  echo "  GREENLIGHT_OUT_DIR     = $GREENLIGHT_OUT_DIR"
  echo "  GREENLIGHT_BLOBS_DIR   = ${GREENLIGHT_BLOBS_DIR:-<unset; checking GREENLIGHT_OUT_DIR>}"
  echo "  GREENLIGHT_IMAGE_TAG   = $IMAGE_TAG"
  echo "  GREENLIGHT_KEXEC_MODE  = $GREENLIGHT_KEXEC_MODE"
  echo "  GREENLIGHT_INITRAMFS_COMPRESS = $GREENLIGHT_INITRAMFS_COMPRESS"
  echo "  GREENLIGHT_KEXEC_MAX_BYTES    = $GREENLIGHT_KEXEC_MAX_BYTES"
  echo "  GREENLIGHT_BENCH_MODE         = $GREENLIGHT_BENCH_MODE"
  echo "  GREENLIGHT_FASTBOOT_PROFILE   = $GREENLIGHT_FASTBOOT_PROFILE"
  echo "  GREENLIGHT_KERNEL_COMP        = $GREENLIGHT_KERNEL_COMP"
  echo "  GREENLIGHT_SYSROOT_PROFILE    = $GREENLIGHT_SYSROOT_PROFILE"
  echo "  MZD_CARRIER_BIN               = ${MZD_CARRIER_BIN:-<build from source>}"
  echo "  GREENLIGHT_ENABLE_OPENH264    = $GREENLIGHT_ENABLE_OPENH264"
  echo "  INCLUDE_ETNAVIV               = $INCLUDE_ETNAVIV"
  echo "  ETNAVIV_OVERLAY_DIR           = $ETNAVIV_OVERLAY_DIR"
  echo "  INCLUDE_SLIM_RADIO            = $INCLUDE_SLIM_RADIO"
  echo "  SLIM_RADIO_OVERLAY_DIR        = $SLIM_RADIO_OVERLAY_DIR"
  echo ""

  case "$GREENLIGHT_SYSROOT_PROFILE" in
    bookworm|trixie) ;;
    *) report_miss "GREENLIGHT_SYSROOT_PROFILE=$GREENLIGHT_SYSROOT_PROFILE (expected bookworm or trixie)" ;;
  esac

  case "$GREENLIGHT_BENCH_MODE" in
    0|1) ;;
    *) report_miss "GREENLIGHT_BENCH_MODE=$GREENLIGHT_BENCH_MODE (expected 0 or 1)" ;;
  esac
  case "$GREENLIGHT_FASTBOOT_PROFILE" in
    0|1) ;;
    *) report_miss "GREENLIGHT_FASTBOOT_PROFILE=$GREENLIGHT_FASTBOOT_PROFILE (expected 0 or 1)" ;;
  esac
  case "$GREENLIGHT_KERNEL_COMP" in
    lz4|gzip) ;;
    *) report_miss "GREENLIGHT_KERNEL_COMP=$GREENLIGHT_KERNEL_COMP (expected lz4 or gzip)" ;;
  esac
  if [ "$GREENLIGHT_FASTBOOT_PROFILE" = "0" ] && [ "$GREENLIGHT_KERNEL_COMP" != "lz4" ]; then
    report_miss "GREENLIGHT_KERNEL_COMP=$GREENLIGHT_KERNEL_COMP requires --fastboot-emmc-boot1 (default SD-only uses lz4)"
  fi
  if [ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ]; then
    if command -v zstd >/dev/null 2>&1; then
      report_ok "host zstd CLI: $(command -v zstd)"
    else
      report_miss "host zstd CLI (required for --fastboot-emmc-boot1 Split-TOOB .cpio.zst compression)"
    fi
  fi
  if [ -n "$GREENLIGHT_CMDLINE_EXTRA" ]; then
    case "$GREENLIGHT_CMDLINE_EXTRA" in
      *[!A-Za-z0-9._=:,/+\ -]*)
        report_miss "GREENLIGHT_CMDLINE_EXTRA contains disallowed characters"
        ;;
    esac
  fi
  for _bval in "$GREENLIGHT_BENCH_ETH0_IP" "$GREENLIGHT_BENCH_ETH0_GW"; do
    [ -n "$_bval" ] || continue
    case "$_bval" in
      *[!A-Za-z0-9._:/+-]*)
        report_miss "GREENLIGHT_BENCH_ETH0_* contains disallowed characters"
        ;;
    esac
  done
  case "$GREENLIGHT_ENABLE_OPENH264" in
    0|1) ;;
    *) report_miss "GREENLIGHT_ENABLE_OPENH264=$GREENLIGHT_ENABLE_OPENH264 (expected 0 or 1)" ;;
  esac
  case "$INCLUDE_SLIM_RADIO" in
    0|1) ;;
    *) report_miss "INCLUDE_SLIM_RADIO=$INCLUDE_SLIM_RADIO (expected 0 or 1)" ;;
  esac
  if [ -n "$MZD_CARRIER_BIN" ]; then
    if [ -f "$MZD_CARRIER_BIN" ] && [ ! -L "$MZD_CARRIER_BIN" ]; then
      if grep -aFq "BT_ADDR_OK" "$MZD_CARRIER_BIN" 2>/dev/null; then
        report_ok "mzd-carrier: $MZD_CARRIER_BIN (bt-addr verified)"
      else
        report_miss "mzd-carrier: $MZD_CARRIER_BIN lacks native bt-addr (BT_ADDR_OK marker missing; rebuild from #47+)"
      fi
    else
      report_miss "mzd-carrier: $MZD_CARRIER_BIN (must be an existing regular file)"
    fi
  fi
  if [ -n "$GREENLIGHT_MZD_BOOT_BIN" ]; then
    if [ -f "$GREENLIGHT_MZD_BOOT_BIN" ] && [ ! -L "$GREENLIGHT_MZD_BOOT_BIN" ]; then
      if python3 - "$GREENLIGHT_MZD_BOOT_BIN" << 'MZD_ELF_PYEOF'
import struct, sys
data = open(sys.argv[1], "rb").read(64)
if len(data) < 52 or data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
    sys.exit(1)
_, e_machine = struct.unpack_from("<HH", data, 16)
sys.exit(0 if e_machine == 40 else 1)
MZD_ELF_PYEOF
      then
        report_ok "mzd-boot: $GREENLIGHT_MZD_BOOT_BIN (ARM32 ELF verified)"
      else
        report_miss "mzd-boot: $GREENLIGHT_MZD_BOOT_BIN must be a 32-bit little-endian ARM ELF"
      fi
    else
      report_miss "mzd-boot: $GREENLIGHT_MZD_BOOT_BIN (must be an existing regular file)"
    fi
  fi
  if [ -n "$GREENLIGHT_OPTION_A2_BIN" ]; then
    if [ -f "$GREENLIGHT_OPTION_A2_BIN" ] && [ ! -L "$GREENLIGHT_OPTION_A2_BIN" ]; then
      if python3 - "$GREENLIGHT_OPTION_A2_BIN" << 'A2_ELF_PYEOF'
import struct, sys
data = open(sys.argv[1], "rb").read()
if len(data) < 52 or data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
    sys.exit(1)
_, e_machine, _, _, e_phoff, _, _, _, e_phentsize, e_phnum = struct.unpack_from("<HHIIIIIHHH", data, 16)
if e_machine != 40 or e_phoff == 0 or e_phnum == 0:
    sys.exit(1)
for i in range(e_phnum):
    off = e_phoff + i * e_phentsize
    if off + 4 > len(data):
        sys.exit(1)
    p_type = struct.unpack_from("<I", data, off)[0]
    if p_type == 3:  # PT_INTERP -> dynamic ELF rejected!
        sys.exit(2)
sys.exit(0)
A2_ELF_PYEOF
      then
        report_ok "option-a2-ffx00: $GREENLIGHT_OPTION_A2_BIN (static ARM32 ELF, 0 PT_INTERP)"
      else
        report_miss "option-a2-ffx00: $GREENLIGHT_OPTION_A2_BIN must be a static 32-bit ARM musl ELF with zero PT_INTERP!"
      fi
    else
      report_miss "option-a2-ffx00: $GREENLIGHT_OPTION_A2_BIN (must be an existing regular file)"
    fi
  elif [ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ]; then
    if command -v docker >/dev/null 2>&1 && docker image inspect "$GREENLIGHT_RUST_IMAGE" >/dev/null 2>&1 && \
       docker run --rm "$GREENLIGHT_RUST_IMAGE" rustup target list --installed 2>/dev/null | grep -Fx "armv7-unknown-linux-musleabihf" >/dev/null 2>&1; then
      report_ok "option-a2-ffx00: will build static ARMv7 musl from boot/crates/mzd-option-a2-ffx00"
    else
      report_miss "option-a2-ffx00: --fastboot-emmc-boot1 requires static ARMv7 musl option-a2-ffx00 (pass --option-a2-bin <MUSL_BIN>; $GREENLIGHT_RUST_IMAGE lacks armv7-unknown-linux-musleabihf)"
    fi
  fi
  # Fork B: mzd-kit-base is 100% CarPlay-free; optional sidecars compose via mzd-pack [[layers]].

  case "$GREENLIGHT_KEXEC_MODE" in
    staged|embedded|both) ;;
    *) report_miss "GREENLIGHT_KEXEC_MODE=$GREENLIGHT_KEXEC_MODE (expected staged, embedded, or both)" ;;
  esac
  case "$GREENLIGHT_INITRAMFS_COMPRESS" in
    none|gzip|xz) ;;
    *) report_miss "GREENLIGHT_INITRAMFS_COMPRESS=$GREENLIGHT_INITRAMFS_COMPRESS (expected none, gzip, or xz)" ;;
  esac
  case "$GREENLIGHT_KEXEC_MAX_BYTES" in
    ''|*[!0-9]*) report_miss "GREENLIGHT_KEXEC_MAX_BYTES=$GREENLIGHT_KEXEC_MAX_BYTES (must be positive integer)" ;;
    *)
      if [ "$GREENLIGHT_KEXEC_MAX_BYTES" -le 0 ]; then
        report_miss "GREENLIGHT_KEXEC_MAX_BYTES must be > 0"
      fi
      ;;
  esac

  echo "-- Docker runtime, images & volumes --"
  if command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
    report_ok "docker daemon reachable"
  else
    report_miss "docker CLI/daemon (install & start Docker before building)"
  fi

  for img in "$GREENLIGHT_RUST_IMAGE" "$GREENLIGHT_KERNEL_IMAGE"; do
    if command -v docker >/dev/null 2>&1 && docker image inspect "$img" >/dev/null 2>&1; then
      report_ok "docker image: $img"
    else
      report_miss "docker image: $img (see docs/building.md)"
    fi
  done

  if [ -d "$GREENLIGHT_KERNEL_VOL" ]; then
    report_ok "kernel build dir: $GREENLIGHT_KERNEL_VOL"
  elif command -v docker >/dev/null 2>&1 && docker volume inspect "$GREENLIGHT_KERNEL_VOL" >/dev/null 2>&1; then
    report_ok "docker volume: $GREENLIGHT_KERNEL_VOL"
  else
    report_miss "docker volume or host dir: $GREENLIGHT_KERNEL_VOL (Linux 7.3.7 build tree)"
  fi

  local rel
  echo "-- Board DTS, Kconfig fragment & offline init scripts (repo) --"
  for rel in \
    "bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    "bsp/mazda-gen1/kernel.fragment" \
    "bsp/mazda-gen1/atod-calibration.json" \
    "bsp/mazda-gen1/mtd-allowlist.json" \
    "bsp/mazda-gen1/patches/0001-coda-add-disable_reorder-param.patch" \
    "bsp/mazda-gen1/patches/0002-imx-uart-honor-cread-rxen-for-half-duplex.patch" \
    "bsp/mazda-gen1/patches/0003-imx-drm-skip-redundant-dp-srm-on-plane-flip.patch" \
    "bsp/mazda-gen1/patches/0004-wlcore-sync-ap-beacon-int-on-enable.patch" \
    "bsp/mazda-gen1/patches/0005-wl12xx-fast-fuse-mac-wake.patch" \
    "bsp/mazda-gen1/patches/0006-arm-compressed-inplace-0x38000000.patch" \
    "bsp/mazda-gen1/patches/0008-bluetooth-hci-ll-fast-baud-fw-download.patch" \
    "bsp/mazda-gen1/patches/0009-arm-compressed-reloc-ibc-initrd-0x1c000000.patch" \
    "bsp/mazda-gen1/patches/0010-mmc-block-mazda-boot1-only-rw.patch" \
    "bsp/mazda-gen1/patches/0011-zstd-decompress-O3.patch" \
    "bsp/mazda-gen1/patches/0012-media-adv7180-adv7182-bt656-4-diff-cvbs.patch" \
    "bsp/mazda-gen1/patches/0013-asoc-fsl-ssi-reset-stale-registers-on-probe.patch" \
    "bsp/mazda-gen1/patches/0014-wlcore-ap-sleep-auth-cam.patch" \
    "bsp/mazda-gen1/patches/0015-clk-imx6q-preserve-live-lvds-pll5.patch" \
    "bsp/mazda-gen1/patches/0016-dma-imx-sdma-reset-on-init-for-kexec.patch" \
    "bsp/mazda-gen1/patches/0017-bluetooth-hci-sync-ti-wl1285-disable-le.patch" \
    "bsp/mazda-gen1/patches/0018-wifi-wlcore-mac80211-strip-ext-capa-ap-ies.patch" \
    "bsp/mazda-gen1/patches/0019-usb-ehci-async-probe-and-skip-companion-rwsem.patch" \
    "bsp/mazda-gen1/patches/0020-wifi-wlcore-sdio-skip-redundant-hw-reset.patch" \
    "bsp/mazda-gen1/patches/0021-arm-compressed-decompress-O3.patch" \
    "bsp/mazda-gen1/patches/0022-spi-imx-silence-expected-pio-enodev-dma.patch" \
    "bsp/mazda-gen1/patches/0023-usb-chipidea-imx-fast-shutdown.patch" \
    "bsp/mazda-gen1/patches/0024-clk-imx6q-mazda-cko2-div-reset.patch" \
    "bsp/mazda-gen1/patches/0025-media-imx-csi-adv7180-fast-bt656-streamon.patch" \
    "bsp/mazda-gen1/init/init" \
    "bsp/mazda-gen1/init/lib-boot-fast.sh" \
    "bsp/mazda-gen1/init/slot-init-c/slot-init.c" \
    "bsp/mazda-gen1/init/lib-runtime.sh" \
    "bsp/mazda-gen1/init/udhcpd-lease-sync.sh" \
    "bsp/mazda-gen1/init/supervise.sh" \
    "bsp/mazda-gen1/init/settle-boot.sh" \
    "bsp/mazda-gen1/init/drive-diag.sh" \
    "bsp/daemons/mzd-vpu/mzd_vpu.cpp" \
    "bsp/daemons/mzd-cam/mzd_cam.c"; do
    if [ -f "$REPO_DIR/$rel" ]; then
      report_ok "board: $rel"
    else
      report_miss "board: $REPO_DIR/$rel"
    fi
  done

  local pf pbase
  for pf in "$REPO_DIR"/bsp/mazda-gen1/patches/*.patch; do
    [ -e "$pf" ] || continue
    pbase="$(basename "$pf")"
    case "$pbase" in
      0001-coda-add-disable_reorder-param.patch|\
      0002-imx-uart-honor-cread-rxen-for-half-duplex.patch|\
      0003-imx-drm-skip-redundant-dp-srm-on-plane-flip.patch|\
      0004-wlcore-sync-ap-beacon-int-on-enable.patch|\
      0005-wl12xx-fast-fuse-mac-wake.patch|\
      0006-arm-compressed-inplace-0x38000000.patch|\
      0008-bluetooth-hci-ll-fast-baud-fw-download.patch|\
      0009-arm-compressed-reloc-ibc-initrd-0x1c000000.patch|\
      0010-mmc-block-mazda-boot1-only-rw.patch|\
      0011-zstd-decompress-O3.patch|\
      0012-media-adv7180-adv7182-bt656-4-diff-cvbs.patch|\
      0013-asoc-fsl-ssi-reset-stale-registers-on-probe.patch|\
      0014-wlcore-ap-sleep-auth-cam.patch|\
      0015-clk-imx6q-preserve-live-lvds-pll5.patch|\
      0016-dma-imx-sdma-reset-on-init-for-kexec.patch|\
      0017-bluetooth-hci-sync-ti-wl1285-disable-le.patch|\
      0018-wifi-wlcore-mac80211-strip-ext-capa-ap-ies.patch|\
      0019-usb-ehci-async-probe-and-skip-companion-rwsem.patch|\
      0020-wifi-wlcore-sdio-skip-redundant-hw-reset.patch|\
      0021-arm-compressed-decompress-O3.patch|\
      0022-spi-imx-silence-expected-pio-enodev-dma.patch|\
      0023-usb-chipidea-imx-fast-shutdown.patch|\
      0024-clk-imx6q-mazda-cko2-div-reset.patch|\
      0025-media-imx-csi-adv7180-fast-bt656-streamon.patch) ;;
      *) report_miss "unregistered kernel patch in bsp/mazda-gen1/patches/: $pbase" ;;
    esac
  done

  if [ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ]; then
    for rel in \
      "bsp/mazda-gen1/imx6q-mazda-cmu-fastboot.dts" \
      "bsp/mazda-gen1/kernel-fastboot.fragment"; do
      if [ -f "$REPO_DIR/$rel" ]; then
        report_ok "fastboot: $rel"
      else
        report_miss "fastboot: $REPO_DIR/$rel"
      fi
    done
  fi

  echo "-- Host sysroot & firmware (GREENLIGHT_SYSROOT_DIR) --"
  if [ "$GREENLIGHT_SYSROOT_PROFILE" = "trixie" ]; then
    if [ -f "$GREENLIGHT_SYSROOT_DIR/arm-tools/rootfs/etc/greenlight-sysroot-profile" ] && \
       grep -Fq "suite=trixie" "$GREENLIGHT_SYSROOT_DIR/arm-tools/rootfs/etc/greenlight-sysroot-profile"; then
      report_ok "sysroot profile: trixie ($GREENLIGHT_SYSROOT_DIR/arm-tools/rootfs/etc/greenlight-sysroot-profile)"
    else
      report_miss "sysroot profile: expected Debian Trixie sysroot at $GREENLIGHT_SYSROOT_DIR (run ./bsp/scripts/build-trixie-sysroot.sh --out \"$GREENLIGHT_SYSROOT_DIR\" first)"
    fi
  fi
  local sysroot_req=(
    "arm-tools/rootfs/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"
    "arm-tools/rootfs/usr/sbin/hostapd"
    "initramfs.cpio.gz"
    "wl128x-fw5/wl128x-fw-5-sr.bin"
    "cmu-bins/lib/firmware/ti-connectivity/wl1271-nvs.bin"
    "cmu-bins/lib/firmware/ti-connectivity/wl128x-nvs.bin"
    "sdma-imx6q.bin"
    "regulatory.db"
    "regulatory.db.p7s"
  )
  if [ "$MZD_ALLOW_NO_PROPRIETARY_FIRMWARE" != "1" ]; then
    sysroot_req+=("cmu-bins/lib/firmware/TI128x_INIT.bts")
  fi
  for rel in "${sysroot_req[@]}"; do
    if [ -e "$GREENLIGHT_SYSROOT_DIR/$rel" ]; then
      report_ok "sysroot: $rel"
    else
      report_miss "sysroot: $GREENLIGHT_SYSROOT_DIR/$rel"
    fi
  done

  if [ "$GREENLIGHT_ENABLE_OPENH264" = "1" ]; then
    local codec_hdr=""
    if [ -d "$GREENLIGHT_SYSROOT_DIR" ]; then
      codec_hdr="$(find "$GREENLIGHT_SYSROOT_DIR" -maxdepth 6 -name codec_api.h 2>/dev/null | head -n 1 || true)"
    fi
    if [ -n "$codec_hdr" ]; then
      report_ok "openh264 header: $codec_hdr"
    else
      report_miss "openh264 header: codec_api.h under $GREENLIGHT_SYSROOT_DIR (required when GREENLIGHT_ENABLE_OPENH264=1)"
    fi
  fi

  echo "-- Soft-kexec trampoline sources (mode: $GREENLIGHT_KEXEC_MODE) --"
  if [ "$GREENLIGHT_KEXEC_MODE" = "staged" ] || [ "$GREENLIGHT_KEXEC_MODE" = "both" ]; then
    if [ -f "$GREENLIGHT_KEXEC_DIR/oc_kexec_jump.c" ] && [ -f "$GREENLIGHT_KEXEC_DIR/oc_kexec_jump_tramp.S" ]; then
      report_ok "kexec(staged): $GREENLIGHT_KEXEC_DIR/oc_kexec_jump.c"
      report_ok "kexec(staged): $GREENLIGHT_KEXEC_DIR/oc_kexec_jump_tramp.S"
    elif [ -f "$REPO_DIR/bsp/mazda-gen1/kexec/oc_kexec_jump.c" ] && [ -f "$REPO_DIR/bsp/mazda-gen1/kexec/oc_kexec_jump_tramp.S" ]; then
      report_ok "kexec(staged): bsp/mazda-gen1/kexec/oc_kexec_jump.c"
      report_ok "kexec(staged): bsp/mazda-gen1/kexec/oc_kexec_jump_tramp.S"
    else
      report_miss "kexec(staged): pair oc_kexec_jump.c + oc_kexec_jump_tramp.S (in GREENLIGHT_KEXEC_DIR or bsp/mazda-gen1/kexec/)"
    fi
  fi
  if [ "$GREENLIGHT_KEXEC_MODE" = "embedded" ] || [ "$GREENLIGHT_KEXEC_MODE" = "both" ]; then
    for rel in "oc_kexec.c" "oc_kexec_tramp.S"; do
      if [ -f "$GREENLIGHT_KEXEC_DIR/$rel" ]; then
        report_ok "kexec(embedded): $rel"
      else
        report_miss "kexec(embedded): $GREENLIGHT_KEXEC_DIR/$rel"
      fi
    done
  fi

  echo "-- Prebuilt runtime blobs (GREENLIGHT_BLOBS_DIR or GREENLIGHT_OUT_DIR) --"
  local blob req_blobs=()
  if [ "$MZD_ALLOW_NO_PROPRIETARY_FIRMWARE" != "1" ]; then
    req_blobs+=("vpu_fw_imx6q_311.bin")
  else
    report_ok "blobs: MZD_ALLOW_NO_PROPRIETARY_FIRMWARE=1 (dry-run mode; omitting vpu_fw_imx6q_311.bin & TI128x_INIT.bts)"
  fi
  if [ "$GREENLIGHT_ENABLE_OPENH264" = "1" ]; then
    req_blobs+=("libopenh264.so.7")
  fi
  if [ "${#req_blobs[@]}" -gt 0 ]; then
    for blob in "${req_blobs[@]}"; do
      if [ -n "$GREENLIGHT_BLOBS_DIR" ] && [ -f "$GREENLIGHT_BLOBS_DIR/$blob" ]; then
        report_ok "blob: $GREENLIGHT_BLOBS_DIR/$blob"
      elif [ -f "$GREENLIGHT_OUT_DIR/$blob" ]; then
        report_ok "blob: $GREENLIGHT_OUT_DIR/$blob"
      else
        report_miss "blob: $blob (place in GREENLIGHT_BLOBS_DIR or GREENLIGHT_OUT_DIR)"
      fi
    done
  fi

  echo ""
  if [ "$missing" -gt 0 ]; then
    echo "PREFLIGHT FAILED: $ok_count ok, $missing missing. See docs/building.md for setup instructions." >&2
    return 1
  fi
  echo "PREFLIGHT OK: all $ok_count build dependencies verified."
  return 0
}

check_deps
if [ "$CHECK_DEPS_ONLY" -eq 1 ]; then
  exit 0
fi

mkdir -p "$GREENLIGHT_OUT_DIR"
if [ -n "$GREENLIGHT_BLOBS_DIR" ]; then
  blob_list=(vpu_fw_imx6q_311.bin libstdc++.so.6 libssl.so.3)
  [ "$GREENLIGHT_ENABLE_OPENH264" = "1" ] && blob_list+=(libopenh264.so.7)
  for blob in "${blob_list[@]}"; do
    src_blob="$GREENLIGHT_BLOBS_DIR/$blob"
    dst_blob="$GREENLIGHT_OUT_DIR/$blob"
    if [ -f "$src_blob" ] && ! [ "$src_blob" -ef "$dst_blob" ]; then
      cp -f "$src_blob" "$dst_blob"
    fi
  done
fi

# Stage optional prebuilt static ARMv7 musl mzd-carrier (else built fresh from source in [1/3])
MZD_CARRIER_PREBUILT=0
if [ -n "$MZD_CARRIER_BIN" ]; then
  dst_boot="$GREENLIGHT_OUT_DIR/mzd-carrier"
  if ! [ "$MZD_CARRIER_BIN" -ef "$dst_boot" ]; then
    cp -f "$MZD_CARRIER_BIN" "$dst_boot"
  fi
  chmod 755 "$dst_boot"
  MZD_CARRIER_PREBUILT=1
  echo "Staged prebuilt mzd-carrier binary: $MZD_CARRIER_BIN"
fi

# Stage optional prebuilt static ARMv7 musl option-a2-ffx00 (for --fastboot-emmc-boot1 zero-USB uninstall)
GREENLIGHT_OPTION_A2_PREBUILT=0
if [ -n "$GREENLIGHT_OPTION_A2_BIN" ]; then
  dst_a2="$GREENLIGHT_OUT_DIR/option-a2-ffx00"
  if ! [ "$GREENLIGHT_OPTION_A2_BIN" -ef "$dst_a2" ]; then
    cp -f "$GREENLIGHT_OPTION_A2_BIN" "$dst_a2"
  fi
  chmod 755 "$dst_a2"
  GREENLIGHT_OPTION_A2_PREBUILT=1
  echo "Staged prebuilt option-a2-ffx00 binary: $GREENLIGHT_OPTION_A2_BIN"
fi

# Stage optional prebuilt ARMv7 mzd-boot binary (Fast USB Live-CD Dev Boot + Stock escape, #65)
MZD_BOOT_PREBUILT=0
if [ -n "$GREENLIGHT_MZD_BOOT_BIN" ]; then
  if [ ! -f "$GREENLIGHT_MZD_BOOT_BIN" ] || [ -L "$GREENLIGHT_MZD_BOOT_BIN" ]; then
    echo "ERROR: --mzd-boot-bin must be an existing regular non-symlink file: $GREENLIGHT_MZD_BOOT_BIN" >&2
    exit 1
  fi
  if ! python3 - "$GREENLIGHT_MZD_BOOT_BIN" << 'MZD_STAGE_ELF_PYEOF'
import struct, sys
data = open(sys.argv[1], "rb").read(64)
if len(data) < 52 or data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
    sys.exit(1)
_, e_machine = struct.unpack_from("<HH", data, 16)
sys.exit(0 if e_machine == 40 else 1)
MZD_STAGE_ELF_PYEOF
  then
    echo "ERROR: --mzd-boot-bin must be a 32-bit little-endian ARM ELF: $GREENLIGHT_MZD_BOOT_BIN" >&2
    exit 1
  fi
  dst_mzd="$GREENLIGHT_OUT_DIR/mzd-boot"
  if ! [ "$GREENLIGHT_MZD_BOOT_BIN" -ef "$dst_mzd" ]; then
    cp -f "$GREENLIGHT_MZD_BOOT_BIN" "$dst_mzd"
  fi
  chmod 755 "$dst_mzd"
  MZD_BOOT_PREBUILT=1
  echo "Staged prebuilt mzd-boot binary: $GREENLIGHT_MZD_BOOT_BIN"
else
  rm -f "$GREENLIGHT_OUT_DIR/mzd-boot"
fi

# Stage optional prebuilt ARMv7 mzdd HAL daemon binary
MZD_MZDD_PREBUILT=0
if [ -n "$MZD_MZDD_BIN" ]; then
  if [ ! -f "$MZD_MZDD_BIN" ] || [ -L "$MZD_MZDD_BIN" ]; then
    echo "ERROR: --mzdd-bin must be an existing regular non-symlink file: $MZD_MZDD_BIN" >&2
    exit 1
  fi
  dst_mzdd="$GREENLIGHT_OUT_DIR/mzdd"
  if ! [ "$MZD_MZDD_BIN" -ef "$dst_mzdd" ]; then
    cp -f "$MZD_MZDD_BIN" "$dst_mzdd"
  fi
  chmod 755 "$dst_mzdd"
  MZD_MZDD_PREBUILT=1
  echo "Staged prebuilt mzdd binary: $MZD_MZDD_BIN"
else
  rm -f "$GREENLIGHT_OUT_DIR/mzdd"
fi

if [ -n "$MZD_GUEST_OVERLAY_DIR" ]; then
  if [ ! -d "$MZD_GUEST_OVERLAY_DIR" ] || [ -L "$MZD_GUEST_OVERLAY_DIR" ]; then
    echo "ERROR: --guest-overlay must be an existing non-symlink directory: $MZD_GUEST_OVERLAY_DIR" >&2
    exit 1
  fi
fi

# Fork B: mzd-kit-base is 100% CarPlay-free; sidecars compose via mzd-pack [[layers]].

DOCKER_EXTRA_ARGS=()
if [ "$INCLUDE_ETNAVIV" = "1" ]; then
  ETNAVIV_CACHED=0
  if [ "$GREENLIGHT_SYSROOT_PROFILE" = "trixie" ]; then
    if [ -f "$ETNAVIV_OVERLAY_DIR/usr/lib/arm-linux-gnueabihf/gbm/dri_gbm.so" ] && \
       [ -n "$(find "$ETNAVIV_OVERLAY_DIR/usr/lib/arm-linux-gnueabihf" -maxdepth 1 -type f -name 'libgallium-*.so' -print -quit 2>/dev/null)" ]; then
      ETNAVIV_CACHED=1
    fi
  else
    if [ -f "$ETNAVIV_OVERLAY_DIR/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so" ]; then
      ETNAVIV_CACHED=1
    fi
  fi
  if [ "$ETNAVIV_CACHED" -eq 0 ]; then
    echo "=== [0/3] Building lean Mesa etnaviv+kmsro userspace (profile: $GREENLIGHT_SYSROOT_PROFILE) ==="
    "$REPO_DIR/bsp/scripts/build-etnaviv-userspace.sh" --profile "$GREENLIGHT_SYSROOT_PROFILE" --mode lean --out "$ETNAVIV_OVERLAY_DIR"
    validate_mesa_overlay_dir "$ETNAVIV_OVERLAY_DIR" "post-build"
  else
    echo "=== [0/3] Reusing cached lean Mesa etnaviv userspace ($GREENLIGHT_SYSROOT_PROFILE) at $ETNAVIV_OVERLAY_DIR ==="
    validate_mesa_overlay_dir "$ETNAVIV_OVERLAY_DIR" "cached overlay pre-check"
  fi
  DOCKER_EXTRA_ARGS+=(-v "$ETNAVIV_OVERLAY_DIR:/etnaviv:ro")
fi

if [ "$INCLUDE_SLIM_RADIO" = "1" ]; then
  if [ ! -f "$SLIM_RADIO_OVERLAY_DIR/usr/bin/dbus-daemon" ] || \
     [ ! -f "$SLIM_RADIO_OVERLAY_DIR/lib/arm-linux-gnueabihf/libdbus-1.so.3" ] || \
     [ ! -f "$SLIM_RADIO_OVERLAY_DIR/usr/libexec/bluetooth/bluetoothd" ] || \
     [ ! -f "$SLIM_RADIO_OVERLAY_DIR/usr/sbin/hostapd" ]; then
    echo "=== [0b/3] Building slim dbus/bluetoothd/hostapd userspace overlay at $SLIM_RADIO_OVERLAY_DIR ==="
    "$REPO_DIR/bsp/scripts/build-slim-radio-userspace.sh" --out "$SLIM_RADIO_OVERLAY_DIR"
  else
    echo "=== [0b/3] Reusing cached slim dbus/bluetoothd/hostapd overlay at $SLIM_RADIO_OVERLAY_DIR ==="
  fi
  DOCKER_EXTRA_ARGS+=(-v "$SLIM_RADIO_OVERLAY_DIR:/slim-radio:ro")
fi
if [ -n "$MZD_GUEST_OVERLAY_DIR" ]; then
  DOCKER_EXTRA_ARGS+=(-v "$MZD_GUEST_OVERLAY_DIR:/guest-overlay:ro")
fi

echo "=== [1/3] Building ARMv7 mzd-kit daemons (mzd-boot, mzd-carrier, mzd-persist, mzd-vpu, mzd-cam, optional mzdd) ==="
RUST_DOCKER_EXTRA=()
if [ -n "$MZD_CARGO_TARGET_DIR" ]; then
  mkdir -p "$MZD_CARGO_TARGET_DIR"
  RUST_DOCKER_EXTRA+=(-v "$MZD_CARGO_TARGET_DIR:/cargo-target" -e CARGO_TARGET_DIR=/cargo-target)
fi
docker run --rm \
  -v "$REPO_DIR:/work" \
  -v "$GREENLIGHT_SYSROOT_DIR:/scratch:ro" \
  -v "$GREENLIGHT_OUT_DIR:/preview" \
  -v "$GREENLIGHT_CARGO_REG_VOL:/usr/local/cargo/registry" \
  -v "$GREENLIGHT_CARGO_GIT_VOL:/usr/local/cargo/git" \
  ${RUST_DOCKER_EXTRA[@]+"${RUST_DOCKER_EXTRA[@]}"} \
  -e GREENLIGHT_STAGE_POSTDRIVE_STA="$GREENLIGHT_STAGE_POSTDRIVE_STA" \
  -e GREENLIGHT_FASTBOOT_PROFILE="$GREENLIGHT_FASTBOOT_PROFILE" \
  -e GREENLIGHT_ENABLE_OPENH264="$GREENLIGHT_ENABLE_OPENH264" \
  -e MZD_CARRIER_PREBUILT="$MZD_CARRIER_PREBUILT" \
  -e GREENLIGHT_OPTION_A2_PREBUILT="$GREENLIGHT_OPTION_A2_PREBUILT" \
  -e MZD_BOOT_PREBUILT="$MZD_BOOT_PREBUILT" \
  -e MZD_MZDD_PREBUILT="$MZD_MZDD_PREBUILT" \
  -e MZD_CARGO_OFFLINE="$MZD_CARGO_OFFLINE" \
  -e HOST_UID="$(id -u)" \
  -e HOST_GID="$(id -g)" \
  -w /work \
  "$GREENLIGHT_RUST_IMAGE" bash -c '
set -euo pipefail
export TZ=UTC LC_ALL=C SOURCE_DATE_EPOCH=0
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_RUSTFLAGS="--remap-path-prefix=/work=/mzd-kit --remap-path-prefix=/usr/local/cargo=/cargo -C debuginfo=0"
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER=rust-lld
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_RUSTFLAGS="--remap-path-prefix=/work=/mzd-kit --remap-path-prefix=/usr/local/cargo=/cargo -C debuginfo=0 -C target-feature=+crt-static -C link-arg=-static"

TGT="${CARGO_TARGET_DIR:-target}"
OFFLINE_FLAG=()
[ "${MZD_CARGO_OFFLINE:-0}" = "1" ] && OFFLINE_FLAG=(--offline)

cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-gnueabihf -p mzd-persist
cp -f "${TGT}"/armv7-unknown-linux-gnueabihf/release/mzd-persist /preview/mzd-persist

if [ "${MZD_MZDD_PREBUILT:-0}" = "1" ]; then
  echo "Using explicitly staged prebuilt /preview/mzdd (skipping source rebuild)"
elif [ -f mzdd/crates/mzdd/Cargo.toml ]; then
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-gnueabihf -p mzdd --bin mzdd
  cp -f "${TGT}"/armv7-unknown-linux-gnueabihf/release/mzdd /preview/mzdd
fi

if [ -f sdk/crates/mzdctl/Cargo.toml ]; then
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-gnueabihf -p mzdctl --bin mzdctl
  cp -f "${TGT}"/armv7-unknown-linux-gnueabihf/release/mzdctl /preview/mzdctl
fi

if [ -f sdk/crates/mzd-check/Cargo.toml ]; then
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-gnueabihf -p mzd-check --bin mzd-check
  cp -f "${TGT}"/armv7-unknown-linux-gnueabihf/release/mzd-check /preview/mzd-check
fi

if [ "${MZD_BOOT_PREBUILT:-0}" = "1" ]; then
  echo "Using explicitly staged prebuilt /preview/mzd-boot (skipping source rebuild)"
elif rustup target list --installed | grep -Fx "armv7-unknown-linux-musleabihf" >/dev/null 2>&1; then
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-musleabihf -p mzd-boot-cli --bin mzd-boot
  cp -f "${TGT}"/armv7-unknown-linux-musleabihf/release/mzd-boot /preview/mzd-boot
else
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-gnueabihf -p mzd-boot-cli --bin mzd-boot
  cp -f "${TGT}"/armv7-unknown-linux-gnueabihf/release/mzd-boot /preview/mzd-boot
fi

rm -f /preview/mzd-carrier-gnu /preview/greenlight-boot-gnu
if [ "${MZD_CARRIER_PREBUILT:-0}" = "1" ]; then
  echo "Using explicitly staged prebuilt /preview/mzd-carrier (skipping source rebuild)"
elif rustup target list --installed | grep -Fx "armv7-unknown-linux-musleabihf" >/dev/null 2>&1; then
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-musleabihf -p mzd-carrier --bin mzd-carrier
  cp -f "${TGT}"/armv7-unknown-linux-musleabihf/release/mzd-carrier /preview/mzd-carrier
else
  echo "[WARN] armv7-unknown-linux-musleabihf unavailable; building dynamic glibc mzd-carrier (pass MZD_CARRIER_BIN=<musl-bin> for Stock 3.0.35 carrier!)" >&2
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-gnueabihf -p mzd-carrier --bin mzd-carrier
  cp -f "${TGT}"/armv7-unknown-linux-gnueabihf/release/mzd-carrier /preview/mzd-carrier
fi

if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  if [ "${GREENLIGHT_OPTION_A2_PREBUILT:-0}" = "1" ]; then
    echo "Using explicitly staged prebuilt /preview/option-a2-ffx00 (skipping source rebuild)"
  elif [ -f boot/crates/mzd-option-a2-ffx00/Cargo.toml ] && rustup target list --installed | grep -Fx "armv7-unknown-linux-musleabihf" >/dev/null 2>&1; then
    cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release -p mzd-option-a2-ffx00 --target armv7-unknown-linux-musleabihf --bin option-a2-ffx00
    cp -f "${TGT}"/armv7-unknown-linux-musleabihf/release/option-a2-ffx00 /preview/option-a2-ffx00
  else
    echo "ERROR: --fastboot-emmc-boot1 requires static ARMv7 musl option-a2-ffx00 (no dynamic glibc fallback! Pass --option-a2-bin <MUSL_BIN> or install armv7-unknown-linux-musleabihf)." >&2
    exit 1
  fi
fi

if [ "${GREENLIGHT_ENABLE_OPENH264:-0}" = "1" ]; then
  INC=$(dirname $(dirname $(find /scratch /usr -name codec_api.h 2>/dev/null | head -n 1)))
  arm-linux-gnueabihf-g++ -O3 -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard \
    -ffile-prefix-map=/work=/mzd-kit -Wl,--build-id=none \
    -fno-exceptions -fno-rtti -Wall -Wextra -Werror -DMZD_ENABLE_OPENH264=1 -I"$INC" \
    bsp/daemons/mzd-vpu/mzd_vpu.cpp \
    -o /preview/mzd-vpu \
    -L/preview -l:libopenh264.so.7 -lpthread
else
  arm-linux-gnueabihf-g++ -Os -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard \
    -ffile-prefix-map=/work=/mzd-kit -Wl,--build-id=none \
    -fno-exceptions -fno-rtti -ffunction-sections -fdata-sections -Wl,--gc-sections -Wall -Wextra -Werror \
    bsp/daemons/mzd-vpu/mzd_vpu.cpp \
    -o /preview/mzd-vpu \
    -lpthread
fi
arm-linux-gnueabihf-gcc -std=c11 -O2 -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard \
  -ffile-prefix-map=/work=/mzd-kit -Wl,--build-id=none \
  -ffunction-sections -fdata-sections -Wl,--gc-sections -Wall -Wextra -Werror \
  bsp/daemons/mzd-cam/mzd_cam.c \
  -o /preview/mzd-cam
ls -lh /preview/mzd-boot /preview/mzd-carrier /preview/mzd-persist /preview/mzd-vpu /preview/mzd-cam $([ -f /preview/mzdd ] && echo /preview/mzdd) $([ -f /preview/mzdctl ] && echo /preview/mzdctl) $([ -f /preview/mzd-check ] && echo /preview/mzd-check)
'

KEXEC_MOUNT_DIR="$REPO_DIR/bsp/mazda-gen1/kexec"
if [ -d "$GREENLIGHT_KEXEC_DIR" ]; then
  KEXEC_MOUNT_DIR="$GREENLIGHT_KEXEC_DIR"
fi

echo "=== [2/3] Packing single-stage initramfs + userspace overlay + Linux 7.3.7 zImage/DTB/kexec ==="
docker run --rm \
  -v "$GREENLIGHT_KERNEL_VOL:/build" \
  -v "$REPO_DIR:/gl:ro" \
  -v "$GREENLIGHT_SYSROOT_DIR:/scratch:ro" \
  -v "$KEXEC_MOUNT_DIR:/kexec:ro" \
  -v "$GREENLIGHT_OUT_DIR:/preview" \
  "${DOCKER_EXTRA_ARGS[@]}" \
  -e IMAGE_TAG="$IMAGE_TAG" \
  -e INCLUDE_ETNAVIV="$INCLUDE_ETNAVIV" \
  -e ALLOW_STALE_MESA_NO_SHADER_CACHE="$ALLOW_STALE_MESA_NO_SHADER_CACHE" \
  -e INCLUDE_SLIM_RADIO="$INCLUDE_SLIM_RADIO" \
  -e GREENLIGHT_SYSROOT_PROFILE="$GREENLIGHT_SYSROOT_PROFILE" \
  -e GREENLIGHT_STAGE_POSTDRIVE_STA="$GREENLIGHT_STAGE_POSTDRIVE_STA" \
  -e GREENLIGHT_KEXEC_MODE="$GREENLIGHT_KEXEC_MODE" \
  -e GREENLIGHT_INITRAMFS_COMPRESS="$GREENLIGHT_INITRAMFS_COMPRESS" \
  -e GREENLIGHT_KEXEC_MAX_BYTES="$GREENLIGHT_KEXEC_MAX_BYTES" \
  -e GREENLIGHT_BENCH_MODE="$GREENLIGHT_BENCH_MODE" \
  -e GREENLIGHT_FASTBOOT_PROFILE="$GREENLIGHT_FASTBOOT_PROFILE" \
  -e GREENLIGHT_KERNEL_COMP="$GREENLIGHT_KERNEL_COMP" \
  -e GREENLIGHT_BENCH_ETH0_IP="$GREENLIGHT_BENCH_ETH0_IP" \
  -e GREENLIGHT_BENCH_ETH0_GW="$GREENLIGHT_BENCH_ETH0_GW" \
  -e GREENLIGHT_CMDLINE_EXTRA="$GREENLIGHT_CMDLINE_EXTRA" \
  -e GREENLIGHT_ENABLE_OPENH264="$GREENLIGHT_ENABLE_OPENH264" \
  -e MZD_ALLOW_NO_PROPRIETARY_FIRMWARE="$MZD_ALLOW_NO_PROPRIETARY_FIRMWARE" \
  -e HOST_UID="$(id -u)" \
  -e HOST_GID="$(id -g)" \
  "$GREENLIGHT_KERNEL_IMAGE" bash -c '
set -euo pipefail
export TZ=UTC LC_ALL=C SOURCE_DATE_EPOCH=0
export KBUILD_BUILD_TIMESTAMP="1970-01-01 00:00:00 UTC"
export KBUILD_BUILD_USER=mzd-kit
export KBUILD_BUILD_HOST=mzd-kit
export KBUILD_BUILD_VERSION=1
ROOT=/scratch/arm-tools/rootfs

# --- A. Intermediate ARMv7 userspace staging ($OVL -> copied into single-stage RAM initramfs) ---
OVL=/tmp/ovl-stage
rm -rf "$OVL"
mkdir -p "$OVL"/{usr/bin,usr/sbin,usr/libexec/bluetooth,usr/share,lib/arm-linux-gnueabihf,usr/lib/arm-linux-gnueabihf,etc/dbus-1/system.d}

for b in usr/bin/amixer usr/bin/aplay usr/bin/bluetoothctl \
         usr/bin/media-ctl usr/bin/v4l2-ctl usr/bin/dbus-daemon usr/bin/iw \
         usr/sbin/hostapd usr/sbin/wpa_supplicant usr/libexec/bluetooth/bluetoothd; do
  [ -f "$ROOT/$b" ] && cp -L "$ROOT/$b" "$OVL/$b" && chmod 755 "$OVL/$b"
done

# Overlay slim cross-built dbus-daemon, libdbus-1, bluetoothd, and CONFIG_TLS=internal hostapd (#50)
# so the RAM initramfs never pulls libsystemd/libgcrypt/libzstd/liblz4/libdw/libnl-route!
if [ "${INCLUDE_SLIM_RADIO:-1}" = "1" ]; then
  for sb in usr/bin/dbus-daemon usr/libexec/bluetooth/bluetoothd usr/sbin/hostapd lib/arm-linux-gnueabihf/libdbus-1.so.3; do
    if [ ! -f "/slim-radio/$sb" ]; then
      echo "ERROR: INCLUDE_SLIM_RADIO=1 but /slim-radio/$sb is missing!" >&2
      exit 1
    fi
    cp -f "/slim-radio/$sb" "$OVL/$sb"
    chmod 755 "$OVL/$sb"
  done
  echo "Applied slim radio/dbus overlay to sysroot stage (zero systemd/gcrypt/dw/OpenSSL in dbus/bluez/hostapd)"
fi

# Optional Post-1.0 (#4) STA Firewall + HTTPS OTA userspace staging (strictly opt-in; default OFF!)
# Uses jailed sysroot symlink resolution in Python so absolute symlinks inside $ROOT
# (e.g. Debian /etc/alternatives/iptables -> /usr/sbin/iptables-nft) NEVER escape to the host OS!
if [ "${GREENLIGHT_STAGE_POSTDRIVE_STA:-0}" = "1" ]; then
  python3 - "$OVL" "$ROOT" << "STA_PYEOF"
import os, shutil, sys

stage, root = sys.argv[1], sys.argv[2]
root_real = os.path.realpath(root)

def resolve_jailed(rel_path):
    cur = os.path.normpath(os.path.join(root_real, rel_path.lstrip("/")))
    for _ in range(16):
        if not (cur == root_real or cur.startswith(root_real + os.sep)):
            return None
        if not os.path.islink(cur):
            real_cur = os.path.realpath(cur)
            if (real_cur == root_real or real_cur.startswith(root_real + os.sep)) and os.path.isfile(real_cur):
                return real_cur
            return None
        target = os.readlink(cur)
        if os.path.isabs(target):
            cur = os.path.normpath(os.path.join(root_real, target.lstrip("/")))
        else:
            cur = os.path.normpath(os.path.join(os.path.dirname(cur), target))
    return None

def stage_file(rel_src, rel_dst, mode):
    resolved = resolve_jailed(rel_src)
    if not resolved:
        return False
    dst = os.path.join(stage, rel_dst.lstrip("/"))
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    if os.path.lexists(dst):
        os.unlink(dst)
    shutil.copy2(resolved, dst)
    os.chmod(dst, mode)
    return True

# 1. Required wpa_supplicant, curl, iw, & hostapd binaries
if not stage_file("usr/sbin/wpa_supplicant", "usr/sbin/wpa_supplicant", 0o755):
    raise SystemExit(f"ERROR: --with-postdrive-sta requires usr/sbin/wpa_supplicant in {root}")
if not stage_file("usr/bin/curl", "usr/bin/curl", 0o755):
    raise SystemExit(f"ERROR: --with-postdrive-sta requires usr/bin/curl in {root}")
if not (stage_file("usr/bin/iw", "usr/bin/iw", 0o755) or stage_file("usr/sbin/iw", "usr/bin/iw", 0o755)):
    raise SystemExit(f"ERROR: --with-postdrive-sta requires usr/bin/iw (or usr/sbin/iw) in {root}")
if not stage_file("usr/sbin/hostapd", "usr/sbin/hostapd", 0o755):
    raise SystemExit(f"ERROR: --with-postdrive-sta requires usr/sbin/hostapd in {root}")

# 2. iptables / xtables multi-call binaries (strictly jailed to ARMv7 sysroot)
have_nft = stage_file("usr/sbin/xtables-nft-multi", "usr/sbin/xtables-nft-multi", 0o755)
have_leg = stage_file("usr/sbin/xtables-legacy-multi", "usr/sbin/xtables-legacy-multi", 0o755)
sbin_dir = os.path.join(stage, "usr/sbin")
os.makedirs(sbin_dir, exist_ok=True)
if have_nft:
    for link_name in ("iptables-nft",):
        lp = os.path.join(sbin_dir, link_name)
        if os.path.lexists(lp): os.unlink(lp)
        os.symlink("xtables-nft-multi", lp)
if have_leg:
    for link_name in ("iptables-legacy",):
        lp = os.path.join(sbin_dir, link_name)
        if os.path.lexists(lp): os.unlink(lp)
        os.symlink("xtables-legacy-multi", lp)
ipt_link = os.path.join(sbin_dir, "iptables")
if have_nft or have_leg:
    if os.path.lexists(ipt_link): os.unlink(ipt_link)
    os.symlink("xtables-nft-multi" if have_nft else "xtables-legacy-multi", ipt_link)
elif not (stage_file("usr/sbin/iptables", "usr/sbin/iptables", 0o755) or stage_file("sbin/iptables", "usr/sbin/iptables", 0o755)):
    raise SystemExit(f"ERROR: --with-postdrive-sta requires iptables/xtables binaries in {root}")

# 3. xtables match plugins (conntrack, state, udp, tcp, standard, etc.)
xt_dst_dir = os.path.join(stage, "usr/lib/arm-linux-gnueabihf/xtables")
os.makedirs(xt_dst_dir, exist_ok=True)
seen_xt = set()
for xt_rel_dir in ("usr/lib/arm-linux-gnueabihf/xtables", "lib/arm-linux-gnueabihf/xtables"):
    xt_src_dir = os.path.join(root_real, xt_rel_dir)
    if not os.path.isdir(xt_src_dir):
        continue
    for fname in sorted(os.listdir(xt_src_dir)):
        if fname in seen_xt:
            continue
        if (fname.startswith("libxt_") or fname.startswith("libipt_")) and fname.endswith(".so"):
            if stage_file(os.path.join(xt_rel_dir, fname), os.path.join("usr/lib/arm-linux-gnueabihf/xtables", fname), 0o755):
                seen_xt.add(fname)
if not seen_xt:
    raise SystemExit(f"ERROR: --with-postdrive-sta requires xtables match plugins (libxt_*.so/libipt_*.so) in {root}")

# 4. /etc/ssl/certs/ca-certificates.crt staged as a non-empty regular file (O_NOFOLLOW compatible)
ca_resolved = resolve_jailed("etc/ssl/certs/ca-certificates.crt")
if not ca_resolved or os.path.getsize(ca_resolved) == 0:
    raise SystemExit(f"ERROR: --with-postdrive-sta requires non-empty etc/ssl/certs/ca-certificates.crt in {root}")
stage_file("etc/ssl/certs/ca-certificates.crt", "etc/ssl/certs/ca-certificates.crt", 0o644)

# 5. Optional fallback standalone ARMv7 udhcpc binary (if initramfs busybox omits udhcpc applet)
have_sysroot_udhcpc = False
for udh_rel in ("usr/sbin/udhcpc", "sbin/udhcpc", "usr/bin/udhcpc", "bin/udhcpc"):
    if stage_file(udh_rel, "usr/sbin/udhcpc", 0o755):
        have_sysroot_udhcpc = True
        break

print(f"Staged opt-in #4 Post-Drive STA/OTA tools (nft={have_nft} legacy={have_leg} xtables_plugins={len(seen_xt)} sysroot_udhcpc={have_sysroot_udhcpc})")
STA_PYEOF

  mkdir -p "$OVL/usr/share/udhcpc"
  cat > "$OVL/usr/share/udhcpc/default.script" << "UDHCPC_SCRIPT_EOF"
#!/bin/sh
# Minimal hardened POSIX BusyBox udhcpc hook for Greenlight OS post-drive STA (#4).
set -u
[ -n "${1:-}" ] && [ -n "${interface:-}" ] || exit 0
case "$interface" in
  *[!A-Za-z0-9_.-]*) exit 1 ;;
esac

case "$1" in
  deconfig)
    del_i=0
    while [ "$del_i" -lt 8 ] && ip -4 route del default dev "$interface" 2>/dev/null; do
      del_i=$((del_i + 1))
    done
    ip -4 addr flush dev "$interface" 2>/dev/null || true
    ip link set dev "$interface" up 2>/dev/null || true
    ;;
  bound|renew)
    [ -n "${ip:-}" ] || exit 1
    case "$ip" in
      *[!0-9.]*) exit 1 ;;
    esac
    ip -4 addr flush dev "$interface" 2>/dev/null || true
    cidr="${mask:-}"
    case "$cidr" in
      *[!0-9]*) cidr="" ;;
    esac
    bcast_val="${broadcast:-}"
    case "$bcast_val" in
      *[!0-9.]*) bcast_val="" ;;
    esac
    if [ -n "$cidr" ]; then
      if [ -n "$bcast_val" ]; then
        ip -4 addr add "${ip}/${cidr}" broadcast "$bcast_val" dev "$interface"
      else
        ip -4 addr add "${ip}/${cidr}" dev "$interface"
      fi
    elif [ -n "${subnet:-}" ]; then
      case "$subnet" in
        *[!0-9.]*) exit 1 ;;
      esac
      if [ -n "$bcast_val" ]; then
        ifconfig "$interface" "$ip" netmask "$subnet" broadcast "$bcast_val" up
      else
        ifconfig "$interface" "$ip" netmask "$subnet" up
      fi
    else
      ip -4 addr add "${ip}/24" dev "$interface"
    fi
    if [ -n "${router:-}" ]; then
      del_i=0
      while [ "$del_i" -lt 8 ] && ip -4 route del default dev "$interface" 2>/dev/null; do
        del_i=$((del_i + 1))
      done
      for r in $router; do
        case "$r" in
          *[!0-9.]*) continue ;;
        esac
        if ip -4 route add default via "$r" dev "$interface" 2>/dev/null; then
          break
        fi
      done
    fi
    if [ -n "${dns:-}" ]; then
      tmp_rc="/etc/resolv.conf.udhcpc.$$"
      : > "$tmp_rc"
      cnt=0
      for ns in $dns; do
        case "$ns" in
          *[!0-9.]*) continue ;;
        esac
        printf "nameserver %s\n" "$ns" >> "$tmp_rc"
        cnt=$((cnt + 1))
        [ "$cnt" -ge 3 ] && break
      done
      if [ "$cnt" -gt 0 ]; then
        chmod 644 "$tmp_rc" 2>/dev/null || true
        mv -f "$tmp_rc" /etc/resolv.conf
      else
        rm -f "$tmp_rc"
      fi
    fi
    ;;
esac
exit 0
UDHCPC_SCRIPT_EOF
  chmod 755 "$OVL/usr/share/udhcpc/default.script"

  for post_bin in greenlight-sync greenlight-mazda-atod; do
    cp -f "/preview/$post_bin" "$OVL/usr/bin/$post_bin"
    chmod 755 "$OVL/usr/bin/$post_bin"
  done
fi
ln -sf ../libexec/bluetooth/bluetoothd "$OVL/usr/sbin/bluetoothd"
LD_LINUX=""
for d in "$ROOT/lib/arm-linux-gnueabihf" "$ROOT/usr/lib/arm-linux-gnueabihf"; do
  if [ -e "$d/ld-linux-armhf.so.3" ]; then
    LD_LINUX="$d/ld-linux-armhf.so.3"
    break
  fi
done
if [ -z "$LD_LINUX" ]; then
  echo "ERROR: Missing ld-linux-armhf.so.3 in $ROOT" >&2
  exit 1
fi
cp -L "$LD_LINUX" "$OVL/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"
chmod 755 "$OVL/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"
ln -sf arm-linux-gnueabihf/ld-linux-armhf.so.3 "$OVL/lib/ld-linux-armhf.so.3"

if [ "${GREENLIGHT_SYSROOT_PROFILE:-bookworm}" = "trixie" ]; then
  [ "${GREENLIGHT_ENABLE_OPENH264:-0}" = "1" ] && [ -f "/preview/libopenh264.so.7" ] && cp -f "/preview/libopenh264.so.7" "$OVL/lib/arm-linux-gnueabihf/libopenh264.so.7" && chmod 755 "$OVL/lib/arm-linux-gnueabihf/libopenh264.so.7"
  for lib in libstdc++.so.6 libssl.so.3; do
    for d in "$ROOT/usr/lib/arm-linux-gnueabihf" "$ROOT/lib/arm-linux-gnueabihf" "/preview"; do
      if [ -e "$d/$lib" ]; then
        cp -L "$d/$lib" "$OVL/lib/arm-linux-gnueabihf/$lib" && chmod 755 "$OVL/lib/arm-linux-gnueabihf/$lib"
        break
      fi
    done
  done
  [ -f "$ROOT/etc/greenlight-sysroot-profile" ] && mkdir -p "$OVL/etc" && cp -f "$ROOT/etc/greenlight-sysroot-profile" "$OVL/etc/greenlight-sysroot-profile"
else
  ovl_libs=(libstdc++.so.6 libssl.so.3)
  [ "${GREENLIGHT_ENABLE_OPENH264:-0}" = "1" ] && ovl_libs+=(libopenh264.so.7)
  for lib in "${ovl_libs[@]}"; do
    [ -f "/preview/$lib" ] && cp -f "/preview/$lib" "$OVL/lib/arm-linux-gnueabihf/$lib" && chmod 755 "$OVL/lib/arm-linux-gnueabihf/$lib"
  done
fi
for tool in mzd-persist mzd-vpu mzd-cam mzdctl mzd-check; do
  [ -f "/preview/$tool" ] && cp -f "/preview/$tool" "$OVL/usr/bin/$tool" && chmod 755 "$OVL/usr/bin/$tool"
done
[ -f "$OVL/usr/bin/aplay" ] && ln -sf aplay "$OVL/usr/bin/arecord"
if [ -f /preview/mzd-carrier ]; then
  cp -f /preview/mzd-carrier "$OVL/usr/bin/mzd-carrier" && chmod 755 "$OVL/usr/bin/mzd-carrier"
fi

for extra in libnss_files.so.2 libnss_dns.so.2; do
  for d in "$ROOT/lib/arm-linux-gnueabihf" "$ROOT/usr/lib/arm-linux-gnueabihf"; do
    if [ -e "$d/$extra" ]; then
      cp -L "$d/$extra" "$OVL/lib/arm-linux-gnueabihf/$extra" && chmod 755 "$OVL/lib/arm-linux-gnueabihf/$extra"
      break
    fi
  done
done

python3 - "$OVL" "$ROOT" "${GREENLIGHT_SYSROOT_PROFILE:-bookworm}" << "PYEOF"
import os, re, shutil, subprocess, sys
stage, root, profile = sys.argv[1], sys.argv[2], sys.argv[3]
root_real = os.path.realpath(root)
search_dirs = [os.path.join(root, "lib/arm-linux-gnueabihf"), os.path.join(root, "usr/lib/arm-linux-gnueabihf")]
bins = []
for rel_dir in ("usr/bin", "usr/sbin", "usr/libexec/bluetooth", "usr/lib/arm-linux-gnueabihf/xtables"):
    d = os.path.join(stage, rel_dir)
    if not os.path.isdir(d):
        continue
    for name in sorted(os.listdir(d)):
        p = os.path.join(d, name)
        if os.path.isfile(p) and not os.path.islink(p):
            bins.append(p)
def resolve_in_root(path):
    cur = path
    for _ in range(16):
        if not os.path.islink(cur):
            real_cur = os.path.realpath(cur)
            if real_cur == root_real or real_cur.startswith(root_real + os.sep):
                return cur if os.path.isfile(cur) else None
            return None
        target = os.readlink(cur)
        if os.path.isabs(target):
            cur = os.path.normpath(os.path.join(root, target.lstrip("/")))
        else:
            cur = os.path.normpath(os.path.join(os.path.dirname(cur), target))
    return None
def needed(path):
    try:
        out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-d", path], text=True, stderr=subprocess.DEVNULL)
    except subprocess.CalledProcessError:
        return []
    return [line.split("[")[1].split("]")[0] for line in out.splitlines() if "(NEEDED)" in line and "[" in line]
stage_lib_dir = os.path.join(stage, "lib/arm-linux-gnueabihf")
prestaged = [os.path.join(stage_lib_dir, f) for f in sorted(os.listdir(stage_lib_dir)) if os.path.isfile(os.path.join(stage_lib_dir, f))]
queue, copied = list(bins) + prestaged, set(os.path.basename(p) for p in prestaged)
while queue:
    cur = queue.pop()
    for lib in needed(cur):
        if lib in copied or lib.startswith("ld-linux"): continue
        dst = os.path.join(stage_lib_dir, lib)
        if os.path.exists(dst):
            copied.add(lib)
            queue.append(dst)
            continue
        found = None
        for d in search_dirs:
            cand = os.path.join(d, lib)
            if os.path.exists(cand) or os.path.islink(cand):
                found = resolve_in_root(cand)
                if found:
                    break
        if not found: continue
        shutil.copy2(found, dst)
        os.chmod(dst, 0o755)
        copied.add(lib)
        queue.append(dst)
if profile == "trixie":
    def get_verdef(path):
        out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", path], text=True, stderr=subprocess.DEVNULL)
        in_def, defs = False, set()
        for line in out.splitlines():
            if "Version definition section" in line: in_def = True; continue
            if "Version needs section" in line or "Version symbols section" in line: in_def = False; continue
            if in_def:
                m = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
                if m: defs.add(m.group(1))
        return defs
    verdef_cache, miss_libs, miss_vers = {}, [], []
    all_elfs = list(bins) + [os.path.join(stage_lib_dir, f) for f in sorted(os.listdir(stage_lib_dir)) if os.path.isfile(os.path.join(stage_lib_dir, f))]
    for elf in all_elfs:
        for lib in needed(elf):
            if lib.startswith("ld-linux"): continue
            if not os.path.exists(os.path.join(stage_lib_dir, lib)):
                miss_libs.append(f"{lib}(by {os.path.basename(elf)})")
        out_v = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", elf], text=True, stderr=subprocess.DEVNULL)
        in_need, cur_file = False, None
        for line in out_v.splitlines():
            if "Version needs section" in line: in_need = True; continue
            if "Version definition section" in line or "Version symbols section" in line: in_need = False; continue
            if not in_need: continue
            fm = re.search(r"File:\s+(\S+)", line)
            if fm: cur_file = fm.group(1); continue
            nm = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
            if nm and cur_file:
                lp = os.path.join(stage_lib_dir, cur_file)
                if os.path.isfile(lp):
                    if cur_file not in verdef_cache:
                        verdef_cache[cur_file] = get_verdef(lp)
                    if nm.group(1) not in verdef_cache[cur_file]:
                        miss_vers.append(f"{cur_file}:{nm.group(1)}(by {os.path.basename(elf)})")
    if miss_libs:
        raise SystemExit("ERROR: Unresolved DT_NEEDED in Trixie userspace stage: " + " ".join(sorted(set(miss_libs))))
    if miss_vers:
        raise SystemExit("ERROR: Unresolved VERNEED in Trixie userspace stage: " + " ".join(sorted(set(miss_vers))))
print(f"Offline sysroot bins={len(bins)} libs={len(copied)} profile={profile}")
PYEOF

cp -a "$ROOT/usr/share/alsa" "$OVL/usr/share/" 2>/dev/null || true
cp -a "$ROOT/usr/share/dbus-1" "$OVL/usr/share/" 2>/dev/null || true
cp -a "$ROOT/etc/dbus-1" "$OVL/etc/" 2>/dev/null || true
printf "schema=1\nimage_tag=%s\n" "$IMAGE_TAG" > "$OVL/etc/mzd-sysroot"
chmod -R a+rX "$OVL/usr/share" "$OVL/etc/dbus-1" "$OVL/etc/mzd-sysroot"

# --- B. Single-stage RAM-resident initramfs (100% self-contained, CarPlay-free mzd-kit-base!) ---
STAGE=/tmp/initramfs-stage
rm -rf "$STAGE"
mkdir -p "$STAGE"/{bin,sbin,usr/bin,usr/sbin,usr/libexec/bluetooth,etc/dbus-1,etc/mzd/init,etc/mzd/services.d,lib/arm-linux-gnueabihf,lib/stock,usr/lib/arm-linux-gnueabihf,run/dbus,run/mzd,run/mzd-init,var/run/hostapd,var/lib/bluetooth,var/lib/mzd/guest,var/lib/misc,dev/shm,proc,sys/kernel/debug,tmp,mnt/cmuboot,mnt/liveusb,mnt/usb,lib/firmware/ti-connectivity,lib/firmware/vpu,lib/firmware/imx/sdma}
chmod 750 "$STAGE/run/mzd"
chmod 700 "$STAGE/run/mzd-init" "$STAGE/var/lib/mzd" "$STAGE/var/lib/mzd/guest"
ln -sf ../../run/dbus "$STAGE/var/run/dbus"
ln -sf ../run/mzd-init/timezone "$STAGE/etc/TZ"

mkdir -p /tmp/base-ir
gzip -dc /scratch/initramfs.cpio.gz | (cd /tmp/base-ir && cpio -id >/dev/null 2>&1)
cp -a /tmp/base-ir/bin/busybox "$STAGE/bin/busybox"
chmod 755 "$STAGE/bin/busybox"

for app in sh ash ls cat echo printf date mount umount mkdir rm cp mv chmod chown ln sleep usleep \
           dmesg ps kill killall pidof grep head tail sed awk tr cut wc sort uniq sync dd hwclock \
           timeout touch stat readlink basename dirname env mktemp test \
           ip ifconfig route ping udhcpd dumpleases telnetd wget gunzip gzip zcat cpio httpd \
           uname devmem i2cdetect i2cget i2cset i2cdump poweroff reboot mknod df free top seq find strings xargs od \
           renice switch_root sha256sum; do
  ln -sf busybox "$STAGE/bin/$app"
done
ln -sf busybox "$STAGE/bin/["
# Fail-closed check: Path A mmcblk0p3 switch_root and PID-1 handoff require switch_root & sha256sum applets in busybox.
python3 - "$STAGE/bin/busybox" << "REQ_APPLETS_PYEOF"
import sys
data = open(sys.argv[1], "rb").read()
missing = [app for app in ("switch_root", "sha256sum") if (b"\x00" + app.encode("ascii") + b"\x00") not in data]
if missing:
    raise SystemExit("ERROR: initramfs busybox missing required Path A applets: " + ", ".join(missing))
REQ_APPLETS_PYEOF
# Issue #4 P1-3: Link BusyBox udhcpc applet when present; fail closed under --with-postdrive-sta if unavailable.
if python3 - "$STAGE/bin/busybox" << "UDHCPC_PYEOF"
import sys
data = open(sys.argv[1], "rb").read()
sys.exit(0 if b"\x00udhcpc\x00" in data else 1)
UDHCPC_PYEOF
then
  ln -sf busybox "$STAGE/bin/udhcpc"
elif [ "${GREENLIGHT_STAGE_POSTDRIVE_STA:-0}" = "1" ] && [ ! -x "$OVL/usr/sbin/udhcpc" ]; then
  echo "ERROR: --with-postdrive-sta requires udhcpc (absent from initramfs busybox and ARMv7 sysroot)" >&2
  exit 1
fi
# Link BusyBox nice/renice strictly from the real BusyBox applet_names table (never raw
# \x00nice\x00 substring matching, which falsely matches ps nice column header in
# Debian Bookworm busybox-static where nice is omitted and renice is compiled in!).
python3 - "$STAGE/bin/busybox" "$STAGE/bin" << "NICE_PYEOF"
import os, sys
data = open(sys.argv[1], "rb").read()
bin_dir = sys.argv[2]
start = data.find(b"\x00[\x00[[\x00")
if start == -1:
    raise SystemExit("ERROR: unable to locate BusyBox applet_names table in " + sys.argv[1])
end = data.find(b"\x00\x00", start + 1)
if end == -1:
    raise SystemExit("ERROR: unterminated BusyBox applet_names table in " + sys.argv[1])
applets = set(data[start + 1:end].decode("ascii", "replace").split("\x00"))
has_nice = "nice" in applets
has_renice = "renice" in applets
has_dumpleases = "dumpleases" in applets
if not has_nice and not has_renice:
    raise SystemExit("ERROR: initramfs busybox compiles neither nice nor renice applet for run_low_prio")
if not has_dumpleases:
    raise SystemExit("ERROR: initramfs busybox omits dumpleases applet required by udhcpd-lease-sync.sh")
if has_nice:
    dst = os.path.join(bin_dir, "nice")
    if os.path.lexists(dst):
        os.unlink(dst)
    os.symlink("busybox", dst)
if not has_renice:
    dst = os.path.join(bin_dir, "renice")
    if os.path.lexists(dst):
        os.unlink(dst)
NICE_PYEOF

# Minimal glibc runtime for single-stage /bin/mzdd, /bin/mzd-guest, & /bin/mzd-carrier (UsrMerge-safe!)
cp -L "$LD_LINUX" "$STAGE/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"
chmod 755 "$STAGE/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"
ln -sf arm-linux-gnueabihf/ld-linux-armhf.so.3 "$STAGE/lib/ld-linux-armhf.so.3"
for lib in libc.so.6 libm.so.6 libgcc_s.so.1; do
  for d in "$ROOT/lib/arm-linux-gnueabihf" "$ROOT/usr/lib/arm-linux-gnueabihf"; do
    if [ -e "$d/$lib" ]; then
      cp -L "$d/$lib" "$STAGE/lib/arm-linux-gnueabihf/$lib"
      chmod 755 "$STAGE/lib/arm-linux-gnueabihf/$lib"
      break
    fi
  done
done

if [ -f /preview/mzdd ] && [ ! -L /preview/mzdd ]; then
  cp -f /preview/mzdd "$STAGE/bin/mzdd"
  chmod 755 "$STAGE/bin/mzdd"
fi
if [ -f /preview/mzd-carrier ]; then
  cp -f /preview/mzd-carrier "$STAGE/bin/mzd-carrier"
  chmod 755 "$STAGE/bin/mzd-carrier"
fi
if [ -f /preview/mzd-boot ] && [ ! -L /preview/mzd-boot ]; then
  cp -f /preview/mzd-boot "$STAGE/bin/mzd-boot"
  chmod 755 "$STAGE/bin/mzd-boot"
fi

# Stage lean T=0 RAM-resident radio, Bluetooth, VPU, Camera, Persist, Audio & optional CarPlay receiver into initramfs
# Works identically across BOTH 1-partition FAT32 Live USB AND mzd-boot Phase 2B Split-TOOB!
for ram_bin in \
  usr/sbin/hostapd \
  usr/bin/dbus-daemon \
  usr/libexec/bluetooth/bluetoothd \
  usr/bin/bluetoothctl \
  usr/bin/amixer \
  usr/bin/aplay \
  usr/bin/mzd-vpu \
  usr/bin/mzd-cam \
  usr/bin/media-ctl \
  usr/bin/mzd-persist; do
  if [ ! -f "$OVL/$ram_bin" ]; then
    echo "ERROR: Fast-boot RAM-resident initramfs missing required binary $ram_bin in overlay!" >&2
    exit 1
  fi
  cp -f "$OVL/$ram_bin" "$STAGE/$ram_bin"
  chmod 755 "$STAGE/$ram_bin"
done
if [ -f "$OVL/usr/bin/iw" ]; then
  cp -f "$OVL/usr/bin/iw" "$STAGE/usr/bin/iw"
  chmod 755 "$STAGE/usr/bin/iw"
elif [ -f "$OVL/usr/sbin/iw" ]; then
  cp -f "$OVL/usr/sbin/iw" "$STAGE/usr/bin/iw"
  chmod 755 "$STAGE/usr/bin/iw"
else
  echo "ERROR: Fast-boot RAM-resident initramfs missing required binary usr/bin/iw!" >&2
  exit 1
fi
ln -sf aplay "$STAGE/usr/bin/arecord"
ln -sf ../libexec/bluetooth/bluetoothd "$STAGE/usr/sbin/bluetoothd"
if [ -f "$OVL/usr/bin/mzdctl" ]; then
  cp -f "$OVL/usr/bin/mzdctl" "$STAGE/usr/bin/mzdctl"
  chmod 755 "$STAGE/usr/bin/mzdctl"
fi
if [ -f "$OVL/usr/bin/mzd-check" ]; then
  cp -f "$OVL/usr/bin/mzd-check" "$STAGE/usr/bin/mzd-check"
  chmod 755 "$STAGE/usr/bin/mzd-check"
fi
# BlueZ AutoEnable + automotive BR/EDR profile config (without main.conf, BlueZ 5.66 boots Powered=false!)
mkdir -p "$STAGE/etc/bluetooth"
cat > "$STAGE/etc/bluetooth/main.conf" << "BTEOF"
[General]
Name = Mazda Connect
Class = 0x200408
ControllerMode = bredr
DiscoverableTimeout = 120
PairableTimeout = 0
FastConnectable = true
JustWorksRepairing = always

[Policy]
AutoEnable = true
BTEOF
chmod 644 "$STAGE/etc/bluetooth/main.conf"

# In Phase 2B Fast-Boot mode (mzd-boot Split-TOOB), also embed static musl option-a2-ffx00 in type=1 initrd!
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  if [ ! -f /preview/option-a2-ffx00 ] || [ -L /preview/option-a2-ffx00 ]; then
    echo "ERROR: --fastboot-emmc-boot1 requires static ARMv7 musl /preview/option-a2-ffx00 (pass --option-a2-bin <MUSL_BIN>)!" >&2
    exit 1
  fi
  cp -f /preview/option-a2-ffx00 "$STAGE/bin/option-a2-ffx00"
  chmod 755 "$STAGE/bin/option-a2-ffx00"
  # Fail-closed static ARM32 ELF gate (matches #53 mzd-carrier validate_flash_helper_elf: 0 PT_INTERP, 0 DT_NEEDED!)
  python3 - "$STAGE/bin/option-a2-ffx00" << "A2_STAGE_PYEOF"
import struct, subprocess, sys
p = sys.argv[1]
data = open(p, "rb").read()
if len(data) < 52 or data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
    raise SystemExit(f"ERROR: {p} is not a 32-bit little-endian ELF!")
_, e_machine, _, _, e_phoff, _, _, _, e_phentsize, e_phnum = struct.unpack_from("<HHIIIIIHHH", data, 16)
if e_machine != 40 or e_phoff == 0 or e_phnum == 0:
    raise SystemExit(f"ERROR: {p} is not an ARM32 ELF (e_machine={e_machine})!")
for i in range(e_phnum):
    off = e_phoff + i * e_phentsize
    if off + 4 > len(data):
        raise SystemExit(f"ERROR: truncated program header in {p}")
    p_type = struct.unpack_from("<I", data, off)[0]
    if p_type == 3:
        raise SystemExit(f"ERROR: {p} has PT_INTERP (dynamic glibc ELF rejected for Stock 3.0.35 PID-1 flash-helper!)")
out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-d", p], text=True, stderr=subprocess.DEVNULL)
needed = [line.split("[")[1].split("]")[0] for line in out.splitlines() if "(NEEDED)" in line and "[" in line]
if needed:
    raise SystemExit(f"ERROR: {p} has DT_NEEDED entries (must be static musl!): {needed}")
print(f"Fast-Boot /bin/option-a2-ffx00 static ARM32 ELF gate PASS ({len(data)} B, 0 PT_INTERP, 0 DT_NEEDED)")
A2_STAGE_PYEOF
fi

# Required T=0 configs & assets (D-Bus system.conf + bluetooth.conf, ALSA cards, Mazda OEM icons)
[ -d "$OVL/etc/dbus-1" ] && cp -a "$OVL/etc/dbus-1/." "$STAGE/etc/dbus-1/"
if [ -d "$OVL/usr/share/dbus-1" ]; then
  mkdir -p "$STAGE/usr/share/dbus-1"
  cp -a "$OVL/usr/share/dbus-1/." "$STAGE/usr/share/dbus-1/"
fi
if [ "${INCLUDE_SLIM_RADIO:-1}" = "1" ]; then
  cp -f /slim-radio/lib/arm-linux-gnueabihf/libdbus-1.so.3 "$STAGE/lib/arm-linux-gnueabihf/libdbus-1.so.3"
  chmod 755 "$STAGE/lib/arm-linux-gnueabihf/libdbus-1.so.3"
fi
if [ -d "$OVL/usr/share/alsa" ]; then
  # Stage minimal ALSA confs (alsa.conf + aliases + ctl/default.conf + pcm) in T=0 initramfs (-160 KiB vs full cards/)
  mkdir -p "$STAGE/usr/share/alsa/cards" "$STAGE/usr/share/alsa/ctl" "$STAGE/usr/share/alsa/pcm"
  [ -f "$OVL/usr/share/alsa/alsa.conf" ] && cp -f "$OVL/usr/share/alsa/alsa.conf" "$STAGE/usr/share/alsa/alsa.conf"
  [ -f "$OVL/usr/share/alsa/cards/aliases.conf" ] && cp -f "$OVL/usr/share/alsa/cards/aliases.conf" "$STAGE/usr/share/alsa/cards/aliases.conf"
  [ -f "$OVL/usr/share/alsa/ctl/default.conf" ] && cp -f "$OVL/usr/share/alsa/ctl/default.conf" "$STAGE/usr/share/alsa/ctl/default.conf"
  [ -d "$OVL/usr/share/alsa/pcm" ] && cp -a "$OVL/usr/share/alsa/pcm/." "$STAGE/usr/share/alsa/pcm/"
fi

# Fail-closed diagnostic & hardware tool gate (verifies i2c/audio/ALSA ctl/wifi/camera/BT/persist presence in STAGE)
for req_applet in \
  bin/i2cset \
  bin/i2cget \
  bin/i2cdump \
  usr/bin/amixer \
  usr/bin/aplay \
  usr/bin/arecord \
  usr/share/alsa/ctl/default.conf \
  usr/bin/iw \
  usr/bin/media-ctl \
  usr/bin/bluetoothctl \
  usr/bin/mzd-vpu \
  usr/bin/mzd-cam \
  usr/bin/mzd-persist \
  etc/bluetooth/main.conf; do
  if [ ! -e "$STAGE/$req_applet" ]; then
    echo "ERROR: RAM initramfs STAGE missing required tool/config: $req_applet" >&2
    exit 1
  fi
done
if [ "$(readlink "$STAGE/usr/bin/arecord" 2>/dev/null || true)" != "aplay" ]; then
  echo "ERROR: RAM initramfs STAGE usr/bin/arecord must symlink to aplay!" >&2
  exit 1
fi
for nss_lib in libnss_files.so.2 libnss_dns.so.2; do
  if [ -f "$OVL/lib/arm-linux-gnueabihf/$nss_lib" ]; then
    cp -f "$OVL/lib/arm-linux-gnueabihf/$nss_lib" "$STAGE/lib/arm-linux-gnueabihf/$nss_lib"
    chmod 755 "$STAGE/lib/arm-linux-gnueabihf/$nss_lib"
  fi
done

# Lean Mesa etnaviv+kmsro GLES2 runtime (Bookworm Mesa 22.3.6 DRI OR Trixie Mesa 25/26 direct-Gallium!)
# Packed straight into single-stage initramfs so mzd-guest boots into 60 FPS GLES2 at T=0!
if [ "${INCLUDE_ETNAVIV:-1}" = "1" ]; then
  MESA_LAYOUT=""
  if [ -f /etnaviv/usr/lib/arm-linux-gnueabihf/gbm/dri_gbm.so ] && \
     [ -n "$(find /etnaviv/usr/lib/arm-linux-gnueabihf -maxdepth 1 -type f -name "libgallium-*.so" -print -quit 2>/dev/null)" ]; then
    MESA_LAYOUT="direct-gallium"
  elif [ -f /etnaviv/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so ] && \
       [ -f /etnaviv/usr/lib/arm-linux-gnueabihf/dri/imx-drm_dri.so ]; then
    MESA_LAYOUT="dri-megadriver"
  else
    echo "ERROR: INCLUDE_ETNAVIV=1 but neither Mesa 22 DRI (etnaviv_dri.so + imx-drm_dri.so) nor Mesa 25/26 direct-Gallium (libgallium-*.so + gbm/dri_gbm.so) found in /etnaviv!" >&2
    exit 1
  fi
  mkdir -p "$STAGE/usr/lib/arm-linux-gnueabihf"
  cp -a /etnaviv/lib/arm-linux-gnueabihf/. "$STAGE/lib/arm-linux-gnueabihf/" 2>/dev/null || true
  cp -a /etnaviv/usr/lib/arm-linux-gnueabihf/. "$STAGE/usr/lib/arm-linux-gnueabihf/"
  ALLOW_STALE_MESA_NO_SHADER_CACHE="${ALLOW_STALE_MESA_NO_SHADER_CACHE:-0}" \
    bash /gl/bsp/scripts/build-base-image.sh --check-mesa-overlay /etnaviv
  if [ -f /etnaviv/usr/share/mzd/mesa-profile.txt ] && [ ! -L /etnaviv/usr/share/mzd/mesa-profile.txt ]; then
    mkdir -p "$STAGE/usr/share/mzd"
    cp -f /etnaviv/usr/share/mzd/mesa-profile.txt "$STAGE/usr/share/mzd/mesa-profile.txt"
  elif [ -f /etnaviv/usr/share/greenlight/mesa-profile.txt ] && [ ! -L /etnaviv/usr/share/greenlight/mesa-profile.txt ]; then
    mkdir -p "$STAGE/usr/share/mzd"
    cp -f /etnaviv/usr/share/greenlight/mesa-profile.txt "$STAGE/usr/share/mzd/mesa-profile.txt"
  fi
  if [ -d /etnaviv/usr/share/drirc.d ]; then
    mkdir -p "$STAGE/usr/share/drirc.d"
    cp -a /etnaviv/usr/share/drirc.d/. "$STAGE/usr/share/drirc.d/"
  fi

  # Stage libstdc++.so.6 + glibc compat stubs into single-stage initramfs so Mesa loads at T=0!
  # Under Trixie profile, prefer $ROOT armhf libs BEFORE /preview so stale Bookworm libstdc++ never shadows GCC 14!
  if [ "${GREENLIGHT_SYSROOT_PROFILE:-bookworm}" = "trixie" ]; then
    LIB_SEARCH_ORDER=("$ROOT/usr/lib/arm-linux-gnueabihf" "$ROOT/lib/arm-linux-gnueabihf" "/preview")
  else
    LIB_SEARCH_ORDER=("/preview" "$ROOT/lib/arm-linux-gnueabihf" "$ROOT/usr/lib/arm-linux-gnueabihf")
  fi
  for lib in libstdc++.so.6 libdl.so.2 libpthread.so.0 librt.so.1; do
    for d in "${LIB_SEARCH_ORDER[@]}"; do
      if [ -e "$d/$lib" ]; then
        cp -L "$d/$lib" "$STAGE/lib/arm-linux-gnueabihf/$lib"
        chmod 755 "$STAGE/lib/arm-linux-gnueabihf/$lib"
        break
      fi
    done
  done

  # Fail-closed T=0 runtime library + ELF VERNEED symbol-version closure gate:
  if [ ! -f "$STAGE/lib/arm-linux-gnueabihf/libstdc++.so.6" ] || \
     ! strings "$STAGE/lib/arm-linux-gnueabihf/libstdc++.so.6" | grep -Fx "GLIBCXX_3.4.29" >/dev/null; then
    echo "ERROR: Missing libstdc++.so.6 with GLIBCXX_3.4.29+ in single-stage initramfs!" >&2
    exit 1
  fi
  echo "Staged lean Mesa etnaviv+kmsro GLES2 userspace (layout=$MESA_LAYOUT, profile=${GREENLIGHT_SYSROOT_PROFILE:-bookworm})"
fi

# Opt-in Post-1.0 (#4) STA/OTA tools: stage directly into RAM initramfs ($STAGE) before the
# DT_NEEDED/VERNEED closure pass so ACC-OFF USB rail drops never SIGBUS demand-paged files!
if [ "${GREENLIGHT_STAGE_POSTDRIVE_STA:-0}" = "1" ]; then
  for sta_bin in usr/sbin/wpa_supplicant usr/bin/curl usr/bin/greenlight-sync usr/bin/greenlight-mazda-atod; do
    if [ ! -f "$OVL/$sta_bin" ] || [ -L "$OVL/$sta_bin" ]; then
      echo "ERROR: --with-postdrive-sta missing required binary $sta_bin in userspace stage!" >&2
      exit 1
    fi
    cp -f "$OVL/$sta_bin" "$STAGE/$sta_bin"
    chmod 755 "$STAGE/$sta_bin"
  done
  if [ -f "$OVL/usr/sbin/udhcpc" ] && [ ! -L "$OVL/usr/sbin/udhcpc" ]; then
    cp -f "$OVL/usr/sbin/udhcpc" "$STAGE/usr/sbin/udhcpc"
    chmod 755 "$STAGE/usr/sbin/udhcpc"
  fi
  sta_xt_bins=0
  for xt_bin in usr/sbin/xtables-nft-multi usr/sbin/xtables-legacy-multi usr/sbin/iptables; do
    if [ -f "$OVL/$xt_bin" ] && [ ! -L "$OVL/$xt_bin" ]; then
      cp -f "$OVL/$xt_bin" "$STAGE/$xt_bin"
      chmod 755 "$STAGE/$xt_bin"
      sta_xt_bins=$((sta_xt_bins + 1))
    fi
  done
  if [ "$sta_xt_bins" -eq 0 ]; then
    echo "ERROR: --with-postdrive-sta missing iptables/xtables binary in userspace stage!" >&2
    exit 1
  fi
  for xt_link in iptables iptables-nft iptables-legacy; do
    if [ -L "$OVL/usr/sbin/$xt_link" ]; then
      cp -a "$OVL/usr/sbin/$xt_link" "$STAGE/usr/sbin/$xt_link"
    fi
  done
  mkdir -p "$STAGE/usr/lib/arm-linux-gnueabihf/xtables"
  sta_xt_mods=0
  for xt_so in "$OVL"/usr/lib/arm-linux-gnueabihf/xtables/libxt_*.so "$OVL"/usr/lib/arm-linux-gnueabihf/xtables/libipt_*.so; do
    if [ -f "$xt_so" ] && [ ! -L "$xt_so" ]; then
      cp -f "$xt_so" "$STAGE/usr/lib/arm-linux-gnueabihf/xtables/"
      chmod 755 "$STAGE/usr/lib/arm-linux-gnueabihf/xtables/$(basename "$xt_so")"
      sta_xt_mods=$((sta_xt_mods + 1))
    fi
  done
  if [ "$sta_xt_mods" -eq 0 ]; then
    echo "ERROR: --with-postdrive-sta missing xtables match plugins in userspace stage!" >&2
    exit 1
  fi
  if [ ! -s "$OVL/etc/ssl/certs/ca-certificates.crt" ] || [ -L "$OVL/etc/ssl/certs/ca-certificates.crt" ]; then
    echo "ERROR: --with-postdrive-sta missing regular etc/ssl/certs/ca-certificates.crt!" >&2
    exit 1
  fi
  mkdir -p "$STAGE/etc/ssl/certs" "$STAGE/usr/share/udhcpc"
  cp -f "$OVL/etc/ssl/certs/ca-certificates.crt" "$STAGE/etc/ssl/certs/ca-certificates.crt"
  chmod 644 "$STAGE/etc/ssl/certs/ca-certificates.crt"
  if [ ! -f "$OVL/usr/share/udhcpc/default.script" ] || [ -L "$OVL/usr/share/udhcpc/default.script" ]; then
    echo "ERROR: --with-postdrive-sta missing regular usr/share/udhcpc/default.script!" >&2
    exit 1
  fi
  cp -f "$OVL/usr/share/udhcpc/default.script" "$STAGE/usr/share/udhcpc/default.script"
  chmod 755 "$STAGE/usr/share/udhcpc/default.script"
  echo "Staged opt-in #4 Post-Drive STA/OTA tools directly into RAM initramfs (xt_bins=$sta_xt_bins, xt_mods=$sta_xt_mods)"
fi

# Populate transitive DT_NEEDED shared library closure for ALL RAM-resident initramfs ELFs,
# strip unneeded symbol/debug tables, and run fail-closed DT_NEEDED + VERNEED verification!
python3 - "$STAGE" "$OVL" "$ROOT" << "PYEOF"
import os, re, shutil, subprocess, sys

stage, ovl, root = sys.argv[1], sys.argv[2], sys.argv[3]
root_real = os.path.realpath(root)
stage_lib_dir = os.path.join(stage, "lib/arm-linux-gnueabihf")
lib_dirs = [stage_lib_dir, os.path.join(stage, "usr/lib/arm-linux-gnueabihf")]
src_lib_dirs = [
    os.path.join(ovl, "lib/arm-linux-gnueabihf"),
    os.path.join(ovl, "usr/lib/arm-linux-gnueabihf"),
    os.path.join(root, "lib/arm-linux-gnueabihf"),
    os.path.join(root, "usr/lib/arm-linux-gnueabihf"),
]

def is_elf(path):
    try:
        with open(path, "rb") as f:
            return f.read(4) == b"\x7fELF"
    except OSError:
        return False

def collect_stage_elfs():
    found = []
    for rel_dir in ("bin", "sbin", "usr/bin", "usr/sbin", "usr/libexec/bluetooth"):
        d = os.path.join(stage, rel_dir)
        if not os.path.isdir(d):
            continue
        for name in sorted(os.listdir(d)):
            p = os.path.join(d, name)
            if os.path.isfile(p) and not os.path.islink(p) and is_elf(p):
                found.append(p)
    for d in lib_dirs:
        if not os.path.isdir(d):
            continue
        for dp, _, files in os.walk(d):
            for name in sorted(files):
                if ".so" in name:
                    p = os.path.join(dp, name)
                    if os.path.isfile(p) and not os.path.islink(p) and is_elf(p):
                        found.append(p)
    return found

def find_staged_lib(soname):
    for d in lib_dirs:
        p = os.path.join(d, soname)
        if os.path.exists(p):
            return p
    return None

def resolve_src_lib(soname):
    for d in src_lib_dirs:
        cand = os.path.join(d, soname)
        if not (os.path.exists(cand) or os.path.islink(cand)):
            continue
        if d.startswith(ovl):
            real_c = os.path.realpath(cand)
            if os.path.isfile(real_c):
                return real_c
        else:
            cur = cand
            for _ in range(16):
                if not os.path.islink(cur):
                    real_c = os.path.realpath(cur)
                    if (real_c == root_real or real_c.startswith(root_real + os.sep)) and os.path.isfile(real_c):
                        return real_c
                    break
                target = os.readlink(cur)
                if os.path.isabs(target):
                    cur = os.path.normpath(os.path.join(root, target.lstrip("/")))
                else:
                    cur = os.path.normpath(os.path.join(os.path.dirname(cur), target))
    return None

def get_needed(path):
    try:
        out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-d", path], text=True, stderr=subprocess.DEVNULL)
    except subprocess.CalledProcessError:
        return []
    return [line.split("[")[1].split("]")[0] for line in out.splitlines() if "(NEEDED)" in line and "[" in line]

# 1. Transitive DT_NEEDED library closure into $STAGE/lib/arm-linux-gnueabihf
queue = collect_stage_elfs()
copied_libs = 0
seen = set(queue)
while queue:
    cur = queue.pop()
    for soname in get_needed(cur):
        if soname.startswith("ld-linux"):
            continue
        if find_staged_lib(soname) is not None:
            continue
        src = resolve_src_lib(soname)
        if src is None:
            continue
        dst = os.path.join(stage_lib_dir, soname)
        shutil.copy2(src, dst)
        os.chmod(dst, 0o755)
        copied_libs += 1
        if dst not in seen:
            seen.add(dst)
            queue.append(dst)

# 2. Strip unneeded debug/symbol sections from all staged ELFs (preserve ld-linux*, busybox, & hardlink inodes)
elfs = collect_stage_elfs()
stripped_count = 0
saved_bytes = 0
seen_inodes = set()
for elf in elfs:
    base = os.path.basename(elf)
    if base == "busybox" or base.startswith("ld-linux"):
        continue
    st = os.stat(elf)
    ino_key = (st.st_dev, st.st_ino)
    if ino_key in seen_inodes:
        continue
    seen_inodes.add(ino_key)
    before = st.st_size
    rc = subprocess.run(["arm-linux-gnueabihf-strip", "--strip-unneeded", elf], stderr=subprocess.DEVNULL).returncode
    if rc == 0:
        stripped_count += 1
        saved_bytes += max(0, before - os.path.getsize(elf))

# 3. Fail-closed DT_NEEDED + VERNEED verification AFTER stripping
def get_verdef(path):
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", path], text=True, stderr=subprocess.DEVNULL)
    in_def, defs = False, set()
    for line in out.splitlines():
        if "Version definition section" in line: in_def = True; continue
        if "Version needs section" in line or "Version symbols section" in line: in_def = False; continue
        if in_def:
            m = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
            if m: defs.add(m.group(1))
    return defs

verdef_cache = {}
missing_libs = []
missing_vers = []
for elf in elfs:
    for need in get_needed(elf):
        if find_staged_lib(need) is None:
            missing_libs.append(f"{need}(by {os.path.basename(elf)})")
    out_v = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", elf], text=True, stderr=subprocess.DEVNULL)
    in_need, cur_file = False, None
    for line in out_v.splitlines():
        if "Version needs section" in line: in_need = True; continue
        if "Version definition section" in line or "Version symbols section" in line: in_need = False; continue
        if not in_need: continue
        fm = re.search(r"File:\s+(\S+)", line)
        if fm: cur_file = fm.group(1); continue
        nm = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
        if nm and cur_file:
            lp = find_staged_lib(cur_file)
            if lp is not None:
                if cur_file not in verdef_cache:
                    verdef_cache[cur_file] = get_verdef(lp)
                if nm.group(1) not in verdef_cache[cur_file]:
                    missing_vers.append(f"{cur_file}:{nm.group(1)}(by {os.path.basename(elf)})")

if missing_libs:
    raise SystemExit("ERROR: Unresolved DT_NEEDED in single-stage initramfs: " + " ".join(sorted(set(missing_libs))))
if missing_vers:
    raise SystemExit("ERROR: Unresolved ELF VERNEED symbol versions in single-stage initramfs: " + " ".join(sorted(set(missing_vers))))
if os.environ.get("INCLUDE_SLIM_RADIO", "1") == "1" and os.environ.get("GREENLIGHT_STAGE_POSTDRIVE_STA", "0") != "1":
    # Note: libreadline + libtinfo are explicitly required by RAM-resident bluetoothctl.
    forbidden_slim = ("libsystemd", "libgcrypt", "libgpg-error", "libzstd", "liblz4", "libdw", "libelf", "libnl-route")
    leaked = [
        os.path.basename(e) for e in elfs
        if any(os.path.basename(e).startswith(pfx) for pfx in forbidden_slim)
    ]
    if leaked:
        raise SystemExit("ERROR: Slim radio gate violated — bloated transitive libs leaked into initramfs: " + " ".join(sorted(set(leaked))))
print(f"T=0 RAM initramfs ELF closure PASS ({len(elfs)} ELFs, +{copied_libs} transitive libs, stripped={stripped_count}, saved={saved_bytes // 1024} KiB, 0 missing DT_NEEDED, 0 VERNEED mismatches)")
PYEOF

cat > "$STAGE/etc/passwd" << "EOF"
root:x:0:0:root:/:/bin/sh
messagebus:x:100:101:D-Bus:/var/run/dbus:/bin/false
EOF
cat > "$STAGE/etc/group" << "EOF"
root:x:0:
messagebus:x:101:
bluetooth:x:102:root
EOF
if [ "${GREENLIGHT_STAGE_POSTDRIVE_STA:-0}" = "1" ]; then
cat > "$STAGE/etc/nsswitch.conf" << "EOF"
passwd: files
group: files
hosts: files dns
EOF
else
cat > "$STAGE/etc/nsswitch.conf" << "EOF"
passwd: files
group: files
hosts: files
EOF
fi

# Runtime firmware (WL1285Q SR single-VIF AP/STA Wi-Fi + 2017 automotive BT, CODA960 v3.1.1 VPU, SDMA, regdb)
# Note: Linux wlcore/main.c selects wl128x-fw-5-sr.bin for all single-VIF (last_vif_count <= 1) AP & STA modes;
# multi-role (-mr) firmware is only requested for concurrent multi-VIF (> 1) and is omitted to save 361 KiB.
cp -f /scratch/wl128x-fw5/wl128x-fw-5-sr.bin "$STAGE/lib/firmware/ti-connectivity/"
ti_fw="$STAGE/lib/firmware/ti-connectivity"
cp --remove-destination /scratch/cmu-bins/lib/firmware/ti-connectivity/{wl1271,wl128x}-nvs.bin "$ti_fw/"
ln -sf wl1271-nvs.bin "$ti_fw/wl127x-nvs.bin"
# wlcore rejects the 912-byte WL127x layout even if it is named wl128x-nvs.bin.
nvs_bytes=$(wc -c < "$ti_fw/wl128x-nvs.bin")
if [ "$nvs_bytes" -ne 1113 ]; then
  echo "ERROR: wl128x-nvs.bin is $nvs_bytes bytes, expected 1113. Rebuild the Bookworm sysroot." >&2
  exit 1
fi
if [ -f /scratch/cmu-bins/lib/firmware/TI128x_INIT.bts ]; then
  cp -f /scratch/cmu-bins/lib/firmware/TI128x_INIT.bts "$STAGE/lib/firmware/ti-connectivity/TI128x_INIT.bts"
  # Use Mazda 2017 automotive TI128x_INIT.bts (TI_P6_15.113) for hci_ll TIInit_10.6.15.bts as well (#41 P0-1)
  for sym in TIInit_10.6.15.bts TIInit_7.6.15.bts TIInit_7.2.31.bts TIInit_6.0.15.bts TIInit_11.8.32.bts; do
    ln -sf TI128x_INIT.bts "$STAGE/lib/firmware/ti-connectivity/$sym"
  done
elif [ "${MZD_ALLOW_NO_PROPRIETARY_FIRMWARE:-0}" != "1" ]; then
  echo "ERROR: missing /scratch/cmu-bins/lib/firmware/TI128x_INIT.bts" >&2
  exit 1
fi
if [ -f /preview/vpu_fw_imx6q_311.bin ]; then
  cp -f /preview/vpu_fw_imx6q_311.bin "$STAGE/lib/firmware/vpu_fw_imx6q.bin"
  ln -sf ../vpu_fw_imx6q.bin "$STAGE/lib/firmware/vpu/vpu_fw_imx6q.bin"
elif [ "${MZD_ALLOW_NO_PROPRIETARY_FIRMWARE:-0}" != "1" ]; then
  echo "ERROR: missing /preview/vpu_fw_imx6q_311.bin" >&2
  exit 1
fi
cp -f /scratch/sdma-imx6q.bin "$STAGE/lib/firmware/imx/sdma/sdma-imx6q.bin"
cp -f /scratch/regulatory.db "$STAGE/lib/firmware/regulatory.db"
cp -f /scratch/regulatory.db.p7s "$STAGE/lib/firmware/regulatory.db.p7s"

cat > "$STAGE/etc/udhcpd.conf" << "EOF"
interface wlan0
start 192.168.100.100
end 192.168.100.200
opt subnet 255.255.255.0
opt lease 86400
auto_time 15
pidfile /run/mzd-init/udhcpd.pid
lease_file /var/lib/misc/udhcpd.leases
EOF
touch "$STAGE/var/lib/misc/udhcpd.leases"

# Install modular offline /init and runtime supervision/settle/fast-connect helpers
cp -f /gl/bsp/mazda-gen1/init/init "$STAGE/init"
chmod 755 "$STAGE/init"
for helper in lib-boot-fast.sh lib-runtime.sh udhcpd-lease-sync.sh supervise.sh settle-boot.sh drive-diag.sh; do
  cp -f "/gl/bsp/mazda-gen1/init/$helper" "$STAGE/etc/mzd/init/$helper"
  chmod 755 "$STAGE/etc/mzd/init/$helper"
done
if [ ! -f /gl/bsp/mazda-gen1/atod-calibration.json ]; then
  echo "ERROR: missing /gl/bsp/mazda-gen1/atod-calibration.json" >&2
  exit 1
fi
cp -f /gl/bsp/mazda-gen1/atod-calibration.json "$STAGE/etc/mzd/atod-calibration.json"
chmod 644 "$STAGE/etc/mzd/atod-calibration.json"
if [ ! -f /gl/bsp/mazda-gen1/mtd-allowlist.json ]; then
  echo "ERROR: missing /gl/bsp/mazda-gen1/mtd-allowlist.json" >&2
  exit 1
fi
cp -f /gl/bsp/mazda-gen1/mtd-allowlist.json "$STAGE/etc/mzd/mtd-allowlist.json"
chmod 644 "$STAGE/etc/mzd/mtd-allowlist.json"
if [ -d /guest-overlay ]; then
  cp -a /guest-overlay/. "$STAGE/"
fi
mknod -m 600 "$STAGE/dev/console" c 5 1 2>/dev/null || true
mknod -m 666 "$STAGE/dev/null" c 1 3 2>/dev/null || true

rm -f "/preview/initramfs-${IMAGE_TAG}.cpio" "/preview/initramfs-${IMAGE_TAG}.cpio.gz" "/preview/initramfs-${IMAGE_TAG}.cpio.xz" "/preview/initramfs-${IMAGE_TAG}-fastboot.cpio" "/preview/initramfs-${IMAGE_TAG}-fastboot.cpio.zst" "/tmp/initramfs-${IMAGE_TAG}.cpio"
# Normalize timestamps and emit a sorted, reproducible SVR4 newc CPIO (uid=0, gid=0, mtime=0)
find "$STAGE" -exec touch -h -d @0 {} + 2>/dev/null || true
pack_repro_cpio() {
  if cpio --help 2>&1 | grep -Fq -- "--reproducible"; then
    (cd "$STAGE" && LC_ALL=C find . -print0 | LC_ALL=C sort -z | cpio --null --reproducible -R 0:0 -o -H newc 2>/dev/null)
  else
    (cd "$STAGE" && LC_ALL=C find . -print0 | LC_ALL=C sort -z | cpio --null -R 0:0 -o -H newc 2>/dev/null)
  fi
}
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  # Phase 2B Split-TOOB: kernel-only type=0 zImage (CONFIG_INITRAMFS_SOURCE="") + external type=1 Zstd initrd!
  INITRAMFS_KERNEL_SRC=""
  INITRAMFS_RAW_OUT="/preview/initramfs-${IMAGE_TAG}-fastboot.cpio"
  INITRAMFS_OUT="$INITRAMFS_RAW_OUT"
  pack_repro_cpio > "$INITRAMFS_RAW_OUT"
  if command -v zstd >/dev/null 2>&1; then
    zstd -19 -T1 -f -q "$INITRAMFS_RAW_OUT" -o "/preview/initramfs-${IMAGE_TAG}-fastboot.cpio.zst"
    rm -f "$INITRAMFS_RAW_OUT"
    INITRAMFS_OUT="/preview/initramfs-${IMAGE_TAG}-fastboot.cpio.zst"
  fi
elif [ "${GREENLIGHT_INITRAMFS_COMPRESS:-none}" = "none" ]; then
  # Single-pass LZ4: embed raw uncompressed .cpio into CONFIG_INITRAMFS_SOURCE so CONFIG_KERNEL_LZ4=y
  # compresses ONCE, while emitting gzipped initramfs-*.cpio.gz (~18 MiB) for 63 MiB CMUBOOT (#41 P1-2)!
  INITRAMFS_KERNEL_SRC="/tmp/initramfs-${IMAGE_TAG}.cpio"
  INITRAMFS_OUT="/preview/initramfs-${IMAGE_TAG}.cpio.gz"
  pack_repro_cpio > "$INITRAMFS_KERNEL_SRC"
  gzip -n -9 -c "$INITRAMFS_KERNEL_SRC" > "$INITRAMFS_OUT"
elif [ "${GREENLIGHT_INITRAMFS_COMPRESS:-none}" = "xz" ]; then
  INITRAMFS_OUT="/preview/initramfs-${IMAGE_TAG}.cpio.xz"
  INITRAMFS_KERNEL_SRC="$INITRAMFS_OUT"
  # Linux CONFIG_RD_XZ requires --check=crc32 (NOT default crc64); --arm enables ARM BCJ filter
  pack_repro_cpio | xz --check=crc32 --arm --lzma2=dict=1MiB -6 -T1 > "$INITRAMFS_OUT"
else
  INITRAMFS_OUT="/preview/initramfs-${IMAGE_TAG}.cpio.gz"
  INITRAMFS_KERNEL_SRC="$INITRAMFS_OUT"
  pack_repro_cpio | gzip -n -9 > "$INITRAMFS_OUT"
fi
ls -lh "$INITRAMFS_OUT"

# --- C. Build Linux 7.3.7 zImage + DTB + RAM-only oc_kexec module ---
cp -f /gl/bsp/mazda-gen1/imx6q-mazda-cmu.dts /build/linux/arch/arm/boot/dts/nxp/imx/imx6q-mazda-cmu.dts
if [ -f /gl/bsp/mazda-gen1/imx6q-mazda-cmu-fastboot.dts ]; then
  cp -f /gl/bsp/mazda-gen1/imx6q-mazda-cmu-fastboot.dts /build/linux/arch/arm/boot/dts/nxp/imx/imx6q-mazda-cmu-fastboot.dts
fi
cd /build/linux

# Idempotently apply the complete ordered Mazda Gen-1 Linux 7.3.7 patch series (0001..0006, 0008..0018) and fail-closed verify!
# Note: GNU patch requires `-R -f` (--force) so unpatched trees return non-zero instead of prompting/flipping.
KERNEL_PATCHES=(
  /gl/bsp/mazda-gen1/patches/0001-coda-add-disable_reorder-param.patch
  /gl/bsp/mazda-gen1/patches/0002-imx-uart-honor-cread-rxen-for-half-duplex.patch
  /gl/bsp/mazda-gen1/patches/0003-imx-drm-skip-redundant-dp-srm-on-plane-flip.patch
  /gl/bsp/mazda-gen1/patches/0004-wlcore-sync-ap-beacon-int-on-enable.patch
  /gl/bsp/mazda-gen1/patches/0005-wl12xx-fast-fuse-mac-wake.patch
  /gl/bsp/mazda-gen1/patches/0006-arm-compressed-inplace-0x38000000.patch
  /gl/bsp/mazda-gen1/patches/0008-bluetooth-hci-ll-fast-baud-fw-download.patch
  /gl/bsp/mazda-gen1/patches/0009-arm-compressed-reloc-ibc-initrd-0x1c000000.patch
  /gl/bsp/mazda-gen1/patches/0010-mmc-block-mazda-boot1-only-rw.patch
  /gl/bsp/mazda-gen1/patches/0011-zstd-decompress-O3.patch
  /gl/bsp/mazda-gen1/patches/0012-media-adv7180-adv7182-bt656-4-diff-cvbs.patch
  /gl/bsp/mazda-gen1/patches/0013-asoc-fsl-ssi-reset-stale-registers-on-probe.patch
  /gl/bsp/mazda-gen1/patches/0014-wlcore-ap-sleep-auth-cam.patch
  /gl/bsp/mazda-gen1/patches/0015-clk-imx6q-preserve-live-lvds-pll5.patch
  /gl/bsp/mazda-gen1/patches/0016-dma-imx-sdma-reset-on-init-for-kexec.patch
  /gl/bsp/mazda-gen1/patches/0017-bluetooth-hci-sync-ti-wl1285-disable-le.patch
  /gl/bsp/mazda-gen1/patches/0018-wifi-wlcore-mac80211-strip-ext-capa-ap-ies.patch
  /gl/bsp/mazda-gen1/patches/0019-usb-ehci-async-probe-and-skip-companion-rwsem.patch
  /gl/bsp/mazda-gen1/patches/0020-wifi-wlcore-sdio-skip-redundant-hw-reset.patch
  /gl/bsp/mazda-gen1/patches/0021-arm-compressed-decompress-O3.patch
  /gl/bsp/mazda-gen1/patches/0022-spi-imx-silence-expected-pio-enodev-dma.patch
  /gl/bsp/mazda-gen1/patches/0023-usb-chipidea-imx-fast-shutdown.patch
  /gl/bsp/mazda-gen1/patches/0024-clk-imx6q-mazda-cko2-div-reset.patch
  /gl/bsp/mazda-gen1/patches/0025-media-imx-csi-adv7180-fast-bt656-streamon.patch
)
for pf in /gl/bsp/mazda-gen1/patches/*.patch; do
  [ -e "$pf" ] || continue
  found=0
  for reg in "${KERNEL_PATCHES[@]}"; do
    if [ "$pf" = "$reg" ]; then
      found=1
      break
    fi
  done
  if [ "$found" -ne 1 ]; then
    echo "PATCH_GATE_VIOLATION: unregistered kernel patch $(basename "$pf") in /gl/bsp/mazda-gen1/patches/!" >&2
    exit 1
  fi
done
for kpatch in "${KERNEL_PATCHES[@]}"; do
  if patch -p1 -R -f --fuzz=0 --dry-run --silent < "$kpatch" >/dev/null 2>&1; then
    echo "Kernel patch already applied: $(basename "$kpatch")"
  else
    patch -p1 -f --fuzz=0 < "$kpatch"
    echo "Applied kernel patch: $(basename "$kpatch")"
  fi
done
grep -Fq "module_param_named(disable_reorder, coda_disable_reorder" drivers/media/platform/chips-media/coda/coda-common.c && grep -Fq "coda_h264_bitstream_pad(ctx, 776);" drivers/media/platform/chips-media/coda/coda-bit.c && grep -Fq "extern int coda_disable_reorder;" drivers/media/platform/chips-media/coda/coda.h || { echo "PATCH_GATE_VIOLATION: 0001 coda disable_reorder marker missing!" >&2; exit 1; }
grep -Fq "bool reenable_rx = false;" drivers/tty/serial/imx.c && grep -Fq "ucr2 &= ~(UCR2_RXEN | UCR2_ATEN);" drivers/tty/serial/imx.c || { echo "PATCH_GATE_VIOLATION: 0002 imx-uart CREAD RX gating marker missing!" >&2; exit 1; }
grep -Fq "old_state->dst.x1 != dst->x1 || old_state->dst.y1 != dst->y1" drivers/gpu/drm/imx/ipuv3/ipuv3-plane.c && grep -Fq "old_state->normalized_zpos != new_state->normalized_zpos" drivers/gpu/drm/imx/ipuv3/ipuv3-plane.c || { echo "PATCH_GATE_VIOLATION: 0003 ipuv3-plane DP SRM skip marker missing!" >&2; exit 1; }
grep -Fq "wlvif->beacon_int != bss_conf->beacon_int" drivers/net/wireless/ti/wlcore/main.c || { echo "PATCH_GATE_VIOLATION: 0004 wlcore beacon_int sync marker missing!" >&2; exit 1; }
grep -Fq "usleep_range(5000, 10000);" drivers/net/wireless/ti/wl12xx/main.c || { echo "PATCH_GATE_VIOLATION: 0005 wl12xx/main.c marker missing!" >&2; exit 1; }
grep -Fq "#define WL1271_PRE_POWER_ON_SLEEP 5" drivers/net/wireless/ti/wlcore/wlcore_i.h && grep -Fq "#define WL1271_POWER_ON_SLEEP 10" drivers/net/wireless/ti/wlcore/wlcore_i.h || { echo "PATCH_GATE_VIOLATION: 0005 wlcore_i.h marker missing!" >&2; exit 1; }
grep -Eq "cmp[[:space:]]+r0,[[:space:]]*#0x38000000" arch/arm/boot/compressed/head.S || { echo "PATCH_GATE_VIOLATION: 0006 head.S 0x38000000 marker missing!" >&2; exit 1; }
grep -Fq "ll_write_bdaddr_raw" drivers/bluetooth/hci_ll.c && grep -Fq "local-bd-address" drivers/bluetooth/hci_ll.c && grep -Fq "msleep(retry == 3 ? 15 : 50);" drivers/bluetooth/hci_ll.c && grep -Fq "msleep(retry == 3 ? 15 : 100);" drivers/bluetooth/hci_ll.c && ! grep -Fq "mdelay(150);" drivers/bluetooth/hci_ll.c || { echo "PATCH_GATE_VIOLATION: 0008 hci_ll.c fast-baud/local-bd-address/non-spinlock reset marker missing!" >&2; exit 1; }
grep -Fq "#0x1C000000" arch/arm/boot/compressed/head.S || { echo "PATCH_GATE_VIOLATION: 0009 head.S 0x1C000000 initrd reloc marker missing!" >&2; exit 1; }
grep -Fq "mmc_blk_mazda_boot1_only_rw" drivers/mmc/core/block.c && grep -Fq "mmc_blk_mazda_init_p3_guard" drivers/mmc/core/block.c && grep -Fq "mmc_blk_mazda_req_write_allowed" drivers/mmc/core/block.c || { echo "PATCH_GATE_VIOLATION: 0010 block.c mazda,boot1-only-rw / p3 LBA fence guard missing!" >&2; exit 1; }
grep -Fq "kexec_in_progress || system_state == SYSTEM_RESTART" drivers/mmc/core/mmc.c && grep -Fq "mmc_go_idle(host);" drivers/mmc/core/mmc.c || { echo "PATCH_GATE_VIOLATION: 0010 mmc.c kexec_in_progress/SYSTEM_RESTART CMD0 idle guard missing!" >&2; exit 1; }
grep -Fq "CFLAGS_decompress/huf_decompress.o += -O3" lib/zstd/Makefile || { echo "PATCH_GATE_VIOLATION: 0011 lib/zstd/Makefile -O3 decompress override missing!" >&2; exit 1; }
grep -Fq "ADV7182_EXTENDED_OUTPUT_CONTROL_BT656_4" drivers/media/i2c/adv7180.c && grep -Fq "ADV7182_VSYNC_FIELD_CTL_1_BT656_4" drivers/media/i2c/adv7180.c && grep -Fq "ADV7182_NTSC_V_BIT_BEGIN_DEFAULT" drivers/media/i2c/adv7180.c && grep -Fq "adi,default-input" drivers/media/i2c/adv7180.c && ! grep -Fq "ADV7182_NTSC_V_BIT_END_IMX_VSC2" drivers/media/i2c/adv7180.c || { echo "PATCH_GATE_VIOLATION: 0012 adv7180.c Stock BT.656-4/diff-CVBS marker missing or stale NEWAVMODE hunk present!" >&2; exit 1; }
grep -Fq "fsl_ssi_imx_reset_stale_regs" sound/soc/fsl/fsl_ssi.c && grep -Fq "cleared stale dual-FIFO SSI state" sound/soc/fsl/fsl_ssi.c || { echo "PATCH_GATE_VIOLATION: 0013 fsl_ssi.c stale dual-FIFO reset marker missing!" >&2; exit 1; }
grep -Fq "wl1271_acx_sleep_auth(wl, WL1271_PSM_CAM);" drivers/net/wireless/ti/wlcore/init.c || { echo "PATCH_GATE_VIOLATION: 0014 wlcore/init.c AP CAM sleep_auth marker missing!" >&2; exit 1; }
grep -Fq "preserve live PLL5_VIDEO / LVDS display" drivers/clk/imx/clk-imx6q.c && grep -Fq "preserved for live LVDS:" drivers/clk/imx/clk-imx6q.c || { echo "PATCH_GATE_VIOLATION: 0015 clk-imx6q.c live LVDS PLL5 preservation marker missing!" >&2; exit 1; }
grep -Fq "writel_relaxed(0xffffffff, sdma->regs + SDMA_H_STATSTOP);" drivers/dma/imx-sdma.c && grep -Fq "writel_relaxed(1, sdma->regs + SDMA_H_RESET);" drivers/dma/imx-sdma.c || { echo "PATCH_GATE_VIOLATION: 0016 imx-sdma.c soft-kexec reset marker missing!" >&2; exit 1; }
grep -Fq "hdev->manufacturer == 13 && lmp_bredr_capable(hdev)" net/bluetooth/hci_sync.c && grep -Fq "if (err == -ENOSYS || err == -EILSEQ)" net/bluetooth/hci_sync.c || { echo "PATCH_GATE_VIOLATION: 0017 hci_sync.c TI WL1285Q BR/EDR-only marker missing!" >&2; exit 1; }
grep -Fq "if (eid != 0x3b)" drivers/net/wireless/ti/wlcore/cmd.c && ! grep -Fq "if (eid != 0x7f && eid != 0x3b)" drivers/net/wireless/ti/wlcore/cmd.c && grep -Fq "wiphy->extended_capabilities_len = 0;" net/mac80211/main.c || { echo "PATCH_GATE_VIOLATION: 0018 wlcore/mac80211 ext_capa/IE strip marker missing or stale 0x7f strip present!" >&2; exit 1; }
grep -Fq "if (!hcd->has_tt)" drivers/usb/host/ehci-hcd.c && grep -Fq "PROBE_PREFER_ASYNCHRONOUS" drivers/usb/chipidea/ci_hdrc_imx.c && grep -Fq "PROBE_PREFER_ASYNCHRONOUS" drivers/usb/chipidea/core.c && grep -Fq "PROBE_PREFER_ASYNCHRONOUS" drivers/media/i2c/adv7180.c && grep -Fq "PROBE_PREFER_ASYNCHRONOUS" drivers/crypto/caam/ctrl.c || { echo "PATCH_GATE_VIOLATION: 0019 ehci/async-probe marker missing!" >&2; exit 1; }
grep -Fq "if (!was_off && glue->powered_once)" drivers/net/wireless/ti/wlcore/sdio.c || { echo "PATCH_GATE_VIOLATION: 0020 wlcore sdio skip-redundant-hw-reset marker missing!" >&2; exit 1; }
grep -Fq "CFLAGS_decompress.o += -O3" arch/arm/boot/compressed/Makefile || { echo "PATCH_GATE_VIOLATION: 0021 compressed decompress -O3 marker missing!" >&2; exit 1; }
grep -Fq "no TX DMA channel, using PIO" drivers/spi/spi-imx.c || { echo "PATCH_GATE_VIOLATION: 0022 spi-imx ENODEV PIO debug marker missing!" >&2; exit 1; }
grep -Fq "USBCMD_RS | CMD_PSE | CMD_ASE" drivers/usb/chipidea/ci_hdrc_imx.c && grep -Fq "system_state == SYSTEM_RESTART" drivers/usb/chipidea/ci_hdrc_imx.c || { echo "PATCH_GATE_VIOLATION: 0023 ci_hdrc_imx fast-shutdown EHCI quiesce marker missing!" >&2; exit 1; }
grep -Fq "mazda,cmu-gen1: failed to reset/enable CKO2 12MHz" drivers/clk/imx/clk-imx6q.c && grep -Fq "clk_set_rate(cko2_podf, 24000000);" drivers/clk/imx/clk-imx6q.c && grep -Fq "clk_prepare_enable(cko2)" drivers/clk/imx/clk-imx6q.c || { echo "PATCH_GATE_VIOLATION: 0024 clk-imx6q Mazda CKO2 divider-reset marker missing!" >&2; exit 1; }
grep -Fq "csi_get_upstream_sd(priv, &remote_sd, NULL)" drivers/staging/media/imx/imx-media-csi.c && grep -Fq "v4l2_subdev_call(remote_sd, sensor, g_skip_frames," drivers/staging/media/imx/imx-media-csi.c && grep -Fq "adv7180_keep_warm_bt656(state)" drivers/media/i2c/adv7180.c && grep -Fq "state->fast_streamon_warm" drivers/media/i2c/adv7180.c || { echo "PATCH_GATE_VIOLATION: 0025 imx-media-csi/adv7180 fast BT.656 STREAMON marker missing!" >&2; exit 1; }

if [ -f /gl/bsp/mazda-gen1/init/slot-init-c/slot-init.c ]; then
  arm-linux-gnueabihf-gcc -DMZD_SLOT_INIT_FREESTANDING -static -no-pie -nostdlib -ffreestanding -fno-builtin -Os \
    -Wall -Wextra -Werror -fno-stack-protector -fno-asynchronous-unwind-tables \
    -ffunction-sections -fdata-sections -Wl,--gc-sections,-z,noexecstack,--build-id=none \
    -s -o /preview/slot-init.elf /gl/bsp/mazda-gen1/init/slot-init-c/slot-init.c
fi

# Preserve any existing .config so a failed Kconfig gate never leaves a polluted .config behind.
# Reset to clean imx_v6_v7_defconfig whenever switching between sd-only and fastboot profiles so
# dead-Kconfig trims or Split-TOOB options NEVER leak across profiles!
KFRAG_HASH=$(sha256sum /gl/bsp/mazda-gen1/kernel.fragment $([ -f /gl/bsp/mazda-gen1/kernel-fastboot.fragment ] && echo /gl/bsp/mazda-gen1/kernel-fastboot.fragment) | sha256sum | cut -d" " -f1)
CUR_KPROFILE="sd-only:${GREENLIGHT_KERNEL_COMP:-lz4}:${KFRAG_HASH}"
[ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ] && CUR_KPROFILE="fastboot:${GREENLIGHT_KERNEL_COMP:-lz4}:${KFRAG_HASH}"
PREV_KPROFILE="$(cat /build/.gl-last-kprofile 2>/dev/null || echo "")"
HAD_PRIOR_CONFIG=0
if [ -f .config ]; then
  cp -f .config /tmp/gl-prev.config
  HAD_PRIOR_CONFIG=1
fi
restore_kconfig_on_err() {
  if [ "$HAD_PRIOR_CONFIG" -eq 1 ]; then
    cp -f /tmp/gl-prev.config /build/linux/.config
  else
    rm -f /build/linux/.config
  fi
}

trap restore_kconfig_on_err ERR
if [ ! -f .config ] || [ "$PREV_KPROFILE" != "$CUR_KPROFILE" ]; then
  make ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- imx_v6_v7_defconfig
fi
scripts/kconfig/merge_config.sh -m .config /gl/bsp/mazda-gen1/kernel.fragment
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  scripts/kconfig/merge_config.sh -m .config /gl/bsp/mazda-gen1/kernel-fastboot.fragment
  if [ "${GREENLIGHT_KERNEL_COMP:-lz4}" = "gzip" ]; then
    scripts/config --disable CONFIG_KERNEL_LZ4
    scripts/config --enable CONFIG_KERNEL_GZIP
  else
    scripts/config --enable CONFIG_KERNEL_LZ4
    scripts/config --disable CONFIG_KERNEL_GZIP
  fi
  scripts/config --set-str CONFIG_INITRAMFS_SOURCE ""
else
  scripts/config --set-str CONFIG_INITRAMFS_SOURCE "$INITRAMFS_KERNEL_SRC"
  if [ "${GREENLIGHT_INITRAMFS_COMPRESS:-none}" = "xz" ]; then
    scripts/config --enable CONFIG_RD_XZ
    scripts/config --enable CONFIG_XZ_DEC_ARM
  fi
fi
make ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- olddefconfig

# Zero-Brick Kconfig Hard Gate (fail-closed: ALL 13 forbidden flash/fuse/nvmem symbols MUST be `n` or `undef`!)
for sym in \
  CONFIG_MTD CONFIG_MTD_BLOCK CONFIG_MTD_SPI_NOR CONFIG_MTD_RAW_NAND \
  CONFIG_MTD_NAND_GPMI_NAND CONFIG_SPI_FSL_QUADSPI \
  CONFIG_DRM_MSM CONFIG_RTC_NVMEM \
  CONFIG_NVMEM CONFIG_NVMEM_IMX_OCOTP CONFIG_NVMEM_IMX_IIM CONFIG_NVMEM_SNVS_LPGPR \
  CONFIG_IMX_THERMAL; do
  st=$(scripts/config --state "$sym")
  if [ "$st" != "n" ] && [ "$st" != "undef" ]; then
    echo "ZERO_BRICK_KCONFIG_VIOLATION: $sym=$st (must be n or undef!)" >&2
    restore_kconfig_on_err
    exit 1
  fi
done

# Fast-Boot Kernel Compressor + CAAM TRNG Contract Gates (#41, #52)
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ] && [ "${GREENLIGHT_KERNEL_COMP:-lz4}" = "gzip" ]; then
  if [ "$(scripts/config --state CONFIG_KERNEL_GZIP)" != "y" ]; then
    echo "FASTBOOT_KCONFIG_VIOLATION: CONFIG_KERNEL_GZIP must be y when --kernel-comp gzip!" >&2
    restore_kconfig_on_err
    exit 1
  fi
  for old_comp in CONFIG_KERNEL_LZ4 CONFIG_KERNEL_XZ; do
    st=$(scripts/config --state "$old_comp")
    if [ "$st" != "n" ] && [ "$st" != "undef" ]; then
      echo "FASTBOOT_KCONFIG_VIOLATION: $old_comp=$st (must be disabled when CONFIG_KERNEL_GZIP=y!)" >&2
      restore_kconfig_on_err
      exit 1
    fi
  done
else
  if [ "$(scripts/config --state CONFIG_KERNEL_LZ4)" != "y" ]; then
    echo "FASTBOOT_KCONFIG_VIOLATION: CONFIG_KERNEL_LZ4 must be y!" >&2
    restore_kconfig_on_err
    exit 1
  fi
  for old_comp in CONFIG_KERNEL_GZIP CONFIG_KERNEL_XZ; do
    st=$(scripts/config --state "$old_comp")
    if [ "$st" != "n" ] && [ "$st" != "undef" ]; then
      echo "FASTBOOT_KCONFIG_VIOLATION: $old_comp=$st (must be disabled when CONFIG_KERNEL_LZ4=y!)" >&2
      restore_kconfig_on_err
      exit 1
    fi
  done
fi
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" != "1" ] && [ "${GREENLIGHT_INITRAMFS_COMPRESS:-none}" = "none" ] && [ "$(scripts/config --state CONFIG_INITRAMFS_COMPRESSION_NONE)" != "y" ]; then
  echo "FASTBOOT_KCONFIG_VIOLATION: CONFIG_INITRAMFS_COMPRESSION_NONE must be y for single-pass LZ4!" >&2
  restore_kconfig_on_err
  exit 1
fi
for caam_req in CONFIG_HW_RANDOM CONFIG_CRYPTO_DEV_FSL_CAAM CONFIG_CRYPTO_DEV_FSL_CAAM_JR CONFIG_CRYPTO_DEV_FSL_CAAM_RNG_API; do
  if [ "$(scripts/config --state "$caam_req")" != "y" ]; then
    echo "CAAM_KCONFIG_VIOLATION: $caam_req must be y for instant <0.2s crng!" >&2
    restore_kconfig_on_err
    exit 1
  fi
done
for caam_off in CONFIG_CRYPTO_DEV_FSL_CAAM_RNG_TEST CONFIG_CRYPTO_DEV_FSL_CAAM_CRYPTO_API CONFIG_CRYPTO_DEV_FSL_CAAM_AHASH_API CONFIG_CRYPTO_DEV_FSL_CAAM_PKC_API; do
  st=$(scripts/config --state "$caam_off")
  if [ "$st" != "n" ] && [ "$st" != "undef" ]; then
    echo "CAAM_KCONFIG_VIOLATION: $caam_off=$st (must be disabled to avoid boot self-test stalls!)" >&2
    restore_kconfig_on_err
    exit 1
  fi
done

# TI WL1285Q serdev HCILL Cold-Boot BT Contract Gate (#41 P0-1)
for bt_req in CONFIG_SERIAL_DEV_BUS CONFIG_SERIAL_DEV_CTRL_TTYPORT CONFIG_BT_HCIUART_SERDEV CONFIG_BT_HCIUART_LL; do
  if [ "$(scripts/config --state "$bt_req")" != "y" ]; then
    echo "BT_SERDEV_KCONFIG_VIOLATION: $bt_req must be y for cold-boot WL1285Q BT!" >&2
    restore_kconfig_on_err
    exit 1
  fi
done

# Software Undo Contract Gate (#46): Linux 7 -> Stock 3.0.35 kexec_load without CRASH_DUMP bloat
for kexec_req in CONFIG_HOTPLUG_CPU CONFIG_PM_SLEEP CONFIG_SUSPEND CONFIG_KEXEC; do
  if [ "$(scripts/config --state "$kexec_req")" != "y" ]; then
    echo "KEXEC_KCONFIG_VIOLATION: $kexec_req must be y for Direct-IBC software undo!" >&2
    restore_kconfig_on_err
    exit 1
  fi
done
for kexec_off in CONFIG_CRASH_DUMP CONFIG_PROC_VMCORE CONFIG_HIBERNATION; do
  st=$(scripts/config --state "$kexec_off")
  if [ "$st" != "n" ] && [ "$st" != "undef" ]; then
    echo "KEXEC_KCONFIG_VIOLATION: $kexec_off=$st (must be disabled to stay within the IBC LZ4 size ceiling!)" >&2
    restore_kconfig_on_err
    exit 1
  fi
done

# Vivante GC2000 etnaviv DRM contract gate when INCLUDE_ETNAVIV=1
if [ "${INCLUDE_ETNAVIV:-1}" = "1" ] && [ "$(scripts/config --state CONFIG_DRM_ETNAVIV)" != "y" ]; then
  echo "ETNAVIV_KCONFIG_VIOLATION: CONFIG_DRM_ETNAVIV must be y when INCLUDE_ETNAVIV=1!" >&2
  restore_kconfig_on_err
  exit 1
fi

# Appended-DTB & Split-TOOB ATAG Boot Contract Gate (docs/boot-spec.md & Issue #52)
if [ "$(scripts/config --state CONFIG_ARM_APPENDED_DTB)" != "y" ]; then
  echo "BOOT_CONTRACT_VIOLATION: CONFIG_ARM_APPENDED_DTB must be y!" >&2
  restore_kconfig_on_err
  exit 1
fi
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  for fb_req in CONFIG_ARM_ATAG_DTB_COMPAT CONFIG_ARM_ATAG_DTB_COMPAT_CMDLINE_EXTEND CONFIG_RD_ZSTD CONFIG_DECOMPRESS_ZSTD; do
    if [ "$(scripts/config --state "$fb_req")" != "y" ]; then
      echo "FASTBOOT_CONTRACT_VIOLATION: $fb_req must be y for Split-TOOB Fast-Boot!" >&2
      restore_kconfig_on_err
      exit 1
    fi
  done
  from_bl=$(scripts/config --state CONFIG_ARM_ATAG_DTB_COMPAT_CMDLINE_FROM_BOOTLOADER)
  if [ "$from_bl" != "n" ] && [ "$from_bl" != "undef" ]; then
    echo "FASTBOOT_CONTRACT_VIOLATION: CONFIG_ARM_ATAG_DTB_COMPAT_CMDLINE_FROM_BOOTLOADER=$from_bl (must be n/undef!)" >&2
    restore_kconfig_on_err
    exit 1
  fi
  ir_src_val=$(scripts/config --state CONFIG_INITRAMFS_SOURCE)
  if [ "$ir_src_val" != "" ] && [ "$ir_src_val" != "\"\"" ] && [ "$ir_src_val" != "undef" ]; then
    echo "FASTBOOT_CONTRACT_VIOLATION: CONFIG_INITRAMFS_SOURCE=$ir_src_val (must be empty for Split-TOOB kernel-only type=0!)" >&2
    restore_kconfig_on_err
    exit 1
  fi
else
  atag_st=$(scripts/config --state CONFIG_ARM_ATAG_DTB_COMPAT)
  if [ "$atag_st" != "n" ] && [ "$atag_st" != "undef" ]; then
    echo "BOOT_CONTRACT_VIOLATION: CONFIG_ARM_ATAG_DTB_COMPAT=$atag_st (must be n or undef in SD-only builds!)" >&2
    restore_kconfig_on_err
    exit 1
  fi
  if [ "${GREENLIGHT_INITRAMFS_COMPRESS:-none}" = "xz" ]; then
    if [ "$(scripts/config --state CONFIG_RD_XZ)" != "y" ] || [ "$(scripts/config --state CONFIG_XZ_DEC_ARM)" != "y" ]; then
      echo "INITRAMFS_KCONFIG_VIOLATION: CONFIG_RD_XZ and CONFIG_XZ_DEC_ARM must both be y when GREENLIGHT_INITRAMFS_COMPRESS=xz!" >&2
      restore_kconfig_on_err
      exit 1
    fi
  fi
fi
printf "%s\n" "$CUR_KPROFILE" > /build/.gl-last-kprofile
trap - ERR
rm -f /tmp/gl-prev.config

# Provide exact Linux legacy LZ4 (-l -9) host compressor via liblz4.so.1 when /usr/bin/lz4 is absent.
if command -v lz4 >/dev/null 2>&1; then
  LZ4_BIN="$(command -v lz4)"
else
  cat > /tmp/gl-lz4 << "LZ4_PYEOF"
#!/usr/bin/env python3
import ctypes, ctypes.util, struct, sys

# Linux scripts/Makefile.lib invokes: $(LZ4) -l -9 - -
# Exact framing verified against lib/decompress_unlz4.c (PREBOOT):
#   4B LE magic 0x184C2102 + repeated (4B LE csize + LZ4 HC block of up to 8 MiB uncompressed)
lib_path = ctypes.util.find_library("lz4") or "liblz4.so.1"
lib = ctypes.CDLL(lib_path)
lib.LZ4_compressBound.argtypes = [ctypes.c_int]
lib.LZ4_compressBound.restype = ctypes.c_int
lib.LZ4_compress_HC.argtypes = [ctypes.c_char_p, ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int]
lib.LZ4_compress_HC.restype = ctypes.c_int
lib.LZ4_decompress_fast.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_int]
lib.LZ4_decompress_fast.restype = ctypes.c_int

CHUNK = 8 << 20
MAGIC = 0x184C2102
level = 9
for arg in sys.argv[1:]:
    if len(arg) == 2 and arg[0] == "-" and arg[1].isdigit():
        level = int(arg[1])

in_f = sys.stdin.buffer
out_f = sys.stdout.buffer
out_f.write(struct.pack("<I", MAGIC))
max_dst = lib.LZ4_compressBound(CHUNK)
dst_buf = ctypes.create_string_buffer(max_dst)
verify_buf = ctypes.create_string_buffer(CHUNK)

while True:
    chunk = in_f.read(CHUNK)
    if not chunk:
        break
    n = len(chunk)
    csize = lib.LZ4_compress_HC(chunk, dst_buf, n, max_dst, level)
    if csize <= 0:
        raise SystemExit(f"ERROR: LZ4_compress_HC failed (rc={csize})")
    # Fail-closed round-trip check using the exact LZ4_decompress_fast contract of lib/decompress_unlz4.c
    rc = lib.LZ4_decompress_fast(dst_buf, verify_buf, n)
    if rc != csize or verify_buf.raw[:n] != chunk:
        raise SystemExit(f"ERROR: LZ4 round-trip verification failed (rc={rc}, expected={csize})")
    out_f.write(struct.pack("<I", csize))
    out_f.write(dst_buf.raw[:csize])
out_f.flush()
LZ4_PYEOF
  chmod 755 /tmp/gl-lz4
  LZ4_BIN=/tmp/gl-lz4
fi

if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  DTB_TARGET="nxp/imx/imx6q-mazda-cmu-fastboot.dtb"
  DTB_BASENAME="imx6q-mazda-cmu-fastboot.dtb"
  ZIMG_PREFIX="zImage-7.3.7-greenlight-${IMAGE_TAG}-fastboot-${GREENLIGHT_KERNEL_COMP:-lz4}"
else
  DTB_TARGET="nxp/imx/imx6q-mazda-cmu.dtb"
  DTB_BASENAME="imx6q-mazda-cmu.dtb"
  ZIMG_PREFIX="zImage-7.3.7-greenlight-${IMAGE_TAG}"
fi

make ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- LZ4="$LZ4_BIN" \
  KCFLAGS="-ffile-prefix-map=/build/linux=." \
  KBUILD_BUILD_TIMESTAMP="1970-01-01 00:00:00 UTC" \
  KBUILD_BUILD_USER=mzd-kit \
  KBUILD_BUILD_HOST=mzd-kit \
  KBUILD_BUILD_VERSION=1 \
  -j"$(nproc)" zImage "$DTB_TARGET"

# Compiled-DTB Zero-Brick Hard Gate (sole lock protecting NOR/eMMC since SPI_IMX & ESDHC_IMX stay enabled!)
COMPILED_DTB="/build/linux/arch/arm/boot/dts/${DTB_TARGET}"
for node in \
  /soc/bus@2000000/spba-bus@2000000/spi@2008000 \
  /soc/nand-controller@112000 \
  /soc/bus@2100000/efuse@21bc000; do
  dtb_st=$(fdtget -t s "$COMPILED_DTB" "$node" status 2>/dev/null || echo "<missing>")
  if [ "$dtb_st" != "disabled" ]; then
    echo "ZERO_BRICK_DTB_VIOLATION: $node status=$dtb_st (must be permanently disabled!)" >&2
    exit 1
  fi
done
usdhc3_st=$(fdtget -t s "$COMPILED_DTB" /soc/bus@2100000/mmc@2198000 status 2>/dev/null || echo "<missing>")
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  if [ "$usdhc3_st" != "okay" ]; then
    echo "FASTBOOT_DTB_VIOLATION: usdhc3 status=$usdhc3_st (expected okay in opt-in fastboot DTB!)" >&2
    exit 1
  fi
  for fb_prop in mazda,boot1-only-rw no-1-8-v non-removable no-sd no-sdio; do
    if ! fdtget -p "$COMPILED_DTB" /soc/bus@2100000/mmc@2198000 2>/dev/null | grep -Fx "$fb_prop" >/dev/null; then
      echo "ZERO_BRICK_DTB_VIOLATION: fastboot usdhc3 missing mandatory property ${fb_prop}!" >&2
      exit 1
    fi
  done
  usdhc3_bw=$(fdtget -t u "$COMPILED_DTB" /soc/bus@2100000/mmc@2198000 bus-width 2>/dev/null || echo "<missing>")
  if [ "$usdhc3_bw" != "8" ]; then
    echo "FASTBOOT_DTB_VIOLATION: usdhc3 bus-width=$usdhc3_bw (expected 8!)" >&2
    exit 1
  fi
else
  if [ "$usdhc3_st" != "disabled" ]; then
    echo "ZERO_BRICK_DTB_VIOLATION: /soc/bus@2100000/mmc@2198000 status=$usdhc3_st (must be disabled in SD-only DTB!)" >&2
    exit 1
  fi
fi
# Verify zero-copy 0x38000000 capability flag and Stage-1 RAM vault reservation exist in compiled DTB
if ! fdtget -p "$COMPILED_DTB" /chosen 2>/dev/null | grep -Fx "greenlight,inplace-zreladdr" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: /chosen/greenlight,inplace-zreladdr missing from compiled DTB!" >&2
  exit 1
fi
vault_reg=$(fdtget -t x "$COMPILED_DTB" /reserved-memory/greenlight-vault@37ff2000 reg 2>/dev/null || echo "<missing>")
if [ "$vault_reg" != "37ff2000 2000" ] || ! fdtget -p "$COMPILED_DTB" /reserved-memory/greenlight-vault@37ff2000 2>/dev/null | grep -Fx "no-map" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: /reserved-memory/greenlight-vault@37ff2000 reg=\"$vault_reg\" or missing no-map!" >&2
  exit 1
fi
# Verify cold-boot TI WL1285Q serdev BT node & 32.768 kHz CKO1->CKIL SLOW_CLK assignment (#41 P0-1)
bt_compat=$(fdtget -t s "$COMPILED_DTB" /soc/bus@2100000/serial@21f0000/bluetooth compatible 2>/dev/null || echo "<missing>")
bt_speed=$(fdtget -t u "$COMPILED_DTB" /soc/bus@2100000/serial@21f0000/bluetooth max-speed 2>/dev/null || echo "<missing>")
if [ "$bt_compat" != "ti,wl1285-st" ] || [ "$bt_speed" != "3000000" ]; then
  echo "DTB_CONTRACT_VIOLATION: uart4/bluetooth compatible=\"$bt_compat\" max-speed=\"$bt_speed\" (expected ti,wl1285-st / 3000000)!" >&2
  exit 1
fi
if fdtget -p "$COMPILED_DTB" /soc/bus@2100000/serial@21f0000/bluetooth 2>/dev/null | grep -Fx "clock-names" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: uart4/bluetooth must NOT bind ext_clock (shared with WL1285Q Wi-Fi SLOW_CLK)!" >&2
  exit 1
fi
ccm_clks=$(fdtget -t u "$COMPILED_DTB" /soc/bus@2000000/clock-controller@20c4000 assigned-clocks 2>/dev/null || echo "<missing>")
ccm_parents=$(fdtget -t u "$COMPILED_DTB" /soc/bus@2000000/clock-controller@20c4000 assigned-clock-parents 2>/dev/null || echo "<missing>")
ccm_rates=$(fdtget -t u "$COMPILED_DTB" /soc/bus@2000000/clock-controller@20c4000 assigned-clock-rates 2>/dev/null || echo "<missing>")
case " $ccm_clks " in
  *" 57 "*" 201 "*" 198 "*" 200 "*) ;;
  *) echo "DTB_CONTRACT_VIOLATION: CCM assigned-clocks=\"$ccm_clks\" missing CKO1_SEL(57), CKO(201), CKO2_SEL(198) & CKO2(200)!" >&2; exit 1 ;;
esac
case " $ccm_parents " in
  *" 1 "*" 169 "*" 3 "*) ;;
  *) echo "DTB_CONTRACT_VIOLATION: CCM assigned-clock-parents=\"$ccm_parents\" missing CKIL(1), CKO1(169) & OSC(3)!" >&2; exit 1 ;;
esac
case " $ccm_parents " in
  *" 200 "*) echo "DTB_CONTRACT_VIOLATION: CCM assigned-clock-parents=\"$ccm_parents\" must NEVER reparent CKO to CKO2(200)!" >&2; exit 1 ;;
esac
case " $ccm_rates " in
  *" 12000000 "*) ;;
  *) echo "DTB_CONTRACT_VIOLATION: CCM assigned-clock-rates=\"$ccm_rates\" missing CKO2 12000000 Hz!" >&2; exit 1 ;;
esac
if ! fdtget -p "$COMPILED_DTB" /sound/simple-audio-card,codec 2>/dev/null | grep -Fx "clocks" >/dev/null \
  || ! fdtget -p "$COMPILED_DTB" /sound/simple-audio-card,codec 2>/dev/null | grep -Fx "system-clock-fixed" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: /sound/simple-audio-card,codec missing clocks (CKO2) or system-clock-fixed!" >&2
  exit 1
fi
# Verify Direct-IBC cold-peripheral bring-up nodes (#46): USB VBUS pinctrl+boot-on,
# MAX9259 LVDS PWDNB owned strictly by /lvds-panel (NO boot-on/always-on so early boot & warm
# restarts stay pitch black until drmModeSetCrtc() locks valid pixel clocks), and AIC310x reset.
for reg_node in /regulator-usb-h1-vbus /regulator-usb-otg-vbus; do
  if ! fdtget -p "$COMPILED_DTB" "$reg_node" 2>/dev/null | grep -Fx "pinctrl-0" >/dev/null \
    || ! fdtget -p "$COMPILED_DTB" "$reg_node" 2>/dev/null | grep -Fx "regulator-boot-on" >/dev/null; then
    echo "DTB_CONTRACT_VIOLATION: $reg_node missing pinctrl-0 or regulator-boot-on!" >&2
    exit 1
  fi
done
if ! fdtget -p "$COMPILED_DTB" /regulator-lvds-ser 2>/dev/null | grep -Fx "pinctrl-0" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: /regulator-lvds-ser missing pinctrl-0!" >&2
  exit 1
fi
if fdtget -p "$COMPILED_DTB" /regulator-lvds-ser 2>/dev/null | grep -Eq "^(regulator-boot-on|regulator-always-on)$"; then
  echo "DTB_CONTRACT_VIOLATION: /regulator-lvds-ser MUST NOT set regulator-boot-on or regulator-always-on (panel_lvds owns PWDNB for zero restart static)!" >&2
  exit 1
fi
if ! fdtget -p "$COMPILED_DTB" /lvds-panel 2>/dev/null | grep -Fx "power-supply" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: /lvds-panel missing power-supply = <&reg_lvds_ser>!" >&2
  exit 1
fi
if ! fdtget -p "$COMPILED_DTB" /soc/bus@2100000/i2c@21a0000/codec@18 2>/dev/null | grep -Fx "reset-gpios" >/dev/null \
  || ! fdtget -p "$COMPILED_DTB" /soc/bus@2100000/i2c@21a0000/codec@18 2>/dev/null | grep -Fx "pinctrl-0" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: codec@18 missing reset-gpios or pinctrl-0!" >&2
  exit 1
fi
if ! fdtget -p "$COMPILED_DTB" /soc/bus@2000000/gpio@20b0000/lvds-ms-hog 2>/dev/null | grep -Fx "gpio-hog" >/dev/null \
  || ! fdtget -p "$COMPILED_DTB" /soc/bus@2000000/gpio@20b0000/lvds-ms-hog 2>/dev/null | grep -Fx "output-low" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: gpio6/lvds-ms-hog missing gpio-hog or output-low!" >&2
  exit 1
fi
if fdtget -l "$COMPILED_DTB" /soc/bus@2000000/gpio@20a8000 2>/dev/null | grep -q .; then
  echo "DTB_CONTRACT_VIOLATION: gpio4 must NOT hog DI_ACC_SENSE (gpio106) — /init configures direction=in via sysfs so prewake.rs never hits -EBUSY!" >&2
  exit 1
fi
cp -f /build/linux/arch/arm/boot/zImage "/preview/${ZIMG_PREFIX}"
cp -f "$COMPILED_DTB" "/preview/${DTB_BASENAME}"

# Apply explicit opt-in bench/extra kernel bootargs strictly onto the built output DTB (never tracked DTS).
OUT_DTB="/preview/${DTB_BASENAME}"
BASE_BOOTARGS=$(fdtget -t s "$OUT_DTB" /chosen bootargs)
NEW_BOOTARGS="$BASE_BOOTARGS"
if [ "${GREENLIGHT_BENCH_MODE:-0}" = "1" ]; then
  NEW_BOOTARGS="${NEW_BOOTARGS} greenlight.bench=1 greenlight.telnet=1"
  [ -n "${GREENLIGHT_BENCH_ETH0_IP:-}" ] && NEW_BOOTARGS="${NEW_BOOTARGS} greenlight.bench_ip=${GREENLIGHT_BENCH_ETH0_IP}"
  [ -n "${GREENLIGHT_BENCH_ETH0_GW:-}" ] && NEW_BOOTARGS="${NEW_BOOTARGS} greenlight.bench_gw=${GREENLIGHT_BENCH_ETH0_GW}"
fi
if [ -n "${GREENLIGHT_CMDLINE_EXTRA:-}" ]; then
  NEW_BOOTARGS="${NEW_BOOTARGS} ${GREENLIGHT_CMDLINE_EXTRA}"
fi
if [ "$NEW_BOOTARGS" != "$BASE_BOOTARGS" ]; then
  fdtput -t s "$OUT_DTB" /chosen bootargs "$NEW_BOOTARGS"
fi

# Fail-closed Production DTB Security Gate: default production builds MUST NEVER enable telnetd, bench HTTP/overlay, or mock GPS!
FINAL_BOOTARGS=$(fdtget -t s "$OUT_DTB" /chosen bootargs)
if [ "${GREENLIGHT_BENCH_MODE:-0}" != "1" ]; then
  for forbidden_tok in greenlight.bench=1 greenlight.bench_overlay=1 greenlight.telnet=1 greenlight.bench_gps=1; do
    case " ${FINAL_BOOTARGS} " in
      *" ${forbidden_tok} "*)
        rm -f "$OUT_DTB"
        echo "PRODUCTION_DTB_SECURITY_VIOLATION: forbidden token ${forbidden_tok} present in production DTB bootargs!" >&2
        exit 1
        ;;
    esac
  done
fi
echo "DTB /chosen/bootargs (bench=${GREENLIGHT_BENCH_MODE:-0}): ${FINAL_BOOTARGS}"

cat /build/linux/arch/arm/boot/zImage "$OUT_DTB" > "/preview/${ZIMG_PREFIX}-dtb"

ZIMAGE_DTB_SZ=$(stat -c %s "/preview/${ZIMG_PREFIX}-dtb")
if [ "$ZIMAGE_DTB_SZ" -gt 67108864 ]; then
  rm -f "/preview/${ZIMG_PREFIX}-dtb"
  echo "STAGING_CEILING_EXCEEDED: zImage+dtb is ${ZIMAGE_DTB_SZ} bytes (> 64 MiB DDR3 staging limit at 0x38000000)!" >&2
  exit 1
fi
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ] && [ "$ZIMAGE_DTB_SZ" -gt 8355840 ]; then
  rm -f "/preview/${ZIMG_PREFIX}-dtb"
  echo "SPLIT_TOOB_KERNEL_OVERLAP: fastboot type=0 zImage+dtb is ${ZIMAGE_DTB_SZ} bytes (> 0x10800000 - 0x10008000 IBC type=1 boundary)!" >&2
  exit 1
fi

BUILT_ARTIFACTS=(
  "/preview/${ZIMG_PREFIX}"
  "/preview/${ZIMG_PREFIX}-dtb"
  "/preview/${DTB_BASENAME}"
  "$INITRAMFS_OUT"
)

if [ "${GREENLIGHT_KEXEC_MODE:-staged}" = "staged" ] || [ "${GREENLIGHT_KEXEC_MODE:-staged}" = "both" ]; then
  JUMP_C="/gl/bsp/mazda-gen1/kexec/oc_kexec_jump.c"
  JUMP_S="/gl/bsp/mazda-gen1/kexec/oc_kexec_jump_tramp.S"
  if [ -f /kexec/oc_kexec_jump.c ] && [ -f /kexec/oc_kexec_jump_tramp.S ]; then
    JUMP_C="/kexec/oc_kexec_jump.c"
    JUMP_S="/kexec/oc_kexec_jump_tramp.S"
  fi
  arm-linux-gnueabihf-gcc -O2 -Wall -fno-PIC -fno-PIE -ffreestanding -nostdlib -march=armv7-a -marm -mfloat-abi=soft \
    -ffile-prefix-map=/gl=/mzd-kit -ffile-prefix-map=/kexec=/mzd-kit \
    -c "$JUMP_C" -o /tmp/oc_kexec_jump.o
  arm-linux-gnueabihf-gcc -march=armv7-a -marm -mfloat-abi=soft \
    -ffile-prefix-map=/gl=/mzd-kit -ffile-prefix-map=/kexec=/mzd-kit \
    -c "$JUMP_S" -o /tmp/oc_kexec_jump_tramp.o
  arm-linux-gnueabihf-ld -r /tmp/oc_kexec_jump.o /tmp/oc_kexec_jump_tramp.o -o "/preview/oc_kexec_jump-${IMAGE_TAG}.ko"
  JUMP_KO_SZ=$(stat -c %s "/preview/oc_kexec_jump-${IMAGE_TAG}.ko")
  if [ "$JUMP_KO_SZ" -gt 65536 ]; then
    rm -f "/preview/oc_kexec_jump-${IMAGE_TAG}.ko"
    echo "JUMP_MODULE_SIZE_VIOLATION: oc_kexec_jump-${IMAGE_TAG}.ko is ${JUMP_KO_SZ} bytes (expected ~5 KiB, limit 64 KiB)!" >&2
    exit 1
  fi
  BUILT_ARTIFACTS=("/preview/oc_kexec_jump-${IMAGE_TAG}.ko" "${BUILT_ARTIFACTS[@]}")
fi

if [ "${GREENLIGHT_KEXEC_MODE:-staged}" = "embedded" ] || [ "${GREENLIGHT_KEXEC_MODE:-staged}" = "both" ]; then
  mkdir -p /host
  ln -sf "/preview/zImage-7.3.7-greenlight-${IMAGE_TAG}-dtb" /host/zImage-7.3.7-mazda-dtb
  arm-linux-gnueabihf-gcc -O2 -Wall -fno-PIC -fno-PIE -ffreestanding -nostdlib -march=armv7-a -marm -mfloat-abi=soft -c /kexec/oc_kexec.c -o /tmp/oc_kexec.o
  arm-linux-gnueabihf-gcc -march=armv7-a -marm -mfloat-abi=soft -c /kexec/oc_kexec_tramp.S -o /tmp/oc_kexec_tramp.o
  arm-linux-gnueabihf-ld -r /tmp/oc_kexec.o /tmp/oc_kexec_tramp.o -o "/preview/oc_kexec_greenlight-${IMAGE_TAG}.ko"
  MONO_KO_SZ=$(stat -c %s "/preview/oc_kexec_greenlight-${IMAGE_TAG}.ko")
  MAX_KO_SZ="${GREENLIGHT_KEXEC_MAX_BYTES:-12435456}"
  if [ "$MONO_KO_SZ" -gt "$MAX_KO_SZ" ]; then
    rm -f "/preview/oc_kexec_greenlight-${IMAGE_TAG}.ko"
    echo "MODULES_VADDR_CEILING_EXCEEDED: monolithic oc_kexec_greenlight-${IMAGE_TAG}.ko is ${MONO_KO_SZ} bytes (> stock Linux 3.0.35 limit ${MAX_KO_SZ} bytes / 11.86 MiB)!" >&2
    echo "Fix: use GREENLIGHT_KEXEC_MODE=staged (default, ~5.1 KiB oc_kexec_jump.ko + DDR3 stager up to 64 MiB) or GREENLIGHT_INITRAMFS_COMPRESS=xz." >&2
    exit 1
  fi
  BUILT_ARTIFACTS=("/preview/oc_kexec_greenlight-${IMAGE_TAG}.ko" "${BUILT_ARTIFACTS[@]}")
fi

# Emit per-component size treemap (Kernel raw + Initramfs raw by subsystem + compressed zImage-dtb vs 17.0 MiB target)
python3 - "$STAGE" /build/linux/arch/arm/boot/Image /build/linux/usr/initramfs_data.o "/preview/${ZIMG_PREFIX}-dtb" << "TREEMAP_PYEOF"
import os, sys
from collections import defaultdict

stage, img_path, ir_obj, zimg_path = sys.argv[1:5]
img_sz = os.path.getsize(img_path)
ir_obj_sz = os.path.getsize(ir_obj) if os.path.exists(ir_obj) else 0
kern_raw = max(0, img_sz - ir_obj_sz)
zimg_sz = os.path.getsize(zimg_path)

buckets = defaultdict(int)
seen_inodes = set()
top_files = []
for dp, _, files in os.walk(stage):
    for fn in files:
        p = os.path.join(dp, fn)
        if os.path.islink(p) or not os.path.isfile(p):
            continue
        st = os.stat(p)
        ino = (st.st_dev, st.st_ino)
        if ino in seen_inodes:
            continue
        seen_inodes.add(ino)
        sz = st.st_size
        rel = os.path.relpath(p, stage)
        top_files.append((sz, rel))
        if rel.startswith("usr/lib/arm-linux-gnueabihf/dri/") or any(k in fn for k in ("libEGL", "libGLES", "libgbm", "libglapi", "libgallium", "libdrm", "libexpat")):
            buckets["Mesa + DRM (etnaviv)"] += sz
        elif fn == "mzdd":
            buckets["mzdd"] += sz
        elif fn in ("libcrypto.so.3", "libssl.so.3"):
            buckets["OpenSSL (crypto+ssl)"] += sz
        elif fn in ("hostapd", "iw") or fn.startswith("libnl-"):
            buckets["Wi-Fi AP (hostapd+iw+libnl)"] += sz
        elif fn in ("dbus-daemon", "bluetoothd", "btmgmt") or any(fn.startswith(k) for k in ("libdbus", "libglib", "libpcre2", "libsystemd", "libgcrypt", "libgpg-error", "libzstd", "liblz4", "libdw", "libelf", "libreadline", "libtinfo", "libcap", "liblzma")):
            buckets["BT + D-Bus (+transitive)"] += sz
        elif fn.startswith("libstdc++"):
            buckets["libstdc++"] += sz
        elif fn == "busybox":
            buckets["BusyBox"] += sz
        elif fn in ("mzd-carrier", "mzd-boot", "mzd-vpu", "mzd-cam", "mzd-persist", "mzdctl", "mzd-check"):
            buckets["mzd-kit tools + daemons"] += sz
        elif rel.startswith("lib/firmware/"):
            buckets["Firmware (WL1285/VPU/SDMA)"] += sz
        elif fn in ("amixer", "aplay", "arecord") or fn.startswith("libasound") or rel.startswith("usr/share/alsa"):
            buckets["Audio (ALSA)"] += sz
        elif fn.startswith(("libc.so", "libm.so", "ld-linux", "libgcc_s", "libnss_", "libresolv", "libpthread", "libdl", "librt")):
            buckets["glibc + runtime"] += sz
        else:
            buckets["Other"] += sz

ir_raw = sum(buckets.values())
print("=== Phase 1.5 Per-Component Footprint Breakdown ===")
print(f"  Kernel raw (Image - initramfs):   {kern_raw/1048576:6.2f} MiB")
print(f"  Initramfs raw (unique inodes):    {ir_raw/1048576:6.2f} MiB")
for name, sz in sorted(buckets.items(), key=lambda x: -x[1]):
    print(f"    - {name:28s}  {sz/1048576:6.2f} MiB ({sz/1024:7.1f} KiB)")
top_files.sort(reverse=True)
print("  Top 10 largest initramfs files:")
for sz, rel in top_files[:10]:
    print(f"    * {sz/1024:7.1f} KiB  {rel}")
print(f"  FINAL zImage-dtb (compressed):    {zimg_sz/1048576:6.2f} MiB  (delta vs 17.30 MiB target: {(zimg_sz - 17.30*1048576)/1048576:+.2f} MiB; vs 17.808 MiB safe IBC /dev/ffx00 cap: {(zimg_sz - 17.808*1048576)/1048576:+.2f} MiB)")
TREEMAP_PYEOF

ls -lh "${BUILT_ARTIFACTS[@]}"
if [ -n "${HOST_UID:-}" ] && [ -n "${HOST_GID:-}" ]; then
  chown -R "${HOST_UID}:${HOST_GID}" /preview 2>/dev/null || true
fi
'

if [ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ]; then
  RAW_FB_CPIO="$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}-fastboot.cpio"
  ZST_FB_CPIO="$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}-fastboot.cpio.zst"
  if [ -f "$RAW_FB_CPIO" ]; then
    echo "=== Compressing Split-TOOB type=1 initrd with host zstd -19 ==="
    zstd -19 -T1 -f -q "$RAW_FB_CPIO" -o "$ZST_FB_CPIO"
    rm -f "$RAW_FB_CPIO"
  fi
  ZIMG_FB="$GREENLIGHT_OUT_DIR/zImage-7.3.7-greenlight-${IMAGE_TAG}-fastboot-${GREENLIGHT_KERNEL_COMP}-dtb"
  python3 - "$ZIMG_FB" "$ZST_FB_CPIO" "$GREENLIGHT_KERNEL_COMP" << 'FB_SUM_PYEOF'
import os, sys
zimg, initrd, comp = sys.argv[1:4]
zsz = os.path.getsize(zimg)
isz = os.path.getsize(initrd)
safe_cap = 36472 * 512  # 18,673,664 B (17.808 MiB safe IBC /dev/ffx00 cap)
stock_cpio = 3987456    # ~3.803 MiB (7,788 Stock sectors packed inside type=1 CPIO)
tot = zsz + isz
tot_with_stock = tot + stock_cpio
print(f"=== Phase 2B Split-TOOB Footprint ({comp.upper()} kernel + ZSTD-19 initrd) ===")
print(f"  type=0 kernel+DTB ({os.path.basename(zimg)}): {zsz:>10,d} B ({zsz/1048576:6.3f} MiB)")
print(f"  type=1 initrd     ({os.path.basename(initrd)}): {isz:>10,d} B ({isz/1048576:6.3f} MiB)")
print(f"  Combined (no stock CPIO):           {tot:>10,d} B ({tot/1048576:6.3f} MiB)  headroom={(safe_cap - tot)/1024:+8.1f} KiB vs 17.808 MiB cap")
print(f"  Projected (+3.803 MiB Stock CPIO):  {tot_with_stock:>10,d} B ({tot_with_stock/1048576:6.3f} MiB)  headroom={(safe_cap - tot_with_stock)/1024:+8.1f} KiB vs 17.808 MiB cap")
FB_SUM_PYEOF
fi

# Emit reproducible mzd-kit-base-<ver>.tar.zst (or --emit-base-tarball) when requested or zstd is available
BASE_BUNDLE_OUT="${MZD_EMIT_BASE_TARBALL:-}"
if [ -z "$BASE_BUNDLE_OUT" ] && command -v zstd >/dev/null 2>&1; then
  BASE_BUNDLE_OUT="$GREENLIGHT_OUT_DIR/mzd-kit-base-${MZD_KIT_VERSION}.tar.zst"
fi
if [ -n "$BASE_BUNDLE_OUT" ]; then
  if [ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ]; then
    BUNDLE_ZIMG="$GREENLIGHT_OUT_DIR/zImage-7.3.7-greenlight-${IMAGE_TAG}-fastboot-${GREENLIGHT_KERNEL_COMP}"
    BUNDLE_DTB="$GREENLIGHT_OUT_DIR/imx6q-mazda-cmu-fastboot.dtb"
    if [ -f "$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}-fastboot.cpio.zst" ]; then
      BUNDLE_INITRD="$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}-fastboot.cpio.zst"
    else
      BUNDLE_INITRD="$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}-fastboot.cpio"
    fi
    BUNDLE_PROF="fastboot-emmc-boot1"
  else
    BUNDLE_ZIMG="$GREENLIGHT_OUT_DIR/zImage-7.3.7-greenlight-${IMAGE_TAG}"
    BUNDLE_DTB="$GREENLIGHT_OUT_DIR/imx6q-mazda-cmu.dtb"
    case "${GREENLIGHT_INITRAMFS_COMPRESS}" in
      xz) BUNDLE_INITRD="$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}.cpio.xz" ;;
      *)  BUNDLE_INITRD="$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}.cpio.gz" ;;
    esac
    if [ ! -f "$BUNDLE_INITRD" ]; then
      for cand in \
        "$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}.cpio.gz" \
        "$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}.cpio.xz" \
        "$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}.cpio"; do
        if [ -f "$cand" ]; then
          BUNDLE_INITRD="$cand"
          break
        fi
      done
    fi
    BUNDLE_PROF="sd-only"
  fi
  BUNDLE_KEXEC=""
  [ -f "$GREENLIGHT_OUT_DIR/oc_kexec_jump-${IMAGE_TAG}.ko" ] && BUNDLE_KEXEC="$GREENLIGHT_OUT_DIR/oc_kexec_jump-${IMAGE_TAG}.ko"
  BUNDLE_STAGE1="$MZD_STAGE1_BIN"
  BUNDLE_STAGE2_OV="$MZD_STAGE2_OVERLAY"
  if [ -z "$BUNDLE_STAGE2_OV" ] && [ -n "$BUNDLE_STAGE1" ] && [ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ] \
    && [ -f "$GREENLIGHT_OUT_DIR/option-a2-ffx00" ] && [ -f "$GREENLIGHT_OUT_DIR/mzd-carrier" ] \
    && [ -n "$BUNDLE_KEXEC" ]; then
    AUTO_S2_OV="$GREENLIGHT_OUT_DIR/stage2-overlay-${IMAGE_TAG}.cpio.gz"
    build_stage2_overlay_cpio_gz \
      "$GREENLIGHT_OUT_DIR/option-a2-ffx00" \
      "$GREENLIGHT_OUT_DIR/mzd-carrier" \
      "$BUNDLE_KEXEC" \
      "$AUTO_S2_OV"
    BUNDLE_STAGE2_OV="$AUTO_S2_OV"
  elif [ -z "$BUNDLE_STAGE1" ] && [ -n "$BUNDLE_STAGE2_OV" ]; then
    echo "INFO: --stage2-overlay provided without --stage1-bin; omitting unpaired stage2_overlay from base tarball" >&2
    BUNDLE_STAGE2_OV=""
  fi
  BUNDLE_SLOT_IR="$MZD_SLOT_INITRAMFS"
  if [ -z "$BUNDLE_SLOT_IR" ] && [ -n "$BUNDLE_STAGE1" ] && [ -f "$BUNDLE_INITRD" ]; then
    AUTO_SLOT_INIT="$REPO_DIR/bsp/mazda-gen1/init/slot-init"
    if [ -f "$GREENLIGHT_OUT_DIR/slot-init.elf" ]; then
      AUTO_SLOT_INIT="$GREENLIGHT_OUT_DIR/slot-init.elf"
    fi
    if [ "$AUTO_SLOT_INIT" = "$GREENLIGHT_OUT_DIR/slot-init.elf" ] && command -v lz4 >/dev/null 2>&1; then
      AUTO_SLOT_IR="$GREENLIGHT_OUT_DIR/slot-initramfs-${IMAGE_TAG}.cpio.lz4"
    else
      AUTO_SLOT_IR="$GREENLIGHT_OUT_DIR/slot-initramfs-${IMAGE_TAG}.cpio.zst"
    fi
    build_slot_initramfs_cpio \
      "$BUNDLE_INITRD" "" "" "$AUTO_SLOT_INIT" "$AUTO_SLOT_IR"
    BUNDLE_SLOT_IR="$AUTO_SLOT_IR"
  fi
  pack_mzd_kit_base_tarball \
    "$MZD_KIT_VERSION" "$BUNDLE_PROF" "$BUNDLE_ZIMG" "$BUNDLE_DTB" "$BUNDLE_INITRD" \
    "$BUNDLE_KEXEC" "$BASE_BUNDLE_OUT" "$BUNDLE_STAGE1" "$BUNDLE_STAGE2_OV" "$BUNDLE_SLOT_IR"
fi

echo "=== [3/3] DONE (profile=$([ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ] && echo fastboot-${GREENLIGHT_KERNEL_COMP} || echo live-usb), kexec_mode=${GREENLIGHT_KEXEC_MODE}, initramfs=${GREENLIGHT_INITRAMFS_COMPRESS}, bench=${GREENLIGHT_BENCH_MODE}): $GREENLIGHT_OUT_DIR ==="
echo "Next: pack any guest onto mzd-kit-base with mzd-pack or stage via mzd-carrier pack / mzd-boot."
