#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Reproducible Debian Bookworm (12) ARMv7 (`armhf`) Sysroot & Public Firmware Builder (#17)
#
# Builds a clean, zero-sudo Debian 12 Bookworm `armhf` userspace sysroot + BusyBox base initramfs
# + public Debian `non-free-firmware` / `wireless-regdb` runtime files consumed by
# `bsp/scripts/build-base-image.sh`:
#   - `<out>/arm-tools/rootfs/`  (glibc 2.36, libstdc++6, alsa-utils, v4l-utils, iw, dbus, bluez, hostapd)
#   - `<out>/initramfs.cpio.gz`  (deterministic `busybox-static:armhf` base CPIO)
#   - `<out>/wl128x-fw5/wl128x-fw-5-sr.bin`                 (Debian `firmware-ti-connectivity`)
#   - `<out>/cmu-bins/lib/firmware/ti-connectivity/{wl1271,wl128x}-nvs.bin` (Debian test NVS)
#   - `<out>/sdma-imx6q.bin`                                (Debian `firmware-misc-nonfree`)
#   - `<out>/regulatory.db` + `<out>/regulatory.db.p7s`     (Debian `wireless-regdb`)
#
# Optional proprietary runtime blobs (`TI128x_INIT.bts` + `vpu_fw_imx6q_311.bin`) are NEVER committed
# to git; supply them via `--blobs-dir <DIR>` (or repo secrets in `.github/workflows/release.yml`).
#
# Usage:
#   ./bsp/scripts/build-bookworm-sysroot.sh --out ./work/sysroot [--blobs-dir /path/to/fw]

set -euo pipefail

REPO_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
OUT_DIR="$REPO_DIR/work/sysroot"
DOCKER_IMAGE="${DOCKER_IMAGE:-debian:bookworm-slim}"
BLOBS_DIR=""
PRINT_CONFIG_ONLY=0

usage() {
  cat <<EOF
Usage: $(basename "$0") [OPTIONS]

Options:
  --out DIR        Destination sysroot directory (default: ./work/sysroot)
  --image IMAGE    Debian Bookworm Docker image (default: debian:bookworm-slim)
  --blobs-dir DIR  Optional TI128x_INIT.bts and board-calibrated wl128x-nvs.bin
                   (otherwise use the generic Debian WL128x NVS for testing)
  --print-config   Print resolved configuration without running Docker
  -h, --help       Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --out)
      OUT_DIR="${2:?--out requires a directory path}"
      shift 2
      ;;
    --image)
      DOCKER_IMAGE="${2:?--image requires a Docker image name}"
      shift 2
      ;;
    --blobs-dir)
      BLOBS_DIR="${2:?--blobs-dir requires a directory path}"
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

while [ "$OUT_DIR" != "/" ] && [ "${OUT_DIR%/}" != "$OUT_DIR" ]; do
  OUT_DIR="${OUT_DIR%/}"
done
check_safe_host_path "$OUT_DIR" "--out"
for p in "$OUT_DIR/arm-tools" "$OUT_DIR/arm-tools/rootfs" "$OUT_DIR/arm-tools/rootfs.tmp"; do
  if [ -L "$p" ]; then
    echo "ERROR: refusing pre-existing symlink at $p" >&2
    exit 1
  fi
done

if [ "$PRINT_CONFIG_ONLY" -eq 1 ]; then
  echo "SUITE=bookworm"
  echo "ARCH=armhf"
  echo "DOCKER_IMAGE=${DOCKER_IMAGE}"
  echo "OUT_DIR=${OUT_DIR}"
  echo "ROOTFS_DIR=${OUT_DIR}/arm-tools/rootfs"
  exit 0
fi

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd -- "$OUT_DIR" && pwd -P)"

echo "=== mzd-kit Debian Bookworm (12) ARMv7 Sysroot & Public Firmware Builder ==="
echo "  image  : ${DOCKER_IMAGE}"
echo "  out    : ${OUT_DIR}"

docker run --rm \
  -v "${OUT_DIR}:/out" \
  -e HOST_UID="$(id -u)" \
  -e HOST_GID="$(id -g)" \
  "${DOCKER_IMAGE}" bash -euo pipefail -c '
export DEBIAN_FRONTEND=noninteractive
export TZ=UTC LC_ALL=C SOURCE_DATE_EPOCH=0

# Enable Debian Bookworm non-free-firmware + armhf architecture for public runtime firmware & libs
if [ -f /etc/apt/sources.list.d/debian.sources ]; then
  sed -i "s/^Components: main$/Components: main non-free-firmware non-free/" /etc/apt/sources.list.d/debian.sources
elif [ -f /etc/apt/sources.list ]; then
  sed -i "s/ main$/ main non-free-firmware non-free/" /etc/apt/sources.list
fi
dpkg --add-architecture armhf
apt-get update -qq
apt-get install -y -qq --no-install-recommends python3 binutils-arm-linux-gnueabihf cpio gzip >/dev/null

SEED_PKGS=(
  libc6:armhf
  libstdc++6:armhf
  libgcc-s1:armhf
  libdrm2:armhf
  libexpat1:armhf
  zlib1g:armhf
  bluez:armhf
  dbus-daemon:armhf
  dbus-system-bus-common
  dbus-session-bus-common
  hostapd:armhf
  wpasupplicant:armhf
  iw:armhf
  alsa-utils:armhf
  libasound2-data
  v4l-utils:armhf
)

echo "[1/4] Resolving Debian Bookworm (12) armhf transitive runtime package closure..."
python3 - "${SEED_PKGS[@]}" << "PYEOF" > /tmp/pkg-list.txt
import subprocess, sys

seeds = list(sys.argv[1:])
skip_prefixes = (
    "debconf", "dpkg", "perl", "init-system-helpers", "sysvinit", "systemd",
    "udev", "kmod", "adduser", "passwd", "base-passwd", "media-types",
    "ca-certificates", "sensible-utils", "whiptail", "dialog", "lsof",
    "procps", "psmisc", "netbase", "lsb-base",
)
seen = set()
queue = list(seeds)
resolved = []

while queue:
    pkg = queue.pop(0)
    if pkg in seen:
        continue
    seen.add(pkg)
    base = pkg.split(":")[0]
    if any(base == s or base.startswith(s + "-") for s in skip_prefixes) and pkg not in seeds:
        continue
    cand = subprocess.run(["apt-cache", "policy", pkg], capture_output=True, text=True)
    if "Candidate: (none)" in cand.stdout or "Candidate:" not in cand.stdout:
        if pkg.endswith(":armhf"):
            alt = base
            cand2 = subprocess.run(["apt-cache", "policy", alt], capture_output=True, text=True)
            if "Candidate:" in cand2.stdout and "Candidate: (none)" not in cand2.stdout:
                pkg = alt
            else:
                continue
        else:
            continue
    resolved.append(pkg)
    out = subprocess.run(
        ["apt-cache", "depends", "--no-recommends", "--no-suggests",
         "--no-conflicts", "--no-breaks", "--no-replaces", "--no-enhances", pkg],
        capture_output=True, text=True,
    )
    for line in out.stdout.splitlines():
        line = line.strip()
        if line.startswith(("Depends:", "PreDepends:")):
            dep = line.split(":", 1)[1].strip()
            if dep.startswith("<") and dep.endswith(">"):
                dep_name = dep[1:-1].split()[0].split(":")[0]
            else:
                dep_name = dep.split()[0]
                if ":" not in dep_name:
                    dep_name = dep_name + ":armhf"
            if dep_name and dep_name not in seen:
                queue.append(dep_name)

for p in sorted(set(resolved)):
    print(p)
PYEOF

echo "[2/4] Downloading & extracting $(wc -l < /tmp/pkg-list.txt | tr -d " ") Bookworm armhf .deb packages..."
mkdir -p /tmp/debs /tmp/stage-root
cd /tmp/debs
xargs -r apt-get download < /tmp/pkg-list.txt >/dev/null
for deb in *.deb; do
  dpkg-deb -x "$deb" /tmp/stage-root
done

# Ensure /lib/arm-linux-gnueabihf exists (UsrMerge-safe mirror if needed)
if [ -d /tmp/stage-root/usr/lib/arm-linux-gnueabihf ] && [ ! -e /tmp/stage-root/lib/arm-linux-gnueabihf ]; then
  mkdir -p /tmp/stage-root/lib
  ln -s ../usr/lib/arm-linux-gnueabihf /tmp/stage-root/lib/arm-linux-gnueabihf
fi
# Normalize Debian Bookworm sbin/bin placement so build-base-image.sh finds usr/bin/iw consistently
if [ ! -e /tmp/stage-root/usr/bin/iw ]; then
  for iw_cand in /tmp/stage-root/sbin/iw /tmp/stage-root/usr/sbin/iw /tmp/stage-root/bin/iw; do
    if [ -f "$iw_cand" ]; then
      mkdir -p /tmp/stage-root/usr/bin
      cp -f "$iw_cand" /tmp/stage-root/usr/bin/iw
      chmod 755 /tmp/stage-root/usr/bin/iw
      break
    fi
  done
fi
if [ ! -e /tmp/stage-root/usr/sbin/wpa_supplicant ] && [ -f /tmp/stage-root/sbin/wpa_supplicant ]; then
  mkdir -p /tmp/stage-root/usr/sbin
  cp -f /tmp/stage-root/sbin/wpa_supplicant /tmp/stage-root/usr/sbin/wpa_supplicant
  chmod 755 /tmp/stage-root/usr/sbin/wpa_supplicant
fi

echo "[3/4] Building deterministic BusyBox armhf initramfs.cpio.gz & staging public Debian firmware..."
mkdir -p /tmp/bb-debs /tmp/bb-extract /tmp/bb-stage/bin
cd /tmp/bb-debs
apt-get download -qq busybox-static:armhf >/dev/null
for deb in *.deb; do
  dpkg-deb -x "$deb" /tmp/bb-extract
done
BB_BIN=""
for bb_cand in /tmp/bb-extract/bin/busybox /tmp/bb-extract/usr/bin/busybox; do
  if [ -f "$bb_cand" ] && [ ! -L "$bb_cand" ]; then
    BB_BIN="$bb_cand"
    break
  fi
done
if [ -z "$BB_BIN" ]; then
  echo "FAIL: busybox binary missing from busybox-static:armhf (checked /bin/busybox and /usr/bin/busybox)" >&2
  exit 1
fi
python3 - "$BB_BIN" << "BB_ELF_PYEOF"
import os, struct, sys

path = sys.argv[1]
if os.path.islink(path) or not os.path.isfile(path):
    raise SystemExit(f"FAIL: {path} is not a regular non-symlink file")
data = open(path, "rb").read()
if len(data) < 100 * 1024:
    raise SystemExit(f"FAIL: {path} is too small ({len(data)} bytes < 102400) — not a static BusyBox ELF")
if len(data) < 52 or data[0:4] != b"\x7fELF":
    raise SystemExit(f"FAIL: {path} is not an ELF binary (magic={data[0:4]!r})")
ei_class, ei_data = data[4], data[5]
e_machine = struct.unpack_from("<H", data, 18)[0]
if ei_class != 1 or ei_data != 1 or e_machine != 40:
    raise SystemExit(
        f"FAIL: {path} must be 32-bit LE ARM ELF (got EI_CLASS={ei_class}, EI_DATA={ei_data}, e_machine={e_machine})"
    )
e_phoff = struct.unpack_from("<I", data, 28)[0]
e_phentsize, e_phnum = struct.unpack_from("<HH", data, 42)
if e_phnum == 0 or e_phentsize < 32 or e_phoff + e_phnum * e_phentsize > len(data):
    raise SystemExit(
        f"FAIL: {path} has invalid ELF32 program header table (phoff={e_phoff}, phentsize={e_phentsize}, phnum={e_phnum})"
    )
for i in range(e_phnum):
    p_type = struct.unpack_from("<I", data, e_phoff + i * e_phentsize)[0]
    if p_type == 3:  # PT_INTERP
        raise SystemExit(f"FAIL: {path} contains PT_INTERP (must be statically linked busybox-static:armhf)")
req_applets = ("ash", "switch_root", "sha256sum")
missing = [app for app in req_applets if (b"\x00" + app.encode("ascii") + b"\x00") not in data]
if missing:
    missing_csv = ", ".join(missing)
    raise SystemExit(f"FAIL: {path} missing required BusyBox applets: {missing_csv}")
applets_csv = ",".join(req_applets)
print(f"OK: verified static ARMv7 BusyBox ELF ({path}, {len(data)} bytes, applets={applets_csv})")
BB_ELF_PYEOF
cp -f "$BB_BIN" /tmp/bb-stage/bin/busybox
chmod 755 /tmp/bb-stage/bin/busybox
(
  cd /tmp/bb-stage
  LC_ALL=C find . -print0 | LC_ALL=C sort -z | cpio --null --reproducible -R 0:0 -o -H newc 2>/dev/null \
    | gzip -n -9 -c > /out/initramfs.cpio.gz
)

mkdir -p /tmp/fw-debs /tmp/fw-extract /out/wl128x-fw5 /out/cmu-bins/lib/firmware/ti-connectivity
cd /tmp/fw-debs
apt-get download -qq firmware-ti-connectivity firmware-misc-nonfree wireless-regdb >/dev/null
for deb in *.deb; do
  dpkg-deb -x "$deb" /tmp/fw-extract
done
cp -f /tmp/fw-extract/lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin /out/wl128x-fw5/wl128x-fw-5-sr.bin
# Debian wl1271-nvs.bin resolves to the WL127x layout. WL1285 needs its own NVS.
for nvs in wl1271-nvs.bin wl128x-nvs.bin; do
  cp --remove-destination -L "/tmp/fw-extract/lib/firmware/ti-connectivity/$nvs" "/out/cmu-bins/lib/firmware/ti-connectivity/$nvs"
done
cp -f /tmp/fw-extract/lib/firmware/imx/sdma/sdma-imx6q.bin /out/sdma-imx6q.bin
if [ -f /tmp/fw-extract/lib/firmware/regulatory.db-upstream ]; then
  cp -f /tmp/fw-extract/lib/firmware/regulatory.db-upstream /out/regulatory.db
  cp -f /tmp/fw-extract/lib/firmware/regulatory.db.p7s-upstream /out/regulatory.db.p7s
else
  cp -f /tmp/fw-extract/lib/firmware/regulatory.db /out/regulatory.db
  cp -f /tmp/fw-extract/lib/firmware/regulatory.db.p7s /out/regulatory.db.p7s
fi

echo "[4/4] Verifying fail-closed DT_NEEDED + VERNEED closure across all CMU runtime binaries..."
python3 - << "PYEOF"
import os, re, subprocess

root = "/tmp/stage-root"
req_bins = [
    "usr/bin/amixer",
    "usr/bin/aplay",
    "usr/bin/bluetoothctl",
    "usr/bin/media-ctl",
    "usr/bin/v4l2-ctl",
    "usr/bin/dbus-daemon",
    "usr/bin/iw",
    "usr/sbin/hostapd",
    "usr/sbin/wpa_supplicant",
    "usr/libexec/bluetooth/bluetoothd",
]
req_config_groups = [
    ("usr/share/dbus-1/system.conf", "etc/dbus-1/system.conf"),
    ("etc/dbus-1/system.d/bluetooth.conf", "usr/share/dbus-1/system.d/bluetooth.conf"),
    ("usr/share/alsa/alsa.conf",),
]
for group in req_config_groups:
    if not any(os.path.isfile(os.path.join(root, rel)) for rel in group):
        raise SystemExit(f"FAIL: required Bookworm runtime config missing (tried {group})")

search_dirs = [
    os.path.join(root, "usr/lib/arm-linux-gnueabihf"),
    os.path.join(root, "lib/arm-linux-gnueabihf"),
]
resolved_bins = []
for rel in req_bins:
    cands = [rel]
    if rel.startswith("usr/"):
        cands.append(rel[4:])
    found = next((os.path.join(root, c) for c in cands if os.path.isfile(os.path.join(root, c))), None)
    if not found:
        raise SystemExit(f"FAIL: required Bookworm armhf binary missing: {rel}")
    resolved_bins.append(found)

def resolve_lib(name):
    for d in search_dirs:
        p = os.path.join(d, name)
        if os.path.lexists(p):
            seen_s = set()
            cur = p
            while os.path.islink(cur):
                if cur in seen_s:
                    return None
                seen_s.add(cur)
                tgt = os.readlink(cur)
                if os.path.isabs(tgt):
                    cur = os.path.join(root, tgt.lstrip("/"))
                else:
                    cur = os.path.normpath(os.path.join(os.path.dirname(cur), tgt))
            if os.path.isfile(cur):
                return cur
    return None

def needed_and_verneed(elf_path):
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-dV", elf_path], text=True, stderr=subprocess.DEVNULL)
    needed = re.findall(r"\(NEEDED\)\s+Shared library:\s+\[([^\]]+)\]", out)
    vers = set()
    in_vn = False
    for line in out.splitlines():
        if "Version needs section" in line:
            in_vn = True
        elif "Version definition section" in line or "Version symbols section" in line:
            in_vn = False
        elif in_vn:
            m = re.search(r"Name:\s+(\S+)", line)
            if m and m.group(1).startswith(("GLIBC_", "GLIBCXX_")):
                vers.add(m.group(1))
    return needed, vers

def verdefs(lib_path):
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-V", lib_path], text=True, stderr=subprocess.DEVNULL)
    defs = set()
    in_vd = False
    for line in out.splitlines():
        if "Version definition section" in line:
            in_vd = True
        elif "Version needs section" in line or "Version symbols section" in line:
            in_vd = False
        elif in_vd:
            m = re.search(r"Name:\s+(\S+)", line)
            if m and m.group(1).startswith(("GLIBC_", "GLIBCXX_")):
                defs.add(m.group(1))
    return defs

libc_path = resolve_lib("libc.so.6")
libstdcxx_path = resolve_lib("libstdc++.so.6")
if not libc_path or not libstdcxx_path:
    raise SystemExit("FAIL: missing libc.so.6 or libstdc++.so.6 in Bookworm armhf sysroot!")
avail_vers = verdefs(libc_path) | verdefs(libstdcxx_path)

visited = set()
queue = list(resolved_bins)
missing_libs = []
missing_vers = []
while queue:
    cur = queue.pop(0)
    if cur in visited:
        continue
    visited.add(cur)
    needed, req_v = needed_and_verneed(cur)
    for v in sorted(req_v):
        if v not in avail_vers:
            missing_vers.append((os.path.relpath(cur, root), v))
    for lib in needed:
        if lib.startswith("ld-linux"):
            continue
        lp = resolve_lib(lib)
        if not lp:
            missing_libs.append((os.path.relpath(cur, root), lib))
        elif lp not in visited:
            queue.append(lp)

if missing_libs:
    raise SystemExit(f"FAIL: unresolved DT_NEEDED libs in Bookworm sysroot: {missing_libs[:10]}")
if missing_vers:
    raise SystemExit(f"FAIL: unresolved GLIBC/GLIBCXX VERNEED symbols: {missing_vers[:10]}")
print(f"BOOKWORM_SYSROOT_CLOSURE_OK: {len(resolved_bins)} bins, {len(visited)} ELFs verified")
PYEOF

mkdir -p /tmp/stage-root/etc
printf "suite=bookworm\narch=armhf\n" > /tmp/stage-root/etc/greenlight-sysroot-profile

mkdir -p /out/arm-tools
rm -rf /out/arm-tools/rootfs.tmp
mv /tmp/stage-root /out/arm-tools/rootfs.tmp
rm -rf /out/arm-tools/rootfs
mv /out/arm-tools/rootfs.tmp /out/arm-tools/rootfs

chown -R "${HOST_UID}:${HOST_GID}" \
  /out/arm-tools \
  /out/initramfs.cpio.gz \
  /out/wl128x-fw5 \
  /out/cmu-bins \
  /out/sdma-imx6q.bin \
  /out/regulatory.db \
  /out/regulatory.db.p7s
'

if [ -n "$BLOBS_DIR" ]; then
  nvs="$BLOBS_DIR/wl128x-nvs.bin"
  if [ -e "$nvs" ] || [ -L "$nvs" ]; then
    if [ ! -f "$nvs" ] || [ -L "$nvs" ] || [ "$(wc -c < "$nvs")" -ne 1113 ]; then
      echo "ERROR: expected a regular 1113-byte WL128x NVS at $nvs" >&2
      exit 1
    fi
    cp -f "$nvs" "$OUT_DIR/cmu-bins/lib/firmware/ti-connectivity/wl128x-nvs.bin"
    echo "Staged wl128x-nvs.bin from --blobs-dir"
  fi
  if [ -f "$BLOBS_DIR/TI128x_INIT.bts" ] && [ ! -L "$BLOBS_DIR/TI128x_INIT.bts" ]; then
    cp -f "$BLOBS_DIR/TI128x_INIT.bts" "$OUT_DIR/cmu-bins/lib/firmware/TI128x_INIT.bts"
    echo "Staged TI128x_INIT.bts from --blobs-dir"
  fi
fi

echo "BOOKWORM_SYSROOT_READY: ${OUT_DIR}"
