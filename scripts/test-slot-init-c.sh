#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Host & ARMv7 static-C verification gate for:
#   1. boot/stage1/tests/mzb1_v2_test.c (MZB1 v2 ABI, 12-case state machine,
#      golden CRC-32, legacy-v1, and BT MAC parser + short-string ASan checks)
#   2. bsp/mazda-gen1/init/slot-init-c/slot-init.c (host unit-test harness across
#      documented macOS/Linux builds + ASan/UBSan, post-pivot clean_initramfs_dir
#      ordering invariant, and optional ARMv7 freestanding ELF build/header check)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
SLOT_INIT_C="${REPO_DIR}/bsp/mazda-gen1/init/slot-init-c/slot-init.c"
MZB1_TEST_C="${REPO_DIR}/boot/stage1/tests/mzb1_v2_test.c"
MZB1_INC_DIR="${REPO_DIR}/boot/stage1/board/mazda/cmu_gen1"

CC_BIN="${CC:-cc}"
if ! command -v "${CC_BIN}" >/dev/null 2>&1; then
  if command -v gcc >/dev/null 2>&1; then
    CC_BIN="gcc"
  elif command -v clang >/dev/null 2>&1; then
    CC_BIN="clang"
  else
    echo "ERROR: no host C compiler found (checked CC, cc, gcc, clang)" >&2
    exit 1
  fi
fi

PASS=0
FAIL=0
pass() { PASS=$((PASS + 1)); echo "  [PASS] $*"; }
fail() { FAIL=$((FAIL + 1)); echo "  [FAIL] $*" >&2; }

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mzd-slot-init-c-test.XXXXXX")"
trap 'rm -rf "${TMP_ROOT}"' EXIT

echo "=== mzd-kit Static C (slot-init.c & mzb1_v2_test.c) Host/ARMv7 Gate ==="

# Probe ASan + UBSan support on the active host compiler (always expected on
# macOS Clang and GitHub Actions Ubuntu GCC; gracefully skipped on minimal containers
# lacking libasan/libubsan).
HAS_SANITIZERS=0
printf 'int main(void) { return 0; }\n' > "${TMP_ROOT}/san_probe.c"
if "${CC_BIN}" -std=c11 -O1 -fsanitize=address,undefined -fno-omit-frame-pointer \
  -o "${TMP_ROOT}/san_probe" "${TMP_ROOT}/san_probe.c" >/dev/null 2>&1 \
  && "${TMP_ROOT}/san_probe" >/dev/null 2>&1; then
  HAS_SANITIZERS=1
fi

# 1. Stage 1 mzb1_v2_test.c (strict C11 + ASan/UBSan when available)
if "${CC_BIN}" -std=c11 -O2 -Wall -Wextra -Werror -I"${MZB1_INC_DIR}" \
  -o "${TMP_ROOT}/mzb1_v2_test" "${MZB1_TEST_C}" \
  && "${TMP_ROOT}/mzb1_v2_test" | grep -Fq "MZB1_V2_C11_TESTS_OK: golden_crc=0xdcdc286a cases=12 legacy_v1=PASS bt_mac_le=PASS"; then
  pass "1a. mzb1_v2_test.c compiles (-std=c11 -Werror) and passes 12-case + bt_mac_le suite"
else
  fail "1a. mzb1_v2_test.c failed strict C11 build or execution"
fi

if [ "${HAS_SANITIZERS}" -eq 1 ]; then
  if "${CC_BIN}" -std=c11 -O2 -Wall -Wextra -Werror \
    -fsanitize=address,undefined -fno-omit-frame-pointer \
    -I"${MZB1_INC_DIR}" -o "${TMP_ROOT}/mzb1_v2_test_asan" "${MZB1_TEST_C}" \
    && "${TMP_ROOT}/mzb1_v2_test_asan" | grep -Fq "bt_mac_le=PASS"; then
    pass "1b. mzb1_v2_test.c passes under ASan + UBSan (incl. 9 heap short-string MAC cases)"
  else
    fail "1b. mzb1_v2_test.c failed under ASan + UBSan"
  fi
else
  echo "  [INFO] 1b. Host compiler lacks ASan/UBSan runtime; skipped sanitizer subcheck"
fi

# 2. Documented host build command from slot-init.c header comment
if "${CC_BIN}" -O2 -Wall -Wextra -Werror -o "${TMP_ROOT}/slot-init-doc" "${SLOT_INIT_C}"; then
  pass "2a. slot-init.c compiles cleanly with documented host command (${CC_BIN} -O2 -Wall -Wextra -Werror)"
else
  fail "2a. slot-init.c failed documented host build command"
fi

SLOT_BIN="${TMP_ROOT}/slot-init-host"
SLOT_LABEL="-std=c11 -Werror"
if [ "${HAS_SANITIZERS}" -eq 1 ]; then
  if "${CC_BIN}" -std=c11 -O2 -Wall -Wextra -Werror \
    -fsanitize=address,undefined -fno-omit-frame-pointer \
    -o "${SLOT_BIN}" "${SLOT_INIT_C}"; then
    SLOT_LABEL="-std=c11 -Werror + ASan/UBSan"
    pass "2b. slot-init.c compiles cleanly with ${SLOT_LABEL}"
  else
    fail "2b. slot-init.c failed ASan/UBSan build"
    SLOT_BIN="${TMP_ROOT}/slot-init-doc"
  fi
else
  if "${CC_BIN}" -std=c11 -O2 -Wall -Wextra -Werror -o "${SLOT_BIN}" "${SLOT_INIT_C}"; then
    pass "2b. slot-init.c compiles cleanly with ${SLOT_LABEL}"
  else
    fail "2b. slot-init.c failed -std=c11 -Werror build"
    SLOT_BIN="${TMP_ROOT}/slot-init-doc"
  fi
fi

# 3. Functional & fail-closed host unit tests (7 cases)
TD="${TMP_ROOT}/harness"
mkdir -p "${TD}/p4/mzd-boot/os/rootfs/sbin" "${TD}/run"
printf '#!/bin/sh\nexit 0\n' > "${TD}/p4/mzd-boot/os/rootfs/sbin/init"
chmod +x "${TD}/p4/mzd-boot/os/rootfs/sbin/init"
cat > "${TD}/p4/mzd-boot/os/meta.toml" <<'TOML'
# Sample OS metadata
id = "greenlight"
name = "Greenlight"
version = "2.0.0" # inline comment
rootfs_tar_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
TOML
printf 'console=ttymxc1,115200 mzd_boot.target=os mzd_boot.stage1_ver=2.0.0 quiet\n' > "${TD}/cmdline"
touch "${TD}/fake-p4-dev"

# Case 3a: Happy path (/sbin/init + atomic p3-booted)
OUT_3A="$(MZD_SLOT_INIT_TEST_MODE=1 MZD_SLOT_PROC_CMDLINE="${TD}/cmdline" \
  MZD_SLOT_P4_DEV="${TD}/fake-p4-dev" MZD_SLOT_RUN_BOOT="${TD}/run" \
  MZD_SLOT_P4_MNT="${TD}/p4" "${SLOT_BIN}")" || OUT_3A=""
if printf '%s\n' "${OUT_3A}" | grep -Fq "PATH_A_DISPATCH: action=stage1_boot_os target=os stage1_ver=2.0.0 mode=switch_root rootfs=${TD}/p4/mzd-boot/os/rootfs init=/sbin/init os=Greenlight" \
  && grep -Fxq "target=os" "${TD}/run/p3-booted" \
  && grep -Fxq "OS_ID=greenlight" "${TD}/run/p3-booted" \
  && grep -Fxq "OS_VERSION=2.0.0" "${TD}/run/p3-booted" \
  && grep -Fxq "ROOTFS_TAR_SHA256=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" "${TD}/run/p3-booted" \
  && [ ! -e "${TD}/run/p3-booted.tmp" ]; then
  pass "3a. slot-init.c happy path (/sbin/init, meta.toml, atomic p3-booted, ${SLOT_LABEL})"
else
  fail "3a. slot-init.c happy path mismatch (out='${OUT_3A}')"
fi

# Case 3b: Symlinked /sbin/init skipped -> falls back cleanly to regular executable /init
rm -f "${TD}/p4/mzd-boot/os/rootfs/sbin/init"
printf '#!/bin/sh\nexit 0\n' > "${TD}/p4/mzd-boot/os/rootfs/init"
chmod +x "${TD}/p4/mzd-boot/os/rootfs/init"
ln -s ../init "${TD}/p4/mzd-boot/os/rootfs/sbin/init"
OUT_3B="$(MZD_SLOT_INIT_TEST_MODE=1 MZD_SLOT_PROC_CMDLINE="${TD}/cmdline" \
  MZD_SLOT_P4_DEV="${TD}/fake-p4-dev" MZD_SLOT_RUN_BOOT="${TD}/run" \
  MZD_SLOT_P4_MNT="${TD}/p4" "${SLOT_BIN}")" || OUT_3B=""
if printf '%s\n' "${OUT_3B}" | grep -Fq "init=/init "; then
  pass "3b. slot-init.c rejects symlinked /sbin/init and falls back to regular /init"
else
  fail "3b. slot-init.c symlink /sbin/init fallback failed (out='${OUT_3B}')"
fi

# Case 3c: Symlinked p4_dev rejected fail-closed
ln -s "${TD}/fake-p4-dev" "${TD}/fake-p4-link"
if MZD_SLOT_INIT_TEST_MODE=1 MZD_SLOT_PROC_CMDLINE="${TD}/cmdline" \
  MZD_SLOT_P4_DEV="${TD}/fake-p4-link" MZD_SLOT_WAIT_TICKS=2 \
  MZD_SLOT_RUN_BOOT="${TD}/run" MZD_SLOT_P4_MNT="${TD}/p4" \
  "${SLOT_BIN}" >/dev/null 2>&1; then
  fail "3c. slot-init.c unexpectedly accepted symlinked p4_dev"
else
  pass "3c. slot-init.c rejects symlinked p4_dev fail-closed"
fi

# Case 3d: Symlinked rootfs directory rejected fail-closed
mv "${TD}/p4/mzd-boot/os/rootfs" "${TD}/p4/mzd-boot/os/rootfs-real"
ln -s rootfs-real "${TD}/p4/mzd-boot/os/rootfs"
if MZD_SLOT_INIT_TEST_MODE=1 MZD_SLOT_PROC_CMDLINE="${TD}/cmdline" \
  MZD_SLOT_P4_DEV="${TD}/fake-p4-dev" MZD_SLOT_RUN_BOOT="${TD}/run" \
  MZD_SLOT_P4_MNT="${TD}/p4" "${SLOT_BIN}" >/dev/null 2>&1; then
  fail "3d. slot-init.c unexpectedly accepted symlinked rootfs"
else
  pass "3d. slot-init.c rejects symlinked rootfs fail-closed"
fi
rm -f "${TD}/p4/mzd-boot/os/rootfs"
mv "${TD}/p4/mzd-boot/os/rootfs-real" "${TD}/p4/mzd-boot/os/rootfs"

# Case 3e: Non-executable /init rejected fail-closed
chmod -x "${TD}/p4/mzd-boot/os/rootfs/init"
if MZD_SLOT_INIT_TEST_MODE=1 MZD_SLOT_PROC_CMDLINE="${TD}/cmdline" \
  MZD_SLOT_P4_DEV="${TD}/fake-p4-dev" MZD_SLOT_RUN_BOOT="${TD}/run" \
  MZD_SLOT_P4_MNT="${TD}/p4" "${SLOT_BIN}" >/dev/null 2>&1; then
  fail "3e. slot-init.c unexpectedly accepted non-executable /init"
else
  pass "3e. slot-init.c rejects non-executable /init fail-closed"
fi
chmod +x "${TD}/p4/mzd-boot/os/rootfs/init"

# Case 3f: Symlinked meta.toml ignored cleanly (boots with empty OS metadata)
mv "${TD}/p4/mzd-boot/os/meta.toml" "${TD}/p4/mzd-boot/os/meta-real.toml"
ln -s meta-real.toml "${TD}/p4/mzd-boot/os/meta.toml"
OUT_3F="$(MZD_SLOT_INIT_TEST_MODE=1 MZD_SLOT_PROC_CMDLINE="${TD}/cmdline" \
  MZD_SLOT_P4_DEV="${TD}/fake-p4-dev" MZD_SLOT_RUN_BOOT="${TD}/run" \
  MZD_SLOT_P4_MNT="${TD}/p4" "${SLOT_BIN}")" || OUT_3F=""
if printf '%s\n' "${OUT_3F}" | grep -Fq "os=" && ! grep -Fq "OS_ID=" "${TD}/run/p3-booted"; then
  pass "3f. slot-init.c ignores symlinked meta.toml safely"
else
  fail "3f. slot-init.c symlinked meta.toml handling failed"
fi

# Case 3g: Missing p4_dev fails closed after bounded MZD_SLOT_WAIT_TICKS
if MZD_SLOT_INIT_TEST_MODE=1 MZD_SLOT_PROC_CMDLINE="${TD}/cmdline" \
  MZD_SLOT_P4_DEV="${TD}/nonexistent-p4" MZD_SLOT_WAIT_TICKS=2 \
  MZD_SLOT_RUN_BOOT="${TD}/run" MZD_SLOT_P4_MNT="${TD}/p4" \
  "${SLOT_BIN}" >/dev/null 2>&1; then
  fail "3g. slot-init.c unexpectedly succeeded with missing p4_dev"
else
  pass "3g. slot-init.c fails closed when p4_dev is absent"
fi

# 4. Post-pivot initramfs cleanup ordering guard (kills 0.275 s TIInit_10.6.15.bts -ENOENT race!)
if python3 -B - "${SLOT_INIT_C}" <<'PY'
import sys
src = open(sys.argv[1], "r", encoding="utf-8").read()
pivot_anchor = 'sys_mount(".", "/", NULL, MS_MOVE, NULL)'
chroot_anchor = 'sys_chroot(".")'
clean_call = 'clean_initramfs_dir(old_root_fd,'
close_call = 'sys_close(old_root_fd);'
open_old = 'old_root_fd = (int)sys_open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC, 0);'
exec_call = 'sys_execve(init_rel,'
pos = {}
for k, needle in [
    ("open_old", open_old),
    ("pivot", pivot_anchor),
    ("chroot", chroot_anchor),
    ("clean", clean_call),
    ("close", close_call),
    ("exec", exec_call),
]:
    idx = src.rfind(needle) if k == "close" else src.find(needle)
    if idx < 0:
        raise SystemExit(f"missing anchor: {k} ({needle!r})")
    pos[k] = idx
# Require strict order: open("/") -> MS_MOVE -> chroot(".") -> clean_initramfs_dir(old_root_fd) -> close -> execve
if not (pos["open_old"] < pos["pivot"] < pos["chroot"] < pos["clean"] < pos["close"] < pos["exec"]):
    raise SystemExit(f"invalid pivot/cleanup order: {pos}")
# Ensure clean_initramfs_dir is not also called before pivot
if src[:pos["pivot"]].find("clean_initramfs_dir(") != -1:
    # Ignore the function definition itself (`static void clean_initramfs_dir(`)
    pre = src[:pos["pivot"]].replace("static void clean_initramfs_dir(", "")
    # Ignore recursive call inside clean_initramfs_dir body
    body_start = src.find("static void clean_initramfs_dir(")
    body_end = src.find("\n}\n", body_start)
    outside = src[body_end:pos["pivot"]]
    if "clean_initramfs_dir(" in outside:
        raise SystemExit("clean_initramfs_dir() called BEFORE MS_MOVE pivot!")
PY
then
  pass "4. slot-init.c post-pivot cleanup invariant locked (open(/) -> MS_MOVE -> chroot -> clean_initramfs_dir -> execve)"
else
  fail "4. slot-init.c post-pivot cleanup ordering invariant violated"
fi

# 5. Freestanding ARMv7 static ELF cross-compile & ELF header gate (when toolchain installed)
if command -v arm-linux-gnueabihf-gcc >/dev/null 2>&1; then
  ARM_ELF="${TMP_ROOT}/slot-init.elf"
  if arm-linux-gnueabihf-gcc -DMZD_SLOT_INIT_FREESTANDING -static -no-pie -nostdlib -ffreestanding -fno-builtin -Os \
    -Wall -Wextra -Werror -fno-stack-protector -fno-asynchronous-unwind-tables \
    -ffunction-sections -fdata-sections -Wl,--gc-sections,-z,noexecstack,-z,max-page-size=4096,--build-id=none \
    -s -o "${ARM_ELF}" "${SLOT_INIT_C}" \
    && python3 -B - "${ARM_ELF}" <<'PY'
import struct, sys
data = open(sys.argv[1], "rb").read()
if len(data) == 0 or len(data) > 16384:
    raise SystemExit(f"slot-init.elf size {len(data)} outside (0, 16384]")
if data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
    raise SystemExit("not 32-bit little-endian ELF")
e_type, e_machine, _, _, e_phoff, _, _, _, e_phentsize, e_phnum = struct.unpack_from("<HHIIIIIHHH", data, 16)
if e_type != 2 or e_machine != 40:
    raise SystemExit(f"expected ARM ET_EXEC (e_type=2, e_machine=40), got ({e_type}, {e_machine})")
saw_gnu_stack_rw = False
for i in range(e_phnum):
    p_type, p_off, _, _, p_fsz, _, p_flags, _ = struct.unpack_from("<8I", data, e_phoff + i * e_phentsize)
    if p_type == 3:
        raise SystemExit("unexpected PT_INTERP in static slot-init.elf")
    if p_type == 2:
        raise SystemExit("unexpected PT_DYNAMIC in static slot-init.elf")
    if p_type == 0x6474e551:
        if p_flags != 6:
            raise SystemExit(f"expected GNU_STACK RW (6), got {p_flags}")
        saw_gnu_stack_rw = True
if not saw_gnu_stack_rw:
    raise SystemExit("missing non-executable GNU_STACK header")
PY
  then
    pass "5. ARMv7 freestanding slot-init.elf compiles (-Werror), <=16 KiB, pure static ET_EXEC, GNU_STACK RW"
  else
    fail "5. ARMv7 freestanding slot-init.elf build or ELF verification failed"
  fi
else
  echo "  [INFO] 5. arm-linux-gnueabihf-gcc not installed on host; skipped ARMv7 cross-compile subcheck"
fi

echo ""
echo "=== Summary: ${PASS} passed, ${FAIL} failed ==="
[ "${FAIL}" -eq 0 ]
