#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Greenlight OS — ARMv7 Vivante GC2000 (etnaviv + kmsro) Mesa GBM/EGL/GLES2 Userspace Stager
#
# Stages a minimal, stripped ARMv7 hard-float Mesa + libdrm runtime into a standalone
# overlay directory + `.cpio.gz` (and optional `.cpio.xz`) so the fast-boot initramfs
# stays slim while Kodo Obsidian gets hardware GLES2 on imx-drm KMS + etnaviv Vivante GC2000.
#
# Two supported sysroot profiles:
#   --profile bookworm   (DEFAULT — Debian Bookworm armhf production baseline)
#                        Cross-compiles lean upstream Mesa 24.0.9 inside `mazda-linux6-builder:latest`
#                        against Debian Bookworm armhf (`glibc 2.36`, `libdrm 2.4.114`) with
#                        `etnaviv,kmsro` Gallium DRI (`dri/etnaviv_dri.so` + `dri/imx-drm_dri.so`),
#                        GLES2-only (`-Dopengl=false`), zero `xmlconfig`/`libexpat.so.1`, and
#                        on-disk `etnaviv` shader cache (`-Dshader-cache=enabled`, SHA-1 build-id).
#   --profile trixie     (OPT-IN evergreen preview — Issue #34, Post-1.0!)
#                        Cross-compiles lean upstream Mesa 26.3.1 (or any `MESA_VER=25.*`/`26.*`)
#                        inside `debian:trixie-slim` against Debian Trixie (13) armhf (`glibc 2.41`,
#                        `libstdc++6 14.2`, `libdrm 2.4.124`), staging Mesa's direct-Gallium runtime
#                        (`libgallium-*.so`, `libEGL.so.1`, `libGLESv2.so.2`, `libgbm.so.1`,
#                        `gbm/dri_gbm.so`) with ZERO LLVM, ZERO Z3, ZERO ICU, ZERO expat,
#                        ZERO X11/Wayland, on-disk shader cache, and fail-closed `DT_NEEDED` +
#                        `VERNEED` (`GLIBC_*`/`GLIBCXX_*`) verification!
#
# Modes:
#   --mode lean          (DEFAULT) Cross-compiles minimal etnaviv+kmsro GBM/EGL/GLES2 runtime.
#   --mode bookworm-deb  Fast (~10s) zero-compile staging from Bookworm armhf .debs (~162 MiB bloat).
#   --mode trixie-deb    Fast (~15s) zero-compile staging from Trixie armhf .debs (bench comparison).
#
# Usage:
#   ./scripts/build-etnaviv-userspace.sh                                    # Default (Bookworm + Mesa 24.0.9 GLES2-only)
#   ./scripts/build-etnaviv-userspace.sh --profile trixie                   # Evergreen opt-in (Trixie + Mesa 26.3.1)
#   MESA_VER=25.0.7 ./scripts/build-etnaviv-userspace.sh --profile trixie   # Evergreen opt-in (Trixie + Mesa 25.0.7)
#
# All builds run cleanly inside Docker; host OS is untouched.

set -euo pipefail

PROFILE="${GREENLIGHT_SYSROOT_PROFILE:-bookworm}"
MODE="lean"
OUT_DIR=""
CPIO_OUT=""
DOCKER_IMAGE="${DOCKER_IMAGE:-}"
MESA_VER="${MESA_VER:-}"
MESA_TARBALL_URL="${MESA_TARBALL_URL:-}"
MESA_TARBALL_SHA256="${MESA_TARBALL_SHA256:-}"
JOBS="${JOBS:-}"
PRINT_CONFIG_ONLY=0

usage() {
  cat <<EOF
Usage: $(basename "$0") [OPTIONS]

Options:
  --profile bookworm|trixie          Target sysroot profile (default: bookworm)
  --mode lean|bookworm-deb|trixie-deb  Build/staging strategy (default: lean)
  --mesa-ver VER                     Override Mesa version (default: 24.0.9 for bookworm, 26.3.1 for trixie)
  --out DIR                          Staging overlay root directory
                                       (default: ./build/etnaviv-overlay-<mode> for bookworm,
                                                 ./build/etnaviv-overlay-trixie-<mode> for trixie)
  --cpio PATH                        Output .cpio.gz archive path
  --image IMAGE                      Docker builder image override
                                       (default: mazda-linux6-builder:latest for bookworm,
                                                 debian:trixie-slim for trixie)
  --jobs N                           Parallel build jobs inside Docker (default: nproc)
  --print-config                     Print resolved profile/version/image/paths and exit 0 (no Docker)
  -h, --help                         Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --profile)
      PROFILE="${2:?--profile requires bookworm or trixie}"
      shift 2
      ;;
    --mode)
      MODE="${2:?--mode requires lean, bookworm-deb, or trixie-deb}"
      shift 2
      ;;
    --mesa-ver)
      MESA_VER="${2:?--mesa-ver requires a version string}"
      shift 2
      ;;
    --out)
      OUT_DIR="${2:?--out requires a directory path}"
      shift 2
      ;;
    --cpio)
      CPIO_OUT="${2:?--cpio requires a file path}"
      shift 2
      ;;
    --image)
      DOCKER_IMAGE="${2:?--image requires a Docker image name}"
      shift 2
      ;;
    --jobs)
      JOBS="${2:?--jobs requires an integer}"
      shift 2
      ;;
    --print-config)
      PRINT_CONFIG_ONLY=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

case "$PROFILE" in
  bookworm|trixie) ;;
  *)
    echo "ERROR: unsupported --profile '$PROFILE' (expected 'bookworm' or 'trixie')" >&2
    exit 2
    ;;
esac

case "$MODE" in
  lean|bookworm-deb|trixie-deb) ;;
  *)
    echo "ERROR: unsupported --mode '$MODE' (expected 'lean', 'bookworm-deb', or 'trixie-deb')" >&2
    exit 2
    ;;
esac

if [ "$MODE" = "bookworm-deb" ] && [ "$PROFILE" != "bookworm" ]; then
  echo "ERROR: --mode bookworm-deb requires --profile bookworm" >&2
  exit 2
fi
if [ "$MODE" = "trixie-deb" ] && [ "$PROFILE" != "trixie" ]; then
  echo "ERROR: --mode trixie-deb requires --profile trixie" >&2
  exit 2
fi

if [ -n "$JOBS" ]; then
  case "$JOBS" in
    *[!0-9]*)
      echo "ERROR: --jobs must be a positive integer (got '$JOBS')" >&2
      exit 2
      ;;
  esac
  if [ "$JOBS" -le 0 ]; then
    echo "ERROR: --jobs must be > 0" >&2
    exit 2
  fi
fi

# Resolve profile-specific defaults
if [ "$PROFILE" = "bookworm" ]; then
  : "${DOCKER_IMAGE:=mazda-linux6-builder:latest}"
  : "${MESA_VER:=24.0.9}"
  if [ -z "$MESA_TARBALL_URL" ]; then
    MESA_TARBALL_URL="https://archive.mesa3d.org/mesa-${MESA_VER}.tar.xz"
    if [ "$MESA_VER" = "24.0.9" ] && [ -z "$MESA_TARBALL_SHA256" ]; then
      MESA_TARBALL_SHA256="51aa686ca4060e38711a9e8f60c8f1efaa516baf411946ed7f2c265cd582ca4c"
    fi
  fi
else
  : "${DOCKER_IMAGE:=debian:trixie-slim}"
  : "${MESA_VER:=26.3.1}"
  : "${MESA_TARBALL_URL:=https://archive.mesa3d.org/mesa-${MESA_VER}.tar.xz}"
fi

# Validate MESA_VER format (prevent injection into URLs/filenames)
case "$MESA_VER" in
  ''|*[!A-Za-z0-9._+-]*)
    echo "ERROR: invalid MESA_VER '$MESA_VER'" >&2
    exit 2
    ;;
esac

# Zero-Brick host path guard: strip trailing '/', refuse symlinks & protected system directories
check_safe_host_path() {
  local cand="$1" flag="$2" walk parent probe canon check
  case "$cand" in
    ".."|".."/*|*"/.."|*"/../"*)
      echo "ERROR: refusing parent traversal ('..') in ${flag}: $cand" >&2
      exit 1
      ;;
  esac
  while [ "$cand" != "/" ] && [ "${cand%/}" != "$cand" ]; do
    cand="${cand%/}"
  done
  if [ -L "$cand" ]; then
    echo "ERROR: refusing symlink ${flag}: $cand" >&2
    exit 1
  fi
  walk="$cand"
  while [ -n "$walk" ] && [ "$walk" != "/" ] && [ "$walk" != "." ]; do
    if [ "$walk" != "/tmp" ] && [ "$walk" != "/var" ] && [ -L "$walk" ]; then
      echo "ERROR: refusing symlink path component ($walk) for ${flag}: $cand" >&2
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
      /|/bin|/bin/*|/sbin|/sbin/*|/usr|/usr/*|/etc|/etc/*|/private/etc|/private/etc/*|/System|/System/*|/jci|/jci/*|/dev|/dev/*|/proc|/proc/*|/sys|/sys/*)
        echo "ERROR: refusing protected system directory ${flag}: $cand (resolved: $canon)" >&2
        exit 1
        ;;
    esac
  done
}

REPO_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
if [ -z "$OUT_DIR" ]; then
  if [ "$PROFILE" = "bookworm" ]; then
    OUT_DIR="$REPO_DIR/build/etnaviv-overlay-${MODE}"
  else
    OUT_DIR="$REPO_DIR/build/etnaviv-overlay-${PROFILE}-${MODE}"
  fi
fi
while [ "$OUT_DIR" != "/" ] && [ "${OUT_DIR%/}" != "$OUT_DIR" ]; do
  OUT_DIR="${OUT_DIR%/}"
done
check_safe_host_path "$OUT_DIR" "--out"

if [ -z "$CPIO_OUT" ]; then
  if [ "$PROFILE" = "bookworm" ]; then
    CPIO_OUT="$(dirname "$OUT_DIR")/greenlight-etnaviv-overlay-${MODE}.cpio.gz"
  else
    CPIO_OUT="$(dirname "$OUT_DIR")/greenlight-etnaviv-overlay-${PROFILE}-${MODE}.cpio.gz"
  fi
fi
check_safe_host_path "$CPIO_OUT" "--cpio"
if [ -L "${CPIO_OUT%.gz}.xz" ]; then
  echo "ERROR: refusing pre-existing symlink at ${CPIO_OUT%.gz}.xz" >&2
  exit 1
fi

if [ "$PRINT_CONFIG_ONLY" -eq 1 ]; then
  echo "PROFILE=${PROFILE}"
  echo "MODE=${MODE}"
  echo "MESA_VER=${MESA_VER}"
  echo "MESA_TARBALL_URL=${MESA_TARBALL_URL}"
  echo "DOCKER_IMAGE=${DOCKER_IMAGE}"
  echo "OUT_DIR=${OUT_DIR}"
  echo "CPIO_OUT=${CPIO_OUT}"
  exit 0
fi

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd -- "$OUT_DIR" && pwd -P)"
mkdir -p "$(dirname "$CPIO_OUT")"
CPIO_DIR="$(cd -- "$(dirname "$CPIO_OUT")" && pwd -P)"
CPIO_NAME="$(basename "$CPIO_OUT")"

echo "=== Greenlight Etnaviv ARMv7 Userspace Stager ==="
echo "  profile   : ${PROFILE}"
echo "  mode      : ${MODE}"
echo "  mesa_ver  : ${MESA_VER}"
echo "  image     : ${DOCKER_IMAGE}"
echo "  overlay   : ${OUT_DIR}"
echo "  cpio.gz   : ${CPIO_DIR}/${CPIO_NAME}"

# Base runtime libraries guaranteed present in initramfs + greenlight-overlay.cpio.gz
# (never duplicated; libdrm.so.2 and libz.so.1 ARE staged so the etnaviv overlay is
# self-contained; libexpat.so.1 is NOT required when xmlconfig=disabled + expat=disabled!).
BASE_ROOTFS_LIBS="ld-linux-armhf.so.3 libc.so.6 libm.so.6 libdl.so.2 libpthread.so.0 librt.so.1 libgcc_s.so.1 libstdc++.so.6"

if [ "$MODE" = "lean" ] && [ "$PROFILE" = "bookworm" ]; then
  docker run --rm \
    -v "${OUT_DIR}:/out" \
    -v "${CPIO_DIR}:/cpio_out" \
    -e MESA_VER="${MESA_VER}" \
    -e MESA_TARBALL_URL="${MESA_TARBALL_URL}" \
    -e MESA_TARBALL_SHA256="${MESA_TARBALL_SHA256}" \
    -e CPIO_NAME="${CPIO_NAME}" \
    -e JOBS="${JOBS}" \
    -e BASE_ROOTFS_LIBS="${BASE_ROOTFS_LIBS}" \
    "${DOCKER_IMAGE}" bash -euo pipefail -c '
export DEBIAN_FRONTEND=noninteractive
NPROC="${JOBS:-$(nproc)}"

echo "[1/4] Installing Meson cross-build prerequisites + Bookworm armhf libdrm-dev/zlib (NO expat)..."
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
  ca-certificates curl xz-utils \
  meson ninja-build python3-mako python3-yaml pkg-config \
  gcc-arm-linux-gnueabihf g++-arm-linux-gnueabihf \
  libdrm-dev:armhf libdrm2:armhf zlib1g-dev:armhf >/dev/null

echo "[2/4] Downloading Mesa ${MESA_VER} source tarball..."
mkdir -p /tmp/mesa-src /tmp/mesa-build /tmp/mesa-install
curl -fsSL --proto "=https,http" --proto-redir "=https,http" "${MESA_TARBALL_URL}" -o /tmp/mesa.tar
if [ -n "${MESA_TARBALL_SHA256}" ]; then
  printf "%s  /tmp/mesa.tar\n" "${MESA_TARBALL_SHA256}" | sha256sum -c -
fi
tar -xf /tmp/mesa.tar -C /tmp/mesa-src --strip-components=1

cat > /usr/local/bin/armhf-pkg-config << "PKGEOF"
#!/bin/sh
export PKG_CONFIG_LIBDIR=/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig
export PKG_CONFIG_PATH=
exec /usr/bin/pkg-config "$@"
PKGEOF
chmod +x /usr/local/bin/armhf-pkg-config

cat > /tmp/armhf-cross.ini << "CROSS"
[binaries]
c = '\''arm-linux-gnueabihf-gcc'\''
cpp = '\''arm-linux-gnueabihf-g++'\''
ar = '\''arm-linux-gnueabihf-ar'\''
strip = '\''arm-linux-gnueabihf-strip'\''
pkgconfig = '\''/usr/local/bin/armhf-pkg-config'\''
pkg-config = '\''/usr/local/bin/armhf-pkg-config'\''

[properties]
needs_exe_wrapper = true
pkg_config_libdir = '\''/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig'\''

[built-in options]
c_args = ['\''-mcpu=cortex-a9'\'', '\''-mfpu=neon'\'', '\''-mfloat-abi=hard'\'', '\''-Os'\'', '\''-ffunction-sections'\'', '\''-fdata-sections'\'', '\''-fmerge-all-constants'\'']
cpp_args = ['\''-mcpu=cortex-a9'\'', '\''-mfpu=neon'\'', '\''-mfloat-abi=hard'\'', '\''-Os'\'', '\''-ffunction-sections'\'', '\''-fdata-sections'\'', '\''-fmerge-all-constants'\'', '\''-fno-exceptions'\'', '\''-fno-rtti'\'']
c_link_args = ['\''-Wl,--gc-sections'\'', '\''-Wl,--build-id=sha1'\'']
cpp_link_args = ['\''-Wl,--gc-sections'\'', '\''-Wl,--build-id=sha1'\'']

[host_machine]
system = '\''linux'\''
cpu_family = '\''arm'\''
cpu = '\''armv7l'\''
endian = '\''little'\''
CROSS

echo "[3/4] Cross-compiling lean Mesa ${MESA_VER} (etnaviv + kmsro, GLES2-only, ZERO expat/LLVM/X11/Wayland, shader-cache=enabled)..."
MESON_EXTRA_OPTS=()
OPT_FILE="/tmp/mesa-src/meson.options"
[ -f "$OPT_FILE" ] || OPT_FILE="/tmp/mesa-src/meson_options.txt"
grep -Fq "'\''xmlconfig'\''" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dxmlconfig=disabled")
grep -Fq "'\''expat'\''" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dexpat=disabled")
grep -Fq "'\''gallium-rusticl'\''" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dgallium-rusticl=false")
grep -Fq "'\''video-codecs'\''" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dvideo-codecs=")

PKG_CONFIG_LIBDIR=/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig \
meson setup /tmp/mesa-build /tmp/mesa-src \
  --cross-file /tmp/armhf-cross.ini \
  --prefix=/usr \
  --libdir=lib/arm-linux-gnueabihf \
  --buildtype=minsize \
  -Dstrip=true \
  -Dplatforms= \
  -Degl-native-platform=drm \
  -Dgallium-drivers=etnaviv,kmsro \
  -Dvulkan-drivers= \
  -Dglx=disabled \
  -Dopengl=false \
  -Dgles1=disabled \
  -Dgles2=enabled \
  -Degl=enabled \
  -Dgbm=enabled \
  -Dglvnd=false \
  -Dshared-glapi=enabled \
  -Dllvm=disabled \
  -Dshared-llvm=disabled \
  -Ddraw-use-llvm=false \
  -Dlibunwind=disabled \
  -Dlmsensors=disabled \
  -Dzstd=disabled \
  -Dshader-cache=enabled \
  -Dgallium-vdpau=disabled \
  -Dgallium-va=disabled \
  -Dgallium-omx=disabled \
  -Dgallium-xa=disabled \
  -Dgallium-nine=false \
  -Dgallium-opencl=disabled \
  -Dosmesa=false \
  -Dperfetto=false \
  -Dvalgrind=disabled \
  -Dbuild-tests=false \
  "${MESON_EXTRA_OPTS[@]}"

ninja -C /tmp/mesa-build -j"${NPROC}"
DESTDIR=/tmp/mesa-install ninja -C /tmp/mesa-build install >/dev/null

echo "[4/4] Staging minimal stripped runtime overlay + verifying ELF DT_NEEDED, SHA-1 build-id & zero-expat closure..."
rm -rf /out/*
mkdir -p /out/usr/lib/arm-linux-gnueabihf/dri /out/usr/share/greenlight

# Stage libdrm.so.2 + libz.so.1 (zlib used by Mesa on-disk shader cache) from Bookworm armhf — NO libexpat.so.1!
for sys_so in libdrm.so.2 libz.so.1; do
  found=""
  for d in /usr/lib/arm-linux-gnueabihf /lib/arm-linux-gnueabihf; do
    if [ -e "${d}/${sys_so}" ]; then
      found="${d}/${sys_so}"
      break
    fi
  done
  if [ -z "$found" ]; then
    echo "ERROR: expected armhf runtime library missing: ${sys_so}" >&2
    exit 1
  fi
  cp -L "$found" "/out/usr/lib/arm-linux-gnueabihf/${sys_so}"
  arm-linux-gnueabihf-strip --strip-unneeded "/out/usr/lib/arm-linux-gnueabihf/${sys_so}" 2>/dev/null || true
done

# Stage lean Mesa GBM / EGL / GLES2 / glapi libraries (resolving versioned SONAME targets)
for so in libgbm.so.1 libEGL.so.1 libGLESv2.so.2 libglapi.so.0; do
  src="/tmp/mesa-install/usr/lib/arm-linux-gnueabihf/${so}"
  if [ ! -e "$src" ]; then
    echo "ERROR: expected Mesa library missing: $src" >&2
    exit 1
  fi
  cp -L "$src" "/out/usr/lib/arm-linux-gnueabihf/${so}"
  arm-linux-gnueabihf-strip --strip-unneeded "/out/usr/lib/arm-linux-gnueabihf/${so}" 2>/dev/null || true
done

# Stage DRI driver with preserved hardlink between etnaviv_dri.so and imx-drm_dri.so (kmsro!)
DRI_SRC="/tmp/mesa-install/usr/lib/arm-linux-gnueabihf/dri"
if [ ! -e "${DRI_SRC}/etnaviv_dri.so" ] || [ ! -e "${DRI_SRC}/imx-drm_dri.so" ]; then
  echo "ERROR: missing etnaviv_dri.so or imx-drm_dri.so in ${DRI_SRC}" >&2
  ls -la "${DRI_SRC}" >&2 || true
  exit 1
fi
cp -L "${DRI_SRC}/etnaviv_dri.so" /out/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so
arm-linux-gnueabihf-strip --strip-unneeded /out/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so 2>/dev/null || true
ln -f /out/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so /out/usr/lib/arm-linux-gnueabihf/dri/imx-drm_dri.so
chmod 755 /out/usr/lib/arm-linux-gnueabihf/*.so* /out/usr/lib/arm-linux-gnueabihf/dri/*.so

cat > /out/usr/share/greenlight/mesa-profile.txt << MEOF
profile=bookworm
mesa_ver=${MESA_VER}
layout=dri-megadriver
opengl=false
xmlconfig=disabled
shader_cache=enabled
MEOF

# Verify 20-byte GNU SHA-1 build-id (required by etnaviv_disk_cache.c build_id_length == 20)
if ! arm-linux-gnueabihf-readelf -n /out/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so | grep -Eq "0x00000014[[:space:]]+NT_GNU_BUILD_ID"; then
  echo "FAIL: missing 20-byte SHA-1 NT_GNU_BUILD_ID on etnaviv_dri.so (required by etnaviv disk shader cache)!" >&2
  exit 1
fi

# Verify ELF closure and guarantee zero expat / LLVM / Z3 / ICU / X11 / Wayland bloat!
python3 - << "PYEOF"
import os, subprocess

base_ok = set(os.environ["BASE_ROOTFS_LIBS"].split())
staged_files = []
inodes = {}
for root, _, files in os.walk("/out/usr/lib/arm-linux-gnueabihf"):
    for f in sorted(files):
        p = os.path.join(root, f)
        st = os.stat(p)
        dup = st.st_ino in inodes
        inodes.setdefault(st.st_ino, []).append(os.path.relpath(p, "/out"))
        staged_files.append((os.path.relpath(p, "/out"), p, st.st_size, dup))

staged_sonames = {os.path.basename(p) for _, p, _, _ in staged_files}
forbidden = ("libLLVM", "libz3", "libicu", "libxml2", "libexpat", "libxcb", "libX11", "libwayland", "libsensors")

print("=== Lean Etnaviv+kmsro Overlay Footprint (Bookworm / Mesa " + os.environ["MESA_VER"] + " GLES2-only) ===")
total_bytes = 0
missing = set()
for rel, p, sz, dup in staged_files:
    note = " (hardlink)" if dup else ""
    if not dup:
        total_bytes += sz
    print(f"  {rel:52s} {sz/1024:8.1f} KiB{note}")
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-d", p], text=True)
    for line in out.splitlines():
        if "(NEEDED)" in line and "[" in line:
            dep = line.split("[")[1].split("]")[0]
            if any(dep.startswith(bad) for bad in forbidden):
                raise SystemExit(f"FAIL: forbidden dependency {dep} in {rel}!")
            if dep not in staged_sonames and dep not in base_ok:
                missing.add((rel, dep))

print(f"TOTAL UNIQUE UNCOMPRESSED: {total_bytes/1024/1024:.2f} MiB ({total_bytes} bytes)")
if missing:
    print("WARNING: unresolved non-base DT_NEEDED:", sorted(missing))
    raise SystemExit(1)
print("CLOSURE CHECK: 100% SATISFIED (ZERO expat / LLVM / Z3 / ICU / X11 / Wayland deps, SHA-1 build-id OK!)")
PYEOF

(cd /out && find . -mindepth 1 -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9 > "/cpio_out/${CPIO_NAME}")
ls -lh "/cpio_out/${CPIO_NAME}"
'

elif [ "$MODE" = "lean" ] && [ "$PROFILE" = "trixie" ]; then
  docker run --rm \
    -v "${OUT_DIR}:/out" \
    -v "${CPIO_DIR}:/cpio_out" \
    -e MESA_VER="${MESA_VER}" \
    -e MESA_TARBALL_URL="${MESA_TARBALL_URL}" \
    -e MESA_TARBALL_SHA256="${MESA_TARBALL_SHA256}" \
    -e CPIO_NAME="${CPIO_NAME}" \
    -e JOBS="${JOBS}" \
    -e BASE_ROOTFS_LIBS="${BASE_ROOTFS_LIBS}" \
    "${DOCKER_IMAGE}" bash -euo pipefail -c '
export DEBIAN_FRONTEND=noninteractive
NPROC="${JOBS:-$(nproc)}"

echo "[1/4] Installing Meson cross-build prerequisites + Debian Trixie (13) armhf libdrm-dev/zlib (NO expat)..."
dpkg --add-architecture armhf
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
  ca-certificates curl xz-utils cpp cpio gzip \
  meson ninja-build python3-mako python3-yaml python3-pycparser pkg-config bison flex \
  gcc-arm-linux-gnueabihf g++-arm-linux-gnueabihf binutils-arm-linux-gnueabihf \
  libc6:armhf libstdc++6:armhf libgcc-s1:armhf \
  libdrm-dev:armhf libdrm2:armhf zlib1g-dev:armhf >/dev/null

echo "[2/4] Downloading Mesa ${MESA_VER} source tarball (${MESA_TARBALL_URL})..."
mkdir -p /tmp/mesa-src /tmp/mesa-build /tmp/mesa-install
curl -fsSL --proto "=https,http" --proto-redir "=https,http" "${MESA_TARBALL_URL}" -o /tmp/mesa.tar
if [ -n "${MESA_TARBALL_SHA256}" ]; then
  printf "%s  /tmp/mesa.tar\n" "${MESA_TARBALL_SHA256}" | sha256sum -c -
fi
tar -xf /tmp/mesa.tar -C /tmp/mesa-src --strip-components=1

cat > /usr/local/bin/armhf-pkg-config << "PKGEOF"
#!/bin/sh
export PKG_CONFIG_LIBDIR=/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig
export PKG_CONFIG_PATH=
exec /usr/bin/pkg-config "$@"
PKGEOF
chmod +x /usr/local/bin/armhf-pkg-config

cat > /tmp/armhf-cross.ini << "CROSS"
[binaries]
c = '\''arm-linux-gnueabihf-gcc'\''
cpp = '\''arm-linux-gnueabihf-g++'\''
ar = '\''arm-linux-gnueabihf-ar'\''
nm = '\''arm-linux-gnueabihf-nm'\''
strip = '\''arm-linux-gnueabihf-strip'\''
pkgconfig = '\''/usr/local/bin/armhf-pkg-config'\''
pkg-config = '\''/usr/local/bin/armhf-pkg-config'\''

[properties]
needs_exe_wrapper = true
pkg_config_libdir = '\''/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig'\''

[built-in options]
c_args = ['\''-mcpu=cortex-a9'\'', '\''-mfpu=neon'\'', '\''-mfloat-abi=hard'\'', '\''-Os'\'', '\''-ffunction-sections'\'', '\''-fdata-sections'\'', '\''-fmerge-all-constants'\'']
cpp_args = ['\''-mcpu=cortex-a9'\'', '\''-mfpu=neon'\'', '\''-mfloat-abi=hard'\'', '\''-Os'\'', '\''-ffunction-sections'\'', '\''-fdata-sections'\'', '\''-fmerge-all-constants'\'', '\''-fno-exceptions'\'', '\''-fno-rtti'\'']
c_link_args = ['\''-Wl,--gc-sections'\'', '\''-Wl,--build-id=sha1'\'']
cpp_link_args = ['\''-Wl,--gc-sections'\'', '\''-Wl,--build-id=sha1'\'']

[host_machine]
system = '\''linux'\''
cpu_family = '\''arm'\''
cpu = '\''armv7l'\''
endian = '\''little'\''
CROSS

echo "[3/4] Cross-compiling lean Mesa ${MESA_VER} on Debian Trixie (etnaviv + auto-kmsro, GLES2-only, ZERO LLVM/X11/Wayland)..."
# Support both Mesa 25.x (meson_options.txt) and Mesa 26.x (meson.options) option sets cleanly!
MESON_EXTRA_OPTS=()
OPT_FILE="/tmp/mesa-src/meson.options"
[ -f "$OPT_FILE" ] || OPT_FILE="/tmp/mesa-src/meson_options.txt"
grep -Fq "'\''gallium-vdpau'\''" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dgallium-vdpau=disabled")
grep -Fq "'\''gallium-xa'\''" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dgallium-xa=disabled")
grep -Fq "'\''gallium-nine'\''" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dgallium-nine=false")
grep -Fq "'\''gallium-opencl'\''" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dgallium-opencl=disabled")
grep -Fq "'\''xmlconfig'\''" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dxmlconfig=disabled")
grep -Fq "'\''expat'\''" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dexpat=disabled")

PKG_CONFIG_LIBDIR=/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig \
meson setup /tmp/mesa-build /tmp/mesa-src \
  --cross-file /tmp/armhf-cross.ini \
  --prefix=/usr \
  --libdir=lib/arm-linux-gnueabihf \
  --buildtype=minsize \
  -Dstrip=true \
  -Dplatforms= \
  -Dgallium-drivers=etnaviv \
  -Dvulkan-drivers= \
  -Dglx=disabled \
  -Dopengl=false \
  -Dgles1=disabled \
  -Dgles2=enabled \
  -Degl=enabled \
  -Dgbm=enabled \
  -Dglvnd=disabled \
  -Dllvm=disabled \
  -Dshared-llvm=disabled \
  -Dlibunwind=disabled \
  -Dlmsensors=disabled \
  -Dzstd=disabled \
  -Dshader-cache=enabled \
  -Dgallium-va=disabled \
  -Dvideo-codecs= \
  -Dvalgrind=disabled \
  -Dbuild-tests=false \
  "${MESON_EXTRA_OPTS[@]}"

ninja -C /tmp/mesa-build -j"${NPROC}"
DESTDIR=/tmp/mesa-install ninja -C /tmp/mesa-build install >/dev/null

echo "[4/4] Staging minimal stripped Trixie Mesa ${MESA_VER} overlay + verifying DT_NEEDED & VERNEED closure..."
rm -rf /out/*
mkdir -p /out/usr/lib/arm-linux-gnueabihf/gbm /out/usr/share/greenlight /out/usr/share/drirc.d

# Stage libdrm.so.2 + libz.so.1 from Trixie armhf (NO libexpat.so.1 with xmlconfig=disabled)
for sys_so in libdrm.so.2 libz.so.1; do
  found=""
  for d in /usr/lib/arm-linux-gnueabihf /lib/arm-linux-gnueabihf; do
    if [ -e "${d}/${sys_so}" ]; then
      found="${d}/${sys_so}"
      break
    fi
  done
  if [ -z "$found" ]; then
    echo "ERROR: expected Trixie armhf runtime library missing: ${sys_so}" >&2
    exit 1
  fi
  cp -L "$found" "/out/usr/lib/arm-linux-gnueabihf/${sys_so}"
  arm-linux-gnueabihf-strip --strip-unneeded "/out/usr/lib/arm-linux-gnueabihf/${sys_so}" 2>/dev/null || true
done

# Stage Mesa 25/26 direct-Gallium libraries (libgallium-*.so, libgbm.so.1, libEGL.so.1, libGLESv2.so.2, gbm/dri_gbm.so)
GALLIUM_SO=$(find /tmp/mesa-install/usr/lib/arm-linux-gnueabihf -maxdepth 1 -type f -name "libgallium-*.so" | head -n 1)
if [ -z "$GALLIUM_SO" ] || [ ! -f "$GALLIUM_SO" ]; then
  echo "ERROR: missing libgallium-*.so in /tmp/mesa-install/usr/lib/arm-linux-gnueabihf" >&2
  find /tmp/mesa-install/usr/lib/arm-linux-gnueabihf -maxdepth 2 -ls >&2
  exit 1
fi
GALLIUM_NAME="$(basename "$GALLIUM_SO")"
cp -L "$GALLIUM_SO" "/out/usr/lib/arm-linux-gnueabihf/${GALLIUM_NAME}"
arm-linux-gnueabihf-strip --strip-unneeded "/out/usr/lib/arm-linux-gnueabihf/${GALLIUM_NAME}" 2>/dev/null || true

for so in libgbm.so.1 libEGL.so.1 libGLESv2.so.2; do
  src="/tmp/mesa-install/usr/lib/arm-linux-gnueabihf/${so}"
  if [ ! -e "$src" ]; then
    echo "ERROR: expected Mesa library missing: $src" >&2
    exit 1
  fi
  cp -L "$src" "/out/usr/lib/arm-linux-gnueabihf/${so}"
  arm-linux-gnueabihf-strip --strip-unneeded "/out/usr/lib/arm-linux-gnueabihf/${so}" 2>/dev/null || true
done

# Mesa 25/26 GBM backend module (dlopened by libgbm.so.1 at runtime)
if [ -e /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/gbm/dri_gbm.so ]; then
  cp -L /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/gbm/dri_gbm.so /out/usr/lib/arm-linux-gnueabihf/gbm/dri_gbm.so
  arm-linux-gnueabihf-strip --strip-unneeded /out/usr/lib/arm-linux-gnueabihf/gbm/dri_gbm.so 2>/dev/null || true
else
  echo "ERROR: missing Mesa 25/26 GBM backend gbm/dri_gbm.so!" >&2
  exit 1
fi

# Mesa 25.0 may also emit dri/libdril_dri.so + dri/etnaviv_dri.so / imx-drm_dri.so; stage with hardlinks if present
if [ -d /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/dri ]; then
  mkdir -p /out/usr/lib/arm-linux-gnueabihf/dri
  if [ -e /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/dri/libdril_dri.so ]; then
    cp -L /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/dri/libdril_dri.so /out/usr/lib/arm-linux-gnueabihf/dri/libdril_dri.so
    arm-linux-gnueabihf-strip --strip-unneeded /out/usr/lib/arm-linux-gnueabihf/dri/libdril_dri.so 2>/dev/null || true
    ln -f /out/usr/lib/arm-linux-gnueabihf/dri/libdril_dri.so /out/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so
    ln -f /out/usr/lib/arm-linux-gnueabihf/dri/libdril_dri.so /out/usr/lib/arm-linux-gnueabihf/dri/imx-drm_dri.so
  fi
fi

# Also stage optional libglapi.so.0 if built (e.g. Mesa 25.0.x)
if [ -e /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/libglapi.so.0 ]; then
  cp -L /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/libglapi.so.0 /out/usr/lib/arm-linux-gnueabihf/libglapi.so.0
  arm-linux-gnueabihf-strip --strip-unneeded /out/usr/lib/arm-linux-gnueabihf/libglapi.so.0 2>/dev/null || true
fi

if [ -f /tmp/mesa-install/usr/share/drirc.d/00-mesa-defaults.conf ]; then
  cp -f /tmp/mesa-install/usr/share/drirc.d/00-mesa-defaults.conf /out/usr/share/drirc.d/00-mesa-defaults.conf
fi
chmod 755 /out/usr/lib/arm-linux-gnueabihf/*.so* /out/usr/lib/arm-linux-gnueabihf/gbm/*.so
[ -d /out/usr/lib/arm-linux-gnueabihf/dri ] && chmod 755 /out/usr/lib/arm-linux-gnueabihf/dri/*.so 2>/dev/null || true

# Verify 20-byte GNU SHA-1 build-id on libgallium-*.so (required by etnaviv disk shader cache)
if ! arm-linux-gnueabihf-readelf -n "/out/usr/lib/arm-linux-gnueabihf/${GALLIUM_NAME}" | grep -Eq "0x00000014[[:space:]]+NT_GNU_BUILD_ID"; then
  echo "FAIL: missing 20-byte SHA-1 NT_GNU_BUILD_ID on ${GALLIUM_NAME}!" >&2
  exit 1
fi

# Verify DT_NEEDED closure, zero bloat, etnaviv+imx-drm driver presence, AND VERNEED vs Trixie VERDEF!
python3 - "$GALLIUM_NAME" << "PYEOF"
import os, re, subprocess, sys

gallium_name = sys.argv[1]
base_ok = set(os.environ["BASE_ROOTFS_LIBS"].split())
staged_files = []
inodes = {}
for root, _, files in os.walk("/out/usr/lib/arm-linux-gnueabihf"):
    for f in sorted(files):
        p = os.path.join(root, f)
        st = os.stat(p)
        dup = st.st_ino in inodes
        inodes.setdefault(st.st_ino, []).append(os.path.relpath(p, "/out"))
        staged_files.append((os.path.relpath(p, "/out"), p, st.st_size, dup))

staged_sonames = {os.path.basename(p) for _, p, _, _ in staged_files}
forbidden = ("libLLVM", "libz3", "libicu", "libxml2", "libexpat", "libxcb", "libX11", "libwayland", "libsensors")

# Collect exported VERDEF version tags from Trixie armhf base runtime libraries
trixie_verdef = {}
for lib in ("libc.so.6", "libm.so.6", "libstdc++.so.6", "libgcc_s.so.1", "ld-linux-armhf.so.3"):
    p = f"/usr/lib/arm-linux-gnueabihf/{lib}"
    if not os.path.exists(p):
        p = f"/lib/arm-linux-gnueabihf/{lib}"
    if not os.path.exists(p):
        continue
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", p], text=True)
    in_def = False
    defs = set()
    for line in out.splitlines():
        if "Version definition section" in line:
            in_def = True
            continue
        if "Version needs section" in line or "Version symbols section" in line:
            in_def = False
            continue
        if in_def:
            m = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
            if m:
                defs.add(m.group(1))
    trixie_verdef[lib] = defs

def check_verneed(path):
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", path], text=True)
    in_need = False
    cur_file = None
    max_versions = {}
    unresolved = []
    for line in out.splitlines():
        if "Version needs section" in line:
            in_need = True
            continue
        if "Version definition section" in line or "Version symbols section" in line:
            in_need = False
            continue
        if not in_need:
            continue
        fm = re.search(r"File:\s+(\S+)", line)
        if fm:
            cur_file = fm.group(1)
            continue
        nm = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
        if nm and cur_file:
            ver = nm.group(1)
            max_versions.setdefault(cur_file, set()).add(ver)
            if cur_file in trixie_verdef and ver not in trixie_verdef[cur_file]:
                unresolved.append((cur_file, ver))
    return max_versions, unresolved

# Verify etnaviv + generic kmsro drivers are actually compiled into libgallium-*.so!
gallium_path = f"/out/usr/lib/arm-linux-gnueabihf/{gallium_name}"
gallium_bytes = open(gallium_path, "rb").read()
for marker in (b"etnaviv", b"kmsro"):
    if marker not in gallium_bytes:
        raise SystemExit(f"FAIL: required driver string {marker!r} missing from {gallium_name}!")

print("=== Lean Etnaviv+kmsro Overlay Footprint (Debian Trixie / Mesa " + os.environ["MESA_VER"] + ") ===")
total_bytes = 0
missing = set()
all_verneed = {}
ver_errors = []
for rel, p, sz, dup in staged_files:
    note = " (hardlink)" if dup else ""
    if not dup:
        total_bytes += sz
    print(f"  {rel:52s} {sz/1024:8.1f} KiB{note}")
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-d", p], text=True)
    for line in out.splitlines():
        if "(NEEDED)" in line and "[" in line:
            dep = line.split("[")[1].split("]")[0]
            if any(dep.startswith(bad) for bad in forbidden):
                raise SystemExit(f"FAIL: forbidden dependency {dep} in {rel}!")
            if dep not in staged_sonames and dep not in base_ok:
                missing.add((rel, dep))
    vn, unres = check_verneed(p)
    for k, vs in vn.items():
        all_verneed.setdefault(k, set()).update(vs)
    for lib, ver in unres:
        ver_errors.append((rel, lib, ver))

def ver_key(v):
    return [int(x) if x.isdigit() else x for x in re.split(r"([0-9]+)", v)]

max_glibc = max((v for v in all_verneed.get("libc.so.6", set()) if re.fullmatch(r"GLIBC_[0-9]+(\.[0-9]+)*", v)), key=ver_key, default="none")
max_glibcxx = max((v for v in all_verneed.get("libstdc++.so.6", set()) if re.fullmatch(r"GLIBCXX_[0-9]+(\.[0-9]+)*", v)), key=ver_key, default="none")
print(f"TOTAL UNIQUE UNCOMPRESSED: {total_bytes/1024/1024:.2f} MiB ({total_bytes} bytes)")
print(f"REQUIRED ABI FLOOR:        libc={max_glibc}, libstdc++={max_glibcxx}")
print("DRIVER SYMBOLS:            etnaviv + kmsro (renderonly) VERIFIED inside " + gallium_name)
if missing:
    print("FAIL: unresolved non-base DT_NEEDED:", sorted(missing))
    raise SystemExit(1)
if ver_errors:
    print("FAIL: unresolved VERNEED against Trixie armhf base libs:", sorted(ver_errors))
    raise SystemExit(1)
print("CLOSURE CHECK: 100% SATISFIED (DT_NEEDED + VERNEED PASS, ZERO LLVM/Z3/ICU/X11/Wayland!)")

mesa_ver = os.environ["MESA_VER"]
with open("/out/usr/share/greenlight/mesa-profile.txt", "w") as f:
    f.write("profile=trixie\n")
    f.write(f"mesa_ver={mesa_ver}\n")
    f.write("layout=direct-gallium\n")
    f.write(f"gallium_so={gallium_name}\n")
    f.write(f"uncompressed_bytes={total_bytes}\n")
    f.write(f"min_glibc={max_glibc}\n")
    f.write(f"min_glibcxx={max_glibcxx}\n")
    f.write("shader_cache=enabled\n")
PYEOF

(cd /out && find . -mindepth 1 -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9 > "/cpio_out/${CPIO_NAME}")
XZ_NAME="${CPIO_NAME%.gz}.xz"
(cd /out && find . -mindepth 1 -print0 | cpio --null -o --format=newc 2>/dev/null | xz --arm --lzma2=preset=9e --check=crc32 > "/cpio_out/${XZ_NAME}")
ls -lh "/cpio_out/${CPIO_NAME}" "/cpio_out/${XZ_NAME}"
'

elif [ "$MODE" = "trixie-deb" ]; then
  echo "WARNING: --mode trixie-deb stages Debian Trixie's full megadriver .debs (includes LLVM)."
  echo "         Use --profile trixie --mode lean for production CMU builds!"
  docker run --rm \
    -v "${OUT_DIR}:/out" \
    -v "${CPIO_DIR}:/cpio_out" \
    -e CPIO_NAME="${CPIO_NAME}" \
    -e BASE_ROOTFS_LIBS="${BASE_ROOTFS_LIBS}" \
    "${DOCKER_IMAGE}" bash -euo pipefail -c '
export DEBIAN_FRONTEND=noninteractive
dpkg --add-architecture armhf
apt-get update -qq
apt-get install -y -qq --no-install-recommends python3 binutils-arm-linux-gnueabihf cpio gzip >/dev/null
mkdir -p /tmp/debs /tmp/root
cd /tmp/debs
apt-get download \
  libdrm2:armhf libgbm1:armhf libegl1:armhf libegl-mesa0:armhf libglvnd0:armhf \
  libgles2:armhf mesa-libgallium:armhf libgl1-mesa-dri:armhf libexpat1:armhf zlib1g:armhf >/dev/null
for deb in *.deb; do dpkg-deb -x "$deb" /tmp/root; done
rm -rf /out/*
mkdir -p /out/usr/lib/arm-linux-gnueabihf /out/usr/share/greenlight
cp -a /tmp/root/usr/lib/arm-linux-gnueabihf/. /out/usr/lib/arm-linux-gnueabihf/
printf "profile=trixie\nmesa_ver=debian-trixie-deb\nlayout=trixie-deb\nshader_cache=enabled\n" > /out/usr/share/greenlight/mesa-profile.txt
(cd /out && find . -mindepth 1 -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9 > "/cpio_out/${CPIO_NAME}")
ls -lh "/cpio_out/${CPIO_NAME}"
'

else
  echo "WARNING: --mode bookworm-deb stages Debian Bookworm'\''s 42-driver Gallium megadriver"
  echo "         (~162 MiB uncompressed / ~60 MiB .cpio.gz due to libLLVM-15 + libz3 + libicudata)."
  echo "         Use --mode lean for production CMU builds!"

  docker run --rm \
    -v "${OUT_DIR}:/out" \
    -v "${CPIO_DIR}:/cpio_out" \
    -e CPIO_NAME="${CPIO_NAME}" \
    -e BASE_ROOTFS_LIBS="${BASE_ROOTFS_LIBS}" \
    "${DOCKER_IMAGE}" bash -euo pipefail -c '
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
mkdir -p /tmp/debs /tmp/root
cd /tmp/debs

apt-get download \
  libdrm2:armhf libdrm-amdgpu1:armhf libdrm-nouveau2:armhf libdrm-radeon1:armhf libdrm-etnaviv1:armhf \
  libgbm1:armhf libegl1:armhf libegl-mesa0:armhf libglvnd0:armhf \
  libgles2:armhf libglapi-mesa:armhf libgl1-mesa-dri:armhf \
  libwayland-server0:armhf libwayland-client0:armhf libxcb1:armhf libxcb-dri3-0:armhf \
  libxcb-present0:armhf libxcb-sync1:armhf libxcb-xfixes0:armhf libxcb-randr0:armhf \
  libxshmfence1:armhf libx11-xcb1:armhf libx11-6:armhf libxau6:armhf libxdmcp6:armhf \
  libxfixes3:armhf libxcb-dri2-0:armhf libxcb-shm0:armhf libsensors5:armhf \
  libllvm15:armhf libz3-4:armhf libedit2:armhf libbsd0:armhf libmd0:armhf \
  libxml2:armhf libicu72:armhf libatomic1:armhf \
  zlib1g:armhf libzstd1:armhf libexpat1:armhf libelf1:armhf libffi8:armhf libtinfo6:armhf liblzma5:armhf >/dev/null

for deb in *.deb; do
  dpkg-deb -x "$deb" /tmp/root
done

rm -rf /out/*
mkdir -p /out/usr/lib/arm-linux-gnueabihf/dri /out/usr/share/glvnd/egl_vendor.d /out/usr/share/drirc.d
cp -f /tmp/root/usr/share/glvnd/egl_vendor.d/50_mesa.json /out/usr/share/glvnd/egl_vendor.d/50_mesa.json
[ -f /tmp/root/usr/share/drirc.d/00-mesa-defaults.conf ] && \
  cp -f /tmp/root/usr/share/drirc.d/00-mesa-defaults.conf /out/usr/share/drirc.d/00-mesa-defaults.conf

python3 - << "PYEOF"
import os, shutil, subprocess

root = "/tmp/root"
base_ok = set(os.environ["BASE_ROOTFS_LIBS"].split())
search_dirs = [os.path.join(root, "usr/lib/arm-linux-gnueabihf"), os.path.join(root, "lib/arm-linux-gnueabihf")]
seeds = [
    ("libdrm.so.2", "usr/lib/arm-linux-gnueabihf/libdrm.so.2"),
    ("libgbm.so.1", "usr/lib/arm-linux-gnueabihf/libgbm.so.1"),
    ("libEGL.so.1", "usr/lib/arm-linux-gnueabihf/libEGL.so.1"),
    ("libEGL_mesa.so.0", "usr/lib/arm-linux-gnueabihf/libEGL_mesa.so.0"),
    ("libGLESv2.so.2", "usr/lib/arm-linux-gnueabihf/libGLESv2.so.2"),
    ("libglapi.so.0", "usr/lib/arm-linux-gnueabihf/libglapi.so.0"),
    ("dri/etnaviv_dri.so", "usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so"),
    ("dri/imx-drm_dri.so", "usr/lib/arm-linux-gnueabihf/dri/imx-drm_dri.so"),
]

def needed(p):
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-d", p], text=True, stderr=subprocess.DEVNULL)
    return [line.split("[")[1].split("]")[0] for line in out.splitlines() if "(NEEDED)" in line and "[" in line]

seen, inodes, missing = set(), {}, set()
queue = [(name, os.path.join(root, rel)) for name, rel in seeds]
total_bytes = 0
unique_count = 0

while queue:
    name, path = queue.pop(0)
    if name in seen:
        continue
    seen.add(name)
    real = os.path.realpath(path)
    st = os.stat(real)
    dst = os.path.join("/out/usr/lib/arm-linux-gnueabihf", name)
    if st.st_ino in inodes:
        os.link(inodes[st.st_ino], dst)
    else:
        shutil.copy2(real, dst)
        os.chmod(dst, 0o755)
        inodes[st.st_ino] = dst
        total_bytes += st.st_size
        unique_count += 1
    for dep in needed(real):
        if dep in seen or dep in base_ok:
            continue
        found = next((os.path.join(d, dep) for d in search_dirs if os.path.exists(os.path.join(d, dep)) or os.path.islink(os.path.join(d, dep))), None)
        if found:
            queue.append((dep, found))
        else:
            missing.add(dep)

print(f"Bookworm .deb overlay: {unique_count} unique ELF libs, {total_bytes/1024/1024:.2f} MiB uncompressed, missing={sorted(missing)}")
if missing:
    raise SystemExit(1)
PYEOF

(cd /out && find . -mindepth 1 -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9 > "/cpio_out/${CPIO_NAME}")
ls -lh "/cpio_out/${CPIO_NAME}"
'
fi

echo "=== DONE: staged overlay at ${OUT_DIR} and archive at ${CPIO_DIR}/${CPIO_NAME} ==="
