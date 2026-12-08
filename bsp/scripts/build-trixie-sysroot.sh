#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Greenlight OS — Reproducible Debian Trixie (13) ARMv7 (`armhf`) Sysroot Builder (#34)
#
# Builds a clean, minimal, zero-sudo Debian Trixie (13) `armhf` userspace sysroot
# (`<out>/arm-tools/rootfs`) containing the evergreen CMU runtime stack:
#   - glibc 2.41 (`libc6:armhf`) + GCC 14 `libstdc++6:armhf` + `libgcc-s1:armhf`
#   - BlueZ 5.82 (`bluez:armhf`) + D-Bus (`dbus-daemon:armhf`)
#   - `hostapd:armhf` + `wpasupplicant:armhf` + `iw:armhf`
#   - `alsa-utils:armhf` (amixer/aplay) + `v4l-utils:armhf` (media-ctl/v4l2-ctl)
#   - Full transitive `armhf` runtime library closure (including Debian Trixie `t64` ABI libs!)
#
# Runs 100% unprivileged inside `debian:trixie-slim` Docker via `apt-get download` + `dpkg-deb -x`
# (no `sudo`, no `qemu-user-static`, works identically on Apple Silicon macOS & Linux hosts).
# Verifies fail-closed ELF `DT_NEEDED` AND `VERNEED` (`GLIBC_*`/`GLIBCXX_*`) symbol-version
# closure across every staged runtime binary before publishing!
#
# Usage:
#   ./scripts/build-trixie-sysroot.sh --out ./work/sysroot-trixie

set -euo pipefail

REPO_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
OUT_DIR="$REPO_DIR/work/sysroot-trixie"
DOCKER_IMAGE="${DOCKER_IMAGE:-debian:trixie-slim}"
PRINT_CONFIG_ONLY=0

usage() {
  cat <<EOF
Usage: $(basename "$0") [OPTIONS]

Options:
  --out DIR        Destination sysroot root (populates <DIR>/arm-tools/rootfs)
                   (default: ./work/sysroot-trixie)
  --image IMAGE    Debian Trixie Docker image (default: debian:trixie-slim)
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
  echo "SUITE=trixie"
  echo "ARCH=armhf"
  echo "DOCKER_IMAGE=${DOCKER_IMAGE}"
  echo "OUT_DIR=${OUT_DIR}"
  echo "ROOTFS_DIR=${OUT_DIR}/arm-tools/rootfs"
  exit 0
fi

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd -- "$OUT_DIR" && pwd -P)"

echo "=== Greenlight OS Debian Trixie (13) ARMv7 Sysroot Builder ==="
echo "  image  : ${DOCKER_IMAGE}"
echo "  out    : ${OUT_DIR}/arm-tools/rootfs"

docker run --rm \
  -v "${OUT_DIR}:/out" \
  "${DOCKER_IMAGE}" bash -euo pipefail -c '
export DEBIAN_FRONTEND=noninteractive
dpkg --add-architecture armhf
apt-get update -qq
apt-get install -y -qq --no-install-recommends python3 binutils-arm-linux-gnueabihf >/dev/null

# Top-level Greenlight CMU runtime packages (Debian Trixie 13 armhf)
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

echo "[1/3] Resolving Debian Trixie (13) armhf transitive runtime package closure..."
python3 - "${SEED_PKGS[@]}" << "PYEOF" > /tmp/pkg-list.txt
import subprocess, sys

seeds = list(sys.argv[1:])
# Resolve transitive PreDepends + Depends for armhf (filtering non-runtime / docs / init scripts)
skip_prefixes = ("debconf", "dpkg", "perl", "init-system-helpers", "sysvinit", "systemd", "udev", "kmod", "adduser", "passwd", "base-passwd", "media-types", "ca-certificates", "sensible-utils", "whiptail", "dialog", "lsof", "procps", "psmisc", "netbase", "lsb-base")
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
    # Verify candidate exists for armhf (or Architecture: all)
    cand = subprocess.run(["apt-cache", "policy", pkg], capture_output=True, text=True)
    if "Candidate: (none)" in cand.stdout or "Candidate:" not in cand.stdout:
        # Try arch-all fallback without :armhf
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
    out = subprocess.run(["apt-cache", "depends", "--no-recommends", "--no-suggests", "--no-conflicts", "--no-breaks", "--no-replaces", "--no-enhances", pkg], capture_output=True, text=True)
    for line in out.stdout.splitlines():
        line = line.strip()
        if line.startswith(("Depends:", "PreDepends:")):
            dep = line.split(":", 1)[1].strip()
            if dep.startswith("<") and dep.endswith(">"):
                # Debian prints Architecture:all dependencies of :armhf packages as `<pkg:armhf>`
                # (e.g. `<libasound2-data:armhf>`, `<dbus-session-bus-common:armhf>`).
                # Strip angle brackets & `:armhf` and enqueue the arch-all name; pure virtual
                # packages naturally drop out at the `apt-cache policy` Candidate check.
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

echo "[2/3] Downloading & extracting $(wc -l < /tmp/pkg-list.txt | tr -d " ") Trixie armhf .deb packages..."
mkdir -p /tmp/debs /tmp/stage-root
cd /tmp/debs
xargs -r apt-get download < /tmp/pkg-list.txt >/dev/null
for deb in *.deb; do
  dpkg-deb -x "$deb" /tmp/stage-root
done

# Ensure UsrMerge compatibility: provide /lib/arm-linux-gnueabihf mirror symlink if only /usr/lib exists
if [ -d /tmp/stage-root/usr/lib/arm-linux-gnueabihf ] && [ ! -e /tmp/stage-root/lib/arm-linux-gnueabihf ]; then
  mkdir -p /tmp/stage-root/lib
  ln -s ../usr/lib/arm-linux-gnueabihf /tmp/stage-root/lib/arm-linux-gnueabihf
fi

echo "[3/3] Verifying fail-closed DT_NEEDED + VERNEED closure across all CMU runtime binaries..."
python3 - << "PYEOF"
import os, re, subprocess

root = "/tmp/stage-root"
req_bins = [
    "usr/bin/amixer",
    "usr/bin/aplay",
    "usr/bin/bluetoothctl",
    "usr/bin/btmgmt",
    "usr/bin/btattach",
    "usr/bin/media-ctl",
    "usr/bin/v4l2-ctl",
    "usr/bin/dbus-daemon",
    "usr/bin/iw",
    "usr/sbin/hostapd",
    "usr/sbin/wpa_supplicant",
    "usr/libexec/bluetooth/bluetoothd",
]

req_configs = [
    "usr/share/dbus-1/system.conf",
    "usr/share/dbus-1/system.d/bluetooth.conf",
    "usr/share/alsa/alsa.conf",
]
for rel in req_configs:
    p = os.path.join(root, rel)
    if not os.path.isfile(p):
        raise SystemExit(f"FAIL: required Trixie runtime config missing: {rel}")

search_dirs = [
    os.path.join(root, "usr/lib/arm-linux-gnueabihf"),
    os.path.join(root, "lib/arm-linux-gnueabihf"),
]

# Handle Debian UsrMerge where tools may install under /usr/bin, /usr/sbin, /bin, or /sbin
resolved_bins = []
for rel in req_bins:
    base = os.path.basename(rel)
    cands = [
        os.path.join(root, rel),
        os.path.join(root, rel.replace("usr/", "", 1)),
        os.path.join(root, "usr/sbin", base),
        os.path.join(root, "usr/bin", base),
        os.path.join(root, "sbin", base),
        os.path.join(root, "bin", base),
    ]
    p = next((c for c in cands if os.path.exists(c)), None)
    if p is None:
        raise SystemExit(f"FAIL: required Trixie CMU binary missing: {rel}")
    # Ensure canonical path exists at root/rel for build-cmu-image.sh
    canon = os.path.join(root, rel)
    if p != canon and not os.path.exists(canon):
        os.makedirs(os.path.dirname(canon), exist_ok=True)
        os.symlink(os.path.relpath(p, os.path.dirname(canon)), canon)
    resolved_bins.append((rel, p))

def get_needed(path):
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-d", path], text=True, stderr=subprocess.DEVNULL)
    return [line.split("[")[1].split("]")[0] for line in out.splitlines() if "(NEEDED)" in line and "[" in line]

root_real = os.path.realpath(root)

def resolve_lib(name):
    for d in search_dirs:
        cand = os.path.join(d, name)
        if os.path.exists(cand) or os.path.islink(cand):
            # Resolve symlink staying strictly confined inside root_real!
            cur = cand
            for _ in range(16):
                if not os.path.islink(cur):
                    real_cur = os.path.realpath(cur)
                    if real_cur == root_real or real_cur.startswith(root_real + os.sep):
                        return cur if os.path.isfile(cur) else None
                    return None
                tgt = os.readlink(cur)
                cur = os.path.normpath(os.path.join(root, tgt.lstrip("/"))) if tgt.startswith("/") else os.path.normpath(os.path.join(os.path.dirname(cur), tgt))
    return None

def get_verdef(path):
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", path], text=True)
    in_def, defs = False, set()
    for line in out.splitlines():
        if "Version definition section" in line: in_def = True; continue
        if "Version needs section" in line or "Version symbols section" in line: in_def = False; continue
        if in_def:
            m = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
            if m: defs.add(m.group(1))
    return defs

def get_verneed(path):
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", path], text=True)
    in_need, cur_file, reqs = False, None, []
    for line in out.splitlines():
        if "Version needs section" in line: in_need = True; continue
        if "Version definition section" in line or "Version symbols section" in line: in_need = False; continue
        if not in_need: continue
        fm = re.search(r"File:\s+(\S+)", line)
        if fm: cur_file = fm.group(1); continue
        nm = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
        if nm and cur_file: reqs.append((cur_file, nm.group(1)))
    return reqs

queue = [p for _, p in resolved_bins]
visited = set()
lib_paths = {}
missing_libs = set()

while queue:
    cur = queue.pop(0)
    if cur in visited:
        continue
    visited.add(cur)
    for dep in get_needed(cur):
        if dep in lib_paths:
            continue
        lp = resolve_lib(dep)
        if lp is None:
            missing_libs.add((os.path.relpath(cur, root), dep))
        else:
            lib_paths[dep] = lp
            queue.append(lp)

if missing_libs:
    raise SystemExit(f"FAIL: unresolved DT_NEEDED in Trixie sysroot: {sorted(missing_libs)}")

verdef_cache = {name: get_verdef(path) for name, path in lib_paths.items()}
ver_errors = []
for elf in visited:
    for dep, ver in get_verneed(elf):
        if dep in verdef_cache and ver not in verdef_cache[dep]:
            ver_errors.append((os.path.relpath(elf, root), dep, ver))

if ver_errors:
    raise SystemExit(f"FAIL: unresolved VERNEED in Trixie sysroot: {sorted(ver_errors)}")

def max_ver(defs, prefix):
    pat = re.compile(rf"^{re.escape(prefix)}[0-9]+(\.[0-9]+)*$")
    cand = [v for v in defs if pat.match(v)]
    if not cand: return "none"
    return max(cand, key=lambda v: [int(x) if x.isdigit() else x for x in re.split(r"([0-9]+)", v)])

glibc_max = max_ver(verdef_cache.get("libc.so.6", set()), "GLIBC_")
glibcxx_max = max_ver(verdef_cache.get("libstdc++.so.6", set()), "GLIBCXX_")
print(f"TRIXIE SYSROOT VERIFIED: {len(resolved_bins)} CMU binaries + {len(lib_paths)} armhf shared libs (0 missing DT_NEEDED, 0 VERNEED mismatches)")
print(f"  Exported ABI ceilings: libc={glibc_max}, libstdc++={glibcxx_max}")

os.makedirs(os.path.join(root, "etc"), exist_ok=True)
with open(os.path.join(root, "etc/greenlight-sysroot-profile"), "w") as f:
    f.write("suite=trixie\n")
    f.write("arch=armhf\n")
    f.write(f"bins={len(resolved_bins)}\n")
    f.write(f"libs={len(lib_paths)}\n")
    f.write(f"max_glibc={glibc_max}\n")
    f.write(f"max_glibcxx={glibcxx_max}\n")
PYEOF

# Record exact installed Debian package versions for reproducible audit trail
for p in libc6:armhf libstdc++6:armhf libdrm2:armhf bluez:armhf hostapd:armhf wpasupplicant:armhf alsa-utils:armhf v4l-utils:armhf; do
  ver=$(apt-cache policy "$p" | awk "/Candidate:/{print \$2; exit}")
  printf "%s=%s\n" "$p" "$ver" >> /tmp/stage-root/etc/greenlight-sysroot-profile
done

# Publish atomically inside /out/arm-tools (copy across fs boundary first, then atomic rename)
mkdir -p /out/arm-tools
rm -rf /out/arm-tools/rootfs.tmp
mkdir -p /out/arm-tools/rootfs.tmp
cp -a /tmp/stage-root/. /out/arm-tools/rootfs.tmp/
rm -rf /out/arm-tools/rootfs
mv /out/arm-tools/rootfs.tmp /out/arm-tools/rootfs
cat /out/arm-tools/rootfs/etc/greenlight-sysroot-profile
'

echo "=== TRIXIE_SYSROOT_READY: ${OUT_DIR}/arm-tools/rootfs ==="
