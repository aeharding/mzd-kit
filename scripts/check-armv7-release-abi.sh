#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Real ARMv7 release ELF cross-compile + `mzd-check elf --max-glibc 2.34` ABI gate.
#
# Intended to run inside a Debian 11 (`rust:1-bullseye`, glibc 2.31 <= 2.34) environment
# with `gcc-arm-linux-gnueabihf`, `g++-arm-linux-gnueabihf`, and `libc6-dev-armhf-cross`
# installed (zero QEMU required).
#
# Audits real linked release ARMv7-A hard-float ELFs across Layer-1 daemons, SDK CLI,
# C/C++ media daemons, and Rust + C11 starter templates for:
#   - ARMv7-A EABI5 hard-float (VFPv3-D16)
#   - GLIBC VERNEED <= 2.34
#   - Zero libatomic / 64-bit __atomic_*_8 symbols
#   - Zero X11 / libxcb dynamic dependencies
#   - Zero banned raw hardware paths (strict Layer-2 vs zero-brick Layer-1)
#
# Usage:
#   ./scripts/check-armv7-release-abi.sh [--max-glibc 2.34]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
MAX_GLIBC="2.34"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --max-glibc)
      MAX_GLIBC="$2"
      shift 2
      ;;
    -h|--help)
      sed -n '2,20p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

for tool in cargo arm-linux-gnueabihf-gcc arm-linux-gnueabihf-g++; do
  if ! command -v "${tool}" >/dev/null 2>&1; then
    echo "FAIL: required tool '${tool}' not found on PATH" >&2
    exit 1
  fi
done

cd "${ROOT_DIR}"

export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER="arm-linux-gnueabihf-gcc"
TARGET="armv7-unknown-linux-gnueabihf"
TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}"

echo "[armv7-abi] Building host mzd-check CLI"
cargo build --locked --bin mzd-check
MZD_CHECK="${TARGET_DIR}/debug/mzd-check"

echo "[armv7-abi] Cross-compiling ARMv7 release Rust targets (mzdd, mzd-persist, mzdctl, hello-cmu)"
cargo build --locked --release --target "${TARGET}" \
  -p mzdd \
  -p mzd-persist \
  -p mzdctl \
  -p hello-cmu

TMP_BIN="$(mktemp -d /tmp/mzd-armv7-abi.XXXXXX)"
trap 'rm -rf "${TMP_BIN}"' EXIT

echo "[armv7-abi] Cross-compiling ARMv7 C/C++ targets (hello-cmu-c, mzd-cam, mzd-vpu)"
arm-linux-gnueabihf-gcc -std=c11 -O2 -mcpu=cortex-a9 -mfpu=vfpv3-d16 -mfloat-abi=hard \
  -Wall -Wextra -Werror -Wpedantic \
  -I sdk/include \
  sdk/templates/hello-cmu/c/hello_cmu.c \
  -o "${TMP_BIN}/hello-cmu-c"

arm-linux-gnueabihf-gcc -O2 -mcpu=cortex-a9 -mfpu=vfpv3-d16 -mfloat-abi=hard \
  -Wall -Wextra -Werror -pthread \
  bsp/daemons/mzd-cam/mzd_cam.c \
  -o "${TMP_BIN}/mzd-cam" -lm

arm-linux-gnueabihf-g++ -O2 -std=c++17 -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard \
  -Wall -Wextra -Werror -pthread \
  bsp/daemons/mzd-vpu/mzd_vpu.cpp \
  -o "${TMP_BIN}/mzd-vpu" -lm

echo "[armv7-abi] Auditing Layer-2 / SDK ARMv7 release ELFs (--max-glibc ${MAX_GLIBC}, strict)"
"${MZD_CHECK}" elf "${TARGET_DIR}/${TARGET}/release/hello-cmu" --max-glibc "${MAX_GLIBC}"
"${MZD_CHECK}" elf "${TMP_BIN}/hello-cmu-c" --max-glibc "${MAX_GLIBC}"
"${MZD_CHECK}" elf "${TARGET_DIR}/${TARGET}/release/mzdctl" --max-glibc "${MAX_GLIBC}"
"${MZD_CHECK}" package sdk/templates/hello-cmu/mzd-guest.toml \
  --binary "${TARGET_DIR}/${TARGET}/release/hello-cmu" \
  --max-glibc "${MAX_GLIBC}"

echo "[armv7-abi] Auditing Layer-1 ARMv7 release ELFs (--max-glibc ${MAX_GLIBC} --layer1)"
"${MZD_CHECK}" elf "${TARGET_DIR}/${TARGET}/release/mzdd" --max-glibc "${MAX_GLIBC}" --layer1
"${MZD_CHECK}" elf "${TARGET_DIR}/${TARGET}/release/mzd-persist" --max-glibc "${MAX_GLIBC}" --layer1
"${MZD_CHECK}" elf "${TMP_BIN}/mzd-cam" --max-glibc "${MAX_GLIBC}" --layer1
"${MZD_CHECK}" elf "${TMP_BIN}/mzd-vpu" --max-glibc "${MAX_GLIBC}" --layer1

echo "ARMV7 RELEASE ABI GATE PASSED: all 7 ELFs verified (ARMv7-A hf, GLIBC <= ${MAX_GLIBC}, 0 libatomic, 0 X11)."
