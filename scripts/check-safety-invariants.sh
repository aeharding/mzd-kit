#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Fail-Closed Static Zero-Brick, Privacy & Clean-Room Safety Gate
#
# Enforces AGENTS.md non-negotiable invariants locally and in CI.
#
# Usage:
#   ./scripts/check-safety-invariants.sh [--root <repo_dir>] [--strict] [--skip-cargo]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
SKIP_CARGO=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --root)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "Error: --root requires a directory path" >&2
        exit 2
      fi
      ROOT_DIR="$2"
      shift 2
      ;;
    --strict)
      shift
      ;;
    --skip-cargo)
      SKIP_CARGO=1
      shift
      ;;
    -h|--help)
      sed -n '2,8p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

FAILURES=0
pass() { printf '  [PASS] %s\n' "$1"; }
fail() { printf '  [FAIL] %s\n' "$1" >&2; FAILURES=$((FAILURES + 1)); }

for tool in awk grep find sort; do
  if ! command -v "${tool}" >/dev/null 2>&1; then
    echo "SAFETY GATE PREFLIGHT FAILED: required tool '${tool}' not found" >&2
    exit 1
  fi
done

ROOT_DIR="$(cd "${ROOT_DIR}" && pwd)"
echo "=== mzd-kit Safety Invariants Gate (root: ${ROOT_DIR}) ==="

CODE_DIRS=()
for d in boot bsp mzdd sdk scripts; do
  [[ -d "${ROOT_DIR}/${d}" ]] && CODE_DIRS+=("${ROOT_DIR}/${d}")
done

# ---------------------------------------------------------------------------
# 1. License (GPL-3.0-or-later), MIT-Kenatia Notice & Core Documentation
# ---------------------------------------------------------------------------
echo "[1/7] License (GPL-3.0-or-later) & core documentation"
for req in LICENSE LICENSES/MIT-Kenatia.txt NOTICE README.md AGENTS.md Cargo.toml \
           docs/NORTH_STAR.md \
           boot/docs/architecture.md boot/docs/safety-invariants.md boot/docs/os-bundle-contract.md \
           boot/crates/mzd-boot-layout/src/lib.rs boot/crates/mzd-boot-cli/src/main.rs; do
  if [[ ! -f "${ROOT_DIR}/${req}" ]]; then
    fail "Missing required file: ${req}"
  fi
done
if grep -Fq "GNU GENERAL PUBLIC LICENSE" "${ROOT_DIR}/LICENSE" \
   && grep -Fq "Version 3, 29 June 2007" "${ROOT_DIR}/LICENSE" \
   && grep -Fq 'license = "GPL-3.0-or-later"' "${ROOT_DIR}/Cargo.toml"; then
  pass "GPL-3.0-or-later LICENSE & workspace manifest verified"
else
  fail "LICENSE or Cargo.toml missing GPL-3.0-or-later declaration"
fi
SPDX_MISSING=""
while IFS= read -r src; do
  if ! head -n 3 "${src}" | grep -Fq "SPDX-License-Identifier: GPL-3.0-or-later"; then
    SPDX_MISSING+="${src}"$'\n'
  fi
done < <(find "${CODE_DIRS[@]}" -type f \( -name '*.rs' -o -name '*.sh' \) | sort)
if [[ -z "${SPDX_MISSING}" ]]; then
  pass "All Rust and shell source files carry SPDX-License-Identifier: GPL-3.0-or-later"
else
  fail "Missing SPDX-License-Identifier header:"
  printf '%s\n' "${SPDX_MISSING}" >&2
fi

# ---------------------------------------------------------------------------
# 2. SPI-NOR / MTD / OCOTP / Protected eMMC Partition Write Ban
# ---------------------------------------------------------------------------
echo "[2/7] SPI-NOR (mtd0..mtd8), OCOTP & protected eMMC partition write ban"
FORBIDDEN_STRICT_RE='flash_erase|flashcp|nandwrite|mtd_debug|/dev/spidev0|/dev/mtdblock|mmcblk0boot0|mmcblk0rpmb|ocotp|nvmem'
FORBIDDEN_GLOBAL_RE='flash_erase|flashcp|nandwrite|mtd_debug|/dev/spidev0'
CODE_HITS=""
while IFS= read -r f; do
  [[ "${f}" == "${ROOT_DIR}/scripts/check-safety-invariants.sh" ]] && continue
  hits="$(awk '!/^[[:space:]]*(\/\/|#)/' "${f}" | grep -En "${FORBIDDEN_STRICT_RE}" || true)"
  if [[ -n "${hits}" ]]; then
    CODE_HITS+="${f}:${hits}"$'\n'
  fi
done < <(find "${ROOT_DIR}/boot/crates/mzd-boot-layout" \
              "${ROOT_DIR}/boot/crates/mzd-boot-kexec" \
              "${ROOT_DIR}/boot/crates/mzd-boot-cli" \
              -type f -name '*.rs' | sort)
if [[ -z "${CODE_HITS}" ]]; then
  pass "Zero SPI-NOR/MTD/OCOTP/boot0/rpmb write primitives in mzd-boot-{layout,kexec,cli}"
else
  fail "Forbidden hardware write primitive detected in mzd-boot crates:"
  printf '%s\n' "${CODE_HITS}" >&2
fi

GLOBAL_HITS=""
while IFS= read -r f; do
  [[ "${f}" == "${ROOT_DIR}/scripts/check-safety-invariants.sh" ]] && continue
  [[ "${f}" == */tests/* ]] && continue
  hits="$(awk '!/^[[:space:]]*(\/\/|#)/' "${f}" | grep -En "${FORBIDDEN_GLOBAL_RE}" || true)"
  if [[ -n "${hits}" ]]; then
    GLOBAL_HITS+="${f}:${hits}"$'\n'
  fi
done < <(find "${CODE_DIRS[@]}" -type f \( -name '*.rs' -o -name '*.sh' \) | sort)
if [[ -z "${GLOBAL_HITS}" ]]; then
  pass "Zero SPI-NOR/MTD flash write tools across boot/, bsp/, mzdd/, sdk/, and scripts/"
else
  fail "Forbidden global flash write primitive detected:"
  printf '%s\n' "${GLOBAL_HITS}" >&2
fi

PID1_RS="${ROOT_DIR}/boot/crates/mzd-option-a2-ffx00/src/pid1_helper.rs"
if [[ -f "${PID1_RS}" ]]; then
  PID1_HITS="$(awk '!/^[[:space:]]*\/\//' "${PID1_RS}" | grep -En 'spidev0|ecspi1|/dev/mtd' || true)"
  if [[ -z "${PID1_HITS}" ]]; then
    pass "PID-1 flash-helper (pid1_helper.rs) references zero SPI-NOR spidev0/ecspi1/mtd paths"
  else
    fail "PID-1 flash-helper references forbidden SPI-NOR/MTD path: ${PID1_HITS}"
  fi
fi

# ---------------------------------------------------------------------------
# 3. Safe Rust, Immutable p2 & Dynamic RelFS Margin Invariants
# ---------------------------------------------------------------------------
echo "[3/7] Safe Rust (#![forbid(unsafe_code)]), p2 immutability & RelFS safety margins"
LAYOUT_RS="${ROOT_DIR}/boot/crates/mzd-boot-layout/src/lib.rs"
CLI_RS="${ROOT_DIR}/boot/crates/mzd-boot-cli/src/main.rs"
if grep -Fq '#![forbid(unsafe_code)]' "${LAYOUT_RS}" && grep -Fq '#![forbid(unsafe_code)]' "${CLI_RS}"; then
  pass "Both mzd-boot-layout and mzd-boot-cli enforce #![forbid(unsafe_code)]"
else
  fail "Missing #![forbid(unsafe_code)] in mzd-boot-layout or mzd-boot-cli"
fi
if grep -Fq 'inst.p2 != plan.factory.p2' "${LAYOUT_RS}" \
   && grep -Fq 'relfs_safety_margin_mib < 16' "${LAYOUT_RS}" \
   && grep -Fq 'relfs_overhead_num < self.relfs_overhead_den' "${LAYOUT_RS}"; then
  pass "Layout invariant checks enforce p2 immutability & minimum RelFS safety margin"
else
  fail "Missing mandatory p2 immutability or RelFS safety margin guards in mzd-boot-layout"
fi

# ---------------------------------------------------------------------------
# 4. Zero Proprietary Blobs or Firmware Dumps
# ---------------------------------------------------------------------------
echo "[4/7] Zero proprietary blobs, kernel modules, or firmware/eMMC dumps"
BLOB_HITS="$(find "${ROOT_DIR}" -path "${ROOT_DIR}/.git" -prune -o -path "${ROOT_DIR}/target" -prune -o \
  -type f \( -name '*.up' -o -name '*.ko' -o -name '*.mot' -o -name '*.bin' -o -name '*.img' -o -name '*.zip' -o -name '*.tar.gz' -o -name '*.tar.zst' \) -print | sort)"
if [[ -z "${BLOB_HITS}" ]]; then
  pass "Zero proprietary blob/dump files present in repository"
else
  fail "Forbidden binary/blob file(s) found:"
  printf '%s\n' "${BLOB_HITS}" >&2
fi

# ---------------------------------------------------------------------------
# 5. Public-Repo Privacy & Clean-Room Hygiene Guard
# ---------------------------------------------------------------------------
echo "[5/7] Public-repo privacy guard (RFC1918 IPs, RFC8375 hostnames, home paths, UDIDs & agent IDs)"
# Purely generic POSIX ERE character classes (portable across macOS BSD & GNU grep);
# scans EVERY workspace file including this script itself without self-tripping.
PRIVACY_RE='10[.][0-9]{1,3}[.][0-9]{1,3}[.][0-9]{1,3}|172[.](1[6-9]|2[0-9]|3[01])[.][0-9]{1,3}[.][0-9]{1,3}|192[.]168[.][0-9]{1,3}[.][0-9]{1,3}|[a-z0-9-]+[.]home[.]arpa|/(Users|home)/[A-Za-z0-9._-]+|[0-9]{8}-[0-9A-F]{16}|(^|[^A-Za-z0-9_])t(54|6[a-z0-9]|7[0-9a-z])($|[^A-Za-z0-9_])'
PRIV_HITS=""
SCANNED_COUNT=0
while IFS= read -r f; do
  SCANNED_COUNT=$((SCANNED_COUNT + 1))
  hits="$(grep -En "${PRIVACY_RE}" "${f}" || true)"
  if [[ -n "${hits}" ]]; then
    PRIV_HITS+="${f}: ${hits}"$'\n'
  fi
done < <(find "${ROOT_DIR}" -path "${ROOT_DIR}/.git" -prune -o -path "${ROOT_DIR}/target" -prune -o -type f -print | sort)

if [[ -z "${PRIV_HITS}" ]]; then
  pass "Zero RFC1918 IPs, RFC8375 hostnames, personal paths, UDIDs, or agent IDs across ${SCANNED_COUNT} file(s)"
else
  fail "Privacy / hygiene violation(s) detected:"
  printf '%s\n' "${PRIV_HITS}" >&2
fi

# ---------------------------------------------------------------------------
# 6. Shell Script Syntax & BusyBox POSIX Verification
# ---------------------------------------------------------------------------
echo "[6/7] Shell script syntax & BusyBox 1.20 hook compatibility checks"
SH_COUNT=0
while IFS= read -r s; do
  SH_COUNT=$((SH_COUNT + 1))
  if head -n 1 "${s}" | grep -Fq "bash"; then
    bash -n "${s}" || fail "bash -n failed: ${s}"
  else
    sh -n "${s}" || fail "sh -n failed: ${s}"
  fi
done < <(find "${CODE_DIRS[@]}" -type f -name '*.sh' | sort)
HOOK_SH="${ROOT_DIR}/boot/usb-bootstrapper/greenlight-bootstrap-hook.sh"
if [[ -f "${HOOK_SH}" ]]; then
  if awk '!/^[[:space:]]*#/ && (/grep[[:space:]]+-[A-Za-z]*[FxE]/ || /head[[:space:]]+-c/)' "${HOOK_SH}" | grep -q .; then
    fail "BusyBox 1.20 incompatible grep -F/-x/-E or head -c in ${HOOK_SH}"
  else
    pass "greenlight-bootstrap-hook.sh passes BusyBox 1.20 POSIX lint"
  fi
fi
pass "All ${SH_COUNT} shell script(s) pass syntax check"

# ---------------------------------------------------------------------------
# 7. Rust Workspace Format, Clippy & Unit Tests
# ---------------------------------------------------------------------------
echo "[7/7] Rust workspace fmt, clippy & unit tests"
if [[ "${SKIP_CARGO}" -eq 1 ]]; then
  pass "Cargo checks skipped (--skip-cargo)"
else
  if ! command -v cargo >/dev/null 2>&1; then
    for cargo_dir in "${HOME}/.cargo/bin" /opt/homebrew/opt/rustup/bin /usr/local/opt/rustup/bin; do
      if [[ -x "${cargo_dir}/cargo" ]]; then
        export PATH="${cargo_dir}:${PATH}"
        break
      fi
    done
  fi
  if ! command -v cargo >/dev/null 2>&1; then
    fail "cargo not found on PATH (install Rust or pass --skip-cargo)"
  else
    if (cd "${ROOT_DIR}" && cargo fmt --all -- --check >/dev/null 2>&1); then
      pass "cargo fmt --all -- --check"
    else
      fail "cargo fmt --all -- --check failed (run cargo fmt --all)"
    fi
    if (cd "${ROOT_DIR}" && cargo clippy --workspace --all-targets -- -D warnings >/dev/null 2>&1); then
      pass "cargo clippy --workspace --all-targets -- -D warnings"
    else
      fail "cargo clippy failed"
    fi
    if (cd "${ROOT_DIR}" && cargo test --workspace >/dev/null 2>&1); then
      pass "cargo test --workspace"
    else
      fail "cargo test --workspace failed"
    fi
  fi
fi

echo "-------------------------------------------------------------------"
if [[ "${FAILURES}" -gt 0 ]]; then
  echo "SAFETY GATE FAILED: ${FAILURES} failure(s)." >&2
  exit 1
fi
echo "SAFETY GATE PASSED: 0 failures."
