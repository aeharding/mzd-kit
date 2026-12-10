#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Headless Linux Wayland smoke test for `mzd-vm --gui` (strictly zero X11 / zero XWayland).
#
# Runs `mzd-vm run --gui -- hello-cmu` inside headless `sway` (wlroots pixman backend,
# `xwayland disable`, `DISPLAY` unset) across multiple frames and HiDPI scale factors
# (`1x` and `2x`), verifies `grim` PNG dimensions, multi-color rendering, live multi-frame
# updates, clean process teardown, and zero X11 dynamic library links on `mzd-vm`.
#
# Required Linux packages (zero X11/XWayland):
#   sway grim libwayland-client0 libxkbcommon0 fonts-dejavu-core fontconfig python3
#
# Usage:
#   ./scripts/test-wayland-gui-smoke.sh [--mzd-vm <BIN>] [--hello-cmu <BIN>]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
MZD_VM_BIN="${ROOT_DIR}/target/debug/mzd-vm"
HELLO_CMU_BIN="${ROOT_DIR}/target/debug/hello-cmu"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --mzd-vm)
      MZD_VM_BIN="$2"
      shift 2
      ;;
    --hello-cmu)
      HELLO_CMU_BIN="$2"
      shift 2
      ;;
    -h|--help)
      sed -n '2,16p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

if [[ "$(uname -s)" != "Linux" ]]; then
  echo "FAIL: headless Wayland smoke test requires Linux" >&2
  exit 1
fi
if [[ "$(id -u)" -eq 0 ]]; then
  echo "FAIL: sway refuses to run as root (uid=0); run as a non-root user (e.g. GitHub runner or docker --user 1000:1000)" >&2
  exit 1
fi

for tool in sway swaymsg grim python3; do
  if ! command -v "${tool}" >/dev/null 2>&1; then
    echo "FAIL: required tool '${tool}' not found on PATH" >&2
    exit 1
  fi
done

if [[ ! -x "${MZD_VM_BIN}" ]]; then
  echo "FAIL: mzd-vm binary not executable: ${MZD_VM_BIN}" >&2
  exit 1
fi
if [[ ! -x "${HELLO_CMU_BIN}" ]]; then
  echo "FAIL: hello-cmu binary not executable: ${HELLO_CMU_BIN}" >&2
  exit 1
fi

# 1. Verify `mzd-vm` has ZERO X11 dynamic library dependencies.
echo "[wayland-smoke] Auditing dynamic dependencies of ${MZD_VM_BIN} (zero X11)"
BANNED_X11_RE='libX11|libxcb|libXext|libXcursor|libXi|libXrandr|libXfixes|libXrender|libXau|libXdmcp|libXinerama'
if command -v readelf >/dev/null 2>&1; then
  NEEDED_OUT="$(readelf -d "${MZD_VM_BIN}" | grep '(NEEDED)' || true)"
  if printf '%s\n' "${NEEDED_OUT}" | grep -Eq "${BANNED_X11_RE}"; then
    echo "FAIL: forbidden X11 DT_NEEDED found in ${MZD_VM_BIN}:" >&2
    printf '%s\n' "${NEEDED_OUT}" >&2
    exit 1
  fi
  echo "  [PASS] readelf -d confirms zero X11 DT_NEEDED entries"
fi
if command -v ldd >/dev/null 2>&1; then
  LDD_OUT="$(ldd "${MZD_VM_BIN}" 2>&1 || true)"
  if printf '%s\n' "${LDD_OUT}" | grep -Eq "${BANNED_X11_RE}"; then
    echo "FAIL: forbidden X11 runtime library found via ldd on ${MZD_VM_BIN}:" >&2
    printf '%s\n' "${LDD_OUT}" >&2
    exit 1
  fi
  echo "  [PASS] ldd confirms zero X11 transitive runtime links"
fi

TMP_ROOT="$(mktemp -d /tmp/mzd-wayland-smoke.XXXXXX)"
SWAY_PID=""
VM_PID=""

cleanup_case() {
  if [[ -n "${VM_PID}" ]] && kill -0 "${VM_PID}" 2>/dev/null; then
    kill -TERM "${VM_PID}" 2>/dev/null || true
    for _ in $(seq 1 30); do
      kill -0 "${VM_PID}" 2>/dev/null || break
      sleep 0.1
    done
    kill -KILL "${VM_PID}" 2>/dev/null || true
    wait "${VM_PID}" 2>/dev/null || true
  fi
  VM_PID=""
  if [[ -n "${SWAY_PID}" ]] && kill -0 "${SWAY_PID}" 2>/dev/null; then
    kill -TERM "${SWAY_PID}" 2>/dev/null || true
    for _ in $(seq 1 30); do
      kill -0 "${SWAY_PID}" 2>/dev/null || break
      sleep 0.1
    done
    kill -KILL "${SWAY_PID}" 2>/dev/null || true
    wait "${SWAY_PID}" 2>/dev/null || true
  fi
  SWAY_PID=""
}

cleanup_all() {
  cleanup_case
  rm -rf "${TMP_ROOT}"
}
trap cleanup_all EXIT

verify_png_pair() {
  local png1="$1"
  local png2="$2"
  local exp_w="$3"
  local exp_h="$4"
  local label="$5"

  python3 -B - "${png1}" "${png2}" "${exp_w}" "${exp_h}" "${label}" <<'PYEOF'
import struct
import sys
import zlib

p1, p2, exp_w, exp_h, label = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), sys.argv[5]

def decode_png_info(path):
    raw = open(path, "rb").read()
    assert raw[:8] == b"\x89PNG\r\n\x1a\n", f"{path}: invalid PNG signature"
    pos = 8
    w = h = bit_depth = color_type = None
    idat = bytearray()
    while pos + 8 <= len(raw):
        length = struct.unpack(">I", raw[pos:pos + 4])[0]
        ctype = raw[pos + 4:pos + 8]
        data = raw[pos + 8:pos + 8 + length]
        pos += 12 + length
        if ctype == b"IHDR":
            w, h, bit_depth, color_type = struct.unpack(">IIBB", data[:10])
        elif ctype == b"IDAT":
            idat.extend(data)
        elif ctype == b"IEND":
            break
    assert w is not None and h is not None, f"{path}: missing IHDR"
    assert bit_depth == 8 and color_type in (2, 6), f"{path}: unexpected PNG format bd={bit_depth} ct={color_type}"
    bpp = 3 if color_type == 2 else 4
    decompressed = zlib.decompress(bytes(idat))
    stride = w * bpp
    # Reconstruct scanlines (PNG filters 0..4)
    rows = []
    prev = bytearray(stride)
    idx = 0
    for _ in range(h):
        flt = decompressed[idx]
        idx += 1
        cur = bytearray(decompressed[idx:idx + stride])
        idx += stride
        if flt == 1:  # Sub
            for i in range(bpp, stride):
                cur[i] = (cur[i] + cur[i - bpp]) & 0xFF
        elif flt == 2:  # Up
            for i in range(stride):
                cur[i] = (cur[i] + prev[i]) & 0xFF
        elif flt == 3:  # Average
            for i in range(stride):
                a = cur[i - bpp] if i >= bpp else 0
                cur[i] = (cur[i] + ((a + prev[i]) >> 1)) & 0xFF
        elif flt == 4:  # Paeth
            for i in range(stride):
                a = cur[i - bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i - bpp] if i >= bpp else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                cur[i] = (cur[i] + pr) & 0xFF
        elif flt != 0:
            raise AssertionError(f"{path}: unsupported PNG filter {flt}")
        rows.append(bytes(cur))
        prev = cur

    # Sample grid of pixels across the window to measure visual richness & frame delta
    samples = []
    colors = set()
    step_y = max(1, h // 90)
    step_x = max(1, w // 120)
    for y in range(0, h, step_y):
        row = rows[y]
        for x in range(0, w, step_x):
            off = x * bpp
            px = (row[off], row[off + 1], row[off + 2])
            samples.append(px)
            colors.add(px)
    return w, h, colors, samples

w1, h1, c1, s1 = decode_png_info(p1)
w2, h2, c2, s2 = decode_png_info(p2)

assert (w1, h1) == (exp_w, exp_h), f"{label}: frame1 size {(w1, h1)} != {(exp_w, exp_h)}"
assert (w2, h2) == (exp_w, exp_h), f"{label}: frame2 size {(w2, h2)} != {(exp_w, exp_h)}"
assert len(c1) >= 12, f"{label}: frame1 too uniform ({len(c1)} unique colors — blank window?)"
assert len(c2) >= 12, f"{label}: frame2 too uniform ({len(c2)} unique colors — blank window?)"
diff_px = sum(1 for a, b in zip(s1, s2) if a != b)
assert diff_px >= 20, f"{label}: frame2 barely changed vs frame1 ({diff_px} sampled pixels changed)"

print(
    f"  [PASS] {label}: {w1}x{h1} verified (frame1={len(c1)} colors, frame2={len(c2)} colors, delta={diff_px} sampled px)"
)
PYEOF
}

run_scale_case() {
  local label="$1"
  local res="$2"
  local scale="$3"
  local exp_w="$4"
  local exp_h="$5"

  echo "[wayland-smoke] Running headless Wayland pass: ${label} (${res} @ scale ${scale}, zero X11)"
  local case_dir="${TMP_ROOT}/case-${label}"
  local xdg_dir="${case_dir}/xdg"
  local run_dir="${case_dir}/run"
  local data_dir="${case_dir}/data"
  local sway_cfg="${case_dir}/sway.conf"
  local sway_log="${case_dir}/sway.log"
  local vm_log="${case_dir}/mzd-vm.log"
  mkdir -p "${xdg_dir}" "${run_dir}" "${data_dir}"
  chmod 700 "${xdg_dir}"

  cat > "${sway_cfg}" <<EOF
xwayland disable
output HEADLESS-1 resolution ${res} scale ${scale}
default_border none
for_window [app_id=".*"] floating enable
EOF

  unset DISPLAY XAUTHORITY WAYLAND_DISPLAY SWAYSOCK || true
  export XDG_RUNTIME_DIR="${xdg_dir}"

  WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 \
    sway -c "${sway_cfg}" >"${sway_log}" 2>&1 &
  SWAY_PID=$!

  local wl_sock=""
  local sway_sock=""
  for _ in $(seq 1 100); do
    if ! kill -0 "${SWAY_PID}" 2>/dev/null; then
      echo "FAIL: headless sway exited prematurely (${label}). Log:" >&2
      cat "${sway_log}" >&2
      exit 1
    fi
    wl_sock="$(find "${xdg_dir}" -maxdepth 1 -type s -name 'wayland-*' ! -name '*.lock' -printf '%f\n' 2>/dev/null | head -n 1 || true)"
    sway_sock="$(find "${xdg_dir}" -maxdepth 1 -type s -name 'sway-ipc.*.sock' 2>/dev/null | head -n 1 || true)"
    if [[ -n "${wl_sock}" && -n "${sway_sock}" ]]; then
      break
    fi
    sleep 0.1
  done
  if [[ -z "${wl_sock}" || -z "${sway_sock}" ]]; then
    echo "FAIL: timed out waiting for headless sway Wayland/IPC sockets (${label})" >&2
    cat "${sway_log}" >&2
    exit 1
  fi
  export WAYLAND_DISPLAY="${wl_sock}"
  export SWAYSOCK="${sway_sock}"

  "${MZD_VM_BIN}" run \
    --run-dir "${run_dir}" \
    --data-dir "${data_dir}" \
    --guest-id hello-cmu \
    --gui \
    -- "${HELLO_CMU_BIN}" >"${vm_log}" 2>&1 &
  VM_PID=$!

  # Wait until Guest reports ready (`healthy` written by mzd-vm) AND sway sees the mapped window.
  local ready=0
  for _ in $(seq 1 120); do
    if ! kill -0 "${VM_PID}" 2>/dev/null; then
      echo "FAIL: mzd-vm --gui exited prematurely (${label}). Log:" >&2
      cat "${vm_log}" >&2
      exit 1
    fi
    if [[ -f "${run_dir}/healthy" ]] && swaymsg -t get_tree 2>/dev/null | grep -Eq '"app_id"|"name":.*"mzd-vm|Mazda'; then
      ready=1
      break
    fi
    sleep 0.1
  done
  if [[ "${ready}" -ne 1 ]]; then
    echo "FAIL: timed out waiting for mzd-vm --gui window + healthy (${label})" >&2
    cat "${vm_log}" >&2
    swaymsg -t get_tree >&2 || true
    exit 1
  fi

  # Let initial frames settle, capture Frame 1.
  sleep 0.5
  local shot1="${case_dir}/frame1.png"
  local shot2="${case_dir}/frame2.png"
  grim "${shot1}"

  # Exercise multi-frame rendering: cursor sweep across controls + live HAL/state transitions.
  swaymsg seat - cursor set 220 220 >/dev/null 2>&1 || true
  sleep 0.1
  swaymsg seat - cursor set 950 260 >/dev/null 2>&1 || true
  "${MZD_VM_BIN}" inject --run-dir "${run_dir}" tuner fm 107900 KEXP >/dev/null
  "${MZD_VM_BIN}" inject --run-dir "${run_dir}" dial volume 8 >/dev/null
  "${MZD_VM_BIN}" inject --run-dir "${run_dir}" night on 35 >/dev/null
  "${MZD_VM_BIN}" inject --run-dir "${run_dir}" reverse on sim >/dev/null
  sleep 0.5
  swaymsg seat - cursor set 980 420 >/dev/null 2>&1 || true
  sleep 0.2
  grim "${shot2}"

  verify_png_pair "${shot1}" "${shot2}" "${exp_w}" "${exp_h}" "${label}"

  # Clean teardown check: SIGTERM must exit cleanly (no SIGSEGV/SIGABRT/hang).
  kill -TERM "${VM_PID}"
  local vm_rc=0
  local exited=0
  for _ in $(seq 1 50); do
    if ! kill -0 "${VM_PID}" 2>/dev/null; then
      exited=1
      break
    fi
    sleep 0.1
  done
  if [[ "${exited}" -ne 1 ]]; then
    echo "FAIL: mzd-vm --gui hung on SIGTERM teardown (${label})" >&2
    cat "${vm_log}" >&2
    exit 1
  fi
  wait "${VM_PID}" || vm_rc=$?
  VM_PID=""
  # Acceptable clean exit codes on SIGTERM: 0 or 143 (128+15). Reject crashes (SIGSEGV=139, SIGABRT=134, etc.).
  if [[ "${vm_rc}" -ne 0 && "${vm_rc}" -ne 143 ]]; then
    echo "FAIL: mzd-vm --gui exited abnormally on teardown (rc=${vm_rc}, ${label}). Log:" >&2
    cat "${vm_log}" >&2
    exit 1
  fi
  echo "  [PASS] ${label}: clean Wayland teardown (rc=${vm_rc})"

  cleanup_case
}

run_scale_case "1x" "1280x720" "1" 1280 720
run_scale_case "2x-hidpi" "2560x1440" "2" 2560 1440

echo "WAYLAND GUI SMOKE PASSED: 1x + 2x HiDPI multi-frame rendering & zero-X11 verified."
