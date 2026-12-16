#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Offline OS-Independent 0-Byte-Diff Stock Reversibility Proof (#31)
#
# Verifies end-to-end (with ZERO loaded third-party guest OS running) that both
# Mode A (Live-USB bootstrap hook) and Mode B (Two-Stage Stage 1 /dev/ffx00 + boot1)
# revert to exact 0-byte-diff factory Stock state, plus 4-partition regional MBR revert math.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

if ! command -v cargo >/dev/null 2>&1; then
  for cargo_dir in "${HOME}/.cargo/bin" /opt/homebrew/opt/rustup/bin /usr/local/opt/rustup/bin; do
    if [[ -x "${cargo_dir}/cargo" ]]; then
      export PATH="${cargo_dir}:${PATH}"
      break
    fi
  done
fi

for tool in cargo python3 cmp sh; do
  if ! command -v "${tool}" >/dev/null 2>&1; then
    echo "FAIL: required tool '${tool}' not found on PATH" >&2
    exit 1
  fi
done

sha256_file() {
  python3 -B -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' "$1"
}

TMP_DIR="$(mktemp -d /tmp/mzd-revert-0byte.XXXXXX)"
trap 'rm -rf "${TMP_DIR}"' EXIT

echo "=== mzd-kit Offline OS-Independent 0-Byte-Diff Stock Revert Verification ==="

# ---------------------------------------------------------------------------
# 1. Mode A (Live-USB / Live-SD): Install -> OS-Independent Stock Uninstall -> 0-Byte Diff
# ---------------------------------------------------------------------------
echo "[1/3] Mode A (Live-USB mzd-bootstrap): --uninstall-mode USB + install/legacy -> Stock uninstall -> 0-byte diff"
BOOTSTRAP_CLI="${ROOT_DIR}/boot/usb-bootstrapper/mzd-bootstrap.sh"
BOOTSTRAP_BUILDER="${ROOT_DIR}/boot/usb-bootstrapper/build-usb-bootstrapper.sh"
if [[ ! -x "${BOOTSTRAP_CLI}" ]] || [[ ! -x "${BOOTSTRAP_BUILDER}" ]]; then
  echo "  [FAIL] missing canonical mzd-bootstrap.sh or build-usb-bootstrapper.sh under boot/usb-bootstrapper/" >&2
  exit 1
fi

# 1a. Verify zero-serial FAT32 uninstall USB builder emits 0-byte UNINSTALL_MZD_BOOTSTRAP + neutral payload
UNINSTALL_USB_DIR="${TMP_DIR}/uninstall-usb"
sh "${BOOTSTRAP_BUILDER}" --out-dir "${UNINSTALL_USB_DIR}" --uninstall-mode >/dev/null
if [[ ! -f "${UNINSTALL_USB_DIR}/UNINSTALL_MZD_BOOTSTRAP" ]] \
   || [[ -s "${UNINSTALL_USB_DIR}/UNINSTALL_MZD_BOOTSTRAP" ]] \
   || [[ ! -f "${UNINSTALL_USB_DIR}/jci-autoupdate" ]] \
   || [[ ! -f "${UNINSTALL_USB_DIR}/mzd-bootstrap/mzd-bootstrap.sh" ]] \
   || [[ ! -f "${UNINSTALL_USB_DIR}/mzd-bootstrap/mzd-bootstrap-hook.sh" ]] \
   || [[ ! -f "${UNINSTALL_USB_DIR}/mzd-bootstrap/SHA256SUMS" ]]; then
  echo "  [FAIL] build-usb-bootstrapper.sh --uninstall-mode missing UNINSTALL_MZD_BOOTSTRAP or mzd-bootstrap payload" >&2
  exit 1
fi

MOCK_STOCK_ROOT="${TMP_DIR}/stock-rootfs"
mkdir -p "${MOCK_STOCK_ROOT}/jci/scripts"
cat > "${MOCK_STOCK_ROOT}/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# Factory Stock Mazda Connect stage_1.sh fixture
echo "STOCK_STAGE1_INIT"
/jci/scripts/jci-fw.sh &
EOF
chmod 0755 "${MOCK_STOCK_ROOT}/jci/scripts/stage_1.sh"
cp -p "${MOCK_STOCK_ROOT}/jci/scripts/stage_1.sh" "${TMP_DIR}/factory-stage1.sh"
FACTORY_STAGE1_SHA="$(sha256_file "${MOCK_STOCK_ROOT}/jci/scripts/stage_1.sh")"
FACTORY_SCRIPTS_LIST="$(ls -A1 "${MOCK_STOCK_ROOT}/jci/scripts" | LC_ALL=C sort)"

sh "${BOOTSTRAP_CLI}" install --root "${MOCK_STOCK_ROOT}" >/dev/null
if cmp -s "${TMP_DIR}/factory-stage1.sh" "${MOCK_STOCK_ROOT}/jci/scripts/stage_1.sh"; then
  echo "  [FAIL] Mode A install did not modify stage_1.sh as expected" >&2
  exit 1
fi
if ! grep -Fq "# BEGIN MZD-BOOT BOOTSTRAP" "${MOCK_STOCK_ROOT}/jci/scripts/stage_1.sh" \
   || [[ ! -f "${MOCK_STOCK_ROOT}/jci/scripts/mzd-bootstrap-hook.sh" ]] \
   || [[ ! -f "${MOCK_STOCK_ROOT}/jci/scripts/stage_1.sh.mzd-boot-orig" ]]; then
  echo "  [FAIL] Mode A install missing canonical # BEGIN MZD-BOOT BOOTSTRAP marker, hook, or .mzd-boot-orig backup" >&2
  exit 1
fi

# 1b. Uninstall runs purely from Stock without launching any third-party guest OS.
sh "${BOOTSTRAP_CLI}" uninstall --root "${MOCK_STOCK_ROOT}" >/dev/null
REVERTED_STAGE1_SHA="$(sha256_file "${MOCK_STOCK_ROOT}/jci/scripts/stage_1.sh")"
REVERTED_SCRIPTS_LIST="$(ls -A1 "${MOCK_STOCK_ROOT}/jci/scripts" | LC_ALL=C sort)"

if ! cmp -s "${TMP_DIR}/factory-stage1.sh" "${MOCK_STOCK_ROOT}/jci/scripts/stage_1.sh" \
   || [[ "${FACTORY_STAGE1_SHA}" != "${REVERTED_STAGE1_SHA}" ]]; then
  echo "  [FAIL] Mode A stage_1.sh differs from factory backup after uninstall" >&2
  exit 1
fi
if [[ "${FACTORY_SCRIPTS_LIST}" != "${REVERTED_SCRIPTS_LIST}" ]]; then
  echo "  [FAIL] Mode A left stray files in /jci/scripts after uninstall:" >&2
  echo "    expected: ${FACTORY_SCRIPTS_LIST}" >&2
  echo "    actual:   ${REVERTED_SCRIPTS_LIST}" >&2
  exit 1
fi

# 1c. Legacy # BEGIN GREENLIGHT BOOTSTRAP hook also reverts to 0-byte-diff factory stage_1.sh!
cp -p "${TMP_DIR}/factory-stage1.sh" "${MOCK_STOCK_ROOT}/jci/scripts/stage_1.sh.greenlight-bootstrap-orig"
cat >> "${MOCK_STOCK_ROOT}/jci/scripts/stage_1.sh" << 'EOF'
# BEGIN GREENLIGHT BOOTSTRAP
if [ -x /jci/scripts/greenlight-bootstrap-hook.sh ]; then
    /jci/scripts/greenlight-bootstrap-hook.sh &
fi
# END GREENLIGHT BOOTSTRAP
EOF
printf '#!/bin/sh\nexit 0\n' > "${MOCK_STOCK_ROOT}/jci/scripts/greenlight-bootstrap-hook.sh"
chmod 0755 "${MOCK_STOCK_ROOT}/jci/scripts/greenlight-bootstrap-hook.sh"
sh "${BOOTSTRAP_CLI}" uninstall --root "${MOCK_STOCK_ROOT}" >/dev/null
LEGACY_REVERTED_SHA="$(sha256_file "${MOCK_STOCK_ROOT}/jci/scripts/stage_1.sh")"
LEGACY_REVERTED_LIST="$(ls -A1 "${MOCK_STOCK_ROOT}/jci/scripts" | LC_ALL=C sort)"
if ! cmp -s "${TMP_DIR}/factory-stage1.sh" "${MOCK_STOCK_ROOT}/jci/scripts/stage_1.sh" \
   || [[ "${FACTORY_STAGE1_SHA}" != "${LEGACY_REVERTED_SHA}" ]] \
   || [[ "${FACTORY_SCRIPTS_LIST}" != "${LEGACY_REVERTED_LIST}" ]]; then
  echo "  [FAIL] Mode A legacy hook uninstall did not produce 0-byte-diff factory stage_1.sh" >&2
  exit 1
fi
echo "  [PASS] Mode A reverted canonical & legacy hooks to 0-byte-diff factory stage_1.sh (sha256=${REVERTED_STAGE1_SHA:0:16}..., UNINSTALL_MZD_BOOTSTRAP verified, 0 leftover files)"

# ---------------------------------------------------------------------------
# 2. Mode B (Two-Stage Stage 1 /dev/ffx00 + mmcblk0boot1): 0-Byte-Diff Stock Revert
# ---------------------------------------------------------------------------
echo "[2/3] Mode B (Two-Stage Stage 1 /dev/ffx00 + mmcblk0boot1): install-stage1 -> OS-independent revert -> 0-byte diff"
(cd "${ROOT_DIR}" && cargo build --locked --quiet --bin option-a2-ffx00 --bin mzd-boot)
TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}"
case "${TARGET_DIR}" in
  /*) ;;
  *) TARGET_DIR="${ROOT_DIR}/${TARGET_DIR}" ;;
esac
A2_BIN="${TARGET_DIR}/debug/option-a2-ffx00"
BOOT_BIN="${TARGET_DIR}/debug/mzd-boot"

FFX_IMG="${TMP_DIR}/mock-ffx00.img"
FFX_FACTORY_COPY="${TMP_DIR}/factory-ffx00.img"
SEC0_BACKUP="${TMP_DIR}/factory-sector0.bin"
BOOT1_IMG="${TMP_DIR}/mock-mmcblk0boot1.img"
BOOT1_FACTORY_COPY="${TMP_DIR}/factory-mmcblk0boot1.img"
STAGE1_PATH="${TMP_DIR}/mock-mzd-stage1.bin"

python3 -B - "${FFX_IMG}" "${SEC0_BACKUP}" "${BOOT1_IMG}" "${STAGE1_PATH}" << 'PYEOF'
import struct, sys, zlib

ffx_path, sec0_path, boot1_path, stage1_path = sys.argv[1:5]
SECTOR = 512
TOTAL_SECTORS = 44744
TOTAL_BYTES = TOTAL_SECTORS * SECTOR

# 1. Synthetic factory /dev/ffx00 (44,744 sectors = 22,908,928 B) with 0xFE erased fill.
img = bytearray([0xFE]) * TOTAL_BYTES

# Factory Stock 3.0.35 payloads strictly inside protected sectors 1..=7,788:
#   entry[0]: kernel  (type=0, start=16,   sectors=4000, bytes=2_048_000)
#   entry[1]: cmdline (type=2, start=1,    sectors=1,    bytes=24)
#   entry[2]: initrd  (type=1, start=4016, sectors=3768, bytes=1_929_216)
sec0 = bytearray(SECTOR)
struct.pack_into("<II", sec0, 0, 0x424F4F54, 3)  # "TOOB", count=3
entries = [
    (0, 20, 2048000, 16, 4000),
    (2, 20, 24, 1, 1),
    (1, 20, 1929216, 4016, 3768),
]
for i, e in enumerate(entries):
    struct.pack_into("<IIIII", sec0, 0x40 + i * 20, *e)
img[0:SECTOR] = sec0

# Deterministic Stock payload bytes inside 1..=7,783
stock_cmd = b"console=ttymxc1,115200\x00\x00"
img[SECTOR : SECTOR + len(stock_cmd)] = stock_cmd
img[16 * SECTOR : 16 * SECTOR + 4096] = bytes((i * 37 + 11) & 0xFF for i in range(4096))
img[4016 * SECTOR : 4016 * SECTOR + 4096] = bytes((i * 53 + 7) & 0xFF for i in range(4096))

with open(ffx_path, "wb") as f:
    f.write(img)
with open(sec0_path, "wb") as f:
    f.write(sec0)

# 2. Synthetic factory-clean 1 MiB mmcblk0boot1 (all zeros)
with open(boot1_path, "wb") as f:
    f.write(bytes(1024 * 1024))

# 3. Synthetic valid MZD1 Stage 1 bootloader image (4096 B, IEEE CRC-32 verified)
stage1 = bytearray(4096)
struct.pack_into("<III", stage1, 0x24, 0x016F2818, 0, len(stage1))
for i in range(0x80, len(stage1)):
    stage1[i] = (i * 29 + 7) & 0xFF
payload_crc = zlib.crc32(stage1[0x80:]) & 0xFFFFFFFF
hdr = bytearray(64)
hdr[0:4] = b"MZD1"
struct.pack_into("<HHHHHHII", hdr, 4, 1, 64, 1, 0, 0, 1, 0x3F, len(stage1))
struct.pack_into("<I", hdr, 24, payload_crc)
hdr[28:44] = bytes(range(16))
struct.pack_into("<Q", hdr, 44, 1700000000)
hdr_crc = zlib.crc32(hdr[0:60]) & 0xFFFFFFFF
struct.pack_into("<I", hdr, 60, hdr_crc)
stage1[0x40:0x80] = hdr
with open(stage1_path, "wb") as f:
    f.write(stage1)
PYEOF

cp "${FFX_IMG}" "${FFX_FACTORY_COPY}"
cp "${BOOT1_IMG}" "${BOOT1_FACTORY_COPY}"
FACTORY_FFX_SHA="$(sha256_file "${FFX_IMG}")"
FACTORY_BOOT1_SHA="$(sha256_file "${BOOT1_IMG}")"

"${A2_BIN}" inspect --target "${FFX_IMG}" >/dev/null
"${A2_BIN}" install-stage1 \
  --target "${FFX_IMG}" \
  --stage1-bin "${STAGE1_PATH}" \
  --factory-sector0 "${SEC0_BACKUP}" \
  --boot1 "${BOOT1_IMG}" \
  --allow-regular-file >/dev/null

if cmp -s "${FFX_FACTORY_COPY}" "${FFX_IMG}" || cmp -s "${BOOT1_FACTORY_COPY}" "${BOOT1_IMG}"; then
  echo "  [FAIL] Mode B install-stage1 / MZF1 boot1 write did not mutate fixtures as expected" >&2
  exit 1
fi

# OS-independent revert + boot1 scrub: runs without booting any third-party OS!
"${A2_BIN}" revert \
  --target "${FFX_IMG}" \
  --factory-sector0 "${SEC0_BACKUP}" \
  --boot1 "${BOOT1_IMG}" \
  --restore-erased-fill \
  --scrub-boot1 \
  --allow-regular-file >/dev/null

REVERTED_FFX_SHA="$(sha256_file "${FFX_IMG}")"
REVERTED_BOOT1_SHA="$(sha256_file "${BOOT1_IMG}")"

if ! cmp -s "${FFX_FACTORY_COPY}" "${FFX_IMG}" || [[ "${FACTORY_FFX_SHA}" != "${REVERTED_FFX_SHA}" ]]; then
  echo "  [FAIL] Mode B /dev/ffx00 differs from factory after revert!" >&2
  echo "    factory:  ${FACTORY_FFX_SHA}" >&2
  echo "    reverted: ${REVERTED_FFX_SHA}" >&2
  exit 1
fi
if ! cmp -s "${BOOT1_FACTORY_COPY}" "${BOOT1_IMG}" || [[ "${FACTORY_BOOT1_SHA}" != "${REVERTED_BOOT1_SHA}" ]]; then
  echo "  [FAIL] Mode B mmcblk0boot1 differs from factory after scrub!" >&2
  exit 1
fi
echo "  [PASS] Mode B reverted full 22,908,928 B /dev/ffx00 (sha256=${REVERTED_FFX_SHA:0:16}...) & 1 MiB boot1 to exact 0-byte diff"

# ---------------------------------------------------------------------------
# 3. Two-Stage 4-Partition Regional MBR Bit-Exact Revert Math (NA / 4A / EU)
# ---------------------------------------------------------------------------
echo "[3/3] Regional factory MBR bit-exact revert verification (NA / 4A ADR / EU)"
for region in na 4a eu; do
  "${BOOT_BIN}" verify-revert --region "${region}" --json | grep -Fq '"factory_mbr_bit_exact": true'
done
echo "  [PASS] mzd-boot verify-revert confirmed factory_mbr_bit_exact=true across NA, 4A ADR, and EU"

echo "-------------------------------------------------------------------"
echo "ALL 3 OS-INDEPENDENT 0-BYTE-DIFF REVERT CHECKS PASSED."
