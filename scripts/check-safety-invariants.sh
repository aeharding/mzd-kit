#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Unified 20-Check Fail-Closed Zero-Brick, BSP, HAL, Privacy & Build Safety Gate
#
# Combines all 7 boot/ zero-brick invariants with all 11 BSP/DTS/Kconfig/init/FMVSS111/DRM/
# double-compression/spawn-reaping invariants locally and in CI.
#
# Usage:
#   ./scripts/check-safety-invariants.sh [--root <repo_dir>] [--strict] [--fastboot-emmc-boot1]
#                                        [--zimage <path>] [--initrd <path>] [--skip-cargo]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
ZIMAGE_PATH=""
INITRD_PATH=""
FASTBOOT_EMMC_BOOT1=0
SKIP_CARGO=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --root)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "Error: --root requires a non-empty directory path" >&2
        exit 2
      fi
      ROOT_DIR="$2"
      shift 2
      ;;
    --zimage)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "Error: --zimage requires a non-empty file path" >&2
        exit 2
      fi
      ZIMAGE_PATH="$2"
      shift 2
      ;;
    --initrd)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "Error: --initrd requires a non-empty file path" >&2
        exit 2
      fi
      INITRD_PATH="$2"
      shift 2
      ;;
    --fastboot-emmc-boot1)
      FASTBOOT_EMMC_BOOT1=1
      shift
      ;;
    --strict)
      shift
      ;;
    --skip-cargo)
      SKIP_CARGO=1
      shift
      ;;
    -h|--help)
      sed -n '2,10p' "$0"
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

if [[ ! -d "${ROOT_DIR}" ]]; then
  echo "SAFETY GATE PREFLIGHT FAILED: root directory does not exist: ${ROOT_DIR}" >&2
  exit 1
fi
ROOT_DIR="$(cd "${ROOT_DIR}" && pwd)"

PROFILE_LABEL="sd-only"
[[ ${FASTBOOT_EMMC_BOOT1} -eq 1 ]] && PROFILE_LABEL="fastboot-emmc-boot1"
echo "=== mzd-kit Unified 20-Check Safety Gate (root: ${ROOT_DIR}, profile: ${PROFILE_LABEL}) ==="

CODE_DIRS=()
for d in boot bsp mzdd sdk scripts xtask; do
  [[ -d "${ROOT_DIR}/${d}" ]] && CODE_DIRS+=("${ROOT_DIR}/${d}")
done

SRC_SCAN_DIRS=()
for d in boot bsp mzdd sdk xtask; do
  [[ -d "${ROOT_DIR}/${d}" ]] && SRC_SCAN_DIRS+=("${ROOT_DIR}/${d}")
done

# ---------------------------------------------------------------------------
# 1. License (GPL-3.0-or-later), MIT-Kenatia Notice, Clean-Room & SPDX Headers
# ---------------------------------------------------------------------------
echo "[1/20] License (GPL-3.0-or-later), clean-room deps & SPDX headers"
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
BAD_CARGO_DEPS=""
while IFS= read -r mf; do
  if grep -Eqi '(catplay|libmfi|mfi_auth)' "${mf}"; then
    BAD_CARGO_DEPS+="${mf}"$'\n'
  fi
done < <(find "${ROOT_DIR}" -maxdepth 5 -path "${ROOT_DIR}/.git" -prune -o -path "${ROOT_DIR}/target" -prune -o -type f \( -name 'Cargo.toml' -o -name 'Cargo.lock' \) -print | sort)
if [[ -z "${BAD_CARGO_DEPS}" ]]; then
  pass "Zero unlicensed proprietary CarPlay/MFi crate dependencies across Cargo manifests"
else
  fail "Forbidden proprietary dependency reference in Cargo manifest(s): ${BAD_CARGO_DEPS}"
fi

# ---------------------------------------------------------------------------
# 2. SPI-NOR / MTD / OCOTP / Protected eMMC Partition Write Ban
# ---------------------------------------------------------------------------
echo "[2/20] SPI-NOR (mtd0..mtd8), OCOTP & protected eMMC partition write ban"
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
              "${ROOT_DIR}/boot/crates/mzd-boot-menu" \
              "${ROOT_DIR}/boot/crates/mzd-boot-cli" \
              -type f -name '*.rs' | sort)
if [[ -z "${CODE_HITS}" ]]; then
  pass "Zero SPI-NOR/MTD/OCOTP/boot0/rpmb write primitives in mzd-boot-{layout,kexec,menu,cli}"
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
done < <(find "${CODE_DIRS[@]}" -type f \( -name '*.rs' -o -name '*.sh' -o -name '*.c' -o -name '*.cpp' \) | sort)
if [[ -z "${GLOBAL_HITS}" ]]; then
  pass "Zero SPI-NOR/MTD flash write tools across boot/, bsp/, mzdd/, sdk/, and scripts/"
else
  fail "Forbidden global flash write primitive detected:"
  printf '%s\n' "${GLOBAL_HITS}" >&2
fi

PID1_RS="${ROOT_DIR}/boot/crates/mzd-option-a2-ffx00/src/pid1_helper.rs"
if [[ -f "${PID1_RS}" ]]; then
  PID1_BAD="$(awk '
    BEGIN { in_bc = 0; test_attr_pending = 0; in_test_block = 0; test_brace_depth = 0 }
    {
      line = $0; out = ""
      while (length(line) > 0) {
        if (in_bc) {
          idx = index(line, "*/")
          if (idx == 0) { line = "" } else { line = substr(line, idx + 2); in_bc = 0 }
        } else {
          idx_lc = index(line, "//"); idx_bc = index(line, "/*")
          if (idx_lc > 0 && (idx_bc == 0 || idx_lc < idx_bc)) { out = out substr(line, 1, idx_lc - 1); line = "" }
          else if (idx_bc > 0) { out = out substr(line, 1, idx_bc - 1); line = substr(line, idx_bc + 2); in_bc = 1 }
          else { out = out line; line = "" }
        }
      }
      if (!in_test_block && match(out, /^[[:space:]]*#\[cfg\(test\)\]/)) {
        test_attr_pending = 1; out = substr(out, RSTART + RLENGTH)
      }
      if (test_attr_pending || in_test_block) {
        n = length(out); in_q = 0
        for (i = 1; i <= n; i++) {
          ch = substr(out, i, 1)
          if (in_q) { if (ch == "\\" && i < n) { i++; continue }; if (ch == "\"") in_q = 0; continue }
          if (ch == "\"") { in_q = 1; continue }
          if (test_attr_pending) {
            if (ch == "{") { test_attr_pending = 0; in_test_block = 1; test_brace_depth = 1 }
            else if (ch == ";") { test_attr_pending = 0 }
          } else if (in_test_block) {
            if (ch == "{") { test_brace_depth++ }
            else if (ch == "}") { test_brace_depth--; if (test_brace_depth <= 0) { in_test_block = 0; test_brace_depth = 0 } }
          }
        }
        next
      }
      low = tolower(out)
      if (low ~ /(spidev0(\.[0-9]+)?|ecspi1|\/dev\/mtd|\/sys\/class\/mtd|(^|[^a-z0-9_])mtd([0-9]+|block)?([^a-z0-9_]|$))/) {
        printf "%d:%s\n", NR, out
      }
    }
  ' "${PID1_RS}")"
  if [[ -z "${PID1_BAD}" ]]; then
    pass "PID-1 flash-helper (pid1_helper.rs) references zero SPI-NOR spidev0.0 / ecspi1 / mtd paths (VIP spidev1.0 only)"
  else
    fail "PID-1 flash-helper references forbidden SPI-NOR/MTD path: ${PID1_BAD}"
  fi
fi

# ---------------------------------------------------------------------------
# 3. Safe Rust, Immutable p2 & Dynamic RelFS Margin Invariants
# ---------------------------------------------------------------------------
echo "[3/20] Safe Rust (#![forbid(unsafe_code)]), p2 immutability & RelFS safety margins"
LAYOUT_RS="${ROOT_DIR}/boot/crates/mzd-boot-layout/src/lib.rs"
TWO_STAGE_MBR_RS="${ROOT_DIR}/boot/crates/mzd-boot-layout/src/two_stage_mbr.rs"
CLI_RS="${ROOT_DIR}/boot/crates/mzd-boot-cli/src/main.rs"
if grep -Fq '#![forbid(unsafe_code)]' "${LAYOUT_RS}" && grep -Fq '#![forbid(unsafe_code)]' "${CLI_RS}"; then
  pass "Both mzd-boot-layout and mzd-boot-cli enforce #![forbid(unsafe_code)]"
else
  fail "Missing #![forbid(unsafe_code)] in mzd-boot-layout or mzd-boot-cli"
fi
if grep -Fq 'inst.p2 != plan.factory.p2' "${TWO_STAGE_MBR_RS}" \
   && grep -Fq 'relfs_safety_margin_mib < 16' "${LAYOUT_RS}" \
   && grep -Fq 'relfs_overhead_num < self.relfs_overhead_den' "${LAYOUT_RS}"; then
  pass "Layout invariant checks enforce p2 immutability & minimum RelFS safety margin"
else
  fail "Missing mandatory p2 immutability or RelFS safety margin guards in mzd-boot-layout"
fi

# ---------------------------------------------------------------------------
# 4. Zero Proprietary Blobs, Kernel Modules, or Firmware Dumps
# ---------------------------------------------------------------------------
echo "[4/20] Zero proprietary blobs, kernel modules, or firmware/eMMC dumps"
BLOB_HITS="$(find "${ROOT_DIR}" \
  \( -path "${ROOT_DIR}/.git" -o -path "${ROOT_DIR}/target" -o -path "*/target" \) -prune -o \
  -type f \( -name '*.up' -o -name '*.ko' -o -name '*.mot' -o -name '*.bin' -o -name '*.img' \
             -o -name '*.zip' -o -name '*.tar.gz' -o -name '*.tar.zst' -o -name '*.bts' \
             -o -name '*catplay*' -o -name '*libMFi*' -o -name '*MFi*' \) -print | sort)"
if [[ -z "${BLOB_HITS}" ]]; then
  pass "Zero proprietary blob/dump files present in repository"
else
  fail "Forbidden binary/blob file(s) found:"
  printf '%s\n' "${BLOB_HITS}" >&2
fi

# ---------------------------------------------------------------------------
# 5. Public-Repo Privacy & Clean-Room Hygiene Guard
# ---------------------------------------------------------------------------
echo "[5/20] Public-repo privacy guard (private IPs, RFC8375 hostnames, home paths, UDIDs & agent IDs)"
# Purely generic POSIX ERE character classes (portable across macOS BSD & GNU grep);
# allows only the documented on-car isolated CarPlay AP subnet 192.168.100.0/24 while blocking
# all 10.* / 172.16-31.* / other 192.168.* IPs, .home.arpa, home paths, UDIDs & agent IDs.
# Scans EVERY tracked + non-ignored file (including this script itself!) with zero exemptions.
PRIVACY_RE='(^|[^0-9.])(10[.][0-9]{1,3}[.][0-9]{1,3}[.][0-9]{1,3}|172[.](1[6-9]|2[0-9]|3[01])[.][0-9]{1,3}[.][0-9]{1,3}|192[.]168[.]([0-9]|[1-9][0-9]|1[0-9][1-9]|1[1-9]0|2[0-4][0-9]|25[0-5])[.][0-9]{1,3})([^0-9.]|$)|[a-z0-9-]+[.]home[.]arpa|/(Users|home)/[A-Za-z0-9._-]+|[0-9]{8}-[0-9A-F]{16}|(^|[^A-Za-z0-9_])t(54|6[0-35-9a-z]|7[0-9a-z])($|[^A-Za-z0-9_])'
PRIV_HITS=""
SCANNED_COUNT=0
PRIVACY_FILES=()
if command -v git >/dev/null 2>&1 && git -C "${ROOT_DIR}" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  while IFS= read -r -d '' rel_path; do
    [[ -z "${rel_path}" ]] && continue
    full_path="${ROOT_DIR}/${rel_path}"
    [[ -f "${full_path}" && ! -L "${full_path}" ]] && PRIVACY_FILES+=("${full_path}")
  done < <(git -C "${ROOT_DIR}" ls-files -z --cached --others --exclude-standard)
else
  while IFS= read -r -d '' full_path; do
    [[ -z "${full_path}" ]] && continue
    [[ -f "${full_path}" && ! -L "${full_path}" ]] && PRIVACY_FILES+=("${full_path}")
  done < <(find "${ROOT_DIR}" \
    \( -path "${ROOT_DIR}/.git" -o -path "${ROOT_DIR}/target" -o -path "*/target" \
       -o -path "${ROOT_DIR}/dist" -o -path "${ROOT_DIR}/build" \) -prune -o \
    -type f -print0)
fi
SCANNED_COUNT=${#PRIVACY_FILES[@]}
if [[ ${SCANNED_COUNT} -eq 0 ]]; then
  fail "Fail-closed: 0 repository files scanned in [5/20]"
else
  for f in "${PRIVACY_FILES[@]}"; do
    hits="$(grep -En "${PRIVACY_RE}" "${f}" || true)"
    if [[ -n "${hits}" ]]; then
      PRIV_HITS+="${f#"${ROOT_DIR}/"}: ${hits}"$'\n'
    fi
  done
  if [[ -z "${PRIV_HITS}" ]]; then
    pass "Zero private IPs, RFC8375 hostnames, personal paths, UDIDs, or agent IDs across ${SCANNED_COUNT} file(s)"
  else
    fail "Privacy / hygiene violation(s) detected:"
    printf '%s\n' "${PRIV_HITS}" >&2
  fi
fi

# ---------------------------------------------------------------------------
# 6. Shell Script Syntax & Stock BusyBox 1.20 Hook Verification
# ---------------------------------------------------------------------------
echo "[6/20] Shell script syntax & BusyBox 1.20 hook compatibility checks"
SH_COUNT=0
while IFS= read -r s; do
  SH_COUNT=$((SH_COUNT + 1))
  if head -n 1 "${s}" | grep -Fq "bash"; then
    bash -n "${s}" || fail "bash -n failed: ${s}"
  else
    sh -n "${s}" || fail "sh -n failed: ${s}"
  fi
done < <(find "${CODE_DIRS[@]}" -type f -name '*.sh' | sort)
for bs_sh in \
  "${ROOT_DIR}/boot/usb-bootstrapper/mzd-bootstrap-hook.sh" \
  "${ROOT_DIR}/boot/usb-bootstrapper/mzd-bootstrap.sh"; do
  if [[ ! -f "${bs_sh}" ]]; then
    fail "Missing required mzd-boot bootstrapper script: ${bs_sh#"${ROOT_DIR}/"}"
  elif awk '!/^[[:space:]]*#/ && (/grep[[:space:]]+-[A-Za-z]*[FxE]/ || /head[[:space:]]+-c/)' "${bs_sh}" | grep -q .; then
    fail "BusyBox 1.20 incompatible grep -F/-x/-E or head -c in ${bs_sh#"${ROOT_DIR}/"}"
  else
    pass "$(basename "${bs_sh}") passes BusyBox 1.20 POSIX lint"
  fi
done
LEGACY_BS_LEFT="$(find "${ROOT_DIR}/boot" -type f -name 'greenlight-bootstrap*' 2>/dev/null || true)"
if [[ -n "${LEGACY_BS_LEFT}" ]]; then
  fail "Legacy greenlight-bootstrap* file(s) still present in boot/: ${LEGACY_BS_LEFT}"
fi
pass "All ${SH_COUNT} shell script(s) pass syntax check"

# ---------------------------------------------------------------------------
# 7. Rust Workspace Format, Clippy, Unit Tests & Generated Docs Drift Check
# ---------------------------------------------------------------------------
echo "[7/20] Rust workspace fmt, clippy, unit tests & docs drift check"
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
    CARGO_TEST_LOG="$(mktemp "${TMPDIR:-/tmp}/mzd-safety-cargo-test.XXXXXX")"
    if (cd "${ROOT_DIR}" && cargo test --workspace >"${CARGO_TEST_LOG}" 2>&1); then
      pass "cargo test --workspace"
    else
      fail "cargo test --workspace failed (tail of output below):"
      tail -n 80 "${CARGO_TEST_LOG}" | sed 's/^/    | /' >&2 || true
    fi
    rm -f "${CARGO_TEST_LOG}"
    if (cd "${ROOT_DIR}" && cargo xtask docs --check >/dev/null 2>&1); then
      pass "cargo xtask docs --check"
    else
      fail "cargo xtask docs --check failed (run cargo xtask docs)"
    fi
  fi
fi

# ---------------------------------------------------------------------------
# 8. Zero-Brick DTS Hardware Locks (ecspi1, gpmi, usdhc3, ocotp, gpu_vg)
# ---------------------------------------------------------------------------
echo "[8/20] Zero-Brick DTS hardware locks & Phase 2B hard-RO kernel patches (profile: ${PROFILE_LABEL})"
BSP_BOARD_DIR="${ROOT_DIR}/bsp/mazda-gen1"
DTS_FILE="${BSP_BOARD_DIR}/imx6q-mazda-cmu.dts"
FASTBOOT_DTS_FILE="${BSP_BOARD_DIR}/imx6q-mazda-cmu-fastboot.dts"
if [[ ! -d "${BSP_BOARD_DIR}" ]]; then
  pass "No bsp/mazda-gen1 directory present (skipped)"
elif [[ ! -f "${DTS_FILE}" ]]; then
  fail "Missing DTS file: ${DTS_FILE}"
else
  DEFAULT_DTS_FILES=()
  while IFS= read -r dtsf; do
    [[ -z "${dtsf}" ]] && continue
    [[ "${dtsf}" == "${FASTBOOT_DTS_FILE}" ]] && continue
    DEFAULT_DTS_FILES+=("${dtsf}")
  done < <(find "${BSP_BOARD_DIR}" -maxdepth 2 -type f \( -name "*.dts" -o -name "*.dtsi" \) | sort)
  if [[ ${#DEFAULT_DTS_FILES[@]} -eq 0 ]]; then
    fail "No default SD-only DTS files found under ${BSP_BOARD_DIR}"
  else
    DTS_REPORT=""
    if ! DTS_REPORT="$(awk '
      BEGIN {
        in_block_comment = 0; cur_node = ""; brace_depth = 0; in_str = 0; stmt = ""
        forbidden_addr_re = "(ecspi@0*2008000|gpmi(-nand)?@0*112000|usdhc@0*2198000|ocotp@0*21bc000)"
      }
      function handle_stmt(s, node, depth,    st) {
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", s)
        if (s == "") return
        if (s ~ forbidden_addr_re) printf "BAD:unit_addr:forbidden_unit_address_override_in_%s\n", FILENAME
        if (node == "" || depth != 1) return
        if (s ~ /^\/delete-property\/[[:space:]]+status$/) {
          deleted_status[node] = 1; delete last_status[node]
        } else if (match(s, /^status[[:space:]]*=[[:space:]]*"[^"]*"$/)) {
          st = s; sub(/^status[[:space:]]*=[[:space:]]*"/, "", st); sub(/"$/, "", st)
          last_status[node] = st
          if (st != "disabled") ever_non_disabled[node] = st
        }
      }
      {
        line = $0; out = ""
        while (length(line) > 0) {
          if (in_block_comment) {
            idx = index(line, "*/")
            if (idx == 0) { line = "" } else { line = substr(line, idx + 2); in_block_comment = 0 }
          } else {
            idx = index(line, "/*")
            if (idx == 0) { out = out line; line = "" }
            else { out = out substr(line, 1, idx - 1); line = substr(line, idx + 2); in_block_comment = 1 }
          }
        }
        sub(/\/\/.*/, "", out)
        if (out ~ forbidden_addr_re) printf "BAD:unit_addr:forbidden_unit_address_or_path_override\n"
        n = length(out)
        for (i = 1; i <= n; i++) {
          ch = substr(out, i, 1)
          if (in_str) {
            stmt = stmt ch
            if (ch == "\\" && i < n) { i++; stmt = stmt substr(out, i, 1) }
            else if (ch == "\"") in_str = 0
            continue
          }
          if (ch == "\"") { in_str = 1; stmt = stmt ch }
          else if (ch == "{") {
            if (brace_depth == 0) {
              tmp = stmt; gsub(/^[[:space:]]+|[[:space:]]+$/, "", tmp)
              if (tmp ~ /^&[A-Za-z0-9_]+$/) cur_node = substr(tmp, 2)
              else cur_node = ""
            }
            stmt = ""; brace_depth++
          } else if (ch == "}") {
            handle_stmt(stmt, cur_node, brace_depth); stmt = ""
            if (brace_depth > 0) brace_depth--
            if (brace_depth == 0) cur_node = ""
          } else if (ch == ";") {
            handle_stmt(stmt, cur_node, brace_depth); stmt = ""
          } else { stmt = stmt ch }
        }
        stmt = stmt " "
      }
      END {
        n_nodes = split("ecspi1 gpmi usdhc3 ocotp gpu_vg", nodes, " ")
        for (i = 1; i <= n_nodes; i++) {
          nd = nodes[i]
          if (nd in deleted_status) printf "BAD:%s:status_deleted_via_delete_property\n", nd
          else if (nd in ever_non_disabled) printf "BAD:%s:enabled_as_%s\n", nd, ever_non_disabled[nd]
          else if (last_status[nd] != "disabled") printf "BAD:%s:missing_top_level_disabled_status\n", nd
          else printf "OK:%s\n", nd
        }
      }
    ' "${DEFAULT_DTS_FILES[@]}")"; then
      fail "DTS parser failed unexpectedly"
    else
      VERDICT_COUNT=0
      while IFS= read -r row; do
        [[ -z "${row}" ]] && continue
        case "${row}" in
          OK:*)
            node="${row#OK:}"
            pass "Default SD-only DTS &${node} explicitly status = \"disabled\" (top-level, never re-enabled/deleted)"
            VERDICT_COUNT=$((VERDICT_COUNT + 1))
            ;;
          BAD:unit_addr:*)
            fail "Zero-Brick DTS violation: forbidden unit-address/path override targeting internal flash/eMMC/eFuse (${DTS_FILE})"
            ;;
          BAD:*)
            rest="${row#BAD:}"; node="${rest%%:*}"; reason="${rest#*:}"
            fail "Zero-Brick DTS violation on &${node}: ${reason} (${DTS_FILE})"
            VERDICT_COUNT=$((VERDICT_COUNT + 1))
            ;;
        esac
      done <<< "${DTS_REPORT}"
      [[ ${VERDICT_COUNT} -lt 5 ]] && fail "DTS Zero-Brick check produced fewer than 5 node verdicts (${VERDICT_COUNT})"
    fi
  fi

  if [[ ${FASTBOOT_EMMC_BOOT1} -eq 1 && ! -f "${FASTBOOT_DTS_FILE}" ]]; then
    fail "Missing opt-in Phase 2B Fast-Boot DTS: ${FASTBOOT_DTS_FILE}"
  elif [[ -f "${FASTBOOT_DTS_FILE}" ]]; then
    FB_DTS_REPORT=""
    if ! FB_DTS_REPORT="$(awk '
      BEGIN {
        in_block_comment = 0; cur_node = ""; cur_subnode = ""; brace_depth = 0; in_str = 0; stmt = ""
        has_include_base = 0; usdhc3_boot1_guard = 0; usdhc3_boot1_deleted = 0
        usdhc3_no_18v = 0; usdhc3_no_18v_deleted = 0; alias_mmc0_usdhc3 = 0; alias_mmc2_deleted = 0
        forbidden_addr_re = "(ecspi@0*2008000|gpmi(-nand)?@0*112000|usdhc@0*2198000|ocotp@0*21bc000)"
      }
      function handle_stmt(s, node, subnode, depth,    st) {
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", s)
        if (s == "") return
        if (s ~ forbidden_addr_re) printf "BAD:unit_addr:forbidden_unit_address_override_in_%s\n", FILENAME
        if (node == "/" && subnode == "aliases" && depth == 2) {
          if (s ~ /^mmc0[[:space:]]*=[[:space:]]*&usdhc3$/) alias_mmc0_usdhc3 = 1
          else if (s ~ /^\/delete-property\/[[:space:]]+mmc0$/ || s ~ /^mmc0[[:space:]]*=/) alias_mmc0_usdhc3 = 0
          else if (s ~ /^\/delete-property\/[[:space:]]+mmc2$/) alias_mmc2_deleted = 1
          else if (s ~ /^mmc2[[:space:]]*=/) alias_mmc2_deleted = 0
          return
        }
        if (node == "" || depth != 1) return
        if (s ~ /^\/delete-property\/[[:space:]]+status$/) { deleted_status[node] = 1; delete last_status[node] }
        else if (node == "usdhc3" && s ~ /^\/delete-property\/[[:space:]]+mazda,boot1-only-rw$/) { usdhc3_boot1_deleted = 1; usdhc3_boot1_guard = 0 }
        else if (node == "usdhc3" && s == "mazda,boot1-only-rw") { usdhc3_boot1_guard = 1 }
        else if (node == "usdhc3" && s ~ /^\/delete-property\/[[:space:]]+no-1-8-v$/) { usdhc3_no_18v_deleted = 1; usdhc3_no_18v = 0 }
        else if (node == "usdhc3" && s == "no-1-8-v") { usdhc3_no_18v = 1 }
        else if (match(s, /^status[[:space:]]*=[[:space:]]*"[^"]*"$/)) {
          st = s; sub(/^status[[:space:]]*=[[:space:]]*"/, "", st); sub(/"$/, "", st)
          last_status[node] = st
          if (st != "disabled") ever_non_disabled[node] = st
        }
      }
      {
        line = $0
        if (line ~ /^[[:space:]]*#include[[:space:]]+"imx6q-mazda-cmu\.dts"[[:space:]]*$/) { has_include_base = 1; next }
        if (line ~ /^[[:space:]]*#/) next
        out = ""
        while (length(line) > 0) {
          if (in_block_comment) {
            idx = index(line, "*/")
            if (idx == 0) { line = "" } else { line = substr(line, idx + 2); in_block_comment = 0 }
          } else {
            idx = index(line, "/*")
            if (idx == 0) { out = out line; line = "" } else { out = out substr(line, 1, idx - 1); line = substr(line, idx + 2); in_block_comment = 1 }
          }
        }
        sub(/\/\/.*/, "", out)
        if (out ~ forbidden_addr_re) printf "BAD:unit_addr:forbidden_unit_address_or_path_override\n"
        n = length(out)
        for (i = 1; i <= n; i++) {
          ch = substr(out, i, 1)
          if (in_str) {
            stmt = stmt ch
            if (ch == "\\" && i < n) { i++; stmt = stmt substr(out, i, 1) } else if (ch == "\"") in_str = 0
            continue
          }
          if (ch == "\"") { in_str = 1; stmt = stmt ch }
          else if (ch == "{") {
            tmp = stmt; gsub(/^[[:space:]]+|[[:space:]]+$/, "", tmp)
            if (brace_depth == 0) {
              if (tmp ~ /^&[A-Za-z0-9_]+$/) cur_node = substr(tmp, 2)
              else if (tmp == "/") cur_node = "/"
              else cur_node = ""
              cur_subnode = ""
            } else if (brace_depth == 1 && cur_node == "/") cur_subnode = tmp
            stmt = ""; brace_depth++
          } else if (ch == "}") {
            handle_stmt(stmt, cur_node, cur_subnode, brace_depth); stmt = ""
            if (brace_depth > 0) brace_depth--
            if (brace_depth == 1) cur_subnode = ""
            if (brace_depth == 0) { cur_node = ""; cur_subnode = "" }
          } else if (ch == ";") { handle_stmt(stmt, cur_node, cur_subnode, brace_depth); stmt = "" }
          else { stmt = stmt ch }
        }
        stmt = stmt " "
      }
      END {
        if (!has_include_base) printf "BAD:include:missing_base_imx6q_mazda_cmu_dts_include\n"
        n_nodes = split("ecspi1 gpmi ocotp gpu_vg", nodes, " ")
        for (i = 1; i <= n_nodes; i++) {
          nd = nodes[i]
          if (nd in deleted_status) printf "BAD:%s:status_deleted_via_delete_property\n", nd
          else if (nd in ever_non_disabled) printf "BAD:%s:enabled_as_%s\n", nd, ever_non_disabled[nd]
          else if (last_status[nd] != "disabled") printf "BAD:%s:missing_top_level_disabled_status\n", nd
          else printf "OK_PERM:%s\n", nd
        }
        if ("usdhc3" in deleted_status) printf "BAD:usdhc3:status_deleted_via_delete_property\n"
        else if (last_status["usdhc3"] == "okay") {
          if (usdhc3_boot1_deleted || !usdhc3_boot1_guard) printf "BAD:usdhc3:enabled_without_mazda_boot1_only_rw_guard\n"
          else if (usdhc3_no_18v_deleted || !usdhc3_no_18v) printf "BAD:usdhc3:enabled_without_no_1_8_v_3v3_rail_guard\n"
          else if (!alias_mmc0_usdhc3 || !alias_mmc2_deleted) printf "BAD:usdhc3:missing_aliases_mmc0_usdhc3_or_delete_mmc2\n"
          else printf "OK_USDHC3:guarded\n"
        } else printf "BAD:usdhc3:expected_status_okay_in_fastboot_dts\n"
      }
    ' "${FASTBOOT_DTS_FILE}")"; then
      fail "Fast-Boot DTS parser failed unexpectedly"
    else
      FB_PERM_OK=0; FB_USDHC3_OK=0
      while IFS= read -r row; do
        [[ -z "${row}" ]] && continue
        case "${row}" in
          OK_PERM:*) FB_PERM_OK=$((FB_PERM_OK + 1)) ;;
          OK_USDHC3:guarded) FB_USDHC3_OK=1 ;;
          BAD:unit_addr:*) fail "Zero-Brick Fast-Boot DTS violation: forbidden unit-address/path override (${FASTBOOT_DTS_FILE})" ;;
          BAD:*) rest="${row#BAD:}"; fail "Zero-Brick Fast-Boot DTS violation on ${rest%%:*}: ${rest#*:} (${FASTBOOT_DTS_FILE})" ;;
        esac
      done <<< "${FB_DTS_REPORT}"
      if [[ ${FB_PERM_OK} -eq 4 && ${FB_USDHC3_OK} -eq 1 ]]; then
        pass "Opt-in Fast-Boot DTS keeps ecspi1/gpmi/ocotp/gpu_vg disabled and gates &usdhc3 with mazda,boot1-only-rw + no-1-8-v + aliases mmc0=&usdhc3"
      else
        fail "Opt-in Fast-Boot DTS incomplete verdict (perm=${FB_PERM_OK}/4, usdhc3_guarded=${FB_USDHC3_OK})"
      fi
    fi

    P_RELOC="${BSP_BOARD_DIR}/patches/0009-arm-compressed-reloc-ibc-initrd-0x1c000000.patch"
    P_HARDRO="${BSP_BOARD_DIR}/patches/0010-mmc-block-mazda-boot1-only-rw.patch"
    if [[ ! -f "${P_HARDRO}" ]]; then
      fail "Missing mandatory Phase 2B kernel hard-RO eMMC guard patch: ${P_HARDRO}"
    else
      HARDRO_OK=1
      for pat_spec in \
        '^\+.*of_machine_is_compatible\("mazda,cmu-gen1"\)|mazda,cmu-gen1 machine gate' \
        '^\+.*of_property_read_bool\(.*"mazda,boot1-only-rw"\)|mazda,boot1-only-rw DT property gate' \
        '^\+.*EXT_CSD_PART_CONFIG_ACC_BOOT0 \+ 1|boot1 partition selector' \
        '^\+#define MAZDA_BOOT1_MIN_SECTORS|dynamic >= 512 KiB boot1 floor' \
        '^\+#define MAZDA_P4_PARTNO[[:space:]]+4|compile-time p4-only partition constant' \
        '^\+#define MAZDA_P4_MIN_SECTORS|Two-stage >= 256 MiB mmcblk0p4 floor' \
        '^\+.*mmc_blk_mazda_init_p3_guard|two-stage p4 probe validator and non-p4 BD_READ_ONLY lock' \
        '^\+.*mmc_blk_mazda_req_write_allowed|immutable boot-time p4 LBA hardware fence' \
        '^\+.*xa_for_each_start\(&disk->part_tbl, idx, part, 1\)|non-p4 partition loop skips part0 so get_disk_ro stays 0' \
        '^\+.*bdev_set_flag\(part, BD_READ_ONLY\)|non-p4 partition BD_READ_ONLY lock (including Stage 2 p3 forever)' \
        '^\+.*bdev_partno\(part\) != MAZDA_P4_PARTNO|strict compile-time partno==4 write gate' \
        '^\+.*MBR/p1/p2/p3/p5\+ kernel-enforced RO|two-stage p3 permanent hard-RO guarantee' \
        '^\+.*md->read_only = 1;|un-bypassable md->read_only = 1 lock' \
        '^\+.*\.set_read_only[[:space:]]*=[[:space:]]*mmc_blk_set_read_only|BLKROSET rejection hook' \
        '^\+.*skipping RPMB partition|RPMB allocation skip' \
        '^\+.*refusing write/erase op|mmc_blk_mq_issue_rq write/discard/erase rejection' \
        '^\+.*rq_data_dir\(req\) == WRITE|mmc_blk_rw_rq_prep write rejection' \
        '^\+.*mmc_blk_part_switch\(card, md->part_type\)|mmc_blk_shutdown PARTITION_ACCESS=0 restore' \
        '^\+#include <linux/kexec\.h>|mmc.c kexec_in_progress header' \
        '^\+.*kexec_in_progress|mmc_shutdown warm kexec_in_progress gate' \
        '^\+.*_mmc_flush_cache\(host\)|mmc_shutdown kexec cache flush' \
        '^\+.*mmc_deselect_cards\(host\)|mmc_shutdown kexec card deselect' \
        '^\+.*mmc_go_idle\(host\)|mmc_shutdown kexec CMD0 GO_IDLE_STATE'; do
        pat="${pat_spec%%|*}"; desc="${pat_spec#*|}"
        if ! grep -Eq "${pat}" "${P_HARDRO}"; then
          fail "Fast-Boot hard-RO patch 0010 missing required added-line guard (${desc}): ${P_HARDRO}"
          HARDRO_OK=0
        fi
      done
      if grep -Eq '^\+.*bdev_set_flag\(disk->part0, BD_READ_ONLY\)' "${P_HARDRO}"; then
        fail "Fast-Boot hard-RO patch 0010 must NOT set BD_READ_ONLY on disk->part0 (poisons get_disk_ro() and locks mmcblk0p4 RO!)"
        HARDRO_OK=0
      fi
      if grep -Eq '^\+.*MAZDA_P3_MIN_SECTORS' "${P_HARDRO}"; then
        fail "Fast-Boot hard-RO patch 0010 must NOT reintroduce legacy 3-partition p3 RW unlock (p3 is permanently RO!)"
        HARDRO_OK=0
      fi
      if [[ "$(grep -cE '^\+.*return -EPERM;' "${P_HARDRO}" || true)" -lt 3 ]]; then
        fail "Fast-Boot hard-RO patch 0010 must return -EPERM in power_ro_lock_store, MMC_IOC_CMD, and MMC_IOC_MULTI_CMD"
        HARDRO_OK=0
      fi
      if [[ "$(grep -cE '^\+.*-EROFS;' "${P_HARDRO}" || true)" -lt 3 ]]; then
        fail "Fast-Boot hard-RO patch 0010 must return -EROFS in force_ro_store, mmc_blk_set_read_only, and mmc_blk_rw_rq_prep"
        HARDRO_OK=0
      fi
      [[ ${HARDRO_OK} -eq 1 ]] && pass "Kernel hard-RO + kexec idle patch 0010 verified (all 15 guards + EPERM/EROFS)"
    fi

    if [[ ${FASTBOOT_EMMC_BOOT1} -eq 1 ]]; then
      if [[ ! -f "${P_RELOC}" ]]; then
        fail "Missing mandatory Phase 2B head.S initrd relocation patch: ${P_RELOC}"
      elif grep -Eq '^\+#ifdef CONFIG_ARM_ATAG_DTB_COMPAT' "${P_RELOC}" \
        && grep -Eq '^\+.*0x10800000' "${P_RELOC}" \
        && grep -Eq '^\+.*0x1C000000' "${P_RELOC}" \
        && grep -Eq '^\+.*0x54420005' "${P_RELOC}"; then
        pass "Split-TOOB head.S initrd relocation patch 0009 verified (0x10800000 -> 0x1C000000)"
      else
        fail "Split-TOOB head.S patch 0009 missing required ATAG_INITRD2 0x10800000 -> 0x1C000000 markers"
      fi
    fi
  fi
fi

# ---------------------------------------------------------------------------
# 9. Zero-Brick Kernel Config Locks (ALL 13 mandatory lock-offs)
# ---------------------------------------------------------------------------
echo "[9/20] Zero-Brick kernel.fragment locks (all 13 mandatory symbols)"
KFRAG="${BSP_BOARD_DIR}/kernel.fragment"
KFRAG_FB="${BSP_BOARD_DIR}/kernel-fastboot.fragment"
if [[ ! -d "${BSP_BOARD_DIR}" ]]; then
  pass "No bsp/mazda-gen1 directory present (skipped)"
elif [[ ! -f "${KFRAG}" ]]; then
  fail "Missing kernel fragment: ${KFRAG}"
else
  MANDATORY_KCONFIG_LOCKS=(
    CONFIG_IMX_THERMAL CONFIG_MTD CONFIG_MTD_BLOCK CONFIG_MTD_SPI_NOR CONFIG_MTD_RAW_NAND
    CONFIG_MTD_NAND_GPMI_NAND CONFIG_SPI_FSL_QUADSPI CONFIG_DRM_MSM CONFIG_RTC_NVMEM
    CONFIG_NVMEM CONFIG_NVMEM_IMX_OCOTP CONFIG_NVMEM_IMX_IIM CONFIG_NVMEM_SNVS_LPGPR
  )
  KFRAG_OK=0
  for sym in "${MANDATORY_KCONFIG_LOCKS[@]}"; do
    if grep -Eq "^# ${sym} is not set$" "${KFRAG}"; then
      KFRAG_OK=$((KFRAG_OK + 1))
    else
      fail "kernel.fragment missing required zero-brick lock: '# ${sym} is not set'"
    fi
  done
  [[ ${KFRAG_OK} -eq ${#MANDATORY_KCONFIG_LOCKS[@]} ]] && pass "All ${#MANDATORY_KCONFIG_LOCKS[@]} mandatory zero-brick Kconfig symbols explicitly '# ... is not set'"

  BAD_KCONFIG="$(grep -En '^(CONFIG_MTD(_[A-Z0-9_]+)?|CONFIG_NVMEM(_[A-Z0-9_]+)?|CONFIG_SPI_FSL_QUADSPI|CONFIG_DRM_MSM|CONFIG_RTC_NVMEM|CONFIG_IMX_THERMAL)=' "${KFRAG}" || true)"
  if [[ -n "${BAD_KCONFIG}" ]]; then
    fail "Forbidden internal-flash/fuse/transitive-NVMEM Kconfig enabled in kernel.fragment: ${BAD_KCONFIG}"
  else
    pass "Zero forbidden MTD/NVMEM/QuadSPI/DRM_MSM/RTC_NVMEM/IMX_THERMAL drivers enabled"
  fi
  if grep -Eq '^CONFIG_ARM_ATAG_DTB_COMPAT=' "${KFRAG}"; then
    fail "Default SD-only kernel.fragment MUST NOT enable CONFIG_ARM_ATAG_DTB_COMPAT"
  fi
fi

if [[ ${FASTBOOT_EMMC_BOOT1} -eq 1 && ! -f "${KFRAG_FB}" ]]; then
  fail "Missing opt-in Phase 2B Fast-Boot Kconfig fragment: ${KFRAG_FB}"
elif [[ -f "${KFRAG_FB}" ]]; then
  FB_KFRAG_OK=0
  for sym in "${MANDATORY_KCONFIG_LOCKS[@]}"; do
    if grep -Eq "^# ${sym} is not set$" "${KFRAG_FB}"; then
      FB_KFRAG_OK=$((FB_KFRAG_OK + 1))
    else
      fail "kernel-fastboot.fragment missing required zero-brick lock: '# ${sym} is not set'"
    fi
  done
  BAD_FB_KCONFIG="$(grep -En '^(CONFIG_MTD(_[A-Z0-9_]+)?|CONFIG_NVMEM(_[A-Z0-9_]+)?|CONFIG_SPI_FSL_QUADSPI|CONFIG_DRM_MSM|CONFIG_RTC_NVMEM|CONFIG_IMX_THERMAL)=' "${KFRAG_FB}" || true)"
  if [[ -n "${BAD_FB_KCONFIG}" ]]; then
    fail "Forbidden internal-flash/fuse/transitive-NVMEM Kconfig enabled in kernel-fastboot.fragment: ${BAD_FB_KCONFIG}"
  elif [[ ${FB_KFRAG_OK} -eq ${#MANDATORY_KCONFIG_LOCKS[@]} ]]; then
    pass "Opt-in kernel-fastboot.fragment preserves all ${#MANDATORY_KCONFIG_LOCKS[@]} zero-brick Kconfig locks"
  fi
  if [[ ${FASTBOOT_EMMC_BOOT1} -eq 1 ]]; then
    FB_CONTRACT_OK=1
    for req_line in \
      '^CONFIG_ARM_ATAG_DTB_COMPAT=y$' \
      '^CONFIG_ARM_ATAG_DTB_COMPAT_CMDLINE_EXTEND=y$' \
      '^# CONFIG_ARM_ATAG_DTB_COMPAT_CMDLINE_FROM_BOOTLOADER is not set$' \
      '^CONFIG_RD_ZSTD=y$' \
      '^CONFIG_INITRAMFS_SOURCE=""$'; do
      if ! grep -Eq "${req_line}" "${KFRAG_FB}"; then
        fail "kernel-fastboot.fragment missing required Split-TOOB setting matching '${req_line}'"
        FB_CONTRACT_OK=0
      fi
    done
    if grep -Eq '^CONFIG_ARM_ATAG_DTB_COMPAT_CMDLINE_FROM_BOOTLOADER=y' "${KFRAG_FB}"; then
      fail "kernel-fastboot.fragment MUST NOT enable CMDLINE_FROM_BOOTLOADER"
      FB_CONTRACT_OK=0
    fi
    [[ ${FB_CONTRACT_OK} -eq 1 ]] && pass "Opt-in kernel-fastboot.fragment Split-TOOB contract verified"
  fi
fi

# ---------------------------------------------------------------------------
# 10. GLSL ES 1.00 / Vivante GC2000 Static Shader Hygiene
# ---------------------------------------------------------------------------
echo "[10/20] GLSL ES 1.00 / Vivante GC2000 shader hygiene"
SHADER_CANDIDATES=()
RAW_SHADER_LIST="$(find "${SRC_SCAN_DIRS[@]}" -type f \
  \( -name "*.rs" -o -name "*.glsl" -o -name "*.frag" -o -name "*.vert" \) \
  ! -path "*/tests/*" ! -name "tests.rs" | sort)"
if [[ -n "${RAW_SHADER_LIST}" ]]; then
  while IFS= read -r f; do
    [[ -z "${f}" ]] && continue
    if grep -qE 'gl_FragColor|gl_Position' "${f}"; then
      SHADER_CANDIDATES+=("${f}")
    fi
  done <<< "${RAW_SHADER_LIST}"
fi
if [[ ${#SHADER_CANDIDATES[@]} -eq 0 ]]; then
  pass "0 GLSL shader files in current tree (GC2000 gate armed for mzdd/sdk shaders)"
else
  GLSL_ISSUES=0
  GLSL_SHADERS_SCANNED=0
  for sf in "${SHADER_CANDIDATES[@]}"; do
    rel="${sf#"${ROOT_DIR}/"}"
    IS_RS=0
    [[ "${sf}" == *.rs ]] && IS_RS=1
    REPORT="$(awk -v is_rs="${IS_RS}" '
      BEGIN { in_rs_bc = 0; test_attr_pending = 0; in_test_block = 0; test_brace_depth = 0; in_raw = 0; raw_hashes = 0; in_norm_str = 0; cur_str = ""; cur_start_ln = 0; shader_count = 0 }
      function strip_glsl_comments(src,    out, i, n, ch, nxt, in_bc, in_lc) {
        out = ""; n = length(src); in_bc = 0; in_lc = 0
        for (i = 1; i <= n; i++) {
          ch = substr(src, i, 1); nxt = (i < n) ? substr(src, i + 1, 1) : ""
          if (in_bc) { if (ch == "*" && nxt == "/") { in_bc = 0; i++ } else if (ch == "\n") out = out "\n" }
          else if (in_lc) { if (ch == "\n") { in_lc = 0; out = out "\n" } }
          else if (ch == "/" && nxt == "*") { in_bc = 1; i++ }
          else if (ch == "/" && nxt == "/") { in_lc = 1; i++ }
          else out = out ch
        }
        return out
      }
      function check_glsl_body(start_ln, raw_body,    clean, lines, n, i, l, ln, rest, m, args, a, b, num_re) {
        clean = strip_glsl_comments(raw_body)
        if (clean !~ /gl_FragColor|gl_Position/) return
        shader_count++
        if ((clean ~ /samplerExternalOES/) && (clean !~ /#extension[[:space:]]+GL_OES_EGL_image_external[[:space:]]*:[[:space:]]*(require|enable)/)) {
          printf "ERR:%d:samplerExternalOES used without #extension GL_OES_EGL_image_external\n", start_ln
        }
        num_re = "-?([0-9]+(\\.[0-9]*)?|\\.[0-9]+)"
        n = split(clean, lines, "\n")
        for (i = 1; i <= n; i++) {
          l = lines[i]; ln = start_ln + i - 1
          if (l ~ /OES_standard_derivatives/) printf "ERR:%d:forbidden OES_standard_derivatives (GC2000 unsupported)\n", ln
          if (l ~ /(^|[^A-Za-z0-9_])(fwidth|dFdx|dFdy)[[:space:]]*\(/) printf "ERR:%d:forbidden derivative builtin\n", ln
          if (l ~ /#version[[:space:]]+(300|310|320|130|140|150|330|4[0-9][0-9])/) printf "ERR:%d:non-GLSL-ES-1.00 #version\n", ln
          if (l ~ /(^|[^A-Za-z0-9_])pow[[:space:]]*\(/) printf "ERR:%d:forbidden pow() in GLSL ES 1.00\n", ln
          rest = l
          while (match(rest, "smoothstep[[:space:]]*\\([[:space:]]*" num_re "[[:space:]]*,[[:space:]]*" num_re "[[:space:]]*,")) {
            m = substr(rest, RSTART, RLENGTH); rest = substr(rest, RSTART + RLENGTH)
            sub(/^smoothstep[[:space:]]*\([[:space:]]*/, "", m); sub(/,$/, "", m)
            split(m, args, ","); gsub(/[[:space:]]/, "", args[1]); gsub(/[[:space:]]/, "", args[2])
            a = args[1] + 0.0; b = args[2] + 0.0
            if (a >= b) printf "ERR:%d:inverted smoothstep(%s, %s, ...)\n", ln, args[1], args[2]
          }
        }
      }
      {
        if (is_rs == 0) { cur_str = cur_str $0 "\n"; next }
        line = $0
        if (!in_raw && !in_norm_str && !in_rs_bc && !in_test_block && match(line, /^[[:space:]]*#\[cfg\(test\)\]/)) {
          test_attr_pending = 1; line = substr(line, RSTART + RLENGTH)
        }
        n = length(line); i = 1
        while (i <= n) {
          ch = substr(line, i, 1); nxt = (i < n) ? substr(line, i + 1, 1) : ""
          if (in_raw) {
            if (ch == "\"") {
              ok_close = 1
              for (h = 1; h <= raw_hashes; h++) { if (i + h > n || substr(line, i + h, 1) != "#") { ok_close = 0; break } }
              if (ok_close) { if (!in_test_block) check_glsl_body(cur_start_ln, cur_str); cur_str = ""; in_raw = 0; i += 1 + raw_hashes; continue }
            }
            cur_str = cur_str ch; i++; continue
          }
          if (in_norm_str) {
            if (ch == "\\" && i < n) { esc = substr(line, i + 1, 1); cur_str = cur_str (esc == "n" ? "\n" : esc); i += 2; continue }
            if (ch == "\"") { if (!in_test_block) check_glsl_body(cur_start_ln, cur_str); cur_str = ""; in_norm_str = 0; i++; continue }
            cur_str = cur_str ch; i++; continue
          }
          if (in_rs_bc) { if (ch == "*" && nxt == "/") { in_rs_bc = 0; i += 2 } else { i++ }; continue }
          if (ch == "/" && nxt == "/") break
          if (ch == "/" && nxt == "*") { in_rs_bc = 1; i += 2; continue }
          if (test_attr_pending) {
            if (ch == "{") { test_attr_pending = 0; in_test_block = 1; test_brace_depth = 1; i++; continue }
            else if (ch == ";") { test_attr_pending = 0; i++; continue }
          } else if (in_test_block) {
            if (ch == "{") test_brace_depth++
            else if (ch == "}") { test_brace_depth--; if (test_brace_depth <= 0) { in_test_block = 0; test_brace_depth = 0 } }
          }
          if (ch == "r") {
            prev_ch = (i > 1) ? substr(line, i - 1, 1) : ""
            if (prev_ch !~ /[A-Za-z0-9_]/) {
              j = i + 1; while (j <= n && substr(line, j, 1) == "#") j++
              if (j <= n && substr(line, j, 1) == "\"") {
                in_raw = 1; raw_hashes = j - (i + 1); cur_str = ""; cur_start_ln = NR; i = j + 1; continue
              }
            }
          }
          if (ch == "\"") { in_norm_str = 1; cur_str = ""; cur_start_ln = NR; i++; continue }
          i++
        }
        if (in_raw) cur_str = cur_str "\n"
      }
      END {
        if (is_rs == 0 && length(cur_str) > 0) check_glsl_body(1, cur_str)
        printf "COUNT:%d\n", shader_count
      }
    ' "${sf}")"
    while IFS= read -r rline; do
      [[ -z "${rline}" ]] && continue
      case "${rline}" in
        COUNT:*) GLSL_SHADERS_SCANNED=$((GLSL_SHADERS_SCANNED + ${rline#COUNT:})) ;;
        ERR:*) fail "GLSL violation in ${rel}: ${rline#ERR:}"; GLSL_ISSUES=$((GLSL_ISSUES + 1)) ;;
      esac
    done <<< "${REPORT}"
  done
  if [[ ${GLSL_ISSUES} -eq 0 ]]; then
    pass "All ${GLSL_SHADERS_SCANNED} production GLSL shader(s) across ${#SHADER_CANDIDATES[@]} file(s) obey GLSL ES 1.00 & GC2000 rules"
  fi
fi

# ---------------------------------------------------------------------------
# 11. Strict DRM Node Discovery, Zero Unauthorized /dev/mem & Zero RFC 8032 Prod Keys
# ---------------------------------------------------------------------------
echo "[11/20] Strict DRM node discovery (zero /dev/dri/card0), zero unauthorized /dev/mem & zero RFC 8032 prod keys"
CARD0_HITS=0
DEVMEM_HITS=0
RFC8032_HITS=0
SRC_SCANNED=0
SRC_LIST="$(find "${SRC_SCAN_DIRS[@]}" -type f \
  \( -name "*.rs" -o -name "*.c" -o -name "*.cpp" -o -name "*.h" \) \
  ! -path "*/tests/*" ! -name "tests.rs" ! -name "*_tests.rs" ! -name "test_*.c" ! -name "test_*.cpp" | sort)"
if [[ -z "${SRC_LIST}" ]]; then
  fail "Fail-closed: 0 production source files found in [11/20]"
else
  while IFS= read -r src; do
    [[ -z "${src}" ]] && continue
    SRC_SCANNED=$((SRC_SCANNED + 1))
    rel="${src#"${ROOT_DIR}/"}"
    IS_RS=0
    [[ "${src}" == *.rs ]] && IS_RS=1
    HITS="$(awk -v is_rs="${IS_RS}" '
      BEGIN { in_bc = 0; test_attr_pending = 0; in_test_block = 0; test_brace_depth = 0 }
      {
        line = $0; out = ""
        while (length(line) > 0) {
          if (in_bc) {
            idx = index(line, "*/")
            if (idx == 0) { line = "" } else { line = substr(line, idx + 2); in_bc = 0 }
          } else {
            idx_lc = index(line, "//"); idx_bc = index(line, "/*")
            if (idx_lc > 0 && (idx_bc == 0 || idx_lc < idx_bc)) { out = out substr(line, 1, idx_lc - 1); line = "" }
            else if (idx_bc > 0) { out = out substr(line, 1, idx_bc - 1); line = substr(line, idx_bc + 2); in_bc = 1 }
            else { out = out line; line = "" }
          }
        }
        if (is_rs == 1 && !in_test_block && match(out, /^[[:space:]]*#\[cfg\(test\)\]/)) {
          test_attr_pending = 1; out = substr(out, RSTART + RLENGTH)
        }
        if (is_rs == 1 && (test_attr_pending || in_test_block)) {
          n = length(out); in_q = 0
          for (i = 1; i <= n; i++) {
            ch = substr(out, i, 1)
            if (in_q) { if (ch == "\\" && i < n) { i++; continue }; if (ch == "\"") in_q = 0; continue }
            if (ch == "\"") { in_q = 1; continue }
            if (test_attr_pending) {
              if (ch == "{") { test_attr_pending = 0; in_test_block = 1; test_brace_depth = 1 }
              else if (ch == ";") { test_attr_pending = 0 }
            } else if (in_test_block) {
              if (ch == "{") test_brace_depth++
              else if (ch == "}") { test_brace_depth--; if (test_brace_depth <= 0) { in_test_block = 0; test_brace_depth = 0 } }
            }
          }
          next
        }
        if (out ~ /"\/dev\/dri\/card0"/) printf "CARD0:%d:%s\n", NR, out
        if (out ~ /"\/dev\/mem"/) printf "DEVMEM:%d:%s\n", NR, out
        low = tolower(out)
        if (low ~ /(9d61b19deffd5a60|d75a980182b10ab7|4ccd089b28ff96da|3d4017c3e843895a|c5aa8df43f9f837b|fc51cd8e6218a1a3)/) {
          printf "RFC8032:%d:%s\n", NR, out
        }
      }
    ' "${src}")"
    if [[ -n "${HITS}" ]]; then
      while IFS= read -r hit; do
        case "${hit}" in
          CARD0:*)
            rest="${hit#CARD0:}"; fail "Forbidden hardcoded /dev/dri/card0 in ${rel}:${rest%%:*}"
            CARD0_HITS=$((CARD0_HITS + 1)) ;;
          DEVMEM:*)
            rest="${hit#DEVMEM:}"; ln="${rest%%:*}"
            case "${rel}" in
              mzdd/crates/mzdd-sim/*)
                fail "Forbidden /dev/mem access in simulator crate ${rel}:${ln}"
                DEVMEM_HITS=$((DEVMEM_HITS + 1)) ;;
              boot/crates/mzd-carrier/src/platform.rs|mzdd/crates/mzd-hal-*/*) ;;
              *)
                fail "Forbidden /dev/mem access outside Layer-0 carrier stager / Layer-1 board HAL in ${rel}:${ln}"
                DEVMEM_HITS=$((DEVMEM_HITS + 1)) ;;
            esac ;;
          RFC8032:*)
            rest="${hit#RFC8032:}"; fail "Forbidden RFC 8032 TV#1..#3 hex key in production source ${rel}:${rest%%:*}"
            RFC8032_HITS=$((RFC8032_HITS + 1)) ;;
        esac
      done <<< "${HITS}"
    fi
  done <<< "${SRC_LIST}"
  [[ ${CARD0_HITS} -eq 0 ]] && pass "Zero hardcoded /dev/dri/card0 call sites across ${SRC_SCANNED} production source file(s)"
  [[ ${DEVMEM_HITS} -eq 0 ]] && pass "Zero unauthorized /dev/mem accesses across ${SRC_SCANNED} production source file(s)"
  [[ ${RFC8032_HITS} -eq 0 ]] && pass "Zero RFC 8032 TV#1..#3 hex keys across ${SRC_SCANNED} production source file(s)"
fi

# ---------------------------------------------------------------------------
# 12. Strict Layer-0 (boot/) OS-Agnostic & Layer-1 / Layer-2 HAL Decoupling Boundary
# ---------------------------------------------------------------------------
echo "[12/20] Strict Layer-0 (boot/) OS-agnostic & Layer-1 / Layer-2 HAL decoupling boundary"
HAL_BOUNDARY_BAD=0
MANIFESTS_SCANNED=0
while IFS= read -r manifest; do
  [[ -z "${manifest}" ]] && continue
  rel="${manifest#"${ROOT_DIR}/"}"
  case "${rel}" in
    # mzdd, board HAL crates, and host-only xtask doc automation may reference mzd-hal-*.
    mzdd/crates/mzdd/Cargo.toml|mzdd/crates/mzd-hal-*/Cargo.toml|xtask/Cargo.toml) continue ;;
  esac
  MANIFESTS_SCANNED=$((MANIFESTS_SCANNED + 1))
  BAD_DEP="$(awk '
    BEGIN { in_dev_deps = 0 }
    {
      line = $0; sub(/#.*/, "", line)
      if (line ~ /^[[:space:]]*\[/) in_dev_deps = (line ~ /dev-dependencies/)
      if (!in_dev_deps && match(line, /(mzd-hal-|greenlight-hal-)[A-Za-z0-9_-]+/)) {
        matched = substr(line, RSTART, RLENGTH)
        if (matched != "greenlight-hal-sim") printf "%d:%s\n", NR, matched
      }
    }
  ' "${manifest}")"
  if [[ -n "${BAD_DEP}" ]]; then
    fail "Decoupled crate ${rel} depends on board-specific HAL (${BAD_DEP})"
    HAL_BOUNDARY_BAD=$((HAL_BOUNDARY_BAD + 1))
  fi
done < <(find "${SRC_SCAN_DIRS[@]}" -maxdepth 4 -name "Cargo.toml" | sort)
if [[ ${MANIFESTS_SCANNED} -eq 0 ]]; then
  fail "Fail-closed: 0 crate manifests scanned in [12/20]"
elif [[ ${HAL_BOUNDARY_BAD} -eq 0 ]]; then
  pass "All ${MANIFESTS_SCANNED} decoupled crate manifest(s) stay cleanly isolated from board-specific HAL crates"
fi

BOOT_DECOUPLE_BAD=0
if [[ ! -f "${ROOT_DIR}/Cargo.lock" ]]; then
  fail "Missing workspace Cargo.lock for Layer-0 boot/ OS-agnostic dependency audit in [12/20]"
  BOOT_DECOUPLE_BAD=$((BOOT_DECOUPLE_BAD + 1))
elif ! command -v python3 >/dev/null 2>&1; then
  fail "python3 is required for Layer-0 boot/ OS-agnostic dependency audit in [12/20]"
  BOOT_DECOUPLE_BAD=$((BOOT_DECOUPLE_BAD + 1))
else
  BOOT_LOCK_OUT="" ; BOOT_LOCK_RC=0
  BOOT_LOCK_OUT="$(python3 -B - "${ROOT_DIR}/Cargo.lock" << 'BOOT_LOCK_PYEOF'
import re, sys
text = open(sys.argv[1], "r", encoding="utf-8").read()
pkgs = {}
for block in text.split("[[package]]")[1:]:
    m_name = re.search(r'^name = "([^"]+)"', block, re.M)
    if not m_name:
        continue
    name = m_name.group(1)
    deps = []
    m_deps = re.search(r'^dependencies = \[(.*?)\]', block, re.M | re.S)
    if m_deps:
        for d in re.findall(r'"([^"]+)"', m_deps.group(1)):
            deps.append(d.split()[0])
    pkgs.setdefault(name, set()).update(deps)
boot_crates = (
    "mzd-boot-layout",
    "mzd-boot-kexec",
    "mzd-boot-menu",
    "mzd-boot-cli",
    "mzd-carrier",
    "mzd-option-a2-ffx00",
)
zero_ext_crates = ("mzd-boot-layout", "mzd-boot-kexec", "mzd-boot-menu", "mzd-boot-cli")
banned = {
    "mzdd", "mzdd-core", "mzdd-sim", "mzd-hal-mazda-gen1",
    "mzd-protocol", "mzd-display", "mzd-dmabuf-egl",
    "mzd-pack", "mzd-check", "mzd-vm", "mzdctl", "mzd-persist", "libmzd",
    "serde", "serde_json", "serde_core", "serde_derive",
}
bad_hits = []
for root in boot_crates:
    if root not in pkgs:
        bad_hits.append(f"{root}:missing_from_cargo_lock")
        continue
    seen = set()
    stack = [root]
    while stack:
        cur = stack.pop()
        if cur in seen:
            continue
        seen.add(cur)
        for nxt in pkgs.get(cur, ()):
            stack.append(nxt)
    found = sorted(c for c in seen if c in banned or c.startswith("mzd-hal-"))
    if found:
        bad_hits.append(f"{root}:banned({','.join(found)})")
    if root in zero_ext_crates:
        ext = sorted(c for c in seen if c not in set(zero_ext_crates))
        if ext:
            bad_hits.append(f"{root}:external_deps({','.join(ext)})")
if bad_hits:
    print("BAD:" + " ".join(bad_hits))
    sys.exit(1)
print(f"OK:{len(boot_crates)}")
BOOT_LOCK_PYEOF
  )" || BOOT_LOCK_RC=$?
  if [[ ${BOOT_LOCK_RC} -ne 0 ]]; then
    fail "Layer-0 boot/ Cargo.lock closure violates OS-agnostic / zero-dep boundary: ${BOOT_LOCK_OUT}"
    BOOT_DECOUPLE_BAD=$((BOOT_DECOUPLE_BAD + 1))
  fi
fi

for safe_boot_src in \
  "boot/crates/mzd-boot-layout/src/lib.rs" \
  "boot/crates/mzd-boot-layout/src/os_meta.rs" \
  "boot/crates/mzd-boot-layout/src/mzb1.rs" \
  "boot/crates/mzd-boot-layout/src/mzb1_io.rs" \
  "boot/crates/mzd-boot-layout/src/classifier.rs" \
  "boot/crates/mzd-boot-layout/src/recovery.rs" \
  "boot/crates/mzd-boot-layout/src/two_stage_mbr.rs" \
  "boot/crates/mzd-boot-kexec/src/sha256.rs" \
  "boot/crates/mzd-boot-kexec/src/manifest.rs" \
  "boot/crates/mzd-boot-kexec/src/fdt.rs" \
  "boot/crates/mzd-boot-kexec/src/toob.rs" \
  "boot/crates/mzd-boot-kexec/src/zimage.rs" \
  "boot/crates/mzd-boot-menu/src/font_inter.rs" \
  "boot/crates/mzd-boot-menu/src/png.rs" \
  "boot/crates/mzd-boot-menu/src/state.rs" \
  "boot/crates/mzd-boot-menu/src/render.rs" \
  "boot/crates/mzd-boot-cli/src/main.rs" \
  "boot/crates/mzd-option-a2-ffx00/src/tar_stream.rs"; do
  if ! grep -Fq '#![forbid(unsafe_code)]' "${ROOT_DIR}/${safe_boot_src}"; then
    fail "Layer-0 module ${safe_boot_src} missing mandatory #![forbid(unsafe_code)]"
    BOOT_DECOUPLE_BAD=$((BOOT_DECOUPLE_BAD + 1))
  fi
done

if ! grep -Eq '^name[[:space:]]*=[[:space:]]*"mzd-carrier"' "${ROOT_DIR}/boot/crates/mzd-carrier/Cargo.toml" \
   || grep -Eq 'name[[:space:]]*=[[:space:]]*"greenlight[-_]boot"' "${ROOT_DIR}/boot/crates/mzd-carrier/Cargo.toml"; then
  fail "boot/crates/mzd-carrier/Cargo.toml must build neutral mzd-carrier lib/bin (not greenlight-boot)"
  BOOT_DECOUPLE_BAD=$((BOOT_DECOUPLE_BAD + 1))
fi

BOOT_RUNTIME_HITS=0
BOOT_RUNTIME_SCANNED=0
while IFS= read -r bfile; do
  [[ -z "${bfile}" ]] && continue
  BOOT_RUNTIME_SCANNED=$((BOOT_RUNTIME_SCANNED + 1))
  rel="${bfile#"${ROOT_DIR}/"}"
  if [[ "${bfile}" == *.rs ]]; then
    HITS="$(awk '
      BEGIN { in_bc = 0 }
      {
        line = $0; out = ""
        while (length(line) > 0) {
          if (in_bc) {
            idx = index(line, "*/")
            if (idx == 0) { line = "" } else { line = substr(line, idx + 2); in_bc = 0 }
          } else {
            idx_lc = index(line, "//"); idx_bc = index(line, "/*")
            if (idx_lc > 0 && (idx_bc == 0 || idx_lc < idx_bc)) { out = out substr(line, 1, idx_lc - 1); line = "" }
            else if (idx_bc > 0) { out = out substr(line, 1, idx_bc - 1); line = substr(line, idx_bc + 2); in_bc = 1 }
            else { out = out line; line = "" }
          }
        }
        if (out ~ /(^|[^A-Za-z0-9_])(mzdd|libmzd)([^A-Za-z0-9_]|$)|\/run\/mzd\/(hal\.sock|state\.shm|input\.sock)/) {
          printf "%d:%s\n", NR, out
        }
      }
    ' "${bfile}")"
  else
    HITS="$(awk '!/^[[:space:]]*#/ && (/(^|[^A-Za-z0-9_])(mzdd|libmzd)([^A-Za-z0-9_]|$)|\/run\/mzd\/(hal\.sock|state\.shm|input\.sock)/) { printf "%d:%s\n", NR, $0 }' "${bfile}")"
  fi
  if [[ -n "${HITS}" ]]; then
    fail "Layer-0 boot/ runtime file ${rel} references mzdd/libmzd (/run/mzd/*): ${HITS%%$'\n'*}"
    BOOT_RUNTIME_HITS=$((BOOT_RUNTIME_HITS + 1))
    BOOT_DECOUPLE_BAD=$((BOOT_DECOUPLE_BAD + 1))
  fi
done < <({
  find "${ROOT_DIR}/boot/crates" -path '*/src/*.rs' -type f
  find "${ROOT_DIR}/boot/usb-bootstrapper" -maxdepth 1 -name '*.sh' -type f
} | sort)

if [[ ${BOOT_RUNTIME_SCANNED} -eq 0 ]]; then
  fail "Fail-closed: 0 Layer-0 boot/ runtime source files scanned in [12/20]"
  BOOT_DECOUPLE_BAD=$((BOOT_DECOUPLE_BAD + 1))
fi

if [[ ${BOOT_DECOUPLE_BAD} -eq 0 ]]; then
  pass "All 6 Layer-0 boot/ crates & ${BOOT_RUNTIME_SCANNED} runtime file(s) have zero mzdd/libmzd/SDK coupling (mzd-boot-* zero-dep & #![forbid(unsafe_code)])"
fi

# ---------------------------------------------------------------------------
# 13. FMVSS 111 Reverse Interlock & Zero-Copy VPU/Camera ABI Locks
# ---------------------------------------------------------------------------
echo "[13/20] FMVSS 111 Reverse interlock & zero-copy VPU/Cam ABI locks"
CAM_C="${ROOT_DIR}/bsp/daemons/mzd-cam/mzd_cam.c"
VPU_CPP="${ROOT_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp"
if [[ -f "${CAM_C}" ]]; then
  if grep -Fq '_Static_assert(CAM_V4L2_CID_DEINTERLACING_MODE == V4L2_CID_DEINTERLACING_MODE' "${CAM_C}" \
     && grep -Fq 'buf_setup_failed' "${CAM_C}" \
     && ! grep -Eq 'adv7182_write_reg|i2c_smbus_write' "${CAM_C}"; then
    pass "mzd-cam enforces V4L2 UAPI _Static_assert, VDIC buf_setup_failed weave fallback & zero raw I2C writes"
  else
    fail "mzd-cam missing V4L2 UAPI _Static_assert, buf_setup_failed fallback, or contains raw I2C writes"
  fi
fi
if [[ -f "${VPU_CPP}" ]]; then
  if grep -Fq 'static_assert(sizeof(RegisterBuffersMsg) == 36' "${VPU_CPP}" \
     && grep -Fq 'static_assert(sizeof(PresentMsg) == 20' "${VPU_CPP}" \
     && grep -Fq 'static_assert(sizeof(ReleaseMsg) == 8' "${VPU_CPP}"; then
    pass "mzd-vpu enforces exact zero-copy DMABUF wire ABI static_asserts (36B/20B/8B)"
  else
    fail "mzd-vpu missing wire ABI static_asserts"
  fi
fi
if grep -Fq 'EXIT_DEFERRED_ON_REVERSE' "${ROOT_DIR}/boot/crates/mzd-boot-cli/src/main.rs" \
   && grep -Fq 'is_reverse_clear' "${ROOT_DIR}/boot/usb-bootstrapper/mzd-bootstrap-hook.sh"; then
  pass "FMVSS 111 Reverse interlock present in mzd-boot CLI and Stock bootstrap hook"
else
  fail "Missing FMVSS 111 Reverse interlock in mzd-boot CLI or bootstrap hook"
fi

# ---------------------------------------------------------------------------
# 14. Target BusyBox / POSIX `sh -n`, GNU-Flag & BusyBox 1.19 Static Trap Lint
# ---------------------------------------------------------------------------
echo "[14/20] Target BusyBox POSIX sh -n, GNU-flag & BusyBox 1.19 static trap lint"
TARGET_SH_FILES=()
if [[ -d "${BSP_BOARD_DIR}/init" ]]; then
  while IFS= read -r f; do
    [[ -n "${f}" ]] && TARGET_SH_FILES+=("${f}")
  done < <(find "${BSP_BOARD_DIR}/init" -maxdepth 1 -type f | sort)
fi
if [[ -d "${BSP_BOARD_DIR}/layers" ]]; then
  while IFS= read -r f; do
    [[ -n "${f}" ]] && TARGET_SH_FILES+=("${f}")
  done < <(find "${BSP_BOARD_DIR}/layers" -type f -name '*.sh' | sort)
fi
if [[ -d "${ROOT_DIR}/boot/usb-bootstrapper" ]]; then
  while IFS= read -r f; do
    [[ -n "${f}" ]] && TARGET_SH_FILES+=("${f}")
  done < <(find "${ROOT_DIR}/boot/usb-bootstrapper" -maxdepth 1 -type f -name '*.sh' | sort)
fi
if [[ ${#TARGET_SH_FILES[@]} -eq 0 ]]; then
  fail "Fail-closed: 0 target POSIX scripts found in [14/20]"
else
  SH_LINT_ISSUES=0
  SH_PARSER_LABEL="sh"
  if command -v busybox >/dev/null 2>&1 && busybox sh -c 'exit 0' >/dev/null 2>&1; then
    SH_PARSER_LABEL="busybox sh"
  fi
  for tsf in "${TARGET_SH_FILES[@]}"; do
    rel="${tsf#"${ROOT_DIR}/"}"
    first_line="$(head -n 1 "${tsf}" 2>/dev/null || true)"
    if [[ "${first_line}" != "#!/bin/sh" ]]; then
      fail "Target BusyBox script ${rel}:1 must start with '#!/bin/sh' (found: '${first_line}')"
      SH_LINT_ISSUES=$((SH_LINT_ISSUES + 1))
    fi
    if [[ "${SH_PARSER_LABEL}" == "busybox sh" ]]; then
      busybox sh -n "${tsf}" 2>/dev/null || { fail "busybox sh -n failed: ${rel}"; SH_LINT_ISSUES=$((SH_LINT_ISSUES + 1)); }
    else
      sh -n "${tsf}" 2>/dev/null || { fail "sh -n failed: ${rel}"; SH_LINT_ISSUES=$((SH_LINT_ISSUES + 1)); }
    fi
    SH_HITS="$(awk '
      BEGIN { sq = sprintf("%c", 39); in_sq = 0; in_dq = 0 }
      {
        line = $0; n = length(line); code = ""; no_comment = ""; started_in_sq = in_sq
        for (i = 1; i <= n; i++) {
          ch = substr(line, i, 1)
          if (in_sq) { if (!started_in_sq) no_comment = no_comment ch; if (ch == sq) in_sq = 0; continue }
          if (in_dq) {
            no_comment = no_comment ch
            if (ch == "\\" && i < n) { i++; no_comment = no_comment substr(line, i, 1); continue }
            if (ch == "\"") in_dq = 0
            continue
          }
          if (ch == "\\" && i < n) { nxt = substr(line, i + 1, 1); code = code ch nxt; no_comment = no_comment ch nxt; i++; continue }
          if (ch == sq) { in_sq = 1; code = code " "; if (!started_in_sq) no_comment = no_comment ch; continue }
          if (ch == "\"") { in_dq = 1; code = code " "; no_comment = no_comment ch; continue }
          if (ch == "#") { prev = (i > 1) ? substr(line, i - 1, 1) : ""; if (i == 1 || prev ~ /[[:space:];|&()]/) break }
          code = code ch; no_comment = no_comment ch
        }
        if (code ~ /(^|[[:space:];|&()!])\[\[([[:space:]]|$)/) printf "%d:Bashism [[ ... ]]\n", NR
        if (code ~ /(^|[[:space:];|&()])(declare|typeset)[[:space:]]/) printf "%d:Bashism declare/typeset\n", NR
        if (code ~ /(^|[[:space:];|&()])function[[:space:]]+[A-Za-z_][A-Za-z0-9_]*/) printf "%d:Bashism function keyword\n", NR
        if (code ~ /(^|[[:space:];|&()])set[[:space:]]+([^|;&]*[[:space:]])?-[A-Za-z]*o[[:space:]]+pipefail([[:space:];|&()]|$)/) printf "%d:Bashism set -o pipefail\n", NR
        if (code ~ /(^|[[:space:];|&()])[A-Za-z_][A-Za-z0-9_]*\+?=\(/) printf "%d:Bashism array assignment\n", NR
        if (code ~ /<<</) printf "%d:Bashism here-string <<<\n", NR
        if (code ~ /(^|[^0-9])&>/) printf "%d:Bashism &> redirection\n", NR
        if (code ~ /(^|[[:space:];|&()\/])printf[[:space:]][^|;&]*[^0-9]1?>[[:space:]]*\/dev\/null([[:space:];|&()]|$)/ || no_comment ~ /(^|[[:space:];|&()\/])printf[[:space:]][^|;&]*[^0-9]1?>[[:space:]]*\/dev\/null([[:space:];|&()]|$)/) printf "%d:BusyBox 1.19 crash trap (printf stdout -> /dev/null)\n", NR
        if (no_comment ~ /[^0-9]1?>[[:space:]]*\/dev\/null[[:space:]]+2>&1[[:space:]]*&([^&]|$)/ || no_comment ~ /2>&1[[:space:]]+1?>[[:space:]]*\/dev\/null[[:space:]]*&([^&]|$)/ || no_comment ~ /[^0-9]1?>[[:space:]]*\/dev\/null[[:space:]]+2>[[:space:]]*\/dev\/null[[:space:]]*&([^&]|$)/) printf "%d:Dangerous detached >/dev/null 2>&1 & daemon launch (hides crash output / BusyBox 1.19 trap)\n", NR
        if (code ~ /(^|[[:space:];|&()\/])ps[[:space:]]+(aux|-ef|-eo)([[:space:]]|$)/) printf "%d:BusyBox-incompatible GNU ps flag\n", NR
        if (no_comment ~ /(^|[[:space:];|&()\/])date[[:space:]]+[^;|&]*%N/) printf "%d:BusyBox-incompatible GNU date %%N\n", NR
        if (code ~ /(^|[[:space:];|&()\/])grep[[:space:]]+-[A-Za-z]*P([[:space:]]|$)/) printf "%d:BusyBox-incompatible GNU grep -P\n", NR
        if (code ~ /(^|[[:space:];|&()\/])sed[[:space:]]+-[A-Za-z]*r([[:space:]]|$)/) printf "%d:GNU sed -r flag\n", NR
        if (code ~ /(^|[[:space:];|&()\/])find[[:space:]].*[[:space:]]-printf([[:space:]]|$)/) printf "%d:BusyBox-incompatible GNU find -printf\n", NR
        if (code ~ /(^|[[:space:];|&()\/])sort[[:space:]]+-[A-Za-z]*V([[:space:]]|$)/) printf "%d:BusyBox-incompatible GNU sort -V\n", NR
      }
    ' "${tsf}")"
    if [[ -n "${SH_HITS}" ]]; then
      while IFS= read -r hit; do
        [[ -z "${hit}" ]] && continue
        fail "BusyBox/POSIX lint violation in ${rel}:${hit%%:*}: ${hit#*:}"
        SH_LINT_ISSUES=$((SH_LINT_ISSUES + 1))
      done <<< "${SH_HITS}"
    fi
  done
  [[ ${SH_LINT_ISSUES} -eq 0 ]] && pass "All ${#TARGET_SH_FILES[@]} target POSIX script(s) pass ${SH_PARSER_LABEL} -n, BusyBox GNU-flag & 1.19 static trap lint"
fi

# ---------------------------------------------------------------------------
# 15. MZD_* / CPRX_* Seam Contract Parity Gate & Legacy Monolith Purge Guard
# ---------------------------------------------------------------------------
echo "[15/20] MZD_* / CPRX_* seam contract parity gate & legacy monolith purge guard"
INIT_DIR="${BSP_BOARD_DIR}/init"
if [[ ! -d "${INIT_DIR}" ]]; then
  pass "No bsp/mazda-gen1/init directory present (skipped)"
else
  INIT_SCRIPTS=()
  while IFS= read -r isf; do
    [[ -n "${isf}" ]] && INIT_SCRIPTS+=("${isf}")
  done < <(find "${INIT_DIR}" -maxdepth 1 -type f | sort)
  if [[ ${#INIT_SCRIPTS[@]} -eq 0 ]]; then
    fail "Fail-closed: bsp/mazda-gen1/init exists with 0 scripts in [15/20]"
  else
    ENV_ISSUES=0
    ENV_EXPORTS_CHECKED=0
    EXTERNAL_CONTRACT_ENV_REGEX='^(MZD_DRM_DEVICE|MZD_GUEST_LOG_DIR)$'
    CHILD_CONTRACT_ENV_REGEX='^(MZD_VPU_STREAM_SOCK|MZD_VPU_VIDEO_SOCK|MZD_DRM_DEVICE|MZD_GUEST_LOG_DIR)$'
    for isf in "${INIT_SCRIPTS[@]}"; do
      rel="${isf#"${ROOT_DIR}/"}"
      ENV_REPORT="$(awk -v child_re="${CHILD_CONTRACT_ENV_REGEX}" '
        BEGIN { sq = sprintf("%c", 39); sq_inline_re = "^" sq "[^" sq "]*" sq "[[:space:]]+[^#[:space:]]"; bare_inline_re = "^[^\"" sq "[:space:]]+[[:space:]]+[^#[:space:]]" }
        {
          line = $0; sub(/^[[:space:]]+/, "", line)
          if (line == "" || substr(line, 1, 1) == "#") next
          if (line ~ /^export[[:space:]]+/) {
            rest = line; sub(/^export[[:space:]]+/, "", rest); sub(/[[:space:]]+#.*/, "", rest)
            n = split(rest, toks, /[[:space:]]+/)
            for (i = 1; i <= n; i++) {
              tok = toks[i]
              if (tok ~ /^(GL_|GREENLIGHT_)[A-Z0-9_]+(=.*)?$/) {
                v = tok; sub(/=.*/, "", v)
                printf "LEGACY_ENV:%d:%s\n", NR, v
              } else if (tok ~ /^MZD_[A-Z0-9_]+(=.*)?$/) {
                v = tok; sub(/=.*/, "", v); exported[v] = 1
                if (!(v in export_ln)) export_ln[v] = NR
              }
            }
            next
          }
          if (match(line, /^(GL_|GREENLIGHT_)[A-Z0-9_]+=/)) {
            v = substr(line, RSTART, RLENGTH - 1)
            printf "LEGACY_ENV:%d:%s\n", NR, v
          } else if (match(line, /^MZD_[A-Z0-9_]+=/)) {
            v = substr(line, RSTART, RLENGTH - 1); rhs = substr(line, RSTART + RLENGTH)
            inline_cmd = 0
            if (rhs ~ /^"[^"]*"[[:space:]]+[^#[:space:]]/ || rhs ~ sq_inline_re || rhs ~ bare_inline_re) inline_cmd = 1
            if (!inline_cmd && v ~ child_re && !(v in bare_ln)) bare_ln[v] = NR
          }
        }
        END {
          for (v in bare_ln) if (!(v in exported)) printf "UNEXPORTED:%d:%s\n", bare_ln[v], v
          for (v in export_ln) printf "EXPORTED:%d:%s\n", export_ln[v], v
        }
      ' "${isf}")"
      if [[ -n "${ENV_REPORT}" ]]; then
        while IFS= read -r erow; do
          [[ -z "${erow}" ]] && continue
          case "${erow}" in
            LEGACY_ENV:*)
              rest="${erow#LEGACY_ENV:}"; fail "Forbidden legacy GL_*/GREENLIGHT_* env var '${rest#*:}' in ${rel}:${rest%%:*}"
              ENV_ISSUES=$((ENV_ISSUES + 1)) ;;
            UNEXPORTED:*)
              rest="${erow#UNEXPORTED:}"; fail "Unexported child env contract '${rest#*:}' in ${rel}:${rest%%:*}"
              ENV_ISSUES=$((ENV_ISSUES + 1)) ;;
            EXPORTED:*)
              rest="${erow#EXPORTED:}"; ln="${rest%%:*}"; var="${rest#*:}"
              ENV_EXPORTS_CHECKED=$((ENV_EXPORTS_CHECKED + 1))
              [[ "${var}" =~ ${EXTERNAL_CONTRACT_ENV_REGEX} ]] && continue
              if ! grep -rqE "(^|[^A-Za-z0-9_])${var}([^A-Za-z0-9_]|$)" "${SRC_SCAN_DIRS[@]}" 2>/dev/null; then
                fail "Orphaned exported env '${var}' in ${rel}:${ln} (no consumer in boot/, bsp/, mzdd/, sdk/, or contract allowlist)"
                ENV_ISSUES=$((ENV_ISSUES + 1))
              fi ;;
          esac
        done <<< "${ENV_REPORT}"
      fi
    done
    if grep -rqE '(/run/greenlight|run/greenlight(/|[^A-Za-z0-9_-]|$)|/etc/greenlight(/|[^A-Za-z0-9_-]|$)|etc/greenlight/)' "${ROOT_DIR}/bsp/" 2>/dev/null; then
      fail "Forbidden legacy /run/greenlight or /etc/greenlight path found under bsp/"
      ENV_ISSUES=$((ENV_ISSUES + 1))
    fi
    if grep -rqE 'mzd_runtime_mode|greenlight-vpu|greenlight-h264-shm|greenlight-v4l2-cam|greenlight-carplay-rx|GREENLIGHT_DRIVE_DIAG|greenlight-drive-logs|GREENLIGHT_BENCH_GPS' "${ROOT_DIR}/bsp/" 2>/dev/null; then
      fail "Forbidden legacy monolith alias/fallback found under bsp/"
      ENV_ISSUES=$((ENV_ISSUES + 1))
    fi
    if [[ -f "${VPU_CPP}" ]] && grep -qE 'StdinFrameReader|STDIN_FILENO|run_stream_relay|standalone_mode' "${VPU_CPP}" 2>/dev/null; then
      fail "Forbidden legacy stdin/standalone mode found in bsp/daemons/mzd-vpu/mzd_vpu.cpp"
      ENV_ISSUES=$((ENV_ISSUES + 1))
    fi
    if ! command -v python3 >/dev/null 2>&1; then
      fail "python3 is required for cross-repo seam contract parity gate in [15/20]"
      ENV_ISSUES=$((ENV_ISSUES + 1))
    else
      SEAM_OUT="" ; SEAM_RC=0
      SEAM_OUT="$(python3 -B - "${ROOT_DIR}" << 'SEAM_PYEOF'
import os, re, shlex, sys

root = sys.argv[1]
errs = []

def read_req(rel):
    p = os.path.join(root, rel)
    if not os.path.isfile(p):
        errs.append(f"missing required seam contract file: {rel}")
        return ""
    with open(p, "r", encoding="utf-8") as fh:
        return fh.read()

vault_rs = read_req("bsp/daemons/mzd-persist/src/vault.rs")
init_sh = read_req("bsp/mazda-gen1/init/init")
lib_fast = read_req("bsp/mazda-gen1/init/lib-boot-fast.sh")
lib_rt = read_req("bsp/mazda-gen1/init/lib-runtime.sh")
cprxd_sh = read_req("bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh")
stick_sh = read_req("scripts/verify-consumer-stick.sh")
proto_rs = read_req("sdk/crates/mzd-protocol/src/lib.rs")
mzdd_main = read_req("mzdd/crates/mzdd/src/main.rs")
mzdd_srv = read_req("mzdd/crates/mzdd-core/src/server.rs")

# 1. Canonical Persistent Vault Paths SSOT
vault_consts = {
    "DEFAULT_BLUEZ_RUNTIME_DIR": "/var/lib/bluetooth",
    "DEFAULT_CARPLAY_RUNTIME_DIR": "/var/lib/greenlight/carplay",
    "DEFAULT_GUEST_RUNTIME_ROOT": "/var/lib/mzd/guest",
}
for cname, expected in vault_consts.items():
    m = re.search(rf'pub\s+const\s+{cname}\s*:\s*&str\s*=\s*"([^"]+)"', vault_rs)
    if not m or m.group(1) != expected:
        errs.append(f"vault.rs {cname} mismatch (expected {expected!r}, got {m.group(1) if m else None!r})")

for vpath in ("/var/lib/bluetooth", "/var/lib/greenlight/carplay", "/var/lib/mzd/guest"):
    if vpath not in init_sh:
        errs.append(f"bsp/mazda-gen1/init/init missing canonical vault path {vpath}")
for label, text in (("lib-boot-fast.sh", lib_fast), ("lib-runtime.sh", lib_rt)):
    for vpath in ("/var/lib/bluetooth", "/var/lib/greenlight/carplay"):
        if vpath not in text:
            errs.append(f"bsp/mazda-gen1/init/{label} missing canonical vault path {vpath}")
    if "/var/lib/mzd/cprxd" in text:
        errs.append(f"bsp/mazda-gen1/init/{label} references retired unpersisted /var/lib/mzd/cprxd")
if "/var/lib/mzd/cprxd" in init_sh:
    errs.append("bsp/mazda-gen1/init/init references retired unpersisted /var/lib/mzd/cprxd")
if "STATE_DIR=\"${CPRX_ROOT}/var/lib/greenlight/carplay\"" not in cprxd_sh:
    errs.append("cprxd.sh STATE_DIR must point to canonical ${CPRX_ROOT}/var/lib/greenlight/carplay")
if "BLUEZ_DIR=\"${CPRX_ROOT}/var/lib/bluetooth\"" not in cprxd_sh:
    errs.append("cprxd.sh BLUEZ_DIR must point to canonical ${CPRX_ROOT}/var/lib/bluetooth")
cprxd_active = "\n".join(ln for ln in cprxd_sh.splitlines() if not ln.lstrip().startswith("#"))
if re.search(r"(?:^|[;\s])STATE_DIR\s*=[^\n]*/var/lib/mzd/cprxd\b|\bCPRX_(?:HOMEKIT|BT_CACHE)\s*=[^\n]*/var/lib/mzd/cprxd\b|\bmkdir\b[^\n]*/var/lib/mzd/cprxd\b", cprxd_active):
    errs.append("cprxd.sh assigns STATE_DIR/CPRX_HOMEKIT/CPRX_BT_CACHE or mkdir into unpersisted /var/lib/mzd/cprxd")
if "/var/lib/greenlight/carplay" not in stick_sh or "/var/lib/mzd/cprxd" not in stick_sh:
    errs.append("scripts/verify-consumer-stick.sh missing canonical CarPlay vault enforcement")

# 2. Canonical /run/mzd/* & /run/cprxd/* Socket & SHM Paths SSOT
proto_consts = {
    "DEFAULT_RUN_DIR": "/run/mzd",
    "STATE_SHM_FILE": "state.shm",
    "CAM_SHM_FILE": "camera.shm",
    "INPUT_SOCK_FILE": "input.sock",
    "HAL_SOCK_FILE": "hal.sock",
    "CAMERA_SOCK_FILE": "camera.sock",
    "VIDEO_SOCK_FILE": "video.sock",
    "VPU_STREAM_SOCK_FILE": "vpu-stream.sock",
    "HEALTHY_FILE": "healthy",
}
for cname, expected in proto_consts.items():
    m = re.search(rf'pub\s+const\s+{cname}\s*:\s*&str\s*=\s*"([^"]+)"', proto_rs)
    if not m or m.group(1) != expected:
        errs.append(f"mzd-protocol {cname} mismatch (expected {expected!r}, got {m.group(1) if m else None!r})")

for req_path in ("/run/mzd", "/run/mzd/video.sock", "/run/mzd/vpu-stream.sock", "/run/mzd/camera.sock", "/run/mzd/healthy"):
    if req_path not in init_sh:
        errs.append(f"bsp/mazda-gen1/init/init missing canonical runtime endpoint {req_path}")
for sym in ("STATE_SHM_FILE", "INPUT_SOCK_FILE", "HAL_SOCK_FILE", "HEALTHY_FILE"):
    if sym not in mzdd_srv:
        errs.append(f"mzdd-core/src/server.rs missing mzd_protocol::{sym} endpoint constant")
if "CAM_SHM_FILE" not in mzdd_main:
    errs.append("mzdd/src/main.rs missing mzd_protocol::CAM_SHM_FILE endpoint constant")
for req_cprx in ("export CPRX_RUN_DIR=/run/cprxd", "export CPRX_CONTROL_SOCK=/run/cprxd/control.sock", "export CPRX_HID_SOCK=/run/cprxd/hid.sock", "export CPRX_VPU_SOCK=/run/mzd/vpu-stream.sock"):
    if req_cprx not in cprxd_sh:
        errs.append(f"cprxd.sh missing canonical socket contract line: {req_cprx}")
if re.search(r"export\s+CPRX_(?:RUN_DIR|CONTROL_SOCK|HID_SOCK)\s*=\s*[\"\x27]?/run/mzd\b", cprxd_active):
    errs.append("cprxd.sh violates sidecar quarantine by placing CPRX_RUN_DIR/CONTROL_SOCK/HID_SOCK under /run/mzd")

# 3. Sidecar CPRX_* Env Var Allowlist Parity (cprxd.sh <-> cprxd v0.4.1)
# Parse POSIX `export` statements and inline per-command env prefixes via shlex
# with a subshell state stack so inline (`export CPRX_FOO=1`), two-step
# (`CPRX_FOO=1; export CPRX_FOO`), bare (`export CPRX_FOO`), multi-var with
# command substitution (`export A=$(echo 1) CPRX_FOO=2`), and inline command
# env prefixes (`CPRX_FOO=1 exec cprxd`) are all caught without false positives
# on standalone shell variables (e.g. `CPRX_ROOT=...`), comments, or strings.
exported_cprx = set()
shell_prefix_words = {"then", "else", "do", "!", "{", "elif"}
lex = shlex.shlex(cprxd_sh, posix=True, punctuation_chars=";&|()\n")
lex.whitespace = " \t\r"
lex.whitespace_split = True
lex.commenters = "#"
in_export = False
cmd_start = True
pending_env = []
stack = []
for tok in lex:
    if not tok:
        cmd_start = False
        continue
    if tok[0] in ";&|()\n":
        for ch in tok:
            if ch == "(":
                stack.append((in_export, cmd_start, pending_env))
                in_export = False
                cmd_start = True
                pending_env = []
            elif ch == ")":
                if stack:
                    in_export, cmd_start, pending_env = stack.pop()
                else:
                    in_export = False
                    cmd_start = True
                    pending_env = []
            else:
                in_export = False
                cmd_start = True
                pending_env = []
        continue
    if cmd_start:
        if tok in shell_prefix_words:
            continue
        if re.match(r"^[A-Za-z_][A-Za-z0-9_]*=", tok):
            pending_env.append(tok.split("=", 1)[0])
            continue
        for pname in pending_env:
            if re.match(r"^CPRX_[A-Z0-9_]+$", pname):
                exported_cprx.add(pname)
        pending_env = []
        if tok == "export":
            in_export = True
            cmd_start = False
            continue
        cmd_start = False
        continue
    if in_export:
        if tok.startswith("-"):
            continue
        name = tok.split("=", 1)[0]
        if re.match(r"^CPRX_[A-Z0-9_]+$", name):
            exported_cprx.add(name)
    elif tok == "{":
        cmd_start = True
required_cprx = {
    "CPRX_RUN_DIR",
    "CPRX_CONTROL_SOCK",
    "CPRX_HID_SOCK",
    "CPRX_VPU_SOCK",
    "CPRX_HOMEKIT",
    "CPRX_BT_CACHE",
    "CPRX_NAME",
    "CPRX_BSSID",
    "CPRX_BT_MAC",
    "CPRX_CHANNEL",
    "CPRX_IFACE",
    "CPRX_SSID",
    "CPRX_PASS",
    "CPRX_PRIMARY_INPUT",
    "CPRX_OEM_RETURN_TAKE_SCREEN",
}
# Exact cprxd v0.4.1 EnvConfig::from_env() (IPC_V1.md §7) production allowlist.
# Fail-closed bench-only opt-ins (CPRX_BENCH_GPS, CPRX_BENCH_KEYS) are
# intentionally excluded so production cprxd.sh can never export them.
allowed_cprx = required_cprx | {
    "CPRX_BT_ALIAS",  # cprxd.sh compat alias exported alongside CPRX_NAME
    "CPRX_AC_HOME_MODE",
    "CPRX_ADVERTISE_AAC_LC",
    "CPRX_ALSA_DEV",
    "CPRX_BOSE_SPLIT",
    "CPRX_BT_COEX_PATH",
    "CPRX_BT_DISABLE_ON_IAP2",
    "CPRX_BT_LIB_DIR",
    "CPRX_BT_MANAGE_AGENT",
    "CPRX_BT_MANAGE_DISCOVERABLE",
    "CPRX_DISPLAY_FEATURES",
    "CPRX_EV_AC_VO",
    "CPRX_EV_STOP_WAIT",
    "CPRX_GPS_SOCK",
    "CPRX_HCI",
    "CPRX_HEIGHT",
    "CPRX_HID_MT",
    "CPRX_IAP2_CALL_STATE",
    "CPRX_IAP2_ROUTE_GUIDANCE",
    "CPRX_KNOB_MODE",
    "CPRX_MAX_FPS",
    "CPRX_MFI_BUS",
    "CPRX_MFI_CERT_CACHE",
    "CPRX_MFI_SAP_BIT26",
    "CPRX_MIC_TX_SNDBUF",
    "CPRX_OEM_ICON_DIR",
    "CPRX_OEM_ICON_LABEL",
    "CPRX_RIGHT_HAND_DRIVE",
    "CPRX_RTSP_PORT",
    "CPRX_SCREEN_RCVBUF",
    "CPRX_SOFT_HOME_XY",
    "CPRX_START_AUDIO_OUTPUT_UNREADY",
    "CPRX_TELEPHONY_AEC",
    "CPRX_TIMESYNC_BOOST_MS",
    "CPRX_TIMESYNC_STARTUP_MS",
    "CPRX_TIMESYNC_STEADY_MS",
    "CPRX_TOUCH_COALESCE",
    "CPRX_TOUCH_RESAMPLE",
    "CPRX_TOUCH_RS_LATENCY_US",
    "CPRX_TOUCH_RS_MAX_PRED_US",
    "CPRX_TOUCH_RS_PHASE_US",
    "CPRX_VERBOSE",
    "CPRX_WIDTH",
    "CPRX_WIFI_IAP2",
}
missing_cprx = sorted(required_cprx - exported_cprx)
unknown_cprx = sorted(exported_cprx - allowed_cprx)
if missing_cprx:
    errs.append("cprxd.sh missing required cprxd v0.4.1 exports: " + ", ".join(missing_cprx))
if unknown_cprx:
    errs.append("cprxd.sh exports unknown/non-allowlisted CPRX_* env var(s): " + ", ".join(unknown_cprx))

if errs:
    for e in errs:
        print("SEAM_ERR:" + e)
    sys.exit(1)
print(f"SEAM_OK:vaults=3,sockets=9,cprx_exports={len(exported_cprx)}")
SEAM_PYEOF
      )" || SEAM_RC=$?
      if [[ ${SEAM_RC} -ne 0 ]]; then
        while IFS= read -r srow; do
          [[ -z "${srow}" ]] && continue
          fail "Seam contract parity failure: ${srow#SEAM_ERR:}"
          ENV_ISSUES=$((ENV_ISSUES + 1))
        done <<< "${SEAM_OUT}"
      fi
    fi
    [[ ${ENV_ISSUES} -eq 0 ]] && pass "All ${ENV_EXPORTS_CHECKED} MZD_* contract(s) & cross-repo seam parity (${SEAM_OUT#SEAM_OK:}) verified (0 unexported, 0 orphans, 0 vault/socket/CPRX_* drift)"
  fi
fi

# ---------------------------------------------------------------------------
# 16. No Double-Compressed zImage + Initramfs & Split-TOOB Initrd Validation
# ---------------------------------------------------------------------------
echo "[16/20] No double-compressed zImage + initramfs check"
DBL_COMP_ISSUES=0
if [[ -f "${KFRAG}" ]]; then
  BAD_INITRAMFS_COMP="$(grep -En '^CONFIG_INITRAMFS_COMPRESSION_(GZIP|BZIP2|LZMA|XZ|LZO|LZ4|ZSTD)=y' "${KFRAG}" || true)"
  if [[ -n "${BAD_INITRAMFS_COMP}" ]]; then
    fail "Double-compressed initramfs config enabled in bsp/mazda-gen1/kernel.fragment: ${BAD_INITRAMFS_COMP}"
    DBL_COMP_ISSUES=$((DBL_COMP_ISSUES + 1))
  fi
fi
if [[ -f "${KFRAG_FB}" ]]; then
  BAD_FB_INITRAMFS_COMP="$(grep -En '^CONFIG_INITRAMFS_COMPRESSION_(GZIP|BZIP2|LZMA|XZ|LZO|LZ4|ZSTD)=y' "${KFRAG_FB}" || true)"
  if [[ -n "${BAD_FB_INITRAMFS_COMP}" ]]; then
    fail "Double-compressed embedded initramfs enabled in bsp/mazda-gen1/kernel-fastboot.fragment: ${BAD_FB_INITRAMFS_COMP}"
    DBL_COMP_ISSUES=$((DBL_COMP_ISSUES + 1))
  fi
fi
if [[ -n "${ZIMAGE_PATH}" ]]; then
  if [[ ! -f "${ZIMAGE_PATH}" || ! -s "${ZIMAGE_PATH}" ]]; then
    fail "Missing or empty --zimage binary: ${ZIMAGE_PATH}"
    DBL_COMP_ISSUES=$((DBL_COMP_ISSUES + 1))
  elif ! command -v python3 >/dev/null 2>&1; then
    fail "python3 is required for --zimage binary double-compression inspection"
    DBL_COMP_ISSUES=$((DBL_COMP_ISSUES + 1))
  else
    ZIMG_OUT="" ; ZIMG_RC=0
    ZIMG_OUT="$(python3 -B - "${ZIMAGE_PATH}" << 'PYEOF'
import lzma, struct, subprocess, sys, zlib
data = open(sys.argv[1], "rb").read()
LZ4_LEGACY_MAGIC = b"\x02\x21\x4c\x18"
ZSTD_MAGIC = b"\x28\xb5\x2f\xfd"
MAX_LZ4_LEGACY_BLOCK = 9 * 1024 * 1024
def lz4_decompress_block(src, max_out=None):
    out = bytearray(); i = 0; n = len(src)
    while i < n:
        token = src[i]; i += 1; lit_len = token >> 4
        if lit_len == 15:
            while True:
                if i >= n: raise ValueError("truncated")
                b = src[i]; i += 1; lit_len += b
                if b != 255: break
        if i + lit_len > n: raise ValueError("truncated")
        out.extend(src[i:i + lit_len]); i += lit_len
        if max_out is not None and len(out) >= max_out: return bytes(out[:max_out])
        if i == n: break
        if i + 2 > n: raise ValueError("truncated")
        offset = src[i] | (src[i + 1] << 8); i += 2
        if offset == 0 or offset > len(out): raise ValueError("offset")
        match_len = (token & 0x0F) + 4
        if (token & 0x0F) == 15:
            while True:
                if i >= n: raise ValueError("truncated")
                b = src[i]; i += 1; match_len += b
                if b != 255: break
        start = len(out) - offset
        if offset >= match_len: out.extend(out[start:start + match_len])
        else:
            pat = bytes(out[start:]); reps, rem = divmod(match_len, len(pat))
            out.extend(pat * reps)
            if rem: out.extend(pat[:rem])
        if max_out is not None and len(out) >= max_out: return bytes(out[:max_out])
    return bytes(out)
def decompress_lz4_legacy(blob, pos, max_out=None):
    if blob[pos:pos + 4] != LZ4_LEGACY_MAGIC: return None
    cur = pos + 4; n = len(blob); out = bytearray(); blocks = 0
    while cur + 4 <= n:
        if blocks > 0 and blob[cur:cur + 4] == LZ4_LEGACY_MAGIC: cur += 4; continue
        blk_len = struct.unpack_from("<I", blob, cur)[0]
        if blk_len == 0 or blk_len > MAX_LZ4_LEGACY_BLOCK or cur + 4 + blk_len > n: break
        try:
            rem = None if max_out is None else max(0, max_out - len(out))
            dec = lz4_decompress_block(blob[cur + 4:cur + 4 + blk_len], max_out=rem)
        except ValueError: break
        out.extend(dec); cur += 4 + blk_len; blocks += 1
        if max_out is not None and len(out) >= max_out: return (bytes(out[:max_out]), cur)
    return None if blocks == 0 else (bytes(out), cur)
cands = []
def consider(kind, pos, end_pos, out):
    if out is not None and len(out) >= 64 and end_pos > pos: cands.append((kind, pos, end_pos, out))
for magic, kind in ((LZ4_LEGACY_MAGIC, "lz4"), (b"\x1f\x8b\x08", "gzip"), (b"\xfd7zXZ\x00", "xz"), (ZSTD_MAGIC, "zstd")):
    idx = 0
    while True:
        pos = data.find(magic, idx)
        if pos < 0: break
        try:
            if kind == "lz4":
                r = decompress_lz4_legacy(data, pos)
                if r: consider(kind, pos, r[1], r[0])
            elif kind == "gzip":
                d = zlib.decompressobj(16 + zlib.MAX_WBITS); out = d.decompress(data[pos:])
                consider(kind, pos, len(data) - len(d.unused_data), out)
            elif kind == "xz":
                d = lzma.LZMADecompressor(); out = d.decompress(data[pos:])
                consider(kind, pos, len(data) - len(d.unused_data), out)
            elif kind == "zstd":
                p = subprocess.run(["zstd", "-dc"], input=data[pos:], capture_output=True, timeout=5)
                consider(kind, pos, len(data), p.stdout)
        except Exception: pass
        idx = pos + 1
top = [c for c in cands if not any(o[1] < c[1] < o[2] for o in cands)]
if not top: print("ERR:no_recognized_compressed_piggy_payload"); sys.exit(1)
kind, off, _end, image = max(top, key=lambda c: len(c[3]))
for magic, nkind in ((LZ4_LEGACY_MAGIC, "lz4"), (b"\x1f\x8b\x08", "gzip"), (b"\xfd7zXZ\x00", "xz"), (ZSTD_MAGIC, "zstd")):
    idx = 0
    while True:
        pos = image.find(magic, idx)
        if pos < 0: break
        head = b""
        try:
            if nkind == "lz4":
                r = decompress_lz4_legacy(image, pos, max_out=64); head = r[0] if r else b""
            elif nkind == "gzip":
                head = zlib.decompressobj(16 + zlib.MAX_WBITS).decompress(image[pos:pos + 262144], 64)
            elif nkind == "xz":
                head = lzma.LZMADecompressor().decompress(image[pos:pos + 262144], max_length=64)
            elif nkind == "zstd":
                head = subprocess.run(["zstd", "-dc"], input=image[pos:pos + 262144], capture_output=True, timeout=2).stdout
        except Exception: pass
        if head.startswith(b"070701") or head.startswith(b"070702"):
            print(f"DOUBLE_COMPRESSED:piggy={kind}@{off},nested_initramfs={nkind}@{pos}"); sys.exit(2)
        idx = pos + 1
has_raw_cpio = (b"070701" in image) or (b"070702" in image)
print(f"OK:piggy={kind}@{off},image_bytes={len(image)},raw_cpio={has_raw_cpio}")
PYEOF
    )" || ZIMG_RC=$?
    if [[ ${ZIMG_RC} -ne 0 ]]; then
      fail "Double-compressed or invalid zImage (${ZIMAGE_PATH}): ${ZIMG_OUT}"
      DBL_COMP_ISSUES=$((DBL_COMP_ISSUES + 1))
    else
      pass "zImage binary verified single-stage compressed (${ZIMG_OUT#OK:})"
    fi
  fi
fi
if [[ -n "${INITRD_PATH}" ]]; then
  if [[ ! -f "${INITRD_PATH}" || ! -s "${INITRD_PATH}" ]]; then
    fail "Missing or empty --initrd binary: ${INITRD_PATH}"
    DBL_COMP_ISSUES=$((DBL_COMP_ISSUES + 1))
  elif ! command -v python3 >/dev/null 2>&1; then
    fail "python3 is required for --initrd Split-TOOB inspection"
    DBL_COMP_ISSUES=$((DBL_COMP_ISSUES + 1))
  else
    IRD_OUT="" ; IRD_RC=0
    IRD_OUT="$(python3 -B - "${INITRD_PATH}" "${ZIMAGE_PATH}" << 'PYEOF'
import os, subprocess, sys, zlib
initrd_path = sys.argv[1]
zimg_path = sys.argv[2] if len(sys.argv) > 2 else ""
data = open(initrd_path, "rb").read()
HEX = set(b"0123456789abcdefABCDEF")
def is_cpio(buf, off=0):
    return off + 110 <= len(buf) and buf[off:off + 6] in (b"070701", b"070702") and all(b in HEX for b in buf[off + 6:off + 110])
def zstd_end(blob, start=0):
    pos = start; n = len(blob)
    if pos + 5 > n or blob[pos:pos + 4] != b"\x28\xb5\x2f\xfd": return None
    pos += 4; fhd = blob[pos]; pos += 1
    fcs = (fhd >> 6) & 3; ss = (fhd >> 5) & 1; ck = (fhd >> 2) & 1; df = fhd & 3
    if not ss: pos += 1
    pos += (0, 1, 2, 4)[df] + ((1 if ss else 0) if fcs == 0 else (0, 2, 4, 8)[fcs])
    if pos > n: return None
    while True:
        if pos + 3 > n: return None
        bh = blob[pos] | (blob[pos + 1] << 8) | (blob[pos + 2] << 16); pos += 3
        btype = (bh >> 1) & 3
        if btype == 3: return None
        pos += 1 if btype == 1 else (bh >> 3)
        if pos > n: return None
        if bh & 1: break
    if ck:
        pos += 4
        if pos > n: return None
    return pos
trailer = 0
if data.startswith(b"\x28\xb5\x2f\xfd"):
    kind = "zstd"; ze = 0
    while ze < len(data) and data[ze:ze + 4] == b"\x28\xb5\x2f\xfd":
        nxt = zstd_end(data, ze)
        if nxt is None: print(f"ERR:malformed_zstd_frame_at_{ze}"); sys.exit(1)
        ze = nxt
    p = subprocess.run(["zstd", "-dc"], input=data[:ze], capture_output=True, timeout=30)
    if p.returncode != 0 or not p.stdout: print("ERR:zstd_decompress_failed"); sys.exit(1)
    raw = p.stdout
    if ze < len(data):
        t = ze
        while t < len(data) and data[t] == 0: t += 1
        if t < len(data):
            if (t & 3) != 0 or not is_cpio(data, t): print(f"ERR:invalid_trailer_at_{t}"); sys.exit(2)
            trailer = len(data) - t; kind = "zstd+raw_cpio"
elif data.startswith(b"\x1f\x8b\x08"):
    kind = "gzip"; d = zlib.decompressobj(16 + zlib.MAX_WBITS); raw = d.decompress(data)
elif is_cpio(data, 0):
    kind = "raw"; raw = data
else:
    print("ERR:unrecognized_initrd_magic"); sys.exit(1)
if not is_cpio(raw, 0): print("ERR:initrd_payload_not_newc_cpio"); sys.exit(2)
extra = f",trailer_cpio_bytes={trailer}" if trailer else ""
if zimg_path and os.path.isfile(zimg_path):
    tot = os.path.getsize(zimg_path) + len(data); cap = 36472 * 512
    extra += f",split_total={tot}/{cap}"
    if tot > cap: print(f"ERR:split_toob_exceeds_safe_ibc_cap({tot}>{cap})"); sys.exit(3)
print(f"OK:initrd={kind},comp_bytes={len(data)},raw_cpio_bytes={len(raw)}{extra}")
PYEOF
    )" || IRD_RC=$?
    if [[ ${IRD_RC} -ne 0 ]]; then
      fail "Invalid Split-TOOB --initrd (${INITRD_PATH}): ${IRD_OUT}"
      DBL_COMP_ISSUES=$((DBL_COMP_ISSUES + 1))
    else
      pass "Split-TOOB initrd verified (${IRD_OUT#OK:})"
    fi
  fi
fi
[[ ${DBL_COMP_ISSUES} -eq 0 ]] && pass "Zero double-compressed initramfs Kconfig locks across kernel fragments"

# ---------------------------------------------------------------------------
# 17. Unreaped Command::spawn() Guard Across Production Rust Crates
# ---------------------------------------------------------------------------
echo "[17/20] Unreaped Command::spawn() guard across production Rust crates"
SPAWN_ISSUES=0
SPAWN_FILES_CHECKED=0
RS_PROD_LIST="$(find "${SRC_SCAN_DIRS[@]}" -type f -name "*.rs" \
  ! -path "*/tests/*" ! -name "tests.rs" ! -name "*_tests.rs" | sort)"
if [[ -z "${RS_PROD_LIST}" ]]; then
  fail "Fail-closed: 0 production .rs files found in [17/20]"
else
  while IFS= read -r rsf; do
    [[ -z "${rsf}" ]] && continue
    rel="${rsf#"${ROOT_DIR}/"}"
    SPAWN_VERDICT="$(awk '
      BEGIN { in_bc = 0; test_attr_pending = 0; test_paren_depth = 0; in_test_block = 0; test_brace_depth = 0; has_cmd = 0; spawn_ln = 0; discarded_ln = 0; discard_stmt = 0; has_reaper = 0 }
      {
        line = $0; out = ""
        while (length(line) > 0) {
          if (in_bc) { idx = index(line, "*/"); if (idx == 0) line = ""; else { line = substr(line, idx + 2); in_bc = 0 } }
          else {
            idx_lc = index(line, "//"); idx_bc = index(line, "/*")
            if (idx_lc > 0 && (idx_bc == 0 || idx_lc < idx_bc)) { out = out substr(line, 1, idx_lc - 1); line = "" }
            else if (idx_bc > 0) { out = out substr(line, 1, idx_bc - 1); line = substr(line, idx_bc + 2); in_bc = 1 }
            else { out = out line; line = "" }
          }
        }
        if (!in_test_block && match(out, /^[[:space:]]*#\[cfg\(test\)\]/)) { test_attr_pending = 1; test_paren_depth = 0; out = substr(out, RSTART + RLENGTH) }
        if (test_attr_pending || in_test_block) {
          n = length(out); in_q = 0
          for (i = 1; i <= n; i++) {
            ch = substr(out, i, 1)
            if (in_q) { if (ch == "\\" && i < n) { i++; continue }; if (ch == "\"") in_q = 0; continue }
            if (ch == "\"") { in_q = 1; continue }
            if (test_attr_pending) {
              if (ch == "(" || ch == "[" || ch == "<") test_paren_depth++
              else if ((ch == ")" || ch == "]" || ch == ">") && test_paren_depth > 0) test_paren_depth--
              else if (ch == "{") { test_attr_pending = 0; test_paren_depth = 0; in_test_block = 1; test_brace_depth = 1 }
              else if (ch == ";" || (ch == "," && test_paren_depth == 0)) { test_attr_pending = 0; test_paren_depth = 0 }
            } else if (in_test_block) {
              if (ch == "{") test_brace_depth++
              else if (ch == "}") { test_brace_depth--; if (test_brace_depth <= 0) { in_test_block = 0; test_brace_depth = 0 } }
            }
          }
          next
        }
        if (out ~ /Command::new[[:space:]]*\(/) has_cmd = 1
        if (out ~ /(^|[^A-Za-z0-9_])let[[:space:]]+_[[:space:]]*=/) discard_stmt = 1
        if (out ~ /\.spawn[[:space:]]*\([[:space:]]*\)/) {
          if (spawn_ln == 0) spawn_ln = NR
          if (discard_stmt || out ~ /let[[:space:]]+_[[:space:]]*=.*\.spawn[[:space:]]*\([[:space:]]*\)/) { if (discarded_ln == 0) discarded_ln = NR }
        }
        if (discard_stmt && out ~ /;/) discard_stmt = 0
        if (out ~ /(\.wait[[:space:]]*\(|\.try_wait[[:space:]]*\(|\.wait_with_output[[:space:]]*\(|waitpid[[:space:]]*\()/) has_reaper = 1
      }
      END {
        if (has_cmd && spawn_ln > 0) {
          if (discarded_ln > 0) printf "DISCARD:%d\n", discarded_ln
          else if (!has_reaper) printf "UNREAPED:%d\n", spawn_ln
          else printf "OK:%d\n", spawn_ln
        }
      }
    ' "${rsf}")"
    case "${SPAWN_VERDICT}" in
      OK:*) SPAWN_FILES_CHECKED=$((SPAWN_FILES_CHECKED + 1)) ;;
      DISCARD:*) fail "Discarded Command::spawn() Child handle in ${rel}:${SPAWN_VERDICT#DISCARD:}"; SPAWN_ISSUES=$((SPAWN_ISSUES + 1)) ;;
      UNREAPED:*) fail "Unreaped Command::spawn() in ${rel}:${SPAWN_VERDICT#UNREAPED:}"; SPAWN_ISSUES=$((SPAWN_ISSUES + 1)) ;;
    esac
  done <<< "${RS_PROD_LIST}"
  [[ ${SPAWN_ISSUES} -eq 0 ]] && pass "All ${SPAWN_FILES_CHECKED} production file(s) using Command::spawn() explicitly reap children (0 unreaped/discarded)"
fi

# ---------------------------------------------------------------------------
# 18. Clean-Room C/C++ Daemon Static Audit (Zero system()/popen() Shell Injection)
# ---------------------------------------------------------------------------
echo "[18/20] Clean-room C/C++ daemon static audit (zero system()/popen())"
DAEMON_C_ISSUES=0
DAEMON_C_COUNT=0
if [[ -d "${ROOT_DIR}/bsp/daemons" ]]; then
  while IFS= read -r cf; do
    [[ -z "${cf}" ]] && continue
    DAEMON_C_COUNT=$((DAEMON_C_COUNT + 1))
    rel="${cf#"${ROOT_DIR}/"}"
    C_BAD="$(awk '
      BEGIN { in_bc = 0 }
      {
        line = $0; out = ""
        while (length(line) > 0) {
          if (in_bc) { idx = index(line, "*/"); if (idx == 0) line = ""; else { line = substr(line, idx + 2); in_bc = 0 } }
          else {
            idx_lc = index(line, "//"); idx_bc = index(line, "/*")
            if (idx_lc > 0 && (idx_bc == 0 || idx_lc < idx_bc)) { out = out substr(line, 1, idx_lc - 1); line = "" }
            else if (idx_bc > 0) { out = out substr(line, 1, idx_bc - 1); line = substr(line, idx_bc + 2); in_bc = 1 }
            else { out = out line; line = "" }
          }
        }
        if (out ~ /(^|[^A-Za-z0-9_])(system|popen)[[:space:]]*\(/) printf "%d:%s\n", NR, out
      }
    ' "${cf}")"
    if [[ -n "${C_BAD}" ]]; then
      fail "Forbidden system()/popen() call in ${rel}:${C_BAD%%:*} (use fixed-argv execv!)"
      DAEMON_C_ISSUES=$((DAEMON_C_ISSUES + 1))
    fi
  done < <(find "${ROOT_DIR}/bsp/daemons" -type f \( -name "*.c" -o -name "*.cpp" -o -name "*.h" \) ! -name "test_*" | sort)
  [[ ${DAEMON_C_ISSUES} -eq 0 ]] && pass "All ${DAEMON_C_COUNT} C/C++ daemon source/header file(s) contain zero system()/popen() calls"
else
  pass "No bsp/daemons directory present (skipped)"
fi

# ---------------------------------------------------------------------------
# 19. Production Rust `Instant::now() -` Cold-Boot Underflow Panic Ban
# ---------------------------------------------------------------------------
echo "[19/20] Production Rust Instant::now() - subtraction panic ban"
INSTANT_SUB_ISSUES=0
INSTANT_FILES_SCANNED=0
if [[ -z "${RS_PROD_LIST}" ]]; then
  fail "Fail-closed: 0 production .rs files found in [19/20]"
else
  while IFS= read -r rsf; do
    [[ -z "${rsf}" ]] && continue
    INSTANT_FILES_SCANNED=$((INSTANT_FILES_SCANNED + 1))
    rel="${rsf#"${ROOT_DIR}/"}"
    INST_HITS="$(awk '
      BEGIN { in_bc = 0; test_attr_pending = 0; test_paren_depth = 0; in_test_block = 0; test_brace_depth = 0; prev_ended_now = 0 }
      {
        line = $0; out = ""
        while (length(line) > 0) {
          if (in_bc) { idx = index(line, "*/"); if (idx == 0) line = ""; else { line = substr(line, idx + 2); in_bc = 0 } }
          else {
            idx_lc = index(line, "//"); idx_bc = index(line, "/*")
            if (idx_lc > 0 && (idx_bc == 0 || idx_lc < idx_bc)) { out = out substr(line, 1, idx_lc - 1); line = "" }
            else if (idx_bc > 0) { out = out substr(line, 1, idx_bc - 1); line = substr(line, idx_bc + 2); in_bc = 1 }
            else { out = out line; line = "" }
          }
        }
        if (!in_test_block && match(out, /^[[:space:]]*#\[cfg\(test\)\]/)) { test_attr_pending = 1; test_paren_depth = 0; out = substr(out, RSTART + RLENGTH) }
        if (test_attr_pending || in_test_block) {
          n = length(out); in_q = 0
          for (i = 1; i <= n; i++) {
            ch = substr(out, i, 1)
            if (in_q) { if (ch == "\\" && i < n) { i++; continue }; if (ch == "\"") in_q = 0; continue }
            if (ch == "\"") { in_q = 1; continue }
            if (test_attr_pending) {
              if (ch == "(" || ch == "[" || ch == "<") test_paren_depth++
              else if ((ch == ")" || ch == "]" || ch == ">") && test_paren_depth > 0) test_paren_depth--
              else if (ch == "{") { test_attr_pending = 0; test_paren_depth = 0; in_test_block = 1; test_brace_depth = 1 }
              else if (ch == ";" || (ch == "," && test_paren_depth == 0)) { test_attr_pending = 0; test_paren_depth = 0 }
            } else if (in_test_block) {
              if (ch == "{") test_brace_depth++
              else if (ch == "}") { test_brace_depth--; if (test_brace_depth <= 0) { in_test_block = 0; test_brace_depth = 0 } }
            }
          }
          prev_ended_now = 0
          next
        }
        # Strip double-quoted string literals so doc/error messages never false-positive
        clean = ""; n = length(out); in_q = 0
        for (i = 1; i <= n; i++) {
          ch = substr(out, i, 1)
          if (in_q) { if (ch == "\\" && i < n) { i++; continue }; if (ch == "\"") in_q = 0; continue }
          if (ch == "\"") { in_q = 1; clean = clean " "; continue }
          clean = clean ch
        }
        trimmed = clean; gsub(/^[[:space:]]+|[[:space:]]+$/, "", trimmed)
        if (clean ~ /Instant::now[[:space:]]*\([[:space:]]*\)[[:space:]]*-[^>]/ || clean ~ /Instant::now[[:space:]]*\([[:space:]]*\)[[:space:]]*-[[:space:]]*$/) {
          printf "%d:%s\n", NR, trimmed
        } else if (prev_ended_now && trimmed ~ /^-[^>]/) {
          printf "%d:%s\n", NR, trimmed
        }
        if (trimmed != "") {
          prev_ended_now = (trimmed ~ /Instant::now[[:space:]]*\([[:space:]]*\)$/) ? 1 : 0
        }
      }
    ' "${rsf}")"
    if [[ -n "${INST_HITS}" ]]; then
      while IFS= read -r hit; do
        [[ -z "${hit}" ]] && continue
        fail "Forbidden panicking Instant::now() - subtraction in ${rel}:${hit%%:*} (use Option<Instant> or checked_sub)"
        INSTANT_SUB_ISSUES=$((INSTANT_SUB_ISSUES + 1))
      done <<< "${INST_HITS}"
    fi
  done <<< "${RS_PROD_LIST}"
  [[ ${INSTANT_SUB_ISSUES} -eq 0 ]] && pass "Zero panicking Instant::now() - subtractions across ${INSTANT_FILES_SCANNED} production Rust file(s)"
fi

# ---------------------------------------------------------------------------
# 20. ARMv7 Layer-1 Zero-serde / Zero-serde_json Dependency Guard
# ---------------------------------------------------------------------------
echo "[20/20] ARMv7 Layer-1 zero-serde / zero-serde_json dependency guard"
L1_SERDE_ISSUES=0
L1_MANIFESTS=(
  "sdk/crates/mzd-protocol/Cargo.toml"
  "mzdd/crates/mzdd-core/Cargo.toml"
  "mzdd/crates/mzd-hal-mazda-gen1/Cargo.toml"
  "mzdd/crates/mzdd/Cargo.toml"
  "mzdd/crates/mzdd-sim/Cargo.toml"
  "sdk/crates/mzdctl/Cargo.toml"
)
for rel_m in "${L1_MANIFESTS[@]}"; do
  mpath="${ROOT_DIR}/${rel_m}"
  if [[ ! -f "${mpath}" ]]; then
    fail "Missing expected Layer-1 manifest in [20/20]: ${rel_m}"
    L1_SERDE_ISSUES=$((L1_SERDE_ISSUES + 1))
    continue
  fi
  DIRECT_SERDE="$(awk '
    BEGIN { in_dev = 0 }
    {
      line = $0; sub(/#.*/, "", line)
      if (line ~ /^[[:space:]]*\[/) in_dev = (line ~ /dev-dependencies/)
      if (!in_dev && line ~ /(^|[^A-Za-z0-9_-])serde(_json|_core|_derive)?([[:space:]]*=|[[:space:]]|$)/) {
        printf "%d:%s\n", NR, line
      }
    }
  ' "${mpath}")"
  if [[ -n "${DIRECT_SERDE}" ]]; then
    fail "Layer-1 manifest ${rel_m} directly pulls serde/serde_json: ${DIRECT_SERDE}"
    L1_SERDE_ISSUES=$((L1_SERDE_ISSUES + 1))
  fi
done
if [[ ! -f "${ROOT_DIR}/Cargo.lock" ]]; then
  fail "Missing workspace Cargo.lock for transitive Layer-1 zero-serde audit in [20/20]"
  L1_SERDE_ISSUES=$((L1_SERDE_ISSUES + 1))
elif ! command -v python3 >/dev/null 2>&1; then
  fail "python3 is required for transitive Layer-1 zero-serde audit in [20/20]"
  L1_SERDE_ISSUES=$((L1_SERDE_ISSUES + 1))
else
  SERDE_LOCK_OUT="" ; SERDE_LOCK_RC=0
  SERDE_LOCK_OUT="$(python3 -B - "${ROOT_DIR}/Cargo.lock" << 'SERDE_PYEOF'
import re, sys
text = open(sys.argv[1], "r", encoding="utf-8").read()
pkgs = {}
for block in text.split("[[package]]")[1:]:
    m_name = re.search(r'^name = "([^"]+)"', block, re.M)
    if not m_name:
        continue
    name = m_name.group(1)
    deps = []
    m_deps = re.search(r'^dependencies = \[(.*?)\]', block, re.M | re.S)
    if m_deps:
        for d in re.findall(r'"([^"]+)"', m_deps.group(1)):
            deps.append(d.split()[0])
    pkgs.setdefault(name, set()).update(deps)
l1_crates = ("mzd-protocol", "mzdd-core", "mzd-hal-mazda-gen1", "mzdd", "mzdd-sim", "mzdctl")
banned = {"serde", "serde_json", "serde_core", "serde_derive"}
bad_hits = []
for root in l1_crates:
    if root not in pkgs:
        bad_hits.append(f"{root}:missing_from_cargo_lock")
        continue
    seen = set()
    stack = [root]
    while stack:
        cur = stack.pop()
        if cur in seen:
            continue
        seen.add(cur)
        for nxt in pkgs.get(cur, ()):
            stack.append(nxt)
    found = sorted(seen & banned)
    if found:
        bad_hits.append(f"{root}:{','.join(found)}")
if bad_hits:
    print("BAD:" + " ".join(bad_hits))
    sys.exit(1)
print(f"OK:{len(l1_crates)}")
SERDE_PYEOF
  )" || SERDE_LOCK_RC=$?
  if [[ ${SERDE_LOCK_RC} -ne 0 ]]; then
    fail "Layer-1 transitive Cargo.lock dependency closure pulls serde/serde_json: ${SERDE_LOCK_OUT}"
    L1_SERDE_ISSUES=$((L1_SERDE_ISSUES + 1))
  fi
fi
[[ ${L1_SERDE_ISSUES} -eq 0 ]] && pass "All 6 Layer-1 crates (mzd-protocol, mzdd-core, mzd-hal-mazda-gen1, mzdd, mzdd-sim, mzdctl) have zero direct or transitive serde/serde_json deps"

echo "-------------------------------------------------------------------"
if [[ "${FAILURES}" -gt 0 ]]; then
  echo "SAFETY GATE FAILED: ${FAILURES} failure(s)." >&2
  exit 1
fi
echo "SAFETY GATE PASSED: 0 failures."
exit 0
