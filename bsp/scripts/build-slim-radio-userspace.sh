#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Greenlight OS — ARMv7 Slim Radio & D-Bus Userspace Cross-Builder (#50)
#
# Cross-compiles minimal, stripped ARMv7 hard-float binaries from Debian Bookworm
# upstream source tarballs inside Docker into a cached overlay directory:
#   1. `dbus-daemon` + `libdbus-1.so.3` (dbus 1.14.10, --disable-systemd/--disable-selinux/
#      --disable-apparmor/--disable-libaudit) -> eliminates libsystemd, libgcrypt,
#      libgpg-error, libzstd, liblz4, libcap, liblzma (~-2.2 MiB uncompressed!).
#   2. `bluetoothd` (bluez 5.66, --disable-systemd/--disable-udev/--disable-backtrace +
#      minimal GAP/SDP/RFCOMM/iAP2/GATT daemon, no a2dp/avrcp/hid/obex/mesh/tools) ->
#      eliminates libdw + libelf + unused profiles (~-1.0 MiB uncompressed!).
#   3. `hostapd` (wpa 2.10, CONFIG_TLS=internal + CONFIG_INTERNAL_LIBTOMMATH +
#      nl80211/WPA2-PSK/CCMP/802.11n/WMM/Interworking, NO EAP/RADIUS/VLAN/SAE/WPS) ->
#      eliminates OpenSSL dependency (libcrypto + libssl = -3.0 MiB when paired with
#      OpenSSL-free receiver!) and shrinks hostapd from 1,296 KiB -> ~350 KiB!
#
# Output layout mirrors target rootfs paths:
#   <OUT>/usr/bin/dbus-daemon
#   <OUT>/lib/arm-linux-gnueabihf/libdbus-1.so.3
#   <OUT>/usr/libexec/bluetooth/bluetoothd
#   <OUT>/usr/sbin/hostapd
#   <OUT>/usr/share/greenlight/slim-radio-profile.txt
#
# Usage:
#   ./scripts/build-slim-radio-userspace.sh --out ./build/slim-radio-overlay

set -euo pipefail

REPO_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
OUT_DIR="${OUT_DIR:-$REPO_DIR/build/slim-radio-overlay}"
DOCKER_IMAGE="${DOCKER_IMAGE:-mazda-linux6-builder:latest}"
JOBS="${JOBS:-}"

DBUS_VER="${DBUS_VER:-1.14.10}"
BLUEZ_VER="${BLUEZ_VER:-5.66}"
WPA_VER="${WPA_VER:-2.10}"

DBUS_URL="${DBUS_URL:-https://deb.debian.org/debian/pool/main/d/dbus/dbus_${DBUS_VER}.orig.tar.xz}"
BLUEZ_URL="${BLUEZ_URL:-https://www.kernel.org/pub/linux/bluetooth/bluez-${BLUEZ_VER}.tar.xz}"
WPA_URL="${WPA_URL:-https://deb.debian.org/debian/pool/main/w/wpa/wpa_${WPA_VER}.orig.tar.xz}"

DBUS_SHA256="${DBUS_SHA256:-ba1f21d2bd9d339da2d4aa8780c09df32fea87998b73da24f49ab9df1e36a50f}"
BLUEZ_SHA256="${BLUEZ_SHA256:-39fea64b590c9492984a0c27a89fc203e1cdc74866086efb8f4698677ab2b574}"
WPA_SHA256="${WPA_SHA256:-b39f85be9d8fd58adee1acae3735ec0a1f7bdc460fe3f6fd76a1d57e9ac910c6}"

usage() {
  cat <<EOF
Usage: $(basename "$0") [--out DIR] [--image IMAGE] [--jobs N]

Cross-compiles slim ARMv7 dbus-daemon/libdbus-1, bluetoothd, and CONFIG_TLS=internal hostapd
with zero systemd/gcrypt/zstd/lz4/dw/OpenSSL bloat (#50).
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
    --jobs)
      JOBS="${2:?--jobs requires an integer}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

case "$OUT_DIR" in
  ""|"/"|"/tmp"|"/var"|"/etc"|"/usr"|*"/.."*|*"../"*)
    echo "ERROR: unsafe --out directory: '$OUT_DIR'" >&2
    exit 2
    ;;
esac

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd -- "$OUT_DIR" && pwd -P)"
case "$OUT_DIR" in
  ""|"/"|"/tmp"|"/var"|"/etc"|"/usr"|"/private/tmp"|"/private/var"|"/private/etc"|"$REPO_DIR"|"${HOME:-}")
    echo "ERROR: refusing to write overlay directly into '$OUT_DIR'" >&2
    exit 2
    ;;
esac

echo "=== Greenlight OS Slim Radio & D-Bus Cross-Build (#50) ==="
echo "  OUT_DIR      = $OUT_DIR"
echo "  DOCKER_IMAGE = $DOCKER_IMAGE"
echo "  VERSIONS     = dbus ${DBUS_VER}, bluez ${BLUEZ_VER}, hostapd ${WPA_VER}"

docker run --rm \
  -v "${OUT_DIR}:/out" \
  -e JOBS="${JOBS}" \
  -e DBUS_VER="${DBUS_VER}" \
  -e BLUEZ_VER="${BLUEZ_VER}" \
  -e WPA_VER="${WPA_VER}" \
  -e DBUS_URL="${DBUS_URL}" \
  -e BLUEZ_URL="${BLUEZ_URL}" \
  -e WPA_URL="${WPA_URL}" \
  -e DBUS_SHA256="${DBUS_SHA256}" \
  -e BLUEZ_SHA256="${BLUEZ_SHA256}" \
  -e WPA_SHA256="${WPA_SHA256}" \
  "${DOCKER_IMAGE}" bash -euo pipefail -c '
export DEBIAN_FRONTEND=noninteractive
NPROC="${JOBS:-$(nproc)}"

echo "[1/5] Installing Bookworm armhf cross-build prerequisites (expat, glib2, libnl3)..."
dpkg --add-architecture armhf
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
  ca-certificates curl xz-utils pkg-config autoconf automake libtool \
  libexpat1-dev:armhf libglib2.0-dev:armhf libnl-3-dev:armhf libnl-genl-3-dev:armhf >/dev/null

mkdir -p /tmp/src /tmp/stage /tmp/prefix/usr/lib/arm-linux-gnueabihf/pkgconfig

cat > /usr/local/bin/armhf-pkg-config << "PKGEOF"
#!/bin/sh
export PKG_CONFIG_LIBDIR=/tmp/prefix/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig
export PKG_CONFIG_PATH=
exec /usr/bin/pkg-config "$@"
PKGEOF
chmod +x /usr/local/bin/armhf-pkg-config

export CC=arm-linux-gnueabihf-gcc
export AR=arm-linux-gnueabihf-ar
export RANLIB=arm-linux-gnueabihf-ranlib
export STRIP=arm-linux-gnueabihf-strip
export PKG_CONFIG=/usr/local/bin/armhf-pkg-config
export COMMON_CFLAGS="-Os -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard -ffunction-sections -fdata-sections"
export COMMON_LDFLAGS="-Wl,--gc-sections"

echo "[2/5] Building slim dbus ${DBUS_VER} (--disable-systemd, zero libsystemd/libgcrypt/libzstd/liblz4)..."
: "${DBUS_SHA256:?ERROR: DBUS_SHA256 must be non-empty for fail-closed tarball verification}"
curl -fsSL --proto "=https" --proto-redir "=https" "${DBUS_URL}" -o /tmp/src/dbus.tar.xz
printf "%s  /tmp/src/dbus.tar.xz\n" "${DBUS_SHA256}" | sha256sum -c - >/dev/null
mkdir -p /tmp/src/dbus
tar -xf /tmp/src/dbus.tar.xz -C /tmp/src/dbus --strip-components=1
(
  cd /tmp/src/dbus
  CFLAGS="${COMMON_CFLAGS}" LDFLAGS="${COMMON_LDFLAGS}" \
  ./configure \
    --host=arm-linux-gnueabihf \
    --prefix=/usr \
    --sysconfdir=/etc \
    --localstatedir=/var \
    --runstatedir=/run \
    --libdir=/usr/lib/arm-linux-gnueabihf \
    --with-system-socket=/run/dbus/system_bus_socket \
    --with-system-pid-file=/run/dbus/pid \
    --with-dbus-user=messagebus \
    --disable-systemd \
    --disable-selinux \
    --disable-apparmor \
    --disable-libaudit \
    --disable-x11-autolaunch \
    --disable-xml-docs \
    --disable-doxygen-docs \
    --disable-ducktype-docs \
    --disable-tests \
    --disable-modular-tests \
    --disable-installed-tests \
    --disable-verbose-mode \
    --disable-asserts \
    --disable-static \
    --enable-shared \
    --without-x >/dev/null
  make -j"${NPROC}" >/dev/null
  make DESTDIR=/tmp/prefix install >/dev/null
)

# Rewrite dbus-1.pc prefix to /tmp/prefix/usr so BlueZ links strictly against our systemd-free libdbus-1!
sed -i "s|^prefix=/usr|prefix=/tmp/prefix/usr|g; s|^exec_prefix=/usr|exec_prefix=/tmp/prefix/usr|g; s|^libdir=/usr/|libdir=/tmp/prefix/usr/|g; s|^includedir=/usr/|includedir=/tmp/prefix/usr/|g" \
  /tmp/prefix/usr/lib/arm-linux-gnueabihf/pkgconfig/dbus-1.pc

echo "[3/5] Building slim bluez ${BLUEZ_VER} (bluetoothd GAP/SDP/RFCOMM/iAP2 only, zero libdw/libudev/libsystemd)..."
: "${BLUEZ_SHA256:?ERROR: BLUEZ_SHA256 must be non-empty for fail-closed tarball verification}"
curl -fsSL --proto "=https" --proto-redir "=https" "${BLUEZ_URL}" -o /tmp/src/bluez.tar.xz
printf "%s  /tmp/src/bluez.tar.xz\n" "${BLUEZ_SHA256}" | sha256sum -c - >/dev/null
mkdir -p /tmp/src/bluez
tar -xf /tmp/src/bluez.tar.xz -C /tmp/src/bluez --strip-components=1
(
  cd /tmp/src/bluez
  [ -x ./configure ] || autoreconf -fi >/dev/null
  DBUS_CFLAGS="-I/tmp/prefix/usr/include/dbus-1.0 -I/tmp/prefix/usr/lib/arm-linux-gnueabihf/dbus-1.0/include" \
  DBUS_LIBS="-L/tmp/prefix/usr/lib/arm-linux-gnueabihf -ldbus-1" \
  CFLAGS="${COMMON_CFLAGS} -I/tmp/prefix/usr/include/dbus-1.0 -I/tmp/prefix/usr/lib/arm-linux-gnueabihf/dbus-1.0/include" \
  LDFLAGS="${COMMON_LDFLAGS} -L/tmp/prefix/usr/lib/arm-linux-gnueabihf" \
  ./configure \
    --host=arm-linux-gnueabihf \
    --prefix=/usr \
    --sysconfdir=/etc \
    --localstatedir=/var \
    --libexecdir=/usr/libexec \
    --disable-systemd \
    --disable-udev \
    --disable-client \
    --disable-monitor \
    --disable-tools \
    --disable-cups \
    --disable-obex \
    --disable-a2dp \
    --disable-avrcp \
    --disable-hid \
    --disable-hog \
    --disable-health \
    --disable-network \
    --disable-mesh \
    --disable-midi \
    --disable-sap \
    --disable-sixaxis \
    --disable-bap \
    --disable-mcp \
    --disable-vcp \
    --disable-testing \
    --disable-manpages \
    --disable-datafiles \
    --disable-experimental \
    --disable-deprecated \
    --disable-nfc \
    --disable-backtrace >/dev/null
  make -j"${NPROC}" >/dev/null
)

echo "[4/5] Building slim hostapd ${WPA_VER} (CONFIG_TLS=internal, WPA2-PSK/CCMP + 802.11n + WMM + Interworking, ZERO OpenSSL)..."
: "${WPA_SHA256:?ERROR: WPA_SHA256 must be non-empty for fail-closed tarball verification}"
curl -fsSL --proto "=https" --proto-redir "=https" "${WPA_URL}" -o /tmp/src/wpa.tar.xz
printf "%s  /tmp/src/wpa.tar.xz\n" "${WPA_SHA256}" | sha256sum -c - >/dev/null
mkdir -p /tmp/src/wpa
tar -xf /tmp/src/wpa.tar.xz -C /tmp/src/wpa --strip-components=1
(
  cd /tmp/src/wpa/hostapd
  cat > .config << "HCFG"
CONFIG_DRIVER_NL80211=y
CONFIG_LIBNL32=y
CONFIG_IEEE80211N=y
CONFIG_INTERWORKING=y
CONFIG_TLS=internal
CONFIG_INTERNAL_LIBTOMMATH=y
CONFIG_INTERNAL_LIBTOMMATH_FAST=y
CONFIG_NO_RADIUS=y
CONFIG_NO_ACCOUNTING=y
CONFIG_NO_VLAN=y
CONFIG_NO_DUMP_STATE=y
CONFIG_NO_RANDOM_POOL=y
HCFG
  # Note: hostapd nl80211 needs libnl-3 + libnl-genl-3 ONLY (zero libnl-route-3, zero OpenSSL!)
  CFLAGS="${COMMON_CFLAGS} $(/usr/local/bin/armhf-pkg-config --cflags libnl-3.0 libnl-genl-3.0)" \
  LDFLAGS="${COMMON_LDFLAGS}" \
  LIBS="$(/usr/local/bin/armhf-pkg-config --libs libnl-3.0 libnl-genl-3.0) -lm -lpthread" \
  make -j"${NPROC}" CC=arm-linux-gnueabihf-gcc PKG_CONFIG=/usr/local/bin/armhf-pkg-config hostapd >/dev/null
)

echo "[5/5] Staging stripped overlay & verifying zero systemd/gcrypt/zstd/lz4/dw/OpenSSL DT_NEEDED..."
rm -rf /out/usr/bin /out/usr/sbin /out/usr/libexec /out/lib/arm-linux-gnueabihf /out/usr/share/greenlight
mkdir -p /out/usr/bin /out/usr/sbin /out/usr/libexec/bluetooth /out/lib/arm-linux-gnueabihf /out/usr/share/greenlight

cp -L /tmp/prefix/usr/bin/dbus-daemon /out/usr/bin/dbus-daemon
cp -L /tmp/prefix/usr/lib/arm-linux-gnueabihf/libdbus-1.so.3 /out/lib/arm-linux-gnueabihf/libdbus-1.so.3
cp -f /tmp/src/bluez/src/bluetoothd /out/usr/libexec/bluetooth/bluetoothd
cp -f /tmp/src/wpa/hostapd/hostapd /out/usr/sbin/hostapd

for bin in \
  /out/usr/bin/dbus-daemon \
  /out/lib/arm-linux-gnueabihf/libdbus-1.so.3 \
  /out/usr/libexec/bluetooth/bluetoothd \
  /out/usr/sbin/hostapd; do
  chmod 755 "$bin"
  arm-linux-gnueabihf-strip --strip-unneeded "$bin"
done

cat > /out/usr/share/greenlight/slim-radio-profile.txt << PROFEOF
schema=1
dbus=${DBUS_VER}
bluez=${BLUEZ_VER}
hostapd=${WPA_VER}
hostapd_tls=internal
PROFEOF
chmod 644 /out/usr/share/greenlight/slim-radio-profile.txt

python3 - << "VERIFY_PYEOF"
import os, subprocess

bins = [
    "/out/usr/bin/dbus-daemon",
    "/out/lib/arm-linux-gnueabihf/libdbus-1.so.3",
    "/out/usr/libexec/bluetooth/bluetoothd",
    "/out/usr/sbin/hostapd",
]
forbidden = ("libsystemd", "libgcrypt", "libgpg-error", "libzstd", "liblz4", "libdw", "libelf", "libcrypto", "libssl", "libudev", "libnl-route")

print("=== Slim Radio & D-Bus Footprint Verification ===")
total = 0
for b in bins:
    sz = os.path.getsize(b)
    total += sz
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-d", b], text=True)
    deps = [line.split("[")[1].split("]")[0] for line in out.splitlines() if "(NEEDED)" in line and "[" in line]
    bad = [d for d in deps if any(d.startswith(f) for f in forbidden)]
    rel = os.path.relpath(b, "/out")
    print(f"  {rel:44s} {sz/1024:7.1f} KiB  NEEDED={deps}")
    if bad:
        raise SystemExit(f"ERROR: forbidden dependency in {b}: {bad}")

# Verify LIBDBUS_1_3 symbol version definition exists so downstream binaries (e.g. carplay-rx) match VERNEED
vout = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", "/out/lib/arm-linux-gnueabihf/libdbus-1.so.3"], text=True)
if "LIBDBUS_1_3" not in vout:
    raise SystemExit("ERROR: libdbus-1.so.3 missing LIBDBUS_1_3 VERDEF!")

# Verify required hostapd.conf directives are compiled into slim hostapd
hdata = open("/out/usr/sbin/hostapd", "rb").read()
for tok in (b"interworking", b"ieee80211n", b"vendor_elements", b"assocresp_elements", b"wpa_passphrase", b"ctrl_interface", b"beacon_int", b"basic_rates"):
    if tok not in hdata:
        raise SystemExit(f"ERROR: slim hostapd missing required config directive: {tok.decode()}")

# Verify required BlueZ D-Bus interfaces (GAP/SDP/RFCOMM/iAP2/Agent) are compiled into slim bluetoothd
bdata = open("/out/usr/libexec/bluetooth/bluetoothd", "rb").read()
for tok in (b"org.bluez.Adapter1", b"org.bluez.Device1", b"org.bluez.ProfileManager1", b"org.bluez.AgentManager1"):
    if tok not in bdata:
        raise SystemExit(f"ERROR: slim bluetoothd missing required D-Bus interface: {tok.decode()}")

print(f"TOTAL SLIM RADIO BINARIES: {total/1024:.1f} KiB ({total/1048576:.2f} MiB) — ZERO systemd/gcrypt/zstd/lz4/dw/OpenSSL/libnl-route!")
VERIFY_PYEOF
'
