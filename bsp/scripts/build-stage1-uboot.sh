#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Reproducible builder & Zero-Brick verifier for mzd-boot Stage 1 SPL (Issue #38).
#
# Produces a position-independent, ~76 KiB ARM32 zImage + MZD1 binary
# (`mzd-stage1.bin`) from pinned mainline U-Boot sources, enforces all
# Zero-Brick hardware locks (.config, ELF nm symbol audit, PIC relocation
# audit, size ceiling, MZD1 CRC verification), and optionally runs dual-address
# QEMU `sabrelite` smoke tests (`0x10008000` and `0x12000000`).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
STAGE1_SRC="${REPO_ROOT}/boot/stage1"
VERSION_ENV="${STAGE1_SRC}/uboot-version.env"

if [[ ! -f "${VERSION_ENV}" ]]; then
    echo "ERROR: missing ${VERSION_ENV}" >&2
    exit 1
fi
# shellcheck source=boot/stage1/uboot-version.env
source "${VERSION_ENV}"

OUT_DIR="${REPO_ROOT}/build/stage1-uboot"
TARBALL_PATH="${MZD_UBOOT_TARBALL:-}"
DOCKER_IMAGE="${MZD_STAGE1_DOCKER_IMAGE:-mazda-linux6-builder:latest}"
NATIVE=0
QEMU_SMOKE=0
SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-1735689600}"

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Options:
  --out <dir>           Output directory (default: build/stage1-uboot)
  --tarball <path>      Pre-downloaded ${UBOOT_TARBALL_NAME} (or set MZD_UBOOT_TARBALL)
  --docker-image <img>  Docker builder image (default: ${DOCKER_IMAGE})
  --native              Build directly on current Linux host without Docker
  --qemu-smoke          Run dual-address QEMU sabrelite PIC boot smoke tests
  -h, --help            Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --out)
            OUT_DIR="$2"
            shift 2
            ;;
        --tarball)
            TARBALL_PATH="$2"
            shift 2
            ;;
        --docker-image)
            DOCKER_IMAGE="$2"
            shift 2
            ;;
        --native)
            NATIVE=1
            shift
            ;;
        --qemu-smoke)
            QEMU_SMOKE=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "ERROR: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

mkdir -p "${OUT_DIR}"
OUT_DIR="$(cd "${OUT_DIR}" && pwd)"

if [[ -z "${TARBALL_PATH}" ]]; then
    CACHE_DIR="${MZD_STAGE1_CACHE_DIR:-${HOME}/.cache/mzd-kit/stage1}"
    mkdir -p "${CACHE_DIR}"
    TARBALL_PATH="${CACHE_DIR}/${UBOOT_TARBALL_NAME}"
    if [[ ! -f "${TARBALL_PATH}" ]]; then
        echo "[stage1] Downloading ${UBOOT_TARBALL_URL} ..."
        curl -fLsS --retry 3 -o "${TARBALL_PATH}.tmp" "${UBOOT_TARBALL_URL}"
        mv "${TARBALL_PATH}.tmp" "${TARBALL_PATH}"
    fi
fi

if [[ ! -f "${TARBALL_PATH}" ]]; then
    echo "ERROR: tarball not found: ${TARBALL_PATH}" >&2
    exit 1
fi
TARBALL_PATH="$(cd "$(dirname "${TARBALL_PATH}")" && pwd)/$(basename "${TARBALL_PATH}")"

ACTUAL_TARBALL_SHA="$(sha256_file "${TARBALL_PATH}")"
if [[ "${ACTUAL_TARBALL_SHA}" != "${UBOOT_TARBALL_SHA256}" ]]; then
    echo "ERROR: tarball SHA-256 mismatch!" >&2
    echo "  expected: ${UBOOT_TARBALL_SHA256}" >&2
    echo "  actual:   ${ACTUAL_TARBALL_SHA}" >&2
    exit 1
fi
echo "[stage1] Verified ${UBOOT_TARBALL_NAME} SHA-256 (${ACTUAL_TARBALL_SHA})"

run_build_inner() {
    local stage1_dir="$1"
    local tarball="$2"
    local out_dir="$3"
    local run_qemu="$4"

    set -euo pipefail
    export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-1735689600}"
    export KBUILD_BUILD_USER="mzd-kit"
    export KBUILD_BUILD_HOST="reproducible"
    export KBUILD_BUILD_TIMESTAMP="2025-01-01 00:00:00 +0000"
    export LC_ALL=C
    export TZ=UTC

    # shellcheck disable=SC1090
    source "${stage1_dir}/uboot-version.env"

    WORK_DIR="$(mktemp -d /tmp/mzd-stage1-build.XXXXXX)"
    trap '[[ -n "${WORK_DIR:-}" ]] && rm -rf "${WORK_DIR}"' EXIT
    local work="${WORK_DIR}"

    echo "[stage1] Extracting U-Boot v${UBOOT_VERSION} ..."
    tar -xzf "${tarball}" -C "${work}"
    local src="${work}/u-boot-${UBOOT_VERSION}"
    if [[ ! -d "${src}" ]]; then
        echo "ERROR: expected directory ${src} in tarball" >&2
        exit 1
    fi

    echo "[stage1] Staging Mazda Gen-1 Stage 1 board, DTS, and defconfig ..."
    mkdir -p "${src}/board/mazda/cmu_gen1"
    cp "${stage1_dir}/board/mazda/cmu_gen1/Kconfig" "${src}/board/mazda/cmu_gen1/"
    cp "${stage1_dir}/board/mazda/cmu_gen1/Makefile" "${src}/board/mazda/cmu_gen1/"
    cp "${stage1_dir}/board/mazda/cmu_gen1/mzb1.h" "${src}/board/mazda/cmu_gen1/"
    cp "${stage1_dir}/board/mazda/cmu_gen1/cmu_gen1.c" "${src}/board/mazda/cmu_gen1/"
    cp "${stage1_dir}/include/configs/mazda_cmu_stage1.h" "${src}/include/configs/"
    cp "${stage1_dir}/configs/mazda_cmu_stage1_defconfig" "${src}/configs/"
    cp "${stage1_dir}/dts/imx6q-mazda-cmu-stage1.dts" "${src}/arch/arm/dts/"

    echo "[stage1] Applying Stage 1 patches (zero-fuzz strict) ..."
    for p in "${stage1_dir}"/patches/*.patch; do
        echo "  -> $(basename "$p")"
        patch -d "${src}" -p1 --fuzz=0 --batch < "$p"
    done

    local nproc_val
    nproc_val="$(nproc 2>/dev/null || echo 4)"

    echo "[stage1] Building mazda_cmu_stage1_defconfig ..."
    make -C "${src}" ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- \
        mazda_cmu_stage1_defconfig
    make -C "${src}" -j"${nproc_val}" ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- \
        u-boot.bin

    echo "[stage1] Gate 1/4: .config Zero-Brick hardware lock audit ..."
    local cfg="${src}/.config"
    for must_be_off in \
        CONFIG_EXT4_WRITE \
        CONFIG_MMC_HW_PARTITIONING \
        CONFIG_MMC_IO_VOLTAGE \
        CONFIG_MMC_UHS_SUPPORT \
        CONFIG_MMC_HS200_SUPPORT \
        CONFIG_MMC_HS400_SUPPORT \
        CONFIG_SPI \
        CONFIG_DM_SPI \
        CONFIG_SPI_FLASH \
        CONFIG_MTD \
        CONFIG_NAND \
        CONFIG_MXC_OCOTP \
        CONFIG_FSL_CAAM \
        CONFIG_USB \
        CONFIG_VIDEO \
        CONFIG_PINCTRL \
        CONFIG_CMDLINE \
        CONFIG_NET \
        CONFIG_EFI_LOADER; do
        if grep -Eq "^${must_be_off}=y$" "${cfg}"; then
            echo "ERROR: Zero-Brick lock violated: ${must_be_off}=y in .config" >&2
            exit 1
        fi
    done
    for must_be_on in \
        CONFIG_TARGET_MAZDA_CMU_STAGE1 \
        CONFIG_POSITION_INDEPENDENT \
        CONFIG_SILENT_CONSOLE \
        CONFIG_NO_NET \
        CONFIG_FS_EXT4 \
        CONFIG_MMC_WRITE \
        CONFIG_SYS_FSL_ESDHC_HAS_DDR_MODE; do
        if ! grep -Eq "^${must_be_on}=y$" "${cfg}"; then
            echo "ERROR: required option missing: ${must_be_on}=y" >&2
            exit 1
        fi
    done
    echo "  .config Zero-Brick locks: PASS"

    echo "[stage1] Gate 2/4: ELF nm forbidden-symbol & write-fence audit ..."
    local nm_out="${work}/uboot.nm"
    local sym_regex='(^|_)(gpmi|nand|spi_flash|mtd|ocotp|fuse|ext4fs_write|usb|eth|fec|arp|mmc_erase|mmc_hwpart|mmc_boot_wp)'
    # Self-test forbidden-symbol regex against synthetic dangerous symbol names
    for probe_sym in nand_write mtd_erase spi_flash_write ext4fs_write_file usb_init fec_send gpmi_nand_init ocotp_write mmc_hwpart_config mmc_erase_t; do
        if ! printf '%s\n' "${probe_sym}" | grep -Eqi "${sym_regex}"; then
            echo "ERROR: internal regex self-test failed to catch ${probe_sym}" >&2
            exit 1
        fi
    done
    arm-linux-gnueabihf-nm "${src}/u-boot" > "${nm_out}"
    local bad_syms
    bad_syms="$(awk '{print $3}' "${nm_out}" | grep -Ei "${sym_regex}" || true)"
    if [[ -n "${bad_syms}" ]]; then
        echo "ERROR: forbidden symbols present in Stage 1 ELF:" >&2
        echo "${bad_syms}" >&2
        exit 1
    fi
    if ! grep -q ' mzb1_write_sector$' "${nm_out}"; then
        echo "ERROR: expected fenced mzb1_write_sector symbol not found" >&2
        exit 1
    fi
    if ! grep -q ' mmc_bwrite$' "${nm_out}"; then
        echo "ERROR: expected fenced mmc_bwrite symbol not found" >&2
        exit 1
    fi
    echo "  ELF nm symbol gate: ZERO_BRICK_SYMBOLS_CLEAN"

    echo "[stage1] Gate 2b/4: C11 host mzb1.h ABI & golden CRC-32 parity check ..."
    mkdir -p "${work}/mzb1_inc/linux"
    printf '#include <stddef.h>\n' > "${work}/mzb1_inc/linux/stddef.h"
    printf '#include <stdint.h>\n' > "${work}/mzb1_inc/linux/types.h"
    cat > "${work}/mzb1_parity.c" <<'MZB1C'
#include <stdint.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
#define __packed __attribute__((packed))
#include "mzb1.h"

static uint32_t crc32_ieee(const uint8_t *buf, size_t len) {
    uint32_t crc = 0xFFFFFFFFU;
    for (size_t i = 0; i < len; i++) {
        crc ^= (uint32_t)buf[i];
        for (int b = 0; b < 8; b++)
            crc = (crc >> 1) ^ (0xEDB88320U & -(crc & 1U));
    }
    return ~crc;
}

int main(void) {
    struct mzb1_block b;
    memset(&b, 0, sizeof(b));
    b.magic = MZB1_MAGIC_LE;
    b.schema_ver = MZB1_SCHEMA_VER;
    b.flags = MZB1_FLAG_VERBOSE_UART;
    b.seq = 0x0102030405060708ULL;
    b.active_slot = MZB1_SLOT_B;
    b.pending_slot = MZB1_SLOT_A;
    b.default_os = MZB1_DEFAULT_STOCK;
    b.boot_attempts = 2;
    b.max_attempts = 3;
    b.next_action = MZB1_ACTION_BOOT_CUSTOM_ONCE;
    b.stage2_part_num = 3;
    b.os_part_num = 4;
    b.last_stage1_rc = MZB1_RC_ROLLED_BACK;
    b.min_stage1_abi = 1;
    b.p3_start_lba = 0x00123400ULL;
    b.p3_sectors = 0x00080000ULL;
    b.p4_start_lba = 0x001A3400ULL;
    b.p4_sectors = 0x00300000ULL;
    b.crc32 = crc32_ieee((const uint8_t *)&b, MZB1_CRC_OFFSET);
    if (b.crc32 != 0x85F8CCF7U) {
        fprintf(stderr, "MZB1 CRC mismatch: expected 0x85f8ccf7, got 0x%08x\n", b.crc32);
        return 1;
    }
    return 0;
}
MZB1C
    gcc -std=c11 -Wall -Werror -I"${work}/mzb1_inc" \
        -I"${stage1_dir}/board/mazda/cmu_gen1" \
        "${work}/mzb1_parity.c" -o "${work}/mzb1_parity"
    "${work}/mzb1_parity"
    echo "  C11 mzb1.h ABI & golden CRC-32 (0x85f8ccf7): PASS"

    echo "[stage1] Gate 3/4: PIC relocation audit (R_ARM_RELATIVE only) ..."
    local bad_relocs
    bad_relocs="$(arm-linux-gnueabihf-readelf -r "${src}/u-boot" | awk '/R_ARM_/ && !/R_ARM_RELATIVE/ {print}')"
    if [[ -n "${bad_relocs}" ]]; then
        echo "ERROR: non-PIC relocations found in u-boot ELF:" >&2
        echo "${bad_relocs}" >&2
        exit 1
    fi
    echo "  PIC relocation gate: R_ARM_RELATIVE_ONLY"

    echo "[stage1] Assembling 512-byte ARM32 zImage + MZD1 + PIC preamble ..."
    arm-linux-gnueabihf-gcc -mcpu=cortex-a9 -marm -mfloat-abi=soft -nostdlib \
        -c "${stage1_dir}/stage1_stub.S" -o "${work}/stage1_stub.o"
    arm-linux-gnueabihf-objcopy -O binary "${work}/stage1_stub.o" "${work}/stage1_stub.bin"

    echo "[stage1] Gate 4/4: Packing & verifying mzd-stage1.bin (ceiling <= ${STAGE1_MAX_BYTES} B) ..."
    python3 "${stage1_dir}/pack_stage1.py" \
        --semver "${STAGE1_SEMVER}" \
        --abi "${STAGE1_ABI_VERSION}" \
        --max-bytes "${STAGE1_MAX_BYTES}" \
        "${work}/stage1_stub.bin" \
        "${src}/u-boot.bin" \
        "${out_dir}/mzd-stage1.bin"
    python3 "${stage1_dir}/pack_stage1.py" \
        --verify "${out_dir}/mzd-stage1.bin" \
        --max-bytes "${STAGE1_MAX_BYTES}"

    local final_bytes final_sha dtb_bytes
    final_bytes="$(stat -c%s "${out_dir}/mzd-stage1.bin")"
    dtb_bytes="$(stat -c%s "${src}/dts/dt.dtb")"
    final_sha="$(sha256sum "${out_dir}/mzd-stage1.bin" | awk '{print $1}')"
    printf '%s  mzd-stage1.bin\n' "${final_sha}" > "${out_dir}/mzd-stage1.bin.sha256"

    cat > "${out_dir}/build-receipt.txt" <<RECEIPT
uboot_version=${UBOOT_VERSION}
uboot_tarball_sha256=${UBOOT_TARBALL_SHA256}
stage1_semver=${STAGE1_SEMVER}
stage1_abi=${STAGE1_ABI_VERSION}
stage1_bytes=${final_bytes}
stage1_max_bytes=${STAGE1_MAX_BYTES}
stage1_dtb_bytes=${dtb_bytes}
stage1_sha256=${final_sha}
source_date_epoch=${SOURCE_DATE_EPOCH}
zero_brick_gate=PASS
pic_reloc_gate=PASS
RECEIPT

    if [[ "${run_qemu}" == "1" ]]; then
        echo "[stage1] Running dual-address QEMU sabrelite PIC smoke tests ..."
        for addr in 0x10008000 0x12000000; do
            local qlog="${work}/qemu_${addr}.log"
            timeout 6 qemu-system-arm -M sabrelite -m 1024 -nographic -monitor none \
                -serial null -serial stdio \
                -device "loader,file=${out_dir}/mzd-stage1.bin,addr=${addr},force-raw=on,cpu-num=0" \
                > "${qlog}" 2>&1 || true
            if ! grep -q '^\[MZD1\]' "${qlog}" || \
               ! grep -q "pc=${addr}" "${qlog}" || \
               ! grep -q '^\[MZD1_BENCH_DONE\]' "${qlog}"; then
                echo "ERROR: QEMU sabrelite PIC smoke failed at ${addr}!" >&2
                cat "${qlog}" >&2
                exit 1
            fi
            echo "  QEMU sabrelite @ ${addr}: PASS (pc=${addr}, MZD1_BENCH_DONE)"
        done
    fi

    echo "[stage1] DONE: ${out_dir}/mzd-stage1.bin (${final_bytes} B, sha256=${final_sha})"
}

if [[ "${NATIVE}" == "1" ]]; then
    run_build_inner "${STAGE1_SRC}" "${TARBALL_PATH}" "${OUT_DIR}" "${QEMU_SMOKE}"
else
    # Run inside ephemeral Docker container with repo mounted read-only
    docker run --rm \
        -e "SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH}" \
        -v "${REPO_ROOT}:/repo:ro" \
        -v "${TARBALL_PATH}:/tarball/${UBOOT_TARBALL_NAME}:ro" \
        -v "${OUT_DIR}:/out" \
        "${DOCKER_IMAGE}" \
        bash -c "
            set -euo pipefail
            /repo/bsp/scripts/build-stage1-uboot.sh \
                --native \
                --tarball /tarball/${UBOOT_TARBALL_NAME} \
                --out /out \
                $( [[ "${QEMU_SMOKE}" == "1" ]] && printf '%s' '--qemu-smoke' )
        "
    if [[ ! -s "${OUT_DIR}/mzd-stage1.bin" ]]; then
        echo "ERROR: Docker build succeeded but ${OUT_DIR}/mzd-stage1.bin is missing on host!" >&2
        echo "  Hint: on macOS Docker/Colima, --out must reside under a shared path (e.g. build/stage1-uboot or \$HOME/...), not /tmp." >&2
        exit 1
    fi
fi
