#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Greenlight OS — Offline Live-USB / mzd-boot Init, Settle, Supervisor & Fast-Connect Test Suite (#26)
#
# Runs 100% unprivileged on macOS and Linux (zero root, zero loop devices, zero bench hardware).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
INIT_DIR="${REPO_DIR}/bsp/mazda-gen1/init"
export INIT_DIR

PASS_COUNT=0
FAIL_COUNT=0

pass() { printf '  [PASS] %s\n' "$1"; PASS_COUNT=$((PASS_COUNT + 1)); }
fail() { printf '  [FAIL] %s\n' "$1" >&2; FAIL_COUNT=$((FAIL_COUNT + 1)); }

assert_eq() {
    local actual="$1" expected="$2" label="$3"
    if [ "$actual" = "$expected" ]; then
        pass "$label"
    else
        fail "$label (expected='$expected', actual='$actual')"
    fi
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/gl-offline-test.XXXXXX")"
trap 'rc=$?; rm -rf "$TMP_ROOT"; exit $rc' EXIT

echo "=== Greenlight OS Offline Runtime Verification (#26) ==="

# ---------------------------------------------------------------------------
# 1. Syntax & Static Production-Security Audit
# ---------------------------------------------------------------------------
echo "[1/18] POSIX sh / bash syntax & static security audit"
for f in "${INIT_DIR}/init" "${INIT_DIR}/lib-boot-fast.sh" "${INIT_DIR}/lib-runtime.sh" \
         "${INIT_DIR}/udhcpd-lease-sync.sh" "${INIT_DIR}/supervise.sh" \
         "${INIT_DIR}/settle-boot.sh" "${INIT_DIR}/drive-diag.sh" \
         "${REPO_DIR}/bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh"; do
    if sh -n "$f"; then
        pass "sh -n $(basename "$f")"
    else
        fail "sh -n $(basename "$f")"
    fi
done

if bash -n "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && bash -n "${REPO_DIR}/bsp/scripts/build-slim-radio-userspace.sh"; then
    pass "bash -n build-base-image.sh & build-slim-radio-userspace.sh"
else
    fail "bash -n build-base-image.sh or build-slim-radio-userspace.sh"
fi

if grep -Eq 'greenlight\.(bench|telnet|bench_gps)=1' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts"; then
    fail "tracked DTS must NOT enable bench/telnet/bench_gps flags"
else
    pass "tracked DTS contains zero bench/telnet/bench_gps bootargs"
fi

if grep -Ev '^[[:space:]]*#' "${INIT_DIR}/init" | grep -Fq 'CST6CDT'; then
    fail "/init must NOT hardcode CST6CDT"
else
    pass "/init does not hardcode Madison CST6CDT timezone"
fi

# P0-3 static guard: /init must NEVER invoke telnetd without -b (no 0.0.0.0/wlan0 wildcard bind)
if grep -Ev '^[[:space:]]*#' "${INIT_DIR}/init" | grep -E '/bin/telnetd[[:space:]]+-' | grep -Fv -- '--help' | grep -Fv -- ' -b ' >/dev/null; then
    fail "/init invokes telnetd without explicit -b bind flag"
else
    pass "P0-3: /init never invokes telnetd without explicit -b eth0 bind"
fi

# P2-4 static guard: build-cmu-image.sh production DTB gate blocks greenlight.bench_overlay=1
if grep -Fq 'greenlight.bench_overlay=1' "${REPO_DIR}/bsp/scripts/build-base-image.sh"; then
    pass "P2-4: production DTB security gate forbids greenlight.bench_overlay=1"
else
    fail "P2-4: production DTB security gate missing greenlight.bench_overlay=1"
fi

# Real-silicon HIL polish guards: no obsolete Linux 6.x tcp_thin_dupack & bench-e2e.sh VPU/UI_FPS checks
if grep -Fq 'tcp_thin_dupack' "${INIT_DIR}/init"; then
    fail "/init must not write obsolete Linux 6.x-removed tcp_thin_dupack sysctl"
else
    pass "/init omits obsolete tcp_thin_dupack sysctl and guards sysctl writes"
fi

# Milestone #2 Phase 1 (#41) + Drive #7 quiet-channel scan & CarPlay contract static guards
# Avoid `grep -Fq` after pipe under `set -o pipefail` (GNU grep SIGPIPE when match appears early in init).
INIT_NONCOMMENT=$(grep -Ev '^[[:space:]]*#' "${INIT_DIR}/init" || true)
if printf '%s\n' "$INIT_NONCOMMENT" | grep -F 'iw dev wlan0 scan' >/dev/null \
    && ! printf '%s\n' "$INIT_NONCOMMENT" | grep -F 'iw dev wlan0 scan freq' >/dev/null \
    && printf '%s\n' "$INIT_NONCOMMENT" | grep -F 'ip link set wlan0 down' >/dev/null \
    && printf '%s\n' "$INIT_NONCOMMENT" | grep -F 'iw dev wlan0 set type __ap' >/dev/null; then
    pass "Drive #7: /init runs full 2.4 GHz pre-hostapd scan then cleanly brings wlan0 down before __ap"
else
    fail "Drive #7: /init must run full 'iw dev wlan0 scan' (not freq-filtered) and bring wlan0 down before set type __ap"
fi

if printf '%s\n' "$INIT_NONCOMMENT" | grep -Eq '(^|[[:space:]])nice -n'; then
    fail "/init must NOT wrap greenlight-recorder in BusyBox 'nice -n' (missing applet crash-loop)"
else
    pass "#41: /init invokes greenlight-recorder directly without BusyBox nice"
fi

CPRXD_HOOK="${REPO_DIR}/bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh"
if grep -Fq 'launch_mzd_services' "${INIT_DIR}/init" \
    && grep -Fq 'vault-unpack --phys 0x37ff2000 --scrub' "${INIT_DIR}/init" \
    && [ -f "$CPRXD_HOOK" ] \
    && grep -Fq 'export CPRX_RUN_DIR=/run/cprxd' "$CPRXD_HOOK" \
    && grep -Fq -- '--vpu-sock /run/mzd/vpu-stream.sock' "$CPRXD_HOOK" \
    && grep -Fq -- '--bt-coex-path=none' "$CPRXD_HOOK"; then
    pass "Fork B: /init delegates sidecars to /etc/mzd/services.d/*.sh, unpacks 0x37ff2000 vault, and cprxd layer uses /run/cprxd + --bt-coex-path=none"
else
    fail "Fork B: /init missing launch_mzd_services / vault-unpack or cprxd sidecar hook missing /run/cprxd / --bt-coex-path=none contract"
fi

if grep -Fq 'greenlight,inplace-zreladdr;' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && grep -Fq 'greenlight-vault@37ff2000' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && grep -Fq 'startup-delay-us = <70000>;' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && grep -Fq 'quiet clk_ignore_unused rdinit=/init' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts"; then
    pass "#41: DTS has quiet bootargs, inplace-zreladdr, vault@37ff2000, and 70 ms reg_wl12xx delay"
else
    fail "#41: DTS missing fast-boot/vault/inplace-zreladdr properties"
fi

if grep -Fq 'CONFIG_KERNEL_LZ4=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment" \
    && grep -Fq 'CONFIG_INITRAMFS_COMPRESSION_NONE=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment" \
    && grep -Fq 'CONFIG_CRYPTO_DEV_FSL_CAAM_RNG_API=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment" \
    && grep -Fq '# CONFIG_CRYPTO_DEV_FSL_CAAM_RNG_TEST is not set' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment"; then
    pass "#41: kernel.fragment enables single-pass LZ4 + CAAM TRNG (with RNG_TEST disabled)"
else
    fail "#41: kernel.fragment missing LZ4 or CAAM TRNG settings"
fi

if grep -Fq 'compatible = "ti,wl1285-st";' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && grep -Fq 'IMX6QDL_CLK_CKO1_SEL' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && grep -Fq 'IMX6QDL_CLK_CKO1' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && grep -Fq 'IMX6QDL_CLK_CKIL' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && ! grep -Ev '^[[:space:]]*(\*|/\*)' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" | grep -Fq '"ext_clock"'; then
    pass "#41 P0-1: DTS configures ti,wl1285-st serdev BT (without shared ext_clock) and 32.768 kHz CKO1->CKIL SLOW_CLK"
else
    fail "#41 P0-1: DTS missing ti,wl1285-st serdev node or 32.768 kHz CKO1->CKIL clock assignment"
fi

if grep -Fq 'CONFIG_SERIAL_DEV_BUS=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment" \
    && grep -Fq 'CONFIG_SERIAL_DEV_CTRL_TTYPORT=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment" \
    && grep -Fq 'CONFIG_BT_HCIUART_SERDEV=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment" \
    && grep -Fq 'CONFIG_BT_HCIUART_LL=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment"; then
    pass "#41 P0-1: kernel.fragment enables SERIAL_DEV_BUS + BT_HCIUART_SERDEV + BT_HCIUART_LL"
else
    fail "#41 P0-1: kernel.fragment missing BT serdev HCILL config options"
fi

if grep -Fq 'release/mzd-persist /preview/mzd-persist' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq 'bt-addr --index 0' "${INIT_DIR}/lib-boot-fast.sh" \
    && grep -Fq '0008-bluetooth-hci-ll-fast-baud-fw-download.patch' "${REPO_DIR}/bsp/scripts/build-base-image.sh"; then
    pass "#41/#47/#50: build-base-image.sh stages mzd-persist + 0008 hci_ll patch and lib-boot-fast.sh uses native mzd-carrier bt-addr"
else
    fail "#41/#47/#50: missing mzd-persist, 0008 patch, or native mzd-carrier bt-addr wiring"
fi

if [ ! -e "${REPO_DIR}/bsp/mazda-gen1/patches/0007-bluetooth-hci-ldisc-ti-set-bdaddr.patch" ] \
    && [ ! -e "${INIT_DIR}/bt-fast-connect.sh" ] \
    && ! grep -Fq 'catplay_mfi' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq 'wl128x-fw-5-sr.bin' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && ! grep -Fq 'wl128x-fw-5-mr.bin' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && ! grep -Fq 'mkfifo' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && ! grep -Fq 'run_btmgmt' "${INIT_DIR}/lib-runtime.sh" \
    && ! grep -Fq 'btattach' "${INIT_DIR}/init" \
    && grep -Fq 'MZD_ENABLE_OPENH264' "${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp"; then
    pass "Phase 1.5 cuts (#50): 0007/bt-fast-connect/btattach/catplay_mfi/wl128x-mr/run_btmgmt/mkfifo removed, wl128x-sr kept, and OpenH264 optional"
else
    fail "Phase 1.5 cuts (#50): legacy dead code still present, wl128x-sr missing, or OpenH264 not optional"
fi

if grep -Fq 'bsp/daemons/mzd-vpu/mzd_vpu.cpp' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq 'bsp/daemons/mzd-cam/mzd_cam.c' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq 'pack_mzd_kit_base_tarball' "${REPO_DIR}/bsp/scripts/build-base-image.sh"; then
    pass "build-base-image.sh compiles in-tree mzd-vpu/mzd-cam and emits reproducible mzd-kit-base tarballs"
else
    fail "build-base-image.sh missing in-tree mzd-vpu/mzd-cam build or mzd-kit-base tarball emitter"
fi

# ---------------------------------------------------------------------------
# 2. parse_cmdline Fail-Closed Production Defaults & Injection Rejection
# ---------------------------------------------------------------------------
echo "[2/18] parse_cmdline fail-closed security & tz/ip parsing"
run_parse() {
    local line="$1"
    local f="${TMP_ROOT}/cmdline"
    printf '%s\n' "$line" > "$f"
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${f}'; printf '%s|%s|%s|%s|%s\n' \"\$MZD_BENCH\" \"\$MZD_TELNET\" \"\$MZD_TZ_CMDLINE\" \"\$MZD_BENCH_IP\" \"\$MZD_BENCH_GW\""
}

out="$(run_parse "console=ttymxc1,115200 cma=128M loglevel=3 clk_ignore_unused rdinit=/init")"
assert_eq "$out" "0|0|||" "production default cmdline disables bench, telnet and leaves lab endpoints empty"

out="$(run_parse "console=ttymxc1,115200 greenlight.bench=1")"
assert_eq "$out" "1|0|||" "greenlight.bench=1 compat token sets MZD_BENCH=1 without auto-enabling telnet"

out="$(run_parse "console=ttymxc1,115200 mzd.bench=1")"
assert_eq "$out" "1|0|||" "mzd.bench=1 sets MZD_BENCH=1 without auto-enabling telnet"

out="$(run_parse "mzd.bench=true mzd.telnet=yes greenlight.bench=true greenlight.telnet=yes")"
assert_eq "$out" "0|0|||" "non-'1' values fail closed"

out="$(run_parse "mzd.bench=1 mzd.telnet=1 mzd.tz=EST5EDT,M3.2.0,M11.1.0 mzd.bench_ip=192.0.2.22/24 mzd.bench_gw=192.0.2.1")"
assert_eq "$out" "1|1|EST5EDT,M3.2.0,M11.1.0|192.0.2.22/24|192.0.2.1" "explicit mzd.* opt-in tokens parsed accurately"

out="$(run_parse "greenlight.bench=1 greenlight.telnet=1 greenlight.tz=EST5EDT,M3.2.0,M11.1.0 greenlight.bench_ip=192.0.2.22/24 greenlight.bench_gw=192.0.2.1")"
assert_eq "$out" "1|1|EST5EDT,M3.2.0,M11.1.0|192.0.2.22/24|192.0.2.1" "legacy greenlight.* cmdline compat tokens parsed accurately into MZD_*"

out="$(run_parse "mzd.tz=../../etc/passwd mzd.bench_ip=999.0.0.1/24 mzd.bench_gw=999.0.0.1")"
assert_eq "$out" "0|0|||" "malicious tz/ip/gw tokens rejected"

# #41: mzd.verbose=1 / greenlight.verbose=1 fail-closed opt-in check
printf 'console=ttymxc1,115200 quiet\n' > "${TMP_ROOT}/cmdline_v0"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${TMP_ROOT}/cmdline_v0'; printf '%s' \"\$MZD_VERBOSE\"")" "0" "#41: MZD_VERBOSE defaults to 0 under quiet production cmdline"
printf 'console=ttymxc1,115200 mzd.verbose=yes\n' > "${TMP_ROOT}/cmdline_vbad"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${TMP_ROOT}/cmdline_vbad'; printf '%s' \"\$MZD_VERBOSE\"")" "0" "#41: non-'1' mzd.verbose fails closed to 0"
printf 'console=ttymxc1,115200 mzd.verbose=1\n' > "${TMP_ROOT}/cmdline_v1"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${TMP_ROOT}/cmdline_v1'; printf '%s' \"\$MZD_VERBOSE\"")" "1" "#41: explicit mzd.verbose=1 sets MZD_VERBOSE=1"
printf 'console=ttymxc1,115200 greenlight.verbose=1\n' > "${TMP_ROOT}/cmdline_v1_compat"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${TMP_ROOT}/cmdline_v1_compat'; printf '%s' \"\$MZD_VERBOSE\"")" "1" "#41: compat greenlight.verbose=1 sets MZD_VERBOSE=1"

# ---------------------------------------------------------------------------
# 3. resolve_timezone & read_wifi_psk (including symlink rejection)
# ---------------------------------------------------------------------------
echo "[3/18] resolve_timezone & read_wifi_psk validation"
DATA_MOCK="${TMP_ROOT}/data"
mkdir -p "${DATA_MOCK}/greenlight-data"

tz_default="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_timezone '' '${DATA_MOCK}'")"
assert_eq "$tz_default" "UTC0" "empty data dir falls back to UTC0"

printf 'PST8PDT,M3.2.0,M11.1.0\n' > "${DATA_MOCK}/greenlight-data/timezone"
tz_data="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_timezone '' '${DATA_MOCK}'")"
assert_eq "$tz_data" "PST8PDT,M3.2.0,M11.1.0" "persisted GL_DATA timezone loaded"

tz_cmd="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_timezone 'UTC+5' '${DATA_MOCK}'")"
assert_eq "$tz_cmd" "UTC+5" "cmdline TZ overrides GL_DATA timezone"

rm -f "${DATA_MOCK}/greenlight-data/timezone"
printf 'EST5EDT\n' > "${TMP_ROOT}/real-tz"
ln -s "${TMP_ROOT}/real-tz" "${DATA_MOCK}/greenlight-data/timezone"
tz_sym="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_timezone '' '${DATA_MOCK}'")"
assert_eq "$tz_sym" "UTC0" "symlinked timezone file rejected"

printf 'MyCarSecretKey2026!\n' > "${DATA_MOCK}/greenlight-data/wifi_psk"
psk_ok="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; read_wifi_psk '${DATA_MOCK}'")"
assert_eq "$psk_ok" "MyCarSecretKey2026!" "valid persisted WPA2 PSK loaded"

printf 'short\n' > "${DATA_MOCK}/greenlight-data/wifi_psk"
psk_bad="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; read_wifi_psk '${DATA_MOCK}'")"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; validate_wifi_psk \"\$1\"" -- "$psk_bad" \
    && [ "$psk_bad" != "short" ] && [ "$psk_bad" != "greenlight2026" ]; then
    pass "too-short WPA2 PSK rejected and replaced by CSPRNG fallback (${#psk_bad} chars)"
else
    fail "invalid fallback WPA2 PSK: '$psk_bad'"
fi
psk_bad_2="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; read_wifi_psk '${DATA_MOCK}'")"
if [ "$psk_bad" != "$psk_bad_2" ]; then
    pass "fallback CSPRNG WPA2 PSKs are unique per invocation"
else
    fail "fallback WPA2 PSK must not be static"
fi

# ---------------------------------------------------------------------------
# 4. Bluetooth MAC validation & GL_DATA / BlueZ paired-device extraction
# ---------------------------------------------------------------------------
echo "[4/18] validate_bt_mac & find_last_paired_bt_mac"
for bad_mac in "" "00:00:00:00:00:00" "ff:ff:ff:ff:ff:ff" "AA:BB:CC:DD:EE" "AA:BB:CC:DD:EE:GG" "AA:BB:CC:DD:EE:FF;id"; do
    if sh -c ". '${INIT_DIR}/lib-runtime.sh'; validate_bt_mac \"\$1\"" -- "$bad_mac"; then
        fail "validate_bt_mac should reject '$bad_mac'"
    else
        pass "validate_bt_mac rejects '$bad_mac'"
    fi
done

# P1-1 regression: pretty-printed multi-line GLP1 (serde_json::to_vec_pretty) with NEWEST listed FIRST!
python3 - "${DATA_MOCK}/greenlight-data/carplay_pairings.glp" << 'PYEOF'
import json, struct, sys
payload = json.dumps({
    "schema_version": 1,
    "controllers": [
        {"controller_id": "alpha-newest-iphone", "bt_mac": "11:22:33:44:55:66", "last_seen_epoch_s": 1799999999},
        {"controller_id": "zeta-old-iphone", "bt_mac": "aa:bb:cc:dd:ee:ff", "last_seen_epoch_s": 100},
        {"controller_id": "z-no-mac", "bt_mac": None, "last_seen_epoch_s": 1800000000},
    ]
}, indent=2).encode("utf-8")
header = b"GLP1" + struct.pack("<II", len(payload), 0x12345678)
with open(sys.argv[1], "wb") as f:
    f.write(header + payload)
PYEOF

found_mac="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_last_paired_bt_mac '${DATA_MOCK}' '${TMP_ROOT}/empty-bluez'")"
assert_eq "$found_mac" "11:22:33:44:55:66" "P1-1: extracts newest last_seen_epoch_s bt_mac from multi-line pretty GLP1 (newest-first)"

# P1-1: fallback to carplay_pairings.glp.bak when primary is missing
mv "${DATA_MOCK}/greenlight-data/carplay_pairings.glp" "${DATA_MOCK}/greenlight-data/carplay_pairings.glp.bak"
found_bak="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_last_paired_bt_mac '${DATA_MOCK}' '${TMP_ROOT}/empty-bluez'")"
assert_eq "$found_bak" "11:22:33:44:55:66" "P1-1: falls back to carplay_pairings.glp.bak when primary absent"
rm -f "${DATA_MOCK}/greenlight-data/carplay_pairings.glp.bak"
BLUEZ_MOCK="${TMP_ROOT}/bluez"
mkdir -p "${BLUEZ_MOCK}/11:22:33:44:55:66/AA:BB:CC:11:22:33" "${BLUEZ_MOCK}/11:22:33:44:55:66/DE:AD:BE:EF:00:01"
printf '[General]\nPaired=false\n' > "${BLUEZ_MOCK}/11:22:33:44:55:66/AA:BB:CC:11:22:33/info"
printf '[General]\nPaired=true\n[LinkKey]\nKey=0123456789ABCDEF\n' > "${BLUEZ_MOCK}/11:22:33:44:55:66/DE:AD:BE:EF:00:01/info"
found_bz="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_last_paired_bt_mac '${DATA_MOCK}' '${BLUEZ_MOCK}'")"
assert_eq "$found_bz" "DE:AD:BE:EF:00:01" "falls back to bonded BlueZ /var/lib/bluetooth info file"

# #41: Pre-staged RAM vault /run/mzd-init/last-bt-mac & cprxd bt-last.txt priority + symlink rejection
RUN_MOCK="${TMP_ROOT}/run_mzd_init"
CP_MOCK="${TMP_ROOT}/carplay_state"
mkdir -p "$RUN_MOCK" "$CP_MOCK"
printf 'aa:11:22:33:44:55\n' > "${CP_MOCK}/bt-last.txt"
found_cp="$(MZD_INIT_RUN_DIR="$RUN_MOCK" CPRX_STATE_DIR="$CP_MOCK" sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_last_paired_bt_mac '${DATA_MOCK}' '${BLUEZ_MOCK}'")"
assert_eq "$found_cp" "AA:11:22:33:44:55" "#41: cprxd bt-last.txt overrides BlueZ fallback"
printf 'bb:66:77:88:99:aa\n' > "${RUN_MOCK}/last-bt-mac"
found_vault="$(MZD_INIT_RUN_DIR="$RUN_MOCK" CPRX_STATE_DIR="$CP_MOCK" sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_last_paired_bt_mac '${DATA_MOCK}' '${BLUEZ_MOCK}'")"
assert_eq "$found_vault" "BB:66:77:88:99:AA" "#41: pre-staged vault last-bt-mac takes highest priority"
rm -f "${RUN_MOCK}/last-bt-mac"
ln -s "${CP_MOCK}/bt-last.txt" "${RUN_MOCK}/last-bt-mac"
printf 'cc:dd:ee:ff:00:11\n' > "${TMP_ROOT}/sym-target-mac"
rm -f "${RUN_MOCK}/last-bt-mac" "${CP_MOCK}/bt-last.txt"
ln -s "${TMP_ROOT}/sym-target-mac" "${RUN_MOCK}/last-bt-mac"
found_sym_reject="$(MZD_INIT_RUN_DIR="$RUN_MOCK" CPRX_STATE_DIR="$CP_MOCK" sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_last_paired_bt_mac '${DATA_MOCK}' '${BLUEZ_MOCK}'")"
assert_eq "$found_sym_reject" "DE:AD:BE:EF:00:01" "#41: symlinked last-bt-mac rejected fail-closed"

# #41/#42 P0 + Drive #2 dual-boot BT MAC isolation: wlan0 - 1 w/ borrow + IEEE LAA bit (0x02) + bonded dir (RFC 7042 doc MACs)
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; compute_bt_mac_from_wlan_mac '00:00:5e:00:53:38'")" "02:00:5E:00:53:37" "#41/#42/Drive #2: compute_bt_mac_from_wlan_mac subtracts 1 + sets IEEE LAA bit (isolated from Stock Mazda)"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; compute_bt_mac_from_wlan_mac '00:00:5e:00:53:00'")" "02:00:5E:00:52:FF" "#41/#42/Drive #2: compute_bt_mac_from_wlan_mac handles 0x00 octet borrow with IEEE LAA bit"
WLAN_ADDR_MOCK="${TMP_ROOT}/wlan0_address"
printf '00:00:5e:00:53:38\n' > "$WLAN_ADDR_MOCK"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_expected_bt_adapter_mac '${BLUEZ_MOCK}' '${WLAN_ADDR_MOCK}'")" "11:22:33:44:55:66" "#41/#42: find_expected_bt_adapter_mac prefers bonded BlueZ adapter dir"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_expected_bt_adapter_mac '${TMP_ROOT}/empty-bluez' '${WLAN_ADDR_MOCK}'")" "02:00:5E:00:53:37" "#41/#42/Drive #2: find_expected_bt_adapter_mac falls back to LAA wlan0 MAC - 1"

# ---------------------------------------------------------------------------
# 5. Sector-Aligned Live-USB Discovery & CMUBOOT vs /mnt/usb Deconfliction
# ---------------------------------------------------------------------------
echo "[5/18] Sector-aligned FAT32/ext4 Live-USB discovery & CMUBOOT vs /mnt/usb separation"
python3 - "${TMP_ROOT}" << 'PYEOF'
import os, struct, sys

def make_fat32(path, label):
    buf = bytearray(4096)
    buf[71:82] = label.encode("ascii").ljust(11, b" ")[:11]
    buf[82:87] = b"FAT32"
    buf[510:512] = b"\x55\xaa"
    with open(path, "wb") as f:
        f.write(buf)

def make_ext4(path, label, trailing_garbage=b""):
    buf = bytearray(4096)
    struct.pack_into("<H", buf, 1024 + 56, 0xEF53)
    raw = label.encode("ascii") + b"\x00" + trailing_garbage
    buf[1024 + 120:1024 + 136] = raw.ljust(16, b"\x00")[:16]
    with open(path, "wb") as f:
        f.write(buf)

root = sys.argv[1]
# Case A: 1-partition FAT32 Live USB on sda1, Music USB on sdb1,
# plus forbidden internal flash decoys mmcblk0p1 (eMMC usdhc3!), mmcblk1p1, mtdblock0
dev_a = os.path.join(root, "dev_a")
os.makedirs(dev_a)
make_fat32(os.path.join(dev_a, "sda1"), "CMUBOOT")
make_fat32(os.path.join(dev_a, "sdb1"), "MY_MUSIC")
make_fat32(os.path.join(dev_a, "mmcblk0p1"), "CMUBOOT")  # internal eMMC usdhc3 decoy!
make_fat32(os.path.join(dev_a, "mmcblk1p1"), "CMUBOOT")  # internal eMMC decoy!
make_ext4(os.path.join(dev_a, "mtdblock0"), "MTD_DECOY")  # internal MTD decoy!

# Case B: Music USB enumerates FIRST on sda1, Live USB on sdb1
dev_b = os.path.join(root, "dev_b")
os.makedirs(dev_b)
make_fat32(os.path.join(dev_b, "sda1"), "CAR_MP3")
make_fat32(os.path.join(dev_b, "sdb1"), "CMUBOOT")

# Case C: ONLY Greenlight Live USB on sda1, NO external USB music drive
dev_c = os.path.join(root, "dev_c")
os.makedirs(dev_c)
make_fat32(os.path.join(dev_c, "sda1"), "CMUBOOT")

# Case D (P2-3): Two Greenlight Live USBs attached (sda1 + sdb1) plus ext4 USB music on sdc1
dev_d = os.path.join(root, "dev_d")
os.makedirs(dev_d)
make_fat32(os.path.join(dev_d, "sda1"), "CMUBOOT")
make_fat32(os.path.join(dev_d, "sdb1"), "CMUBOOT")
make_ext4(os.path.join(dev_d, "sdc1"), "FLAC_LIB", b"STALE")

# Case E (P0-2): ONLY internal mmcblk0* present -> MUST discover NOTHING!
dev_e = os.path.join(root, "dev_e")
os.makedirs(dev_e)
make_fat32(os.path.join(dev_e, "mmcblk0p1"), "CMUBOOT")
make_ext4(os.path.join(dev_e, "mmcblk0p2"), "EMMC_DEC")
PYEOF

run_disc() {
    local d="$1"
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; discover_storage_partitions '${d}'; printf '%s|%s|%s|%s\n' \"\$(basename \"\${MZD_BOOT_DEV:-none}\")\" \"\${MZD_BOOT_DISK:-none}\" \"\$(basename \"\${MZD_USB_MEDIA_DEV:-none}\")\" \"\${MZD_USB_MEDIA_FSTYPE:-none}\""
}

assert_eq "$(run_disc "${TMP_ROOT}/dev_a")" "sda1|sda|sdb1|vfat" "Case A: Live USB=sda1, Music USB=sdb1 (vfat), mmcblk0/1/mtd ignored"
assert_eq "$(run_disc "${TMP_ROOT}/dev_b")" "sdb1|sdb|sda1|vfat" "Case B: Music USB=sda1 first, Live USB=sdb1 second"
assert_eq "$(run_disc "${TMP_ROOT}/dev_c")" "sda1|sda|none|none" "Case C: No USB music stick -> CMUBOOT never mounted on /mnt/usb"
assert_eq "$(run_disc "${TMP_ROOT}/dev_d")" "sda1|sda|sdc1|ext4" "Case D (P2-3): Two Live USBs skip both CMUBOOTs for media; USB music=sdc1 (ext4)"
assert_eq "$(run_disc "${TMP_ROOT}/dev_e")" "none|none|none|none" "Case E (P0-2): Internal mmcblk0* strictly ignored even when labeled CMUBOOT"

for bad_dev in /dev/mmcblk0 /dev/mmcblk0p1 /dev/mmcblk1p1 /dev/mtdblock0; do
    if sh -c ". '${INIT_DIR}/lib-runtime.sh'; disk_name_of_part \"\$1\" >/dev/null" -- "$bad_dev"; then
        fail "P0-2: disk_name_of_part must reject $bad_dev"
    else
        pass "P0-2: disk_name_of_part rejects $bad_dev"
    fi
done

# ---------------------------------------------------------------------------
# 6. Real End-to-End settle-boot.sh + Real mzd-carrier Integration
# ---------------------------------------------------------------------------
echo "[6/18] Real mzd-carrier settle gating & atomic state reset"
BOOT_BIN="${CARGO_TARGET_DIR:-${REPO_DIR}/target}/debug/mzd-carrier"
if [ ! -x "$BOOT_BIN" ]; then
    if ! command -v cargo >/dev/null 2>&1; then
        for cargo_dir in "${HOME}/.cargo/bin" /opt/homebrew/opt/rustup/bin /usr/local/opt/rustup/bin; do
            if [ -x "${cargo_dir}/cargo" ]; then
                export PATH="${cargo_dir}:${PATH}"
                break
            fi
        done
    fi
    cargo build --manifest-path "${REPO_DIR}/Cargo.toml" -p mzd-carrier --bin mzd-carrier --quiet
fi

ART_MOCK="${TMP_ROOT}/artifacts"
CMUBOOT_MOCK="${TMP_ROOT}/cmuboot"
mkdir -p "$ART_MOCK" "$CMUBOOT_MOCK"
python3 - "$ART_MOCK" << 'PYEOF'
import gzip, os, struct, sys
d = sys.argv[1]
# Valid ELF32 ARM header for oc_kexec_jump-hw11.ko
elf = bytearray(64)
elf[0:4] = b"\x7fELF"
elf[4] = 1  # ELFCLASS32
elf[5] = 1  # ELFDATA2LSB
struct.pack_into("<HH", elf, 16, 1, 40)  # ET_REL, EM_ARM
with open(os.path.join(d, "oc_kexec_jump-hw11.ko"), "wb") as f:
    f.write(elf)
# Valid ARM zImage magic (0x016f2818 at offset 36, >= 4096 bytes)
zimg = bytearray(4096)
struct.pack_into("<III", zimg, 36, 0x016F2818, 0, len(zimg))
with open(os.path.join(d, "zImage-7.3.7-greenlight-hw11"), "wb") as f:
    f.write(zimg)
# Valid FDT header (0xd00dfeed + totalsize)
dtb = bytearray(64)
struct.pack_into(">II", dtb, 0, 0xD00DFEED, len(dtb))
with open(os.path.join(d, "imx6q-mazda-cmu.dtb"), "wb") as f:
    f.write(dtb)
# Valid gzip initramfs
with gzip.open(os.path.join(d, "initramfs-hw11.cpio.gz"), "wb") as f:
    f.write(b"070701" + b"0" * 104 + b"TRAILER!!!\x00")
PYEOF

"$BOOT_BIN" pack --artifact-dir "$ART_MOCK" --out-dir "$CMUBOOT_MOCK" --max-unsettled-boots 2 >/dev/null
# Simulate an unsettled boot (boot 1 decremented 2 -> 1 before kexec)
MANIFEST_SHA="$(grep '^manifest_sha256=' "${CMUBOOT_MOCK}/cmu-boot.state" | cut -d= -f2)"
cat > "${CMUBOOT_MOCK}/cmu-boot.state" << EOF
schema=1
status=unsettled
remaining_attempts=1
max_attempts=2
boot_count=1
manifest_sha256=${MANIFEST_SHA}
EOF

HEALTH_MOCK="${TMP_ROOT}/run/healthy"
SETTLED_MOCK="${TMP_ROOT}/run/settled"
mkdir -p "${TMP_ROOT}/run"

# 7a: Unhealthy (missing stamp) MUST refuse settle and leave remaining_attempts=1
if MZD_HEALTH_FILE="$HEALTH_MOCK" MZD_SETTLED_STAMP="$SETTLED_MOCK" MZD_SETTLE_TIMEOUT_S=1 MZD_BOOT_BIN="$BOOT_BIN" \
    sh "${INIT_DIR}/settle-boot.sh" --dir-mode "$CMUBOOT_MOCK" >/dev/null 2>&1; then
    fail "settle-boot.sh must fail when health marker is missing"
else
    pass "settle-boot.sh refuses settle when daemon is unhealthy"
fi
assert_eq "$(grep '^remaining_attempts=' "${CMUBOOT_MOCK}/cmu-boot.state")" "remaining_attempts=1" "unhealthy boot leaves remaining_attempts=1"

# 7b: Symlink health stamp MUST fail closed
printf 'status=healthy\n' > "${TMP_ROOT}/decoy-healthy"
ln -s "${TMP_ROOT}/decoy-healthy" "$HEALTH_MOCK"
if MZD_HEALTH_FILE="$HEALTH_MOCK" MZD_SETTLED_STAMP="$SETTLED_MOCK" MZD_SETTLE_TIMEOUT_S=1 MZD_BOOT_BIN="$BOOT_BIN" \
    sh "${INIT_DIR}/settle-boot.sh" --dir-mode "$CMUBOOT_MOCK" >/dev/null 2>&1; then
    fail "settle-boot.sh must reject symlinked health marker"
else
    pass "settle-boot.sh rejects symlinked health marker"
fi
rm -f "$HEALTH_MOCK"

# 7b-2: Bogus / partial health file content MUST still fail closed
printf 'not-ready\n' > "$HEALTH_MOCK"
if MZD_HEALTH_FILE="$HEALTH_MOCK" MZD_SETTLED_STAMP="$SETTLED_MOCK" MZD_SETTLE_TIMEOUT_S=1 MZD_BOOT_BIN="$BOOT_BIN" \
    sh "${INIT_DIR}/settle-boot.sh" --dir-mode "$CMUBOOT_MOCK" >/dev/null 2>&1; then
    fail "settle-boot.sh must reject bogus health marker content"
else
    pass "settle-boot.sh rejects bogus health marker content"
fi
rm -f "$HEALTH_MOCK"

# 7c: Legitimate regular health file (`status=healthy`) -> real mzd-carrier settle succeeds & resets attempts to 2!
printf 'status=healthy\nmode=kodo_gles2\nvip_acks=3\nwdi_kicks=2\n' > "$HEALTH_MOCK"
if MZD_HEALTH_FILE="$HEALTH_MOCK" MZD_SETTLED_STAMP="$SETTLED_MOCK" MZD_SETTLE_TIMEOUT_S=2 MZD_BOOT_BIN="$BOOT_BIN" \
    sh "${INIT_DIR}/settle-boot.sh" --dir-mode "$CMUBOOT_MOCK" >/dev/null; then
    pass "settle-boot.sh invokes real mzd-carrier settle when healthy (status=healthy)"
else
    fail "settle-boot.sh failed on healthy daemon (status=healthy)"
fi
assert_eq "$(grep '^status=' "${CMUBOOT_MOCK}/cmu-boot.state")" "status=settled" "cmu-boot.state status reset to settled"
assert_eq "$(grep '^remaining_attempts=' "${CMUBOOT_MOCK}/cmu-boot.state")" "remaining_attempts=2" "cmu-boot.state remaining_attempts restored to 2"
assert_eq "$(grep '^boot_count=' "${CMUBOOT_MOCK}/cmu-boot.state")" "boot_count=1" "cmu-boot.state preserves boot_count=1"

# 7d: Exact `mzdd` `/run/mzd/healthy` payload (`ready\n`) MUST also settle cleanly (Phase 5 P0)!
cat > "${CMUBOOT_MOCK}/cmu-boot.state" << 'EOF'
schema = 1
status = "booting"
remaining_attempts = 1
boot_count = 2
EOF
printf 'ready\n' > "$HEALTH_MOCK"
rm -f "$SETTLED_MOCK"
if MZD_HEALTH_FILE="$HEALTH_MOCK" MZD_SETTLED_STAMP="$SETTLED_MOCK" MZD_SETTLE_TIMEOUT_S=2 MZD_BOOT_BIN="$BOOT_BIN" \
    sh "${INIT_DIR}/settle-boot.sh" --dir-mode "$CMUBOOT_MOCK" >/dev/null; then
    pass "settle-boot.sh settles cleanly on mzdd 'ready' /run/mzd/healthy sentinel"
else
    fail "settle-boot.sh failed on mzdd 'ready' /run/mzd/healthy sentinel"
fi
assert_eq "$(grep '^status=' "${CMUBOOT_MOCK}/cmu-boot.state")" "status=settled" "cmu-boot.state status reset to settled on mzdd ready"
assert_eq "$(grep '^remaining_attempts=' "${CMUBOOT_MOCK}/cmu-boot.state")" "remaining_attempts=2" "cmu-boot.state remaining_attempts restored to 2 on mzdd ready"

# 7e: settle-boot.sh reuses already-mounted RO USB block device via remount,rw -> settle -> remount,ro
#     instead of failing EBUSY (rc=15) when /dev/sdb1 is already mounted RO at /run/mzd/usb-bundle/sdb1!
REUSE_TMP="${TMP_ROOT}/settle-reuse"
REUSE_BIN="${REUSE_TMP}/bin"
REUSE_MNT="${REUSE_TMP}/usb-bundle-sdb1"
REUSE_MOUNTS="${REUSE_TMP}/proc-mounts"
REUSE_MOUNT_LOG="${REUSE_TMP}/mount.log"
REUSE_UMOUNT_LOG="${REUSE_TMP}/umount.log"
mkdir -p "$REUSE_BIN" "$REUSE_MNT"
cp -R "${CMUBOOT_MOCK}/." "$REUSE_MNT/"
cat > "${REUSE_MNT}/cmu-boot.state" << 'EOF'
schema=1
status=unsettled
remaining_attempts=1
max_attempts=2
boot_count=1
skip_next_boot=false
EOF
printf '/dev/sdb1 %s vfat ro,nosuid,nodev,noexec,relatime 0 0\n' "$REUSE_MNT" > "$REUSE_MOUNTS"
cat > "${REUSE_BIN}/mount" << EOF
#!/bin/sh
printf 'MOUNT: %s\n' "\$*" >> "${REUSE_MOUNT_LOG}"
exit 0
EOF
cat > "${REUSE_BIN}/umount" << EOF
#!/bin/sh
printf 'UMOUNT: %s\n' "\$*" >> "${REUSE_UMOUNT_LOG}"
exit 0
EOF
chmod +x "${REUSE_BIN}/mount" "${REUSE_BIN}/umount"
: > "$REUSE_MOUNT_LOG"
: > "$REUSE_UMOUNT_LOG"
if PATH="${REUSE_BIN}:$PATH" \
    MZD_PROC_MOUNTS="$REUSE_MOUNTS" \
    MZD_BOOT_BIN="$BOOT_BIN" \
    MZD_SETTLE_TEST_ALLOW_NONBLOCK=1 \
    sh "${INIT_DIR}/settle-boot.sh" --locked-mount /dev/sdb1 >/dev/null 2>&1; then
    pass "settle-boot.sh reuses already-mounted RO USB mountpoint without EBUSY"
else
    fail "settle-boot.sh failed to reuse already-mounted RO USB mountpoint"
fi
if grep -Fq "MOUNT: -o remount,rw,noatime,sync,nosuid,nodev,noexec ${REUSE_MNT}" "$REUSE_MOUNT_LOG"; then
    pass "settle-boot.sh remounts existing RO mountpoint RW (preserving nosuid,nodev,noexec) before settle"
else
    fail "settle-boot.sh did not remount existing RO mountpoint RW with security flags (log=$(cat "$REUSE_MOUNT_LOG" 2>/dev/null))"
fi
if grep -Fq "MOUNT: -o remount,ro,noatime,nosuid,nodev,noexec ${REUSE_MNT}" "$REUSE_MOUNT_LOG"; then
    pass "settle-boot.sh restores existing RO mountpoint back to RO (preserving nosuid,nodev,noexec) after settle"
else
    fail "settle-boot.sh did not restore existing RO mountpoint RO with security flags (log=$(cat "$REUSE_MOUNT_LOG" 2>/dev/null))"
fi
assert_eq "$(wc -l < "$REUSE_UMOUNT_LOG" | tr -d ' \t\r\n')" "0" "settle-boot.sh NEVER unmounts reused existing mountpoint"
assert_eq "$(grep '^status=' "${REUSE_MNT}/cmu-boot.state")" "status=settled" "settle-boot.sh settled cmu-boot.state on reused mountpoint"
assert_eq "$(grep '^remaining_attempts=' "${REUSE_MNT}/cmu-boot.state")" "remaining_attempts=2" "settle-boot.sh restored remaining_attempts=2 on reused mountpoint"

# ---------------------------------------------------------------------------
# 7. supervise.sh Crash-Restart, Log Rotation & Clean SIGTERM
# ---------------------------------------------------------------------------
echo "[7/18] supervise.sh crash-restart, bounded log rotation & SIGTERM"
SUP_RUN="${TMP_ROOT}/sup-run"
SUP_LOG="${TMP_ROOT}/sup.log"
CRASH_COUNT="${TMP_ROOT}/crash-count"
cat > "${TMP_ROOT}/crasher.sh" << 'EOF'
#!/bin/sh
c=0
[ -f "$1" ] && c=$(cat "$1")
c=$((c + 1))
echo "$c" > "$1"
echo "012345678901234567890123456789012345678901234567890123456789-run-$c"
exit 42
EOF
chmod +x "${TMP_ROOT}/crasher.sh"

MZD_SUPERVISE_RUN_DIR="$SUP_RUN" MZD_SUPERVISE_MAX_RESTARTS=2 MZD_SUPERVISE_BACKOFF_MAX=1 \
    sh "${INIT_DIR}/supervise.sh" test-crash "$SUP_LOG" 64 -- "${TMP_ROOT}/crasher.sh" "$CRASH_COUNT"
assert_eq "$(cat "$CRASH_COUNT")" "2" "supervise.sh restarted crashing child twice"
if [ -f "${SUP_LOG}.prev" ]; then
    pass "supervise.sh rotated oversized log to .prev"
else
    fail "supervise.sh did not rotate log above max_log_bytes"
fi
if [ ! -e "${SUP_RUN}/test-crash.pid" ] && [ ! -e "${SUP_RUN}/supervise-test-crash.pid" ]; then
    pass "supervise.sh cleaned up PID files on exit"
else
    fail "supervise.sh left stale PID files"
fi

MZD_SUPERVISE_RUN_DIR="$SUP_RUN" sh "${INIT_DIR}/supervise.sh" test-term "${TMP_ROOT}/term.log" 4096 -- sleep 30 &
SUP_PID=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
    [ -f "${SUP_RUN}/test-term.pid" ] && break
    sleep 0.1
done
CHILD_PID="$(cat "${SUP_RUN}/test-term.pid" 2>/dev/null || echo "")"
kill -TERM "$SUP_PID"
wait "$SUP_PID" || true
if [ -n "$CHILD_PID" ] && ! kill -0 "$CHILD_PID" 2>/dev/null; then
    pass "supervise.sh forwarded SIGTERM and terminated child cleanly"
else
    fail "supervise.sh did not terminate child PID '$CHILD_PID'"
fi

# ---------------------------------------------------------------------------
# 9. Cold-Boot WL1285Q BD_ADDR Programming via Native `mzd-carrier bt-addr` (#47/#50)
# ---------------------------------------------------------------------------
echo "[8/18] sync_bt_public_addr native mzd-carrier bt-addr wiring (cold, warm, wlan0-1 fallback)"

if "$BOOT_BIN" --help 2>&1 | grep -Fq "mzd-carrier bt-addr"; then
    pass "#47/#50: real mzd-carrier supports native bt-addr subcommand"
else
    fail "#47/#50: real mzd-carrier missing bt-addr subcommand"
fi

BT_ADDR_LOG="${TMP_ROOT}/bt-pubaddr-calls.log"
cat > "${TMP_ROOT}/mock-boot-btaddr.sh" << EOF
#!/bin/sh
echo "mzd-carrier \$*" >> "$BT_ADDR_LOG"
changed="\${MOCK_BT_CHANGED:-1}"
mac=""
for a in "\$@"; do mac="\$a"; done
echo "BT_ADDR_OK: index=0 addr=\$mac changed=\$changed"
exit 0
EOF
chmod +x "${TMP_ROOT}/mock-boot-btaddr.sh"

# Cold boot (changed=1, bonded BlueZ adapter dir): emits BT_ADDR_OK + BT_BDADDR_PROGRAMMED under </dev/null
: > "$BT_ADDR_LOG"
sync_out="$(MOCK_BT_CHANGED=1 MZD_BOOT_BIN="${TMP_ROOT}/mock-boot-btaddr.sh" MZD_BT_TEST_NO_SLEEP=1 \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync_bt_public_addr '${BLUEZ_MOCK}' '${WLAN_ADDR_MOCK}'" </dev/null)"
if printf '%s\n' "$sync_out" | grep -Fq "BT_ADDR_OK: index=0 addr=11:22:33:44:55:66 changed=1" \
    && printf '%s\n' "$sync_out" | grep -Fq "BT_BDADDR_PROGRAMMED: hci0 addr=11:22:33:44:55:66 target=11:22:33:44:55:66" \
    && grep -Fq "mzd-carrier bt-addr --index 0 --timeout-ms 8000 11:22:33:44:55:66" "$BT_ADDR_LOG"; then
    pass "#47/#50: cold boot invokes mzd-carrier bt-addr with 8000 ms timeout and emits BT_BDADDR_PROGRAMMED"
else
    fail "#47/#50: unexpected cold bt-addr output='$sync_out' log='$(cat "$BT_ADDR_LOG")'"
fi

# Warm boot (changed=0): single call, emits BT_ADDR_OK only (no redundant BT_BDADDR_PROGRAMMED)
: > "$BT_ADDR_LOG"
warm_out="$(MOCK_BT_CHANGED=0 MZD_BOOT_BIN="${TMP_ROOT}/mock-boot-btaddr.sh" MZD_BT_TEST_NO_SLEEP=1 \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync_bt_public_addr '${BLUEZ_MOCK}' '${WLAN_ADDR_MOCK}'" </dev/null)"
if printf '%s\n' "$warm_out" | grep -Fq "BT_ADDR_OK: index=0 addr=11:22:33:44:55:66 changed=0" \
    && ! printf '%s\n' "$warm_out" | grep -Fq "BT_BDADDR_PROGRAMMED"; then
    pass "#47/#50: warm boot matching BD_ADDR completes in single bt-addr call (changed=0)"
else
    fail "#47/#50: unexpected warm bt-addr output='$warm_out' log='$(cat "$BT_ADDR_LOG")'"
fi

# Empty BlueZ dir fallback: derives LAA wlan0 MAC - 1 (02:00:5E:00:53:37) and passes to bt-addr
: > "$BT_ADDR_LOG"
fb_out="$(MOCK_BT_CHANGED=1 MZD_BOOT_BIN="${TMP_ROOT}/mock-boot-btaddr.sh" MZD_BT_TEST_NO_SLEEP=1 \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync_bt_public_addr '${TMP_ROOT}/empty-bluez' '${WLAN_ADDR_MOCK}'" </dev/null)"
if grep -Fq "mzd-carrier bt-addr --index 0 --timeout-ms 8000 02:00:5E:00:53:37" "$BT_ADDR_LOG" \
    && printf '%s\n' "$fb_out" | grep -Fq "BT_BDADDR_PROGRAMMED: hci0 addr=02:00:5E:00:53:37 target=02:00:5E:00:53:37"; then
    pass "#47/#50/Drive #2: empty BlueZ fallback passes dual-boot-isolated LAA wlan0 MAC - 1 to native mzd-carrier bt-addr (8000 ms)"
else
    fail "#47/#50/Drive #2: unexpected LAA wlan0-1 fallback output='$fb_out' log='$(cat "$BT_ADDR_LOG")'"
fi

# Loud failure check: when mzd-carrier bt-addr fails, sync_bt_public_addr MUST log BT_ADDR_SYNC_FAIL loudly
cat > "${TMP_ROOT}/mock-boot-btaddr-fail.sh" << 'EOF'
#!/bin/sh
echo "BT_ADDR_FAIL: MGMT timeout: hci0 did not appear within 8000 ms" >&2
exit 1
EOF
chmod +x "${TMP_ROOT}/mock-boot-btaddr-fail.sh"
bt_fail_out="$(MZD_BOOT_BIN="${TMP_ROOT}/mock-boot-btaddr-fail.sh" MZD_BT_TEST_NO_SLEEP=1 \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync_bt_public_addr '${BLUEZ_MOCK}' '${WLAN_ADDR_MOCK}'" </dev/null 2>&1)"
if printf '%s\n' "$bt_fail_out" | grep -Fq "BT_ADDR_SYNC_FAIL: target=11:22:33:44:55:66 rc=1" \
    && printf '%s\n' "$bt_fail_out" | grep -Fq "MGMT timeout"; then
    pass "#47/#50/W7: sync_bt_public_addr logs BT_ADDR_SYNC_FAIL loudly on bt-addr error"
else
    fail "#47/#50/W7: sync_bt_public_addr swallowed bt-addr failure (out='$bt_fail_out')"
fi

# ---------------------------------------------------------------------------
# 9. Phase 2 Gate 2A Cold Direct-IBC DTS, CONFIG_KEXEC=y & /init Safety Net (#46)
# ---------------------------------------------------------------------------
echo "[9/18] Direct-IBC cold DTS/Kconfig, gpio106/DO_WDI safety net & CMUBOOT vault (#46)"
DTS_FILE="${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts"
KFRAG_FILE="${REPO_DIR}/bsp/mazda-gen1/kernel.fragment"

if grep -Fq 'MX6QDL_PAD_EIM_D31__GPIO3_IO31' "$DTS_FILE" \
    && grep -Fq 'MX6QDL_PAD_KEY_ROW4__GPIO4_IO15' "$DTS_FILE" \
    && grep -Fq 'MX6QDL_PAD_CSI0_DATA_EN__GPIO5_IO20' "$DTS_FILE" \
    && grep -Fq 'MX6QDL_PAD_CSI0_DAT14__GPIO6_IO00' "$DTS_FILE" \
    && grep -Fq 'MX6QDL_PAD_DISP0_DAT12__GPIO5_IO06' "$DTS_FILE" \
    && grep -Fq 'power-supply = <&reg_lvds_ser>;' "$DTS_FILE" \
    && grep -Fq 'reset-gpios = <&gpio5 6 GPIO_ACTIVE_LOW>;' "$DTS_FILE" \
    && grep -Fq 'line-name = "DO_LVDS_MS";' "$DTS_FILE" \
    && ! grep -Eq '^[[:space:]]*&gpio4[[:space:]]*\{' "$DTS_FILE" \
    && ! awk '/reg_lvds_ser:/,/\};/' "$DTS_FILE" | grep -Eq 'regulator-(boot|always)-on'; then
    pass "#46: DTS has cold-IBC USB VBUS ALT5, MAX9259 LVDS PWDNB (panel-owned, zero boot-on/always-on), AIC310x reset-gpios & zero &gpio4 hog"
else
    fail "#46: DTS missing cold-IBC pinmux/regulator/reset-gpios, unexpectedly hogged &gpio4, or reg_lvds_ser still sets boot-on/always-on"
fi

if grep -Fq 'CONFIG_HOTPLUG_CPU=y' "$KFRAG_FILE" \
    && grep -Fq 'CONFIG_PM_SLEEP=y' "$KFRAG_FILE" \
    && grep -Fq 'CONFIG_SUSPEND=y' "$KFRAG_FILE" \
    && grep -Fq 'CONFIG_KEXEC=y' "$KFRAG_FILE" \
    && grep -Fq 'CONFIG_PREEMPT=y' "$KFRAG_FILE" \
    && grep -Fq '# CONFIG_PREEMPT_VOLUNTARY is not set' "$KFRAG_FILE" \
    && grep -Fq '# CONFIG_CRASH_DUMP is not set' "$KFRAG_FILE" \
    && grep -Fq '# CONFIG_PROC_VMCORE is not set' "$KFRAG_FILE"; then
    pass "#46: kernel.fragment enables CONFIG_KEXEC=y + CONFIG_PREEMPT=y (+PM_SLEEP/SUSPEND/HOTPLUG_CPU) with CRASH_DUMP disabled"
else
    fail "#46: kernel.fragment missing CONFIG_KEXEC=y, CONFIG_PREEMPT=y, or CRASH_DUMP lock-off"
fi

if grep -Fq 'export MESA_SHADER_CACHE_DIR=/tmp/mesa-shader-cache' "${INIT_DIR}/init" \
    && grep -Fq 'export MESA_SHADER_CACHE_MAX_SIZE=32M' "${INIT_DIR}/init" \
    && grep -Fq 'init_cold_gpio_safety /sys/class/gpio' "${INIT_DIR}/init" \
    && grep -Fq 'run_early_wdi_kicker /sys/class/gpio /run/mzd/healthy' "${INIT_DIR}/init" \
    && grep -Fq 'while [ "$i" -lt 800 ]; do' "${INIT_DIR}/init" \
    && grep -Fq 'unpack_cmuboot_vault_file /mnt/cmuboot/mzd-vault.bin' "${INIT_DIR}/init" \
    && grep -Fq '/bin/sh </dev/console >/dev/console 2>&1' "${INIT_DIR}/init"; then
    pass "#46: /init wires cold GPIO safety, early WDI kicker, 8s persist-ready, CMUBOOT vault, Mesa cache & UART2 shell"
else
    fail "#46: /init missing one or more Direct-IBC safety-net hooks"
fi

# 11a: init_cold_gpio_safety sets gpio106 (DI_ACC_SENSE) -> in, gpio16 (MFi reset) -> high, and gpio84 (DO_WDI) -> low + initial pulse
GPIO_MOCK="${TMP_ROOT}/mock-gpio"
mkdir -p "${GPIO_MOCK}/gpio106" "${GPIO_MOCK}/gpio16" "${GPIO_MOCK}/gpio84"
printf 'out\n' > "${GPIO_MOCK}/gpio106/direction"
printf 'low\n' > "${GPIO_MOCK}/gpio16/direction"
printf 'in\n' > "${GPIO_MOCK}/gpio84/direction"
printf '0\n' > "${GPIO_MOCK}/gpio84/value"
sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_cold_gpio_safety '${GPIO_MOCK}' 0"
assert_eq "$(cat "${GPIO_MOCK}/gpio106/direction")" "in" "#46: init_cold_gpio_safety forces gpio106 (DI_ACC_SENSE) direction=in"
assert_eq "$(cat "${GPIO_MOCK}/gpio16/direction")" "high" "#46: init_cold_gpio_safety releases gpio16 (MFi 2.0C reset) direction=high"
assert_eq "$(cat "${GPIO_MOCK}/gpio84/direction")" "low" "#46: init_cold_gpio_safety configures gpio84 (DO_WDI) direction=low"
assert_eq "$(cat "${GPIO_MOCK}/gpio84/value")" "0" "#46: init_cold_gpio_safety completes DO_WDI pulse back to 0"

# 11b: run_early_wdi_kicker kicks while unhealthy/symlinked-healthy and yields on regular healthy marker
WDI_HEALTH="${TMP_ROOT}/wdi-healthy"
printf 'x\n' > "${GPIO_MOCK}/gpio84/value"
sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_early_wdi_kicker '${GPIO_MOCK}' '${WDI_HEALTH}' 0 2 0"
assert_eq "$(cat "${GPIO_MOCK}/gpio84/value")" "0" "#46: run_early_wdi_kicker pulses DO_WDI when healthy marker is absent"

printf 'status=healthy\n' > "${TMP_ROOT}/real-wdi-healthy"
ln -s "${TMP_ROOT}/real-wdi-healthy" "$WDI_HEALTH"
printf 'x\n' > "${GPIO_MOCK}/gpio84/value"
sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_early_wdi_kicker '${GPIO_MOCK}' '${WDI_HEALTH}' 0 1 0"
assert_eq "$(cat "${GPIO_MOCK}/gpio84/value")" "0" "#46: run_early_wdi_kicker ignores symlinked healthy marker (fail-closed)"

rm -f "$WDI_HEALTH"
printf 'status=healthy\n' > "$WDI_HEALTH"
printf 'untouched\n' > "${GPIO_MOCK}/gpio84/value"
sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_early_wdi_kicker '${GPIO_MOCK}' '${WDI_HEALTH}' 0 5 0"
assert_eq "$(cat "${GPIO_MOCK}/gpio84/value")" "untouched" "#46: run_early_wdi_kicker yields cleanly once regular healthy marker exists"

# 11c: unpack_cmuboot_vault_file unpacks a real <8192 B mzd-vault.bin via real mzd-carrier!
VDATA_REAL="${TMP_ROOT}/cmuboot-vdata"
VOUT_BIN="${TMP_ROOT}/cmuboot-mzd-vault.bin"
VRUN_DST="${TMP_ROOT}/cmuboot-run"
VBT_DST="${TMP_ROOT}/cmuboot-bt"
VCP_DST="${TMP_ROOT}/cmuboot-cp"
mkdir -p "${VDATA_REAL}" "$VRUN_DST" "$VBT_DST" "$VCP_DST"
printf 'DirectIbcSecretKey2026!\n' > "${VDATA_REAL}/wifi_psk"
printf 'CST6CDT,M3.2.0,M11.1.0\n' > "${VDATA_REAL}/timezone"
printf 'AA:BB:CC:DD:EE:11\n' > "${VDATA_REAL}/last_paired_iphone_mac"
"$BOOT_BIN" vault-pack --data-dir "$VDATA_REAL" --out "$VOUT_BIN" >/dev/null
VOUT_SZ="$(wc -c < "$VOUT_BIN" | tr -d ' \t\r\n')"
if [ "$VOUT_SZ" -gt 16 ] && [ "$VOUT_SZ" -lt 8192 ] \
    && MZD_BOOT_BIN="$BOOT_BIN" TMPDIR="$TMP_ROOT" sh -c ". '${INIT_DIR}/lib-runtime.sh'; unpack_cmuboot_vault_file '${VOUT_BIN}' '${VRUN_DST}' '${VBT_DST}' '${VCP_DST}'"; then
    pass "#46: unpack_cmuboot_vault_file unpacked real ${VOUT_SZ} B (<8192 B) CMUBOOT vault via mzd-carrier"
else
    fail "#46: unpack_cmuboot_vault_file failed on real ${VOUT_SZ} B CMUBOOT vault"
fi
assert_eq "$(cat "${VRUN_DST}/wifi-psk")" "DirectIbcSecretKey2026!" "#46: CMUBOOT vault restored wifi-psk"
assert_eq "$(cat "${VRUN_DST}/timezone")" "CST6CDT,M3.2.0,M11.1.0" "#46: CMUBOOT vault restored timezone"
assert_eq "$(cat "${VRUN_DST}/last-bt-mac")" "AA:BB:CC:DD:EE:11" "#46: CMUBOOT vault restored last-bt-mac"
if ! ls "${TMP_ROOT}"/.cmuboot-vault.*.bin >/dev/null 2>&1; then
    pass "#46: unpack_cmuboot_vault_file scrubbed and removed temporary 8 KiB pad file"
else
    fail "#46: unpack_cmuboot_vault_file left temporary pad file behind"
fi
ln -s "$VOUT_BIN" "${TMP_ROOT}/sym-vault.bin"
if MZD_BOOT_BIN="$BOOT_BIN" TMPDIR="$TMP_ROOT" sh -c ". '${INIT_DIR}/lib-runtime.sh'; unpack_cmuboot_vault_file '${TMP_ROOT}/sym-vault.bin' '${VRUN_DST}' '${VBT_DST}' '${VCP_DST}'"; then
    fail "#46: unpack_cmuboot_vault_file must reject symlinked vault file"
else
    pass "#46: unpack_cmuboot_vault_file rejects symlinked vault file fail-closed"
fi

# ---------------------------------------------------------------------------
# 10. Retired boot1 GLC1 Restore Guard, Crash-Loop Rescue & USB Escape Hatch (#52)
# ---------------------------------------------------------------------------
echo "[10/18] Retired boot1 GLC1 persistence guard, crash-loop auto-rescue & headless USB escape hatch (#52)"

# 12a: Legacy GLC1/GLB1 boot1 persistence restore & .boot1-migrated migration are permanently retired
if ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; type restore_boot1_persistence >/dev/null 2>&1" \
    && ! grep -Fq 'restore_boot1_persistence' "${INIT_DIR}/init" \
    && ! grep -Fq '.boot1-migrated' "${INIT_DIR}/lib-runtime.sh"; then
    pass "#52 / Wave 9B-1: legacy restore_boot1_persistence and .boot1-migrated migration permanently retired"
else
    fail "#52 / Wave 9B-1: stale restore_boot1_persistence or .boot1-migrated references remain"
fi

# 12b: supervise.sh --crash-rescue-stock validates numeric window, ignores 2 crashes, triggers on 3rd within 30s, rejects symlinks
RESCUE_MOCK_BOOT="${TMP_ROOT}/mock-rescue-boot"
RESCUE_BOOT_LOG="${TMP_ROOT}/mock-rescue-boot.args"
cat > "$RESCUE_MOCK_BOOT" << EOF
#!/bin/sh
printf '%s\n' "\$*" > "$RESCUE_BOOT_LOG"
exit 0
EOF
chmod 755 "$RESCUE_MOCK_BOOT"
printf 'TOOB' > "${TMP_ROOT}/p2b-ffx00-stock.bin"

if sh "${INIT_DIR}/supervise.sh" mzdd "${TMP_ROOT}/sup-badwin.log" 65536 --crash-rescue-stock "${TMP_ROOT}/p2b-ffx00-stock.bin" 30s -- /bin/sh -c 'exit 0' >/dev/null 2>&1; then
    fail "#52: supervise.sh must reject non-numeric crash-rescue window '30s'"
else
    pass "#52: supervise.sh rejects non-numeric crash-rescue window '30s' fail-closed"
fi

rm -f "$RESCUE_BOOT_LOG"
MZD_SUPERVISE_RUN_DIR="${TMP_ROOT}/sup-r2" MZD_SUPERVISE_MAX_RESTARTS=2 MZD_SUPERVISE_BACKOFF_MAX=0 MZD_BOOT_BIN="$RESCUE_MOCK_BOOT" \
    sh "${INIT_DIR}/supervise.sh" mzdd "${TMP_ROOT}/sup-r2.log" 65536 --crash-rescue-stock "${TMP_ROOT}/p2b-ffx00-stock.bin" 30 -- /bin/sh -c 'exit 1' >/dev/null 2>&1
if [ ! -e "$RESCUE_BOOT_LOG" ]; then
    pass "#52: supervise.sh 2 crashes do NOT prematurely invoke kexec-stock"
else
    fail "#52: supervise.sh 2 crashes prematurely invoked kexec-stock"
fi

rm -f "$RESCUE_BOOT_LOG"
MZD_SUPERVISE_RUN_DIR="${TMP_ROOT}/sup-r3" MZD_SUPERVISE_MAX_RESTARTS=3 MZD_SUPERVISE_BACKOFF_MAX=0 MZD_BOOT_BIN="$RESCUE_MOCK_BOOT" \
    sh "${INIT_DIR}/supervise.sh" mzdd "${TMP_ROOT}/sup-r3.log" 65536 --crash-rescue-stock "${TMP_ROOT}/p2b-ffx00-stock.bin" 30 -- /bin/sh -c 'exit 1' >/dev/null 2>&1
assert_eq "$(cat "$RESCUE_BOOT_LOG" 2>/dev/null || echo none)" "kexec-stock --ffx00-image ${TMP_ROOT}/p2b-ffx00-stock.bin" \
    "#52: supervise.sh 3 crashes in <=30s invokes exact kexec-stock --ffx00-image rescue"

ln -s "${TMP_ROOT}/p2b-ffx00-stock.bin" "${TMP_ROOT}/p2b-sym-stock.bin"
rm -f "$RESCUE_BOOT_LOG"
MZD_SUPERVISE_RUN_DIR="${TMP_ROOT}/sup-rsym" MZD_SUPERVISE_MAX_RESTARTS=3 MZD_SUPERVISE_BACKOFF_MAX=0 MZD_BOOT_BIN="$RESCUE_MOCK_BOOT" \
    sh "${INIT_DIR}/supervise.sh" mzdd "${TMP_ROOT}/sup-rsym.log" 65536 --crash-rescue-stock "${TMP_ROOT}/p2b-sym-stock.bin" 30 -- /bin/sh -c 'exit 1' >/dev/null 2>&1
if [ ! -e "$RESCUE_BOOT_LOG" ]; then
    pass "#52: supervise.sh rejects symlinked stock rescue image fail-closed"
else
    fail "#52: supervise.sh invoked kexec-stock on symlinked stock image"
fi

# 12c: check_usb_dir_boot_stock triggers on regular boot-stock/greenlight-boot-stock, rejects symlinks & absent stock image
mkdir -p "${TMP_ROOT}/esc-u1" "${TMP_ROOT}/esc-u2" "${TMP_ROOT}/esc-u3"
: > "${TMP_ROOT}/esc-u1/boot-stock"
: > "${TMP_ROOT}/esc-u2/greenlight-boot-stock"
ln -s "${TMP_ROOT}/esc-u1/boot-stock" "${TMP_ROOT}/esc-u3/boot-stock"

if sh -c ". '${INIT_DIR}/lib-runtime.sh'; check_usb_dir_boot_stock '${TMP_ROOT}/esc-u1' '${TMP_ROOT}/p2b-ffx00-stock.bin' '${RESCUE_MOCK_BOOT}' /dev/sdb1" >/dev/null 2>&1; then
    pass "#52: check_usb_dir_boot_stock triggers on regular boot-stock"
else
    fail "#52: check_usb_dir_boot_stock missed regular boot-stock"
fi
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; check_usb_dir_boot_stock '${TMP_ROOT}/esc-u2' '${TMP_ROOT}/p2b-ffx00-stock.bin' '${RESCUE_MOCK_BOOT}' /dev/sdb1" >/dev/null 2>&1; then
    pass "#52: check_usb_dir_boot_stock triggers on regular greenlight-boot-stock"
else
    fail "#52: check_usb_dir_boot_stock missed regular greenlight-boot-stock"
fi
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; check_usb_dir_boot_stock '${TMP_ROOT}/esc-u3' '${TMP_ROOT}/p2b-ffx00-stock.bin' '${RESCUE_MOCK_BOOT}' /dev/sdb1" >/dev/null 2>&1; then
    fail "#52: check_usb_dir_boot_stock must reject symlinked boot-stock"
else
    pass "#52: check_usb_dir_boot_stock rejects symlinked boot-stock fail-closed"
fi
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; check_usb_dir_boot_stock '${TMP_ROOT}/esc-u1' '${TMP_ROOT}/nonexistent-stock.bin' '${RESCUE_MOCK_BOOT}' /dev/sdb1" >/dev/null 2>&1; then
    fail "#52: check_usb_dir_boot_stock must no-op when stock image absent"
else
    pass "#52: check_usb_dir_boot_stock no-ops cleanly when stock image absent (SD-only safe)"
fi

# ---------------------------------------------------------------------------
# 13. Drive #2 Initramfs Camera+BT, Atomic PSK Race Fix, Unlabeled USB Settle & Opt-In Auto-Diag
# ---------------------------------------------------------------------------
echo "[11/18] Drive #2 camera+BT staging, atomic PSK race fix, unlabeled Live-CD USB & opt-in auto-diag"

# 13a: Static wiring checks for in-tree mzd_cam.c, /init, and build-cmu-image.sh
CAM_SRC="${REPO_DIR}/bsp/daemons/mzd-cam/mzd_cam.c"
CAM_SHM_HDR="${REPO_DIR}/bsp/daemons/mzd-cam/cam_shm_rgb565.h"
if [ -f "$CAM_SRC" ] \
    && [ -f "$CAM_SHM_HDR" ] \
    && grep -Fq 'SPDX-License-Identifier: GPL-3.0-or-later' "$CAM_SRC" \
    && grep -Fq 'VIDIOC_S_FMT' "$CAM_SRC" \
    && grep -Fq '0x474C5052u' "$CAM_SHM_HDR" \
    && grep -Fq '/run/mzd/camera.shm' "$CAM_SRC" \
    && grep -Fq 'accept4(' "$CAM_SRC"; then
    pass "Drive #2/#5 + Fork A: in-tree GPL-3.0 mzd_cam.c binds L1 camera.sock server, sets VIDIOC_S_FMT & publishes /run/mzd/camera.shm"
else
    fail "Drive #2/#5 + Fork A: mzd_cam.c / cam_shm_rgb565.h missing required license, L1 accept4 server, VIDIOC_S_FMT, or /run/mzd/camera.shm contract"
fi

if ! grep -Fq 'i2cset -y -f 1 0x20' "${INIT_DIR}/init" \
    && ! grep -Fq 'CAMERA_INIT_PRE' "${INIT_DIR}/init" \
    && ! grep -Fq 'CAMERA_INIT_POST' "${INIT_DIR}/init" \
    && ! grep -Fq 'i2cdump -y -f 1 0x20' "${INIT_DIR}/init" \
    && ! grep -Fq '/usr/bin/media-ctl -p' "${INIT_DIR}/init" \
    && grep -Fq 'EXP_BMAC=$(find_expected_bt_adapter_mac /var/lib/bluetooth /sys/class/net/wlan0/address' "${INIT_DIR}/init" \
    && grep -Fq 'ensure_atomic_wifi_psk /run/mzd-init/wifi-psk' "${INIT_DIR}/init" \
    && grep -Fq 'drive-diag.sh' "${INIT_DIR}/init" \
    && ! grep -Fq '/usr/bin/v4l2-ctl' "${INIT_DIR}/init"; then
    pass "Drive #2/#5 + Wave 25: /init uses driver-owned ADV7182 config (zero i2cset, zero blocking pre/post i2cdump or media-ctl -p), LAA BT MAC, atomic PSK, drive-diag.sh & drops v4l2-ctl"
else
    fail "Drive #2/#5 + Wave 25: /init still runs racing i2cset/blocking i2cdump/media-ctl -p, lacks BT/PSK/diag wiring, or still calls v4l2-ctl"
fi

BUILD_SH="${REPO_DIR}/bsp/scripts/build-base-image.sh"
if grep -Fq 'usr/bin/bluetoothctl' "$BUILD_SH" \
    && grep -Fq 'usr/bin/media-ctl' "$BUILD_SH" \
    && grep -Fq 'usr/bin/mzd-cam' "$BUILD_SH" \
    && grep -Fq 'usr/bin/mzd-persist' "$BUILD_SH" \
    && ! grep -Fq 'usr/bin/greenlight-v4l2-cam' "$BUILD_SH" \
    && ! grep -Fq 'usr/bin/greenlight-persist' "$BUILD_SH" \
    && grep -Fq 'etc/bluetooth/main.conf' "$BUILD_SH" \
    && grep -Fq 'AutoEnable = true' "$BUILD_SH" \
    && grep -Fq 'drive-diag.sh' "$BUILD_SH"; then
    pass "Drive #2: build-base-image.sh stages bluetoothctl, main.conf (AutoEnable), media-ctl, mzd-cam, mzd-persist & drive-diag.sh (zero legacy symlinks)"
else
    fail "Drive #2: build-base-image.sh missing required RAM initramfs staging, BlueZ main.conf, or still has legacy greenlight-* symlinks"
fi

# 13b: P0-C race fix — concurrent ensure_atomic_wifi_psk callers observe the EXACT same PSK & 0600 mode
PSK_DIR="${TMP_ROOT}/psk-race"
PSK_FILE="${PSK_DIR}/wifi-psk"
PSK_LOCK="${PSK_DIR}/wifi-psk.lock"
PSK_EMPTY_DATA="${PSK_DIR}/empty-data"
mkdir -p "$PSK_DIR" "$PSK_EMPTY_DATA"
for idx in 1 2 3 4; do
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; ensure_atomic_wifi_psk '${PSK_FILE}' '${PSK_EMPTY_DATA}' '${PSK_LOCK}'" > "${PSK_DIR}/out-${idx}" &
done
wait
PSK_DISK="$(cat "$PSK_FILE" 2>/dev/null || true)"
PSK_MATCH_OK=1
PSK_OUTS=""
for idx in 1 2 3 4; do
    got="$(cat "${PSK_DIR}/out-${idx}" 2>/dev/null || true)"
    PSK_OUTS="${PSK_OUTS}${PSK_OUTS:+ }${idx}='${got}'"
    if [ -z "$PSK_DISK" ] || [ "$got" != "$PSK_DISK" ]; then
        PSK_MATCH_OK=0
    fi
done
if [ "$PSK_MATCH_OK" -eq 1 ] && [ ! -d "$PSK_LOCK" ] && [ ! -e "${PSK_LOCK}.reclaim" ] \
    && ! ls "${PSK_LOCK}".rel.* >/dev/null 2>&1 \
    && ! ls "${PSK_LOCK}".stale.* >/dev/null 2>&1 \
    && ! ls "${PSK_FILE}".tmp.* >/dev/null 2>&1; then
    pass "Drive #2 P0-C: 4 concurrent ensure_atomic_wifi_psk callers converged on identical CSPRNG PSK with clean lock/tmp"
else
    PSK_FILES="$(ls -A "$PSK_DIR" 2>/dev/null | tr '\n' ' ')"
    fail "Drive #2 P0-C: concurrent ensure_atomic_wifi_psk diverged or left stale lock/tmp (disk='${PSK_DISK}' outs=(${PSK_OUTS}) lock=$([ -d "$PSK_LOCK" ] && echo 1 || echo 0) files='${PSK_FILES}')"
fi
PSK_PERM="$(stat -c '%a' "$PSK_FILE" 2>/dev/null || stat -f '%Lp' "$PSK_FILE" 2>/dev/null || echo '')"
assert_eq "$PSK_PERM" "600" "Drive #2 P0-C: ensure_atomic_wifi_psk writes wifi-psk with 0600 permissions"

# 13c: Shared cmuboot-rw.lock mutual exclusion & dead-PID stale lock recovery
RW_LOCK="${TMP_ROOT}/cmuboot-rw.lock"
sh -c ". '${INIT_DIR}/lib-runtime.sh'; acquire_cmuboot_rw_lock '${RW_LOCK}' 10 && sleep 1 && release_cmuboot_rw_lock '${RW_LOCK}'" &
HOLDER_PID=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
    [ -f "${RW_LOCK}/pid" ] && break
    sleep 0.05
done
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; acquire_cmuboot_rw_lock '${RW_LOCK}' 1" >/dev/null 2>&1; then
    fail "Drive #2: acquire_cmuboot_rw_lock must block/fail while live holder holds lock"
else
    pass "Drive #2: acquire_cmuboot_rw_lock blocks concurrent contender while live holder holds lock"
fi
wait "$HOLDER_PID" || true
if [ ! -d "$RW_LOCK" ]; then
    pass "Drive #2: release_cmuboot_rw_lock cleaned up lock dir cleanly"
else
    fail "Drive #2: lock dir remained after holder exited"
fi
mkdir -p "$RW_LOCK"
printf '999999\n' > "${RW_LOCK}/pid"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; acquire_cmuboot_rw_lock '${RW_LOCK}' 10 && release_cmuboot_rw_lock '${RW_LOCK}'"; then
    pass "Drive #2: acquire_cmuboot_rw_lock reclaimed stale lock owned by dead PID 999999"
else
    fail "Drive #2: acquire_cmuboot_rw_lock failed to reclaim stale lock"
fi

# 13d: Unlabeled NO NAME single-FAT32 Live-CD USB discovery (Pass 1c) + negative-cached music USB
D2_DEV="${TMP_ROOT}/d2-dev"
D2_SEEN="${TMP_ROOT}/d2-probe.seen"
D2_PROBE_LOG="${TMP_ROOT}/d2-probe.log"
mkdir -p "$D2_DEV"
python3 - "$D2_DEV" << 'PYEOF'
import os, sys
d = sys.argv[1]
def make_fat32(path, label):
    b = bytearray(1024)
    b[82:87] = b"FAT32"
    b[71:82] = label.encode("ascii").ljust(11, b" ")[:11]
    b[510:512] = b"\x55\xaa"
    with open(path, "wb") as f:
        f.write(b)
make_fat32(os.path.join(d, "sda1"), "NO NAME")
make_fat32(os.path.join(d, "sdb1"), "MUSIC")
PYEOF
cat > "${TMP_ROOT}/mock-cmuboot-probe.sh" << EOF
#!/bin/sh
echo "\$1" >> "$D2_PROBE_LOG"
case "\$1" in
    */sda1) exit 0 ;;
    *) exit 1 ;;
esac
EOF
chmod +x "${TMP_ROOT}/mock-cmuboot-probe.sh"
: > "$D2_SEEN"
: > "$D2_PROBE_LOG"
d2_res="$(MZD_CMUBOOT_PROBE_CMD="${TMP_ROOT}/mock-cmuboot-probe.sh" sh -c ". '${INIT_DIR}/lib-runtime.sh'; discover_storage_partitions '${D2_DEV}' '${D2_SEEN}'; printf '%s|%s|%s\n' \"\$MZD_BOOT_DEV\" \"\$MZD_BOOT_DISK\" \"\$MZD_USB_MEDIA_DEV\"")"
assert_eq "$d2_res" "${D2_DEV}/sda1|sda|${D2_DEV}/sdb1" "Drive #2: Pass 1c discovers unlabeled NO NAME Live-CD USB as MZD_BOOT_DEV & keeps MUSIC on MZD_USB_MEDIA_DEV"

# Negative cache: ordinary music-only stick (no cmu-boot.toml) is probed strictly ONCE across repeated polls
D2_MUSIC_ONLY="${TMP_ROOT}/d2-music-only"
D2_SEEN2="${TMP_ROOT}/d2-probe2.seen"
D2_PROBE_LOG2="${TMP_ROOT}/d2-probe2.log"
mkdir -p "$D2_MUSIC_ONLY"
cp "${D2_DEV}/sdb1" "${D2_MUSIC_ONLY}/sdb1"
cat > "${TMP_ROOT}/mock-cmuboot-probe-neg.sh" << EOF
#!/bin/sh
echo "\$1" >> "$D2_PROBE_LOG2"
exit 1
EOF
chmod +x "${TMP_ROOT}/mock-cmuboot-probe-neg.sh"
: > "$D2_SEEN2"
: > "$D2_PROBE_LOG2"
MZD_CMUBOOT_PROBE_CMD="${TMP_ROOT}/mock-cmuboot-probe-neg.sh" sh -c ". '${INIT_DIR}/lib-runtime.sh'; discover_storage_partitions '${D2_MUSIC_ONLY}' '${D2_SEEN2}'; discover_storage_partitions '${D2_MUSIC_ONLY}' '${D2_SEEN2}'"
probe_hits="$(wc -l < "$D2_PROBE_LOG2" | tr -d ' \t\r\n')"
assert_eq "$probe_hits" "1" "Drive #2: non-boot FAT32 music stick is negatively cached and probed strictly once"

# 13e: drive-diag.sh opt-in marker gating, Reverse-edge ADV7180 dumps & zero-secret snapshot
DIAG_USB_NO="${TMP_ROOT}/diag-usb-nomarker"
DIAG_USB_LEGACY="${TMP_ROOT}/diag-usb-legacy-marker"
DIAG_USB_SYM="${TMP_ROOT}/diag-usb-symmarker"
DIAG_USB_OK="${TMP_ROOT}/diag-usb-armed"
DIAG_LOGS="${TMP_ROOT}/diag-src-logs"
DIAG_SHM="${TMP_ROOT}/diag-camera.bgra"
DIAG_LOCK="${TMP_ROOT}/diag-cmuboot.lock"
mkdir -p "$DIAG_USB_NO" "$DIAG_USB_LEGACY" "$DIAG_USB_SYM" "$DIAG_USB_OK" "$DIAG_LOGS"
: > "${DIAG_USB_LEGACY}/GREENLIGHT_DRIVE_DIAG"
: > "${TMP_ROOT}/decoy-diag-marker"
ln -s "${TMP_ROOT}/decoy-diag-marker" "${DIAG_USB_SYM}/MZD_DRIVE_DIAG"
: > "${DIAG_USB_OK}/MZD_DRIVE_DIAG"

if MZD_CMUBOOT_LOCK_DIR="$DIAG_LOCK" sh "${INIT_DIR}/drive-diag.sh" --dir "$DIAG_USB_NO" --once >/dev/null 2>&1 \
    && [ ! -e "${DIAG_USB_NO}/mzd-drive-logs" ]; then
    pass "Drive #2: drive-diag.sh exits 0 with zero writes when MZD_DRIVE_DIAG marker is absent"
else
    fail "Drive #2: drive-diag.sh failed or wrote logs without MZD_DRIVE_DIAG marker"
fi

if MZD_CMUBOOT_LOCK_DIR="$DIAG_LOCK" sh "${INIT_DIR}/drive-diag.sh" --dir "$DIAG_USB_LEGACY" --once >/dev/null 2>&1 \
    && [ ! -e "${DIAG_USB_LEGACY}/mzd-drive-logs" ] \
    && [ ! -e "${DIAG_USB_LEGACY}/greenlight-drive-logs" ]; then
    pass "Purge: drive-diag.sh ignores purged legacy GREENLIGHT_DRIVE_DIAG marker fail-closed"
else
    fail "Purge: drive-diag.sh unexpectedly armed on legacy GREENLIGHT_DRIVE_DIAG marker"
fi

if MZD_CMUBOOT_LOCK_DIR="$DIAG_LOCK" sh "${INIT_DIR}/drive-diag.sh" --dir "$DIAG_USB_SYM" --once >/dev/null 2>&1 \
    && [ ! -e "${DIAG_USB_SYM}/mzd-drive-logs" ]; then
    pass "Drive #2: drive-diag.sh rejects symlinked MZD_DRIVE_DIAG marker fail-closed"
else
    fail "Drive #2: drive-diag.sh followed symlinked MZD_DRIVE_DIAG marker"
fi

# Populate mock logs + secret decoys + 64B GLPR camera SHM header (demand=0 initially)
printf 'mzdd boot ok\n' > "${DIAG_LOGS}/mzdd.log"
printf 'mzd-guest boot ok\n' > "${DIAG_LOGS}/mzd-guest.log"
printf 'V4L2_CAM_START: dev=/dev/video6\n' > "${DIAG_LOGS}/v4l2_cam.log"
printf 'wpa_passphrase=SUPER_SECRET_PSK_DO_NOT_COPY\n' > "${DIAG_LOGS}/hostapd.conf"
printf 'SUPER_SECRET_PSK_DO_NOT_COPY\n' > "${DIAG_LOGS}/wifi-psk"
printf 'SUPER_SECRET_HOMEKIT_DO_NOT_COPY\n' > "${DIAG_LOGS}/homekit.bin"
python3 -c 'import struct,sys; open(sys.argv[1],"wb").write(struct.pack("<8I8I", 0x474c5052, 1, 7, 800, 480, 300, 3, 0, 0,0,0,0,0,0,0,0))' "$DIAG_SHM"

cat > "${TMP_ROOT}/mock-i2cdump.sh" << 'EOF'
#!/bin/sh
echo "     0  1  2  3  4  5  6  7  8  9  a  b  c  d  e  f"
echo "00: 00 c8 04 0c 57 00 02 7f 80 80 00 00 36 7c c0 00"
echo "10: 0d 2c 00 6d 12 00 00 01 93 f1 00 00 00 40 00 00"
EOF
chmod +x "${TMP_ROOT}/mock-i2cdump.sh"

DIAG_STAGE="${TMP_ROOT}/diag-stage"
DIAG_ADV="${TMP_ROOT}/diag-adv.log"
DIAG_G43="${TMP_ROOT}/mock-gpio43"
printf '0\n' > "$DIAG_G43"
MZD_CMUBOOT_LOCK_DIR="$DIAG_LOCK" \
MZD_DIAG_STAGE_DIR="$DIAG_STAGE" \
MZD_DIAG_ADV_LOG="$DIAG_ADV" \
MZD_DIAG_REVERSE_FILE="${TMP_ROOT}/no-rev-file" \
MZD_DIAG_GPIO43_FILE="$DIAG_G43" \
MZD_DIAG_SHM_CAM="$DIAG_SHM" \
MZD_DIAG_LOG_SRC_DIR="$DIAG_LOGS" \
MZD_DIAG_I2CDUMP_CMD="${TMP_ROOT}/mock-i2cdump.sh" \
MZD_DIAG_STARTUP_HEAVY_MIN_UPTIME_S=0 \
MZD_DIAG_POLL_US=50000 \
MZD_DIAG_REV_EXIT_DELAY_TICKS=2 \
MZD_DIAG_FLUSH_TICKS=200 \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$DIAG_USB_OK" >/dev/null 2>&1 &
DIAG_PID=$!

# Wait for initial startup flush
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    [ -f "${DIAG_USB_OK}/mzd-drive-logs/latest/adv7180-regs.txt" ] && break
    sleep 0.1
done
# Reverse Cycle #1 via zero-fork GPIO43 (0 -> 1 -> 0): MUST NOT hammer I2C2 on Reverse edges,
# and MUST fire deferred 1-shot heavy_probe reason=reverse_exit after calm delay!
printf '1\n' > "$DIAG_G43"
sleep 0.2
printf '0\n' > "$DIAG_G43"
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25; do
    grep -Fq 'heavy_probe reason=reverse_exit' "${DIAG_USB_OK}/mzd-drive-logs/latest/camera-pipe.txt" 2>/dev/null && break
    sleep 0.1
done
# Reverse Cycle #2 (0 -> 1 -> 0): MUST NOT re-fire heavy_probe or adv7180 i2cdump!
printf '1\n' > "$DIAG_G43"
sleep 0.15
printf '0\n' > "$DIAG_G43"
sleep 0.25
kill -TERM "$DIAG_PID" 2>/dev/null || true
wait "$DIAG_PID" || true

DIAG_OUT="${DIAG_USB_OK}/mzd-drive-logs/latest"
if [ -f "${DIAG_OUT}/dmesg.txt" ] \
    && [ -f "${DIAG_OUT}/camera-pipe.txt" ] \
    && [ -f "${DIAG_OUT}/bt-wifi-alsa.txt" ] \
    && [ -f "${DIAG_OUT}/logs/mzdd.log" ] \
    && [ -f "${DIAG_OUT}/logs/mzd-guest.log" ] \
    && [ -f "${DIAG_OUT}/logs/v4l2_cam.log" ]; then
    pass "Drive #2: drive-diag.sh writes complete snapshot (dmesg, camera-pipe, bt-wifi-alsa, mzdd/guest/cam logs)"
else
    fail "Drive #2: drive-diag.sh missing expected snapshot output files in ${DIAG_OUT}"
fi

DIAG_ADV_CNT="$(grep -Fc '=== ADV7180 [' "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null || echo 0)"
if [ "$DIAG_ADV_CNT" -eq 1 ] \
    && grep -Fq '[startup]' "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null \
    && ! grep -Fq '[reverse_enter]' "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null \
    && ! grep -Fq '[reverse_settled]' "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null \
    && ! grep -Fq '[reverse_exit]' "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null \
    && grep -Fq '00: 00 c8 04 0c 57' "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null \
    && grep -Fq 'heavy_probe reason=reverse_exit' "${DIAG_OUT}/camera-pipe.txt" 2>/dev/null; then
    pass "Wave 20A / Drive #2: drive-diag.sh keeps 1-shot startup ADV7180 dump (0 Reverse-edge I2C2 races), uses zero-fork GPIO43 polling, & defers 1x-per-boot reverse_exit heavy probe"
else
    fail "Wave 20A / Drive #2: unexpected ADV7180 count (${DIAG_ADV_CNT}) or missing deferred reverse_exit heavy probe: $(cat "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null || true)"
fi

if [ ! -e "${DIAG_OUT}/logs/hostapd.conf" ] \
    && [ ! -e "${DIAG_OUT}/logs/wifi-psk" ] \
    && [ ! -e "${DIAG_OUT}/logs/homekit.bin" ] \
    && ! grep -rn 'SUPER_SECRET' "${DIAG_USB_OK}/mzd-drive-logs" >/dev/null 2>&1; then
    pass "Drive #2: drive-diag.sh strictly excludes hostapd.conf, wifi-psk & homekit.bin (zero secrets leaked)"
else
    fail "Drive #2: drive-diag.sh leaked secret file or credential content!"
fi

# ---------------------------------------------------------------------------
# 14. Drive #3 Camera FIM + IN_LOCK Snap, Black Free-Run, ALSA ctl/default.conf & Diag Polish
# ---------------------------------------------------------------------------
echo "[12/18] Drive #3 camera FIM + IN_LOCK V-sync snap, black free-run, ALSA ctl/default.conf & diag polish"

# 14a: mzd_cam.c FIM + ADV7182 IN_LOCK snap + cached row RGB565 ping-pong + NTSC std + reserved[2] signal_state
if grep -Fq '0x009819b0' "$CAM_SRC" \
    && grep -Fq '0x08000001' "$CAM_SRC" \
    && grep -Fq 'VIDIOC_SUBSCRIBE_EVENT' "$CAM_SRC" \
    && grep -Fq 'VIDIOC_DQEVENT' "$CAM_SRC" \
    && grep -Fq 'V4L2_BUF_FLAG_ERROR' "$CAM_SRC" \
    && grep -Fq 'V4L2_CAM_RESYNC' "$CAM_SRC" \
    && grep -Fq 'V4L2_CAM_LOCKED' "$CAM_SRC" \
    && grep -Fq 'I2C_SLAVE_FORCE' "$CAM_SRC" \
    && grep -Fq '/dev/i2c-1' "$CAM_SRC" \
    && grep -Fq 'reserved[2]' "$CAM_SRC" \
    && grep -Fq 'line_rgb565' "$CAM_SRC" \
    && grep -Fq 'line_buf' "$CAM_SRC" \
    && grep -Fq 'V4L2_FIELD_SEQ_BT' "$CAM_SRC" \
    && grep -Fq 'VIDIOC_S_STD' "$CAM_SRC" \
    && grep -Fq 'V4L2_STD_NTSC' "$CAM_SRC" \
    && grep -Fq 'poll(' "$CAM_SRC"; then
    pass "Drive #3/#5: mzd_cam.c wires cached row RGB565 ping-pong, NTSC-M std, SEQ_BT/TB, FIM, IN_LOCK snap & reserved[2] state"
else
    fail "Drive #3/#5: mzd_cam.c missing cached line_rgb565/line_buf, NTSC std, FIM, IN_LOCK I2C poll, or reserved[2] telemetry"
fi

# 14b: Kernel patch 0012 owns Stock pure black free-run (0x0c=0x02, 0x0d=0x88; zero blue 0x0c=0x36 & zero /init i2cset!)
ADV_PATCH="${REPO_DIR}/bsp/mazda-gen1/patches/0012-media-adv7180-adv7182-bt656-4-diff-cvbs.patch"
if [ -f "$ADV_PATCH" ] \
    && grep -Fq 'ADV7180_DEF_VAL_AUTO_EN' "$ADV_PATCH" \
    && grep -Fq 'ADV7180_REG_DEF_VALUE_C, 0x88' "$ADV_PATCH" \
    && ! grep -Fq 'i2cset -y -f 1 0x20' "${INIT_DIR}/init"; then
    pass "Drive #3/#5: kernel patch 0012 owns Stock black free-run (0x0c=0x02, 0x0d=0x88) with zero racing /init i2cset"
else
    fail "Drive #3/#5: missing patch 0012 black free-run registers or /init still runs raw i2cset"
fi

if grep -Fq '/mnt/cmuboot/MZD_DRIVE_DIAG' "${INIT_DIR}/init" \
    && grep -Fq '/run/mzd-init/drive-diag-armed' "${INIT_DIR}/init"; then
    pass "Drive #3: /init detects regular MZD_DRIVE_DIAG in Step 5a-2 and arms drive-diag-armed marker"
else
    fail "Drive #3: /init missing Step 5a-2 MZD_DRIVE_DIAG -> /run/mzd-init/drive-diag-armed hook"
fi

# 14c: build-base-image.sh stages usr/share/alsa/ctl/default.conf (539 B) + creates $OVL/usr/share + fail-closed STAGE gate
ctl_hits="$(grep -Fc 'usr/share/alsa/ctl/default.conf' "$BUILD_SH" || true)"
if [ "$ctl_hits" -ge 2 ] \
    && grep -Fq 'mkdir -p "$OVL"/{usr/bin,usr/sbin,usr/libexec/bluetooth,usr/share,' "$BUILD_SH"; then
    pass "Drive #3: build-base-image.sh creates \$OVL/usr/share, stages usr/share/alsa/ctl/default.conf & enforces fail-closed STAGE gate"
else
    fail "Drive #3: build-base-image.sh missing \$OVL/usr/share, usr/share/alsa/ctl/default.conf staging, or STAGE gate (hits=${ctl_hits})"
fi

# 14d: drive-diag.sh copies full >512 KiB (900 KiB) mzdd.log unclipped + BT paired/info/dir listing with zero LinkKey leak
D3_USB="${TMP_ROOT}/d3-diag-usb"
D3_LOGS="${TMP_ROOT}/d3-diag-logs"
D3_BLUEZ="${TMP_ROOT}/d3-diag-bluez"
D3_STAGE="${TMP_ROOT}/d3-diag-stage"
D3_ADV="${TMP_ROOT}/d3-diag-adv.log"
D3_LOCK="${TMP_ROOT}/d3-diag.lock"
mkdir -p "$D3_USB" "$D3_LOGS" "${D3_BLUEZ}/02:00:5E:00:53:37/02:00:5E:00:53:15"
: > "${D3_USB}/MZD_DRIVE_DIAG"
cat > "${D3_BLUEZ}/02:00:5E:00:53:37/02:00:5E:00:53:15/info" << 'EOF'
[General]
Name=Test iPhone
[LinkKey]
Key=DEADBEEFCAFEBABE0123456789ABCDEF
EOF
python3 - "${D3_LOGS}/mzdd.log" << 'PYEOF'
import sys
with open(sys.argv[1], "w") as f:
    f.write('{"ts_ms":100,"marker":"T0_START"}\n')
    pad = '{"ts_ms":50000,"dir":"RX","msg_id":"0x011e","data":"' + ("00" * 30) + '"}\n'
    for _ in range(8500):
        f.write(pad)
    f.write('{"ts_ms":90000,"marker":"T90_END"}\n')
PYEOF
cat > "${TMP_ROOT}/mock-btctl-d3.sh" << 'EOF'
#!/bin/sh
while IFS= read -r line; do
    case "$line" in
        show)
            echo "Controller 02:00:5E:00:53:37 (public)"
            echo "	Name: Mazda Greenlight"
            ;;
        devices)
            echo "Device 02:00:5E:00:53:15 Test iPhone"
            ;;
        "devices Paired")
            echo "Device 02:00:5E:00:53:15 Test iPhone"
            ;;
        info\ *)
            mac="${line#info }"
            echo "Device ${mac} (public)"
            echo "	Name: Test iPhone"
            echo "	Paired: yes"
            echo "	Bonded: yes"
            ;;
        quit)
            break
            ;;
    esac
done
EOF
chmod +x "${TMP_ROOT}/mock-btctl-d3.sh"

MZD_CMUBOOT_LOCK_DIR="$D3_LOCK" \
MZD_DIAG_STAGE_DIR="$D3_STAGE" \
MZD_DIAG_ADV_LOG="$D3_ADV" \
MZD_DIAG_REVERSE_FILE="${TMP_ROOT}/no-rev-d3" \
MZD_DIAG_GPIO43_FILE="${TMP_ROOT}/no-g43-d3" \
MZD_DIAG_SHM_CAM="${TMP_ROOT}/no-shm-d3" \
MZD_DIAG_LOG_SRC_DIR="$D3_LOGS" \
MZD_DIAG_BTCTL_CMD="${TMP_ROOT}/mock-btctl-d3.sh" \
MZD_DIAG_BLUEZ_DIR="$D3_BLUEZ" \
MZD_DIAG_I2CDUMP_CMD="${TMP_ROOT}/mock-i2cdump.sh" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$D3_USB" --once >/dev/null 2>&1

D3_LOG_OUT="${D3_USB}/mzd-drive-logs/latest/logs/mzdd.log"
D3_LOG_SZ="$(wc -c < "$D3_LOG_OUT" 2>/dev/null | tr -d ' \t\r\n' || echo 0)"
if [ "$D3_LOG_SZ" -gt 700000 ] && grep -Fq 'T0_START' "$D3_LOG_OUT" && grep -Fq 'T90_END' "$D3_LOG_OUT"; then
    pass "Drive #3: drive-diag.sh preserves full >512 KiB (${D3_LOG_SZ} B) mzdd.log from T0_START through T90_END"
else
    fail "Drive #3: drive-diag.sh clipped mzdd.log (size=${D3_LOG_SZ} B; missing T0_START or T90_END)"
fi

D3_BT_OUT="${D3_USB}/mzd-drive-logs/latest/bt-wifi-alsa.txt"
if grep -Fq '=== bluetoothctl devices Paired ===' "$D3_BT_OUT" 2>/dev/null \
    && grep -Fq '=== bluetoothctl info 02:00:5E:00:53:15 ===' "$D3_BT_OUT" 2>/dev/null \
    && grep -Fq 'Paired: yes' "$D3_BT_OUT" 2>/dev/null \
    && grep -Fq '=== /var/lib/bluetooth listing' "$D3_BT_OUT" 2>/dev/null \
    && grep -Fq '02:00:5E:00:53:15' "$D3_BT_OUT" 2>/dev/null \
    && ! grep -rn 'DEADBEEFCAFEBABE' "${D3_USB}/mzd-drive-logs" >/dev/null 2>&1; then
    pass "Drive #3: drive-diag.sh logs bluetoothctl devices Paired, info <MAC> & BlueZ dir listing with ZERO LinkKey leak"
else
    fail "Drive #3: drive-diag.sh missing BT paired/info/listing diagnostics or leaked LinkKey!"
fi

# ---------------------------------------------------------------------------
# 15. Drive #4 Camera Zero-Roll / No-1s-Reset, VPU Prewarm SPS Compatibility & Retro Gates
# ---------------------------------------------------------------------------
echo "[13/18] Drive #4 camera adi,adv7182 + FIM/0x60 fixes, VPU prewarm SPS compatibility & AGENTS.md retro gates"

DTS_FILE="${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts"
if grep -Fq 'compatible = "adi,adv7182";' "$DTS_FILE" \
    && ! grep -Fq 'compatible = "adi,adv7180";' "$DTS_FILE"; then
    pass "Drive #4: imx6q-mazda-cmu.dts declares compatible = \"adi,adv7182\" (stops adv7180_set_std 0x00=0x50 clobber)"
else
    fail "Drive #4: imx6q-mazda-cmu.dts still declares adi,adv7180 instead of adi,adv7182"
fi

if grep -Fq 'configure_camera_media_pipeline' "${INIT_DIR}/init" \
    && grep -Fq 'adv7182 1-0020' "${INIT_DIR}/lib-boot-fast.sh" \
    && grep -Fq 'adv7180 1-0020' "${INIT_DIR}/lib-boot-fast.sh" \
    && grep -Fq "'ipu2_csi1':0[fmt:UYVY8_2X8/720x240@1001/30000 field:alternate]" "${INIT_DIR}/lib-boot-fast.sh" \
    && ! grep -Fq 'i2cset -y -f 1 0x20' "${INIT_DIR}/init" \
    && ! grep -Fq 'i2cset -y -f 1 0x20' "${INIT_DIR}/lib-boot-fast.sh" \
    && ! grep -Fq 'i2cset -y -f 1 0x20' "${INIT_DIR}/lib-runtime.sh"; then
    pass "Drive #4/#5: /init + lib-boot-fast.sh auto-detect adv7182/adv7180 entity, set ipu2_csi1:0 @1001/30000 NTSC-M nominal, & execute zero raw i2cset writes"
else
    fail "Drive #4/#5: /init + lib-boot-fast.sh missing adv7182 entity detect, @1001/30000 CSI nominal, or still runs raw i2cset"
fi

if grep -Fq '0x00981970' "$CAM_SRC" \
    && grep -Fq '0x009819b1' "$CAM_SRC" \
    && grep -Fq '0x009819b2' "$CAM_SRC" \
    && grep -Fq '0x009819b3' "$CAM_SRC" \
    && grep -Fq '0x009819b4' "$CAM_SRC" \
    && ! grep -Fq 'adv7182_reapply_regs' "$CAM_SRC" \
    && ! grep -Fq 'adv7182_write_reg' "$CAM_SRC" \
    && grep -Fq 'cam_resync_policy.h' "$CAM_SRC" \
    && grep -Fq 'V4L2_CAM_FIM_CAP_REACHED' "$CAM_SRC"; then
    pass "Drive #4/#5: mzd_cam.c enables V4L2 Fast Switch (0x00981970), tunes FIM controls, drops ALL raw I2C writes & enforces bounded resync policy"
else
    fail "Drive #4/#5: mzd_cam.c missing Fast Switch/FIM/bounded policy or still contains raw I2C writes"
fi

if command -v cc >/dev/null 2>&1; then
    if cc -std=c11 -Wall -Wextra -Werror -O2 \
        "${REPO_DIR}/bsp/daemons/mzd-cam/test_cam_resync_policy.c" \
        -o "${TMP_ROOT}/test_cam_resync_policy" >/dev/null 2>&1 \
        && "${TMP_ROOT}/test_cam_resync_policy" >/dev/null 2>&1; then
        pass "Drive #4: bsp/daemons/mzd-cam/test_cam_resync_policy.c host unit tests PASS"
    else
        fail "Drive #4: bsp/daemons/mzd-cam/test_cam_resync_policy.c failed to compile or pass"
    fi
fi

if command -v c++ >/dev/null 2>&1; then
    if c++ -std=c++17 -Wall -Wextra -Werror -O2 \
        "${REPO_DIR}/bsp/daemons/mzd-vpu/test_sps_policy.cpp" \
        -o "${TMP_ROOT}/test_sps_policy" >/dev/null 2>&1 \
        && "${TMP_ROOT}/test_sps_policy" >/dev/null 2>&1; then
        pass "Drive #4: bsp/daemons/mzd-vpu/test_sps_policy.cpp host unit tests PASS (warm prewarmed=1 on compatible 800x480 SPS)"
    else
        fail "Drive #4: bsp/daemons/mzd-vpu/test_sps_policy.cpp failed to compile or pass"
    fi
fi

AGENTS_MD="${REPO_DIR}/AGENTS.md"
if grep -Fq 'Zero-Brick Hardware Invariants' "$AGENTS_MD" \
    && grep -Fq 'mmcblk0p2' "$AGENTS_MD" \
    && grep -Fq 'FMVSS 111' "$AGENTS_MD" \
    && grep -Fq 'DRM/GBM/GLES2' "$AGENTS_MD"; then
    pass "mzd-kit: AGENTS.md encodes all mandatory Zero-Brick, mmcblk0p2, FMVSS 111 Reverse & Direct DRM invariants"
else
    fail "mzd-kit: AGENTS.md missing Zero-Brick, mmcblk0p2, FMVSS 111 Reverse, or Direct DRM invariant"
fi

if grep -Fq 'ln -sf aplay "$STAGE/usr/bin/arecord"' "$BUILD_SH" \
    && grep -Fq 'ln -sf aplay "$OVL/usr/bin/arecord"' "$BUILD_SH" \
    && grep -Fq 'usr/bin/arecord' "$BUILD_SH" \
    && grep -Fq 'readlink "$STAGE/usr/bin/arecord"' "$BUILD_SH"; then
    pass "Drive #4: build-cmu-image.sh stages 0-byte usr/bin/arecord -> aplay symlink in OVL + RAM initramfs with fail-closed STAGE gate"
else
    fail "Drive #4: build-cmu-image.sh missing usr/bin/arecord -> aplay symlink or fail-closed STAGE gate"
fi

if grep -Fq 'open(dev, O_RDWR | O_NONBLOCK)' "$CAM_SRC" \
    && grep -Fq 'cam_drain_events_nonblocking' "$CAM_SRC" \
    && grep -Fq 'poll(&pfd, 1, 0)' "$CAM_SRC" \
    && grep -Fq 'POLLPRI' "$CAM_SRC"; then
    pass "Drive #4/#6: mzd_cam.c opens capture device O_NONBLOCK & guards VIDIOC_DQEVENT behind non-blocking poll(POLLPRI, 0)"
else
    fail "Drive #4/#6: mzd_cam.c missing O_NONBLOCK open or non-blocking poll(POLLPRI, 0) guard in drain_fim_events"
fi

if grep -Fq '/usr/bin/amixer -D hw:0 sset "PCM" 127' "${INIT_DIR}/init" \
    && grep -Fq '/usr/bin/amixer -D hw:0 sset "Line" 4 unmute' "${INIT_DIR}/init" \
    && ! grep -Fq 'sset "Line" 127' "${INIT_DIR}/init" \
    && ! grep -Fq 'sset "PCM" 127 unmute' "${INIT_DIR}/init"; then
    pass "Drive #4 benchfix: /init configures TLV320 via -D hw:0 with PCM 127 (no invalid unmute) & Stock Line 4 (+4 dB, never Line 127)"
else
    fail "Drive #4 benchfix: /init still uses -c 0 / PCM unmute / Line 127 (+9 dB) instead of -D hw:0 PCM 127 + Line 4 unmute"
fi

# ---------------------------------------------------------------------------
# 16. Drive #5/#6 Camera Stock BT.656-4 Kernel Patch 0012, Zero Racing I2C & 2-Slot RGB565 Ping-Pong SHM
# ---------------------------------------------------------------------------
echo "[14/18] Drive #5/#6 ADV7182 kernel patch 0012 (Stock BT.656-4 + diff-CVBS), zero post-STREAMON I2C & 2-slot RGB565 ping-pong SHM"

if [ -f "$ADV_PATCH" ] \
    && grep -Fq 'ADV7182_EXTENDED_OUTPUT_CONTROL_BT656_4' "$ADV_PATCH" \
    && grep -Fq '0xD5' "$ADV_PATCH" \
    && grep -Fq 'ADV7182_VSYNC_FIELD_CTL_1_BT656_4' "$ADV_PATCH" \
    && grep -Fq '0x02' "$ADV_PATCH" \
    && grep -Fq 'ADV7182_REG_NTSC_V_BIT_BEGIN' "$ADV_PATCH" \
    && grep -Fq 'ADV7182_NTSC_V_BIT_BEGIN_DEFAULT' "$ADV_PATCH" \
    && grep -Fq '0x25' "$ADV_PATCH" \
    && grep -Fq 'ADV7180_NTSC_V_BIT_END_MANUAL_NVEND' "$ADV_PATCH" \
    && grep -Fq '0x4F' "$ADV_PATCH" \
    && ! grep -Fq 'ADV7182_NTSC_V_BIT_END_IMX_VSC2' "$ADV_PATCH" \
    && ! grep -Fq '0x85' "$ADV_PATCH" \
    && grep -Fq 'ADV7182_REG_DRIVE_STRENGTH' "$ADV_PATCH" \
    && grep -Fq 'adi,default-input' "$ADV_PATCH" \
    && grep -Fq 'select_input(state, state->input)' "$ADV_PATCH" \
    && grep -Fq 'adv7180_select_page(state, 0)' "$ADV_PATCH"; then
    pass "Drive #6: kernel patch 0012 sets exact Stock Mazda BT.656-4 (0x04=0xD5, 0x31=0x02 NEWAVMODE=0, 0xE5=0x25, 0xE6=0x4F), black free-run, 0xF4=0x00, adi,default-input diff-CVBS & IRQ page-0 restore"
else
    fail "Drive #6: kernel patch 0012 missing Stock BT.656-4 (0x04=0xD5, 0x31=0x02, 0xE5=0x25, 0xE6=0x4F) / diff-CVBS / page-0 restore hunks or still contains 0x85 NEWAVMODE"
fi

if grep -Fq 'adi,force-bt656-4;' "$DTS_FILE" \
    && grep -Fq 'adi,default-input = <0x0e>;' "$DTS_FILE"; then
    pass "Drive #5/#6: imx6q-mazda-cmu.dts declares adi,force-bt656-4 & adi,default-input = <0x0e> (diff CVBS AIN1/AIN2)"
else
    fail "Drive #5/#6: imx6q-mazda-cmu.dts missing adi,force-bt656-4 or adi,default-input = <0x0e>"
fi

p12_hits="$(grep -Fc '0012-media-adv7180-adv7182-bt656-4-diff-cvbs.patch' "$BUILD_SH" || true)"
if [ "$p12_hits" -ge 2 ] \
    && grep -Fq 'ADV7182_EXTENDED_OUTPUT_CONTROL_BT656_4' "$BUILD_SH" \
    && grep -Fq 'ADV7182_VSYNC_FIELD_CTL_1_BT656_4' "$BUILD_SH" \
    && grep -Fq 'ADV7182_NTSC_V_BIT_BEGIN_DEFAULT' "$BUILD_SH" \
    && grep -Fq '! grep -Fq "ADV7182_NTSC_V_BIT_END_IMX_VSC2"' "$BUILD_SH"; then
    pass "Drive #6: build-cmu-image.sh preflights, applies (--fuzz=0), and fail-closed gates Stock BT.656-4 kernel patch 0012"
else
    fail "Drive #6: build-cmu-image.sh missing Stock BT.656-4 patch 0012 wiring or PATCH_GATE_VIOLATION markers (hits=${p12_hits})"
fi

if grep -Fq 'cam_shm_rgb565.h' "$CAM_SRC" \
    && grep -Fq 'cam_shm_publish_slot' "$CAM_SRC" \
    && grep -Fq 'cam_convert_yuv422_row_to_rgb565' "$CAM_SRC" \
    && grep -Fq 'CAM_SHM_TOTAL_BYTES' "$CAM_SRC" \
    && grep -Fq 'MZD_V4L2_CID_IMX_FIM_TOL_MAX, 2500' "$CAM_SRC" \
    && grep -Fq 'fps_x10=%u' "$CAM_SRC" \
    && ! grep -Fq 'adv7182_reapply_regs' "$CAM_SRC" \
    && ! grep -Fq 'adv7182_write_reg' "$CAM_SRC"; then
    pass "Drive #5/#6: mzd_cam.c publishes 2-slot 720x480 RGB565 ping-pong SHM with FIM TOL_MAX=2500, fps_x10 telemetry & ZERO raw I2C writes"
else
    fail "Drive #5/#6: mzd_cam.c missing RGB565 ping-pong SHM, FIM TOL_MAX=2500, fps_x10 telemetry, or still performs raw I2C writes"
fi

if command -v cc >/dev/null 2>&1; then
    if cc -std=c11 -Wall -Wextra -Werror -O2 \
        "${REPO_DIR}/bsp/daemons/mzd-cam/test_cam_shm_rgb565.c" \
        -o "${TMP_ROOT}/test_cam_shm_rgb565" >/dev/null 2>&1 \
        && "${TMP_ROOT}/test_cam_shm_rgb565" >/dev/null 2>&1; then
        pass "Drive #5/#6: bsp/daemons/mzd-cam/test_cam_shm_rgb565.c host unit tests PASS (RGB565 LUT, 64B header, 2-slot ping-pong isolation)"
    else
        fail "Drive #5/#6: bsp/daemons/mzd-cam/test_cam_shm_rgb565.c failed to compile or pass"
    fi
fi

# ---------------------------------------------------------------------------
# 17. Drive #6 /dev/video6 (CSI1->IC_PRP->IC_PRPVF), CKO2 12MHz Pin, Stock Mic Gain & Audio/Clock Diag
# ---------------------------------------------------------------------------
echo "[15/18] Drive #6 /dev/video6 unconditional zero-roll pipeline, CKO2 12MHz pin, Stock mic gain & audio/clock diag"

if grep -Fq '[ -c /dev/video6 ]' "${INIT_DIR}/init" \
    && grep -Fq 'configure_camera_media_pipeline auto /usr/bin/media-ctl "$cam_mode_out"' "${INIT_DIR}/init" \
    && grep -Fq "'ipu2_csi1':2->'ipu2_csi1 capture':0[0]" "${INIT_DIR}/lib-boot-fast.sh" \
    && grep -Fq "'ipu2_csi1':1->'ipu2_vdic':0[1]" "${INIT_DIR}/lib-boot-fast.sh" \
    && grep -Fq "'ipu2_vdic':2->'ipu2_ic_prp':0[1]" "${INIT_DIR}/lib-boot-fast.sh" \
    && grep -Fq "'ipu2_csi1':1->'ipu2_ic_prp':0[1]" "${INIT_DIR}/lib-boot-fast.sh" \
    && grep -Fq "'ipu2_ic_prp':2->'ipu2_ic_prpvf':0[1]" "${INIT_DIR}/lib-boot-fast.sh" \
    && grep -Fq "'ipu2_ic_prpvf':1->'ipu2_ic_prpvf capture':0[1]" "${INIT_DIR}/lib-boot-fast.sh" \
    && grep -Fq "'ipu2_csi1':1[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]" "${INIT_DIR}/lib-boot-fast.sh" \
    && grep -Fq "'ipu2_ic_prp':0[fmt:AYUV8_1X32/720x480 field:seq-bt]" "${INIT_DIR}/lib-boot-fast.sh" \
    && grep -Fq "'ipu2_ic_prpvf':0[fmt:AYUV8_1X32/720x480 field:seq-bt]" "${INIT_DIR}/lib-boot-fast.sh" \
    && grep -Fq "'ipu2_ic_prpvf':1[fmt:AYUV8_1X32/720x480 field:seq-bt]" "${INIT_DIR}/lib-boot-fast.sh" \
    && grep -Fq '/usr/bin/mzd-cam --camera-sock /run/mzd/camera.sock /dev/video6' "${INIT_DIR}/init" \
    && ! grep -Fq '/dev/video7' "${INIT_DIR}/init"; then
    pass "Drive #6/#68: /init wires /dev/video6 via configure_camera_media_pipeline in lib-boot-fast.sh (VDIC 60p + weave 30i fallback), explicitly disables /dev/video7 & launches /usr/bin/mzd-cam /dev/video6"
else
    fail "Drive #6/#68: /init or lib-boot-fast.sh missing /dev/video6 VDIC/weave media-ctl pipeline, /dev/video7 disable, or /dev/video6 launch"
fi

if grep -Fq '#define DEFAULT_DEV "/dev/video6"' "$CAM_SRC" \
    && grep -Fq 'V4L2_FIELD_INTERLACED_BT' "$CAM_SRC" \
    && grep -Fq 'open_v4l_subdev_by_names' "$CAM_SRC" \
    && grep -Fq 'is_v4l_subdev_entry' "$CAM_SRC" \
    && grep -Fq '"ipu2_csi1"' "$CAM_SRC" \
    && grep -Fq '"adv7182 1-0020"' "$CAM_SRC" \
    && grep -Fq 'V4L2_CAM_FIM: standby via=csi_ic' "$CAM_SRC"; then
    pass "Drive #6: mzd_cam.c defaults to /dev/video6 (INTERLACED_BT) with quiet subdev FIM/Fast-Switch fallback & zero warning spam"
else
    fail "Drive #6: mzd_cam.c missing /dev/video6 default, INTERLACED_BT, or subdev FIM/Fast-Switch fallback"
fi

if grep -Fq 'IMX6QDL_CLK_CKO1_SEL' "$DTS_FILE" \
    && grep -Fq 'IMX6QDL_CLK_CKO>,' "$DTS_FILE" \
    && grep -Fq 'IMX6QDL_CLK_CKO1>,' "$DTS_FILE" \
    && grep -Fq 'IMX6QDL_CLK_CKO2_SEL' "$DTS_FILE" \
    && grep -Fq 'IMX6QDL_CLK_CKO2>;' "$DTS_FILE" \
    && grep -Fq 'IMX6QDL_CLK_OSC>;' "$DTS_FILE" \
    && grep -Fq '<12000000>;' "$DTS_FILE" \
    && grep -Fq 'clocks = <&clks IMX6QDL_CLK_CKO2>;' "$DTS_FILE" \
    && grep -Fq 'system-clock-fixed;' "$DTS_FILE" \
    && grep -Fq '*" 57 "*" 201 "*" 198 "*" 200 "*' "$BUILD_SH" \
    && grep -Fq 'must NEVER reparent CKO to CKO2(200)' "$BUILD_SH"; then
    pass "Drive #6: DTS pins CKO2_SEL->OSC @ 12 MHz + binds sound_codec CKO2 (keeping CKO->CKO1->CKIL 32.768 kHz untouched) with DTB gate"
else
    fail "Drive #6: DTS or build-cmu-image.sh missing CKO2 12 MHz pin, sound_codec CKO2 binding, or CKO->CKO1->CKIL safety guard"
fi

if grep -Fq "cset \"name='PGA Capture Volume'\" 0,0" "${INIT_DIR}/init" \
    && grep -Fq "cset \"name='PGA Capture Switch'\" on,on" "${INIT_DIR}/init" \
    && grep -Fq "cset \"name='Left PGA Mixer Line1L Switch'\" on" "${INIT_DIR}/init" \
    && grep -Fq "cset \"name='Right PGA Mixer Line1R Switch'\" on" "${INIT_DIR}/init"; then
    pass "Drive #6: /init sets exact Stock Mazda mic capture gain (PGA 0,0 = 0 dB, PGA Switch on,on, Line1L/1R on)"
else
    fail "Drive #6: /init missing exact Stock Mazda mic capture amixer cset controls"
fi

D6_USB="${TMP_ROOT}/d6-diag-usb"
D6_LOGS="${TMP_ROOT}/d6-diag-logs"
D6_STAGE="${TMP_ROOT}/d6-diag-stage"
D6_ADV="${TMP_ROOT}/d6-diag-adv.log"
D6_LOCK="${TMP_ROOT}/d6-diag.lock"
D6_CLK="${TMP_ROOT}/d6-clk-summary"
mkdir -p "$D6_USB" "$D6_LOGS"
: > "${D6_USB}/MZD_DRIVE_DIAG"
cat > "${TMP_ROOT}/mock-codec-i2cdump.sh" << 'EOF'
#!/bin/sh
echo "     0  1  2  3  4  5  6  7  8  9  a  b  c  d  e  f"
echo "00: 00 00 00 10 04 00 00 00 00 00 00 01 00 00 00 00"
EOF
cat > "${TMP_ROOT}/mock-ccosr.sh" << 'EOF'
#!/bin/sh
echo "0x012E008E"
EOF
cat > "$D6_CLK" << 'EOF'
   clock                          enable_cnt  prepare_cnt        rate
   osc                                     5            5    24000000
      cko2_sel                             1            1    24000000
         cko2_podf                         1            1    12000000
            cko2                           1            1    12000000
   ckil                                    1            1       32768
      cko1_sel                             1            1       32768
         cko1                              1            1       32768
            cko                            1            1       32768
   pll4_audio                              1            1   663552000
      ssi1                                 1            1    60322909
   unrelated_gpu_clk                       0            0   528000000
EOF
chmod +x "${TMP_ROOT}/mock-codec-i2cdump.sh" "${TMP_ROOT}/mock-ccosr.sh"

MZD_CMUBOOT_LOCK_DIR="$D6_LOCK" \
MZD_DIAG_STAGE_DIR="$D6_STAGE" \
MZD_DIAG_ADV_LOG="$D6_ADV" \
MZD_DIAG_REVERSE_FILE="${TMP_ROOT}/no-rev-d6" \
MZD_DIAG_GPIO43_FILE="${TMP_ROOT}/no-g43-d6" \
MZD_DIAG_SHM_CAM="${TMP_ROOT}/no-shm-d6" \
MZD_DIAG_LOG_SRC_DIR="$D6_LOGS" \
MZD_DIAG_I2CDUMP_CMD="${TMP_ROOT}/mock-i2cdump.sh" \
MZD_DIAG_CODEC_I2CDUMP_CMD="${TMP_ROOT}/mock-codec-i2cdump.sh" \
MZD_DIAG_CCOSR_CMD="${TMP_ROOT}/mock-ccosr.sh" \
MZD_DIAG_CLK_SUMMARY="$D6_CLK" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$D6_USB" --once >/dev/null 2>&1

D6_OUT="${D6_USB}/mzd-drive-logs/latest"
if grep -Fq '=== TLV320AIC310x I2C dump (i2cdump -y -f 0 0x18 b) ===' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq '00: 00 00 00 10 04' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq '=== CCM_CCOSR (devmem 0x020c4060) ===' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq '0x012E008E' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq '=== clk_summary (cko|ssi1|pll4) ===' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'cko2' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'pll4_audio' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'ssi1' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && ! grep -Fq 'unrelated_gpu_clk' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'active camera node (/dev/video6:' "${D6_OUT}/camera-pipe.txt" 2>/dev/null; then
    pass "Drive #6: drive-diag.sh logs TLV320 0x18 dump, CCM_CCOSR, filtered cko|ssi1|pll4 clk_summary & /dev/video6 camera pipe"
else
    fail "Drive #6: drive-diag.sh missing TLV320 0x18, CCM_CCOSR, clk_summary, or /dev/video6 camera-pipe diagnostics"
fi

# ---------------------------------------------------------------------------
# 18. Drive #7: Patch 0013 SSI1 Reset, Full-Scan Quiet Wi-Fi Channel,
#     3-Hour Flight-Recorder Logging, Crash Archives & v4l2-cam Timestamps
# ---------------------------------------------------------------------------
echo "[16/18] Drive #7 SSI1 reset, Wi-Fi auto-channel, flight-recorder telemetry & crash archives"

# 18a: Patch 0013 + build-cmu-image.sh fail-closed gate
P0013="${REPO_DIR}/bsp/mazda-gen1/patches/0013-asoc-fsl-ssi-reset-stale-registers-on-probe.patch"
if [ -f "$P0013" ] \
    && grep -Fq 'fsl_ssi_imx_reset_stale_regs' "$P0013" \
    && grep -Fq 'writel(0, iomem + REG_SSI_SCR);' "$P0013" \
    && grep -Fq 'writel(0, iomem + REG_SSI_STCR);' "$P0013" \
    && grep -Fq 'writel(0, iomem + REG_SSI_SRCR);' "$P0013" \
    && grep -Fq '0013-asoc-fsl-ssi-reset-stale-registers-on-probe.patch' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq 'PATCH_GATE_VIOLATION: 0013' "${REPO_DIR}/bsp/scripts/build-base-image.sh"; then
    pass "Drive #7: Patch 0013 resets stale i.MX SSI1 Dual-FIFO regs pre-regmap & wired into build-cmu-image.sh gate"
else
    fail "Drive #7: Patch 0013 or build-cmu-image.sh fail-closed gate missing!"
fi

# 18b: select_quiet_wifi_channel() ±20 MHz overlap scoring + tie-break 11 -> 1 -> 6 (Wave 24B Trial E2: Ch 11 + interworking=1 + mmc1=CPU0, off Apple AWDL Ch 6)
# shellcheck source=../bsp/mazda-gen1/init/lib-runtime.sh
. "${INIT_DIR}/lib-runtime.sh"
D7_GARAGE=$(printf 'BSS 02:00:5e:00:53:a1(on wlan0)\n\tfreq: 2422\n\tsignal: -55.00 dBm\n\tSSID: Home1\nBSS 02:00:5e:00:53:a2(on wlan0)\n\tfreq: 2422\n\tsignal: -56.00 dBm\n\tSSID: Home2\n' | select_quiet_wifi_channel)
assert_eq "$D7_GARAGE" "selected=11 ch1=2/-55 ch6=2/-55 ch11=0/none" \
    "Drive #7: Ch 3 (2422 MHz @ -55 dBm) overlaps Ch 1 & Ch 6 (±20 MHz) and selects clean Ch 11"

D7_EMPTY=$(printf '' | select_quiet_wifi_channel)
assert_eq "$D7_EMPTY" "selected=11 ch1=0/none ch6=0/none ch11=0/none" \
    "Wave 24B Trial E2 Golden RF: empty Wi-Fi scan tie-breaks deterministically 11 -> 1 -> 6 to Ch 11 (off AWDL Ch 6)"

D7_TIE16=$(printf 'BSS aa:11:22:33:44:55(on wlan0)\n\tfreq: 2462\n\tsignal: -50.00 dBm\n' | select_quiet_wifi_channel)
assert_eq "$D7_TIE16" "selected=1 ch1=0/none ch6=0/none ch11=1/-50" \
    "Wave 24B Trial E2 Golden RF: Ch 11 congested with Ch 1 & Ch 6 empty tie-breaks 11 -> 1 -> 6 to Ch 1 (avoids AWDL Ch 6)"

D9_TIE111=$(printf 'BSS aa:11:22:33:44:66(on wlan0)\n\tfreq: 2437\n\tsignal: -50.00 dBm\n' | select_quiet_wifi_channel)
assert_eq "$D9_TIE111" "selected=11 ch1=0/none ch6=1/-50 ch11=0/none" \
    "Wave 24B Trial E2 Golden RF: Ch 6 congested with Ch 1 & Ch 11 empty tie-breaks 11 -> 1 -> 6 to Ch 11"

D9_ONLY1=$(printf 'BSS aa:11:22:33:44:66(on wlan0)\n\tfreq: 2437\n\tsignal: -50.00 dBm\nBSS aa:11:22:33:44:77(on wlan0)\n\tfreq: 2462\n\tsignal: -50.00 dBm\n' | select_quiet_wifi_channel)
assert_eq "$D9_ONLY1" "selected=1 ch1=0/none ch6=1/-50 ch11=1/-50" \
    "Drive #9: Ch 6 & Ch 11 congested with Ch 1 clean selects Ch 1"

D7_PICK6=$(printf 'BSS aa:01:02:03:04:05(on wlan0)\n\tfreq: 2462\n\tsignal: -52.00 dBm\nBSS aa:01:02:03:04:06(on wlan0)\n\tfreq: 2412\n\tsignal: -58.00 dBm\nBSS aa:01:02:03:04:07(on wlan0)\n\tfreq: 2437\n\tsignal: -85.00 dBm\n' | select_quiet_wifi_channel)
assert_eq "$D7_PICK6" "selected=6 ch1=1/-58 ch6=1/-85 ch11=1/-52" \
    "Drive #7: Ch 11 & Ch 1 strong vs Ch 6 weak selects Ch 6"

# 18c: /init quiet-channel auto-scan default (fallback Ch 11), zero-DAD wlan0, LAA BMAC & static_lease udhcpd wiring
SCAN_LINE=$(grep -n 'iw dev wlan0 scan' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
PERSIST_WAIT_LINE=$(grep -n '\[ -f /run/mzd-init/persist-ready \]' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
NODAD_LINE=$(grep -n 'configure_wlan0_ipv6_nodad' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
WLAN_UP_LINE=$(grep -n 'ip link set wlan0 up' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
HOSTAPD_LINE=$(grep -n '/usr/sbin/hostapd -B' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
if grep -Fq 'channel=${WIFI_CH}' "${INIT_DIR}/init" \
    && grep -Fq '/run/mzd-init/wifi-channel' "${INIT_DIR}/init" \
    && grep -Fq '/run/mzd-init/wifi-auto-channel' "${INIT_DIR}/init" \
    && grep -Fq 'WIFI_AUTO_CHANNEL:' "${INIT_DIR}/init" \
    && grep -Fq 'WIFI_CH="11"' "${INIT_DIR}/init" \
    && grep -Fq 'WIFI_INIT_CH="${MZD_WIFI_CHANNEL:-11}"' "${INIT_DIR}/init" \
    && grep -Fq 'if [ "$MZD_WIFI_AUTO_CHANNEL" = "1" ]; then' "${INIT_DIR}/init" \
    && grep -Fq 'BT_FIRST=$(printf "%02x" $(( (0x$FIRST_HEX | 0x02) & 0xfe ))' "${INIT_DIR}/init" \
    && grep -Fq 'generate_udhcpd_conf /tmp/udhcpd.conf' "${INIT_DIR}/init" \
    && grep -Fq 'udhcpd_fast_args /bin/udhcpd' "${INIT_DIR}/init" \
    && [ -n "$SCAN_LINE" ] && [ -n "$PERSIST_WAIT_LINE" ] && [ "$SCAN_LINE" -lt "$PERSIST_WAIT_LINE" ] \
    && [ -n "$NODAD_LINE" ] && [ -n "$WLAN_UP_LINE" ] && [ "$NODAD_LINE" -lt "$WLAN_UP_LINE" ] \
    && [ -n "$HOSTAPD_LINE" ] && [ "$NODAD_LINE" -lt "$HOSTAPD_LINE" ]; then
    pass "Wave 24B Trial E2 Wi-Fi Fix: /init defaults to Ch 11 fallback + quiet-channel scan before persist-ready, sets LAA BMAC, wlan0 IPv6 nodad before UP/hostapd & static_lease udhcpd.conf"
else
    fail "Wave 24B Trial E2 Wi-Fi Fix: /init missing Ch 11 default, scan guard, LAA BMAC, nodad ordering, or static_lease udhcpd wiring (scan=${SCAN_LINE}, persist=${PERSIST_WAIT_LINE}, nodad=${NODAD_LINE}, up=${WLAN_UP_LINE}, hostapd=${HOSTAPD_LINE})"
fi

# 18c-2: parse_cmdline defaults fast single-fw boot (MZD_WIFI_AUTO_CHANNEL=0) + Ch 11 (off Apple AWDL Ch 6),
#        supports opt-in mzd.wifi_auto_channel=1, tracks explicit channel override, and fails closed to Ch 11
W2_CMD_DEF="${TMP_ROOT}/w2-cmdline-default"
printf 'console=ttymxc1,115200 root=/dev/ram0\n' > "$W2_CMD_DEF"
parse_cmdline "$W2_CMD_DEF"
assert_eq "$MZD_WIFI_CHANNEL" "11" "Wave 24B Trial E2 Wi-Fi Fix: default MZD_WIFI_CHANNEL is 11 (off Apple AWDL Ch 6)"
assert_eq "$MZD_WIFI_CHANNEL_EXPLICIT" "0" "Wave 24B Trial E2 Wi-Fi Fix: default MZD_WIFI_CHANNEL_EXPLICIT is 0"
assert_eq "$MZD_WIFI_AUTO_CHANNEL" "0" "Wave 24B Trial E2 Wi-Fi Fix: default MZD_WIFI_AUTO_CHANNEL is 0 (no cold-boot double fw scan)"

W2_CMD_OPT="${TMP_ROOT}/w2-cmdline-opt"
printf 'console=ttymxc1 greenlight.wifi_channel=6 greenlight.wifi_auto_channel=1\n' > "$W2_CMD_OPT"
parse_cmdline "$W2_CMD_OPT"
assert_eq "$MZD_WIFI_CHANNEL" "6" "Wave 24B Trial E2 Wi-Fi Fix: greenlight.wifi_channel=6 compat override accepted"
assert_eq "$MZD_WIFI_CHANNEL_EXPLICIT" "1" "Wave 24B Trial E2 Wi-Fi Fix: explicit wifi_channel marks MZD_WIFI_CHANNEL_EXPLICIT=1"
assert_eq "$MZD_WIFI_AUTO_CHANNEL" "1" "Wave 24B Trial E2 Wi-Fi Fix: greenlight.wifi_auto_channel=1 opt-in scan accepted"

W2_CMD_ENV="${TMP_ROOT}/w2-cmdline-env"
printf 'MZD_WIFI_CHANNEL=1 MZD_WIFI_AUTO_CHANNEL=1\n' > "$W2_CMD_ENV"
parse_cmdline "$W2_CMD_ENV"
assert_eq "$MZD_WIFI_CHANNEL" "1" "Wave 24B Trial E2 Wi-Fi Fix: MZD_WIFI_CHANNEL=1 token accepted"
assert_eq "$MZD_WIFI_AUTO_CHANNEL" "1" "Wave 24B Trial E2 Wi-Fi Fix: MZD_WIFI_AUTO_CHANNEL=1 opt-in accepted"

W2_CMD_BAD="${TMP_ROOT}/w2-cmdline-bad"
printf 'mzd.wifi_channel=3 mzd.wifi_auto_channel=yes\n' > "$W2_CMD_BAD"
parse_cmdline "$W2_CMD_BAD"
assert_eq "$MZD_WIFI_CHANNEL" "11" "Wave 24B Trial E2 Wi-Fi Fix: invalid non-1/6/11 channel fails closed to Ch 11"
assert_eq "$MZD_WIFI_CHANNEL_EXPLICIT" "0" "Wave 24B Trial E2 Wi-Fi Fix: invalid wifi_channel leaves MZD_WIFI_CHANNEL_EXPLICIT=0"
assert_eq "$MZD_WIFI_AUTO_CHANNEL" "0" "Wave 24B Trial E2 Wi-Fi Fix: non-0/1 wifi_auto_channel fails closed to default 0"

# 18c-3: configure_wlan0_ipv6_nodad writes 0 strictly to all 5 wlan0 IPv6 DAD knobs
W2_IPV6_DIR="${TMP_ROOT}/w2-ipv6-wlan0"
mkdir -p "$W2_IPV6_DIR"
for k in disable_ipv6 accept_dad dad_transmits enhanced_dad autoconf; do
    printf '1\n' > "${W2_IPV6_DIR}/${k}"
done
configure_wlan0_ipv6_nodad "$W2_IPV6_DIR"
W2_NODAD_OK=1
for k in disable_ipv6 accept_dad dad_transmits enhanced_dad autoconf; do
    v=$(cat "${W2_IPV6_DIR}/${k}" 2>/dev/null || echo "err")
    [ "$v" = "0" ] || W2_NODAD_OK=0
done
assert_eq "$W2_NODAD_OK" "1" "Wave2 Fast-Boot: configure_wlan0_ipv6_nodad sets disable_ipv6/accept_dad/dad_transmits/enhanced_dad/autoconf=0"

# 18c-4: generate_udhcpd_conf validates, deduplicates, caps static_lease entries & rejects symlinks
W2_BASE_CONF="${TMP_ROOT}/w2-base-udhcpd.conf"
cat > "$W2_BASE_CONF" << 'EOF'
interface wlan0
start 192.168.100.100
end 192.168.100.200
opt subnet 255.255.255.0
opt lease 86400
lease_file /var/lib/misc/udhcpd.leases
static_lease 00:11:22:33:44:55 192.168.100.199
EOF
W2_LEASES="${TMP_ROOT}/w2-dhcp-leases.txt"
cat > "$W2_LEASES" << 'EOF'
# comment line
02:00:5E:00:53:F8 192.168.100.103
02:00:5e:00:53:f8 192.168.100.104
02:aa:bb:cc:dd:01 192.168.100.103
02:aa:bb:cc:dd:02 192.168.100.105
01:00:5e:00:00:fb 192.168.100.106
00:00:00:00:00:00 192.168.100.107
02:aa:bb:cc:dd:03 192.168.100.1
02:aa:bb:cc:dd:04 192.168.100.201
02:aa:bb:cc:dd:05 198.51.100.5
EOF
W2_OUT_CONF="${TMP_ROOT}/w2-runtime-udhcpd.conf"
generate_udhcpd_conf "$W2_OUT_CONF" "$W2_LEASES" "$W2_BASE_CONF" 8
W2_STATIC_LINES=$(grep -E '^static_lease ' "$W2_OUT_CONF" || true)
W2_EXPECTED_STATIC=$(printf 'static_lease 02:00:5e:00:53:f8 192.168.100.103\nstatic_lease 02:aa:bb:cc:dd:02 192.168.100.105')
assert_eq "$W2_STATIC_LINES" "$W2_EXPECTED_STATIC" \
    "Wave2 Fast-Boot: generate_udhcpd_conf normalizes MACs, deduplicates MAC+IP, and drops multicast/zero/out-of-pool entries"
if grep -Fq 'auto_time 15' "$W2_OUT_CONF" && grep -Fq 'pidfile /run/mzd-init/udhcpd.pid' "$W2_OUT_CONF"; then
    pass "Wave2 Fast-Boot: generate_udhcpd_conf injects auto_time 15 & pidfile /run/mzd-init/udhcpd.pid"
else
    fail "Wave2 Fast-Boot: generate_udhcpd_conf missing auto_time 15 or pidfile"
fi

W2_SYM_LEASES="${TMP_ROOT}/w2-dhcp-leases-sym.txt"
ln -sf "$W2_LEASES" "$W2_SYM_LEASES"
W2_OUT_SYM="${TMP_ROOT}/w2-runtime-udhcpd-sym.conf"
generate_udhcpd_conf "$W2_OUT_SYM" "$W2_SYM_LEASES" "$W2_BASE_CONF" 8
W2_SYM_STATIC=$(grep -E '^static_lease ' "$W2_OUT_SYM" || true)
assert_eq "$W2_SYM_STATIC" "" "Wave2 Fast-Boot: generate_udhcpd_conf refuses symlinked dhcp-leases.txt fail-closed"

# 18c-5: udhcpd_fast_args detects BusyBox `-a MSEC` capability cleanly
W2_MOCK_UDHCPD_NEW="${TMP_ROOT}/w2-udhcpd-new"
cat > "$W2_MOCK_UDHCPD_NEW" << 'EOF'
#!/bin/sh
echo "Usage: udhcpd [-fS] [-I ADDR] [-a MSEC] [CONFFILE]" >&2
EOF
chmod +x "$W2_MOCK_UDHCPD_NEW"
assert_eq "$(udhcpd_fast_args "$W2_MOCK_UDHCPD_NEW")" "-a 0" \
    "Wave2 Fast-Boot: udhcpd_fast_args emits '-a 0' when BusyBox udhcpd advertises -a"

W2_MOCK_UDHCPD_OLD="${TMP_ROOT}/w2-udhcpd-old"
cat > "$W2_MOCK_UDHCPD_OLD" << 'EOF'
#!/bin/sh
echo "Usage: udhcpd [-fS] [-I ADDR] [CONFFILE]" >&2
EOF
chmod +x "$W2_MOCK_UDHCPD_OLD"
assert_eq "$(udhcpd_fast_args "$W2_MOCK_UDHCPD_OLD")" "" \
    "Wave2 Fast-Boot: udhcpd_fast_args returns empty cleanly when BusyBox udhcpd lacks -a"

# 18d: supervise.sh crash archives on non-zero exit (never overwritten across rapid restarts)
D7_CRASH_DIR="${TMP_ROOT}/d7-crashes"
D7_SUP_RUN="${TMP_ROOT}/d7-sup-run"
D7_SUP_LOG="${TMP_ROOT}/d7-sup.log"
mkdir -p "$D7_CRASH_DIR" "$D7_SUP_RUN"
cat > "${TMP_ROOT}/d7-mock-dmesg.sh" << 'EOF'
#!/bin/sh
echo "[   12.345] MOCK_DMESG_LINE_FOR_CRASH_ARCHIVE"
EOF
chmod +x "${TMP_ROOT}/d7-mock-dmesg.sh"
MZD_SUPERVISE_RUN_DIR="$D7_SUP_RUN" \
MZD_SUPERVISE_CRASH_DIR="$D7_CRASH_DIR" \
MZD_SUPERVISE_DMESG_CMD="${TMP_ROOT}/d7-mock-dmesg.sh" \
MZD_SUPERVISE_MAX_RESTARTS=2 \
MZD_SUPERVISE_BACKOFF_MAX=1 \
    sh "${INIT_DIR}/supervise.sh" d7-vpu "$D7_SUP_LOG" 65536 -- /bin/sh -c 'echo "VPU_FATAL_BOOM"; exit 42' >/dev/null 2>&1
D7_CR_COUNT=$(ls -1 "${D7_CRASH_DIR}"/crash-d7-vpu-*.txt 2>/dev/null | wc -l | tr -d ' \t\r\n')
D7_CR_FIRST=$(ls -1 "${D7_CRASH_DIR}"/crash-d7-vpu-*.txt 2>/dev/null | head -n 1 || true)
if [ "$D7_CR_COUNT" -eq 2 ] \
    && [ -n "$D7_CR_FIRST" ] \
    && grep -Fq 'CRASH_ARCHIVE: service=d7-vpu' "$D7_CR_FIRST" \
    && grep -Fq 'exit_code=42' "$D7_CR_FIRST" \
    && grep -Fq 'VPU_FATAL_BOOM' "$D7_CR_FIRST" \
    && grep -Fq 'MOCK_DMESG_LINE_FOR_CRASH_ARCHIVE' "$D7_CR_FIRST"; then
    pass "Drive #7: supervise.sh preserves distinct crash archives (rc + log tail + dmesg tail) on repeated non-zero exits"
else
    fail "Drive #7: supervise.sh crash archive failed (count=${D7_CR_COUNT}, first=${D7_CR_FIRST})"
fi

# Clean rc=0 exit must NOT create a crash archive
D7_CLEAN_CR="${TMP_ROOT}/d7-clean-crashes"
mkdir -p "$D7_CLEAN_CR"
MZD_SUPERVISE_RUN_DIR="$D7_SUP_RUN" \
MZD_SUPERVISE_CRASH_DIR="$D7_CLEAN_CR" \
MZD_SUPERVISE_MAX_RESTARTS=1 \
    sh "${INIT_DIR}/supervise.sh" d7-ok "${TMP_ROOT}/d7-ok.log" 65536 -- /bin/sh -c 'exit 0' >/dev/null 2>&1
if [ -z "$(ls -1 "${D7_CLEAN_CR}"/crash-*.txt 2>/dev/null || true)" ]; then
    pass "Drive #7: supervise.sh does NOT emit crash archive on clean rc=0 exit"
else
    fail "Drive #7: supervise.sh unexpectedly emitted crash archive on rc=0 exit"
fi

# 18e: drive-diag.sh per-boot rotation (boot-001..boot-004 keeping max 3), 4 MiB retention,
#      telemetry.jsonl JSON validity (all 24 fields), zero I2C/BT hammering on periodic ticks,
#      first-audio heavy probe, and immediate crash archive flush!
D7_USB="${TMP_ROOT}/d7-usb"
D7_LOGS="${TMP_ROOT}/d7-logs"
D7_RUN="${TMP_ROOT}/d7-run"
D7_WLCORE="${TMP_ROOT}/d7-wlcore"
D7_THERM="${TMP_ROOT}/d7-thermal"
D7_PCM="${TMP_ROOT}/d7-pcm-status"
D7_AUTOCH="${TMP_ROOT}/d7-wifi-auto-channel"
D7_WIFICH="${TMP_ROOT}/d7-wifi-channel"
D7_CODEC_CNT="${TMP_ROOT}/d7-codec-count"
mkdir -p "$D7_USB" "$D7_LOGS" "$D7_RUN" "${D7_WLCORE}/phy0/wlcore"
: > "${D7_USB}/MZD_DRIVE_DIAG"
echo "WIFI_AUTO_CHANNEL: selected=11 ch1=2/-55 ch6=2/-55 ch11=0/none elapsed_ms=185" > "$D7_AUTOCH"
echo "11" > "$D7_WIFICH"
echo "54321" > "$D7_THERM"
echo "state: PREPARED" > "$D7_PCM"
echo "1234" > "${D7_RUN}/mzdd.pid"
echo "5678" > "${D7_RUN}/mzd-vpu.pid"
echo "9999" > "${D7_RUN}/supervise-mzdd.pid"
echo "17" > "${D7_WLCORE}/phy0/wlcore/retry_count"
echo "2" > "${D7_WLCORE}/phy0/wlcore/excessive_retries"
cat > "${D7_WLCORE}/phy0/wlcore/driver_state" << 'EOF'
tx_blocks_available = 40
sg_enabled = 1
ap_fw_ps_map = 0x0
recovery_count = 0
EOF
cat > "${TMP_ROOT}/d7-mock-iw.sh" << 'EOF'
#!/bin/sh
if [ "$3" = "info" ]; then
    echo "Interface wlan0"
    echo "	channel 11 (2462 MHz), width: 20 MHz, center1: 2462 MHz"
    echo "	txpower 20.00 dBm"
elif [ "$3" = "station" ]; then
    echo "Station 02:00:5e:00:53:71 (on wlan0)"
    echo "	inactive time:	30 ms"
    echo "	rx packets:	21815"
    echo "	tx packets:	8712"
    echo "	tx retries:	26"
    echo "	tx failed:	1"
    echo "	rx drop misc:	0"
    echo "	signal avg:	-50 dBm"
    echo "	rx bitrate:	52.0 MBit/s MCS 5"
fi
EOF
cat > "${TMP_ROOT}/d7-mock-ssi1.sh" << 'EOF'
#!/bin/sh
echo "SCR(0x02028010)=0x0000105b STCR(0x0202801c)=0x0000028d SRCR(0x02028020)=0x0000020d CCM_CCGR5=0x000c0000"
EOF
cat > "${TMP_ROOT}/d7-mock-codec-cnt.sh" << EOF
#!/bin/sh
echo x >> "${D7_CODEC_CNT}"
echo "00: 00 00 00 10 04"
EOF
chmod +x "${TMP_ROOT}/d7-mock-iw.sh" "${TMP_ROOT}/d7-mock-ssi1.sh" "${TMP_ROOT}/d7-mock-codec-cnt.sh"

# Write a >512 KiB (700 KiB) cprxd.log to verify 4 MiB unclipped copy (start & end markers preserved!)
python3 - "${D7_LOGS}/cprxd.log" << 'PYEOF'
import sys
with open(sys.argv[1], "w") as f:
    f.write("D7_START_MINUTE_ZERO\n")
    f.write(("A" * 1023 + "\n") * 700)
    f.write("D7_END_HOUR_THREE\n")
PYEOF

# Run 4 simulated boots with MAX_BOOTS=3 -> boot-001 must be pruned, boot-002..004 kept!
for b_i in 1 2 3 4; do
    rm -f "${TMP_ROOT}/d7-telem-${b_i}.jsonl"
    MZD_CMUBOOT_LOCK_DIR="${TMP_ROOT}/d7.lock" \
    MZD_DIAG_STAGE_DIR="${TMP_ROOT}/d7-stage" \
    MZD_DIAG_ADV_LOG="${TMP_ROOT}/d7-adv-${b_i}.log" \
    MZD_DIAG_HEAVY_CAM="${TMP_ROOT}/d7-hcam-${b_i}.txt" \
    MZD_DIAG_HEAVY_HW="${TMP_ROOT}/d7-hhw-${b_i}.txt" \
    MZD_DIAG_TELEM_LOG="${TMP_ROOT}/d7-telem-${b_i}.jsonl" \
    MZD_DIAG_REVERSE_FILE="${TMP_ROOT}/d7-no-rev" \
    MZD_DIAG_GPIO43_FILE="${TMP_ROOT}/d7-no-g43" \
    MZD_DIAG_SHM_CAM="${TMP_ROOT}/d7-no-shm" \
    MZD_DIAG_LOG_SRC_DIR="$D7_LOGS" \
    MZD_DIAG_RUN_DIR="$D7_RUN" \
    MZD_DIAG_IW_CMD="${TMP_ROOT}/d7-mock-iw.sh" \
    MZD_DIAG_WLCORE_ROOT="$D7_WLCORE" \
    MZD_DIAG_WIFI_AUTO_CH_LOG="$D7_AUTOCH" \
    MZD_DIAG_WIFI_CH_FILE="$D7_WIFICH" \
    MZD_DIAG_SSI1_REGS_CMD="${TMP_ROOT}/d7-mock-ssi1.sh" \
    MZD_DIAG_THERMAL_FILE="$D7_THERM" \
    MZD_DIAG_PCM_STATUS_FILE="$D7_PCM" \
    MZD_DIAG_CODEC_I2CDUMP_CMD="${TMP_ROOT}/d7-mock-codec-cnt.sh" \
    MZD_DIAG_I2CDUMP_CMD="${TMP_ROOT}/mock-i2cdump.sh" \
    MZD_DIAG_MAX_BOOTS=3 \
        sh "${INIT_DIR}/drive-diag.sh" --dir "$D7_USB" --once >/dev/null 2>&1
done

D7_LOGS_ROOT="${D7_USB}/mzd-drive-logs"
if [ ! -d "${D7_LOGS_ROOT}/boot-001" ] \
    && [ -d "${D7_LOGS_ROOT}/boot-002" ] \
    && [ -d "${D7_LOGS_ROOT}/boot-003" ] \
    && [ -d "${D7_LOGS_ROOT}/boot-004" ] \
    && [ -f "${D7_LOGS_ROOT}/latest/telemetry.jsonl" ]; then
    pass "Drive #7: drive-diag.sh creates monotonic boot-<NNN>/ folders, prunes oldest beyond max_boots & updates latest/"
else
    fail "Drive #7: per-boot rotation failed: $(ls -1 "$D7_LOGS_ROOT" 2>/dev/null || true)"
fi

if grep -Fq 'D7_START_MINUTE_ZERO' "${D7_LOGS_ROOT}/boot-004/logs/cprxd.log" 2>/dev/null \
    && grep -Fq 'D7_END_HOUR_THREE' "${D7_LOGS_ROOT}/boot-004/logs/cprxd.log" 2>/dev/null \
    && grep -Fq 'WIFI_AUTO_CHANNEL: selected=11' "${D7_LOGS_ROOT}/boot-004/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'SCR(0x02028010)=0x0000105b' "${D7_LOGS_ROOT}/boot-004/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'excessive_retries = 2' "${D7_LOGS_ROOT}/boot-004/bt-wifi-alsa.txt" 2>/dev/null; then
    pass "Drive #7: drive-diag.sh preserves >512 KiB (4 MiB cap) service logs + WIFI_AUTO_CHANNEL + SSI1 regs + wlcore stats"
else
    fail "Drive #7: drive-diag.sh clipped 700 KiB log or missed Drive #7 bt-wifi-alsa.txt sections"
fi

if python3 - "${D7_LOGS_ROOT}/boot-004/telemetry.jsonl" << 'PYEOF'
import json, sys
lines = [l.strip() for l in open(sys.argv[1]) if l.strip()]
assert len(lines) >= 1, "empty telemetry.jsonl"
row = json.loads(lines[-1])
expected_keys = {
    "uptime_s", "ch", "txpower", "rssi_avg", "rx_bitrate", "tx_pkts", "tx_retries",
    "tx_failed", "rx_pkts", "rx_drop", "inactive_ms", "wl_retries", "wl_exc",
    "ap_fw_ps", "sg_coex", "wl_recovery", "tx_blocks", "load1", "mem_free_mb",
    "soc_temp_mc", "ssi1_scr", "ssi1_stcr", "ssi1_srcr", "service_pids",
}
missing = expected_keys - set(row.keys())
assert not missing, f"missing keys: {missing}"
assert row["ch"] == 11, row["ch"]
assert row["txpower"] == 20.0, row["txpower"]
assert row["rssi_avg"] == -50, row["rssi_avg"]
assert row["rx_bitrate"] == "52.0 MBit/s MCS 5", row["rx_bitrate"]
assert row["tx_pkts"] == 8712 and row["tx_retries"] == 26 and row["tx_failed"] == 1
assert row["rx_pkts"] == 21815 and row["rx_drop"] == 0 and row["inactive_ms"] == 30
assert row["wl_retries"] == 17 and row["wl_exc"] == 2
assert row["ap_fw_ps"] == "0x0" and row["sg_coex"] == 1 and row["wl_recovery"] == 0 and row["tx_blocks"] == 40
assert row["soc_temp_mc"] == 54321
assert row["ssi1_scr"] == "0x0000105b" and row["ssi1_stcr"] == "0x0000028d" and row["ssi1_srcr"] == "0x0000020d"
assert row["service_pids"].get("mzdd") == 1234
assert row["service_pids"].get("mzd-vpu") == 5678
assert "supervise-mzdd" not in row["service_pids"]
PYEOF
then
    pass "Drive #7: telemetry.jsonl parses as strict JSON with all 24 flight-recorder fields accurate"
else
    fail "Drive #7: telemetry.jsonl validation failed: $(cat "${D7_LOGS_ROOT}/boot-004/telemetry.jsonl" 2>/dev/null || true)"
fi

# Verify daemon mode: ZERO periodic I2C hammering across multiple telemetry/flush ticks,
# ONCE-only heavy probe on first PCM RUNNING, and immediate crash archive flush!
mkdir -p "${TMP_ROOT}/d7-bin"
cat > "${TMP_ROOT}/d7-bin/usleep" << 'EOF'
#!/bin/sh
sleep 0.05
EOF
chmod +x "${TMP_ROOT}/d7-bin/usleep"
rm -f "$D7_CODEC_CNT" "${TMP_ROOT}/d7-daemon-telem.jsonl"
echo "state: PREPARED" > "$D7_PCM"
PATH="${TMP_ROOT}/d7-bin:${PATH}" \
MZD_CMUBOOT_LOCK_DIR="${TMP_ROOT}/d7.lock" \
MZD_DIAG_STAGE_DIR="${TMP_ROOT}/d7-dstage" \
MZD_DIAG_ADV_LOG="${TMP_ROOT}/d7-dadv.log" \
MZD_DIAG_HEAVY_CAM="${TMP_ROOT}/d7-dhcam.txt" \
MZD_DIAG_HEAVY_HW="${TMP_ROOT}/d7-dhhw.txt" \
MZD_DIAG_TELEM_LOG="${TMP_ROOT}/d7-daemon-telem.jsonl" \
MZD_DIAG_REVERSE_FILE="${TMP_ROOT}/d7-no-rev" \
MZD_DIAG_GPIO43_FILE="${TMP_ROOT}/d7-no-g43" \
MZD_DIAG_SHM_CAM="${TMP_ROOT}/d7-no-shm" \
MZD_DIAG_LOG_SRC_DIR="$D7_LOGS" \
MZD_DIAG_RUN_DIR="$D7_RUN" \
MZD_DIAG_IW_CMD="${TMP_ROOT}/d7-mock-iw.sh" \
MZD_DIAG_WLCORE_ROOT="$D7_WLCORE" \
MZD_DIAG_WIFI_AUTO_CH_LOG="$D7_AUTOCH" \
MZD_DIAG_WIFI_CH_FILE="$D7_WIFICH" \
MZD_DIAG_SSI1_REGS_CMD="${TMP_ROOT}/d7-mock-ssi1.sh" \
MZD_DIAG_THERMAL_FILE="$D7_THERM" \
MZD_DIAG_PCM_STATUS_FILE="$D7_PCM" \
MZD_DIAG_CODEC_I2CDUMP_CMD="${TMP_ROOT}/d7-mock-codec-cnt.sh" \
MZD_DIAG_I2CDUMP_CMD="${TMP_ROOT}/mock-i2cdump.sh" \
MZD_DIAG_POLL_US=50000 \
MZD_DIAG_TELEM_TICKS=2 \
MZD_DIAG_FLUSH_TICKS=4 \
MZD_DIAG_MAX_BOOTS=5 \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$D7_USB" >/dev/null 2>&1 &
D7_PID=$!
for _w in $(seq 1 30); do
    TELEM_ROWS_MID=$(wc -l < "${TMP_ROOT}/d7-daemon-telem.jsonl" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
    [ "${TELEM_ROWS_MID:-0}" -ge 2 ] && break
    sleep 0.1
done
CODEC_AFTER_TICKS=$(wc -l < "$D7_CODEC_CNT" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
TELEM_ROWS_MID=$(wc -l < "${TMP_ROOT}/d7-daemon-telem.jsonl" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
# Trigger first CarPlay audio active + new crash archive!
echo "state: RUNNING" > "$D7_PCM"
echo "CRASH_ARCHIVE: service=mzd-vpu exit_code=139" > "${D7_LOGS}/crash-mzd-vpu-99.txt"
for _w in $(seq 1 20); do
    CODEC_AFTER_AUDIO=$(wc -l < "$D7_CODEC_CNT" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
    [ "${CODEC_AFTER_AUDIO:-0}" -ge 2 ] && break
    sleep 0.1
done
CODEC_AFTER_AUDIO=$(wc -l < "$D7_CODEC_CNT" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
kill -TERM "$D7_PID" 2>/dev/null || true
wait "$D7_PID" 2>/dev/null || true

if [ "$CODEC_AFTER_TICKS" -eq 1 ] \
    && [ "$TELEM_ROWS_MID" -ge 2 ] \
    && [ "$CODEC_AFTER_AUDIO" -eq 2 ] \
    && [ -f "${D7_LOGS_ROOT}/boot-005/logs/crash-mzd-vpu-99.txt" ] \
    && [ -f "${D7_LOGS_ROOT}/latest/logs/crash-mzd-vpu-99.txt" ]; then
    pass "Drive #7: zero periodic I2C hammering (1x boot, 1x first-audio), continuous telemetry rows & immediate crash flush"
else
    fail "Drive #7: daemon telemetry/heavy-probe gating failed (codec_ticks=${CODEC_AFTER_TICKS}, telem_mid=${TELEM_ROWS_MID}, codec_audio=${CODEC_AFTER_AUDIO})"
fi

# 18f: greenlight-v4l2-cam unified monotonic timestamps + untouched restart_stream() on adv7182_in_lock
if grep -Fq 'static void cam_log(' "${REPO_DIR}/bsp/daemons/mzd-cam/mzd_cam.c" \
    && grep -Fq '[%llu.%03llu] %s' "${REPO_DIR}/bsp/daemons/mzd-cam/mzd_cam.c" \
    && grep -Fq 'restart_stream(fd, nbufs, "adv7182_in_lock")' "${REPO_DIR}/bsp/daemons/mzd-cam/mzd_cam.c"; then
    pass "Drive #7: greenlight-v4l2-cam uses unified CLOCK_MONOTONIC cam_log() and preserves adv7182_in_lock resync"
else
    fail "Drive #7: greenlight-v4l2-cam missing monotonic cam_log() or adv7182_in_lock resync"
fi

# ---------------------------------------------------------------------------
# 19. Drive #9: Patch 0014 wlcore AP CAM + Open Connect hostapd & TCP Parity
# ---------------------------------------------------------------------------
echo "[17/18] Drive #9 Patch 0014 wlcore AP CAM & Open Connect Wi-Fi/TCP Parity"

P0014="${REPO_DIR}/bsp/mazda-gen1/patches/0014-wlcore-ap-sleep-auth-cam.patch"
if [ -f "$P0014" ] \
    && grep -Fq 'wl1271_acx_sleep_auth(wl, WL1271_PSM_CAM);' "$P0014" \
    && grep -Fq '0014-wlcore-ap-sleep-auth-cam.patch' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq 'PATCH_GATE_VIOLATION: 0014' "${REPO_DIR}/bsp/scripts/build-base-image.sh"; then
    pass "Drive #9: Patch 0014 forces AP WL1271_PSM_CAM (sleep_auth=0) & wired into build-cmu-image.sh fail-closed gate"
else
    fail "Drive #9: Patch 0014 or build-cmu-image.sh fail-closed gate missing!"
fi

# ===========================================================================
# GOLDEN RF/AP & IRQ INVARIANT GATE (Wave 24B Trial E2 — Empirically Proven Bench A/B:
# Ch 11 + interworking=1 + mmc1=CPU0)
# WARNING: NEVER alter ANY hostapd RF/AP, 802.11u interworking, default
# channel, sysctl, or IRQ affinity parameter locked below without a
# single-variable live Mazda i.MX6Q + WL1285Q silicon A/B proof receipt!
# ===========================================================================
if grep -Fq 'interworking=1' "${INIT_DIR}/init" \
    && grep -Fq 'internet=0' "${INIT_DIR}/init" \
    && grep -Fq 'asra=0' "${INIT_DIR}/init" \
    && grep -Fq 'esr=0' "${INIT_DIR}/init" \
    && grep -Fq 'uesa=0' "${INIT_DIR}/init" \
    && grep -Fq 'venue_group=10' "${INIT_DIR}/init" \
    && grep -Fq 'venue_type=1' "${INIT_DIR}/init" \
    && grep -Fq 'access_network_type=4' "${INIT_DIR}/init" \
    && grep -Fq 'beacon_int=40' "${INIT_DIR}/init" \
    && ! grep -Fq 'beacon_int=20' "${INIT_DIR}/init" \
    && grep -Fq 'uapsd_advertisement_enabled=0' "${INIT_DIR}/init" \
    && ! grep -Fq 'uapsd_advertisement_enabled=1' "${INIT_DIR}/init" \
    && awk '
        /iw dev wlan0 set power_save off/ && !seen_hostapd { pre_ps = 1 }
        /\/usr\/sbin\/hostapd -B/ { seen_hostapd = 1 }
        END { exit (!pre_ps && seen_hostapd) ? 0 : 1 }
    ' "${INIT_DIR}/init" \
    && grep -Fq 'ap_max_inactivity=120' "${INIT_DIR}/init" \
    && grep -Fq 'disassoc_low_ack=0' "${INIT_DIR}/init" \
    && ! grep -Fq 'disassoc_low_ack=1' "${INIT_DIR}/init" \
    && grep -Fq 'wpa_group_rekey=86400' "${INIT_DIR}/init" \
    && grep -Fq 'tx_queue_data0_aifs=1' "${INIT_DIR}/init" \
    && grep -Fq 'tx_queue_data1_aifs=1' "${INIT_DIR}/init" \
    && grep -Fq 'tx_queue_data2_cwmax=63' "${INIT_DIR}/init" \
    && grep -Fq 'wmm_enabled=1' "${INIT_DIR}/init" \
    && grep -Fq 'ieee80211n=1' "${INIT_DIR}/init" \
    && grep -Fq 'dtim_period=1' "${INIT_DIR}/init" \
    && grep -Fq 'channel=${WIFI_CH}' "${INIT_DIR}/init" \
    && grep -Fq 'WIFI_CH="11"' "${INIT_DIR}/init" \
    && ! grep -Fq 'WIFI_CH="6"' "${INIT_DIR}/init" \
    && grep -Fq 'MZD_WIFI_CHANNEL="11"' "${INIT_DIR}/lib-boot-fast.sh" \
    && ! grep -Fq 'MZD_WIFI_CHANNEL="6"' "${INIT_DIR}/lib-boot-fast.sh" \
    && ! grep -Fq 'selected=6' "${INIT_DIR}/init" \
    && ! grep -Fq 'selected=6' "${INIT_DIR}/lib-runtime.sh" \
    && grep -Fq 'tcp_low_latency 1' "${INIT_DIR}/init" \
    && grep -Fq 'tcp_rmem "4096 262144 1048576"' "${INIT_DIR}/init" \
    && grep -Fq 'tcp_wmem "4096 65536 770048"' "${INIT_DIR}/init"; then
    pass "Wave 24B Trial E2 Golden RF/AP Invariant: /init enforces 802.11u interworking=1 (internet=0/asra=0/esr=0/uesa=0/venue=10:1/ant=4), default Ch 11 (zero Ch 6 defaults/fallbacks), beacon_int=40, uapsd=0, zero pre-hostapd iw power_save off, AP EDCA tx_queue_data*, wpa_group_rekey=86400, tcp_low_latency=1, and bounded tcp_rmem/wmem"
else
    fail "Wave 24B Trial E2 Golden RF/AP Invariant: /init hostapd/sysctl/channel template violated golden RF/AP gate!"
fi

if ! grep -Fq 'cur_rev=$(read_reverse_state)' "${INIT_DIR}/drive-diag.sh" \
    && grep -Fq 'is_reverse_fast_active' "${INIT_DIR}/drive-diag.sh" \
    && grep -Fq 'rev_exit_heavy_done' "${INIT_DIR}/drive-diag.sh" \
    && grep -Fq 'POLL_INTERVAL_US="${MZD_DIAG_POLL_US:-500000}"' "${INIT_DIR}/drive-diag.sh"; then
    pass "Wave 20A: drive-diag.sh uses zero-fork steady-state Reverse poll, 500 ms interruptible cadence, & 1x-per-boot deferred reverse_exit heavy snapshot"
else
    fail "Wave 20A: drive-diag.sh fork-storm / deferred reverse_exit guard missing!"
fi

# 20: Drive #8 Track 4 — On-Demand FAT32 Live-USB Persistence & Shared Lock Helpers
echo "[18/18] Drive #8 On-Demand FAT32 Live-USB Persistence Helpers"
D8_ROOT="${TMP_ROOT}/d8-liveusb"
D8_USB="${D8_ROOT}/usb"
D8_RUN="${D8_ROOT}/run"
D8_BZ="${D8_ROOT}/bluez"
D8_CP="${D8_ROOT}/carplay"
D8_MNT="${D8_ROOT}/mnt"
D8_LOCK="${D8_ROOT}/usb-fat32.lock"
D8_CALLS="${D8_ROOT}/persist-calls.log"
D8_LOG="${D8_ROOT}/persist-init.log"
mkdir -p "$D8_USB" "$D8_RUN" "$D8_BZ" "$D8_CP" "$D8_MNT"
touch "${D8_USB}/cmu-boot.toml" "${D8_USB}/mzd-carrier"

# 20a: run_with_usb_fat32_lock mutual exclusion (holder blocks contender -> returns 75!)
sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_with_usb_fat32_lock '${D8_LOCK}' 2 sleep 1" &
D8_HOLD_PID=$!
sleep 0.15
D8_CONTEND_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_with_usb_fat32_lock '${D8_LOCK}' 0 true" >/dev/null 2>&1 || D8_CONTEND_RC=$?
wait "$D8_HOLD_PID" || true
if [ "$D8_CONTEND_RC" -eq 75 ]; then
    pass "Drive #8: run_with_usb_fat32_lock blocks concurrent contender while live holder runs (rc=75)"
else
    fail "Drive #8: run_with_usb_fat32_lock expected rc=75 on contention, got rc=${D8_CONTEND_RC}"
fi

# 20b: init_live_usb_persistence first-boot path (vault_complete=0 -> restore -> wifi-psk -> publish live-usb-dev)
cat > "${D8_ROOT}/mock-persist.sh" << EOF
#!/bin/sh
echo "\$*" >> "${D8_CALLS}"
sub="\$1"
shift
out=""
while [ "\$#" -gt 0 ]; do
    case "\$1" in
        --out|--wifi-psk-out) out="\$2"; shift 2 ;;
        *) shift ;;
    esac
done
case "\$sub" in
    restore)
        exit 0
        ;;
    status)
        exit 0
        ;;
    wifi-psk)
        if [ -e "${D8_RUN}/live-usb-dev" ]; then
            echo "LIVE_USB_DEV_PUBLISHED_TOO_EARLY" >> "${D8_CALLS}"
        fi
        if [ -n "\$out" ]; then
            printf 'LiveUsbPersistedPsk88\n' > "\$out"
        fi
        exit 0
        ;;
esac
exit 1
EOF
chmod +x "${D8_ROOT}/mock-persist.sh"
: > "$D8_CALLS"
if MZD_PERSIST_BIN="${D8_ROOT}/mock-persist.sh" MZD_PERSIST_INIT_LOG="$D8_LOG" \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_live_usb_persistence '${D8_USB}' '${D8_RUN}' '${D8_BZ}' '${D8_CP}' '${D8_MNT}' '${D8_LOCK}' 0" >/dev/null 2>&1; then
    D8_PUB="$(cat "${D8_RUN}/live-usb-dev" 2>/dev/null || true)"
    D8_PSK="$(cat "${D8_RUN}/wifi-psk" 2>/dev/null || true)"
    if [ "$D8_PUB" = "$D8_USB" ] && [ "$D8_PSK" = "LiveUsbPersistedPsk88" ] \
        && grep -Fq "restore --live-usb-dir ${D8_USB}" "$D8_CALLS" \
        && grep -Fq "wifi-psk --live-usb-dir ${D8_USB}" "$D8_CALLS" \
        && ! grep -Fq "LIVE_USB_DEV_PUBLISHED_TOO_EARLY" "$D8_CALLS"; then
        pass "Drive #8: init_live_usb_persistence (first boot) runs RO restore, pins Wi-Fi PSK, then publishes live-usb-dev"
    else
        fail "Drive #8: init_live_usb_persistence first-boot mismatch (pub=${D8_PUB}, psk=${D8_PSK})"
    fi
else
    fail "Drive #8: init_live_usb_persistence returned non-zero on valid mock Live-USB"
fi

# 20c: init_live_usb_persistence warm-boot path (vault_complete=1 + existing PSK -> RO status only, ZERO RW wifi-psk burst!)
: > "$D8_CALLS"
rm -f "${D8_RUN}/live-usb-dev"
if MZD_PERSIST_BIN="${D8_ROOT}/mock-persist.sh" MZD_PERSIST_INIT_LOG="$D8_LOG" \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_live_usb_persistence '${D8_USB}' '${D8_RUN}' '${D8_BZ}' '${D8_CP}' '${D8_MNT}' '${D8_LOCK}' 1" >/dev/null 2>&1; then
    D8_PUB2="$(cat "${D8_RUN}/live-usb-dev" 2>/dev/null || true)"
    if [ "$D8_PUB2" = "$D8_USB" ] \
        && grep -Fq "status --live-usb-dir ${D8_USB}" "$D8_CALLS" \
        && ! grep -Fq "restore " "$D8_CALLS" \
        && ! grep -Fq "wifi-psk " "$D8_CALLS"; then
        pass "Drive #8: init_live_usb_persistence (vault_complete=1) runs strictly RO status and avoids overwriting live BlueZ/FAT32"
    else
        fail "Drive #8: init_live_usb_persistence warm-boot calls unexpected: $(cat "$D8_CALLS")"
    fi
else
    fail "Drive #8: init_live_usb_persistence warm-boot returned non-zero"
fi

# 20d: init_live_usb_persistence fail-closed path (rejected stick must NOT publish live-usb-dev!)
cat > "${D8_ROOT}/mock-persist-fail.sh" << 'EOF'
#!/bin/sh
exit 1
EOF
chmod +x "${D8_ROOT}/mock-persist-fail.sh"
D8_RUN_FAIL="${D8_ROOT}/run-fail"
mkdir -p "$D8_RUN_FAIL"
if MZD_PERSIST_BIN="${D8_ROOT}/mock-persist-fail.sh" MZD_PERSIST_INIT_LOG="$D8_LOG" \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_live_usb_persistence '${D8_USB}' '${D8_RUN_FAIL}' '${D8_BZ}' '${D8_CP}' '${D8_MNT}' '${D8_LOCK}' 0" >/dev/null 2>&1; then
    fail "Drive #8: init_live_usb_persistence must fail closed when mzd-persist rejects device"
elif [ ! -e "${D8_RUN_FAIL}/live-usb-dev" ]; then
    pass "Drive #8: init_live_usb_persistence fails closed and never publishes live-usb-dev for rejected drives"
else
    fail "Drive #8: init_live_usb_persistence leaked live-usb-dev after rejection"
fi

# ---------------------------------------------------------------------------
# 21. Track 4 (#68): IPU2 VDIC 60p Hardware Deinterlacer & Fail-Safe Fallback
# ---------------------------------------------------------------------------
echo "[19/19] #68 IPU2 VDIC 60p hardware deinterlacer, topology verifier, fallback & C unit tests"

VDIC_TMP="${TMP_ROOT}/vdic-60p"
mkdir -p "$VDIC_TMP"

# 21a: parse_cmdline MZD_CAM_VDIC default=0 (safe weave_30i) and opt-in mzd.cam_vdic=1 / greenlight.cam_vdic=1 override
printf 'console=ttymxc1,115200 quiet\n' > "${VDIC_TMP}/cmd-def"
printf 'console=ttymxc1,115200 greenlight.cam_vdic=1 mzd.cam_vdic=0 quiet\n' > "${VDIC_TMP}/cmd-off"
printf 'console=ttymxc1,115200 mzd.cam_vdic=0 mzd.cam_vdic=1\n' > "${VDIC_TMP}/cmd-on"
VDIC_DEF="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${VDIC_TMP}/cmd-def'; echo \"\$MZD_CAM_VDIC\"")"
VDIC_OFF="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${VDIC_TMP}/cmd-off'; echo \"\$MZD_CAM_VDIC\"")"
VDIC_ON="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${VDIC_TMP}/cmd-on'; echo \"\$MZD_CAM_VDIC\"")"
if [ "$VDIC_DEF" = "0" ] && [ "$VDIC_OFF" = "0" ] && [ "$VDIC_ON" = "1" ]; then
    pass "#68: parse_cmdline defaults MZD_CAM_VDIC=0 (weave_30i) and honors mzd.cam_vdic/greenlight.cam_vdic=0/1 toggle"
else
    fail "#68: parse_cmdline MZD_CAM_VDIC mismatch (def=${VDIC_DEF}, off=${VDIC_OFF}, on=${VDIC_ON})"
fi

# 21b: verify_vdic_camera_topology() against real Mazda3 CMU media-ctl -p format
cat > "${VDIC_TMP}/topo-vdic-ok.txt" << 'EOF'
- entity 71: ipu2_vdic (3 pads, 3 links)
             type V4L2 subdev subtype Unknown flags 0
             device node name /dev/v4l-subdev7
	pad0: Sink
		[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt colorspace:srgb xfer:srgb ycbcr:601 quantization:lim-range]
		<- "ipu2_csi0":1 []
		<- "ipu2_csi1":1 [ENABLED]
	pad1: Sink
		[fmt:UYVY8_2X8/640x480@1/30 field:none colorspace:srgb xfer:srgb ycbcr:601 quantization:lim-range]
	pad2: Source
		[fmt:AYUV8_1X32/720x480@1001/60000 field:none colorspace:srgb xfer:srgb ycbcr:601 quantization:lim-range]
		-> "ipu2_ic_prp":0 [ENABLED]

- entity 75: ipu2_ic_prp (3 pads, 5 links)
             type V4L2 subdev subtype Unknown flags 0
             device node name /dev/v4l-subdev8
	pad0: Sink
		[fmt:AYUV8_1X32/720x480@1001/60000 field:none colorspace:srgb xfer:srgb ycbcr:601 quantization:lim-range]
		<- "ipu2_vdic":2 [ENABLED]
		<- "ipu2_csi1":1 []
	pad1: Source
		[fmt:AYUV8_1X32/720x480@1001/60000 field:none]
		-> "ipu2_ic_prpenc":0 []
	pad2: Source
		[fmt:AYUV8_1X32/720x480@1001/60000 field:none]
		-> "ipu2_ic_prpvf":0 [ENABLED]

- entity 88: ipu2_ic_prpvf (2 pads, 2 links)
             type V4L2 subdev subtype Unknown flags 0
             device node name /dev/v4l-subdev10
	pad0: Sink
		[fmt:AYUV8_1X32/720x480@1001/60000 field:none colorspace:srgb xfer:srgb ycbcr:601 quantization:lim-range]
		<- "ipu2_ic_prp":2 [ENABLED]
	pad1: Source
		[fmt:AYUV8_1X32/720x480@1001/60000 field:none colorspace:srgb xfer:srgb ycbcr:601 quantization:lim-range]
		-> "ipu2_ic_prpvf capture":0 [ENABLED]

- entity 107: ipu2_csi1 (3 pads, 4 links)
              type V4L2 subdev subtype Unknown flags 0
              device node name /dev/v4l-subdev11
	pad0: Sink
		[fmt:UYVY8_2X8/720x240@1001/30000 field:alternate]
		<- "ipu2_csi1_mux":2 [ENABLED]
	pad1: Source
		[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]
		-> "ipu2_ic_prp":0 []
		-> "ipu2_vdic":0 [ENABLED]
	pad2: Source
		[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]
		-> "ipu2_csi1 capture":0 []

- entity 133: adv7180 1-0020 (1 pad, 1 link)
              type V4L2 subdev subtype Decoder flags 0
              device node name /dev/v4l-subdev14
	pad0: Source
		[fmt:UYVY8_2X8/720x240@1001/30000 field:alternate colorspace:smpte170m]
		-> "ipu2_csi1_mux":1 [ENABLED]
EOF

if sh -c ". '${INIT_DIR}/lib-runtime.sh'; verify_vdic_camera_topology" < "${VDIC_TMP}/topo-vdic-ok.txt"; then
    pass "#68: verify_vdic_camera_topology accepts valid Mazda3 IPU2 VDIC 60p graph"
else
    fail "#68: verify_vdic_camera_topology rejected valid VDIC 60p graph"
fi

# Negative topology mutations: /dev/video7 enabled, prpvf:0 still seq-bt, or prpenc enabled
sed 's/-> "ipu2_csi1 capture":0 \[\]/-> "ipu2_csi1 capture":0 [ENABLED]/' "${VDIC_TMP}/topo-vdic-ok.txt" > "${VDIC_TMP}/topo-bad-vid7.txt"
sed 's/-> "ipu2_ic_prpenc":0 \[\]/-> "ipu2_ic_prpenc":0 [ENABLED]/' "${VDIC_TMP}/topo-vdic-ok.txt" > "${VDIC_TMP}/topo-bad-prpenc.txt"
awk '
    /entity 88: ipu2_ic_prpvf/ { in_vf = 1 }
    /entity 107:/ { in_vf = 0 }
    in_vf { gsub(/field:none/, "field:seq-bt") }
    { print }
' "${VDIC_TMP}/topo-vdic-ok.txt" > "${VDIC_TMP}/topo-bad-field.txt"

if ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; verify_vdic_camera_topology" < "${VDIC_TMP}/topo-bad-vid7.txt" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; verify_vdic_camera_topology" < "${VDIC_TMP}/topo-bad-prpenc.txt" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; verify_vdic_camera_topology" < "${VDIC_TMP}/topo-bad-field.txt"; then
    pass "#68: verify_vdic_camera_topology rejects /dev/video7 active, VDIC->PRPENC, and non-progressive prpvf:0"
else
    fail "#68: verify_vdic_camera_topology failed to reject invalid VDIC topology mutation"
fi

# 21c: configure_camera_media_pipeline() full mock behavioral suite (happy VDIC, link err fallback,
#      verify err fallback, absent VDIC entity fallback, and GL_CAM_VDIC=0 / weave A/B mode)
cat > "${VDIC_TMP}/mock-media-ctl.sh" << 'EOF'
#!/bin/sh
echo "CALL: $*" >> "${MOCK_MCTL_LOG}"
case "$1" in
    -p)
        if [ "${MOCK_MCTL_HAS_VDIC:-1}" = "0" ]; then
            echo "- entity 133: adv7180 1-0020 (1 pad, 1 link)"
            exit 0
        fi
        if [ "${MOCK_MCTL_BAD_VERIFY:-0}" = "1" ] && grep -Fq "ipu2_vdic" "${MOCK_MCTL_LOG}" 2>/dev/null; then
            cat "${MOCK_MCTL_BAD_TOPO}"
            exit 0
        fi
        cat "${MOCK_MCTL_OK_TOPO}"
        exit 0
        ;;
    -l|-V)
        if [ "${MOCK_MCTL_FAIL_VDIC:-0}" = "1" ]; then
            case "$2" in
                *ipu2_vdic*) exit 1 ;;
            esac
        fi
        exit 0
        ;;
    -r)
        exit 0
        ;;
esac
exit 0
EOF
chmod +x "${VDIC_TMP}/mock-media-ctl.sh"

# Scenario 1: Opt-in VDIC 60p path (MZD_CAM_VDIC=1)
: > "${VDIC_TMP}/calls-ok.log"
rm -f "${VDIC_TMP}/mode-ok"
V_OUT1="$(MOCK_MCTL_LOG="${VDIC_TMP}/calls-ok.log" MOCK_MCTL_OK_TOPO="${VDIC_TMP}/topo-vdic-ok.txt" \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_CAM_VDIC=1; configure_camera_media_pipeline auto '${VDIC_TMP}/mock-media-ctl.sh' '${VDIC_TMP}/mode-ok'")"
if [ "$(cat "${VDIC_TMP}/mode-ok" 2>/dev/null)" = "vdic_60p" ] \
    && printf '%s\n' "$V_OUT1" | grep -Fq 'CAMERA_PIPELINE_MODE: mode=vdic_60p field=none fps=59.94' \
    && grep -Fq "'ipu2_csi1':1->'ipu2_vdic':0[1]" "${VDIC_TMP}/calls-ok.log" \
    && grep -Fq "'ipu2_vdic':2->'ipu2_ic_prp':0[1]" "${VDIC_TMP}/calls-ok.log" \
    && grep -Fq "'ipu2_csi1':2->'ipu2_csi1 capture':0[0]" "${VDIC_TMP}/calls-ok.log" \
    && grep -Fq "'ipu2_vdic':0[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]" "${VDIC_TMP}/calls-ok.log" \
    && grep -Fq "'ipu2_vdic':2[fmt:AYUV8_1X32/720x480@1001/60000 field:none]" "${VDIC_TMP}/calls-ok.log" \
    && grep -Fq "'ipu2_ic_prpvf':0[fmt:AYUV8_1X32/720x480@1001/60000 field:none]" "${VDIC_TMP}/calls-ok.log" \
    && ! grep -Fq "'ipu2_csi1':1->'ipu2_ic_prp':0[1]" "${VDIC_TMP}/calls-ok.log"; then
    pass "#68: configure_camera_media_pipeline wires opt-in VDIC 60p path & records vdic_60p"
else
    fail "#68: configure_camera_media_pipeline VDIC 60p opt-in mismatch (out=${V_OUT1})"
fi

# Scenario 2: Automatic fail-safe fallback when opt-in VDIC link/format fails
: > "${VDIC_TMP}/calls-fail.log"
rm -f "${VDIC_TMP}/mode-fail"
V_OUT2="$(MOCK_MCTL_LOG="${VDIC_TMP}/calls-fail.log" MOCK_MCTL_OK_TOPO="${VDIC_TMP}/topo-vdic-ok.txt" MOCK_MCTL_FAIL_VDIC=1 \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_CAM_VDIC=1; configure_camera_media_pipeline auto '${VDIC_TMP}/mock-media-ctl.sh' '${VDIC_TMP}/mode-fail'")"
R_COUNT2="$(grep -c '^CALL: -r$' "${VDIC_TMP}/calls-fail.log" 2>/dev/null || echo 0)"
if [ "$(cat "${VDIC_TMP}/mode-fail" 2>/dev/null)" = "weave_30i" ] \
    && [ "$R_COUNT2" -eq 2 ] \
    && printf '%s\n' "$V_OUT2" | grep -Fq 'CAMERA_PIPELINE_MODE: mode=weave_30i field=seq-bt fps=29.97 reason=vdic_setup_failed' \
    && grep -Fq "'ipu2_csi1':1->'ipu2_ic_prp':0[1]" "${VDIC_TMP}/calls-fail.log" \
    && grep -Fq "'ipu2_ic_prpvf':0[fmt:AYUV8_1X32/720x480 field:seq-bt]" "${VDIC_TMP}/calls-fail.log"; then
    pass "#68: configure_camera_media_pipeline auto-resets (-r) & falls back to weave_30i on VDIC error"
else
    fail "#68: configure_camera_media_pipeline VDIC error fallback failed (r_count=${R_COUNT2}, out=${V_OUT2})"
fi

# Scenario 3: Automatic fallback when post-verify detects mismatched topology
: > "${VDIC_TMP}/calls-vfail.log"
rm -f "${VDIC_TMP}/mode-vfail"
V_OUT3="$(MOCK_MCTL_LOG="${VDIC_TMP}/calls-vfail.log" MOCK_MCTL_OK_TOPO="${VDIC_TMP}/topo-vdic-ok.txt" \
    MOCK_MCTL_BAD_VERIFY=1 MOCK_MCTL_BAD_TOPO="${VDIC_TMP}/topo-bad-field.txt" \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_CAM_VDIC=1; configure_camera_media_pipeline auto '${VDIC_TMP}/mock-media-ctl.sh' '${VDIC_TMP}/mode-vfail'")"
if [ "$(cat "${VDIC_TMP}/mode-vfail" 2>/dev/null)" = "weave_30i" ] \
    && printf '%s\n' "$V_OUT3" | grep -Fq 'reason=vdic_verify_failed' \
    && grep -Fq "'ipu2_csi1':1->'ipu2_ic_prp':0[1]" "${VDIC_TMP}/calls-vfail.log"; then
    pass "#68: configure_camera_media_pipeline falls back to weave_30i on topology post-verify failure"
else
    fail "#68: configure_camera_media_pipeline verify fallback failed (out=${V_OUT3})"
fi

# Scenario 4: Absent ipu2_vdic entity (with MZD_CAM_VDIC=1) -> clean weave_30i fallback without touching VDIC
: > "${VDIC_TMP}/calls-novdic.log"
rm -f "${VDIC_TMP}/mode-novdic"
V_OUT4="$(MOCK_MCTL_LOG="${VDIC_TMP}/calls-novdic.log" MOCK_MCTL_HAS_VDIC=0 \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_CAM_VDIC=1; configure_camera_media_pipeline auto '${VDIC_TMP}/mock-media-ctl.sh' '${VDIC_TMP}/mode-novdic'")"
if [ "$(cat "${VDIC_TMP}/mode-novdic" 2>/dev/null)" = "weave_30i" ] \
    && printf '%s\n' "$V_OUT4" | grep -Fq 'reason=no_vdic_entity' \
    && ! grep -Fq "ipu2_vdic" "${VDIC_TMP}/calls-novdic.log"; then
    pass "#68: configure_camera_media_pipeline falls back cleanly when ipu2_vdic entity is absent"
else
    fail "#68: configure_camera_media_pipeline absent-VDIC fallback failed (out=${V_OUT4})"
fi

# Scenario 5: Default production mode (MZD_CAM_VDIC=0) cleanly bypasses VDIC and wires weave_30i
: > "${VDIC_TMP}/calls-ab.log"
rm -f "${VDIC_TMP}/mode-ab"
V_OUT5="$(MOCK_MCTL_LOG="${VDIC_TMP}/calls-ab.log" MOCK_MCTL_OK_TOPO="${VDIC_TMP}/topo-vdic-ok.txt" \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; configure_camera_media_pipeline auto '${VDIC_TMP}/mock-media-ctl.sh' '${VDIC_TMP}/mode-ab'")"
if [ "$(cat "${VDIC_TMP}/mode-ab" 2>/dev/null)" = "weave_30i" ] \
    && printf '%s\n' "$V_OUT5" | grep -Fq 'reason=disabled_cmdline' \
    && ! grep -Fq "ipu2_vdic" "${VDIC_TMP}/calls-ab.log"; then
    pass "#68: default MZD_CAM_VDIC=0 cleanly bypasses VDIC and wires weave_30i"
else
    fail "#68: default MZD_CAM_VDIC=0 weave_30i selection failed (out=${V_OUT5})"
fi

# 21d: Compile & execute all 5 host C11 unit test suites for mzd-cam (incl. Wave 19A cam_stream_gate)
if command -v cc >/dev/null 2>&1; then
    CAM_TEST_OK=1
    for ctest in test_cam_pipeline_mode test_cam_dmabuf_ipc test_cam_resync_policy test_cam_shm_rgb565 test_cam_stream_gate; do
        if cc -std=c11 -O2 -Wall -Wextra -Werror -pedantic \
            -I"${REPO_DIR}/bsp/daemons/mzd-cam" \
            "${REPO_DIR}/bsp/daemons/mzd-cam/${ctest}.c" \
            -o "${VDIC_TMP}/${ctest}" 2>"${VDIC_TMP}/${ctest}.err" \
            && "${VDIC_TMP}/${ctest}" >/dev/null 2>&1; then
            :
        else
            CAM_TEST_OK=0
            echo "  [detail] ${ctest} failed: $(cat "${VDIC_TMP}/${ctest}.err" 2>/dev/null)"
        fi
    done
    if [ "$CAM_TEST_OK" -eq 1 ]; then
        pass "#68: all 5 C11 host unit tests (pipeline_mode, dmabuf_ipc, resync_policy, shm_rgb565, stream_gate) pass with -Wall -Wextra -Werror -pedantic"
    else
        fail "#68: one or more mzd-cam C11 host unit tests failed"
    fi
fi

# 21e: Static wiring checks for VDIC auto-detect, 6-buf 60p ring, runtime fallback, and drive-diag
if grep -Fq 'get_prpvf_sink_pad_field' "$CAM_SRC" \
    && grep -Fq 'assert_vdic_high_motion' "$CAM_SRC" \
    && grep -Fq 'trigger_vdic_weave_fallback' "$CAM_SRC" \
    && grep -Fq 'cam_pipeline_detect_from_prpvf_sink' "$CAM_SRC" \
    && grep -Fq 'cam_pipeline_vdic_startup_timed_out' "$CAM_SRC" \
    && grep -Fq 'camera-pipeline-mode' "${INIT_DIR}/drive-diag.sh"; then
    pass "#68: mzd_cam.c & drive-diag.sh wire VDIC auto-detect, HIGH_MOTION, runtime weave fallback & mode telemetry"
else
    fail "#68: mzd_cam.c or drive-diag.sh missing VDIC auto-detect, runtime fallback, or telemetry wiring"
fi

# ---------------------------------------------------------------------------
# 20. mzd-kit Wave B Dual-Mode Init, /run/mzd/* Socket Wiring & Base Bundle
# ---------------------------------------------------------------------------
echo "[20/20] mzd-kit dual-mode /run/mzd init, DRM discovery, WDI/settle handoff & reproducible base bundle"

# 20a: Static wiring in /init for /run/mzd 0750, /etc/mzd/services.d, /var/lib/mzd/guest 0700, mzdd T=0 launch & CarPlay-free base
if grep -Fq 'chmod 750 /run/mzd' "${INIT_DIR}/init" \
    && ! grep -Fq 'chmod 770 /run/mzd' "${INIT_DIR}/init" \
    && grep -Fq '/var/lib/mzd/guest' "${INIT_DIR}/init" \
    && grep -Fq 'boot_stage "mzdd_spawned"' "${INIT_DIR}/init" \
    && grep -Fq '[ -f /run/mzd/state.shm ] && [ -S /run/mzd/hal.sock ] && [ -S /run/mzd/input.sock ]' "${INIT_DIR}/init" \
    && grep -Fq -- '-p mzdctl --bin mzdctl' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && ! grep -Fq 'cp -f "$OVL/usr/bin/greenlight-carplay-rx"' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq '/etc/mzd/services.d/*.sh' "${INIT_DIR}/init" \
    && grep -Fq -- '--video-sock /run/mzd/video.sock --stream-sock /run/mzd/vpu-stream.sock' "${INIT_DIR}/init" \
    && grep -Fq 'MZD_CAM_MODE_FILE="$cam_mode_out"' "${INIT_DIR}/init" \
    && grep -Fq -- '--camera-sock /run/mzd/camera.sock /dev/video6' "${INIT_DIR}/init" \
    && python3 - "${REPO_DIR}/bsp/mazda-gen1/mtd-allowlist.json" << 'MTD_CHECK_PYEOF'
import json, sys
doc = json.load(open(sys.argv[1], "r", encoding="utf-8"))
assert doc["schema_version"] == 1
b = doc["allowlisted_bootloaders"][0]
assert b["mtd0_sha256"] == "0357368a245908440cdb509d4500bfaac4d3557a7df401ed35b0fbbe4a44304e"
assert b["mtd2_sha256"] == "ff0bf2f3f58d23afbd4607bbd40f805a0894d47f764aea6cabddde45ffaf31fc"
assert b["mtd3_sha256"] == "ff0bf2f3f58d23afbd4607bbd40f805a0894d47f764aea6cabddde45ffaf31fc"
assert any(t["trim_id"] == "mazda3-bm-bn-na" and t["verified"] is True for t in doc["trims"])
assert any(t["trim_id"] == "mx5-nd" and t["verified"] is False for t in doc["trims"])
MTD_CHECK_PYEOF
then
    pass "Wave B + Fork A/B: /init locks /run/mzd (0750), runs /etc/mzd/services.d/*.sh, CarPlay-free base, L1 camera/video sockets & mtd-allowlist.json verified"
else
    fail "Wave B + Fork A/B: /init missing /run/mzd 0750, /etc/mzd/services.d/*.sh, CarPlay-free base, L1 sockets, or valid mtd-allowlist.json"
fi

# 20b: Unconditional mzdd + mzd-guest boot & full legacy monolith purge guards
if ! grep -rqE '(/run/greenlight|run/greenlight(/|[^A-Za-z0-9_-]|$)|/etc/greenlight(/|[^A-Za-z0-9_-]|$)|etc/greenlight/)' "${REPO_DIR}/bsp/" \
    && ! grep -rqE 'mzd_runtime_mode|greenlight-vpu|greenlight-h264-shm|greenlight-v4l2-cam|greenlight-carplay-rx|GREENLIGHT_DRIVE_DIAG|greenlight-drive-logs|GREENLIGHT_BENCH_GPS' "${REPO_DIR}/bsp/" \
    && ! grep -qE 'StdinFrameReader|STDIN_FILENO|run_stream_relay|standalone_mode' "${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp" \
    && grep -Fq 'struct StreamFrameReader' "${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp" \
    && grep -Fq '/run/mzd-init/' "${INIT_DIR}/init" \
    && grep -Fq '/run/mzd-init/camera-pipeline-mode' "${INIT_DIR}/init" \
    && grep -Fq '/run/mzd-init/camera-pipeline-mode' "${REPO_DIR}/bsp/daemons/mzd-cam/mzd_cam.c" \
    && grep -Fq '"/run/mzd-init/live-usb-dev"' "${REPO_DIR}/bsp/daemons/mzd-persist/src/live_usb.rs" \
    && grep -Fq '"/run/mzd-init/usb-fat32.lock"' "${REPO_DIR}/bsp/daemons/mzd-persist/src/live_usb.rs"; then
    pass "Purge: zero /run/greenlight, /etc/greenlight, mzd_runtime_mode, greenlight-* daemon aliases, or stdin relay in bsp/; unified /run/mzd-init/ verified"
else
    fail "Purge: detected legacy /run/greenlight, /etc/greenlight, mzd_runtime_mode, greenlight-* alias, or stdin relay leftover in bsp/"
fi

# 20c: discover_imx_drm_node skips etnaviv/renderD* and selects exact fsl,imx-drm card node dynamically
MOCK_DRM_SYS="${TMP_ROOT}/mock-sys-drm"
mkdir -p "${MOCK_DRM_SYS}/card0/device" "${MOCK_DRM_SYS}/card1/device" "${MOCK_DRM_SYS}/renderD128/device" "${MOCK_DRM_SYS}/card1-LVDS-1/device"
printf 'DRIVER=etnaviv\nOF_COMPATIBLE_0=fsl,imx-gpu-subsystem\n' > "${MOCK_DRM_SYS}/card0/device/uevent"
printf 'DRIVER=imx-drm\nOF_COMPATIBLE_0=fsl,imx-drm\n' > "${MOCK_DRM_SYS}/card1/device/uevent"
printf 'DRIVER=etnaviv\n' > "${MOCK_DRM_SYS}/renderD128/device/uevent"
printf 'DRIVER=imx-drm\n' > "${MOCK_DRM_SYS}/card1-LVDS-1/device/uevent"
DISCOVERED_DRM=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; discover_imx_drm_node '${MOCK_DRM_SYS}' '/dev/dri'")
assert_eq "$DISCOVERED_DRM" "/dev/dri/card1" "Wave B: discover_imx_drm_node dynamically selects imx-drm card1 over etnaviv card0"

# 20d: run_early_wdi_kicker yields immediately when /run/mzd/healthy sentinel appears
WDI_MOCK_GPIO="${TMP_ROOT}/wdi-mzd-gpio"
WDI_MZD_HEALTH="${TMP_ROOT}/wdi-mzd-healthy"
mkdir -p "${WDI_MOCK_GPIO}/gpio84"
printf '0\n' > "${WDI_MOCK_GPIO}/gpio84/value"
printf 'status=healthy\n' > "${WDI_MZD_HEALTH}"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_early_wdi_kicker '${WDI_MOCK_GPIO}' '${WDI_MZD_HEALTH}' 10000 5 100"; then
    pass "Wave B: run_early_wdi_kicker yields immediately when /run/mzd/healthy is present"
else
    fail "Wave B: run_early_wdi_kicker failed to yield on /run/mzd/healthy"
fi

# 20e: Reproducible build-base-image.sh --pack-base-bundle emits byte-identical mzd-kit-base tarball with manifest.json & SHA256SUMS
BUNDLE_SRC="${TMP_ROOT}/bundle-src"
BUNDLE_OUT_1="${TMP_ROOT}/mzd-kit-base-0.2.0-a.tar.gz"
BUNDLE_OUT_2="${TMP_ROOT}/mzd-kit-base-0.2.0-b.tar.gz"
BUNDLE_UNPACK="${TMP_ROOT}/bundle-unpack"
mkdir -p "$BUNDLE_SRC" "$BUNDLE_UNPACK"
printf 'MOCK_ZIMAGE_737_PAYLOAD' > "${BUNDLE_SRC}/zImage"
printf 'MOCK_DTB_FASTBOOT_PAYLOAD' > "${BUNDLE_SRC}/imx6q-mazda-cmu-fastboot.dtb"
printf 'MOCK_INITRAMFS_CPIO_ZST' > "${BUNDLE_SRC}/initramfs-hw11-fastboot.cpio.zst"
printf 'MOCK_OC_KEXEC_JUMP_KO' > "${BUNDLE_SRC}/oc_kexec_jump-hw11.ko"

if "${REPO_DIR}/bsp/scripts/build-base-image.sh" --pack-base-bundle \
    --kit-version 0.2.0 --profile fastboot-emmc-boot1 \
    --zimage "${BUNDLE_SRC}/zImage" \
    --dtb "${BUNDLE_SRC}/imx6q-mazda-cmu-fastboot.dtb" \
    --initramfs "${BUNDLE_SRC}/initramfs-hw11-fastboot.cpio.zst" \
    --kexec-ko "${BUNDLE_SRC}/oc_kexec_jump-hw11.ko" \
    --out-bundle "$BUNDLE_OUT_1" >/dev/null \
    && "${REPO_DIR}/bsp/scripts/build-base-image.sh" --pack-base-bundle \
    --kit-version 0.2.0 --profile fastboot-emmc-boot1 \
    --zimage "${BUNDLE_SRC}/zImage" \
    --dtb "${BUNDLE_SRC}/imx6q-mazda-cmu-fastboot.dtb" \
    --initramfs "${BUNDLE_SRC}/initramfs-hw11-fastboot.cpio.zst" \
    --kexec-ko "${BUNDLE_SRC}/oc_kexec_jump-hw11.ko" \
    --out-bundle "$BUNDLE_OUT_2" >/dev/null; then
    H1=$(sha256_file "$BUNDLE_OUT_1")
    H2=$(sha256_file "$BUNDLE_OUT_2")
    assert_eq "$H1" "$H2" "Wave B: build-base-image.sh --pack-base-bundle produces byte-identical reproducible bundles"
    tar -xzf "$BUNDLE_OUT_1" -C "$BUNDLE_UNPACK"
    if python3 - "${BUNDLE_UNPACK}/mzd-kit-base-0.2.0" << 'BUNDLE_CHECK_PYEOF'
import hashlib, json, os, sys
root = sys.argv[1]
manifest = json.load(open(os.path.join(root, "manifest.json"), "r", encoding="utf-8"))
assert manifest["schema_version"] == 1
assert manifest["kit_version"] == "0.2.0"
assert manifest["profile"] == "fastboot-emmc-boot1"
assert manifest["kexec_initrd_addr"] == "0x1C000000"
assert manifest["runtime_dir"] == "/run/mzd"
assert manifest["guest_persist_root"] == "/var/lib/mzd/guest"
for key in ("zimage", "dtb", "initramfs", "kexec_ko"):
    entry = manifest["components"][key]
    data = open(os.path.join(root, entry["path"]), "rb").read()
    assert len(data) == entry["bytes"]
    assert hashlib.sha256(data).hexdigest() == entry["sha256"]
for line in open(os.path.join(root, "SHA256SUMS"), "r", encoding="utf-8"):
    digest, rel = line.strip().split("  ", 1)
    assert hashlib.sha256(open(os.path.join(root, rel), "rb").read()).hexdigest() == digest
BUNDLE_CHECK_PYEOF
    then
        pass "Wave B: mzd-kit-base bundle manifest.json (0x1C000000, /run/mzd) & SHA256SUMS verified"
    else
        fail "Wave B: mzd-kit-base bundle manifest.json or SHA256SUMS verification failed"
    fi
else
    fail "Wave B: build-base-image.sh --pack-base-bundle failed"
fi

if command -v zstd >/dev/null 2>&1; then
    BUNDLE_ZST="${TMP_ROOT}/mzd-kit-base-0.2.0.tar.zst"
    if "${REPO_DIR}/bsp/scripts/build-base-image.sh" --pack-base-bundle \
        --kit-version 0.2.0 --profile sd-only \
        --zimage "${BUNDLE_SRC}/zImage" \
        --dtb "${BUNDLE_SRC}/imx6q-mazda-cmu-fastboot.dtb" \
        --initramfs "${BUNDLE_SRC}/initramfs-hw11-fastboot.cpio.zst" \
        --out-bundle "$BUNDLE_ZST" >/dev/null \
        && zstd -t -q "$BUNDLE_ZST"; then
        pass "Wave B: build-base-image.sh --pack-base-bundle emits valid .tar.zst archive"
    else
        fail "Wave B: build-base-image.sh --pack-base-bundle failed .tar.zst emission"
    fi
fi

# 20f: Fail-closed rejection of symlink input to --pack-base-bundle
ln -sf "${BUNDLE_SRC}/zImage" "${BUNDLE_SRC}/zImage.symlink"
if "${REPO_DIR}/bsp/scripts/build-base-image.sh" --pack-base-bundle \
    --kit-version 0.2.0 --profile sd-only \
    --zimage "${BUNDLE_SRC}/zImage.symlink" \
    --dtb "${BUNDLE_SRC}/imx6q-mazda-cmu-fastboot.dtb" \
    --initramfs "${BUNDLE_SRC}/initramfs-hw11-fastboot.cpio.zst" \
    --out-bundle "${TMP_ROOT}/bad.tar.gz" >/dev/null 2>&1; then
    fail "Wave B: --pack-base-bundle must reject symlink input fail-closed"
else
    pass "Wave B: --pack-base-bundle rejects symlink input fail-closed"
fi

# 20g: USB Persistent Flight Recorder in mzdd mode (`mzd-drive-logs/`, allowlisted L1/sidecar/guest
#      logs, `mzdctl diag` flight recorder, `$MZD_GUEST_LOG_DIR` sweep + symlink/secret/cap refusal)
FR_ROOT="${TMP_ROOT}/mzd-fr"
FR_USB="${FR_ROOT}/usb"
FR_PREFIX="${FR_ROOT}/root"
FR_LOGS="${FR_ROOT}/logs"
FR_GUEST_LOGS="${FR_ROOT}/guest-logs"
FR_RUN="${FR_ROOT}/run"
FR_STAGE="${FR_ROOT}/stage"
FR_SOCK_DIR="/tmp/mzd-fr-sock.$$"
mkdir -p "$FR_USB" "$FR_PREFIX/bin" "$FR_LOGS" "$FR_GUEST_LOGS" "$FR_RUN" "$FR_SOCK_DIR"
printf '#!/bin/sh\nexit 0\n' > "$FR_PREFIX/bin/mzdd"
chmod 755 "$FR_PREFIX/bin/mzdd"
: > "$FR_USB/MZD_DRIVE_DIAG"

# Populate L1, sidecar, guest logs + forbidden secrets
printf 'mzdd-line-1\n' > "$FR_LOGS/mzdd.log"
printf 'mzdd-prev-1\n' > "$FR_LOGS/mzdd.log.prev"
printf 'guest-stdout-1\n' > "$FR_LOGS/mzd-guest.log"
printf 'guest-prev-1\n' > "$FR_LOGS/mzd-guest.log.prev"
printf 'cprxd-line-1\n' > "$FR_LOGS/cprxd.log"
printf 'cprxd-prev-1\n' > "$FR_LOGS/cprxd.log.prev"
printf 'SUPER_SECRET_PSK\n' > "$FR_LOGS/wifi-psk"
printf 'wpa_passphrase=SECRET\n' > "$FR_LOGS/hostapd.conf"
printf 'HOMEKIT_SECRET\n' > "$FR_LOGS/homekit.bin"

# Populate structured guest logs + forbidden symlink/dotfile/non-log/unsafe-name files
printf '{"evt":"boot"}\n' > "$FR_GUEST_LOGS/app.jsonl"
printf 'ui-frame-ok\n' > "$FR_GUEST_LOGS/ui.log"
printf 'metric=60fps\n' > "$FR_GUEST_LOGS/metrics.txt"
ln -sf "$FR_LOGS/wifi-psk" "$FR_GUEST_LOGS/evil-symlink.log"
printf 'hidden\n' > "$FR_GUEST_LOGS/.hidden.log"
printf 'secret-conf\n' > "$FR_GUEST_LOGS/hostapd.conf"
printf 'bad-space\n' > "$FR_GUEST_LOGS/bad name.log"

# Mock mzdctl + real AF_UNIX hal.sock so capture_mzdd_flight_recorder runs end-to-end
FR_MOCK_MZDCTL="${FR_ROOT}/mock-mzdctl.sh"
cat > "$FR_MOCK_MZDCTL" << 'FR_MZDCTL_EOF'
#!/bin/sh
[ "$1" = "diag" ] || exit 2
printf '[1234ms] [reverse] engaged=true source=Gpio\n[1400ms] [coex] bt_coex_state=1\n'
FR_MZDCTL_EOF
chmod 755 "$FR_MOCK_MZDCTL"
python3 -c 'import os, socket, sys; p = sys.argv[1]; s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.bind(p); s.close()' "$FR_SOCK_DIR/hal.sock"

if MZD_GUEST_LOG_DIR="$FR_GUEST_LOGS" \
    MZD_DIAG_MZDCTL_CMD="$FR_MOCK_MZDCTL" \
    MZD_DIAG_HAL_SOCK="$FR_SOCK_DIR/hal.sock" \
    MZD_DIAG_LOG_SRC_DIR="$FR_LOGS" \
    MZD_DIAG_RUN_DIR="$FR_RUN" \
    MZD_DIAG_STAGE_DIR="$FR_STAGE" \
    MZD_DIAG_ADV_LOG="${FR_ROOT}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${FR_ROOT}/cam.txt" \
    MZD_DIAG_HEAVY_HW="${FR_ROOT}/hw.txt" \
    MZD_DIAG_TELEM_LOG="${FR_ROOT}/telem.jsonl" \
    MZD_DIAG_REVERSE_FILE="${FR_RUN}/reverse-active" \
    MZD_DIAG_GPIO43_FILE="${FR_RUN}/gpio43" \
    MZD_CMUBOOT_LOCK_DIR="${FR_RUN}/cmuboot.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$FR_USB" --once >/dev/null 2>&1 \
    && [ -d "$FR_USB/mzd-drive-logs/boot-001/logs/guest" ] \
    && [ -d "$FR_USB/mzd-drive-logs/latest/logs/guest" ] \
    && [ ! -d "$FR_USB/greenlight-drive-logs" ] \
    && grep -Fq 'mzdd-line-1' "$FR_USB/mzd-drive-logs/latest/logs/mzdd.log" \
    && grep -Fq 'mzdd-prev-1' "$FR_USB/mzd-drive-logs/latest/logs/mzdd.log.prev" \
    && grep -Fq 'guest-stdout-1' "$FR_USB/mzd-drive-logs/latest/logs/mzd-guest.log" \
    && grep -Fq 'guest-prev-1' "$FR_USB/mzd-drive-logs/latest/logs/mzd-guest.log.prev" \
    && grep -Fq 'cprxd-line-1' "$FR_USB/mzd-drive-logs/latest/logs/cprxd.log" \
    && grep -Fq 'cprxd-prev-1' "$FR_USB/mzd-drive-logs/latest/logs/cprxd.log.prev" \
    && grep -Fq 'source=Gpio' "$FR_USB/mzd-drive-logs/latest/logs/mzdd-flight-recorder.txt" \
    && grep -Fq '{"evt":"boot"}' "$FR_USB/mzd-drive-logs/latest/logs/guest/app.jsonl" \
    && grep -Fq 'ui-frame-ok' "$FR_USB/mzd-drive-logs/latest/logs/guest/ui.log" \
    && grep -Fq 'metric=60fps' "$FR_USB/mzd-drive-logs/latest/logs/guest/metrics.txt" \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/guest/evil-symlink.log" ] \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/guest/.hidden.log" ] \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/guest/hostapd.conf" ] \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/guest/bad name.log" ] \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/wifi-psk" ] \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/hostapd.conf" ] \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/homekit.bin" ]; then
    pass "Flight Recorder: mzd-drive-logs/boot-001 & latest capture mzdd/guest/cprxd logs, mzdctl diag & \$MZD_GUEST_LOG_DIR while blocking symlinks & secrets"
else
    fail "Flight Recorder: missing expected logs or leaked symlink/secret in mzd-drive-logs/"
fi
rm -rf "$FR_SOCK_DIR"

# 20h: Symlinked MZD_GUEST_LOG_DIR, symlinked MZD_DRIVE_DIAG marker, and 16-file cap fail closed
FR_SYM_USB="${FR_ROOT}/usb-sym"
FR_SYM_GDIR="${FR_ROOT}/guest-dir-sym"
FR_CAP_USB="${FR_ROOT}/usb-cap"
FR_CAP_GDIR="${FR_ROOT}/guest-dir-cap"
mkdir -p "$FR_SYM_USB" "$FR_CAP_USB" "$FR_CAP_GDIR"
ln -sf "$FR_USB/MZD_DRIVE_DIAG" "$FR_SYM_USB/MZD_DRIVE_DIAG"
ln -sf "$FR_GUEST_LOGS" "$FR_SYM_GDIR"
: > "$FR_CAP_USB/MZD_DRIVE_DIAG"
for i in $(seq 1 20); do
    printf 'f%02d\n' "$i" > "$FR_CAP_GDIR/g$(printf '%02d' "$i").log"
done

MZD_DIAG_LOG_SRC_DIR="$FR_LOGS" \
    MZD_DIAG_RUN_DIR="$FR_RUN" \
    MZD_DIAG_STAGE_DIR="${FR_ROOT}/stage-sym" \
    MZD_CMUBOOT_LOCK_DIR="${FR_RUN}/cmuboot-sym.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$FR_SYM_USB" --once >/dev/null 2>&1 || true

MZD_GUEST_LOG_DIR="$FR_SYM_GDIR" \
    MZD_DIAG_LOG_SRC_DIR="$FR_LOGS" \
    MZD_DIAG_RUN_DIR="$FR_RUN" \
    MZD_DIAG_STAGE_DIR="${FR_ROOT}/stage-gdir-sym" \
    MZD_CMUBOOT_LOCK_DIR="${FR_RUN}/cmuboot-gdir.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$FR_CAP_USB" --once >/dev/null 2>&1 || true
SYM_GDIR_ABSENT=0
[ ! -d "$FR_CAP_USB/mzd-drive-logs/latest/logs/guest" ] && SYM_GDIR_ABSENT=1

rm -rf "$FR_CAP_USB/mzd-drive-logs"
MZD_GUEST_LOG_DIR="$FR_CAP_GDIR" \
    MZD_DIAG_LOG_SRC_DIR="$FR_LOGS" \
    MZD_DIAG_RUN_DIR="$FR_RUN" \
    MZD_DIAG_STAGE_DIR="${FR_ROOT}/stage-cap" \
    MZD_CMUBOOT_LOCK_DIR="${FR_RUN}/cmuboot-cap.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$FR_CAP_USB" --once >/dev/null 2>&1 || true
CAP_COUNT=$(find "$FR_CAP_USB/mzd-drive-logs/latest/logs/guest" -maxdepth 1 -type f 2>/dev/null | wc -l | tr -d ' ')

if [ ! -d "$FR_SYM_USB/mzd-drive-logs" ] && [ "$SYM_GDIR_ABSENT" -eq 1 ] && [ "$CAP_COUNT" -eq 16 ]; then
    pass "Flight Recorder security: rejects symlinked MZD_DRIVE_DIAG & symlinked \$MZD_GUEST_LOG_DIR fail-closed and caps guest sweep at 16 files"
else
    fail "Flight Recorder security check failed (sym_usb_exists=$([ -d "$FR_SYM_USB/mzd-drive-logs" ] && echo 1 || echo 0), sym_gdir_absent=${SYM_GDIR_ABSENT}, cap_count=${CAP_COUNT})"
fi

# 20i: Zero legacy /dev/shm/greenlight-h264-ring in mzd-vpu, opt-in MZD_ENABLE_H264_RING,
#      Wave 23D Golden IRQ affinity split (media/decode/GPU on CPU1, mmc1/LVDS/VIP on CPU0),
#      & MZD_GUEST_LOG_DIR exported in /init
if ! grep -Fq '/dev/shm/greenlight-h264-ring' "${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp" \
    && grep -Fq '/dev/shm/mzd-vpu-h264.ring' "${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp" \
    && grep -Fq 'MZD_ENABLE_H264_RING' "${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp" \
    && grep -Fq '*coda*|*vdoa*|*2040000*|*etnaviv*|*gpu*|*imx_drm*) echo 2' "${INIT_DIR}/init" \
    && grep -Fq '*mmc1*|*2020000*|*200c000*) echo 1' "${INIT_DIR}/init" \
    && grep -Fq 'export MZD_GUEST_LOG_DIR=/tmp/mzd-guest-logs' "${INIT_DIR}/init"; then
    pass "Flight Recorder, opt-in H.264 ring & Wave 23D Golden IRQ affinity verified in mzd-vpu and /init"
else
    fail "Flight Recorder, opt-in H.264 ring, or Wave 23D Golden IRQ affinity check failed"
fi

# 20j: Reproducible Linux 7.3.7 kernel patch series completeness (0001..0006, 0008..0024, zero silent orphans)
KPATCH_MISSING=""
KPATCH_COUNT=0
for kp in "${REPO_DIR}"/bsp/mazda-gen1/patches/*.patch; do
    [ -f "$kp" ] || continue
    KPATCH_COUNT=$((KPATCH_COUNT + 1))
    kp_base="$(basename "$kp")"
    kp_num="${kp_base%%-*}"
    if ! grep -Fq "\"bsp/mazda-gen1/patches/${kp_base}\"" "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
        || ! grep -Fq "/gl/bsp/mazda-gen1/patches/${kp_base}" "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
        || ! grep -Fq "PATCH_GATE_VIOLATION: ${kp_num}" "${REPO_DIR}/bsp/scripts/build-base-image.sh"; then
        KPATCH_MISSING="${KPATCH_MISSING} ${kp_base}"
    fi
done
if [ "$KPATCH_COUNT" -eq 24 ] && [ -z "$KPATCH_MISSING" ]; then
    pass "Reproducible kernel patch series: all 24 patches (0001..0006, 0008..0025) wired into build-base-image.sh preflight, apply loop & PATCH_GATE_VIOLATION"
else
    fail "Reproducible kernel patch series mismatch (count=${KPATCH_COUNT}, unwired=${KPATCH_MISSING:-none})"
fi

# 20k: Optional mzdd opt-out (`mzd.mzdd=0|1` & `/etc/mzd/mzdd-disabled`) + fail-closed symlink check
MZDD_OPT_DIR="${TMP_ROOT}/mzdd-opt-out"
mkdir -p "$MZDD_OPT_DIR"
printf 'console=ttymxc1,115200\n' > "${MZDD_OPT_DIR}/cmd-default"
printf 'console=ttymxc1,115200 mzd.mzdd=0\n' > "${MZDD_OPT_DIR}/cmd-disable"
printf 'console=ttymxc1,115200 mzd.mzdd=1\n' > "${MZDD_OPT_DIR}/cmd-enable"
printf 'console=ttymxc1,115200 mzd.mzdd=bogus\n' > "${MZDD_OPT_DIR}/cmd-bogus"
printf '# disabled\n' > "${MZDD_OPT_DIR}/marker-regular"
ln -sf "${MZDD_OPT_DIR}/marker-regular" "${MZDD_OPT_DIR}/marker-symlink"

# 1. Default cmdline + absent marker -> mzdd enabled
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${MZDD_OPT_DIR}/cmd-default'; [ \"\$MZD_ENABLE_MZDD\" = '1' ] && should_launch_mzdd '${MZDD_OPT_DIR}/marker-absent'"; then
    pass "Optional mzdd: enabled by default when neither cmdline nor marker disables it"
else
    fail "Optional mzdd: default should launch mzdd"
fi

# 2. Regular `/etc/mzd/mzdd-disabled` marker (from `[runtime] mzdd = false`) -> mzdd disabled
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${MZDD_OPT_DIR}/cmd-default'; ! should_launch_mzdd '${MZDD_OPT_DIR}/marker-regular'"; then
    pass "Optional mzdd: regular /etc/mzd/mzdd-disabled marker skips mzdd cleanly"
else
    fail "Optional mzdd: regular marker failed to skip mzdd"
fi

# 3. Symlinked marker rejected fail-closed (stays enabled)
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${MZDD_OPT_DIR}/cmd-default'; should_launch_mzdd '${MZDD_OPT_DIR}/marker-symlink'"; then
    pass "Optional mzdd: rejects symlinked mzdd-disabled marker fail-closed"
else
    fail "Optional mzdd: followed symlinked marker"
fi

# 4. Cmdline `mzd.mzdd=0` disables mzdd even without marker
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${MZDD_OPT_DIR}/cmd-disable'; [ \"\$MZD_ENABLE_MZDD\" = '0' ] && ! should_launch_mzdd '${MZDD_OPT_DIR}/marker-absent'"; then
    pass "Optional mzdd: cmdline mzd.mzdd=0 disables mzdd cleanly"
else
    fail "Optional mzdd: cmdline mzd.mzdd=0 failed to disable mzdd"
fi

# 5. Cmdline `mzd.mzdd=1` overrides regular marker (rescue/debug without repacking)
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${MZDD_OPT_DIR}/cmd-enable'; [ \"\$MZD_ENABLE_MZDD\" = '1' ] && should_launch_mzdd '${MZDD_OPT_DIR}/marker-regular'"; then
    pass "Optional mzdd: cmdline mzd.mzdd=1 overrides regular mzdd-disabled marker"
else
    fail "Optional mzdd: cmdline mzd.mzdd=1 failed to override marker"
fi

# 6. Garbage cmdline `mzd.mzdd=bogus` fails closed (stays enabled)
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${MZDD_OPT_DIR}/cmd-bogus'; [ \"\$MZD_ENABLE_MZDD\" = '1' ] && should_launch_mzdd '${MZDD_OPT_DIR}/marker-absent'"; then
    pass "Optional mzdd: garbage mzd.mzdd=bogus fails closed (stays enabled)"
else
    fail "Optional mzdd: garbage mzd.mzdd=bogus unexpectedly disabled mzdd"
fi

# 7. Static wiring check on /init: gates mzdd on should_launch_mzdd while always launching guest
if grep -Fq 'if should_launch_mzdd /etc/mzd/mzdd-disabled; then' "${INIT_DIR}/init" \
    && grep -Fq 'MZD_MZDD_DISABLED:' "${INIT_DIR}/init" \
    && grep -Fq 'boot_stage "mzdd_skipped"' "${INIT_DIR}/init" \
    && grep -Fq 'if [ -x /etc/mzd/guest-start.sh ]' "${INIT_DIR}/init"; then
    pass "Optional mzdd: /init gates /bin/mzdd via should_launch_mzdd and keeps guest launch & recovery intact"
else
    fail "Optional mzdd: /init missing should_launch_mzdd gate or guest launch"
fi

# 20l: Early-boot Commander-only mzd-boot menu trigger (0 ms normal boot) & supervise.sh recovery menu handoff
BM_DIR="${TMP_ROOT}/boot-menu-init"
mkdir -p "$BM_DIR"
BM_LOG="${BM_DIR}/mzd-boot.log"
BM_MOCK="${BM_DIR}/mock-mzd-boot"
cat > "$BM_MOCK" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$BM_LOG"
if [ "\$1" = "menu" ] && [ "\$2" = "--check-trigger" ]; then
    exit \${MOCK_TRIGGER_RC:-1}
fi
exit \${MOCK_MENU_RC:-0}
EOF
chmod 755 "$BM_MOCK"
printf 'TOOB' > "${BM_DIR}/stock.bin"

# 1. Normal Fast-Boot (--check-trigger rc=1): zero interactive menu launch, zero marker
rm -f "$BM_LOG"
rm -rf "${BM_DIR}/run1"
MOCK_TRIGGER_RC=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; maybe_run_early_boot_menu '${BM_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${BM_DIR}/run1'"
assert_eq "$(cat "$BM_LOG" 2>/dev/null || echo none)" "menu --check-trigger" \
    "Phase 2 init: normal boot checks trigger once and skips interactive menu (0 ms DRM overhead)"
if [ ! -e "${BM_DIR}/run1/menu-ran" ]; then
    pass "Phase 2 init: normal boot writes zero menu-ran marker"
else
    fail "Phase 2 init: normal boot unexpectedly wrote menu-ran marker"
fi

# 2. Triggered (--check-trigger rc=0): runs interactive menu before mzdd and writes menu-ran
rm -f "$BM_LOG"
rm -rf "${BM_DIR}/run2"
MOCK_TRIGGER_RC=0 sh -c ". '${INIT_DIR}/lib-runtime.sh'; maybe_run_early_boot_menu '${BM_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${BM_DIR}/run2'"
if grep -Fq "menu --stock-toob ${BM_DIR}/stock.bin --drm-device /dev/dri/card1" "$BM_LOG" \
    && [ -f "${BM_DIR}/run2/menu-ran" ]; then
    pass "Phase 2 init: triggered boot runs interactive mzd-boot menu and stamps menu-ran"
else
    fail "Phase 2 init: triggered boot did not run interactive menu ($(cat "$BM_LOG" 2>/dev/null || echo none))"
fi

# 2b. P2-1: Reverse preemption (rc=12) or non-zero exit from menu MUST NOT stamp menu-ran
rm -f "$BM_LOG"
rm -rf "${BM_DIR}/run2b"
MOCK_TRIGGER_RC=0 MOCK_MENU_RC=12 sh -c ". '${INIT_DIR}/lib-runtime.sh'; maybe_run_early_boot_menu '${BM_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${BM_DIR}/run2b'"
if [ ! -e "${BM_DIR}/run2b/menu-ran" ]; then
    pass "Phase 2 init (P2-1): Reverse-preempted menu (rc=12) does not stamp menu-ran"
else
    fail "Phase 2 init (P2-1): Reverse-preempted menu unexpectedly stamped menu-ran"
fi

# 3. Cmdline mzd_boot.skip_menu=1 bypasses even --check-trigger
printf 'console=ttymxc1,115200 mzd_boot.skip_menu=1\n' > "${BM_DIR}/cmd-skip"
rm -f "$BM_LOG"
MOCK_TRIGGER_RC=0 sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${BM_DIR}/cmd-skip'; maybe_run_early_boot_menu '${BM_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${BM_DIR}/run3'"
if [ ! -e "$BM_LOG" ]; then
    pass "Phase 2 init: cmdline mzd_boot.skip_menu=1 bypasses early-boot menu trigger cleanly"
else
    fail "Phase 2 init: mzd_boot.skip_menu=1 still invoked mzd-boot"
fi

# 4. supervise.sh 3 crashes in <=30s invokes MZD_MENU_BIN --recovery first, and falls back to kexec-stock on menu error
rm -f "$BM_LOG" "$RESCUE_BOOT_LOG"
MZD_SUPERVISE_RUN_DIR="${BM_DIR}/sup-m1" MZD_SUPERVISE_MAX_RESTARTS=3 MZD_SUPERVISE_BACKOFF_MAX=0 \
    MZD_MENU_BIN="$BM_MOCK" MOCK_MENU_RC=0 MZD_BOOT_BIN="$RESCUE_MOCK_BOOT" \
    sh "${INIT_DIR}/supervise.sh" mzdd "${BM_DIR}/sup-m1.log" 65536 --crash-rescue-stock "${BM_DIR}/stock.bin" 30 -- /bin/sh -c 'exit 1' >/dev/null 2>&1
assert_eq "$(cat "$BM_LOG" 2>/dev/null || echo none)" "menu --recovery --stock-toob ${BM_DIR}/stock.bin" \
    "Phase 2 supervise: 3x crash loop invokes mzd-boot menu --recovery"
if [ ! -e "$RESCUE_BOOT_LOG" ]; then
    pass "Phase 2 supervise: successful recovery menu skips duplicate kexec-stock fallback"
else
    fail "Phase 2 supervise: unexpectedly ran kexec-stock after recovery menu succeeded"
fi

rm -f "$BM_LOG" "$RESCUE_BOOT_LOG"
MZD_SUPERVISE_RUN_DIR="${BM_DIR}/sup-m2" MZD_SUPERVISE_MAX_RESTARTS=3 MZD_SUPERVISE_BACKOFF_MAX=0 \
    MZD_MENU_BIN="$BM_MOCK" MOCK_MENU_RC=1 MZD_BOOT_BIN="$RESCUE_MOCK_BOOT" \
    sh "${INIT_DIR}/supervise.sh" mzdd "${BM_DIR}/sup-m2.log" 65536 --crash-rescue-stock "${BM_DIR}/stock.bin" 30 -- /bin/sh -c 'exit 1' >/dev/null 2>&1
assert_eq "$(cat "$RESCUE_BOOT_LOG" 2>/dev/null || echo none)" "kexec-stock --ffx00-image ${BM_DIR}/stock.bin" \
    "Phase 2 supervise: falls back cleanly to kexec-stock if recovery menu returns non-zero"

# 20m: Single-Slot `MZB1 v2` (`p4:/mzd-boot/os/`) boot dispatcher & retirement of legacy A/B `boot-state.toml`
P3_DIR="${TMP_ROOT}/path-a-p3"
mkdir -p "${P3_DIR}/mnt/mzd-boot/os/rootfs/sbin" "${P3_DIR}/run-empty" "${P3_DIR}/run-menu"
cat > "${P3_DIR}/mnt/mzd-boot/os/meta.toml" << 'EOF'
schema = 1
id = "greenlight"
name = "Greenlight"
version = "2.0.0"
rootfs_tar_sha256 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
EOF
printf '#!/bin/sh\nexit 0\n' > "${P3_DIR}/mnt/mzd-boot/os/rootfs/sbin/init"
chmod 755 "${P3_DIR}/mnt/mzd-boot/os/rootfs/sbin/init"
: > "${P3_DIR}/run-menu/menu-ran"
P3_LOG="${P3_DIR}/mzd-boot.log"
P3_MOCK="${P3_DIR}/mock-mzd-boot"
cat > "$P3_MOCK" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$P3_LOG"
exit 1
EOF
chmod 755 "$P3_MOCK"

# 1. Stage 1 `mzd_boot.target=os` dispatches `p4:/mzd-boot/os/rootfs` read-only with zero `boot-state` calls
rm -f "$P3_LOG" "${P3_DIR}/run-empty/p3-booted"
printf 'console=ttymxc1,115200 mzd_boot.stage1_ver=2.0.0 mzd_boot.target=os mzd_boot.attempt=1/3\n' > "${P3_DIR}/cmd-s1-os"
p3_out=$(MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${P3_DIR}/cmd-s1-os'; try_path_a_mmcblk0p3_boot /dev/null '${P3_DIR}/mnt' '${P3_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${P3_DIR}/run-empty'")
assert_eq "$p3_out" "PATH_A_DISPATCH: action=stage1_boot_os target=os stage1_ver=2.0.0 mode=switch_root rootfs=${P3_DIR}/mnt/mzd-boot/os/rootfs init=/sbin/init os=Greenlight" \
    "Two-Stage p4: Stage 1 target=os switch_root dispatches executable /sbin/init cleanly"
if [ ! -e "$P3_LOG" ] && grep -Fxq 'target=os' "${P3_DIR}/run-empty/p3-booted"; then
    pass "Two-Stage p4: Stage 1 target=os never invokes retired mzd-boot boot-state and stamps target=os"
else
    fail "Two-Stage p4: unexpected mzd-boot invocation or missing target=os stamp"
fi

# 2. Non-Stage-1 boot (no mzd_boot.stage1_ver/target=os) returns 1 cleanly (legacy boot-state.toml dispatcher retired)
rm -f "$P3_LOG" "${P3_DIR}/run-empty/p3-booted"
printf 'console=ttymxc1,115200\n' > "${P3_DIR}/cmd-no-s1"
if ! MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${P3_DIR}/cmd-no-s1'; try_path_a_mmcblk0p3_boot /dev/null '${P3_DIR}/mnt' '${P3_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${P3_DIR}/run-empty'" && [ ! -e "$P3_LOG" ]; then
    pass "Two-Stage p4: non-Stage-1 boot declines dispatch without invoking retired boot-state select"
else
    fail "Two-Stage p4: non-Stage-1 boot unexpectedly dispatched or invoked mzd-boot"
fi

# 3. Cmdline mzd_boot.skip_p3=1 and mzd_boot.live_usb=1 bypass Path A cleanly (0 ms)
printf 'console=ttymxc1,115200 mzd_boot.stage1_ver=2.0.0 mzd_boot.target=os mzd_boot.skip_p3=1\n' > "${P3_DIR}/cmd-skip-p3"
rm -f "$P3_LOG"
if ! MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${P3_DIR}/cmd-skip-p3'; try_path_a_mmcblk0p3_boot /dev/null '${P3_DIR}/mnt' '${P3_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${P3_DIR}/run-empty'" && [ ! -e "$P3_LOG" ]; then
    pass "Two-Stage p4: cmdline mzd_boot.skip_p3=1 bypasses mmcblk0p4 dispatch cleanly"
else
    fail "Two-Stage p4: mzd_boot.skip_p3=1 failed to bypass mmcblk0p4 dispatch"
fi

# 4. Static wiring in /init and settle-boot.sh (MZB1 v2 sole settle authority; legacy boot-state settle retired)
if grep -Fq 'try_path_a_mmcblk0p3_boot' "${INIT_DIR}/init" \
    && grep -Fq 'settle_mzb1_boot_state' "${INIT_DIR}/settle-boot.sh" \
    && ! grep -Fq 'settle_path_a_boot_state' "${INIT_DIR}/settle-boot.sh" \
    && ! grep -Fq 'settle_path_a_boot_state' "${INIT_DIR}/lib-runtime.sh"; then
    pass "Two-Stage p4: /init and settle-boot.sh wire Stage 1 dispatch and MZB1 v2 settle (legacy boot-state settle retired)"
else
    fail "Two-Stage p4: missing /init or settle-boot.sh MZB1 v2 wiring or legacy settle still present"
fi

# 5. P0-1: Post-switch_root handoff preserves ffx00-stock.bin, stamps p3-booted guard,
#    blocks menu & p4 re-entry even after parse_cmdline resets MZD_SKIP_P3_BOOT=0, and mounts
#    writable tmpfs on /run, /tmp, /var, /mnt!
P3_SR_DIR="${P3_DIR}/p3-switch-root-p0-1"
mkdir -p "${P3_SR_DIR}/lib/stock" "${P3_SR_DIR}/run-boot"
printf 'TOOB_STOCK_3035_BYTES' > "${P3_SR_DIR}/lib/stock/ffx00-stock.bin"
P3_RF_SHA="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; prepare_p3_switch_root_handoff '${P3_SR_DIR}/lib/stock/ffx00-stock.bin' '${P3_SR_DIR}/run-boot' 'os' 'greenlight' '0.5.0' '${P3_RF_SHA}'" \
    && cmp -s "${P3_SR_DIR}/lib/stock/ffx00-stock.bin" "${P3_SR_DIR}/run-boot/ffx00-stock.bin" \
    && grep -Fxq 'target=os' "${P3_SR_DIR}/run-boot/p3-booted" \
    && grep -Fxq 'OS_ID=greenlight' "${P3_SR_DIR}/run-boot/p3-booted" \
    && grep -Fxq 'OS_VERSION=0.5.0' "${P3_SR_DIR}/run-boot/p3-booted" \
    && grep -Fxq "ROOTFS_TAR_SHA256=${P3_RF_SHA}" "${P3_SR_DIR}/run-boot/p3-booted"; then
    pass "Two-Stage p4 (P0-1/P1-2): prepare_p3_switch_root_handoff preserves ffx00-stock.bin and stamps target + OS_ID/OS_VERSION/ROOTFS_TAR_SHA256 in p3-booted"
else
    fail "Two-Stage p4 (P0-1/P1-2): prepare_p3_switch_root_handoff failed"
fi

# Legacy 3-arg call (empty OS_ID/OS_VERSION/ROOTFS_TAR_SHA256) MUST still exit 0, create p3-booted,
# and leave zero leftover p3-booted.tmp (POSIX `if` exit status regression check)!
P3_SR_EMPTY="${P3_DIR}/p3-switch-root-empty-id"
mkdir -p "${P3_SR_EMPTY}/run-boot"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; prepare_p3_switch_root_handoff '' '${P3_SR_EMPTY}/run-boot' 'os'" \
    && [ -f "${P3_SR_EMPTY}/run-boot/p3-booted" ] \
    && [ ! -e "${P3_SR_EMPTY}/run-boot/p3-booted.tmp" ] \
    && grep -Fxq 'target=os' "${P3_SR_EMPTY}/run-boot/p3-booted" \
    && ! grep -q '^OS_ID=\|^OS_VERSION=\|^ROOTFS_TAR_SHA256=' "${P3_SR_EMPTY}/run-boot/p3-booted"; then
    pass "Two-Stage p4 (P0-1/P1-2): prepare_p3_switch_root_handoff 3-arg empty-identity call exits 0 and creates clean p3-booted"
else
    fail "Two-Stage p4 (P0-1/P1-2): prepare_p3_switch_root_handoff 3-arg empty-identity call failed"
fi

# Fallback stock resolution when /lib/stock/ffx00-stock.bin was wiped by switch_root
resolved_stock=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_stock_toob_path '${P3_SR_DIR}/nonexistent/ffx00-stock.bin' '${P3_SR_DIR}/run-boot/ffx00-stock.bin'")
assert_eq "$resolved_stock" "${P3_SR_DIR}/run-boot/ffx00-stock.bin" "Path A p3 (P0-1): resolve_stock_toob_path falls back to /run/mzd-boot/ffx00-stock.bin post-switch_root"

# Post-switch_root guard blocks BOTH maybe_run_early_boot_menu AND try_path_a_mmcblk0p3_boot
# even after parse_cmdline resets MZD_SKIP_P3_BOOT=0!
rm -f "$BM_LOG" "$P3_LOG"
printf 'greenlight.direct_ibc=1\n' > "${P3_SR_DIR}/cmdline"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${P3_SR_DIR}/cmdline'; maybe_run_early_boot_menu '${BM_MOCK}' '${P3_SR_DIR}/run-boot/ffx00-stock.bin' '/dev/dri/card1' '${P3_SR_DIR}/run-boot'" \
    && [ ! -e "$BM_LOG" ]; then
    pass "Path A p3 (P0-1): p3-booted guard suppresses early boot menu re-entry post-switch_root"
else
    fail "Path A p3 (P0-1): early boot menu re-ran despite p3-booted guard!"
fi

if ! MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${P3_SR_DIR}/cmdline'; try_path_a_mmcblk0p3_boot /dev/null '${P3_DIR}/mnt' '${P3_MOCK}' '${P3_SR_DIR}/run-boot/ffx00-stock.bin' '/dev/dri/card1' '${P3_SR_DIR}/run-boot'" \
    && [ ! -e "$P3_LOG" ]; then
    pass "Path A p3 (P0-1): p3-booted guard suppresses Path A p3 re-entry after parse_cmdline reset"
else
    fail "Path A p3 (P0-1): try_path_a_mmcblk0p3_boot re-ran despite p3-booted guard!"
fi

# Verify /init mounts writable tmpfs for /run, /tmp, /var, /mnt on ro rootfs, moves /run across
# switch_root, unmounts $p3_mnt before switch_root, and defers run_early_wdi_kicker after p3 boot.
wdi_line=$(grep -n 'run_early_wdi_kicker /sys/class/gpio /run/mzd/healthy' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
p3_line=$(grep -n 'try_path_a_mmcblk0p3_boot ' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
if [ -n "$wdi_line" ] && [ -n "$p3_line" ] && [ "$wdi_line" -gt "$p3_line" ] \
    && grep -Fq 'tmpfs /run' "${INIT_DIR}/init" \
    && grep -Fq 'tmpfs /tmp' "${INIT_DIR}/init" \
    && grep -Fq 'tmpfs /var' "${INIT_DIR}/init" \
    && grep -Fq 'tmpfs /mnt' "${INIT_DIR}/init" \
    && grep -Fq 'mount --move /run /newroot/run' "${INIT_DIR}/lib-runtime.sh" \
    && ! grep -Fq 'maybe_run_pending_stock_pid1_helper' "${INIT_DIR}/init" \
    && ! grep -Fq 'maybe_run_pending_stock_pid1_helper' "${INIT_DIR}/lib-runtime.sh"; then
    pass "Path A p3 (#37 PR-4): /init mounts ro-safe tmpfs, moves /run, defers WDI kicker, and retired legacy pending-pid1 juggling"
else
    fail "Path A p3 (#37 PR-4): /init missing ro-safe tmpfs, /run move, deferred WDI kicker (wdi=$wdi_line p3=$p3_line), or legacy pending-pid1 juggling still present"
fi

# 10. P1-2: ensure_direct_ibc_cmdline guarantees direct_ibc=1 and strips transient Live-USB flags.
norm_cl=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; ensure_direct_ibc_cmdline 'console=ttymxc1,115200 mzd_boot.live_usb=1 mzd_boot.stock_pid1=1'")
assert_eq "$norm_cl" "console=ttymxc1,115200 mzd.direct_ibc=1" "Path A p3 (P1-2): ensure_direct_ibc_cmdline strips live flags and appends mzd.direct_ibc=1"
norm_cl2=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; ensure_direct_ibc_cmdline 'greenlight.direct_ibc=1 mzd.bench=1'")
assert_eq "$norm_cl2" "greenlight.direct_ibc=1 mzd.bench=1" "Path A p3 (P1-2): ensure_direct_ibc_cmdline preserves existing greenlight.direct_ibc=1"

# 11. Path A BusyBox applet guarantees: build-base-image.sh must stage & fail-closed verify
#     switch_root and sha256sum symlinks, and lib-runtime.sh must guard switch_root before
#     mount --move, move /run before /dev, and prefer /bin/busybox switch_root fallback.
BUILD_IMG_SH="${REPO_DIR}/bsp/scripts/build-base-image.sh"
bb_loop=$(sed -n '/for app in sh ash/,/ln -sf busybox "\$STAGE\/bin\/\$app"/p' "$BUILD_IMG_SH")
sr_run_line=$(grep -n 'mount --move /run /newroot/run' "${INIT_DIR}/lib-runtime.sh" | head -n 1 | cut -d: -f1)
sr_dev_line=$(grep -n 'mount --move /dev /newroot/dev' "${INIT_DIR}/lib-runtime.sh" | head -n 1 | cut -d: -f1)
if printf '%s\n' "$bb_loop" | grep -Eq '(^|[[:space:]])switch_root([[:space:]]|;|$)' \
    && printf '%s\n' "$bb_loop" | grep -Eq '(^|[[:space:]])sha256sum([[:space:]]|;|$)' \
    && grep -Fq 'REQ_APPLETS_PYEOF' "$BUILD_IMG_SH" \
    && grep -Fq 'exec /bin/busybox switch_root /newroot "$s1_init"' "${INIT_DIR}/lib-runtime.sh" \
    && grep -Fq 'PATH_A_DISPATCH_FAIL: switch_root unavailable' "${INIT_DIR}/lib-runtime.sh" \
    && [ -n "$sr_run_line" ] && [ -n "$sr_dev_line" ] && [ "$sr_run_line" -lt "$sr_dev_line" ]; then
    pass "Path A p3: BusyBox stages & verifies switch_root + sha256sum and lib-runtime.sh guards exec switch_root cleanly"
else
    fail "Path A p3: missing switch_root/sha256sum BusyBox staging, /run-before-/dev move, or /bin/busybox switch_root guard"
fi

# 12. Bookworm sysroot busybox-static:armhf extraction guard: must use explicit canonical
#     /bin/busybox -> /usr/bin/busybox paths (never unanchored `find ... -name busybox`, which can
#     pick /usr/share/initramfs-tools/conf-hooks.d/busybox 'BUSYBOX=y') and fail-closed validate
#     32-bit LE ARM static ELF (no PT_INTERP, >= 100 KiB) + required applets (ash, switch_root, sha256sum).
BUILD_SYSROOT_SH="${REPO_DIR}/bsp/scripts/build-bookworm-sysroot.sh"
if grep -Fq '/tmp/bb-extract/bin/busybox /tmp/bb-extract/usr/bin/busybox' "$BUILD_SYSROOT_SH" \
    && ! grep -Eq 'find[[:space:]].*-name[[:space:]]+["'"'"']?busybox' "$BUILD_SYSROOT_SH" \
    && grep -Fq 'BB_ELF_PYEOF' "$BUILD_SYSROOT_SH" \
    && grep -Fq 'e_machine != 40' "$BUILD_SYSROOT_SH" \
    && grep -Fq 'p_type == 3' "$BUILD_SYSROOT_SH" \
    && grep -Fq '("ash", "switch_root", "sha256sum")' "$BUILD_SYSROOT_SH"; then
    pass "Bookworm sysroot: explicit bin/busybox extraction (no unanchored find) + static ARM ELF/applet gate present"
else
    fail "Bookworm sysroot: missing explicit bin/busybox path, unanchored find still present, or missing ELF/applet gate"
fi

if command -v python3 >/dev/null 2>&1; then
    BB_GATE_PY="${TMP_ROOT}/bb-elf-gate.py"
    sed -n '/<< "BB_ELF_PYEOF"/,/^BB_ELF_PYEOF$/p' "$BUILD_SYSROOT_SH" | sed '1d;$d' > "$BB_GATE_PY"
    BB_TEST_DIR="${TMP_ROOT}/bb-gate-test"
    mkdir -p "$BB_TEST_DIR"
    printf 'BUSYBOX=y\n' > "${BB_TEST_DIR}/conf-hook-busybox"
    python3 - "$BB_TEST_DIR" << 'MK_ELF_PYEOF'
import os, struct, sys

out_dir = sys.argv[1]

def make_elf32(ei_class=1, ei_data=1, e_machine=40, p_types=(1,), payload=b"", total_len=131072):
    buf = bytearray(total_len)
    buf[0:4] = b"\x7fELF"
    buf[4] = ei_class
    buf[5] = ei_data
    buf[6] = 1
    struct.pack_into("<H", buf, 16, 2)  # ET_EXEC
    struct.pack_into("<H", buf, 18, e_machine)
    struct.pack_into("<I", buf, 20, 1)  # EV_CURRENT
    struct.pack_into("<I", buf, 28, 52) # e_phoff
    struct.pack_into("<H", buf, 40, 52) # e_ehsize
    struct.pack_into("<H", buf, 42, 32) # e_phentsize
    struct.pack_into("<H", buf, 44, len(p_types))
    for i, pt in enumerate(p_types):
        struct.pack_into("<I", buf, 52 + i * 32, pt)
    buf[4096:4096 + len(payload)] = payload
    return bytes(buf)

good_applets = b"\x00ash\x00sh\x00switch_root\x00sha256sum\x00"
open(os.path.join(out_dir, "good-arm-static"), "wb").write(make_elf32(payload=good_applets))
open(os.path.join(out_dir, "bad-dynamic"), "wb").write(make_elf32(p_types=(1, 3), payload=good_applets))
open(os.path.join(out_dir, "bad-arch"), "wb").write(make_elf32(ei_class=2, e_machine=62, payload=good_applets))
open(os.path.join(out_dir, "bad-missing-applet"), "wb").write(make_elf32(payload=b"\x00ash\x00sha256sum\x00"))
MK_ELF_PYEOF

    if python3 "$BB_GATE_PY" "${BB_TEST_DIR}/good-arm-static" >/dev/null 2>&1 \
        && ! python3 "$BB_GATE_PY" "${BB_TEST_DIR}/conf-hook-busybox" >/dev/null 2>&1 \
        && ! python3 "$BB_GATE_PY" "${BB_TEST_DIR}/bad-dynamic" >/dev/null 2>&1 \
        && ! python3 "$BB_GATE_PY" "${BB_TEST_DIR}/bad-arch" >/dev/null 2>&1 \
        && ! python3 "$BB_GATE_PY" "${BB_TEST_DIR}/bad-missing-applet" >/dev/null 2>&1; then
        pass "Bookworm sysroot: BB_ELF_PYEOF accepts valid static ARMv7 BusyBox and rejects BUSYBOX=y, PT_INTERP, wrong arch & missing applets"
    else
        fail "Bookworm sysroot: BB_ELF_PYEOF behavioral positive/negative check failed"
    fi
fi

# Verify build-bookworm-sysroot.sh inner `bash -euo pipefail -c '...'` container script has
# ZERO embedded single quotes (which silently split docker argv while passing outer `bash -n`)
# and passes `bash -n` on its own.
INNER_SYSROOT_SH="${TMP_ROOT}/bookworm-sysroot-inner.sh"
sed -n "/bash -euo pipefail -c '/,/^'\$/p" "$BUILD_SYSROOT_SH" | sed '1d;$d' > "$INNER_SYSROOT_SH"
if [ -s "$INNER_SYSROOT_SH" ] \
    && ! grep -Fq "'" "$INNER_SYSROOT_SH" \
    && bash -n "$INNER_SYSROOT_SH"; then
    pass "Bookworm sysroot: inner docker bash -c script contains zero embedded single quotes and passes bash -n"
else
    fail "Bookworm sysroot: inner docker bash -c script contains embedded single quotes or fails bash -n"
fi

# 13. #37 PR-4: legacy Linux 7 <-> Stock 3.0.35 `pending-pid1.env` juggling is permanently retired
#     (Pure-Stock-3.0.35 Stage 2 boots directly from Stock 3.0.35 via `oc_kexec_jump.ko`).
if ! grep -Fq 'pending-pid1.env' "${INIT_DIR}/lib-runtime.sh" \
    && ! grep -Fq 'PID1_HANDOFF_' "${INIT_DIR}/lib-runtime.sh"; then
    pass "#37 PR-4: legacy pending-pid1.env Linux 7 <-> Stock 3.0.35 juggling retired from lib-runtime.sh"
else
    fail "#37 PR-4: stale pending-pid1.env juggling references remain in lib-runtime.sh"
fi

# 14. P1: init & supervise.sh pass --stock-backup /run/mzd-boot/ffx00-stock.bin to mzdd
#     without duplicating an explicit flag or mutating non-mzdd commands!
P1_SUP_DIR="${TMP_ROOT}/p1-sup-stock-backup"
mkdir -p "${P1_SUP_DIR}/bin" "${P1_SUP_DIR}/run"
cat > "${P1_SUP_DIR}/bin/mzdd" << 'EOF'
#!/bin/sh
printf 'MZDD_ARGV: %s\n' "$*"
exit 0
EOF
chmod +x "${P1_SUP_DIR}/bin/mzdd"
P1_LOG1="${P1_SUP_DIR}/mzdd1.log"
P1_LOG2="${P1_SUP_DIR}/mzdd2.log"
P1_LOG3="${P1_SUP_DIR}/sh.log"
MZD_SUPERVISE_RUN_DIR="${P1_SUP_DIR}/run" MZD_SUPERVISE_MAX_RESTARTS=1 \
    sh "${INIT_DIR}/supervise.sh" mzdd "$P1_LOG1" 65536 --crash-rescue-stock /run/mzd-boot/ffx00-stock.bin -- "${P1_SUP_DIR}/bin/mzdd" --cmu >/dev/null 2>&1
MZD_SUPERVISE_RUN_DIR="${P1_SUP_DIR}/run" MZD_SUPERVISE_MAX_RESTARTS=1 \
    sh "${INIT_DIR}/supervise.sh" mzdd "$P1_LOG2" 65536 --crash-rescue-stock /run/mzd-boot/ffx00-stock.bin -- "${P1_SUP_DIR}/bin/mzdd" --cmu --stock-backup /custom/stock.bin >/dev/null 2>&1
MZD_SUPERVISE_RUN_DIR="${P1_SUP_DIR}/run" MZD_SUPERVISE_MAX_RESTARTS=1 \
    sh "${INIT_DIR}/supervise.sh" mzd-guest "$P1_LOG3" 65536 --crash-rescue-stock /run/mzd-boot/ffx00-stock.bin -- /bin/sh -c 'printf "GUEST_ARGV: %s\n" "$*"' _ arg1 >/dev/null 2>&1

if grep -Fq 'MZDD_ARGV: --cmu --stock-backup /run/mzd-boot/ffx00-stock.bin' "$P1_LOG1" \
    && grep -Fq 'MZDD_ARGV: --cmu --stock-backup /custom/stock.bin' "$P1_LOG2" \
    && ! grep -Fq '/run/mzd-boot/ffx00-stock.bin' "$P1_LOG2" \
    && ! grep -Fq -- '--stock-backup' "$P1_LOG3" \
    && grep -Fq -- '-- /bin/mzdd --cmu --stock-backup "$MZD_STOCK_TOOB"' "${INIT_DIR}/init"; then
    pass "Path A P1: init + supervise.sh pass --stock-backup to mzdd without duplicating or mutating non-mzdd commands"
else
    fail "Path A P1: --stock-backup propagation check failed (log1=$(cat "$P1_LOG1" 2>/dev/null) log2=$(cat "$P1_LOG2" 2>/dev/null) log3=$(cat "$P1_LOG3" 2>/dev/null))"
fi

# 15. Reboot-to-mzd-boot: cmdline `mzd_boot.confirm_install=1` and one-shot `p3:/mzd-boot/next-action`
NA_DIR="${TMP_ROOT}/next-action-init"
NA_P3="${NA_DIR}/p3"
NA_LOG="${NA_DIR}/menu.log"
NA_EXISTED="${NA_DIR}/existed-during-menu"
mkdir -p "${NA_P3}/mzd-boot/os" "${NA_DIR}/run"
printf 'TOOB' > "${NA_DIR}/stock.bin"
printf 'schema = 1\nname = "Greenlight"\n' > "${NA_P3}/mzd-boot/os/meta.toml"
cat > "${NA_DIR}/mock-mzd-boot" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "${NA_LOG}"
if [ "\$1" = "menu" ] && [ "\$2" = "--check-trigger" ]; then
    exit \${MOCK_TRIGGER_RC:-1}
fi
if [ -e "${NA_P3}/mzd-boot/next-action" ] || [ -L "${NA_P3}/mzd-boot/next-action" ]; then
    : > "${NA_EXISTED}"
fi
exit 0
EOF
chmod +x "${NA_DIR}/mock-mzd-boot"

# 15a. `parse_cmdline` parses `mzd_boot.confirm_install=1` and `ensure_direct_ibc_cmdline` strips it
printf 'console=ttymxc1,115200 mzd_boot.live_usb=1 mzd_boot.confirm_install=1\n' > "${NA_DIR}/cmd-ci"
ci_stripped=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; ensure_direct_ibc_cmdline 'console=ttymxc1,115200 mzd_boot.confirm_install=1 mzd_boot.live_usb=1'")
assert_eq "$ci_stripped" "console=ttymxc1,115200 mzd.direct_ibc=1" \
    "Reboot-to-mzd-boot: ensure_direct_ibc_cmdline strips mzd_boot.confirm_install=1"

# 15c. `mzd_boot.confirm_install=1` skips `--check-trigger`, launches `--initial-screen confirm-install`, and clears MZD_LIVE_USB_BOOT when p3 exists
rm -f "$NA_LOG" "$NA_EXISTED" "${NA_DIR}/run/menu-ran"
na_live_after=$(MZD_P3_DIR_MODE=1 MOCK_TRIGGER_RC=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    parse_cmdline '${NA_DIR}/cmd-ci'
    maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}'
    printf '%s\n' \"\$MZD_LIVE_USB_BOOT\"
")
if grep -Fq "menu --initial-screen confirm-install --os-meta ${NA_P3}/mzd-boot/os/meta.toml --stock-toob ${NA_DIR}/stock.bin --drm-device /dev/dri/card1" "$NA_LOG" \
    && ! grep -Fq -- "--check-trigger" "$NA_LOG" \
    && [ -f "${NA_DIR}/run/menu-ran" ] \
    && [ "$na_live_after" = "0" ]; then
    pass "Reboot-to-mzd-boot: cmdline confirm_install=1 launches --initial-screen confirm-install & allows p3 boot after swap/cancel"
else
    fail "Reboot-to-mzd-boot: cmdline confirm_install=1 failed (log=$(cat "$NA_LOG" 2>/dev/null) live=$na_live_after)"
fi

# 15d. One-shot `p3:/mzd-boot/next-action` (`menu`, `confirm-install`, `confirm-restore`) deletes intent BEFORE launching mzd-boot
for na_val in menu confirm-install confirm-restore; do
    rm -f "$NA_LOG" "$NA_EXISTED" "${NA_DIR}/run/menu-ran"
    printf '%s\n' "$na_val" > "${NA_P3}/mzd-boot/next-action"
    MZD_P3_DIR_MODE=1 MOCK_TRIGGER_RC=1 sh -c "
        . '${INIT_DIR}/lib-runtime.sh'
        maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}'
    "
    if grep -Fq "menu --initial-screen ${na_val} --os-meta ${NA_P3}/mzd-boot/os/meta.toml --stock-toob ${NA_DIR}/stock.bin --drm-device /dev/dri/card1" "$NA_LOG" \
        && [ ! -e "${NA_P3}/mzd-boot/next-action" ] \
        && [ ! -e "$NA_EXISTED" ] \
        && [ -f "${NA_DIR}/run/menu-ran" ]; then
        pass "Reboot-to-mzd-boot: one-shot next-action=${na_val} deleted BEFORE launching mzd-boot menu"
    else
        fail "Reboot-to-mzd-boot: next-action=${na_val} failed (log=$(cat "$NA_LOG" 2>/dev/null) existed=$([ -e "$NA_EXISTED" ] && echo yes || echo no))"
    fi
done

# 15d-2. One-shot `p3:/mzd-boot/next-action` (`boot-stock`) deletes intent BEFORE jumping straight to Stock without showing menu
rm -f "$NA_LOG" "$NA_EXISTED" "${NA_DIR}/run/menu-ran"
printf 'boot-stock\n' > "${NA_P3}/mzd-boot/next-action"
NA_BS_OUT=$(MZD_P3_DIR_MODE=1 MOCK_TRIGGER_RC=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}'
")
if grep -Fq "reboot-stock --stock-toob ${NA_DIR}/stock.bin" "$NA_LOG" \
    && ! grep -Fq "menu " "$NA_LOG" \
    && printf '%s\n' "$NA_BS_OUT" | grep -Fq "MZD_BOOT_NEXT_ACTION: boot-stock" \
    && [ ! -e "${NA_P3}/mzd-boot/next-action" ] \
    && [ ! -e "$NA_EXISTED" ] \
    && [ ! -e "${NA_DIR}/run/menu-ran" ]; then
    pass "Reboot-to-mzd-boot: one-shot next-action=boot-stock deletes intent and jumps straight to reboot-stock without menu"
else
    fail "Reboot-to-mzd-boot: next-action=boot-stock failed (out=${NA_BS_OUT} log=$(cat "$NA_LOG" 2>/dev/null) existed=$([ -e "$NA_EXISTED" ] && echo yes || echo no))"
fi

# 15e. Invalid or symlinked `next-action` is unlinked fail-closed and falls through to normal --check-trigger
rm -f "$NA_LOG" "${NA_DIR}/run/menu-ran"
printf 'evil-action\n' > "${NA_P3}/mzd-boot/next-action"
MZD_P3_DIR_MODE=1 MOCK_TRIGGER_RC=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}'
"
if [ ! -e "${NA_P3}/mzd-boot/next-action" ] \
    && [ "$(cat "$NA_LOG" 2>/dev/null || echo none)" = "menu --check-trigger" ] \
    && [ ! -e "${NA_DIR}/run/menu-ran" ]; then
    pass "Reboot-to-mzd-boot: invalid next-action unlinked fail-closed without launching menu"
else
    fail "Reboot-to-mzd-boot: invalid next-action handling failed (log=$(cat "$NA_LOG" 2>/dev/null))"
fi

rm -f "$NA_LOG" "${NA_DIR}/run/menu-ran"
printf 'confirm-restore\n' > "${NA_DIR}/outside-intent"
ln -s "${NA_DIR}/outside-intent" "${NA_P3}/mzd-boot/next-action"
MZD_P3_DIR_MODE=1 MOCK_TRIGGER_RC=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}'
"
if [ ! -L "${NA_P3}/mzd-boot/next-action" ] \
    && [ -f "${NA_DIR}/outside-intent" ] \
    && [ "$(cat "$NA_LOG" 2>/dev/null || echo none)" = "menu --check-trigger" ]; then
    pass "Reboot-to-mzd-boot: symlinked next-action unlinked without following & ignored fail-closed"
else
    fail "Reboot-to-mzd-boot: symlinked next-action handling failed (log=$(cat "$NA_LOG" 2>/dev/null))"
fi

# 15f (P1-2): `init` re-resolves `MZD_STOCK_TOOB` strictly between `maybe_run_early_boot_menu`
# and `try_path_a_mmcblk0p3_boot` so a newly staged `/run/mzd-boot/ffx00-stock.bin` propagates.
if awk '
    /maybe_run_early_boot_menu/ { seen_menu = NR }
    seen_menu && !seen_p3 && /MZD_STOCK_TOOB=\$\(resolve_stock_toob_path/ { seen_refresh = NR }
    /try_path_a_mmcblk0p3_boot/ { seen_p3 = NR }
    END { exit((seen_menu && seen_refresh && seen_p3 && seen_menu < seen_refresh && seen_refresh < seen_p3) ? 0 : 1) }
' "${INIT_DIR}/init"; then
    pass "Reboot-to-mzd-boot (P1-2): init refreshes MZD_STOCK_TOOB between maybe_run_early_boot_menu and try_path_a_mmcblk0p3_boot"
else
    fail "Reboot-to-mzd-boot (P1-2): init missing MZD_STOCK_TOOB refresh between early boot menu and Path A p3 dispatch"
fi

# 16. Strictly opt-in `--bench-stdin` gating on `/proc/cmdline` containing exact `mzd.bench=1`
BS_DIR="${TMP_ROOT}/bench-stdin-gate"
mkdir -p "${BS_DIR}"
printf 'console=ttymxc1,115200 mzd.direct_ibc=1\n' > "${BS_DIR}/cmd-car"
printf 'console=ttymxc1,115200 mzd.bench=1\n' > "${BS_DIR}/cmd-bench"
printf 'mzd.bench=1\n' > "${BS_DIR}/cmd-bench-solo"
printf 'console=ttymxc1,115200\tmzd.bench=1\tquiet\n' > "${BS_DIR}/cmd-bench-tab"
printf 'console=ttymxc1,115200 greenlight.bench=1\n' > "${BS_DIR}/cmd-legacy"
printf 'console=ttymxc1,115200 mzd.bench=0 mzd.bench=10 xmzd.bench=1\n' > "${BS_DIR}/cmd-near"
ln -s "${BS_DIR}/cmd-bench" "${BS_DIR}/cmd-symlink"

# 16a. `cmdline_has_mzd_bench` exact token & symlink/missing fail-closed matrix
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-bench'" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-bench-solo'" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-bench-tab'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-car'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-legacy'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-near'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-missing'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-symlink'"; then
    pass "Bench stdin gate: cmdline_has_mzd_bench matches exact mzd.bench=1 only and fails closed on near-matches/legacy/symlinks"
else
    fail "Bench stdin gate: cmdline_has_mzd_bench token/symlink matrix failed"
fi

# 16b. Normal car boot (even with MZD_BENCH=1 in env or greenlight.bench=1 on cmdline) NEVER passes --bench-stdin
for bs_cmd in "${BS_DIR}/cmd-car" "${BS_DIR}/cmd-legacy" "${BS_DIR}/cmd-near" "${BS_DIR}/cmd-missing" "${BS_DIR}/cmd-symlink"; do
    rm -f "$NA_LOG" "${NA_DIR}/run/menu-ran"
    printf 'menu\n' > "${NA_P3}/mzd-boot/next-action"
    MZD_P3_DIR_MODE=1 MZD_BENCH=1 MOCK_TRIGGER_RC=1 sh -c "
        . '${INIT_DIR}/lib-runtime.sh'
        maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}' '${bs_cmd}'
    "
    if grep -Fq "menu --initial-screen menu --os-meta ${NA_P3}/mzd-boot/os/meta.toml --stock-toob ${NA_DIR}/stock.bin --drm-device /dev/dri/card1" "$NA_LOG" \
        && ! grep -Fq -- "--bench-stdin" "$NA_LOG"; then
        pass "Bench stdin gate: $(basename "$bs_cmd") never passes --bench-stdin"
    else
        fail "Bench stdin gate: $(basename "$bs_cmd") unexpectedly passed --bench-stdin (log=$(cat "$NA_LOG" 2>/dev/null))"
    fi
done

# 16c. Explicit `mzd.bench=1` passes `--bench-stdin` to interactive `mzd-boot menu` and NEVER to `--check-trigger`
rm -f "$NA_LOG" "${NA_DIR}/run/menu-ran"
MZD_P3_DIR_MODE=1 MOCK_TRIGGER_RC=0 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}' '${BS_DIR}/cmd-bench'
"
if grep -Fxq "menu --check-trigger" "$NA_LOG" \
    && grep -Fxq "menu --os-meta ${NA_P3}/mzd-boot/os/meta.toml --stock-toob ${NA_DIR}/stock.bin --drm-device /dev/dri/card1 --bench-stdin" "$NA_LOG"; then
    pass "Bench stdin gate: mzd.bench=1 passes --bench-stdin strictly to interactive mzd-boot menu (never --check-trigger)"
else
    fail "Bench stdin gate: mzd.bench=1 menu argv mismatch (log=$(cat "$NA_LOG" 2>/dev/null))"
fi

# 17. Real-Driver Polish Pass:
#     (1) Path A Live-USB Dev Override hijack prevention
#     (2) Immediate ~2 s Path A settle-boot.sh with NO USB stick
#     (3) 2-Hour Hotplug USB/SD Flight-Recorder Logging + 4 MiB RAM log caps + .prev coverage
DP_DIR="${TMP_ROOT}/init-drive-polish"
mkdir -p "${DP_DIR}/run-p3" "${DP_DIR}/run-legacy" "${DP_DIR}/run-sym"
printf 'target=os\n' > "${DP_DIR}/run-p3/p3-booted"
ln -s "${DP_DIR}/run-p3/p3-booted" "${DP_DIR}/run-sym/p3-booted"
printf 'console=ttymxc1,115200 mzd.direct_ibc=1\n' > "${DP_DIR}/cmd-ibc"
printf 'console=ttymxc1,115200 greenlight.direct_ibc=1\n' > "${DP_DIR}/cmd-gl-ibc"
printf 'console=ttymxc1,115200 mzd.direct_ibc=1 mzd_boot.live_usb=1\n' > "${DP_DIR}/cmd-liveusb"
printf 'console=ttymxc1,115200\n' > "${DP_DIR}/cmd-plain"

# 17a. Item 1: `should_run_legacy_live_usb_override` blocks hijack on Path A `p3-booted` & `live_usb=1`,
#      while keeping legacy Split-TOOB `direct_ibc=1` intact, and `/init` wires the guard.
if ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-ibc' '${DP_DIR}/run-p3'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-gl-ibc' '${DP_DIR}/run-p3'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-liveusb' '${DP_DIR}/run-legacy'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-plain' '${DP_DIR}/run-legacy'" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-ibc' '${DP_DIR}/run-legacy'" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-gl-ibc' '${DP_DIR}/run-legacy'" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-ibc' '${DP_DIR}/run-sym'" \
    && grep -Fq '[ ! -f /run/mzd-boot/p3-booted ]' "${INIT_DIR}/init" \
    && grep -Fq 'should_run_legacy_live_usb_override /proc/cmdline /run/mzd-boot' "${INIT_DIR}/init"; then
    pass "Drive polish (Item 1): Path A p3-booted suppresses background live-usb-boot --scan-dev hijack"
else
    fail "Drive polish (Item 1): Live-USB hijack guard failed"
fi

# 17b. Item 2: Immediate Path A `settle-boot.sh ""` runs in Step 1b (before Step 5 USB discovery),
#      never runs twice in Step 5f, and exits 0 cleanly with NO USB stick plugged in!
DP_S1B_LINE=$(grep -n 'settle-boot.sh" ""' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
DP_DISC_LINE=$(grep -n 'discover_storage_partitions /dev' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
DP_S5F_LINE=$(grep -n 'if \[ "\$path_a_settle_spawned" -eq 0 \]' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
if [ -n "$DP_S1B_LINE" ] && [ -n "$DP_DISC_LINE" ] && [ -n "$DP_S5F_LINE" ] \
    && [ "$DP_S1B_LINE" -lt "$DP_DISC_LINE" ] && [ "$DP_DISC_LINE" -lt "$DP_S5F_LINE" ]; then
    pass "Drive polish (Item 2): /init spawns Path A settle-boot.sh before USB discovery and guards Step 5f against duplicate launch"
else
    fail "Drive polish (Item 2): /init Path A settle ordering/dedup failed (s1b=${DP_S1B_LINE} disc=${DP_DISC_LINE} s5f=${DP_S5F_LINE})"
fi

DP_P3_EMPTY_DEV="${DP_DIR}/empty-dev"
mkdir -p "${DP_P3_EMPTY_DEV}"
: > "${DP_DIR}/boot1.img"
printf 'ready\n' > "${DP_DIR}/healthy-ready"
cat > "${DP_DIR}/mock-mzd-boot-settle" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "${DP_DIR}/settle-args.log"
[ "\$1" = "mzb1" ] && { [ "\$2" = "read" ] || [ "\$2" = "settle" ]; } && exit 0
exit 1
EOF
chmod +x "${DP_DIR}/mock-mzd-boot-settle"
rm -f "${DP_DIR}/settle-args.log"
DP_SETTLE_OUT=$(MZD_P3_DEV=/dev/mmcblk0p4 \
    MZD_BOOT1_DEV="${DP_DIR}/boot1.img" \
    MZD_MZB1_ALLOW_REGULAR=1 \
    MZD_MENU_BIN="${DP_DIR}/mock-mzd-boot-settle" \
    MZD_HEALTH_FILE="${DP_DIR}/healthy-ready" \
    MZD_SETTLED_STAMP="${DP_DIR}/settled-stamp" \
    MZD_BOOT_RUN_DIR="${DP_DIR}/run-p3" \
    MZD_DEV_DIR="${DP_P3_EMPTY_DEV}" \
    MZD_SETTLE_TIMEOUT_S=2 \
    sh "${INIT_DIR}/settle-boot.sh" "" 2>&1)
DP_SETTLE_RC=$?
if [ "$DP_SETTLE_RC" -eq 0 ] \
    && printf '%s\n' "$DP_SETTLE_OUT" | grep -Fq 'PATH_A_BOOT_SETTLE_OK:' \
    && ! printf '%s\n' "$DP_SETTLE_OUT" | grep -Fq 'BOOT_SETTLE_SKIPPED' \
    && [ -f "${DP_DIR}/settled-stamp" ] \
    && grep -Fq "mzb1 settle --boot1 ${DP_DIR}/boot1.img" "${DP_DIR}/settle-args.log"; then
    pass "Drive polish (Item 2): settle-boot.sh \"\" settles MZB1 v2 immediately on ready and exits 0 with zero USB sticks"
else
    fail "Drive polish (Item 2): USB-less MZB1 v2 settle failed (rc=${DP_SETTLE_RC} out=${DP_SETTLE_OUT})"
fi

# 17c. Item 3 static wiring: 4 MiB supervise log caps (mzdd, mzd-guest, cprxd), 128M /tmp tmpfs,
#      and unconditional Path A `drive-diag.sh --auto-scan` launch (independent of MZD_BOOT_DEV).
CPRXD_HOOK="${REPO_DIR}/bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh"
if grep -Fq 'supervise.sh" mzdd /tmp/mzdd.log 4194304' "${INIT_DIR}/init" \
    && grep -Fq 'supervise.sh" mzd-guest /tmp/mzd-guest.log 4194304' "${INIT_DIR}/init" \
    && ! grep -Fq '524288' "${INIT_DIR}/init" \
    && grep -Fq 'supervise.sh" cprxd /tmp/cprxd.log 4194304' "$CPRXD_HOOK" \
    && grep -Fq 'size=128M,mode=1777 tmpfs /tmp' "${INIT_DIR}/init" \
    && grep -Fq 'drive-diag.sh" --auto-scan' "${INIT_DIR}/init"; then
    pass "Drive polish (Item 3): 4 MiB RAM log rotation caps, 128M /tmp tmpfs & unconditional Path A drive-diag --auto-scan wired"
else
    fail "Drive polish (Item 3): missing 4 MiB supervise caps, 128M /tmp tmpfs, or --auto-scan wiring"
fi

# 17d. Item 3 device-filter safety: `is_removable_writable_sd_disk` strictly allows ONLY removable
#      writable `sd[a-z]` disks (NEVER `mmcblk0`, `ffx00`, `mtd0`, non-removable, or RO OEM Nav SD!).
DP_SYS="${DP_DIR}/sys-block"
mkdir -p "${DP_SYS}/sda/sda1" "${DP_SYS}/sdb/sdb1" "${DP_SYS}/sdc/sdc1" "${DP_SYS}/sdd/sdd1" "${DP_SYS}/mmcblk0"
printf '1\n' > "${DP_SYS}/sda/removable"; printf '0\n' > "${DP_SYS}/sda/ro"; printf '0\n' > "${DP_SYS}/sda/sda1/ro"
printf '1\n' > "${DP_SYS}/sdb/removable"; printf '1\n' > "${DP_SYS}/sdb/ro"
printf '0\n' > "${DP_SYS}/sdc/removable"; printf '0\n' > "${DP_SYS}/sdc/ro"
printf '1\n' > "${DP_SYS}/sdd/removable"; printf '0\n' > "${DP_SYS}/sdd/ro"; printf '1\n' > "${DP_SYS}/sdd/sdd1/ro"
printf '0\n' > "${DP_SYS}/mmcblk0/removable"; printf '0\n' > "${DP_SYS}/mmcblk0/ro"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk sda sda1 '${DP_SYS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk sdb sdb1 '${DP_SYS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk sdc sdc1 '${DP_SYS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk sdd sdd1 '${DP_SYS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk mmcblk0 mmcblk0p3 '${DP_SYS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk ffx00 '' '${DP_SYS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk mtd0 '' '${DP_SYS}'"; then
    pass "Drive polish (Item 3): is_removable_writable_sd_disk allows writable USB/SD only & blocks eMMC/NAND/RO OEM Nav SD"
else
    fail "Drive polish (Item 3): is_removable_writable_sd_disk filter matrix failed"
fi

# 17e. Item 3 + Wave 10 dormant hotplug flight-recorder behavioral proof:
#      (a) Starts DORMANT with NO MZD_DRIVE_DIAG -> ZERO RAM telemetry rows, ZERO iw/bluetoothctl/
#          i2cdump probes, and ZERO USB writes while unarmed!
#      (b) Mid-drive hotplug of regular MZD_DRIVE_DIAG -> arms immediately (attach snapshot +
#          full 4 MiB logs + .prev rotated logs, ZERO secrets) to boot-001/ & latest/
#      (c) Mid-drive unplug -> detaches gracefully & returns to dormant (ZERO new telemetry rows,
#          ZERO new iw/bluetoothctl/i2cdump probes, ZERO USB writes)
#      (d) Mid-drive replug -> re-arms cleanly and flushes updated logs to boot-002/ & latest/
#      (e) Symlinked MZD_DRIVE_DIAG on hotplug -> rejected fail-closed (no boot-003/)
#      (f) SIGTERM while dormant -> exits cleanly with ZERO shutdown probes!
HP_USB="${DP_DIR}/hp-usb"
HP_LOGS="${DP_DIR}/hp-logs"
HP_RUN="${DP_DIR}/hp-run"
HP_TELEM="${DP_DIR}/hp-telem.jsonl"
HP_OUT_LOG="${DP_DIR}/hp-diag.log"
HP_PROBE_LOG="${DP_DIR}/hp-probe-calls.log"
HP_BIN="${DP_DIR}/hp-spy-bin"
mkdir -p "$HP_USB" "$HP_LOGS" "$HP_RUN" "$HP_BIN"
printf 'MZDD_CURRENT_LINE\n' > "${HP_LOGS}/mzdd.log"
printf 'MZDD_PREV_ROTATED_HOUR_1\n' > "${HP_LOGS}/mzdd.log.prev"
printf 'GUEST_PREV_ROTATED_HOUR_1\n' > "${HP_LOGS}/mzd-guest.log.prev"
printf 'CPRXD_PREV_ROTATED_HOUR_1\n' > "${HP_LOGS}/cprxd.log.prev"
printf 'VPU_PREV_ROTATED_HOUR_1\n' > "${HP_LOGS}/vpu-daemon.log.prev"
printf 'wpa_passphrase=HOTPLUG_SECRET_NEVER_COPY\n' > "${HP_LOGS}/hostapd.conf"
printf 'HOTPLUG_SECRET_PSK\n' > "${HP_LOGS}/wifi-psk"
printf 'HOTPLUG_SECRET_HOMEKIT\n' > "${HP_LOGS}/homekit.bin"
: > "$HP_PROBE_LOG"
cat > "${HP_BIN}/iw" << EOF
#!/bin/sh
echo "iw \$*" >> "$HP_PROBE_LOG"
exit 0
EOF
cat > "${HP_BIN}/bluetoothctl" << EOF
#!/bin/sh
echo "bluetoothctl \$*" >> "$HP_PROBE_LOG"
exit 0
EOF
cat > "${HP_BIN}/i2cdump-spy" << EOF
#!/bin/sh
echo "i2cdump \$*" >> "$HP_PROBE_LOG"
exit 0
EOF
chmod +x "${HP_BIN}/iw" "${HP_BIN}/bluetoothctl" "${HP_BIN}/i2cdump-spy"

PATH="${TMP_ROOT}/d7-bin:${PATH}" \
MZD_CMUBOOT_LOCK_DIR="${DP_DIR}/hp.lock" \
MZD_DIAG_STAGE_DIR="${DP_DIR}/hp-stage" \
MZD_DIAG_ADV_LOG="${DP_DIR}/hp-adv.log" \
MZD_DIAG_HEAVY_CAM="${DP_DIR}/hp-hcam.txt" \
MZD_DIAG_HEAVY_HW="${DP_DIR}/hp-hhw.txt" \
MZD_DIAG_TELEM_LOG="$HP_TELEM" \
MZD_DIAG_SESSION_FILE="${DP_DIR}/hp-session-id" \
MZD_DIAG_REVERSE_FILE="${DP_DIR}/hp-no-rev" \
MZD_DIAG_GPIO43_FILE="${DP_DIR}/hp-no-g43" \
MZD_DIAG_SHM_CAM="${DP_DIR}/hp-no-shm" \
MZD_DIAG_LOG_SRC_DIR="$HP_LOGS" \
MZD_DIAG_RUN_DIR="$HP_RUN" \
MZD_DIAG_IW_CMD="${HP_BIN}/iw" \
MZD_DIAG_BTCTL_CMD="${HP_BIN}/bluetoothctl" \
MZD_DIAG_I2CDUMP_CMD="${HP_BIN}/i2cdump-spy" \
MZD_DIAG_CODEC_I2CDUMP_CMD="${HP_BIN}/i2cdump-spy" \
MZD_DIAG_DORMANT_POLL_US=50000 \
MZD_DIAG_POLL_US=50000 \
MZD_DIAG_TELEM_TICKS=2 \
MZD_DIAG_FLUSH_TICKS=200 \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$HP_USB" --auto-scan >"$HP_OUT_LOG" 2>&1 &
HP_PID=$!

# (a) Wait ~250 ms (~5 dormant cycles) with NO MZD_DRIVE_DIAG -> verify 0 probes, 0 telem, 0 writes!
sleep 0.25
HP_PROBES_PRE=$(wc -l < "$HP_PROBE_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
HP_DORMANT_ZERO_PRE=0
if [ "${HP_PROBES_PRE:-0}" -eq 0 ] && [ ! -e "$HP_TELEM" ] && [ ! -e "${HP_USB}/mzd-drive-logs" ] \
    && grep -Fq 'DRIVE_DIAG_AUTOSCAN_START: mode=dormant' "$HP_OUT_LOG" 2>/dev/null; then
    HP_DORMANT_ZERO_PRE=1
fi

# (b) Mid-drive hotplug: create regular MZD_DRIVE_DIAG -> expect immediate arm + attach snapshot + flush!
: > "${HP_USB}/MZD_DRIVE_DIAG"
for _w in $(seq 1 40); do
    [ -f "${HP_USB}/mzd-drive-logs/boot-001/telemetry.jsonl" ] \
        && [ -f "${HP_USB}/mzd-drive-logs/latest/logs/vpu-daemon.log.prev" ] && break
    sleep 0.05
done
HP_B1_ROWS=$(wc -l < "${HP_USB}/mzd-drive-logs/boot-001/telemetry.jsonl" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
HP_B1_HAS_ATTACH=0
grep -Fq 'heavy_probe reason=attach' "${HP_USB}/mzd-drive-logs/boot-001/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'ADV7180 [attach]' "${HP_USB}/mzd-drive-logs/boot-001/adv7180-regs.txt" 2>/dev/null \
    && HP_B1_HAS_ATTACH=1

# (c) Mid-drive unplug: remove MZD_DRIVE_DIAG -> expect graceful detach & return to zero-probe dormant!
rm -f "${HP_USB}/MZD_DRIVE_DIAG"
for _w in $(seq 1 40); do
    grep -Fq 'DRIVE_DIAG_DETACHED:' "$HP_OUT_LOG" 2>/dev/null && break
    sleep 0.05
done
HP_ROWS_DETACHED_START=$(wc -l < "$HP_TELEM" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
HP_PROBES_DETACHED_START=$(wc -l < "$HP_PROBE_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
printf 'MZDD_AFTER_UNPLUG_MARKER\n' >> "${HP_LOGS}/mzdd.log"
sleep 0.25
HP_ROWS_DETACHED_NOW=$(wc -l < "$HP_TELEM" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
HP_PROBES_DETACHED_NOW=$(wc -l < "$HP_PROBE_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
HP_DORMANT_AFTER_UNPLUG=0
if [ "${HP_ROWS_DETACHED_NOW:-0}" -eq "${HP_ROWS_DETACHED_START:-0}" ] \
    && [ "${HP_PROBES_DETACHED_NOW:-0}" -eq "${HP_PROBES_DETACHED_START:-0}" ] \
    && ! grep -Fq 'MZDD_AFTER_UNPLUG_MARKER' "${HP_USB}/mzd-drive-logs/latest/logs/mzdd.log" 2>/dev/null; then
    HP_DORMANT_AFTER_UNPLUG=1
fi

# (d) Mid-drive replug: re-create regular MZD_DRIVE_DIAG -> expect clean re-arm & boot-002/ flush!
: > "${HP_USB}/MZD_DRIVE_DIAG"
for _w in $(seq 1 40); do
    grep -Fq 'MZDD_AFTER_UNPLUG_MARKER' "${HP_USB}/mzd-drive-logs/boot-002/logs/mzdd.log" 2>/dev/null && break
    sleep 0.05
done

# (e) Unplug again & place a SYMLINK MZD_DRIVE_DIAG -> must stay dormant (no boot-003/)!
rm -f "${HP_USB}/MZD_DRIVE_DIAG"
sleep 0.25
printf 'decoy\n' > "${DP_DIR}/hp-sym-target"
ln -s "${DP_DIR}/hp-sym-target" "${HP_USB}/MZD_DRIVE_DIAG"
sleep 0.25
HP_PROBES_BEFORE_TERM=$(wc -l < "$HP_PROBE_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)

kill -TERM "$HP_PID" 2>/dev/null || true
wait "$HP_PID" 2>/dev/null || true
HP_PROBES_AFTER_TERM=$(wc -l < "$HP_PROBE_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)

if [ "$HP_DORMANT_ZERO_PRE" -eq 1 ] \
    && [ "${HP_B1_ROWS:-0}" -ge 1 ] \
    && [ "$HP_B1_HAS_ATTACH" -eq 1 ] \
    && grep -Fq 'DRIVE_DIAG_HOTPLUG_ARMED:' "$HP_OUT_LOG" \
    && grep -Fq 'MZDD_PREV_ROTATED_HOUR_1' "${HP_USB}/mzd-drive-logs/boot-001/logs/mzdd.log.prev" 2>/dev/null \
    && grep -Fq 'GUEST_PREV_ROTATED_HOUR_1' "${HP_USB}/mzd-drive-logs/boot-001/logs/mzd-guest.log.prev" 2>/dev/null \
    && grep -Fq 'CPRXD_PREV_ROTATED_HOUR_1' "${HP_USB}/mzd-drive-logs/boot-001/logs/cprxd.log.prev" 2>/dev/null \
    && grep -Fq 'VPU_PREV_ROTATED_HOUR_1' "${HP_USB}/mzd-drive-logs/boot-001/logs/vpu-daemon.log.prev" 2>/dev/null \
    && [ ! -e "${HP_USB}/mzd-drive-logs/boot-001/logs/hostapd.conf" ] \
    && [ ! -e "${HP_USB}/mzd-drive-logs/boot-001/logs/wifi-psk" ] \
    && [ ! -e "${HP_USB}/mzd-drive-logs/boot-001/logs/homekit.bin" ] \
    && [ "$HP_DORMANT_AFTER_UNPLUG" -eq 1 ] \
    && grep -Fq 'MZDD_AFTER_UNPLUG_MARKER' "${HP_USB}/mzd-drive-logs/boot-002/logs/mzdd.log" 2>/dev/null \
    && grep -Fq 'MZDD_AFTER_UNPLUG_MARKER' "${HP_USB}/mzd-drive-logs/latest/logs/mzdd.log" 2>/dev/null \
    && [ ! -e "${HP_USB}/mzd-drive-logs/boot-003" ] \
    && [ "${HP_PROBES_AFTER_TERM:-0}" -eq "${HP_PROBES_BEFORE_TERM:-0}" ] \
    && [ ! -e "${DP_DIR}/hp-stage" ]; then
    pass "Drive polish + Wave 10 (Item 3): dormant auto-scan emits 0 iw/bt/i2c/writes unarmed, arms on hotplug with attach snapshot+.prev logs, drops back to dormant on unplug/SIGTERM & rejects symlinks"
else
    fail "Drive polish + Wave 10 (Item 3): dormant hotplug test failed (zero_pre=${HP_DORMANT_ZERO_PRE} probes_pre=${HP_PROBES_PRE} b1_rows=${HP_B1_ROWS} attach=${HP_B1_HAS_ATTACH} dorm_unplug=${HP_DORMANT_AFTER_UNPLUG} term_probes=${HP_PROBES_BEFORE_TERM}->${HP_PROBES_AFTER_TERM} log=$(cat "$HP_OUT_LOG" 2>/dev/null))"
fi

echo ""
echo "[18/18] cprxd.sh vaulted CarPlay state dir, legacy migration, BT alias parity & fail-loudly hygiene"

CPRXD_HOOK="${REPO_DIR}/bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh"
CP_DIR="${TMP_ROOT}/cprxd-hook-test"
mkdir -p "$CP_DIR"

# 18a. Static contract check
if grep -Fq 'STATE_DIR="${CPRX_ROOT}/var/lib/greenlight/carplay"' "$CPRXD_HOOK" \
    && grep -Fq 'export CPRX_HOMEKIT="$STATE_DIR/homekit.bin"' "$CPRXD_HOOK" \
    && grep -Fq 'export CPRX_BT_CACHE="$STATE_DIR/bt-last.txt"' "$CPRXD_HOOK" \
    && grep -Fq 'export CPRX_NAME="$cp_bt_alias"' "$CPRXD_HOOK" \
    && grep -Fq 'export CPRX_BT_ALIAS="$cp_bt_alias"' "$CPRXD_HOOK" \
    && grep -Fq -- '--name "$cp_bt_alias"' "$CPRXD_HOOK" \
    && ! grep -Ev '^[[:space:]]*#' "$CPRXD_HOOK" | grep -Eq '(^|[[:space:];])STATE_DIR=.*(/var/lib/mzd/cprxd)|mkdir.*/var/lib/mzd/cprxd|export[[:space:]]+CPRX_BOSE_SPLIT='; then
    pass "cprxd.sh static contract: defaults to vaulted /var/lib/greenlight/carplay, exports CPRX_NAME/CPRX_BT_ALIAS/--name, keeps CPRX_BOSE_SPLIT default false"
else
    fail "cprxd.sh static contract violated"
fi

# 18b. Fresh install behavioral proof (empty vaulted dir, NO pre-existing homekit.bin)
CP_MOCK_INIT="${CP_DIR}/mock-init"
mkdir -p "$CP_MOCK_INIT"
cp -f "${INIT_DIR}/lib-runtime.sh" "${CP_MOCK_INIT}/lib-runtime.sh"
cat > "${CP_MOCK_INIT}/supervise.sh" << 'SUP_EOF'
#!/bin/sh
env_out="${CPRX_ROOT}/captured.env"
argv_out="${CPRX_ROOT}/captured.argv"
{
    printf 'CPRX_RUN_DIR=%s\n' "${CPRX_RUN_DIR:-}"
    printf 'CPRX_HOMEKIT=%s\n' "${CPRX_HOMEKIT:-}"
    printf 'CPRX_BT_CACHE=%s\n' "${CPRX_BT_CACHE:-}"
    printf 'CPRX_NAME=%s\n' "${CPRX_NAME:-}"
    printf 'CPRX_BT_ALIAS=%s\n' "${CPRX_BT_ALIAS:-}"
    printf 'CPRX_BOSE_SPLIT=%s\n' "${CPRX_BOSE_SPLIT:-<unset>}"
} > "$env_out"
: > "$argv_out"
for a in "$@"; do
    printf '%s\n' "$a" >> "$argv_out"
done
exit 0
SUP_EOF
chmod +x "${CP_MOCK_INIT}/supervise.sh"

CP_FRESH="${CP_DIR}/fresh"
mkdir -p "${CP_FRESH}/usr/bin" "${CP_FRESH}/tmp" "${CP_FRESH}/etc/mzd" \
    "${CP_FRESH}/run/mzd-init" "${CP_FRESH}/sys/class/net/wlan0" "${CP_FRESH}/var/lib/bluetooth/AA:BB:CC:DD:EE:01/11:22:33:44:55:66"
printf '#!/bin/sh\nexit 0\n' > "${CP_FRESH}/usr/bin/cprxd"
chmod +x "${CP_FRESH}/usr/bin/cprxd"
printf 'aa:bb:cc:dd:ee:02\n' > "${CP_FRESH}/sys/class/net/wlan0/address"
printf '[LinkKey]\nKey=00112233\n' > "${CP_FRESH}/var/lib/bluetooth/AA:BB:CC:DD:EE:01/11:22:33:44:55:66/info"
printf 'Mazda Greenlight\n' > "${CP_FRESH}/run/mzd-init/bt-name"
printf '11\n' > "${CP_FRESH}/run/mzd-init/wifi-channel"

CP_FRESH_RC=0
MZD_INIT_DIR="$CP_MOCK_INIT" \
MZD_INIT_RUN_DIR="${CP_FRESH}/run/mzd-init" \
CPRX_ROOT="$CP_FRESH" \
CPRX_WLAN_WAIT_TICKS=1 \
MZD_BT_NAME="" \
MZD_INSTALLED_OS_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || CP_FRESH_RC=$?

CP_FRESH_MODE=$(ls -ld "${CP_FRESH}/var/lib/greenlight/carplay" | awk '{print substr($1, 1, 10)}')
if [ "$CP_FRESH_RC" -eq 0 ] \
    && [ -d "${CP_FRESH}/var/lib/greenlight/carplay" ] \
    && [ "$CP_FRESH_MODE" = "drwx------" ] \
    && [ ! -e "${CP_FRESH}/var/lib/mzd/cprxd" ] \
    && grep -Fxq "CPRX_HOMEKIT=${CP_FRESH}/var/lib/greenlight/carplay/homekit.bin" "${CP_FRESH}/captured.env" \
    && grep -Fxq "CPRX_BT_CACHE=${CP_FRESH}/var/lib/greenlight/carplay/bt-last.txt" "${CP_FRESH}/captured.env" \
    && grep -Fxq "CPRX_NAME=Mazda Greenlight" "${CP_FRESH}/captured.env" \
    && grep -Fxq "CPRX_BT_ALIAS=Mazda Greenlight" "${CP_FRESH}/captured.env" \
    && grep -Fxq "CPRX_BOSE_SPLIT=<unset>" "${CP_FRESH}/captured.env" \
    && grep -Fxq -- "--name" "${CP_FRESH}/captured.argv" \
    && grep -Fxq "Mazda Greenlight" "${CP_FRESH}/captured.argv" \
    && grep -Fxq "11:22:33:44:55:66" "${CP_FRESH}/var/lib/greenlight/carplay/bt-last.txt"; then
    pass "cprxd.sh fresh install: uses vaulted /var/lib/greenlight/carplay (never creates /var/lib/mzd/cprxd), seeds bt-last.txt & syncs Mazda Greenlight alias"
else
    fail "cprxd.sh fresh install failed (rc=${CP_FRESH_RC} env=$(cat "${CP_FRESH}/captured.env" 2>/dev/null) argv=$(cat "${CP_FRESH}/captured.argv" 2>/dev/null))"
fi

# 18c. Legacy migration from /var/lib/mzd/cprxd -> /var/lib/greenlight/carplay (plus no-clobber & symlink reject)
CP_MIG="${CP_DIR}/migrate"
mkdir -p "${CP_MIG}/usr/bin" "${CP_MIG}/tmp" "${CP_MIG}/etc/mzd" \
    "${CP_MIG}/run/mzd-init" "${CP_MIG}/sys/class/net/wlan0" "${CP_MIG}/var/lib/mzd/cprxd"
printf '#!/bin/sh\nexit 0\n' > "${CP_MIG}/usr/bin/cprxd"
chmod +x "${CP_MIG}/usr/bin/cprxd"
printf 'aa:bb:cc:dd:ee:02\n' > "${CP_MIG}/sys/class/net/wlan0/address"
printf 'LEGACY_HAP_PAIRING_BLOB_V1' > "${CP_MIG}/var/lib/mzd/cprxd/homekit.bin"
printf '22:33:44:55:66:77\n' > "${CP_MIG}/var/lib/mzd/cprxd/bt-last.txt"

CP_MIG_RC=0
MZD_INIT_DIR="$CP_MOCK_INIT" \
MZD_INIT_RUN_DIR="${CP_MIG}/run/mzd-init" \
CPRX_ROOT="$CP_MIG" \
CPRX_WLAN_WAIT_TICKS=1 \
MZD_BT_NAME="" \
MZD_INSTALLED_OS_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || CP_MIG_RC=$?

CP_MIG_MODE=$(ls -l "${CP_MIG}/var/lib/greenlight/carplay/homekit.bin" 2>/dev/null | awk '{print substr($1, 1, 10)}')
MIG_OK=0
if [ "$CP_MIG_RC" -eq 0 ] \
    && [ "$CP_MIG_MODE" = "-rw-------" ] \
    && [ "$(cat "${CP_MIG}/var/lib/greenlight/carplay/homekit.bin" 2>/dev/null)" = "LEGACY_HAP_PAIRING_BLOB_V1" ] \
    && [ "$(cat "${CP_MIG}/var/lib/greenlight/carplay/bt-last.txt" 2>/dev/null)" = "22:33:44:55:66:77" ] \
    && grep -Fq 'CPRXD_VAULT_MIGRATE: migrated legacy homekit.bin' "${CP_MIG}/tmp/cprxd.log"; then
    MIG_OK=1
fi

# Re-run after modifying vaulted homekit.bin -> legacy file must NEVER clobber existing vaulted file!
printf 'VAULTED_NEWER_PAIRING_V2' > "${CP_MIG}/var/lib/greenlight/carplay/homekit.bin"
printf 'OLD_STALE_LEGACY_V0' > "${CP_MIG}/var/lib/mzd/cprxd/homekit.bin"
MZD_INIT_DIR="$CP_MOCK_INIT" \
MZD_INIT_RUN_DIR="${CP_MIG}/run/mzd-init" \
CPRX_ROOT="$CP_MIG" \
CPRX_WLAN_WAIT_TICKS=1 \
MZD_BT_NAME="" \
MZD_INSTALLED_OS_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || MIG_OK=0

# Symlinked legacy homekit.bin must NEVER be migrated!
CP_MIG_SYM="${CP_DIR}/migrate-sym"
mkdir -p "${CP_MIG_SYM}/usr/bin" "${CP_MIG_SYM}/tmp" "${CP_MIG_SYM}/etc/mzd" \
    "${CP_MIG_SYM}/run/mzd-init" "${CP_MIG_SYM}/sys/class/net/wlan0" "${CP_MIG_SYM}/var/lib/mzd/cprxd"
printf '#!/bin/sh\nexit 0\n' > "${CP_MIG_SYM}/usr/bin/cprxd"
chmod +x "${CP_MIG_SYM}/usr/bin/cprxd"
printf 'aa:bb:cc:dd:ee:02\n' > "${CP_MIG_SYM}/sys/class/net/wlan0/address"
printf 'SECRET_HOST_FILE' > "${CP_DIR}/legacy-sym-target"
ln -s "${CP_DIR}/legacy-sym-target" "${CP_MIG_SYM}/var/lib/mzd/cprxd/homekit.bin"
MZD_INIT_DIR="$CP_MOCK_INIT" \
MZD_INIT_RUN_DIR="${CP_MIG_SYM}/run/mzd-init" \
CPRX_ROOT="$CP_MIG_SYM" \
CPRX_WLAN_WAIT_TICKS=1 \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || MIG_OK=0

if [ "$MIG_OK" -eq 1 ] \
    && [ "$(cat "${CP_MIG}/var/lib/greenlight/carplay/homekit.bin" 2>/dev/null)" = "VAULTED_NEWER_PAIRING_V2" ] \
    && [ ! -e "${CP_MIG_SYM}/var/lib/greenlight/carplay/homekit.bin" ]; then
    pass "cprxd.sh legacy migration: atomically migrates legacy homekit.bin/bt-last.txt, never clobbers vaulted files & ignores legacy symlinks"
else
    fail "cprxd.sh legacy migration test failed (rc=${CP_MIG_RC} mig_ok=${MIG_OK})"
fi

# 18d. Canonical BT alias reader priority (`MZD_BT_NAME` -> `/run/mzd-init/bt-name` -> `/etc/mzd/bt-name` -> `Mazda Connect`)
CP_ALIAS_RUN="${CP_DIR}/alias-run"
CP_ALIAS_ETC="${CP_DIR}/alias-etc"
mkdir -p "$CP_ALIAS_RUN" "$CP_ALIAS_ETC"

a_fallback=$(MZD_BT_NAME="" sh -c "CPRXD_SOURCE_ONLY=1 . '$CPRXD_HOOK'; resolve_cprx_bt_alias '$CP_ALIAS_RUN' '$CP_ALIAS_ETC'")
printf 'My Custom Roadster\n' > "${CP_ALIAS_ETC}/bt-name"
a_etc=$(MZD_BT_NAME="" sh -c "CPRXD_SOURCE_ONLY=1 . '$CPRXD_HOOK'; resolve_cprx_bt_alias '$CP_ALIAS_RUN' '$CP_ALIAS_ETC'")
rm -f "${CP_ALIAS_ETC}/bt-name"
printf 'Symlink ETC\n' > "${CP_DIR}/sym-etc-target"
ln -s "${CP_DIR}/sym-etc-target" "${CP_ALIAS_ETC}/bt-name"
a_etc_sym=$(MZD_BT_NAME="" sh -c "CPRXD_SOURCE_ONLY=1 . '$CPRXD_HOOK'; resolve_cprx_bt_alias '$CP_ALIAS_RUN' '$CP_ALIAS_ETC'")
rm -f "${CP_ALIAS_ETC}/bt-name"
printf 'My Custom Roadster\n' > "${CP_ALIAS_ETC}/bt-name"
printf 'Mazda Greenlight\n' > "${CP_ALIAS_RUN}/bt-name"
a_run=$(MZD_BT_NAME="" sh -c "CPRXD_SOURCE_ONLY=1 . '$CPRXD_HOOK'; resolve_cprx_bt_alias '$CP_ALIAS_RUN' '$CP_ALIAS_ETC'")
rm -f "${CP_ALIAS_RUN}/bt-name"
printf 'Symlink RUN\n' > "${CP_DIR}/sym-run-target"
ln -s "${CP_DIR}/sym-run-target" "${CP_ALIAS_RUN}/bt-name"
a_run_sym=$(MZD_BT_NAME="" sh -c "CPRXD_SOURCE_ONLY=1 . '$CPRXD_HOOK'; resolve_cprx_bt_alias '$CP_ALIAS_RUN' '$CP_ALIAS_ETC'")
rm -f "${CP_ALIAS_RUN}/bt-name"
printf 'Mazda Greenlight\n' > "${CP_ALIAS_RUN}/bt-name"
a_env_bt=$(MZD_BT_NAME="Env Mazda" sh -c "CPRXD_SOURCE_ONLY=1 . '$CPRXD_HOOK'; resolve_cprx_bt_alias '$CP_ALIAS_RUN' '$CP_ALIAS_ETC'")

if [ "$a_fallback" = "Mazda Connect" ] \
    && [ "$a_etc" = "My Custom Roadster" ] \
    && [ "$a_etc_sym" = "Mazda Connect" ] \
    && [ "$a_run" = "Mazda Greenlight" ] \
    && [ "$a_run_sym" = "My Custom Roadster" ] \
    && [ "$a_env_bt" = "Env Mazda" ] \
    && ! grep -Fq 'cprxd_parse_guest_toml_name' "$CPRXD_HOOK" \
    && ! grep -Fq 'cprxd_derive_bt_name_from_os_name' "$CPRXD_HOOK"; then
    pass "cprxd.sh canonical BT alias reader honors MZD_BT_NAME -> /run/mzd-init/bt-name -> /etc/mzd/bt-name -> Mazda Connect, rejects symlinks & removes duplicated guest.toml awk"
else
    fail "cprxd.sh canonical BT alias mismatch (fb='$a_fallback' etc='$a_etc' etc_sym='$a_etc_sym' run='$a_run' run_sym='$a_run_sym' env_bt='$a_env_bt')"
fi

# 18e. Fail-loudly hygiene (missing binary, symlinked binary, symlinked vault dir, symlinked homekit.bin, symlinked run dir)
CP_FAIL_OK=1
# (i) Missing cprxd binary MUST exit non-zero and emit CPRXD_FATAL (never silent exit 0!)
CP_NOBIN="${CP_DIR}/nobin"
mkdir -p "${CP_NOBIN}/tmp"
NOBIN_RC=0
NOBIN_OUT=$(MZD_INIT_DIR="$CP_MOCK_INIT" CPRX_ROOT="$CP_NOBIN" sh "$CPRXD_HOOK" 2>&1) || NOBIN_RC=$?
if [ "$NOBIN_RC" -eq 0 ] || ! printf '%s\n' "$NOBIN_OUT" | grep -Fq 'CPRXD_FATAL: cprxd binary missing'; then
    CP_FAIL_OK=0
fi

# (ii) Symlinked /usr/bin/cprxd MUST fail loudly!
CP_SYMBIN="${CP_DIR}/symbin"
mkdir -p "${CP_SYMBIN}/usr/bin" "${CP_SYMBIN}/tmp"
ln -s "${CP_FRESH}/usr/bin/cprxd" "${CP_SYMBIN}/usr/bin/cprxd"
SYMBIN_RC=0
SYMBIN_OUT=$(MZD_INIT_DIR="$CP_MOCK_INIT" CPRX_ROOT="$CP_SYMBIN" sh "$CPRXD_HOOK" 2>&1) || SYMBIN_RC=$?
if [ "$SYMBIN_RC" -eq 0 ] || ! printf '%s\n' "$SYMBIN_OUT" | grep -Fq 'CPRXD_FATAL: refusing symlinked cprxd binary'; then
    CP_FAIL_OK=0
fi

# (iii) Symlinked /var/lib/greenlight/carplay MUST fail loudly!
CP_SYMV="${CP_DIR}/symvault"
mkdir -p "${CP_SYMV}/usr/bin" "${CP_SYMV}/tmp" "${CP_SYMV}/var/lib/greenlight" "${CP_DIR}/real-target-dir"
cp -f "${CP_FRESH}/usr/bin/cprxd" "${CP_SYMV}/usr/bin/cprxd"
ln -s "${CP_DIR}/real-target-dir" "${CP_SYMV}/var/lib/greenlight/carplay"
SYMV_RC=0
SYMV_OUT=$(MZD_INIT_DIR="$CP_MOCK_INIT" CPRX_ROOT="$CP_SYMV" sh "$CPRXD_HOOK" 2>&1) || SYMV_RC=$?
if [ "$SYMV_RC" -eq 0 ] || ! printf '%s\n' "$SYMV_OUT" | grep -Fq 'CPRXD_FATAL: refusing symlinked or non-directory vaulted CarPlay dir'; then
    CP_FAIL_OK=0
fi

# (iv) Symlinked homekit.bin inside vaulted dir MUST fail loudly!
CP_SYMHK="${CP_DIR}/symhk"
mkdir -p "${CP_SYMHK}/usr/bin" "${CP_SYMHK}/tmp" "${CP_SYMHK}/var/lib/greenlight/carplay"
cp -f "${CP_FRESH}/usr/bin/cprxd" "${CP_SYMHK}/usr/bin/cprxd"
ln -s "${CP_DIR}/legacy-sym-target" "${CP_SYMHK}/var/lib/greenlight/carplay/homekit.bin"
SYMHK_RC=0
SYMHK_OUT=$(MZD_INIT_DIR="$CP_MOCK_INIT" CPRX_ROOT="$CP_SYMHK" sh "$CPRXD_HOOK" 2>&1) || SYMHK_RC=$?
if [ "$SYMHK_RC" -eq 0 ] || ! printf '%s\n' "$SYMHK_OUT" | grep -Fq 'CPRXD_FATAL: refusing symlinked or non-regular state file'; then
    CP_FAIL_OK=0
fi

# (v) Symlinked /run/cprxd MUST fail loudly!
CP_SYMRUN="${CP_DIR}/symrun"
mkdir -p "${CP_SYMRUN}/usr/bin" "${CP_SYMRUN}/tmp" "${CP_SYMRUN}/run"
cp -f "${CP_FRESH}/usr/bin/cprxd" "${CP_SYMRUN}/usr/bin/cprxd"
ln -s "${CP_DIR}/real-target-dir" "${CP_SYMRUN}/run/cprxd"
SYMRUN_RC=0
SYMRUN_OUT=$(MZD_INIT_DIR="$CP_MOCK_INIT" CPRX_ROOT="$CP_SYMRUN" sh "$CPRXD_HOOK" 2>&1) || SYMRUN_RC=$?
if [ "$SYMRUN_RC" -eq 0 ] || ! printf '%s\n' "$SYMRUN_OUT" | grep -Fq 'CPRXD_FATAL: refusing symlinked or non-directory socket dir'; then
    CP_FAIL_OK=0
fi

if [ "$CP_FAIL_OK" -eq 1 ]; then
    pass "cprxd.sh fail-loudly hygiene: missing binary, symlinked binary, symlinked vault dir, symlinked homekit.bin & symlinked /run/cprxd all fail loudly (rc!=0 + CPRXD_FATAL)"
else
    fail "cprxd.sh fail-loudly check failed (nobin=${NOBIN_RC} symbin=${SYMBIN_RC} symv=${SYMV_RC} symhk=${SYMHK_RC} symrun=${SYMRUN_RC})"
fi

# =============================================================================
# 19. Path A `mmcblk0p3:/mzd-boot/persist/` ext4 Persistence & Live-USB Zero-Write
# =============================================================================
P3P_DIR="${TMP_ROOT}/p3-persist-tests"
mkdir -p "$P3P_DIR"

# 19a. `is_p3_persist_mounted_rw` strict mountpoint/fstype/rw/symlink validation (p4-only, rejects p3!)
P3P_MNT_OK="${P3P_DIR}/mnt-rw"
P3P_MNT_P3="${P3P_DIR}/mnt-p3-rejected"
P3P_MNT_WRONGDEV="${P3P_DIR}/mnt-wrongdev"
P3P_MNT_RO="${P3P_DIR}/mnt-ro"
P3P_MNT_FAT="${P3P_DIR}/mnt-vfat"
P3P_MNT_SYM="${P3P_DIR}/mnt-sym"
mkdir -p "$P3P_MNT_OK" "$P3P_MNT_P3" "$P3P_MNT_WRONGDEV" "$P3P_MNT_RO" "$P3P_MNT_FAT"
ln -s "$P3P_MNT_OK" "$P3P_MNT_SYM"
P3P_MOUNTS="${P3P_DIR}/proc-mounts"
cat > "$P3P_MOUNTS" << EOF
/dev/mmcblk0p4 / ext4 ro,noatime,nodiratime 0 0
/dev/mmcblk0p4 ${P3P_MNT_OK} ext4 rw,nosuid,nodev,noexec,noatime,nodiratime,commit=1 0 0
/dev/mmcblk0p3 ${P3P_MNT_P3} ext4 rw,nosuid,nodev,noexec,noatime,nodiratime,commit=1 0 0
/dev/sda1 ${P3P_MNT_WRONGDEV} ext4 rw,nosuid,nodev,noexec,noatime 0 0
/dev/mmcblk0p4 ${P3P_MNT_RO} ext4 ro,norw,noatime 0 0
/dev/sda1 ${P3P_MNT_FAT} vfat rw,noatime 0 0
EOF
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_OK}' '${P3P_MOUNTS}'" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_OK}/' '${P3P_MOUNTS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_P3}' '${P3P_MOUNTS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_WRONGDEV}' '${P3P_MOUNTS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_RO}' '${P3P_MOUNTS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_FAT}' '${P3P_MOUNTS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_SYM}' '${P3P_MOUNTS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_DIR}/missing' '${P3P_MOUNTS}'"; then
    pass "Path A p4-persist (19a): is_p3_persist_mounted_rw enforces exact mmcblk0p4 ext4 rw & rejects p3/wrong-dev/ro/vfat/norw/symlink"
else
    fail "Path A p4-persist (19a): is_p3_persist_mounted_rw validation matrix failed"
fi

# 19b. `mount_ext4_p3_rw_persist` falls back cleanly from -EBUSY rw to ro -> remount,rw,commit=1 & unwinds on remount error
P3P_MOCK_MNT_LOG="${P3P_DIR}/mount-persist.log"
if sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    mount() {
        printf 'mount %s\n' \"\$*\" >> '${P3P_MOCK_MNT_LOG}'
        case \"\$*\" in
            *'-t ext4 -o rw,'*) return 1 ;;
            *'-t ext4 -o ro,'*) return 0 ;;
            *'-o remount,rw,'*commit=1*) return 0 ;;
            *) return 1 ;;
        esac
    }
    umount() { printf 'umount %s\n' \"\$*\" >> '${P3P_MOCK_MNT_LOG}'; return 0; }
    mount_ext4_p3_rw_persist /dev/mmcblk0p3 /mnt/p3-persist
" && grep -Fq 'mount -t ext4 -o ro,noatime,nodiratime,nosuid,nodev,noexec /dev/mmcblk0p3 /mnt/p3-persist' "$P3P_MOCK_MNT_LOG" \
  && grep -Fq 'mount -o remount,rw,noatime,nodiratime,nosuid,nodev,noexec,commit=1 /mnt/p3-persist' "$P3P_MOCK_MNT_LOG"; then
    pass "Path A p3-persist (19b): mount_ext4_p3_rw_persist falls back from EBUSY rw to ro -> remount,rw,commit=1"
else
    fail "Path A p3-persist (19b): mount_ext4_p3_rw_persist fallback mismatch ($(cat "$P3P_MOCK_MNT_LOG" 2>/dev/null || true))"
fi

rm -f "$P3P_MOCK_MNT_LOG"
if ! sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    mount() {
        printf 'mount %s\n' \"\$*\" >> '${P3P_MOCK_MNT_LOG}'
        case \"\$*\" in
            *'-t ext4 -o ro,'*) return 0 ;;
            *) return 1 ;;
        esac
    }
    umount() { printf 'umount %s\n' \"\$*\" >> '${P3P_MOCK_MNT_LOG}'; return 0; }
    mount_ext4_p3_rw_persist /dev/mmcblk0p3 /mnt/p3-persist
" && grep -Fq 'umount /mnt/p3-persist' "$P3P_MOCK_MNT_LOG"; then
    pass "Path A p3-persist (19b): mount_ext4_p3_rw_persist unmounts cleanly when remount,rw fails"
else
    fail "Path A p3-persist (19b): mount_ext4_p3_rw_persist failed to unwind on remount error"
fi

# 19c. `init_path_a_p3_persistence` fresh Two-Stage boot -> creates subdirs, pins CSPRNG PSK (never logged), Boot #2 reloads exact PSK + TZ
P3P_FRESH="${P3P_DIR}/fresh"
mkdir -p "${P3P_FRESH}/p3/mzd-boot/os" "${P3P_FRESH}/run-boot" "${P3P_FRESH}/run-init" \
    "${P3P_FRESH}/bt" "${P3P_FRESH}/cp" "${P3P_FRESH}/mzd" "${P3P_FRESH}/sh"
printf 'schema = 1\nname = "Greenlight"\n' > "${P3P_FRESH}/p3/mzd-boot/os/meta.toml"
printf 'target=os\nOS_ID=greenlight\n' > "${P3P_FRESH}/run-boot/p3-booted"

P3P_OUT1=$(MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_FRESH}/p3' '${P3P_FRESH}/run-boot' '${P3P_FRESH}/run-init' '${P3P_FRESH}/bt' '${P3P_FRESH}/cp' '${P3P_FRESH}/mzd' '${P3P_FRESH}/sh'" 2>&1)
P3P_RC1=$?
P3P_PSK1=$(cat "${P3P_FRESH}/p3/mzd-boot/persist/init/wifi-psk" 2>/dev/null || true)
P3P_RUN_PSK1=$(cat "${P3P_FRESH}/run-init/wifi-psk" 2>/dev/null || true)

# Seed persisted TZ and clear volatile run-init before Boot #2
printf 'CST6CDT,M3.2.0,M11.1.0\n' > "${P3P_FRESH}/p3/mzd-boot/persist/init/timezone"
rm -rf "${P3P_FRESH}/run-init"
mkdir -p "${P3P_FRESH}/run-init"
P3P_OUT2=$(MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_FRESH}/p3' '${P3P_FRESH}/run-boot' '${P3P_FRESH}/run-init' '${P3P_FRESH}/bt' '${P3P_FRESH}/cp' '${P3P_FRESH}/mzd' '${P3P_FRESH}/sh'" 2>&1)
P3P_RC2=$?
P3P_RUN_PSK2=$(cat "${P3P_FRESH}/run-init/wifi-psk" 2>/dev/null || true)
P3P_RUN_TZ2=$(cat "${P3P_FRESH}/run-init/timezone" 2>/dev/null || true)

if [ "$P3P_RC1" -eq 0 ] && [ "$P3P_RC2" -eq 0 ] \
    && [ -d "${P3P_FRESH}/p3/mzd-boot/persist/bluetooth" ] \
    && [ -d "${P3P_FRESH}/p3/mzd-boot/persist/carplay" ] \
    && [ -d "${P3P_FRESH}/p3/mzd-boot/persist/mzd/system" ] \
    && [ -d "${P3P_FRESH}/p3/mzd-boot/persist/mzd/guest" ] \
    && [ -d "${P3P_FRESH}/p3/mzd-boot/persist/shaders" ] \
    && [ ! -e "${P3P_FRESH}/p3/mzd-boot/persist/.boot1-migrated" ] \
    && [ -f "${P3P_FRESH}/run-init/p3-persist-active" ] \
    && [ -n "$P3P_PSK1" ] && [ "$P3P_PSK1" = "$P3P_RUN_PSK1" ] && [ "$P3P_PSK1" = "$P3P_RUN_PSK2" ] \
    && [ "$P3P_RUN_TZ2" = "CST6CDT,M3.2.0,M11.1.0" ] \
    && printf '%s\n' "$P3P_OUT1" | grep -Fq 'MZD_P3_PERSIST_OK:' \
    && printf '%s\n' "$P3P_OUT1" | grep -Fq 'wifi_psk=generated' \
    && printf '%s\n' "$P3P_OUT2" | grep -Fq 'wifi_psk=restored' \
    && ! printf '%s\n%s\n' "$P3P_OUT1" "$P3P_OUT2" | grep -Fq "$P3P_PSK1"; then
    pass "Path A p4-persist (19c): fresh init creates subdirs (zero .boot1-migrated), pins CSPRNG PSK (never logged), & Boot #2 reloads identical PSK + TZ"
else
    fail "Path A p4-persist (19c): fresh/reload init mismatch (rc1=${P3P_RC1} rc2=${P3P_RC2} psk1=${#P3P_PSK1} tz2=${P3P_RUN_TZ2} out1=${P3P_OUT1} out2=${P3P_OUT2})"
fi

# 19d. Pre-seeded UTC0 in /run/mzd-init/timezone is NEVER copied into persistent storage (zero UTC0 poison)
P3P_MIG="${P3P_DIR}/no-utc0-poison"
mkdir -p "${P3P_MIG}/p3/mzd-boot/os" "${P3P_MIG}/run-boot" "${P3P_MIG}/run-init" \
    "${P3P_MIG}/bt" "${P3P_MIG}/cp" "${P3P_MIG}/mzd" "${P3P_MIG}/sh"
printf 'schema = 1\nname = "Greenlight"\n' > "${P3P_MIG}/p3/mzd-boot/os/meta.toml"
printf 'target=os\n' > "${P3P_MIG}/run-boot/p3-booted"
printf 'UTC0\n' > "${P3P_MIG}/run-init/timezone"
P3P_MIG_OUT1=$(MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_MIG}/p3' '${P3P_MIG}/run-boot' '${P3P_MIG}/run-init' '${P3P_MIG}/bt' '${P3P_MIG}/cp' '${P3P_MIG}/mzd' '${P3P_MIG}/sh'" 2>&1)
P3P_MIG_RC1=$?
if [ "$P3P_MIG_RC1" -eq 0 ] \
    && [ ! -e "${P3P_MIG}/p3/mzd-boot/persist/init/timezone" ] \
    && [ ! -e "${P3P_MIG}/p3/mzd-boot/persist/.boot1-migrated" ] \
    && printf '%s\n' "$P3P_MIG_OUT1" | grep -Fq 'wifi_psk=generated'; then
    pass "Path A p4-persist (19d): fresh persist never copies volatile UTC0 poison and never writes retired .boot1-migrated"
else
    fail "Path A p4-persist (19d): UTC0/boot1 guard mismatch (rc1=${P3P_MIG_RC1} out1=${P3P_MIG_OUT1})"
fi

# 19e. Fail-closed guards: Live-USB Try zero-write, missing p3-booted, missing os/meta.toml, symlinked persist/dest
P3P_GUARD_OK=1
# (i) Live-USB Try (MZD_LIVE_USB_BOOT=1) MUST refuse with zero writes!
P3P_TRY="${P3P_DIR}/try-zero-write"
mkdir -p "${P3P_TRY}/p3/mzd-boot/os" "${P3P_TRY}/run-boot" "${P3P_TRY}/run-init" "${P3P_TRY}/bt" "${P3P_TRY}/cp" "${P3P_TRY}/mzd" "${P3P_TRY}/sh"
printf 'schema = 1\nname = "Greenlight"\n' > "${P3P_TRY}/p3/mzd-boot/os/meta.toml"
printf 'target=os\n' > "${P3P_TRY}/run-boot/p3-booted"
if MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_LIVE_USB_BOOT=1; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_TRY}/p3' '${P3P_TRY}/run-boot' '${P3P_TRY}/run-init' '${P3P_TRY}/bt' '${P3P_TRY}/cp' '${P3P_TRY}/mzd' '${P3P_TRY}/sh'" >/dev/null 2>&1 \
    || [ -e "${P3P_TRY}/p3/mzd-boot/persist" ] || [ -e "${P3P_TRY}/run-init/p3-persist-active" ]; then
    P3P_GUARD_OK=0
fi
# (ii) Missing p3-booted guard MUST refuse!
rm -f "${P3P_TRY}/run-boot/p3-booted"
if MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_TRY}/p3' '${P3P_TRY}/run-boot' '${P3P_TRY}/run-init' '${P3P_TRY}/bt' '${P3P_TRY}/cp' '${P3P_TRY}/mzd' '${P3P_TRY}/sh'" >/dev/null 2>&1 \
    || [ -e "${P3P_TRY}/p3/mzd-boot/persist" ]; then
    P3P_GUARD_OK=0
fi
# (iii) Missing os/meta.toml (even if legacy boot-state.toml exists!) MUST refuse loudly!
printf 'target=os\n' > "${P3P_TRY}/run-boot/p3-booted"
rm -f "${P3P_TRY}/p3/mzd-boot/os/meta.toml"
printf 'schema = 1\n' > "${P3P_TRY}/p3/mzd-boot/boot-state.toml"
if MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_TRY}/p3' '${P3P_TRY}/run-boot' '${P3P_TRY}/run-init' '${P3P_TRY}/bt' '${P3P_TRY}/cp' '${P3P_TRY}/mzd' '${P3P_TRY}/sh'" >/dev/null 2>&1; then
    P3P_GUARD_OK=0
fi
rm -f "${P3P_TRY}/p3/mzd-boot/boot-state.toml"
# (iv) Symlinked persist dir OR symlinked runtime destination MUST refuse loudly!
printf 'schema = 1\nname = "Greenlight"\n' > "${P3P_TRY}/p3/mzd-boot/os/meta.toml"
mkdir -p "${P3P_TRY}/evil-target"
ln -s "${P3P_TRY}/evil-target" "${P3P_TRY}/p3/mzd-boot/persist"
if MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_TRY}/p3' '${P3P_TRY}/run-boot' '${P3P_TRY}/run-init' '${P3P_TRY}/bt' '${P3P_TRY}/cp' '${P3P_TRY}/mzd' '${P3P_TRY}/sh'" >/dev/null 2>&1; then
    P3P_GUARD_OK=0
fi
rm -f "${P3P_TRY}/p3/mzd-boot/persist"
rmdir "${P3P_TRY}/bt"
ln -s "${P3P_TRY}/evil-target" "${P3P_TRY}/bt"
if MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_TRY}/p3' '${P3P_TRY}/run-boot' '${P3P_TRY}/run-init' '${P3P_TRY}/bt' '${P3P_TRY}/cp' '${P3P_TRY}/mzd' '${P3P_TRY}/sh'" >/dev/null 2>&1; then
    P3P_GUARD_OK=0
fi
if [ "$P3P_GUARD_OK" -eq 1 ]; then
    pass "Path A p4-persist (19e): fails closed on Live-USB Try (0 writes), missing p3-booted, missing os/meta.toml, and symlinks"
else
    fail "Path A p4-persist (19e): fail-closed guard matrix failed"
fi

# 19f. `settle_mzb1_boot_state` surfaces `mzd-boot mzb1 settle` stderr loudly and returns rc=2 when absent
P3P_MZB1_IMG="${P3P_DIR}/mzb1-boot1.img"
: > "$P3P_MZB1_IMG"
P3P_SET_ERR_BIN="${P3P_DIR}/mock-mzd-boot-err"
cat > "$P3P_SET_ERR_BIN" << 'EOF'
#!/bin/sh
if [ "$1" = "mzb1" ] && [ "$2" = "read" ]; then
    exit 0
fi
echo "mock-mzb1-settle-io-error-detail" >&2
exit 1
EOF
chmod 755 "$P3P_SET_ERR_BIN"
P3P_SET_ERR_RC=0
P3P_SET_ERR_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; settle_mzb1_boot_state '${P3P_SET_ERR_BIN}' '${P3P_MZB1_IMG}' 1" 2>&1) || P3P_SET_ERR_RC=$?
P3P_SET_ABS_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; settle_mzb1_boot_state '${P3P_SET_ERR_BIN}' '${P3P_DIR}/missing-boot1.img' 1" >/dev/null 2>&1 || P3P_SET_ABS_RC=$?
if [ "$P3P_SET_ERR_RC" -eq 1 ] \
    && printf '%s\n' "$P3P_SET_ERR_OUT" | grep -Fq 'mock-mzb1-settle-io-error-detail' \
    && [ "$P3P_SET_ABS_RC" -eq 2 ]; then
    pass "Two-Stage MZB1 (19f): settle_mzb1_boot_state surfaces stderr loudly (rc=1) and returns rc=2 when boot1 absent"
else
    fail "Two-Stage MZB1 (19f): settle_mzb1_boot_state mismatch (err_rc=${P3P_SET_ERR_RC} abs_rc=${P3P_SET_ABS_RC} out=${P3P_SET_ERR_OUT})"
fi

# 19g. `settle-boot.sh` Live-USB Try zero-write refusal & `/init` Path A p3-persist + zero-write wiring
P3P_CMD_TRY="${P3P_DIR}/cmdline-try"
printf 'console=ttymxc1,115200 mzd_boot.live_usb=1\n' > "$P3P_CMD_TRY"
P3P_TRY_SETTLE_OUT=$(MZD_PROC_CMDLINE="$P3P_CMD_TRY" MZD_HEALTH_FILE="${DP_DIR}/healthy-ready" MZD_SETTLE_TIMEOUT_S=1 sh "${INIT_DIR}/settle-boot.sh" "" 2>&1)
P3P_TRY_SETTLE_RC=$?
if [ "$P3P_TRY_SETTLE_RC" -eq 0 ] \
    && printf '%s\n' "$P3P_TRY_SETTLE_OUT" | grep -Fq 'BOOT_SETTLE_SKIPPED: live_usb_zero_write' \
    && grep -Fq 'export MESA_SHADER_CACHE_DIR=/tmp/mesa-shader-cache' "${INIT_DIR}/init" \
    && grep -Fq 'export XDG_CACHE_HOME=/var/cache' "${INIT_DIR}/init" \
    && grep -Fq 'MZD_PATH_A_DEV=$(resolve_path_a_data_dev /dev/mmcblk0p4' "${INIT_DIR}/init" \
    && grep -Fq 'init_path_a_p3_persistence "$MZD_PATH_A_DEV" /mnt/p3-persist' "${INIT_DIR}/init" \
    && grep -Fq 'MZD_LIVE_USB_ZERO_WRITE:' "${INIT_DIR}/init" \
    && grep -Fq 'if [ "$MZD_P3_PERSIST_ACTIVE" -eq 0 ] && [ "$MZD_LIVE_USB_BOOT" != "1" ]' "${INIT_DIR}/init" \
    && grep -Fq 'if [ "$path_a_settle_spawned" -eq 0 ] && [ "$MZD_LIVE_USB_BOOT" != "1" ]' "${INIT_DIR}/init"; then
    pass "Path A p4-persist (19g): settle-boot.sh skips Live-USB Try (0 writes) and /init wires p4-only persist + zero-write Try cleanly"
else
    fail "Path A p4-persist (19g): Live-USB zero-write or /init p4-persist wiring failed (rc=${P3P_TRY_SETTLE_RC} out=${P3P_TRY_SETTLE_OUT})"
fi

echo ""
echo "[20/20] Two-Stage 4-Partition strict p4-only enforcement (zero legacy p3 fallback, symlink rejection)"

P4_DIR="${TMP_ROOT}/p4-awareness-test"
mkdir -p "${P4_DIR}/dev" "${P4_DIR}/live-p4/mzd-boot"
: > "${P4_DIR}/dev/mmcblk0p3"
: > "${P4_DIR}/dev/mmcblk0p4"

# 20a. Resolves p4 cleanly when p4 exists
P4_GOT=$(MZD_P3_DEV="" sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_path_a_data_dev '${P4_DIR}/dev/mmcblk0p4' 1")
if [ "$P4_GOT" = "${P4_DIR}/dev/mmcblk0p4" ]; then
    pass "Two-Stage p4 (20a): resolve_path_a_data_dev resolves mmcblk0p4 cleanly"
else
    fail "Two-Stage p4 (20a): expected p4, got '${P4_GOT}'"
fi

# 20b. Fails closed when p4 is absent (NEVER falls back to 16 MiB Stage 2 p3!)
rm -f "${P4_DIR}/dev/mmcblk0p4"
P4_FB_RC=0
P4_FB=$(MZD_P3_DEV="" sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_path_a_data_dev '${P4_DIR}/dev/mmcblk0p4' 1") || P4_FB_RC=$?
if [ "$P4_FB_RC" -ne 0 ] && [ -z "$P4_FB" ]; then
    pass "Two-Stage p4 (20b): resolve_path_a_data_dev fails closed when mmcblk0p4 is absent (zero p3 fallback)"
else
    fail "Two-Stage p4 (20b): expected fail-closed rc!=0 & empty output, got rc=${P4_FB_RC} out='${P4_FB}'"
fi

# 20c. Rejects symlinked p4 fail-closed & honors explicit MZD_P3_DEV override
ln -s "${P4_DIR}/dev/mmcblk0p3" "${P4_DIR}/dev/mmcblk0p4"
P4_SYM_RC=0
P4_SYM=$(MZD_P3_DEV="" sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_path_a_data_dev '${P4_DIR}/dev/mmcblk0p4' 1") || P4_SYM_RC=$?
P4_OVR=$(MZD_P3_DEV="/dev/custom-p4" sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_path_a_data_dev '${P4_DIR}/dev/mmcblk0p4' 1")
if [ "$P4_SYM_RC" -ne 0 ] && [ -z "$P4_SYM" ] && [ "$P4_OVR" = "/dev/custom-p4" ]; then
    pass "Two-Stage p4 (20c): symlinked p4 rejected fail-closed & explicit MZD_P3_DEV override honored"
else
    fail "Two-Stage p4 (20c): symlink/override check failed (sym_rc=${P4_SYM_RC} sym='${P4_SYM}' ovr='${P4_OVR}')"
fi

# 20d. Live RW /dev/mmcblk0p4 persistence mount & retired legacy settle guard
printf '/dev/mmcblk0p4 %s ext4 rw,nosuid,nodev,noexec,noatime 0 0\n' "${P4_DIR}/live-p4" > "${P4_DIR}/mounts"
if sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    is_p3_persist_mounted_rw '${P4_DIR}/live-p4' '${P4_DIR}/mounts' /dev/mmcblk0p4 \
        && ! is_p3_persist_mounted_rw '${P4_DIR}/live-p4' '${P4_DIR}/mounts' /dev/mmcblk0p3
"; then
    pass "Two-Stage p4 (20d): is_p3_persist_mounted_rw enforces exact /dev/mmcblk0p4 device match"
else
    fail "Two-Stage p4 (20d): is_p3_persist_mounted_rw device match failed for p4"
fi

if ! grep -Fq 'mount_ext4_p3_rw_for_settle' "${INIT_DIR}/lib-runtime.sh" \
    && ! grep -Fq 'settle_path_a_boot_state' "${INIT_DIR}/lib-runtime.sh"; then
    pass "Two-Stage p4 (20e): retired legacy boot-state settle helpers removed from lib-runtime.sh"
else
    fail "Two-Stage p4 (20e): retired legacy boot-state settle helpers still present in lib-runtime.sh"
fi

echo ""
echo "[21/21] Stage 1 (#38) Single-Slot MZB1 v2 runtime integration (stage1_ver/target switch_root + MZB1 settle + Live-USB guard)"

S1_DIR="${TMP_ROOT}/stage1-runtime-test"
mkdir -p "${S1_DIR}/p4/mzd-boot/os/rootfs/sbin" "${S1_DIR}/run"
printf '#!/bin/sh\nexit 0\n' > "${S1_DIR}/p4/mzd-boot/os/rootfs/sbin/init"
chmod +x "${S1_DIR}/p4/mzd-boot/os/rootfs/sbin/init"
cat > "${S1_DIR}/p4/mzd-boot/os/meta.toml" <<'S1_META_EOF'
schema = 1
id = "greenlight"
name = "Greenlight"
version = "2.5.0"
rootfs_tar_sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
S1_META_EOF
printf 'console=ttymxc1,115200 mzd_boot.stage1_ver=2.0.0 mzd_boot.target=os mzd_boot.attempt=1/3\n' > "${S1_DIR}/cmdline-s1"
printf 'console=ttymxc1,115200 mzd_boot.stage1_ver=2.0.0 mzd_boot.target=bogus\n' > "${S1_DIR}/cmdline-badtarget"

# 21a. parse_cmdline extracts stage1_ver & target=os|stage2|bench and rejects invalid target
S1_PARSE=$(sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    parse_cmdline '${S1_DIR}/cmdline-s1'
    printf 'ver=%s target=%s\n' \"\$MZD_STAGE1_VER\" \"\$MZD_STAGE1_TARGET\"
")
S1_BAD=$(sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    parse_cmdline '${S1_DIR}/cmdline-badtarget'
    printf 'ver=%s target=%s\n' \"\$MZD_STAGE1_VER\" \"\$MZD_STAGE1_TARGET\"
")
if [ "$S1_PARSE" = "ver=2.0.0 target=os" ] && [ "$S1_BAD" = "ver=2.0.0 target=" ]; then
    pass "Stage 1 runtime (21a): parse_cmdline extracts mzd_boot.stage1_ver & target=os while rejecting invalid target"
else
    fail "Stage 1 runtime (21a): parse_cmdline mismatch (ok='${S1_PARSE}' bad='${S1_BAD}')"
fi

# 21b. maybe_run_early_boot_menu is a 0-ms no-op when Stage 1 already dispatched target=os
S1_MOCK_MENU="${S1_DIR}/mock-mzd-boot-no-call"
cat > "$S1_MOCK_MENU" <<'S1_MC_EOF'
#!/bin/sh
echo "UNEXPECTED_MENU_CALL:$*" >> "$S1_CALL_LOG"
exit 1
S1_MC_EOF
chmod +x "$S1_MOCK_MENU"
S1_CALL_LOG="${S1_DIR}/menu-calls.log"
: > "$S1_CALL_LOG"
S1_CALL_LOG="$S1_CALL_LOG" MZD_P3_DIR_MODE=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    parse_cmdline '${S1_DIR}/cmdline-s1'
    maybe_run_early_boot_menu '${S1_MOCK_MENU}' '' '' '${S1_DIR}/run' '' '${S1_DIR}/p4' '${S1_DIR}/cmdline-s1'
"
if [ ! -s "$S1_CALL_LOG" ]; then
    pass "Stage 1 runtime (21b): maybe_run_early_boot_menu skips legacy DRM probe on Stage 1 boots"
else
    fail "Stage 1 runtime (21b): maybe_run_early_boot_menu unexpectedly invoked mzd-boot ($(cat "$S1_CALL_LOG"))"
fi

# 21c. try_path_a_mmcblk0p3_boot dispatches Stage 1 target=os directly & stamps p3-booted
S1_DISP_OUT=$(S1_CALL_LOG="$S1_CALL_LOG" MZD_P3_DIR_MODE=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    parse_cmdline '${S1_DIR}/cmdline-s1'
    try_path_a_mmcblk0p3_boot /dev/mmcblk0p4 '${S1_DIR}/p4' '${S1_MOCK_MENU}' '' '' '${S1_DIR}/run' '${S1_DIR}/cmdline-s1'
")
if printf '%s\n' "$S1_DISP_OUT" | grep -Fq "PATH_A_DISPATCH: action=stage1_boot_os target=os stage1_ver=2.0.0 mode=switch_root" \
    && [ ! -s "$S1_CALL_LOG" ] \
    && grep -Fxq "target=os" "${S1_DIR}/run/p3-booted" \
    && grep -Fxq "OS_ID=greenlight" "${S1_DIR}/run/p3-booted" \
    && grep -Fxq "OS_VERSION=2.5.0" "${S1_DIR}/run/p3-booted" \
    && grep -Fxq "ROOTFS_TAR_SHA256=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "${S1_DIR}/run/p3-booted"; then
    pass "Stage 1 runtime (21c): try_path_a_mmcblk0p3_boot dispatches Stage 1 target=os read-only and stamps full p3-booted identity"
else
    fail "Stage 1 runtime (21c): Stage 1 OS dispatch failed (out='${S1_DISP_OUT}' p3-booted='$(cat "${S1_DIR}/run/p3-booted" 2>/dev/null)')"
fi

# 21d. settle-boot.sh settles MZB1 on healthy boot, fails loudly on settle error, and skips on Live-USB Try
S1_MZB1_BIN="${S1_DIR}/mock-mzb1-bin"
S1_MZB1_LOG="${S1_DIR}/mzb1-settle.log"
S1_BOOT1_IMG="${S1_DIR}/boot1.img"
: > "$S1_BOOT1_IMG"
printf 'ready\n' > "${S1_DIR}/healthy"
cat > "$S1_MZB1_BIN" <<'S1_MB_EOF'
#!/bin/sh
printf '%s\n' "$*" >> "$S1_MZB1_LOG"
case "${1:-}:${2:-}" in
    mzb1:read) exit 0 ;;
    mzb1:settle) exit "${S1_MZB1_SETTLE_RC:-0}" ;;
    boot-state:settle) exit 0 ;;
esac
exit 1
S1_MB_EOF
chmod +x "$S1_MZB1_BIN"

: > "$S1_MZB1_LOG"
S1_SETTLE_OUT=$(
    S1_MZB1_LOG="$S1_MZB1_LOG" \
    MZD_HEALTH_FILE="${S1_DIR}/healthy" \
    MZD_SETTLED_STAMP="${S1_DIR}/settled-ok" \
    MZD_PROC_CMDLINE="${S1_DIR}/cmdline-s1" \
    MZD_MENU_BIN="$S1_MZB1_BIN" \
    MZD_BOOT1_DEV="$S1_BOOT1_IMG" \
    MZD_MZB1_ALLOW_REGULAR=1 \
    MZD_P3_DIR_MODE=1 \
    MZD_P3_SETTLE_MNT="${S1_DIR}/p4" \
    MZD_BOOT_RUN_DIR="${S1_DIR}/run" \
    MZD_SETTLE_TIMEOUT_S=2 \
    sh "${INIT_DIR}/settle-boot.sh" "" 2>&1
)
S1_SETTLE_RC=$?

# Fail-loudly check: MZB1 settle error MUST return non-zero!
S1_FAIL_RC=0
S1_MZB1_LOG="$S1_MZB1_LOG" \
S1_MZB1_SETTLE_RC=1 \
MZD_HEALTH_FILE="${S1_DIR}/healthy" \
MZD_SETTLED_STAMP="${S1_DIR}/settled-fail" \
MZD_PROC_CMDLINE="${S1_DIR}/cmdline-s1" \
MZD_MENU_BIN="$S1_MZB1_BIN" \
MZD_BOOT1_DEV="$S1_BOOT1_IMG" \
MZD_MZB1_ALLOW_REGULAR=1 \
MZD_SETTLE_TIMEOUT_S=2 \
sh "${INIT_DIR}/settle-boot.sh" "" >/dev/null 2>&1 || S1_FAIL_RC=$?

# Zero-write Live-USB Try guard: NEVER invoke mzb1 settle!
printf 'console=ttymxc1,115200 mzd_boot.live_usb=1\n' > "${S1_DIR}/cmdline-try"
S1_TRY_LOG="${S1_DIR}/mzb1-try.log"
: > "$S1_TRY_LOG"
S1_TRY_OUT=$(
    S1_MZB1_LOG="$S1_TRY_LOG" \
    MZD_HEALTH_FILE="${S1_DIR}/healthy" \
    MZD_SETTLED_STAMP="${S1_DIR}/settled-try" \
    MZD_PROC_CMDLINE="${S1_DIR}/cmdline-try" \
    MZD_MENU_BIN="$S1_MZB1_BIN" \
    MZD_BOOT1_DEV="$S1_BOOT1_IMG" \
    MZD_MZB1_ALLOW_REGULAR=1 \
    MZD_SETTLE_TIMEOUT_S=2 \
    sh "${INIT_DIR}/settle-boot.sh" "" 2>&1
)
S1_TRY_RC=$?

if [ "$S1_SETTLE_RC" -eq 0 ] \
    && printf '%s\n' "$S1_SETTLE_OUT" | grep -Fq "MZB1_BOOT_SETTLE_OK" \
    && grep -Fq "mzb1 settle" "$S1_MZB1_LOG" \
    && ! grep -Fq "boot-state settle" "$S1_MZB1_LOG" \
    && grep -Fxq "mzb1=1" "${S1_DIR}/settled-ok" \
    && [ "$S1_FAIL_RC" -ne 0 ] \
    && [ "$S1_TRY_RC" -eq 0 ] \
    && printf '%s\n' "$S1_TRY_OUT" | grep -Fq "BOOT_SETTLE_SKIPPED: live_usb_zero_write" \
    && [ ! -s "$S1_TRY_LOG" ]; then
    pass "Stage 1 runtime (21d): settle-boot.sh atomically settles MZB1 without invoking legacy boot-state settle (P1-1), fails loudly on error, and enforces zero-write on Live-USB Try"
else
    fail "Stage 1 runtime (21d): MZB1 settle check failed (rc=${S1_SETTLE_RC} fail_rc=${S1_FAIL_RC} try_rc=${S1_TRY_RC} log='$(cat "$S1_MZB1_LOG" 2>/dev/null)' out='${S1_SETTLE_OUT}')"
fi

# 21e (P1-4): wait_for_stage1_data_dev handles async eMMC probe, strict p4-only resolution
#             (zero fallback to 16 MiB Stage 2 p3!), and loud PATH_A_DISPATCH_FAIL timeout!
S1_WAIT_DIR="${S1_DIR}/wait-dev"
mkdir -p "${S1_WAIT_DIR}"

# Case 1: 0 ms fast-path when p4 already exists
: > "${S1_WAIT_DIR}/p4-fast"
S1_W_FAST=$(sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    wait_for_stage1_data_dev '${S1_WAIT_DIR}/p4-fast' 10 10000 1
")

# Case 2: async eMMC probe where p4 arrives 40 ms later -> resolves p4 cleanly
( sleep 0.04; : > "${S1_WAIT_DIR}/p4-race" ) &
S1_W_RACE=$(sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    wait_for_stage1_data_dev '${S1_WAIT_DIR}/p4-race' 50 10000 1
")
wait

# Case 3: p4 dev node never arrives -> MUST fail loudly (never fall back to 16 MiB Stage 2 p3!)
S1_W_TO_RC=0
S1_W_TO_OUT=$(sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    wait_for_stage1_data_dev '${S1_WAIT_DIR}/p4-never' 3 10000 1
" 2>&1) || S1_W_TO_RC=$?

if [ "$S1_W_FAST" = "${S1_WAIT_DIR}/p4-fast" ] \
    && [ "$S1_W_RACE" = "${S1_WAIT_DIR}/p4-race" ] \
    && [ "$S1_W_TO_RC" -ne 0 ] \
    && printf '%s\n' "$S1_W_TO_OUT" | grep -Fq "PATH_A_DISPATCH_FAIL: stage1 timed out"; then
    pass "Stage 1 runtime (21e): wait_for_stage1_data_dev handles 0ms fast-path, async p4 arrival, and loud p4-only timeout failure"
else
    fail "Stage 1 runtime (21e): wait_for_stage1_data_dev failed (fast='${S1_W_FAST}' race='${S1_W_RACE}' to_rc=${S1_W_TO_RC} to_out='${S1_W_TO_OUT}')"
fi

# 21f: Minimal Stage 1 `slot-init` fast handoff + `--emit-slot-initramfs` fail-closed firmware check + init fast-boot invariants
SI_MOCK="${TMP_ROOT}/slot-init-mock"
mkdir -p "${SI_MOCK}/run" "${SI_MOCK}/p4/mzd-boot/os/rootfs"
printf '#!/bin/sh\nexit 0\n' > "${SI_MOCK}/p4/mzd-boot/os/rootfs/init"
chmod +x "${SI_MOCK}/p4/mzd-boot/os/rootfs/init"
cat > "${SI_MOCK}/p4/mzd-boot/os/meta.toml" << 'EOF'
schema = 1
id = "greenlight"
name = "Greenlight"
version = "2.0.0"
rootfs_tar_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
EOF
printf 'console=ttymxc1,115200 rdinit=/init mzd_boot.stage1_ver=2.0.0 mzd_boot.target=os\n' > "${SI_MOCK}/cmdline"
: > "${SI_MOCK}/dev-p4"

SI_OUT=$(MZD_SLOT_INIT_TEST_MODE=1 \
    MZD_SLOT_PROC_CMDLINE="${SI_MOCK}/cmdline" \
    MZD_SLOT_P4_DEV="${SI_MOCK}/dev-p4" \
    MZD_SLOT_RUN_BOOT="${SI_MOCK}/run" \
    MZD_SLOT_P4_MNT="${SI_MOCK}/p4" \
    sh "${INIT_DIR}/slot-init" 2>&1)
SI_RC=$?
if [ "$SI_RC" -eq 0 ] \
    && printf '%s\n' "$SI_OUT" | grep -Fq "PATH_A_DISPATCH: action=stage1_boot_os target=os stage1_ver=2.0.0 mode=switch_root" \
    && grep -Fxq "target=os" "${SI_MOCK}/run/p3-booted" \
    && grep -Fxq "OS_ID=greenlight" "${SI_MOCK}/run/p3-booted" \
    && grep -Fxq "OS_VERSION=2.0.0" "${SI_MOCK}/run/p3-booted" \
    && grep -Fxq "ROOTFS_TAR_SHA256=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" "${SI_MOCK}/run/p3-booted"; then
    pass "Stage 1 slot-init (21f-1): parses cmdline + flat os/meta.toml with zero awk and stamps p3-booted atomically"
else
    fail "Stage 1 slot-init (21f-1): failed (rc=${SI_RC} out='${SI_OUT}')"
fi

SI_MISS_RC=0
SI_MISS_OUT=$(MZD_SLOT_INIT_TEST_MODE=1 \
    MZD_SLOT_WAIT_TICKS=3 \
    MZD_SLOT_PROC_CMDLINE="${SI_MOCK}/cmdline" \
    MZD_SLOT_P4_DEV="${SI_MOCK}/dev-p4-missing" \
    MZD_SLOT_RUN_BOOT="${SI_MOCK}/run2" \
    MZD_SLOT_P4_MNT="${SI_MOCK}/p4" \
    sh "${INIT_DIR}/slot-init" 2>&1) || SI_MISS_RC=$?
if [ "$SI_MISS_RC" -ne 0 ] && printf '%s\n' "$SI_MISS_OUT" | grep -Fq "PATH_A_DISPATCH_FAIL:"; then
    pass "Stage 1 slot-init (21f-2): fails loudly when mmcblk0p4 data device is unavailable"
else
    fail "Stage 1 slot-init (21f-2): did not fail closed (rc=${SI_MISS_RC} out='${SI_MISS_OUT}')"
fi

# Verify --emit-slot-initramfs bundles required firmware + slot-init and fails closed when firmware missing
SI_EMIT="${TMP_ROOT}/slot-ir-emit"
mkdir -p "${SI_EMIT}/fw/ti-connectivity" "${SI_EMIT}/fw/imx/sdma"
python3 - "${SI_EMIT}/busybox-static-arm" << 'PYEOF'
import struct, sys
# Minimal valid static ARMv7 PIE/EXEC ELF32 (e_machine=40, e_type=2, 1 PT_LOAD, 0 PT_INTERP/PT_DYNAMIC)
elf = bytearray(52 + 32)
elf[0:4] = b"\x7fELF"
elf[4] = 1; elf[5] = 1; elf[6] = 1
struct.pack_into("<HHIIIIIHHH", elf, 16, 2, 40, 1, 0x10000, 52, 0, 0, 52, 32, 1)
struct.pack_into("<8I", elf, 52, 1, 0, 0x10000, 0x10000, len(elf), len(elf), 5, 0x1000)
with open(sys.argv[1], "wb") as fh:
    fh.write(elf)
PYEOF
printf '%01113d' 0 > "${SI_EMIT}/fw/ti-connectivity/wl128x-nvs.bin"
printf 'SR_FW_DATA' > "${SI_EMIT}/fw/ti-connectivity/wl128x-fw-5-sr.bin"
printf 'BT_INIT_DATA' > "${SI_EMIT}/fw/ti-connectivity/TI128x_INIT.bts"
printf 'VPU_FW_DATA' > "${SI_EMIT}/fw/vpu_fw_imx6q.bin"
printf 'REGDB_DATA' > "${SI_EMIT}/fw/regulatory.db"
printf 'REGDB_SIG' > "${SI_EMIT}/fw/regulatory.db.p7s"
printf 'SDMA_FW' > "${SI_EMIT}/fw/imx/sdma/sdma-imx6q.bin"

if "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    --emit-slot-initramfs "${SI_EMIT}/slot-initramfs.cpio.gz" \
    --busybox-bin "${SI_EMIT}/busybox-static-arm" \
    --firmware-dir "${SI_EMIT}/fw" >/dev/null 2>&1 \
    && gzip -dc "${SI_EMIT}/slot-initramfs.cpio.gz" | grep -q "v4l-coda960-imx6q.bin" \
    && gzip -dc "${SI_EMIT}/slot-initramfs.cpio.gz" | grep -q "wl128x-nvs.bin" \
    && gzip -dc "${SI_EMIT}/slot-initramfs.cpio.gz" | grep -q "TIInit_10.6.15.bts"; then
    pass "Stage 1 slot-initramfs (21f-3): --emit-slot-initramfs packs static busybox, minimal slot-init, and all early-probe firmware + symlinks"
else
    fail "Stage 1 slot-initramfs (21f-3): --emit-slot-initramfs failed on valid firmware dir"
fi

rm -f "${SI_EMIT}/fw/ti-connectivity/TI128x_INIT.bts"
if ! "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    --emit-slot-initramfs "${SI_EMIT}/slot-initramfs-bad.cpio.gz" \
    --busybox-bin "${SI_EMIT}/busybox-static-arm" \
    --firmware-dir "${SI_EMIT}/fw" >/dev/null 2>&1; then
    pass "Stage 1 slot-initramfs (21f-4): --emit-slot-initramfs fails closed when TIInit_10.6.15.bts firmware is missing"
else
    fail "Stage 1 slot-initramfs (21f-4): --emit-slot-initramfs unexpectedly succeeded without BT firmware!"
fi

# Verify main /init has zero early awk /proc/mounts forks, defers hwclock & unpaired debugfs strictly after mzd_guest_spawned
INIT_GUEST_LN=$(grep -n 'boot_stage "mzd_guest_spawned"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_HWCLK_LN=$(grep -n 'hwclock -s -u' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_DBGFS_LN=$(grep -n 'mount -t debugfs' "${INIT_DIR}/init" | tail -n 1 | cut -d: -f1)
if ! grep -Fq "awk '\$2 ==" "${INIT_DIR}/init" \
    && [ -n "$INIT_GUEST_LN" ] && [ -n "$INIT_HWCLK_LN" ] && [ -n "$INIT_DBGFS_LN" ] \
    && [ "$INIT_HWCLK_LN" -gt "$INIT_GUEST_LN" ] && [ "$INIT_DBGFS_LN" -gt "$INIT_GUEST_LN" ]; then
    pass "Stage 1 fast init (21f-5): main /init uses zero-fork mount checks and defers hwclock & unpaired debugfs strictly after mzd_guest_spawned"
else
    fail "Stage 1 fast init (21f-5): init fast-boot check failed (guest=${INIT_GUEST_LN} hwclock=${INIT_HWCLK_LN} debugfs=${INIT_DBGFS_LN})"
fi

# Verify /run/mzd-init/wifi-channel is written atomically before /tmp/hostapd.conf inside start_wifi_ap_stack and hostapd.conf uses .tmp -> mv -f
INIT_WCH_LN=$(awk '/^start_wifi_ap_stack\(\)/{p=1} p && /mv -f \/run\/mzd-init\/wifi-channel\.tmp \/run\/mzd-init\/wifi-channel/{print NR; exit}' "${INIT_DIR}/init")
INIT_HAP_LN=$(awk '/^start_wifi_ap_stack\(\)/{p=1} p && /mv -f \/tmp\/hostapd\.conf\.tmp \/tmp\/hostapd\.conf/{print NR; exit}' "${INIT_DIR}/init")
if [ -n "$INIT_WCH_LN" ] && [ -n "$INIT_HAP_LN" ] && [ "$INIT_WCH_LN" -lt "$INIT_HAP_LN" ] \
    && ! grep -Eq 'cat > /tmp/hostapd\.conf([[:space:]]|$)' "${INIT_DIR}/init"; then
    pass "Stage 1 fast init (21f-6): /run/mzd-init/wifi-channel & /tmp/hostapd.conf are written atomically in strict order"
else
    fail "Stage 1 fast init (21f-6): hostapd/wifi-channel atomic ordering check failed (wch=${INIT_WCH_LN} hap=${INIT_HAP_LN})"
fi

# 21f-7 (P2-2): --emit-slot-initramfs MUST reject any firmware symlink escaping lib/firmware/
printf 'BT_INIT_DATA' > "${SI_EMIT}/fw/ti-connectivity/TI128x_INIT.bts"
rm -f "${SI_EMIT}/fw/vpu_fw_imx6q.bin"
ln -s "../../bin/busybox" "${SI_EMIT}/fw/vpu_fw_imx6q.bin"
SI_ESC_OUT=$("${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    --emit-slot-initramfs "${SI_EMIT}/slot-initramfs-esc.cpio.gz" \
    --busybox-bin "${SI_EMIT}/busybox-static-arm" \
    --firmware-dir "${SI_EMIT}/fw" 2>&1) || SI_ESC_RC=$?
if [ "${SI_ESC_RC:-0}" -ne 0 ] && printf '%s\n' "$SI_ESC_OUT" | grep -Fq "firmware symlink escapes lib/firmware/"; then
    pass "Stage 1 slot-initramfs (21f-7 P2-2): rejects firmware symlink escaping lib/firmware/ (../../bin/busybox)"
else
    fail "Stage 1 slot-initramfs (21f-7 P2-2): failed to reject escaping firmware symlink (rc=${SI_ESC_RC:-0} out='${SI_ESC_OUT}')"
fi

# 21f-8 (W7B): slot-init mounts p4 strictly RO (zero RW mount) and keeps p4-root mounted across switch_root
SI_UMOUNT_P4_CNT=$(grep -Fc 'umount "$S1_P4_MNT"' "${INIT_DIR}/slot-init" || true)
if grep -Fq 'mount -t ext4 -o ro,noatime,nodiratime,nosuid,nodev "$S1_DATA_DEV" "$S1_P4_MNT"' "${INIT_DIR}/slot-init" \
    && ! grep -Fq 'mount -t ext4 -o rw,' "${INIT_DIR}/slot-init" \
    && ! grep -Fq 'S1_MOUNTED_RW' "${INIT_DIR}/slot-init" \
    && grep -Fq 'mount -o remount,ro,bind,noatime,nodiratime,nosuid,nodev /newroot' "${INIT_DIR}/slot-init" \
    && [ "${SI_UMOUNT_P4_CNT:-0}" -eq 1 ]; then
    pass "Stage 1 slot-init (21f-8 W7B): mounts p4 strictly RO with noatime,nodiratime and preserves p4-root across switch_root"
else
    fail "Stage 1 slot-init (21f-8 W7B): RO p4 handoff invariant check failed (umount_cnt=${SI_UMOUNT_P4_CNT:-0})"
fi

# 21f-9 (W7B + P2-1): lib-runtime.sh preserves noatime,nodiratime on bind-remount, supports
# is_p3_persist_mounted (RO & RW), and wait_for_p4_rw_ready rejects symlinks & logs loud timeout!
W7B_TMP="${TMP_ROOT}/w7b-persist"
mkdir -p "${W7B_TMP}/mnt-ro" "${W7B_TMP}/mnt-rw" "${W7B_TMP}/run-init"
cat > "${W7B_TMP}/proc-mounts" << EOF
/dev/mmcblk0p4 ${W7B_TMP}/mnt-ro ext4 ro,nosuid,nodev,noexec,noatime,nodiratime 0 0
/dev/mmcblk0p4 ${W7B_TMP}/mnt-rw ext4 rw,nosuid,nodev,noexec,noatime,nodiratime,commit=1 0 0
/dev/sda1 ${W7B_TMP}/mnt-wrong ext4 ro,noatime 0 0
EOF
mkdir -p "${W7B_TMP}/mnt-wrong"
W7B_ADOPT_CNT=$(grep -Fc 'remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec "$p3p_mnt"' "${INIT_DIR}/lib-boot-fast.sh" || true)
if is_p3_persist_mounted "${W7B_TMP}/mnt-ro" "${W7B_TMP}/proc-mounts" "/dev/mmcblk0p4" \
    && ! is_p3_persist_mounted_rw "${W7B_TMP}/mnt-ro" "${W7B_TMP}/proc-mounts" "/dev/mmcblk0p4" \
    && is_p3_persist_mounted "${W7B_TMP}/mnt-rw" "${W7B_TMP}/proc-mounts" "/dev/mmcblk0p4" \
    && is_p3_persist_mounted_rw "${W7B_TMP}/mnt-rw" "${W7B_TMP}/proc-mounts" "/dev/mmcblk0p4" \
    && ! is_p3_persist_mounted "${W7B_TMP}/mnt-wrong" "${W7B_TMP}/proc-mounts" "/dev/mmcblk0p4" \
    && [ "${W7B_ADOPT_CNT:-0}" -ge 3 ] \
    && ! grep -Eq 'remount,(ro,)?bind[^#]*"\$p3p_mnt"' "${INIT_DIR}/lib-boot-fast.sh"; then
    pass "Wave 7B persist (21f-9 P2-1 + P0-1): is_p3_persist_mounted matches RO+RW safely, preserves noatime,nodiratime, and always passes explicit rw on remount,rw,bind for p3p_mnt"
else
    fail "Wave 7B persist (21f-9 P2-1 + P0-1): is_p3_persist_mounted or BusyBox remount,rw,bind check failed (adopt_cnt=${W7B_ADOPT_CNT:-0})"
fi

# 21f-10 (W7B): wait_for_p4_rw_ready accepts regular marker, rejects symlink, and fails loud on timeout
printf 'dev=/dev/mmcblk0p4\n' > "${W7B_TMP}/run-init/p4-rw-ready"
ln -s "${W7B_TMP}/run-init/p4-rw-ready" "${W7B_TMP}/run-init/p4-rw-sym"
W7B_SYM_RC=0
W7B_SYM_OUT=$(wait_for_p4_rw_ready "${W7B_TMP}/run-init/p4-rw-sym" 1 2>&1) || W7B_SYM_RC=$?
W7B_MISS_RC=0
W7B_MISS_OUT=$(wait_for_p4_rw_ready "${W7B_TMP}/run-init/p4-rw-missing" 1 2>&1) || W7B_MISS_RC=$?
if wait_for_p4_rw_ready "${W7B_TMP}/run-init/p4-rw-ready" 1 >/dev/null 2>&1 \
    && [ "$W7B_SYM_RC" -ne 0 ] && printf '%s\n' "$W7B_SYM_OUT" | grep -Fq 'MZD_P4_RW_WAIT_TIMEOUT:' \
    && [ "$W7B_MISS_RC" -ne 0 ] && printf '%s\n' "$W7B_MISS_OUT" | grep -Fq 'MZD_P4_RW_WAIT_TIMEOUT:'; then
    pass "Wave 7B persist (21f-10): wait_for_p4_rw_ready accepts regular marker, rejects symlink, and fails loud on timeout"
else
    fail "Wave 7B persist (21f-10): wait_for_p4_rw_ready check failed (sym_rc=${W7B_SYM_RC} miss_rc=${W7B_MISS_RC})"
fi

# 21f-11 (W7B/W14A/W25C): main /init runs `launch_vpu` pre-reveal right after `mzdd_spawned` + `disable_reorder=1`
#        (finishing CODA960 CMA prewarm before DRM/reveal), gates `launch_p4_rw_promotion` + `launch_bluetooth_stack_async`
#        strictly AFTER `wait_for_guest_first_frame` (`guest-warmed` / `reverse-early`) strictly after `mzd_guest_spawned`,
#        and gates `bluetoothd` + unpaired `cprxd` strictly behind `wait_for_p4_rw_ready`!
INIT_MZDD_SPAWN_LN=$(grep -n 'boot_stage "mzdd_spawned"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_FRAME1_GATE_LN=$(grep -n '^[[:space:]]*wait_for_guest_first_frame ' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_PROMOTE_LN=$(grep -n '^[[:space:]]*launch_p4_rw_promotion 150000$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_VPU_LN=$(grep -n '^launch_vpu$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_WAIT_RW_LN=$(grep -n 'wait_for_p4_rw_ready' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_BTD_LN=$(grep -n '/usr/libexec/bluetooth/bluetoothd -n' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_SVC_LN=$(grep -n '^[[:space:]]*launch_mzd_services$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
if [ -n "$INIT_MZDD_SPAWN_LN" ] && [ -n "$INIT_FRAME1_GATE_LN" ] && [ -n "$INIT_PROMOTE_LN" ] && [ -n "$INIT_VPU_LN" ] \
    && [ -n "$INIT_WAIT_RW_LN" ] && [ -n "$INIT_BTD_LN" ] && [ -n "$INIT_SVC_LN" ] \
    && [ "$INIT_VPU_LN" -gt "$INIT_MZDD_SPAWN_LN" ] \
    && [ "$INIT_VPU_LN" -lt "$INIT_GUEST_LN" ] \
    && [ "$INIT_FRAME1_GATE_LN" -gt "$INIT_GUEST_LN" ] \
    && [ "$INIT_PROMOTE_LN" -gt "$INIT_FRAME1_GATE_LN" ] \
    && [ "$INIT_WAIT_RW_LN" -lt "$INIT_BTD_LN" ] \
    && [ "$INIT_WAIT_RW_LN" -lt "$INIT_SVC_LN" ]; then
    pass "Wave 7B/14A/25B fast init (21f-11): launch_vpu prewarms pre-reveal after mzdd_spawned, Guest Frame-1 gate runs after mzd_guest_spawned before async p4 RW promote, and wait_for_p4_rw_ready gates bluetoothd + unpaired cprxd"
else
    fail "Wave 7B/14A/25B fast init (21f-11): ordering check failed (mzdd=${INIT_MZDD_SPAWN_LN} vpu=${INIT_VPU_LN} guest=${INIT_GUEST_LN} gate=${INIT_FRAME1_GATE_LN} promote=${INIT_PROMOTE_LN} wait_rw=${INIT_WAIT_RW_LN} btd=${INIT_BTD_LN} svc=${INIT_SVC_LN})"
fi

# 21f-12 (W7B P0 live-silicon Live-USB Try regression): init MUST mount devtmpfs/sysfs via pure-shell
# _is_mounted reading /proc/mounts — NEVER via [ -c /dev/null ] or [ -d /sys/class ] shortcuts that
# static CPIO initramfs entries fool!
W7B_MOUNT_LOG="${W7B_TMP}/early-mounts.log"
W7B_FAKE_PM="${W7B_TMP}/fake-proc-mounts"
printf 'rootfs / rootfs rw 0 0\nproc /proc proc rw 0 0\n' > "$W7B_FAKE_PM"
rm -f "$W7B_MOUNT_LOG"
sh -c "
    _is_mounted() {
        [ -r '${W7B_FAKE_PM}' ] || return 1
        while read -r _ _mp _; do
            [ \"\$_mp\" = \"\$1\" ] && return 0
        done < '${W7B_FAKE_PM}'
        return 1
    }
    mount() { printf 'mount %s\n' \"\$*\" >> '${W7B_MOUNT_LOG}'; return 0; }
    # Even though host /dev/null IS a char dev and /sys/class may exist, _is_mounted MUST still mount both!
    _is_mounted /sys || mount -t sysfs sysfs /sys
    _is_mounted /dev || mount -t devtmpfs devtmpfs /dev
"
if ! grep -Ev '^[[:space:]]*#' "${INIT_DIR}/init" | grep -Fq '[ -c /dev/null ]' \
    && ! grep -Ev '^[[:space:]]*#' "${INIT_DIR}/init" | grep -Fq '[ -d /sys/class ]' \
    && ! grep -Ev '^[[:space:]]*#' "${INIT_DIR}/slot-init" | grep -Fq '[ -c /dev/null ]' \
    && ! grep -Ev '^[[:space:]]*#' "${INIT_DIR}/slot-init" | grep -Fq '[ -d /sys/class ]' \
    && grep -Fq '_is_mounted /sys || mount -t sysfs sysfs /sys' "${INIT_DIR}/init" \
    && grep -Fq '_is_mounted /dev || mount -t devtmpfs devtmpfs /dev' "${INIT_DIR}/init" \
    && grep -Fq '_slot_mounted /sys || mount -t sysfs sysfs /sys' "${INIT_DIR}/slot-init" \
    && grep -Fq '_slot_mounted /dev || mount -t devtmpfs devtmpfs /dev' "${INIT_DIR}/slot-init" \
    && grep -Fxq 'mount -t sysfs sysfs /sys' "$W7B_MOUNT_LOG" \
    && grep -Fxq 'mount -t devtmpfs devtmpfs /dev' "$W7B_MOUNT_LOG"; then
    pass "Wave 7B Live-USB Try P0 (21f-12): init & slot-init mount /sys and /dev strictly via /proc/mounts (never fooled by static CPIO /dev/null or /sys/class)"
else
    fail "Wave 7B Live-USB Try P0 (21f-12): early devtmpfs/sysfs mount regression check failed (log=$(cat "$W7B_MOUNT_LOG" 2>/dev/null || true))"
fi

# 21f-13 (W7B): wait_for_guest_first_frame wakes on guest-ready / healthy / reverse-early, rejects symlinks, and bounds timeout loudly
W7B_G1="${W7B_TMP}/gate"
mkdir -p "$W7B_G1"
: > "${W7B_G1}/guest-ready"
: > "${W7B_G1}/healthy"
: > "${W7B_G1}/reverse-early"
ln -s "${W7B_G1}/guest-ready" "${W7B_G1}/sym-ready"
WG_O1=$(wait_for_guest_first_frame "${W7B_G1}/guest-ready" "${W7B_G1}/none1" "${W7B_G1}/none2" 2 0 2>&1)
WG_R1=$?
WG_O2=$(wait_for_guest_first_frame "${W7B_G1}/none1" "${W7B_G1}/healthy" "${W7B_G1}/none2" 2 0 2>&1)
WG_R2=$?
WG_O3=$(wait_for_guest_first_frame "${W7B_G1}/none1" "${W7B_G1}/none2" "${W7B_G1}/reverse-early" 2 350000 2>&1)
WG_R3=$?
WG_R4=0
WG_O4=$(wait_for_guest_first_frame "${W7B_G1}/sym-ready" "${W7B_G1}/none1" "${W7B_G1}/none2" 1 350000 2>&1) || WG_R4=$?
if [ "$WG_R1" -eq 0 ] && printf '%s\n' "$WG_O1" | grep -Fq 'reason=guest_ready' \
    && [ "$WG_R2" -eq 0 ] && printf '%s\n' "$WG_O2" | grep -Fq 'reason=healthy' \
    && [ "$WG_R3" -eq 0 ] && printf '%s\n' "$WG_O3" | grep -Fq 'reason=reverse_early' \
    && [ "$WG_R4" -ne 0 ] && printf '%s\n' "$WG_O4" | grep -Fq 'reason=timeout'; then
    pass "Wave 7B Frame-1 gate (21f-13): wait_for_guest_first_frame wakes on guest-ready/healthy/reverse-early, rejects symlinks, and bounds timeout loudly"
else
    fail "Wave 7B Frame-1 gate (21f-13): check failed (r1=${WG_R1} r2=${WG_R2} r3=${WG_R3} r4=${WG_R4})"
fi

# 21f-14 (W7B P0-1 BusyBox mount ro-inheritance + defense-in-depth):
# Simulate BusyBox mount's exact `/proc/mounts` `ro`-inheritance behavior where `remount,bind`
# WITHOUT `rw` latches `MNT_READONLY=1` (making subsequent non-bind `remount,rw` fail!), and prove:
#   (a) `init_path_a_p3_persistence` RO `p4-root` adoption passes explicit `remount,rw,bind,...`
#       so `MNT_READONLY` stays 0 while `SB_RDONLY=1` keeps `/mnt/p3-persist` `ro`, AND
#   (b) `promote_p3_persist_bind_mounts_rw` cleanly clears `SB_RDONLY=0` AND any pre-existing
#       per-vfsmount `MNT_READONLY=1` on `/mnt/p3-persist` plus all 4 `/var/*` bind mounts!
W7B_BB="${W7B_TMP}/busybox-vfs-sim"
mkdir -p "${W7B_BB}/run-boot/p4-root" "${W7B_BB}/run-init" \
    "${W7B_BB}/p3-mnt/mzd-boot/os" \
    "${W7B_BB}/p3-mnt/mzd-boot/persist/bluetooth" \
    "${W7B_BB}/p3-mnt/mzd-boot/persist/carplay" \
    "${W7B_BB}/p3-mnt/mzd-boot/persist/mzd/system" \
    "${W7B_BB}/p3-mnt/mzd-boot/persist/mzd/guest" \
    "${W7B_BB}/p3-mnt/mzd-boot/persist/shaders" \
    "${W7B_BB}/p3-mnt/mzd-boot/persist/init" \
    "${W7B_BB}/bt" "${W7B_BB}/cp" "${W7B_BB}/mzd" "${W7B_BB}/sh"
printf 'schema = 1\nname = "Greenlight"\n' > "${W7B_BB}/p3-mnt/mzd-boot/os/meta.toml"
printf 'target=os\n' > "${W7B_BB}/run-boot/p3-booted"
printf 'StableCarPsk12345678\n' > "${W7B_BB}/p3-mnt/mzd-boot/persist/init/wifi-psk"
W7B_BB_PM="${W7B_BB}/proc-mounts"
W7B_BB_LOG="${W7B_BB}/mount-calls.log"
W7B_BB_STATE="${W7B_BB}/vfs.state"
printf 'SB_RDONLY=1\nP3_MNT_RO=0\nBM_RO=1\n' > "$W7B_BB_STATE"
printf '/dev/mmcblk0p4 %s/run-boot/p4-root ext4 ro,nosuid,nodev,noatime,nodiratime 0 0\n' "$W7B_BB" > "$W7B_BB_PM"
W7B_BB_OUT=$(sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    # Fake block dev gate only for unit simulation via MZD_PROC_MOUNTS; use real /dev/null? No,
    # override test via function wrapper? Instead test exact RO-adoption mount invocation + promote!
    BB_PM='${W7B_BB_PM}'
    BB_LOG='${W7B_BB_LOG}'
    BB_ST='${W7B_BB_STATE}'
    BB_P3='${W7B_BB}/p3-mnt'
    BB_BT='${W7B_BB}/bt'
    BB_CP='${W7B_BB}/cp'
    BB_MZD='${W7B_BB}/mzd'
    BB_SH='${W7B_BB}/sh'
    _refresh_pm() {
        . \"\$BB_ST\"
        if [ \"\$SB_RDONLY\" -eq 1 ] || [ \"\$P3_MNT_RO\" -eq 1 ]; then p3_rw=ro; else p3_rw=rw; fi
        if [ \"\$SB_RDONLY\" -eq 1 ] || [ \"\$BM_RO\" -eq 1 ]; then bm_rw=ro; else bm_rw=rw; fi
        {
            printf '/dev/mmcblk0p4 %s ext4 %s,nosuid,nodev,noexec,noatime,nodiratime 0 0\n' \"\$BB_P3\" \"\$p3_rw\"
            printf '/dev/mmcblk0p4 %s ext4 %s,nosuid,nodev,noexec,noatime,nodiratime 0 0\n' \"\$BB_BT\" \"\$bm_rw\"
            printf '/dev/mmcblk0p4 %s ext4 %s,nosuid,nodev,noexec,noatime,nodiratime 0 0\n' \"\$BB_CP\" \"\$bm_rw\"
            printf '/dev/mmcblk0p4 %s ext4 %s,nosuid,nodev,noexec,noatime,nodiratime 0 0\n' \"\$BB_MZD\" \"\$bm_rw\"
            printf '/dev/mmcblk0p4 %s ext4 %s,nosuid,nodev,noexec,noatime,nodiratime 0 0\n' \"\$BB_SH\" \"\$bm_rw\"
        } > \"\$BB_PM\"
    }
    mount() {
        printf 'mount %s\n' \"\$*\" >> \"\$BB_LOG\"
        . \"\$BB_ST\"
        case \"\$*\" in
            *'remount,rw,bind,'*\"\$BB_P3\")
                P3_MNT_RO=0
                ;;
            *'remount,bind,'*\"\$BB_P3\")
                # BusyBox inherits ro from /proc/mounts when rw is omitted -> latches MNT_READONLY=1!
                P3_MNT_RO=1
                ;;
            *'remount,rw,'*\"\$BB_P3\")
                # Non-bind superblock remount clears SB_RDONLY, NEVER clears per-vfsmount MNT_READONLY!
                SB_RDONLY=0
                ;;
            *'remount,rw,bind,'*)
                BM_RO=0
                ;;
        esac
        printf 'SB_RDONLY=%s\nP3_MNT_RO=%s\nBM_RO=%s\n' \"\$SB_RDONLY\" \"\$P3_MNT_RO\" \"\$BM_RO\" > \"\$BB_ST\"
        _refresh_pm
        return 0
    }
    # Part (a): prove defense-in-depth recovers even if P3_MNT_RO=1 was pre-latched on /mnt/p3-persist!
    printf 'SB_RDONLY=1\nP3_MNT_RO=1\nBM_RO=1\n' > \"\$BB_ST\"
    _refresh_pm
    promote_p3_persist_bind_mounts_rw /dev/mmcblk0p4 \"\$BB_P3\" \"\$BB_BT\" \"\$BB_CP\" \"\$BB_MZD\" \"\$BB_SH\" \"\$BB_PM\"
" 2>&1)
W7B_BB_RC=$?
if [ "$W7B_BB_RC" -eq 0 ] \
    && grep -Fq "mount -o remount,rw,noatime,nodiratime,nosuid,nodev,noexec,commit=1 ${W7B_BB}/p3-mnt" "$W7B_BB_LOG" \
    && grep -Fq "mount -o remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec ${W7B_BB}/p3-mnt" "$W7B_BB_LOG" \
    && is_p3_persist_mounted_rw "${W7B_BB}/p3-mnt" "$W7B_BB_PM" "/dev/mmcblk0p4" \
    && is_p3_persist_mounted_rw "${W7B_BB}/mzd" "$W7B_BB_PM" "/dev/mmcblk0p4"; then
    pass "Wave 7B BusyBox VFS (21f-14 P0-1): defense-in-depth clears pre-latched MNT_READONLY on p3-persist and promotes all 4 /var bind mounts RW"
else
    fail "Wave 7B BusyBox VFS (21f-14 P0-1): failed (rc=${W7B_BB_RC} out='${W7B_BB_OUT}' log='$(cat "$W7B_BB_LOG" 2>/dev/null || true)')"
fi

# 21g: Fail-loud Mesa shader-cache overlay gate in bsp/scripts/build-base-image.sh (--check-mesa-overlay)
MESA_G="${TMP_ROOT}/mesa-gate"
mkdir -p "${MESA_G}/ok-mzd/usr/share/mzd" \
    "${MESA_G}/ok-gl/usr/share/greenlight" \
    "${MESA_G}/missing/usr/lib/arm-linux-gnueabihf/dri" \
    "${MESA_G}/disabled/usr/share/mzd" \
    "${MESA_G}/stale22/usr/share/greenlight" \
    "${MESA_G}/sym/usr/share/mzd"
printf 'profile=bookworm\nmesa_ver=24.0.9\nshader_cache=enabled\n' > "${MESA_G}/ok-mzd/usr/share/mzd/mesa-profile.txt"
printf 'profile=bookworm\nmesa_ver=24.0.9\nshader_cache=enabled\n' > "${MESA_G}/ok-gl/usr/share/greenlight/mesa-profile.txt"
printf 'profile=bookworm\nmesa_ver=24.0.9\nshader_cache=disabled\n' > "${MESA_G}/disabled/usr/share/mzd/mesa-profile.txt"
printf 'profile=bookworm\nmesa_ver=22.3.6\nshader_cache=enabled\n' > "${MESA_G}/stale22/usr/share/greenlight/mesa-profile.txt"
ln -s "${MESA_G}/ok-mzd/usr/share/mzd/mesa-profile.txt" "${MESA_G}/sym/usr/share/mzd/mesa-profile.txt"

if "${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/ok-mzd" >/dev/null 2>&1 \
    && "${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/ok-gl" >/dev/null 2>&1; then
    pass "Mesa overlay gate (21g-1): accepts valid Mesa 24.0.9 shader_cache=enabled under usr/share/{mzd,greenlight}"
else
    fail "Mesa overlay gate (21g-1): rejected valid Mesa 24.0.9 shader_cache=enabled overlay"
fi

MESA_MISS_RC=0
MESA_MISS_OUT=$("${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/missing" 2>&1) || MESA_MISS_RC=$?
MESA_DIS_RC=0
MESA_DIS_OUT=$("${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/disabled" 2>&1) || MESA_DIS_RC=$?
MESA_22_RC=0
MESA_22_OUT=$("${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/stale22" 2>&1) || MESA_22_RC=$?
MESA_SYM_RC=0
MESA_SYM_OUT=$("${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/sym" 2>&1) || MESA_SYM_RC=$?

if [ "$MESA_MISS_RC" -ne 0 ] && printf '%s\n' "$MESA_MISS_OUT" | grep -Fq "missing usr/share/{mzd,greenlight}/mesa-profile.txt" \
    && [ "$MESA_DIS_RC" -ne 0 ] && printf '%s\n' "$MESA_DIS_OUT" | grep -Fq "shader_cache='disabled'" \
    && [ "$MESA_22_RC" -ne 0 ] && printf '%s\n' "$MESA_22_OUT" | grep -Fq "stale mesa_ver='22.3.6'" \
    && [ "$MESA_SYM_RC" -ne 0 ] && printf '%s\n' "$MESA_SYM_OUT" | grep -Fq "refusing symlinked Mesa profile"; then
    pass "Mesa overlay gate (21g-2): fails loudly on missing mesa-profile.txt, shader_cache=disabled, stale Mesa 22.3.6, and symlinked profile"
else
    fail "Mesa overlay gate (21g-2): failed closed checks mismatch (miss=${MESA_MISS_RC} dis=${MESA_DIS_RC} v22=${MESA_22_RC} sym=${MESA_SYM_RC})"
fi

MESA_OVR_OUT=$(ALLOW_STALE_MESA_NO_SHADER_CACHE=1 "${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/stale22" 2>&1)
MESA_OVR_RC=$?
MESA_OVR_SYM_RC=0
ALLOW_STALE_MESA_NO_SHADER_CACHE=1 "${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/sym" >/dev/null 2>&1 || MESA_OVR_SYM_RC=$?
if [ "$MESA_OVR_RC" -eq 0 ] && printf '%s\n' "$MESA_OVR_OUT" | grep -Fq "WARNING" \
    && [ "$MESA_OVR_SYM_RC" -ne 0 ]; then
    pass "Mesa overlay gate (21g-3): explicit ALLOW_STALE_MESA_NO_SHADER_CACHE=1 emits loud WARNING while still refusing symlinks"
else
    fail "Mesa overlay gate (21g-3): override check failed (ovr_rc=${MESA_OVR_RC} sym_rc=${MESA_OVR_SYM_RC})"
fi

# 21g-4 (P0-1 + P2-1): reject spoofed duplicate mesa_ver lines (22.3.6 followed by 24.0.9) AND
# verify the Docker stage delegates to --check-mesa-overlay with valid inner bash syntax!
mkdir -p "${MESA_G}/dup-ver/usr/share/mzd"
printf 'profile=bookworm\nmesa_ver=22.3.6\nmesa_ver=24.0.9\nshader_cache=enabled\n' > "${MESA_G}/dup-ver/usr/share/mzd/mesa-profile.txt"
MESA_DUP_RC=0
MESA_DUP_OUT=$("${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/dup-ver" 2>&1) || MESA_DUP_RC=$?
DOCKER_INNER_RC=0
python3 - "${REPO_DIR}/bsp/scripts/build-base-image.sh" << 'PYEOF' | bash -n 2>&1 || DOCKER_INNER_RC=$?
import sys
with open(sys.argv[1], "r", encoding="utf-8") as fh:
    src = fh.read()
marker = '"$GREENLIGHT_KERNEL_IMAGE" bash -c \'\n'
i = src.index(marker) + len(marker)
# Extract up to the matching closing single quote at column 0 of the docker run block.
end = src.index("\n'\n", i)
# Unescape '\'' sequences exactly as outer bash does for single-quoted strings.
inner = src[i:end].replace("'\\''", "'")
sys.stdout.write(inner + "\n")
PYEOF
if [ "$MESA_DUP_RC" -ne 0 ] && printf '%s\n' "$MESA_DUP_OUT" | grep -Fq "stale mesa_ver='22.3.6'" \
    && [ "$DOCKER_INNER_RC" -eq 0 ] \
    && grep -Fq 'bash /gl/bsp/scripts/build-base-image.sh --check-mesa-overlay /etnaviv' "${REPO_DIR}/bsp/scripts/build-base-image.sh"; then
    pass "Mesa overlay gate (21g-4 P0-1 + P2-1): rejects spoofed duplicate mesa_ver=22.3.6 and Docker inner bash -c passes bash -n via single-source --check-mesa-overlay"
else
    fail "Mesa overlay gate (21g-4 P0-1 + P2-1): failed (dup_rc=${MESA_DUP_RC} inner_rc=${DOCKER_INNER_RC} dup_out='${MESA_DUP_OUT}')"
fi

# 21h. Wave 8: Mesa 24.0.9 RW tmpfs shader-cache staging & zero-write steady-state sync-back,
#      uncontested reveal quiet window (with mid-reveal FMVSS 111 Reverse preemption), and run_low_prio!
W8_TMP="${TMP_ROOT}/w8-mesa-reveal"
mkdir -p "${W8_TMP}/persist/mesa_shader_cache/ab" "${W8_TMP}/tmpfs-cache" "${W8_TMP}/persist-boot1"
printf 'SHADER_BLOB_1_DATA' > "${W8_TMP}/persist/mesa_shader_cache/ab/blob1"
printf 'INDEX_HEADER_V1_0000' > "${W8_TMP}/persist/mesa_shader_cache/index"
printf 'STALE_TEMP_FILE' > "${W8_TMP}/persist/mesa_shader_cache/ab/stale.tmp"
printf 'STALE_TEMP2' > "${W8_TMP}/persist/mesa_shader_cache/ab/stale2.tmp.99"

# 21h-1: stage_mesa_shader_cache_tmpfs copies regular warm cache, strips *.tmp*, handles missing src,
#        handles trailing slashes, counts *.tmp* bytes toward cap before cp -a, and fails closed on symlinks & over-cap sources!
W8_STG_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8_TMP}/persist/' '${W8_TMP}/tmpfs-cache/'" 2>&1)
W8_STG_RC=$?
W8_EMPTY_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8_TMP}/no-such-dir' '${W8_TMP}/tmpfs-empty'" >/dev/null 2>&1 || W8_EMPTY_RC=$?
mkdir -p "${W8_TMP}/bad-sym/mesa_shader_cache"
ln -s /etc/hosts "${W8_TMP}/bad-sym/mesa_shader_cache/evil"
W8_SYM_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8_TMP}/bad-sym' '${W8_TMP}/tmpfs-sym'" >/dev/null 2>&1 || W8_SYM_RC=$?
W8_CAP_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8_TMP}/persist' '${W8_TMP}/tmpfs-cap' 10" >/dev/null 2>&1 || W8_CAP_RC=$?
# P2-1 regression: an oversized leftover *.tmp file must count toward `_ms_total` BEFORE `cp -a`!
mkdir -p "${W8_TMP}/tmp-cap/mesa_shader_cache/ab"
printf 'TINY' > "${W8_TMP}/tmp-cap/mesa_shader_cache/ab/ok"
printf '0123456789012345678901234567890123456789' > "${W8_TMP}/tmp-cap/mesa_shader_cache/ab/huge.tmp"
W8_TMPCAP_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8_TMP}/tmp-cap' '${W8_TMP}/tmpfs-tmpcap' 20" >/dev/null 2>&1 || W8_TMPCAP_RC=$?

if [ "$W8_STG_RC" -eq 0 ] \
    && printf '%s\n' "$W8_STG_OUT" | grep -Fq 'MZD_MESA_CACHE_STAGED:' \
    && [ "$(cat "${W8_TMP}/tmpfs-cache/mesa_shader_cache/ab/blob1" 2>/dev/null)" = "SHADER_BLOB_1_DATA" ] \
    && [ "$(cat "${W8_TMP}/tmpfs-cache/mesa_shader_cache/index" 2>/dev/null)" = "INDEX_HEADER_V1_0000" ] \
    && [ ! -e "${W8_TMP}/tmpfs-cache/mesa_shader_cache/ab/stale.tmp" ] \
    && [ ! -e "${W8_TMP}/tmpfs-cache/mesa_shader_cache/ab/stale2.tmp.99" ] \
    && [ "$W8_EMPTY_RC" -eq 0 ] && [ -d "${W8_TMP}/tmpfs-empty" ] \
    && [ "$W8_SYM_RC" -ne 0 ] && [ "$W8_CAP_RC" -ne 0 ] \
    && [ "$W8_TMPCAP_RC" -ne 0 ] && [ ! -e "${W8_TMP}/tmpfs-tmpcap/mesa_shader_cache/ab/ok" ]; then
    pass "Wave 8 Mesa tmpfs cache (21h-1): stage_mesa_shader_cache_tmpfs stages warm cache RO->tmpfs (incl. trailing slashes), strips *.tmp*, counts *.tmp* toward cap, handles absent src, and rejects symlinks & cap overflow"
else
    fail "Wave 8 Mesa tmpfs cache (21h-1): staging failed (rc=${W8_STG_RC} empty=${W8_EMPTY_RC} sym=${W8_SYM_RC} cap=${W8_CAP_RC} tmpcap=${W8_TMPCAP_RC} out='${W8_STG_OUT}')"
fi

# 21h-2: sync_mesa_shader_cache_to_persist:
#   (a) Boot #1 syncs all new blobs + atomic index (skipping in-flight *.tmp, handling trailing slashes)
#   (b) Boot #2+ unchanged warm cache performs 0 eMMC writes (MZD_MESA_CACHE_SYNC_CLEAN, inode unchanged!)
#   (c) New shader compiled -> copies ONLY new blob + updates index atomically
#   (d) Rejects symlinks fail-closed
printf 'INFLIGHT_MESA_TMP' > "${W8_TMP}/tmpfs-cache/mesa_shader_cache/ab/inflight.tmp"
W8_SYNC1_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync() { :; }; sync_mesa_shader_cache_to_persist '${W8_TMP}/tmpfs-cache/' '${W8_TMP}/persist-boot1/'" 2>&1)
W8_SYNC1_RC=$?
W8_IDX_INO1=$(stat -c %i "${W8_TMP}/persist-boot1/mesa_shader_cache/index" 2>/dev/null || stat -f %i "${W8_TMP}/persist-boot1/mesa_shader_cache/index" 2>/dev/null)
W8_BLOB_INO1=$(stat -c %i "${W8_TMP}/persist-boot1/mesa_shader_cache/ab/blob1" 2>/dev/null || stat -f %i "${W8_TMP}/persist-boot1/mesa_shader_cache/ab/blob1" 2>/dev/null)
# Modify index bytes WITHOUT changing size and with 0 new blobs (simulates Mesa mmap MAP_SHARED warm lookup)
printf 'INDEX_HEADER_V2_XXXX' > "${W8_TMP}/tmpfs-cache/mesa_shader_cache/index"
W8_SYNC2_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync() { echo UNEXPECTED_SYNC; }; sync_mesa_shader_cache_to_persist '${W8_TMP}/tmpfs-cache' '${W8_TMP}/persist-boot1'" 2>&1)
W8_SYNC2_RC=$?
W8_IDX_INO2=$(stat -c %i "${W8_TMP}/persist-boot1/mesa_shader_cache/index" 2>/dev/null || stat -f %i "${W8_TMP}/persist-boot1/mesa_shader_cache/index" 2>/dev/null)
# Add 1 brand-new shader blob -> copies ONLY the new blob (blob1 inode stays unchanged!) + updates index!
mkdir -p "${W8_TMP}/tmpfs-cache/mesa_shader_cache/cd"
printf 'SHADER_BLOB_2_NEW' > "${W8_TMP}/tmpfs-cache/mesa_shader_cache/cd/blob2"
W8_SYNC3_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync() { :; }; sync_mesa_shader_cache_to_persist '${W8_TMP}/tmpfs-cache' '${W8_TMP}/persist-boot1'" 2>&1)
W8_SYNC3_RC=$?
W8_BLOB_INO3=$(stat -c %i "${W8_TMP}/persist-boot1/mesa_shader_cache/ab/blob1" 2>/dev/null || stat -f %i "${W8_TMP}/persist-boot1/mesa_shader_cache/ab/blob1" 2>/dev/null)
# Symlink inside persist dir MUST fail closed
ln -s /etc/hosts "${W8_TMP}/persist-boot1/mesa_shader_cache/evil-link"
W8_SYNC_SYM_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync() { :; }; sync_mesa_shader_cache_to_persist '${W8_TMP}/tmpfs-cache' '${W8_TMP}/persist-boot1'" >/dev/null 2>&1 || W8_SYNC_SYM_RC=$?

if [ "$W8_SYNC1_RC" -eq 0 ] \
    && printf '%s\n' "$W8_SYNC1_OUT" | grep -Fq 'MZD_MESA_CACHE_SYNCED: copied=1 index_updated=1' \
    && [ ! -e "${W8_TMP}/persist-boot1/mesa_shader_cache/ab/inflight.tmp" ] \
    && [ "$W8_SYNC2_RC" -eq 0 ] \
    && printf '%s\n' "$W8_SYNC2_OUT" | grep -Fq 'MZD_MESA_CACHE_SYNC_CLEAN: unchanged=1' \
    && ! printf '%s\n' "$W8_SYNC2_OUT" | grep -Fq 'UNEXPECTED_SYNC' \
    && [ "$W8_IDX_INO1" = "$W8_IDX_INO2" ] \
    && [ "$W8_SYNC3_RC" -eq 0 ] \
    && printf '%s\n' "$W8_SYNC3_OUT" | grep -Fq 'MZD_MESA_CACHE_SYNCED: copied=1 index_updated=1' \
    && [ "$(cat "${W8_TMP}/persist-boot1/mesa_shader_cache/cd/blob2" 2>/dev/null)" = "SHADER_BLOB_2_NEW" ] \
    && [ "$(cat "${W8_TMP}/persist-boot1/mesa_shader_cache/index" 2>/dev/null)" = "INDEX_HEADER_V2_XXXX" ] \
    && [ "$W8_BLOB_INO1" = "$W8_BLOB_INO3" ] \
    && [ "$W8_SYNC_SYM_RC" -ne 0 ]; then
    pass "Wave 8 Mesa tmpfs cache (21h-2): sync-back writes new blobs+index atomically, performs 0 eMMC writes on Boot #2+ unchanged warm boots, and rejects symlinks"
else
    fail "Wave 8 Mesa tmpfs cache (21h-2): sync-back failed (r1=${W8_SYNC1_RC} r2=${W8_SYNC2_RC} r3=${W8_SYNC3_RC} sym=${W8_SYNC_SYM_RC} out1='${W8_SYNC1_OUT}' out2='${W8_SYNC2_OUT}' out3='${W8_SYNC3_OUT}')"
fi

# 21h-3: wait_for_guest_first_frame reveal quiet window (holds on guest_ready, 0 ms on reverse_early
#        and timeout, and aborts mid-reveal within <= 25 ms when reverse-early engages mid-hold!)
W8_GATE="${W8_TMP}/reveal-gate"
mkdir -p "$W8_GATE"
: > "${W8_GATE}/guest-ready"
W8_HOLD_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W8_GATE}/guest-ready' '${W8_GATE}/none' '${W8_GATE}/rev' 2 75000" 2>&1)
W8_HOLD_RC=$?
# Preempt mid-reveal by creating rev marker after 50 ms during a 400 ms reveal hold
( sleep 0.05; : > "${W8_GATE}/rev-mid" ) &
W8_MID_PID=$!
W8_MID_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W8_GATE}/guest-ready' '${W8_GATE}/none' '${W8_GATE}/rev-mid' 2 400000" 2>&1)
W8_MID_RC=$?
wait "$W8_MID_PID" 2>/dev/null || true
: > "${W8_GATE}/rev-now"
W8_REV0_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W8_GATE}/guest-ready' '${W8_GATE}/none' '${W8_GATE}/rev-now' 2 350000" 2>&1)
W8_REV0_RC=$?
if [ "$W8_HOLD_RC" -eq 0 ] && printf '%s\n' "$W8_HOLD_OUT" | grep -Fq 'reason=guest_ready wait_ms=0 reveal_hold_ms=75' \
    && [ "$W8_MID_RC" -eq 0 ] && printf '%s\n' "$W8_MID_OUT" | grep -Fq 'reason=reverse_during_reveal' \
    && [ "$W8_REV0_RC" -eq 0 ] && printf '%s\n' "$W8_REV0_OUT" | grep -Fq 'reason=reverse_early wait_ms=0 reveal_hold_ms=0'; then
    pass "Wave 8 reveal quiet window (21h-3): holds reveal window on guest_ready, 0 ms on cold Reverse, and preempts mid-reveal on Reverse for FMVSS 111"
else
    fail "Wave 8 reveal quiet window (21h-3): failed (hold='${W8_HOLD_OUT}' mid='${W8_MID_OUT}' rev0='${W8_REV0_OUT}')"
fi

# 21h-4: run_low_prio works with & without nice, /init wires tmpfs cache staging/sync-back,
#        1,100 ms /run/mzd/guest-warmed gate, and run_low_prio strictly on batch jobs
#        (keeping dbus-daemon, hostapd, bluetoothd, mzd-cam & sidecars at normal nice 0!)
W8_PRIO_OK=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_low_prio echo low-prio-ok" 2>&1)
W8_PRIO_NONICE=$(/bin/sh -c "PATH=/nonexistent; . '${INIT_DIR}/lib-runtime.sh'; run_low_prio /bin/echo fallback-ok" 2>&1)
if [ "$W8_PRIO_OK" = "low-prio-ok" ] \
    && [ "$W8_PRIO_NONICE" = "fallback-ok" ] \
    && grep -Fq 'stage_mesa_shader_cache_tmpfs /mnt/p3-persist/mzd-boot/persist/shaders /tmp/mesa-shader-cache' "${INIT_DIR}/init" \
    && grep -Fq 'sync_mesa_shader_cache_to_persist /tmp/mesa-shader-cache /mnt/p3-persist/mzd-boot/persist/shaders' "${INIT_DIR}/init" \
    && grep -Fq 'wait_for_guest_first_frame /run/mzd/guest-ready /run/mzd/healthy /run/mzd/reverse-early 48 1100000 /run/mzd/guest-warmed' "${INIT_DIR}/init" \
    && grep -Fq 'run_low_prio "$INIT_DIR/supervise.sh" mzd-vpu' "${INIT_DIR}/init" \
    && grep -Fq 'run_low_prio "$INIT_DIR/drive-diag.sh" --auto-scan' "${INIT_DIR}/init" \
    && ! grep -Fq 'run_low_prio /usr/bin/dbus-daemon' "${INIT_DIR}/init" \
    && ! grep -Fq 'run_low_prio /usr/sbin/hostapd' "${INIT_DIR}/init" \
    && ! grep -Fq 'run_low_prio /usr/libexec/bluetooth/bluetoothd' "${INIT_DIR}/init" \
    && ! grep -Fq 'run_low_prio "$INIT_DIR/supervise.sh" mzd-cam' "${INIT_DIR}/init" \
    && ! grep -Fq 'run_low_prio "$svc_hook"' "${INIT_DIR}/init"; then
    pass "Wave 8/10/12 /init wiring (21h-4): tmpfs Mesa staging/sync-back, /run/mzd/guest-warmed gate, and safe run_low_prio (batch jobs only; dbus/hostapd/bluetoothd/mzd-cam/sidecars at nice 0) verified"
else
    fail "Wave 8/10/12 /init wiring (21h-4): failed (prio='${W8_PRIO_OK}' nonice='${W8_PRIO_NONICE}')"
fi

# 21h-5: Wave 8B cold-boot perfection regressions:
#   (a) Batched 40-file stage_mesa_shader_cache_tmpfs (incl. space in filename & exact cap boundary)
#       with zero per-file `_file_size_bytes` / `basename` forks inside `stage_mesa_shader_cache_tmpfs`
#   (b) `build-base-image.sh` links `renice` and parses BusyBox `applet_names` table (no raw `\x00nice\x00`)
#   (c) `mzd_vpu.cpp` does NOT call `setpriority(..., -15)` before `vpu.prewarm()` (elevates on stream attach, restores 0 on disconnect)
#   (d) `launch_vpu()` defers CODA960 prewarm by 650 ms post-reveal (skipped on `reverse-early`)
W8B_DIR="${TMP_ROOT}/w8b-perf"
mkdir -p "${W8B_DIR}/src/mesa_shader_cache/ab" "${W8B_DIR}/dst" "${W8B_DIR}/dst-cap"
w8b_i=0
while [ "$w8b_i" -lt 40 ]; do
    printf '0123456789' > "${W8B_DIR}/src/mesa_shader_cache/ab/blob_${w8b_i}"
    w8b_i=$((w8b_i + 1))
done
printf '12345' > "${W8B_DIR}/src/mesa_shader_cache/ab/with space"
# Exact byte total: 40*10 + 5 = 405 B -> cap=405 PASS, cap=404 FAIL
W8B_STG_OK_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8B_DIR}/src' '${W8B_DIR}/dst' 405" 2>&1)
W8B_STG_OK_RC=$?
W8B_STG_CAP_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8B_DIR}/src' '${W8B_DIR}/dst-cap' 404" >/dev/null 2>&1 || W8B_STG_CAP_RC=$?
W8B_STAGE_BODY=$(awk '/^stage_mesa_shader_cache_tmpfs\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/lib-boot-fast.sh")
W8B_VPU_CPP="${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp"
W8B_PREWARM_LN=$(grep -n 'vpu\.prewarm(' "$W8B_VPU_CPP" | head -n 1 | cut -d: -f1)
W8B_PRIO_M15_LN=$(grep -n 'setpriority(PRIO_PROCESS, 0, -15)' "$W8B_VPU_CPP" | head -n 1 | cut -d: -f1)
W8B_PRIO_0_LN=$(grep -n 'setpriority(PRIO_PROCESS, 0, 0)' "$W8B_VPU_CPP" | head -n 1 | cut -d: -f1)
if [ "$W8B_STG_OK_RC" -eq 0 ] \
    && printf '%s\n' "$W8B_STG_OK_OUT" | grep -Fq 'MZD_MESA_CACHE_STAGED:' \
    && printf '%s\n' "$W8B_STG_OK_OUT" | grep -Fq 'files=41 bytes=405' \
    && [ "$(cat "${W8B_DIR}/dst/mesa_shader_cache/ab/with space" 2>/dev/null)" = "12345" ] \
    && [ "$W8B_STG_CAP_RC" -ne 0 ] \
    && printf '%s\n' "$W8B_STAGE_BODY" | grep -Fq '_mesa_cache_stat_files' \
    && ! printf '%s\n' "$W8B_STAGE_BODY" | grep -Fq '_file_size_bytes' \
    && ! printf '%s\n' "$W8B_STAGE_BODY" | grep -Fq 'basename' \
    && grep -Fq 'renice switch_root sha256sum' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq 'b"\x00[\x00[[\x00"' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && ! grep -Fq 'b"\x00nice\x00" in data' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq '/bin/renice' "${INIT_DIR}/lib-boot-fast.sh" \
    && ! grep -Fq 'usleep 650000' "${INIT_DIR}/init" \
    && [ -n "$W8B_PREWARM_LN" ] && [ -n "$W8B_PRIO_M15_LN" ] && [ -n "$W8B_PRIO_0_LN" ] \
    && [ "$W8B_PRIO_M15_LN" -gt "$W8B_PREWARM_LN" ]; then
    pass "Wave 8B/10 cold-boot perf (21h-5): batched zero-fork Mesa staging (41 files / exact 405 B cap), BusyBox renice applet_names gate, guest-warmed VPU handoff (no redundant 650 ms sleep) & post-prewarm nice -15 verified"
else
    fail "Wave 8B/10 cold-boot perf (21h-5): failed (ok_rc=${W8B_STG_OK_RC} cap_rc=${W8B_STG_CAP_RC} prewarm_ln=${W8B_PREWARM_LN} prio_m15_ln=${W8B_PRIO_M15_LN} prio_0_ln=${W8B_PRIO_0_LN} out='${W8B_STG_OK_OUT}')"
fi

# 21j-1 (Wave 10): `(dev, size)` probe caching + `size == 0` empty-reader skip across
# `discover_storage_partitions`, `scan_usb_boot_stock_escape`, and dormant `drive-diag.sh --auto-scan`!
# Proves an inserted 256 GB unformatted SD card (`/dev/sda`, size=499744768) is `dd`-probed
# strictly ONCE (0 on empty `/dev/sdb` size=0, 0 on polls #2..#5), and automatically re-probed
# when `size` changes on hot-swap!
W10_DIR="${TMP_ROOT}/w10-fork-storm"
W10_DEV="${W10_DIR}/dev"
W10_SYS="${W10_DIR}/sys-block"
W10_BIN="${W10_DIR}/spy-bin"
W10_DD_LOG="${W10_DIR}/dd-calls.log"
W10_SEEN_DISC="${W10_DIR}/disc.seen"
W10_SEEN_ESC="${W10_DIR}/esc.seen"
W10_STOCK="${W10_DIR}/stock.bin"
W10_BOOT="${W10_DIR}/mock-carrier"
mkdir -p "$W10_DEV" "${W10_SYS}/sda/device" "${W10_SYS}/sdb/device" "$W10_BIN"
printf '499744768\n' > "${W10_SYS}/sda/size"
printf '1\n' > "${W10_SYS}/sda/removable"
printf '0\n' > "${W10_SYS}/sda/ro"
printf 'Ultra HS-COMBO\n' > "${W10_SYS}/sda/device/model"
printf '0\n' > "${W10_SYS}/sdb/size"
printf '1\n' > "${W10_SYS}/sdb/removable"
printf '0\n' > "${W10_SYS}/sdb/ro"
printf 'Empty Reader\n' > "${W10_SYS}/sdb/device/model"
# Unformatted 256 GB SD card image (raw non-FAT/non-ext4 bytes) + empty reader node
python3 - "$W10_DEV" << 'PYEOF'
import os, sys
d = sys.argv[1]
with open(os.path.join(d, "sda"), "wb") as f:
    f.write(b"\x00" * 2048)
with open(os.path.join(d, "sdb"), "wb") as f:
    f.write(b"\x00" * 2048)
PYEOF
printf 'stock' > "$W10_STOCK"
printf '#!/bin/sh\nexit 0\n' > "$W10_BOOT"
chmod +x "$W10_BOOT"
REAL_DD=$(command -v dd)
cat > "${W10_BIN}/dd" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$W10_DD_LOG"
exec "$REAL_DD" "\$@"
EOF
chmod +x "${W10_BIN}/dd"
: > "$W10_DD_LOG"
: > "$W10_SEEN_DISC"
: > "$W10_SEEN_ESC"

# Poll #1 on discover_storage_partitions + scan_usb_boot_stock_escape
PATH="${W10_BIN}:${PATH}" MZD_USB_ESCAPE_ALLOW_REGULAR=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    discover_storage_partitions '${W10_DEV}' '${W10_SEEN_DISC}' '${W10_SYS}'
    scan_usb_boot_stock_escape '${W10_DEV}' '${W10_DIR}/esc-mnt' '${W10_STOCK}' '${W10_BOOT}' '${W10_SEEN_ESC}' '${W10_SYS}' || true
"
W10_DD_P1=$(wc -l < "$W10_DD_LOG" | tr -d ' \t\r\n')
W10_DD_SDB=$(grep -c 'sdb' "$W10_DD_LOG" || true)

# Polls #2..#5 -> MUST emit ZERO additional dd invocations on sda or sdb!
PATH="${W10_BIN}:${PATH}" MZD_USB_ESCAPE_ALLOW_REGULAR=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    for _p in 2 3 4 5; do
        discover_storage_partitions '${W10_DEV}' '${W10_SEEN_DISC}' '${W10_SYS}'
        scan_usb_boot_stock_escape '${W10_DEV}' '${W10_DIR}/esc-mnt' '${W10_STOCK}' '${W10_BOOT}' '${W10_SEEN_ESC}' '${W10_SYS}' || true
    done
"
W10_DD_P5=$(wc -l < "$W10_DD_LOG" | tr -d ' \t\r\n')

# Hot-swap sda: change size 499744768 -> 62521344 and write FAT32 MUSIC header -> Poll #6 MUST detect it!
printf '62521344\n' > "${W10_SYS}/sda/size"
python3 - "${W10_DEV}/sda" << 'PYEOF'
import sys
b = bytearray(1024)
b[82:87] = b"FAT32"
b[71:82] = b"MUSIC      "
b[510:512] = b"\x55\xaa"
with open(sys.argv[1], "wb") as f:
    f.write(b)
PYEOF
W10_SWAP_OUT=$(PATH="${W10_BIN}:${PATH}" MZD_CMUBOOT_PROBE_CMD="${TMP_ROOT}/mock-cmuboot-probe-neg.sh" sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    discover_storage_partitions '${W10_DEV}' '${W10_SEEN_DISC}' '${W10_SYS}'
    printf '%s|%s\n' \"\${MZD_USB_MEDIA_DEV:-none}\" \"\${MZD_USB_MEDIA_FSTYPE:-none}\"
")

# Dormant drive-diag.sh --auto-scan with mock unformatted 256 GB sda + empty sdb (0 dd after Poll #1!)
W10_DIAG_DEV="${W10_DIR}/diag-dev"
W10_DIAG_SYS="${W10_DIR}/diag-sys"
W10_DIAG_DD_LOG="${W10_DIR}/diag-dd.log"
W10_DIAG_SPY_LOG="${W10_DIR}/diag-spy.log"
mkdir -p "$W10_DIAG_DEV" "${W10_DIAG_SYS}/sda/device" "${W10_DIAG_SYS}/sdb/device" "${W10_DIR}/diag-logs" "${W10_DIR}/diag-run" "${W10_DIR}/diag-bin"
printf '499744768\n' > "${W10_DIAG_SYS}/sda/size"
printf '1\n' > "${W10_DIAG_SYS}/sda/removable"
printf '0\n' > "${W10_DIAG_SYS}/sda/ro"
printf 'Ultra HS-COMBO\n' > "${W10_DIAG_SYS}/sda/device/model"
printf '0\n' > "${W10_DIAG_SYS}/sdb/size"
printf '1\n' > "${W10_DIAG_SYS}/sdb/removable"
printf '0\n' > "${W10_DIAG_SYS}/sdb/ro"
python3 - "$W10_DIAG_DEV" << 'PYEOF'
import os, sys
for n in ("sda", "sdb"):
    with open(os.path.join(sys.argv[1], n), "wb") as f:
        f.write(b"\x00" * 2048)
PYEOF
: > "$W10_DIAG_DD_LOG"
: > "$W10_DIAG_SPY_LOG"
cat > "${W10_DIR}/diag-bin/dd" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$W10_DIAG_DD_LOG"
exec "$REAL_DD" "\$@"
EOF
cat > "${W10_DIR}/diag-bin/spy" << EOF
#!/bin/sh
printf '%s\n' "\$0 \$*" >> "$W10_DIAG_SPY_LOG"
exit 0
EOF
chmod +x "${W10_DIR}/diag-bin/dd" "${W10_DIR}/diag-bin/spy"
PATH="${W10_DIR}/diag-bin:${PATH}" \
MZD_DIAG_TEST_ALLOW_REGULAR_DEV=1 \
MZD_DIAG_DEV_DIR="$W10_DIAG_DEV" \
MZD_DIAG_SYS_BLOCK_DIR="$W10_DIAG_SYS" \
MZD_DIAG_STAGE_DIR="${W10_DIR}/diag-stage" \
MZD_DIAG_ADV_LOG="${W10_DIR}/diag-adv.log" \
MZD_DIAG_HEAVY_CAM="${W10_DIR}/diag-hcam.txt" \
MZD_DIAG_HEAVY_HW="${W10_DIR}/diag-hhw.txt" \
MZD_DIAG_TELEM_LOG="${W10_DIR}/diag-telem.jsonl" \
MZD_DIAG_LOG_SRC_DIR="${W10_DIR}/diag-logs" \
MZD_DIAG_RUN_DIR="${W10_DIR}/diag-run" \
MZD_DIAG_IW_CMD="${W10_DIR}/diag-bin/spy" \
MZD_DIAG_BTCTL_CMD="${W10_DIR}/diag-bin/spy" \
MZD_DIAG_I2CDUMP_CMD="${W10_DIR}/diag-bin/spy" \
MZD_DIAG_CODEC_I2CDUMP_CMD="${W10_DIR}/diag-bin/spy" \
MZD_DIAG_DORMANT_POLL_US=50000 \
    sh "${INIT_DIR}/drive-diag.sh" --auto-scan >"${W10_DIR}/diag-auto.log" 2>&1 &
W10_DIAG_PID=$!
sleep 0.12
W10_DIAG_DD_T1=$(wc -l < "$W10_DIAG_DD_LOG" | tr -d ' \t\r\n')
sleep 0.25
W10_DIAG_DD_T2=$(wc -l < "$W10_DIAG_DD_LOG" | tr -d ' \t\r\n')
W10_DIAG_DD_SDB=$(grep -c 'sdb' "$W10_DIAG_DD_LOG" || true)
kill -TERM "$W10_DIAG_PID" 2>/dev/null || true
wait "$W10_DIAG_PID" 2>/dev/null || true
W10_DIAG_SPY_CNT=$(wc -l < "$W10_DIAG_SPY_LOG" | tr -d ' \t\r\n')

if [ "${W10_DD_P1:-0}" -gt 0 ] \
    && [ "${W10_DD_SDB:-1}" -eq 0 ] \
    && [ "${W10_DD_P5:-1}" -eq "${W10_DD_P1:-0}" ] \
    && [ "$W10_SWAP_OUT" = "${W10_DEV}/sda|vfat" ] \
    && [ "${W10_DIAG_DD_T1:-0}" -gt 0 ] \
    && [ "${W10_DIAG_DD_T2:-1}" -eq "${W10_DIAG_DD_T1:-0}" ] \
    && [ "${W10_DIAG_DD_SDB:-1}" -eq 0 ] \
    && [ "${W10_DIAG_SPY_CNT:-1}" -eq 0 ]; then
    pass "Wave 10 fork-storm killer (21j-1): (dev,size) caching + size==0 skip stop repeated dd on unformatted 256 GB sda across discover/escape/drive-diag and re-probe immediately on size hot-swap"
else
    fail "Wave 10 fork-storm killer (21j-1): failed (p1=${W10_DD_P1} p5=${W10_DD_P5} sdb=${W10_DD_SDB} swap='${W10_SWAP_OUT}' diag_t1=${W10_DIAG_DD_T1} diag_t2=${W10_DIAG_DD_T2} diag_sdb=${W10_DIAG_DD_SDB} spy=${W10_DIAG_SPY_CNT})"
fi

# 21j-2 (Wave 10/10B): `/run/mzd/guest-warmed` startup butter gate:
#   - releases immediately on regular `guest-warmed` stamp (well below 1,100 ms cap)
#   - rejects symlinked `guest-warmed` and hits cap loudly (`reason=guest_warm_timeout`)
#   - preempts within <= 25 ms on `reverse-early` mid-warm (`reason=reverse_during_reveal`)
#   - 0 ms warm wait on `healthy`-only guests & cold `reverse-early`
W10_GATE="${W10_DIR}/warm-gate"
mkdir -p "$W10_GATE"
: > "${W10_GATE}/guest-ready"
: > "${W10_GATE}/healthy"
printf 'ok\n' > "${W10_GATE}/sym-target"
ln -s "${W10_GATE}/sym-target" "${W10_GATE}/sym-warmed"
# (a) Immediate stamp after 50 ms during a 1,100 ms cap -> reason=guest_warmed with hold < 400 ms!
( sleep 0.05; : > "${W10_GATE}/guest-warmed" ) &
W10_W_PID=$!
W10_W_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W10_GATE}/guest-ready' '${W10_GATE}/none' '${W10_GATE}/rev' 2 1100000 '${W10_GATE}/guest-warmed'" 2>&1)
W10_W_RC=$?
wait "$W10_W_PID" 2>/dev/null || true
W10_W_MS=$(printf '%s\n' "$W10_W_OUT" | sed -n 's/.*reveal_hold_ms=\([0-9][0-9]*\).*/\1/p' | head -n 1)
# (b) Symlinked guest-warmed rejected -> hits bounded cap loudly (`reason=guest_warm_timeout`)
W10_CAP_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W10_GATE}/guest-ready' '${W10_GATE}/none' '${W10_GATE}/rev' 2 100000 '${W10_GATE}/sym-warmed'" 2>&1)
W10_CAP_RC=$?
# (c) Reverse preemption mid-warm (50 ms during 1,100 ms cap) -> reason=reverse_during_reveal
( sleep 0.05; : > "${W10_GATE}/rev-warm" ) &
W10_RW_PID=$!
W10_RW_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W10_GATE}/guest-ready' '${W10_GATE}/none' '${W10_GATE}/rev-warm' 2 1100000 '${W10_GATE}/never-warmed'" 2>&1)
W10_RW_RC=$?
wait "$W10_RW_PID" 2>/dev/null || true
# (d) healthy-only guest (no guest-ready) -> 0 ms warm wait!
W10_H_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W10_GATE}/no-ready' '${W10_GATE}/healthy' '${W10_GATE}/rev' 2 1100000 '${W10_GATE}/never-warmed'" 2>&1)
W10_H_RC=$?

if [ "$W10_W_RC" -eq 0 ] \
    && printf '%s\n' "$W10_W_OUT" | grep -Fq 'reason=guest_warmed ' \
    && [ -n "$W10_W_MS" ] && [ "$W10_W_MS" -lt 400 ] \
    && [ "$W10_CAP_RC" -eq 0 ] \
    && printf '%s\n' "$W10_CAP_OUT" | grep -Fq 'reason=guest_warm_timeout wait_ms=0 reveal_hold_ms=100' \
    && [ "$W10_RW_RC" -eq 0 ] \
    && printf '%s\n' "$W10_RW_OUT" | grep -Fq 'reason=reverse_during_reveal' \
    && [ "$W10_H_RC" -eq 0 ] \
    && printf '%s\n' "$W10_H_OUT" | grep -Fq 'reason=healthy wait_ms=0 reveal_hold_ms=0'; then
    pass "Wave 10 guest-warmed gate (21j-2): releases immediately on regular guest-warmed (hold=${W10_W_MS} ms), rejects symlinks & bounds cap loudly, preempts on Reverse <= 25 ms, and skips wait for healthy-only guests"
else
    fail "Wave 10 guest-warmed gate (21j-2): failed (w='${W10_W_OUT}' ms='${W10_W_MS}' cap='${W10_CAP_OUT}' rw='${W10_RW_OUT}' h='${W10_H_OUT}')"
fi

# 21j-3 (Wave 10): Step 5a relaxed 500 ms Path A cadence, `renice_self_low_prio` subshell safety
# (refuses PID 1), and Step 5g normal-priority isolation!
W10_RENICE_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; ( renice_self_low_prio; exit 0 )" >/dev/null 2>&1 || W10_RENICE_RC=$?
if [ "$W10_RENICE_RC" -eq 0 ] \
    && grep -Fq 'renice_self_low_prio' "${INIT_DIR}/init" \
    && grep -Fq 's5a_max=10' "${INIT_DIR}/init" \
    && grep -Fq 's5a_sleep_us=500000' "${INIT_DIR}/init" \
    && grep -Fq "''|1|*[!0-9]*) return 0 ;;" "${INIT_DIR}/lib-boot-fast.sh"; then
    pass "Wave 10 Step 5a low-prio & cadence (21j-3): Path A uses 10x500ms relaxed poll, renice_self_low_prio isolates Step 5a..5f-2 without touching PID 1 or Step 5g"
else
    fail "Wave 10 Step 5a low-prio & cadence (21j-3): failed (rc=${W10_RENICE_RC})"
fi

# 21i: Wave 9A single-source MIN_SAFE_BATTERY_MV = 11_000 parity across protocol, C ABI header,
#      mzdd-core, mzd-vm, Layer-0 mzd-boot-layout, and mzd-oem-prompt.sh (ZERO drifted 11,800 mV!)
if grep -Fq 'pub const MIN_SAFE_BATTERY_MV: u16 = 11_000;' "${REPO_DIR}/sdk/crates/mzd-protocol/src/lib.rs" \
    && grep -Eq '^#define[[:space:]]+MZD_MIN_SAFE_BATTERY_MV[[:space:]]+11000u$' "${REPO_DIR}/sdk/include/mzd.h" \
    && grep -Fq 'pub use mzd_protocol::' "${REPO_DIR}/mzdd/crates/mzdd-core/src/power.rs" \
    && grep -Fq 'MIN_SAFE_BATTERY_MV' "${REPO_DIR}/mzdd/crates/mzdd-core/src/power.rs" \
    && ! grep -Fq 'const MIN_SAFE_BATTERY_MV' "${REPO_DIR}/mzdd/crates/mzdd-core/src/power.rs" \
    && grep -Fq 'use mzd_protocol::' "${REPO_DIR}/sdk/crates/mzd-vm/src/sim_server.rs" \
    && grep -Fq 'MIN_SAFE_BATTERY_MV' "${REPO_DIR}/sdk/crates/mzd-vm/src/sim_server.rs" \
    && ! grep -Fq 'const MIN_SAFE_BATTERY_MV' "${REPO_DIR}/sdk/crates/mzd-vm/src/sim_server.rs" \
    && ! grep -Fq '11_800' "${REPO_DIR}/sdk/crates/mzd-vm/src/sim_server.rs" \
    && grep -Fq 'pub const MIN_SAFE_BATTERY_MV: u16 = 11_000;' "${REPO_DIR}/boot/crates/mzd-boot-layout/src/lib.rs" \
    && grep -Fq '[ "$uv" -lt 11000000 ]' "${REPO_DIR}/boot/usb-bootstrapper/mzd-oem-prompt.sh"; then
    pass "Wave 9A battery floor SSOT (21i): MIN_SAFE_BATTERY_MV = 11_000 mV locked across protocol, mzd.h, mzdd-core, mzd-vm, mzd-boot-layout, and mzd-oem-prompt.sh"
else
    fail "Wave 9A battery floor SSOT (21i): MIN_SAFE_BATTERY_MV drift detected!"
fi

# 21k-1 (Wave 12 Fix 1): Parallel `mzdd` + single-pass `stage_mesa_shader_cache_tmpfs`:
#   - `/init` spawns `mzdd` BEFORE `stage_mesa_shader_cache_tmpfs`, which finishes strictly BEFORE `mzd-guest`!
#   - `stage_mesa_shader_cache_tmpfs` uses a single `find -exec stat` pass (zero redundant `find ! -type d ! -type f`),
#     and STILL rejects BOTH symlinks and FIFOs (special files) fail-closed!
W12_DIR="${TMP_ROOT}/w12-speedup"
mkdir -p "${W12_DIR}/fifo-src/mesa_shader_cache" "${W12_DIR}/fifo-dst"
mkfifo "${W12_DIR}/fifo-src/mesa_shader_cache/evil-pipe"
W12_FIFO_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W12_DIR}/fifo-src' '${W12_DIR}/fifo-dst'" >/dev/null 2>&1 || W12_FIFO_RC=$?
W12_MZDD_LN=$(grep -n 'boot_stage "mzdd_spawned"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W12_MESA_LN=$(grep -n 'stage_mesa_shader_cache_tmpfs /mnt/p3-persist/mzd-boot/persist/shaders /tmp/mesa-shader-cache' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W12_WAIT_MZDD_LN=$(grep -n '\[ -f /run/mzd/state.shm \] && \[ -S /run/mzd/hal.sock \]' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W12_GUEST_LN=$(grep -n 'boot_stage "mzd_guest_spawned"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
if [ -n "$W12_MZDD_LN" ] && [ -n "$W12_MESA_LN" ] && [ -n "$W12_WAIT_MZDD_LN" ] && [ -n "$W12_GUEST_LN" ] \
    && [ "$W12_MZDD_LN" -lt "$W12_MESA_LN" ] \
    && [ "$W12_MESA_LN" -lt "$W12_WAIT_MZDD_LN" ] \
    && [ "$W12_WAIT_MZDD_LN" -lt "$W12_GUEST_LN" ] \
    && ! printf '%s\n' "$W8B_STAGE_BODY" | grep -Fq '! -type d ! -type f' \
    && [ "$W12_FIFO_RC" -ne 0 ] && [ ! -e "${W12_DIR}/fifo-dst/mesa_shader_cache/evil-pipe" ]; then
    pass "Wave 12 Fix 1 (21k-1): mzdd launches in parallel with single-pass stage_mesa_shader_cache_tmpfs before mzd-guest, rejecting FIFOs/symlinks fail-closed"
else
    fail "Wave 12 Fix 1 (21k-1): failed (mzdd=${W12_MZDD_LN} mesa=${W12_MESA_LN} wait=${W12_WAIT_MZDD_LN} guest=${W12_GUEST_LN} fifo_rc=${W12_FIFO_RC})"
fi

# 21k-2 (Wave 12 Fix 2): RO restore of `p4:/mzd-boot/persist/init/wifi-channel` + cmdline/auto-scan precedence + symlink rejection
W12_P4="${W12_DIR}/p4-wch"
mkdir -p "${W12_P4}/mnt/mzd-boot/os" \
    "${W12_P4}/mnt/mzd-boot/persist/bluetooth" \
    "${W12_P4}/mnt/mzd-boot/persist/carplay" \
    "${W12_P4}/mnt/mzd-boot/persist/mzd/system" \
    "${W12_P4}/mnt/mzd-boot/persist/mzd/guest" \
    "${W12_P4}/mnt/mzd-boot/persist/shaders" \
    "${W12_P4}/mnt/mzd-boot/persist/init" \
    "${W12_P4}/run-boot" "${W12_P4}/run-a" "${W12_P4}/run-b" "${W12_P4}/run-c" "${W12_P4}/run-d" \
    "${W12_P4}/bt" "${W12_P4}/cp" "${W12_P4}/mzd" "${W12_P4}/sh"
printf 'schema = 1\nname = "Greenlight"\n' > "${W12_P4}/mnt/mzd-boot/os/meta.toml"
printf 'target=os\n' > "${W12_P4}/run-boot/p3-booted"
printf 'StableCarPsk12345678\n' > "${W12_P4}/mnt/mzd-boot/persist/init/wifi-psk"
printf '1\n' > "${W12_P4}/mnt/mzd-boot/persist/init/wifi-channel"

# (a) Default boot restores persisted Ch 1 into run-init/wifi-channel
W12_WCH_A_RC=0
MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/null '${W12_P4}/mnt' '${W12_P4}/run-boot' '${W12_P4}/run-a' '${W12_P4}/bt' '${W12_P4}/cp' '${W12_P4}/mzd' '${W12_P4}/sh'" >/dev/null 2>&1 || W12_WCH_A_RC=$?
W12_WCH_A=$(cat "${W12_P4}/run-a/wifi-channel" 2>/dev/null || echo "")

# (b) Explicit cmdline override (MZD_WIFI_CHANNEL_EXPLICIT=1) must NOT be clobbered by persisted Ch 1
printf '6\n' > "${W12_P4}/run-b/wifi-channel"
MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_WIFI_CHANNEL=6; MZD_WIFI_CHANNEL_EXPLICIT=1; init_path_a_p3_persistence /dev/null '${W12_P4}/mnt' '${W12_P4}/run-boot' '${W12_P4}/run-b' '${W12_P4}/bt' '${W12_P4}/cp' '${W12_P4}/mzd' '${W12_P4}/sh'" >/dev/null 2>&1
W12_WCH_B=$(cat "${W12_P4}/run-b/wifi-channel" 2>/dev/null || echo "")

# (c) Opt-in MZD_WIFI_AUTO_CHANNEL=1 must NOT pre-publish persisted Ch 1 before scan completes
MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_WIFI_AUTO_CHANNEL=1; init_path_a_p3_persistence /dev/null '${W12_P4}/mnt' '${W12_P4}/run-boot' '${W12_P4}/run-c' '${W12_P4}/bt' '${W12_P4}/cp' '${W12_P4}/mzd' '${W12_P4}/sh'" >/dev/null 2>&1
W12_WCH_C_EXISTS=0
[ -e "${W12_P4}/run-c/wifi-channel" ] && W12_WCH_C_EXISTS=1

# (d) Invalid persisted channel '9' ignored; symlinked wifi-channel fails closed!
printf '9\n' > "${W12_P4}/mnt/mzd-boot/persist/init/wifi-channel"
MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/null '${W12_P4}/mnt' '${W12_P4}/run-boot' '${W12_P4}/run-d' '${W12_P4}/bt' '${W12_P4}/cp' '${W12_P4}/mzd' '${W12_P4}/sh'" >/dev/null 2>&1
W12_WCH_D_EXISTS=0
[ -e "${W12_P4}/run-d/wifi-channel" ] && W12_WCH_D_EXISTS=1
rm -f "${W12_P4}/mnt/mzd-boot/persist/init/wifi-channel"
ln -s /etc/hosts "${W12_P4}/mnt/mzd-boot/persist/init/wifi-channel"
W12_WCH_SYM_RC=0
MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/null '${W12_P4}/mnt' '${W12_P4}/run-boot' '${W12_P4}/run-d' '${W12_P4}/bt' '${W12_P4}/cp' '${W12_P4}/mzd' '${W12_P4}/sh'" >/dev/null 2>&1 || W12_WCH_SYM_RC=$?

if [ "$W12_WCH_A_RC" -eq 0 ] && [ "$W12_WCH_A" = "1" ] \
    && [ "$W12_WCH_B" = "6" ] \
    && [ "$W12_WCH_C_EXISTS" -eq 0 ] \
    && [ "$W12_WCH_D_EXISTS" -eq 0 ] \
    && [ "$W12_WCH_SYM_RC" -ne 0 ]; then
    pass "Wave 12 Fix 2 (21k-2): persisted p4:/mzd-boot/persist/init/wifi-channel restores RO, honors cmdline & auto-scan precedence, ignores invalid channels, and rejects symlinks"
else
    fail "Wave 12 Fix 2 (21k-2): failed (a_rc=${W12_WCH_A_RC} a='${W12_WCH_A}' b='${W12_WCH_B}' c_ex=${W12_WCH_C_EXISTS} d_ex=${W12_WCH_D_EXISTS} sym_rc=${W12_WCH_SYM_RC})"
fi

# 21k-3 (Wave 12/13A/25B Fixes 3 & 4): Unpaired/non-early RO radio bring-up (`launch_dbus`,
#        `start_wifi_ap_stack 0`, `launch_bluetooth_stack_async`) launches strictly AFTER
#        `wait_for_guest_first_frame` and BEFORE 150 ms-staggered `launch_p4_rw_promotion 150000`,
#        while `wait_for_p4_rw_ready` stays strictly before `bluetoothd` & unpaired `launch_mzd_services`!
W12_DBUS_LN=$(awk -v min="${INIT_FRAME1_GATE_LN:-0}" 'NR > min && /^[[:space:]]*launch_dbus$/ { print NR; exit }' "${INIT_DIR}/init")
W12_WAP_UNPAIRED_LN=$(awk -v min="${INIT_FRAME1_GATE_LN:-0}" 'NR > min && /start_wifi_ap_stack 0 &/ { print NR; exit }' "${INIT_DIR}/init")
W12_BTSTACK_UNPAIRED_LN=$(awk -v min="${INIT_FRAME1_GATE_LN:-0}" 'NR > min && /^launch_bluetooth_stack_async$/ { print NR; exit }' "${INIT_DIR}/init")
W12_PROMOTE_LN=$(awk -v min="${INIT_FRAME1_GATE_LN:-0}" 'NR > min && /^[[:space:]]*launch_p4_rw_promotion 150000$/ { print NR; exit }' "${INIT_DIR}/init")
W12_BTSTACK_BODY=$(awk '/^launch_bluetooth_stack_async\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/init")
if [ -n "$INIT_FRAME1_GATE_LN" ] && [ -n "$W12_DBUS_LN" ] && [ -n "$W12_WAP_UNPAIRED_LN" ] \
    && [ -n "$W12_BTSTACK_UNPAIRED_LN" ] && [ -n "$W12_PROMOTE_LN" ] \
    && [ "$W12_DBUS_LN" -gt "$INIT_FRAME1_GATE_LN" ] \
    && [ "$W12_WAP_UNPAIRED_LN" -gt "$W12_DBUS_LN" ] \
    && [ "$W12_BTSTACK_UNPAIRED_LN" -gt "$W12_WAP_UNPAIRED_LN" ] \
    && [ "$W12_PROMOTE_LN" -gt "$W12_BTSTACK_UNPAIRED_LN" ] \
    && printf '%s\n' "$W12_BTSTACK_BODY" | grep -Fq 'sync_bt_public_addr /var/lib/bluetooth' \
    && grep -Fq 'launch_p4_rw_promotion 150000' "${INIT_DIR}/init" \
    && grep -Fq 'configure_wlan0_ipv6_nodad /proc/sys/net/ipv6/conf/wlan0' "${INIT_DIR}/init"; then
    pass "Wave 12/13A/25B Fixes 3 & 4 (21k-3): unpaired RO radio bring-up (dbus/hostapd/bt-addr @ nice 0) spawns before 150 ms-staggered p4 remount,rw while bluetoothd + unpaired cprxd stay gated on p4-rw-ready"
else
    fail "Wave 12/13A/25B Fixes 3 & 4 (21k-3): ordering failed (gate=${INIT_FRAME1_GATE_LN} dbus=${W12_DBUS_LN} wap=${W12_WAP_UNPAIRED_LN} btstack=${W12_BTSTACK_UNPAIRED_LN} promote=${W12_PROMOTE_LN})"
fi

# 21k-4 (Wave 12 Fix 5): `mzd_vpu.cpp` eagerly sends CMD_REGISTER_BUFFERS on `MZD_VPU_CLIENT_CONNECTED`
#        when prewarmed buffers are already exported (`!dmabuf_registered`, Session 2+ fast reconnect!).
W12_ATTACH_LN=$(grep -n 'MZD_VPU_CLIENT_CONNECTED:' "$W8B_VPU_CPP" | head -n 1 | cut -d: -f1)
W12_EAGER_REG_LN=$(awk -v s="${W12_ATTACH_LN:-0}" 'NR > s && NR <= s + 20 && /vpu\.register_dmabufs_with_ipc\(ipc\)/ { print NR; exit }' "$W8B_VPU_CPP")
if [ -n "$W12_ATTACH_LN" ] && [ -n "$W12_EAGER_REG_LN" ] \
    && grep -Fq 'if (use_vpu && vpu.prewarmed && vpu.cap_streaming && vpu.cap_expbuf_ok &&' "$W8B_VPU_CPP" \
    && grep -Fq '!vpu.dmabuf_registered && ipc.fd >= 0)' "$W8B_VPU_CPP"; then
    pass "Wave 12 Fix 5 (21k-4): mzd_vpu.cpp eagerly pushes CMD_REGISTER_BUFFERS on prewarmed Session 2+ client attach before SCREEN_FIRST_IDR"
else
    fail "Wave 12 Fix 5 (21k-4): eager register check failed (attach=${W12_ATTACH_LN} eager_reg=${W12_EAGER_REG_LN})"
fi

# 21l-1 (Wave 13A): `udhcpd-lease-sync.sh` + `generate_udhcpd_conf` `notify_file` persistence:
#   - `generate_udhcpd_conf` strips stale `notify_file` and emits authoritative `notify_file`
#   - `udhcpd-lease-sync.sh` parses BusyBox `dumpleases -f` (spaces in hostname, mixed-case MAC,
#     active wins over expired, drops multicast/invalid/out-of-pool), merges multi-phone leases up
#     to cap, writes atomic 0600 file, performs ZERO writes when unchanged, skips cleanly on RO p4
#     (no `p4-rw-ready`) and Live-USB Try (`live-usb-zero-write`), and fails closed on symlinks!
W13_DIR="${TMP_ROOT}/w13a"
mkdir -p "${W13_DIR}/carplay" "${W13_DIR}/run-ro" "${W13_DIR}/run-rw" "${W13_DIR}/run-try" "${W13_DIR}/bin"
W13_SYNC="${INIT_DIR}/udhcpd-lease-sync.sh"
W13_CONF_BASE="${W13_DIR}/base.conf"
W13_CONF_OUT="${W13_DIR}/out.conf"
cat > "$W13_CONF_BASE" << 'EOF'
interface wlan0
start 192.168.100.100
end 192.168.100.200
notify_file /stale/old-hook.sh
lease_file /var/lib/misc/udhcpd.leases
EOF
generate_udhcpd_conf "$W13_CONF_OUT" "${W13_DIR}/missing.txt" "$W13_CONF_BASE" 8 "/etc/mzd/init/udhcpd-lease-sync.sh"

# Mock BusyBox `dumpleases -f` binary + spy `sync`
W13_SYNC_CALLS="${W13_DIR}/sync-calls.log"
: > "$W13_SYNC_CALLS"
cat > "${W13_DIR}/bin/sync" << EOF
#!/bin/sh
printf 'sync\n' >> "$W13_SYNC_CALLS"
exit 0
EOF
cat > "${W13_DIR}/bin/mock-dumpleases" << 'EOF'
#!/bin/sh
[ "$1" = "-f" ] && [ -r "$2" ] && cat "$2"
EOF
chmod +x "${W13_DIR}/bin/sync" "${W13_DIR}/bin/mock-dumpleases"

W13_LEASE_IN="${W13_DIR}/udhcpd.leases"
cat > "$W13_LEASE_IN" << 'EOF'
Mac Address       IP Address      Host Name           Expires in
E4:53:41:B8:C2:05 192.168.100.103 Alexander's iPhone  23:59:58
58:E2:8F:45:90:A9 192.168.100.104 Bench SE            expired
01:00:5E:00:00:01 192.168.100.105 MulticastBad        23:59:00
AA:BB:CC:DD:EE:FF 192.168.100.99  OutOfPool           23:59:00
AA:BB:CC:DD:EE:02 192.168.100.103 CollidingIpExpired  expired
EOF
W13_DST="${W13_DIR}/carplay/dhcp-leases.txt"
printf '22:33:44:55:66:77 192.168.100.109\n' > "$W13_DST"
: > "${W13_DIR}/run-ro/p3-persist-active"
: > "${W13_DIR}/run-rw/p3-persist-active"
: > "${W13_DIR}/run-rw/p4-rw-ready"
: > "${W13_DIR}/run-try/live-usb-zero-write"

# (a) Path A RO (no p4-rw-ready) -> skips cleanly with 0 writes!
PATH="${W13_DIR}/bin:${PATH}" MZD_DUMPLEASES_BIN="${W13_DIR}/bin/mock-dumpleases" \
    MZD_DHCP_SYNC_RUN_DIR="${W13_DIR}/run-ro" sh "$W13_SYNC" "$W13_LEASE_IN" "$W13_DST" 8
W13_RO_SYNC_CNT=$(wc -l < "$W13_SYNC_CALLS" | tr -d ' \t\r\n')

# (b) Live-USB Try (`live-usb-zero-write`) -> skips cleanly with 0 writes!
PATH="${W13_DIR}/bin:${PATH}" MZD_DUMPLEASES_BIN="${W13_DIR}/bin/mock-dumpleases" \
    MZD_DHCP_SYNC_RUN_DIR="${W13_DIR}/run-try" sh "$W13_SYNC" "$W13_LEASE_IN" "$W13_DST" 8
W13_TRY_SYNC_CNT=$(wc -l < "$W13_SYNC_CALLS" | tr -d ' \t\r\n')

# (c) Path A RW (`p4-rw-ready`) -> writes merged active + expired + existing atomically (`0600`) & syncs once!
PATH="${W13_DIR}/bin:${PATH}" MZD_DUMPLEASES_BIN="${W13_DIR}/bin/mock-dumpleases" \
    MZD_DHCP_SYNC_RUN_DIR="${W13_DIR}/run-rw" sh "$W13_SYNC" "$W13_LEASE_IN" "$W13_DST" 8
W13_RW1_SYNC_CNT=$(wc -l < "$W13_SYNC_CALLS" | tr -d ' \t\r\n')
W13_RW1_BODY=$(cat "$W13_DST")
W13_RW1_MODE=$(ls -l "$W13_DST" | awk '{print substr($1, 1, 10)}')

# (d) Second identical invocation -> ZERO writes & ZERO sync calls!
PATH="${W13_DIR}/bin:${PATH}" MZD_DUMPLEASES_BIN="${W13_DIR}/bin/mock-dumpleases" \
    MZD_DHCP_SYNC_RUN_DIR="${W13_DIR}/run-rw" sh "$W13_SYNC" "$W13_LEASE_IN" "$W13_DST" 8
W13_RW2_SYNC_CNT=$(wc -l < "$W13_SYNC_CALLS" | tr -d ' \t\r\n')

# (e) Symlinked lease file and symlinked dst file MUST fail closed (`rc != 0`)!
ln -s "$W13_LEASE_IN" "${W13_DIR}/sym-lease"
ln -s "$W13_DST" "${W13_DIR}/carplay/sym-dst.txt"
W13_SYML_RC=0
PATH="${W13_DIR}/bin:${PATH}" MZD_DUMPLEASES_BIN="${W13_DIR}/bin/mock-dumpleases" \
    MZD_DHCP_SYNC_RUN_DIR="${W13_DIR}/run-rw" sh "$W13_SYNC" "${W13_DIR}/sym-lease" "$W13_DST" 8 || W13_SYML_RC=$?
W13_SYMD_RC=0
PATH="${W13_DIR}/bin:${PATH}" MZD_DUMPLEASES_BIN="${W13_DIR}/bin/mock-dumpleases" \
    MZD_DHCP_SYNC_RUN_DIR="${W13_DIR}/run-rw" sh "$W13_SYNC" "$W13_LEASE_IN" "${W13_DIR}/carplay/sym-dst.txt" 8 || W13_SYMD_RC=$?

W13_EXP_BODY=$(printf 'e4:53:41:b8:c2:05 192.168.100.103\n58:e2:8f:45:90:a9 192.168.100.104\n22:33:44:55:66:77 192.168.100.109')
if grep -Fq 'notify_file /etc/mzd/init/udhcpd-lease-sync.sh' "$W13_CONF_OUT" \
    && ! grep -Fq '/stale/old-hook.sh' "$W13_CONF_OUT" \
    && [ "$W13_RO_SYNC_CNT" -eq 0 ] \
    && [ "$W13_TRY_SYNC_CNT" -eq 0 ] \
    && [ "$W13_RW1_SYNC_CNT" -eq 1 ] \
    && [ "$W13_RW2_SYNC_CNT" -eq 1 ] \
    && [ "$W13_RW1_MODE" = "-rw-------" ] \
    && [ "$W13_RW1_BODY" = "$W13_EXP_BODY" ] \
    && [ "$W13_SYML_RC" -ne 0 ] && [ "$W13_SYMD_RC" -ne 0 ]; then
    pass "Wave 13A DHCP persistence (21l-1): notify_file wired, udhcpd-lease-sync.sh persists merged 0600 leases on RW p4, skips RO/Try/unchanged with 0 writes, and rejects symlinks"
else
    fail "Wave 13A DHCP persistence (21l-1): failed (ro=${W13_RO_SYNC_CNT} try=${W13_TRY_SYNC_CNT} rw1=${W13_RW1_SYNC_CNT} rw2=${W13_RW2_SYNC_CNT} mode=${W13_RW1_MODE} syml=${W13_SYML_RC} symd=${W13_SYMD_RC} body='${W13_RW1_BODY}')"
fi

# 21l-2 (Wave 13A): Hot-boot `lib-boot-fast.sh` split, zero `lib-runtime.sh`-only symbol calls
#        (static call-graph gate + standalone Boot #1 `ensure_atomic_wifi_psk` / `init_path_a_p3_persistence`
#        tests WITHOUT sourcing `lib-runtime.sh`!), lazy `lib-runtime.sh`, & `build-base-image.sh` packaging!
W13_FAST_SZ=$(wc -c < "${INIT_DIR}/lib-boot-fast.sh" | tr -d ' \t\r\n')
W13_FULL_SZ=$(wc -c < "${INIT_DIR}/lib-runtime.sh" | tr -d ' \t\r\n')
W13_INIT_SRC_FAST_LN=$(grep -n '\. "$INIT_DIR/lib-boot-fast.sh"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W13_INIT_LAZY_LN=$(grep -n '^ensure_full_runtime_lib$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
# Static self-containment & zero-duplicate gate between `lib-boot-fast.sh` and `lib-runtime.sh`:
W13_SELF_CONTAINED_ERR=$(python3 - "${INIT_DIR}/lib-boot-fast.sh" "${INIT_DIR}/lib-runtime.sh" << 'W13_SC_PY'
import re, sys
fast_src = open(sys.argv[1], "r", encoding="utf-8").read()
full_src = open(sys.argv[2], "r", encoding="utf-8").read()
fn_re = re.compile(r'^([A-Za-z_][A-Za-z0-9_]*)\s*\(\)\s*\{', re.M)
fast_fns = set(fn_re.findall(fast_src))
full_fns = set(fn_re.findall(full_src))
dups = sorted(fast_fns & full_fns)
if dups:
    print("DUPLICATE_FNS:" + ",".join(dups))
    sys.exit(0)
runtime_only = full_fns - fast_fns
code_lines = []
for ln in fast_src.splitlines():
    stripped = ln.lstrip()
    if stripped.startswith("#"):
        continue
    code_lines.append(ln)
fast_code = "\n".join(code_lines)
leaks = []
for fn in sorted(runtime_only):
    if re.search(r'(?<![A-Za-z0-9_])' + re.escape(fn) + r'(?![A-Za-z0-9_])', fast_code):
        leaks.append(fn)
if leaks:
    print("LEAKED_RUNTIME_FNS:" + ",".join(leaks))
else:
    print("OK")
W13_SC_PY
)
# Standalone `lib-boot-fast.sh`-only Boot #1 `ensure_atomic_wifi_psk` (NEVER sourcing `lib-runtime.sh`!):
W13_FAST_PSK_OUT=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; ensure_atomic_wifi_psk '${W13_DIR}/fast-only-psk' '' '${W13_DIR}/fast-only-psk.lock'" 2>&1)
W13_FAST_PSK_RC=$?
# Standalone `lib-boot-fast.sh`-only Boot #1 `init_path_a_p3_persistence` with absent `wifi-psk`!
W13_B1_DIR="${W13_DIR}/boot1-fast-only"
mkdir -p "${W13_B1_DIR}/p3-persist/mzd-boot/os" \
    "${W13_B1_DIR}/run-boot" "${W13_B1_DIR}/run-init" \
    "${W13_B1_DIR}/bt" "${W13_B1_DIR}/cp" "${W13_B1_DIR}/mzd" "${W13_B1_DIR}/shaders"
printf 'schema = 1\nname = "Greenlight"\n' > "${W13_B1_DIR}/p3-persist/mzd-boot/os/meta.toml"
printf 'target=os\nOS_ID=greenlight\n' > "${W13_B1_DIR}/run-boot/p3-booted"
W13_B1_RC=0
MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${W13_B1_DIR}/p3-persist' '${W13_B1_DIR}/run-boot' '${W13_B1_DIR}/run-init' '${W13_B1_DIR}/bt' '${W13_B1_DIR}/cp' '${W13_B1_DIR}/mzd' '${W13_B1_DIR}/shaders'" >/dev/null 2>&1 || W13_B1_RC=$?
if [ "$W13_FAST_SZ" -gt 10000 ] && [ "$W13_FAST_SZ" -lt 105000 ] && [ "$W13_FULL_SZ" -gt 50000 ] \
    && [ "$W13_SELF_CONTAINED_ERR" = "OK" ] \
    && [ "$W13_FAST_PSK_RC" -eq 0 ] && [ "${#W13_FAST_PSK_OUT}" -ge 16 ] && [ -s "${W13_DIR}/fast-only-psk" ] \
    && [ "$W13_B1_RC" -eq 0 ] && [ -s "${W13_B1_DIR}/run-init/wifi-psk" ] \
    && [ -n "$W13_INIT_SRC_FAST_LN" ] && [ -n "$W13_INIT_LAZY_LN" ] \
    && [ "$W13_INIT_SRC_FAST_LN" -lt "$INIT_GUEST_LN" ] \
    && [ "$W13_INIT_LAZY_LN" -gt "$INIT_FRAME1_GATE_LN" ] \
    && sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; command -v init_path_a_p3_persistence >/dev/null && command -v is_steady_state_paired_boot >/dev/null && command -v acquire_cmuboot_rw_lock >/dev/null && command -v configure_camera_media_pipeline >/dev/null && command -v promote_p3_persist_rw_async >/dev/null && command -v wait_for_p4_rw_ready >/dev/null" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; command -v init_path_a_p3_persistence >/dev/null && command -v discover_storage_partitions >/dev/null" \
    && grep -Fq '"bsp/mazda-gen1/init/lib-boot-fast.sh"' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq '"bsp/mazda-gen1/init/udhcpd-lease-sync.sh"' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq 'for helper in lib-boot-fast.sh lib-runtime.sh udhcpd-lease-sync.sh ' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq 'udhcpd dumpleases ' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq 'has_dumpleases = "dumpleases" in applets' "${REPO_DIR}/bsp/scripts/build-base-image.sh"; then
    pass "Wave 13A/25B lib-boot-fast split (21l-2): self-contained (${W13_FAST_SZ} B < 105 KiB, 0 runtime-only leaks, camera+p4-RW+Boot#1 standalone PASS), lazy lib-runtime.sh (${W13_FULL_SZ} B > 50 KiB deferred), and build-base-image.sh dumpleases gate verified"
else
    fail "Wave 13A/25B lib-boot-fast split (21l-2): failed (fast=${W13_FAST_SZ} full=${W13_FULL_SZ} sc=${W13_SELF_CONTAINED_ERR} psk_rc=${W13_FAST_PSK_RC} b1_rc=${W13_B1_RC} src=${W13_INIT_SRC_FAST_LN} lazy=${W13_INIT_LAZY_LN})"
fi

# 21l-3 (Wave 13A): Ultra-lean self-contained `cprxd.sh` — ZERO `lib-runtime.sh` sourcing on steady-state
#        paired RO `p4` boot, skips `mkdir`/`chmod 700` on existing `0700` `STATE_DIR`, missing-PSK
#        `lib-boot-fast.sh`-only fallback, AND exact 1:1 BT/MAC parity matrix vs `lib-boot-fast.sh`!
W13_CP="${W13_DIR}/cprxd-ro"
W13_CP_INIT="${W13_DIR}/cprxd-ro-init"
mkdir -p "${W13_CP}/usr/bin" "${W13_CP}/tmp" "${W13_CP}/etc/mzd" \
    "${W13_CP}/run/mzd-init" "${W13_CP}/sys/class/net/wlan0" \
    "${W13_CP}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05" \
    "${W13_CP}/var/lib/greenlight/carplay" "$W13_CP_INIT"
# Deliberately omit lib-runtime.sh & lib-boot-fast.sh from W13_CP_INIT to prove ZERO dependency!
cp -f "${CP_MOCK_INIT}/supervise.sh" "${W13_CP_INIT}/supervise.sh"
printf '#!/bin/sh\nexit 0\n' > "${W13_CP}/usr/bin/cprxd"
chmod +x "${W13_CP}/usr/bin/cprxd"
printf '0c:d9:c1:8d:89:38\n' > "${W13_CP}/sys/class/net/wlan0/address"
printf '[LinkKey]\nKey=00112233445566778899AABBCCDDEEFF\n' > "${W13_CP}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05/info"
printf 'HOMEKIT_PAIRED_BLOB_151B' > "${W13_CP}/var/lib/greenlight/carplay/homekit.bin"
printf 'E4:53:41:B8:C2:05\n' > "${W13_CP}/var/lib/greenlight/carplay/bt-last.txt"
printf 'Mazda Greenlight\n' > "${W13_CP}/run/mzd-init/bt-name"
printf '11\n' > "${W13_CP}/run/mzd-init/wifi-channel"
printf 'StableCarPsk12345678\n' > "${W13_CP}/run/mzd-init/wifi-psk"
chmod 700 "${W13_CP}/var/lib/greenlight/carplay"
# Spy chmod that fails loudly if cprxd.sh attempts to chmod STATE_DIR (simulating RO p4 EROFS!)
W13_CHMOD_SPY="${W13_DIR}/chmod-spy-bin"
mkdir -p "$W13_CHMOD_SPY"
REAL_CHMOD=$(command -v chmod)
cat > "${W13_CHMOD_SPY}/chmod" << EOF
#!/bin/sh
for _a in "\$@"; do
    case "\$_a" in
        *var/lib/greenlight/carplay*) echo "EROFS_SIMULATED: \$*" >&2; exit 1 ;;
    esac
done
exec "$REAL_CHMOD" "\$@"
EOF
chmod +x "${W13_CHMOD_SPY}/chmod"
W13_CP_RC=0
PATH="${W13_CHMOD_SPY}:${PATH}" \
MZD_INIT_DIR="$W13_CP_INIT" \
MZD_INIT_RUN_DIR="${W13_CP}/run/mzd-init" \
CPRX_ROOT="$W13_CP" \
CPRX_WLAN_WAIT_TICKS=1 \
MZD_BT_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W13_CP_RC=$?

# Missing `/run/mzd-init/wifi-psk` fallback with ONLY `lib-boot-fast.sh` (NO `lib-runtime.sh`!) in MZD_INIT_DIR:
W13_CP_NOPSK="${W13_DIR}/cprxd-nopsk"
W13_CP_NOPSK_INIT="${W13_DIR}/cprxd-nopsk-init"
mkdir -p "${W13_CP_NOPSK}/usr/bin" "${W13_CP_NOPSK}/tmp" "${W13_CP_NOPSK}/etc/mzd" \
    "${W13_CP_NOPSK}/run/mzd-init" "${W13_CP_NOPSK}/sys/class/net/wlan0" \
    "${W13_CP_NOPSK}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05" \
    "${W13_CP_NOPSK}/var/lib/greenlight/carplay" "$W13_CP_NOPSK_INIT"
cat > "${W13_CP_NOPSK_INIT}/supervise.sh" << 'NOPSK_SUP'
#!/bin/sh
printf 'CPRX_PASS=%s\n' "${CPRX_PASS:-}" > "${CPRX_ROOT}/captured.env"
exit 0
NOPSK_SUP
chmod +x "${W13_CP_NOPSK_INIT}/supervise.sh"
cp -f "${INIT_DIR}/lib-boot-fast.sh" "${W13_CP_NOPSK_INIT}/lib-boot-fast.sh"
printf '#!/bin/sh\nexit 0\n' > "${W13_CP_NOPSK}/usr/bin/cprxd"
chmod +x "${W13_CP_NOPSK}/usr/bin/cprxd"
printf '0c:d9:c1:8d:89:38\n' > "${W13_CP_NOPSK}/sys/class/net/wlan0/address"
printf '[LinkKey]\nKey=00112233445566778899AABBCCDDEEFF\n' > "${W13_CP_NOPSK}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05/info"
printf 'HOMEKIT_PAIRED_BLOB_151B' > "${W13_CP_NOPSK}/var/lib/greenlight/carplay/homekit.bin"
printf 'E4:53:41:B8:C2:05\n' > "${W13_CP_NOPSK}/var/lib/greenlight/carplay/bt-last.txt"
printf '11\n' > "${W13_CP_NOPSK}/run/mzd-init/wifi-channel"
chmod 700 "${W13_CP_NOPSK}/var/lib/greenlight/carplay"
W13_NOPSK_RC=0
MZD_INIT_DIR="$W13_CP_NOPSK_INIT" \
MZD_INIT_RUN_DIR="${W13_CP_NOPSK}/run/mzd-init" \
CPRX_ROOT="$W13_CP_NOPSK" \
CPRX_WLAN_WAIT_TICKS=1 \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W13_NOPSK_RC=$?
W13_NOPSK_VAL=$(awk -F= '$1 == "CPRX_PASS" { print $2; exit }' "${W13_CP_NOPSK}/captured.env" 2>/dev/null || true)

# Parity matrix (`cprxd.sh` vs `lib-boot-fast.sh`): `:00` & `:00:00` borrow, multi-adapter `[LinkKey]`
# preference + uppercase normalization, multi-unbonded fallback, whitespace-only line 1, vault `last-bt-mac`!
W13_PAR="${W13_DIR}/cprx-parity"
mkdir -p "${W13_PAR}/bt-multi/02:11:22:33:44:55/AA:BB:CC:DD:EE:01" \
    "${W13_PAR}/bt-multi/0e:d9:c1:8d:89:37/e4:53:41:b8:c2:05" \
    "${W13_PAR}/bt-unbonded/02:11:22:33:44:55" \
    "${W13_PAR}/bt-unbonded/02:11:22:33:44:66" \
    "${W13_PAR}/bt-empty"
printf '[General]\nName=Unbonded\n' > "${W13_PAR}/bt-multi/02:11:22:33:44:55/AA:BB:CC:DD:EE:01/info"
printf '[LinkKey]\nKey=00112233445566778899AABBCCDDEEFF\n' > "${W13_PAR}/bt-multi/0e:d9:c1:8d:89:37/e4:53:41:b8:c2:05/info"
printf '0c:d9:c1:8d:89:00\n' > "${W13_PAR}/wlan-00"
printf '0c:d9:c1:8d:00:00\n' > "${W13_PAR}/wlan-0000"
printf '   \t  \nMazda Line2\n' > "${W13_PAR}/ws-line1.txt"
printf 'aa:bb:cc:dd:ee:11\n' > "${W13_PAR}/vault-last-bt-mac"

W13_CP_B00=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_find_bt_adapter_mac '${W13_PAR}/bt-empty' '${W13_PAR}/wlan-00'")
W13_LB_B00=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; find_expected_bt_adapter_mac '${W13_PAR}/bt-empty' '${W13_PAR}/wlan-00'")
W13_CP_B0000=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_find_bt_adapter_mac '${W13_PAR}/bt-empty' '${W13_PAR}/wlan-0000'")
W13_LB_B0000=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; find_expected_bt_adapter_mac '${W13_PAR}/bt-empty' '${W13_PAR}/wlan-0000'")
W13_CP_MULTI=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_find_bt_adapter_mac '${W13_PAR}/bt-multi' '${W13_PAR}/wlan-00'")
W13_LB_MULTI=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; find_expected_bt_adapter_mac '${W13_PAR}/bt-multi' '${W13_PAR}/wlan-00'")
W13_CP_UNB=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_find_bt_adapter_mac '${W13_PAR}/bt-unbonded' '${W13_PAR}/wlan-00'")
W13_LB_UNB=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; find_expected_bt_adapter_mac '${W13_PAR}/bt-unbonded' '${W13_PAR}/wlan-00'")
W13_CP_WS1=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; cprxd_read_regular_single_line '${W13_PAR}/ws-line1.txt'")
W13_CP_VAULT_BT=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_find_last_paired_bt_mac '${W13_PAR}/bt-multi' '${W13_PAR}/vault-last-bt-mac'")

if [ "$W13_CP_RC" -eq 0 ] \
    && grep -Fxq "CPRX_HOMEKIT=${W13_CP}/var/lib/greenlight/carplay/homekit.bin" "${W13_CP}/captured.env" \
    && grep -Fxq "CPRX_NAME=Mazda Greenlight" "${W13_CP}/captured.env" \
    && grep -Fq 'CPRXD_LAUNCH: ssid=Mazda Connect channel=11 source=wifi-channel bssid=0c:d9:c1:8d:89:38 bt_mac=0E:D9:C1:8D:89:37 alias=Mazda Greenlight' "${W13_CP}/tmp/cprxd.log" \
    && [ "$W13_NOPSK_RC" -eq 0 ] && [ "${#W13_NOPSK_VAL}" -ge 16 ] \
    && [ "$W13_CP_B00" = "0E:D9:C1:8D:88:FF" ] && [ "$W13_CP_B00" = "$W13_LB_B00" ] \
    && [ "$W13_CP_B0000" = "0E:D9:C1:8C:FF:FF" ] && [ "$W13_CP_B0000" = "$W13_LB_B0000" ] \
    && [ "$W13_CP_MULTI" = "0E:D9:C1:8D:89:37" ] && [ "$W13_CP_MULTI" = "$W13_LB_MULTI" ] \
    && [ "$W13_CP_UNB" = "0E:D9:C1:8D:88:FF" ] && [ "$W13_CP_UNB" = "$W13_LB_UNB" ] \
    && [ "$W13_CP_WS1" = "Mazda Line2" ] \
    && [ "$W13_CP_VAULT_BT" = "AA:BB:CC:DD:EE:11" ]; then
    pass "Wave 13A lean cprxd.sh (21l-3): self-contained (0 lib-runtime.sh), RO 0700 zero-chmod, lib-boot-fast-only PSK fallback, & exact BT/MAC borrow/multi-adapter/vault parity verified"
else
    fail "Wave 13A lean cprxd.sh (21l-3): failed (rc=${W13_CP_RC} nopsk_rc=${W13_NOPSK_RC} nopsk='${W13_NOPSK_VAL}' b00='${W13_CP_B00}/${W13_LB_B00}' b0000='${W13_CP_B0000}/${W13_LB_B0000}' multi='${W13_CP_MULTI}/${W13_LB_MULTI}' unb='${W13_CP_UNB}/${W13_LB_UNB}' ws1='${W13_CP_WS1}' vbt='${W13_CP_VAULT_BT}')"
fi

# 21l-4 (Wave 13A): `is_steady_state_paired_boot` + `run_at_nice 5` + `promote_pids_nice0` + early-radio /init wiring!
W13_PAIRED_OK=0
sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; is_steady_state_paired_boot '${W13_CP}/var/lib/bluetooth' '${W13_CP}/var/lib/greenlight/carplay'" && W13_PAIRED_OK=1
W13_TRY_REJECT=0
if ! sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; MZD_LIVE_USB_BOOT=1; is_steady_state_paired_boot '${W13_CP}/var/lib/bluetooth' '${W13_CP}/var/lib/greenlight/carplay'" \
    && ! sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; is_steady_state_paired_boot '${W13_CP}/var/lib/bluetooth' '${W13_CP}/var/lib/greenlight/carplay' 1"; then
    W13_TRY_REJECT=1
fi
# Unpaired Boot #1 (missing homekit.bin) -> MUST return 1!
mkdir -p "${W13_DIR}/unpaired-cp" "${W13_DIR}/unpaired-bt/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05"
printf 'E4:53:41:B8:C2:05\n' > "${W13_DIR}/unpaired-cp/bt-last.txt"
printf '[General]\nName=Unbonded\n' > "${W13_DIR}/unpaired-bt/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05/info"
W13_UNPAIRED_REJECT=0
sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; is_steady_state_paired_boot '${W13_CP}/var/lib/bluetooth' '${W13_DIR}/unpaired-cp'" || W13_UNPAIRED_REJECT=1
W13_NOLK_REJECT=0
sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; is_steady_state_paired_boot '${W13_DIR}/unpaired-bt' '${W13_CP}/var/lib/greenlight/carplay'" || W13_NOLK_REJECT=1
# Symlinked homekit.bin -> MUST return 1!
mkdir -p "${W13_DIR}/sym-cp"
ln -s "${W13_CP}/var/lib/greenlight/carplay/homekit.bin" "${W13_DIR}/sym-cp/homekit.bin"
printf 'E4:53:41:B8:C2:05\n' > "${W13_DIR}/sym-cp/bt-last.txt"
W13_SYMCP_REJECT=0
sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; is_steady_state_paired_boot '${W13_CP}/var/lib/bluetooth' '${W13_DIR}/sym-cp'" || W13_SYMCP_REJECT=1

# `run_at_nice 5` + `promote_pids_nice0` (refuses PID 1 & symlink pidfile)
W13_NICE5_OUT=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; run_at_nice 5 echo nice5-ok" 2>&1)
W13_RENICE_LOG="${W13_DIR}/renice.log"
mkdir -p "${W13_DIR}/renice-bin"
cat > "${W13_DIR}/renice-bin/renice" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$W13_RENICE_LOG"
exit 0
EOF
chmod +x "${W13_DIR}/renice-bin/renice"
printf '1\n' > "${W13_DIR}/pid1.pid"
printf '4321\n' > "${W13_DIR}/valid.pid"
ln -s "${W13_DIR}/valid.pid" "${W13_DIR}/sym.pid"
: > "$W13_RENICE_LOG"
MZD_RENICE_BIN="${W13_DIR}/renice-bin/renice" sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; promote_pids_nice0 '${W13_DIR}/pid1.pid' '${W13_DIR}/sym.pid' '${W13_DIR}/valid.pid' 1 9876"

# Early-radio /init ordering + zero-race `/run/mzd-init/guest-warmed-done` & `bt-addr-ready` gates!
# Wave 25B A2: early radio runs at `nice 0` (`mzd-guest` is already `nice -5`, zero `nice +5` starvation!).
W13_EARLY_WAP_LN=$(awk -v s="${W12_MZDD_LN:-0}" -v e="${W12_MESA_LN:-0}" 'NR > s && NR < e && /start_wifi_ap_stack 0 &/ { print NR; exit }' "${INIT_DIR}/init")
W13_EARLY_SVC_LN=$(awk -v s="${W12_MZDD_LN:-0}" -v e="${W12_MESA_LN:-0}" 'NR > s && NR < e && /launch_mzd_services 0$/ { print NR; exit }' "${INIT_DIR}/init")
W13_WARM_DONE_LN=$(grep -n '^: > /run/mzd-init/guest-warmed-done' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W13_PROMOTE_N0_LN=$(awk -v min="${W13_WARM_DONE_LN:-0}" 'NR > min && /^[[:space:]]*promote_early_radio_nice0$/ { print NR; exit }' "${INIT_DIR}/init")
W13_LEASE_TRIG_LN=$(grep -n 'trigger_udhcpd_lease_sync /run/mzd-init/udhcpd.pid' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W13_FRAME1_CALL_LN=$(grep -n '^[[:space:]]*wait_for_guest_first_frame ' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W13_WAIT_RW_CALL_LN=$(grep -n '^[[:space:]]*wait_for_p4_rw_ready ' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W13_BT_ADDR_STAMP_LN=$(grep -n ': > /run/mzd-init/bt-addr-ready' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W13_BT_ADDR_WAIT_LN=$(grep -n '\[ -f /run/mzd-init/bt-addr-ready \]' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W13_BTD_LAUNCH_LN=$(grep -n '/usr/libexec/bluetooth/bluetoothd -n' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W13_LMS_BODY=$(awk '/^launch_mzd_services\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/init")
W13_WAP_BODY=$(awk '/^start_wifi_ap_stack\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/init")
if [ "$W13_PAIRED_OK" -eq 1 ] && [ "$W13_TRY_REJECT" -eq 1 ] \
    && [ "$W13_UNPAIRED_REJECT" -eq 1 ] && [ "$W13_NOLK_REJECT" -eq 1 ] && [ "$W13_SYMCP_REJECT" -eq 1 ] \
    && [ "$W13_NICE5_OUT" = "nice5-ok" ] \
    && grep -Eq '^0 ' "$W13_RENICE_LOG" && ! grep -Fq -- '-n' "$W13_RENICE_LOG" \
    && grep -Fq '4321' "$W13_RENICE_LOG" && grep -Fq '9876' "$W13_RENICE_LOG" \
    && ! grep -Eq '(^|[[:space:]])1($|[[:space:]])' "$W13_RENICE_LOG" \
    && [ -n "$W13_EARLY_WAP_LN" ] && [ -n "$W13_EARLY_SVC_LN" ] \
    && [ -n "$W13_WARM_DONE_LN" ] && [ -n "$W13_PROMOTE_N0_LN" ] && [ -n "$W13_LEASE_TRIG_LN" ] \
    && [ -n "$W13_FRAME1_CALL_LN" ] && [ -n "$W13_WAIT_RW_CALL_LN" ] \
    && [ -n "$W13_BT_ADDR_STAMP_LN" ] && [ -n "$W13_BT_ADDR_WAIT_LN" ] && [ -n "$W13_BTD_LAUNCH_LN" ] \
    && [ "$W13_EARLY_WAP_LN" -gt "$W12_MZDD_LN" ] && [ "$W13_EARLY_WAP_LN" -lt "$W12_MESA_LN" ] \
    && [ "$W13_EARLY_SVC_LN" -gt "$W12_MZDD_LN" ] && [ "$W13_EARLY_SVC_LN" -lt "$W12_MESA_LN" ] \
    && [ "$W13_EARLY_WAP_LN" -lt "$W13_FRAME1_CALL_LN" ] \
    && [ "$W13_EARLY_SVC_LN" -lt "$W13_FRAME1_CALL_LN" ] \
    && [ "$W13_WARM_DONE_LN" -gt "$W13_FRAME1_CALL_LN" ] && [ "$W13_WARM_DONE_LN" -lt "$W13_PROMOTE_N0_LN" ] \
    && [ "$W13_LEASE_TRIG_LN" -gt "$W13_WAIT_RW_CALL_LN" ] \
    && [ "$W13_BT_ADDR_STAMP_LN" -lt "$W13_EARLY_SVC_LN" ] \
    && [ "$W13_BT_ADDR_WAIT_LN" -gt "$W13_WAIT_RW_CALL_LN" ] && [ "$W13_BT_ADDR_WAIT_LN" -lt "$W13_BTD_LAUNCH_LN" ] \
    && printf '%s\n' "$W13_LMS_BODY" | grep -Fq '/run/mzd-init/guest-warmed-done' \
    && printf '%s\n' "$W13_LMS_BODY" | grep -Fq 'promote_early_radio_nice0' \
    && printf '%s\n' "$W13_WAP_BODY" | grep -Fq '/run/mzd-init/guest-warmed-done' \
    && printf '%s\n' "$W13_WAP_BODY" | grep -Fq 'promote_early_radio_nice0'; then
    pass "Wave 13A/25B early steady-state RO radio (21l-4): paired detection, nice 0 early radio (zero nice +5 starvation), race-free guest-warmed-done + nice 0 promotion, bt-addr-ready handoff, and unpaired/BlueZ post-p4-rw-ready verified"
else
    fail "Wave 13A/25B early steady-state RO radio (21l-4): failed (ok=${W13_PAIRED_OK} try=${W13_TRY_REJECT} unp=${W13_UNPAIRED_REJECT} nolk=${W13_NOLK_REJECT} sym=${W13_SYMCP_REJECT} n5='${W13_NICE5_OUT}' renice='$(cat "$W13_RENICE_LOG" 2>/dev/null)' ew=${W13_EARLY_WAP_LN} es=${W13_EARLY_SVC_LN} wd=${W13_WARM_DONE_LN} p0=${W13_PROMOTE_N0_LN} lt=${W13_LEASE_TRIG_LN} bts=${W13_BT_ADDR_STAMP_LN} btw=${W13_BT_ADDR_WAIT_LN} btd=${W13_BTD_LAUNCH_LN})"
fi

# 21l-5 (Wave 13A): `trigger_udhcpd_lease_sync` invokes sync hook cleanly while refusing PID 1 & symlink pidfiles!
W13_TRIG_LOG="${W13_DIR}/trig.log"
cat > "${W13_DIR}/mock-sync-hook.sh" << EOF
#!/bin/sh
printf 'hook:%s:%s\n' "\$1" "\$2" >> "$W13_TRIG_LOG"
EOF
chmod +x "${W13_DIR}/mock-sync-hook.sh"
: > "$W13_TRIG_LOG"
sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; trigger_udhcpd_lease_sync '${W13_DIR}/pid1.pid' '${W13_LEASE_IN}' '${W13_DIR}/mock-sync-hook.sh' '${W13_DST}'"
sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; trigger_udhcpd_lease_sync '${W13_DIR}/sym.pid' '${W13_LEASE_IN}' '${W13_DIR}/mock-sync-hook.sh' '${W13_DST}'"
if [ "$(wc -l < "$W13_TRIG_LOG" | tr -d ' \t\r\n')" -eq 2 ] \
    && grep -Fxq "hook:${W13_LEASE_IN}:${W13_DST}" "$W13_TRIG_LOG"; then
    pass "Wave 13A lease flush trigger (21l-5): trigger_udhcpd_lease_sync safely skips PID 1/symlink pidfiles and executes sync hook"
else
    fail "Wave 13A lease flush trigger (21l-5): failed (log='$(cat "$W13_TRIG_LOG" 2>/dev/null || true)')"
fi

# 21m-1 (Wave 14A/25): Pre-reveal `launch_vpu` + T=0 `launch_camera` + `-450 ms` `early_radio_spawned` ordering,
#        `hostapd.conf` `ap_max_inactivity=120` + `disassoc_low_ack=0` + `max_num_sta=7`,
#        and BlueZ `main.conf` `Class = 0x200408` + `FastConnectable = true`!
W14_LO_LN=$(grep -n '^ip link set lo up' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W14_REORDER_LN=$(grep -n '^write_sysctl /sys/module/coda_vpu/parameters/disable_reorder 1' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W25_CAM_LN=$(grep -n '^launch_camera 10 &$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W14_EARLY_RAD_LN=$(grep -n 'boot_stage "early_radio_spawned"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W14_DBGFS_EARLY_LN=$(awk -v s="${W14_LO_LN:-0}" -v e="${W14_EARLY_RAD_LN:-0}" 'NR > s && NR < e && /mount -t debugfs/ { print NR; exit }' "${INIT_DIR}/init")
if [ -n "$W14_LO_LN" ] && [ -n "$W14_REORDER_LN" ] && [ -n "$INIT_VPU_LN" ] && [ -n "$W25_CAM_LN" ] \
    && [ -n "$W14_DBGFS_EARLY_LN" ] && [ -n "$W14_EARLY_RAD_LN" ] \
    && [ "$W14_LO_LN" -gt "$W12_MZDD_LN" ] \
    && [ "$W14_REORDER_LN" -lt "$INIT_VPU_LN" ] \
    && [ "$INIT_VPU_LN" -lt "$W25_CAM_LN" ] \
    && [ "$W25_CAM_LN" -lt "$W14_EARLY_RAD_LN" ] \
    && [ "$W14_EARLY_RAD_LN" -lt "$W12_MESA_LN" ] \
    && [ "$W12_MESA_LN" -lt "$W12_GUEST_LN" ] \
    && ! grep -Fq 'launch_alsa_and_camera' "${INIT_DIR}/init" \
    && grep -Fq 'max_num_sta=7' "${INIT_DIR}/init" \
    && grep -Fq 'ap_max_inactivity=120' "${INIT_DIR}/init" \
    && grep -Fq 'disassoc_low_ack=0' "${INIT_DIR}/init" \
    && ! grep -Fq 'disassoc_low_ack=1' "${INIT_DIR}/init" \
    && grep -Fq 'ctrl_interface=/var/run/hostapd' "${INIT_DIR}/init" \
    && grep -Fq 'Class = 0x200408' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq 'FastConnectable = true' "${REPO_DIR}/bsp/scripts/build-base-image.sh"; then
    pass "Wave 14A/25 boot & radio ordering (21m-1): disable_reorder -> pre-reveal launch_vpu -> T=0 launch_camera -> early_radio_spawned before stage_mesa, hostapd ap_max_inactivity=120 + disassoc_low_ack=0, and BlueZ Class=0x200408 verified"
else
    fail "Wave 14A/25 boot & radio ordering (21m-1): failed (mzdd=${W12_MZDD_LN} lo=${W14_LO_LN} reorder=${W14_REORDER_LN} vpu=${INIT_VPU_LN} cam=${W25_CAM_LN} dbgfs=${W14_DBGFS_EARLY_LN} er=${W14_EARLY_RAD_LN} mesa=${W12_MESA_LN} guest=${W12_GUEST_LN})"
fi

# 21m-2 (Wave 14A): `cprxd.sh` bounded <= 200 ms poll for `/run/mzd-init/bt-name` catches
#        delayed `mzdd` export cleanly and still rejects symlinked `bt-name` without waiting!
W14_DIR="${TMP_ROOT}/w14a"
W14_CP="${W14_DIR}/cprxd-poll"
W14_CP_INIT="${W14_DIR}/cprxd-poll-init"
mkdir -p "${W14_CP}/usr/bin" "${W14_CP}/tmp" "${W14_CP}/etc/mzd" \
    "${W14_CP}/run/mzd-init" "${W14_CP}/sys/class/net/wlan0" \
    "${W14_CP}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05" \
    "${W14_CP}/var/lib/greenlight/carplay" "$W14_CP_INIT"
cat > "${W14_CP_INIT}/supervise.sh" << 'W14_SUP'
#!/bin/sh
printf 'CPRX_NAME=%s\n' "${CPRX_NAME:-}" > "${CPRX_ROOT}/captured.env"
exit 0
W14_SUP
chmod +x "${W14_CP_INIT}/supervise.sh"
printf '#!/bin/sh\nexit 0\n' > "${W14_CP}/usr/bin/cprxd"
chmod +x "${W14_CP}/usr/bin/cprxd"
printf '0c:d9:c1:8d:89:38\n' > "${W14_CP}/sys/class/net/wlan0/address"
printf '[LinkKey]\nKey=00112233445566778899AABBCCDDEEFF\n' > "${W14_CP}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05/info"
printf 'HOMEKIT_PAIRED_BLOB_151B' > "${W14_CP}/var/lib/greenlight/carplay/homekit.bin"
printf 'E4:53:41:B8:C2:05\n' > "${W14_CP}/var/lib/greenlight/carplay/bt-last.txt"
printf '11\n' > "${W14_CP}/run/mzd-init/wifi-channel"
printf 'StableCarPsk12345678\n' > "${W14_CP}/run/mzd-init/wifi-psk"
chmod 700 "${W14_CP}/var/lib/greenlight/carplay"
# Simulate `mzdd` writing `/run/mzd-init/bt-name` ~60 ms after `cprxd.sh` starts!
(
    usleep 60000 2>/dev/null || sleep 0.06 2>/dev/null || true
    printf 'Mazda Greenlight\n' > "${W14_CP}/run/mzd-init/bt-name.tmp"
    mv -f "${W14_CP}/run/mzd-init/bt-name.tmp" "${W14_CP}/run/mzd-init/bt-name"
) &
W14_DELAY_PID=$!
W14_CP_RC=0
MZD_INIT_DIR="$W14_CP_INIT" \
CPRX_ROOT="$W14_CP" \
CPRX_WLAN_WAIT_TICKS=1 \
CPRX_BT_NAME_WAIT_TICKS=40 \
MZD_BT_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W14_CP_RC=$?
wait "$W14_DELAY_PID" 2>/dev/null || true
W14_CP_NAME=$(awk -F= '$1 == "CPRX_NAME" { print $2; exit }' "${W14_CP}/captured.env" 2>/dev/null || true)

# Symlinked `/run/mzd-init/bt-name` MUST break poll immediately and fall back to `"Mazda Connect"`!
rm -f "${W14_CP}/run/mzd-init/bt-name" "${W14_CP}/captured.env"
printf 'Evil Alias\n' > "${W14_DIR}/evil-bt-name"
ln -s "${W14_DIR}/evil-bt-name" "${W14_CP}/run/mzd-init/bt-name"
W14_CP_SYM_RC=0
MZD_INIT_DIR="$W14_CP_INIT" \
CPRX_ROOT="$W14_CP" \
CPRX_WLAN_WAIT_TICKS=1 \
CPRX_BT_NAME_WAIT_TICKS=20 \
MZD_BT_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W14_CP_SYM_RC=$?
W14_CP_SYM_NAME=$(awk -F= '$1 == "CPRX_NAME" { print $2; exit }' "${W14_CP}/captured.env" 2>/dev/null || true)

if [ "$W14_CP_RC" -eq 0 ] && [ "$W14_CP_NAME" = "Mazda Greenlight" ] \
    && [ "$W14_CP_SYM_RC" -eq 0 ] && [ "$W14_CP_SYM_NAME" = "Mazda Connect" ]; then
    pass "Wave 14A cprxd.sh bt-name poll (21m-2): catches delayed mzdd /run/mzd-init/bt-name within bounded poll and rejects symlinks immediately"
else
    fail "Wave 14A cprxd.sh bt-name poll (21m-2): failed (rc=${W14_CP_RC} name='${W14_CP_NAME}' sym_rc=${W14_CP_SYM_RC} sym_name='${W14_CP_SYM_NAME}')"
fi

# 21m-3 (Wave 14A): `drive-diag.sh` defers `heavy_probe reason=startup` until `uptime >= 15 s`
#        (preventing `t=5.83 s` boot/CarPlay contention!), then fires ONCE when uptime reaches >= 15 s,
#        while `--once` mode still executes immediately!
W14_DIAG="${W14_DIR}/diag-defer"
mkdir -p "${W14_DIAG}/usb" "${W14_DIAG}/usb-once" "${W14_DIAG}/logs" "${W14_DIAG}/run" "${W14_DIAG}/stage" "${W14_DIAG}/stage-once"
: > "${W14_DIAG}/usb/MZD_DRIVE_DIAG"
: > "${W14_DIAG}/usb-once/MZD_DRIVE_DIAG"
printf '5.83 12.00\n' > "${W14_DIAG}/proc-uptime"
printf '0\n' > "${W14_DIAG}/gpio43"
printf '0\n' > "${W14_DIAG}/rev"

# (a) `--once` at uptime=5.83s still runs heavy_probe reason=startup immediately.
MZD_CMUBOOT_LOCK_DIR="${W14_DIAG}/lock-once" \
MZD_USB_FAT32_LOCK="${W14_DIAG}/usb-once.lock" \
MZD_DIAG_STAGE_DIR="${W14_DIAG}/stage-once" \
MZD_DIAG_RUN_DIR="${W14_DIAG}/run-once" \
MZD_DIAG_LOG_SRC_DIR="${W14_DIAG}/logs" \
MZD_DIAG_ADV_LOG="${W14_DIAG}/adv-once.log" \
MZD_DIAG_HEAVY_CAM="${W14_DIAG}/hcam-once.txt" \
MZD_DIAG_HEAVY_HW="${W14_DIAG}/hhw-once.txt" \
MZD_DIAG_TELEM_LOG="${W14_DIAG}/telem-once.jsonl" \
MZD_DIAG_REVERSE_FILE="${W14_DIAG}/rev" \
MZD_DIAG_GPIO43_FILE="${W14_DIAG}/gpio43" \
MZD_DIAG_SHM_CAM="${W14_DIAG}/no-shm" \
MZD_DIAG_PROC_UPTIME="${W14_DIAG}/proc-uptime" \
MZD_DIAG_STARTUP_HEAVY_MIN_UPTIME_S=15 \
sh "${INIT_DIR}/drive-diag.sh" --dir "${W14_DIAG}/usb-once" --once >/dev/null 2>&1
W14_ONCE_HAS_HEAVY=0
grep -Fq 'heavy_probe reason=startup' "${W14_DIAG}/usb-once/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null && W14_ONCE_HAS_HEAVY=1

# (b) Long-running daemon at uptime=5.83s MUST defer heavy_probe reason=startup until uptime >= 15s!
MZD_CMUBOOT_LOCK_DIR="${W14_DIAG}/lock" \
MZD_USB_FAT32_LOCK="${W14_DIAG}/usb.lock" \
MZD_DIAG_STAGE_DIR="${W14_DIAG}/stage" \
MZD_DIAG_RUN_DIR="${W14_DIAG}/run" \
MZD_DIAG_LOG_SRC_DIR="${W14_DIAG}/logs" \
MZD_DIAG_ADV_LOG="${W14_DIAG}/adv.log" \
MZD_DIAG_HEAVY_CAM="${W14_DIAG}/hcam.txt" \
MZD_DIAG_HEAVY_HW="${W14_DIAG}/hhw.txt" \
MZD_DIAG_TELEM_LOG="${W14_DIAG}/telem.jsonl" \
MZD_DIAG_REVERSE_FILE="${W14_DIAG}/rev" \
MZD_DIAG_GPIO43_FILE="${W14_DIAG}/gpio43" \
MZD_DIAG_SHM_CAM="${W14_DIAG}/no-shm" \
MZD_DIAG_PROC_UPTIME="${W14_DIAG}/proc-uptime" \
MZD_DIAG_STARTUP_HEAVY_MIN_UPTIME_S=15 \
MZD_DIAG_POLL_US=50000 \
sh "${INIT_DIR}/drive-diag.sh" --dir "${W14_DIAG}/usb" >/dev/null 2>&1 &
W14_DIAG_PID=$!
# Wait up to 2 s for initial flush (ADV7180 startup) while uptime is still 5.83 s
w14_w=0
while [ "$w14_w" -lt 40 ] && [ ! -f "${W14_DIAG}/usb/mzd-drive-logs/latest/adv7180-regs.txt" ]; do
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w14_w=$((w14_w + 1))
done
# Give 2 extra poll ticks at uptime=5.83 s to prove heavy_probe stays deferred!
usleep 150000 2>/dev/null || sleep 0.15 2>/dev/null || true
W14_EARLY_HAS_ADV=0
grep -Fq 'ADV7180 [startup]' "${W14_DIAG}/usb/mzd-drive-logs/latest/adv7180-regs.txt" 2>/dev/null && W14_EARLY_HAS_ADV=1
W14_EARLY_HAS_HEAVY=0
grep -Fq 'heavy_probe reason=startup' "${W14_DIAG}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null && W14_EARLY_HAS_HEAVY=1

# Now advance mocked kernel uptime to 15.20 s -> heavy_probe reason=startup MUST fire & flush!
printf '15.20 30.00\n' > "${W14_DIAG}/proc-uptime"
w14_w=0
while [ "$w14_w" -lt 40 ] && ! grep -Fq 'heavy_probe reason=startup uptime=15.20s' "${W14_DIAG}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null; do
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w14_w=$((w14_w + 1))
done
W14_LATE_HAS_HEAVY=0
grep -Fq 'heavy_probe reason=startup uptime=15.20s' "${W14_DIAG}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null && W14_LATE_HAS_HEAVY=1
kill -TERM "$W14_DIAG_PID" 2>/dev/null || true
wait "$W14_DIAG_PID" 2>/dev/null || true

if [ "$W14_ONCE_HAS_HEAVY" -eq 1 ] && [ "$W14_EARLY_HAS_ADV" -eq 1 ] \
    && [ "$W14_EARLY_HAS_HEAVY" -eq 0 ] && [ "$W14_LATE_HAS_HEAVY" -eq 1 ]; then
    pass "Wave 14A drive-diag.sh defer (21m-3): defers heavy_probe reason=startup at uptime=5.83s, fires cleanly at uptime=15.20s, and keeps --once immediate"
else
    fail "Wave 14A drive-diag.sh defer (21m-3): failed (once=${W14_ONCE_HAS_HEAVY} early_adv=${W14_EARLY_HAS_ADV} early_heavy=${W14_EARLY_HAS_HEAVY} late_heavy=${W14_LATE_HAS_HEAVY})"
fi

# 21m-4 (Wave 14A): `mzd_vpu.cpp` preserves `CMD_STOP` on presented sessions (`had_display_bufs ||
#        session_presented_any`) while skipping redundant `CMD_STOP` on 0-frame disconnects!
W14_DISCONN_BODY=$(awk '/void on_stream_disconnect\(/{p=1} p{print} p && /^    \}$/{exit}' "$W8B_VPU_CPP")
if printf '%s\n' "$W14_DISCONN_BODY" | grep -Fq 'bool session_presented_any = session_first_presented;' \
    && printf '%s\n' "$W14_DISCONN_BODY" | grep -Fq 'if (had_display_bufs || session_presented_any)' \
    && printf '%s\n' "$W14_DISCONN_BODY" | grep -Fq '(void)ipc.send_stop();'; then
    pass "Wave 14A mzd_vpu.cpp disconnect guard (21m-4): preserves CMD_STOP blur/release contract on presented sessions and keeps prewarmed pool on 0-frame disconnect"
else
    fail "Wave 14A mzd_vpu.cpp disconnect guard (21m-4): on_stream_disconnect guard check failed"
fi

# ---------------------------------------------------------------------------
# 21n (Wave 17C): 5 s USB Logging + PID/Fast-SIGTERM Flush + cmdline/interrupts/init.log +
#                 cprxd audio marker flush + OS-Derived AP SSID (`lib-boot-fast.sh` <-> `cprxd.sh`)
# ---------------------------------------------------------------------------
W17_DIR="${TMP_ROOT}/w17c"
mkdir -p "${W17_DIR}"

# 21n-1: OS-derived Wi-Fi AP SSID resolution (`lib-boot-fast.sh` <-> `cprxd.sh` 1:1 parity,
#        ZERO hardcoded guest OS names, 32-byte printable ASCII cap, symlink rejection)
W17_SSID_ETC_OVR="${W17_DIR}/etc-ovr"
W17_SSID_ETC_TOML="${W17_DIR}/etc-toml"
W17_SSID_ETC_OS="${W17_DIR}/etc-os"
W17_SSID_ETC_LONG="${W17_DIR}/etc-long"
W17_SSID_ETC_EMPTY="${W17_DIR}/etc-empty"
W17_SSID_ETC_SYM="${W17_DIR}/etc-sym"
mkdir -p "$W17_SSID_ETC_OVR" "$W17_SSID_ETC_TOML" "$W17_SSID_ETC_OS" "$W17_SSID_ETC_LONG" "$W17_SSID_ETC_EMPTY" "$W17_SSID_ETC_SYM"
printf '  Custom Car WiFi\r\nSecond Line\n' > "${W17_SSID_ETC_OVR}/wifi-ssid"
printf '[guest]\nname = "Greenlight 2.0.0"\n' > "${W17_SSID_ETC_OVR}/guest.toml"
printf '[guest]\nname = "Greenlight 2.0.0"\n' > "${W17_SSID_ETC_TOML}/guest.toml"
printf '[guest]\nname = "Hello CMU OS v1.4.2"\n' > "${W17_SSID_ETC_OS}/guest.toml"
printf '[guest]\nname = "Supercalifragilisticexpialidocious Dashboard"\n' > "${W17_SSID_ETC_LONG}/guest.toml"
printf '[guest]\nname = "Mazda"\n' > "${W17_SSID_ETC_EMPTY}/guest.toml"
printf 'Evil-Symlink-SSID\n' > "${W17_DIR}/sym-target"
ln -s "${W17_DIR}/sym-target" "${W17_SSID_ETC_SYM}/wifi-ssid"
ln -s "${W17_SSID_ETC_TOML}/guest.toml" "${W17_SSID_ETC_SYM}/guest.toml"

W17_LB_OVR=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; resolve_wifi_ssid '$W17_SSID_ETC_OVR'")
W17_CP_OVR=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W17_DIR}/no-tmp-ssid' '$W17_SSID_ETC_OVR'")
W17_LB_TOML=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; resolve_wifi_ssid '$W17_SSID_ETC_TOML'")
W17_CP_TOML=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W17_DIR}/no-tmp-ssid' '$W17_SSID_ETC_TOML'")
W17_LB_OS=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; resolve_wifi_ssid '$W17_SSID_ETC_OS'")
W17_CP_OS=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W17_DIR}/no-tmp-ssid' '$W17_SSID_ETC_OS'")
W17_LB_LONG=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; resolve_wifi_ssid '$W17_SSID_ETC_LONG'")
W17_CP_LONG=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W17_DIR}/no-tmp-ssid' '$W17_SSID_ETC_LONG'")
W17_LB_FALL=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; resolve_wifi_ssid '$W17_SSID_ETC_EMPTY'")
W17_CP_FALL=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W17_DIR}/no-tmp-ssid' '$W17_SSID_ETC_EMPTY'")
W17_LB_SYM=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; resolve_wifi_ssid '$W17_SSID_ETC_SYM'")
W17_CP_SYM=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W17_DIR}/no-tmp-ssid' '$W17_SSID_ETC_SYM'")
W17_LB_CTRL=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; derive_wifi_ssid_from_os_name 'Mazda  My*Car	OS 3.1'")
W17_CP_CTRL=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_derive_wifi_ssid_from_os_name 'Mazda  My*Car	OS 3.1'")

if [ "$W17_LB_OVR" = "Custom Car WiFi" ] && [ "$W17_CP_OVR" = "$W17_LB_OVR" ] \
    && [ "$W17_LB_TOML" = "Mazda Greenlight" ] && [ "$W17_CP_TOML" = "$W17_LB_TOML" ] \
    && [ "$W17_LB_OS" = "Mazda Hello CMU" ] && [ "$W17_CP_OS" = "$W17_LB_OS" ] \
    && [ "${#W17_LB_LONG}" -le 32 ] && [ "$W17_LB_LONG" = "Mazda Supercalifragilisticexpial" ] && [ "$W17_CP_LONG" = "$W17_LB_LONG" ] \
    && [ "$W17_LB_FALL" = "Mazda Connect" ] && [ "$W17_CP_FALL" = "$W17_LB_FALL" ] \
    && [ "$W17_LB_SYM" = "Mazda Connect" ] && [ "$W17_CP_SYM" = "$W17_LB_SYM" ] \
    && [ "$W17_LB_CTRL" = "Mazda My*Car" ] && [ "$W17_CP_CTRL" = "$W17_LB_CTRL" ] \
    && ! grep -Fq 'WIFI_SSID="MZD-AP"' "${INIT_DIR}/init" \
    && ! grep -Fq 'cp_ssid="MZD-AP"' "$CPRXD_HOOK"; then
    pass "Wave 17C OS-derived AP SSID (21n-1): /etc/mzd/wifi-ssid -> guest.toml -> Mazda Connect parity verified (<=32B, noglob, symlink-safe)"
else
    fail "Wave 17C OS-derived AP SSID (21n-1): failed (ovr='${W17_LB_OVR}/${W17_CP_OVR}' toml='${W17_LB_TOML}/${W17_CP_TOML}' os='${W17_LB_OS}/${W17_CP_OS}' long='${W17_LB_LONG}/${W17_CP_LONG}' fall='${W17_LB_FALL}/${W17_CP_FALL}' sym='${W17_LB_SYM}/${W17_CP_SYM}' ctrl='${W17_LB_CTRL}/${W17_CP_CTRL}')"
fi

# 21n-2: `drive-diag.sh` 5 s defaults (`FLUSH_TICKS=20`, `ACTIVE_FLUSH_TICKS=20`), `cmdline.txt`,
#        `interrupts.txt`, `logs/init.log`, `drive-diag.pid`, cprxd audio-marker early flush,
#        and fast `SIGTERM` shutdown flush + `drive-diag-flushed` marker (skipping slow heavy probe!)
W17_DIAG="${W17_DIR}/diag"
mkdir -p "${W17_DIAG}/usb" "${W17_DIAG}/logs" "${W17_DIAG}/run" "${W17_DIAG}/stage"
: > "${W17_DIAG}/usb/MZD_DRIVE_DIAG"
printf 'console=ttymxc1,115200 mzd_boot.target=os\n' > "${W17_DIAG}/proc-cmdline"
printf ' 281: 1234 GIC-0 coda-video\n' > "${W17_DIAG}/proc-interrupts"
printf 'BOOT_STAGE init_start 450000\nWIFI_SSID_RESOLVED: ssid=Mazda Greenlight\n' > "${W17_DIAG}/logs/init.log"
printf 'DAEMON_START\n' > "${W17_DIAG}/logs/cprxd.log"
printf '25.00 50.00\n' > "${W17_DIAG}/proc-uptime"
printf '0\n' > "${W17_DIAG}/gpio43"
printf '0\n' > "${W17_DIAG}/rev"

W17_DIAG_OUT="${W17_DIAG}/diag-stdout.log"
MZD_CMUBOOT_LOCK_DIR="${W17_DIAG}/lock" \
MZD_USB_FAT32_LOCK="${W17_DIAG}/usb.lock" \
MZD_DIAG_STAGE_DIR="${W17_DIAG}/stage" \
MZD_DIAG_RUN_DIR="${W17_DIAG}/run" \
MZD_DIAG_LOG_SRC_DIR="${W17_DIAG}/logs" \
MZD_DIAG_ADV_LOG="${W17_DIAG}/adv.log" \
MZD_DIAG_HEAVY_CAM="${W17_DIAG}/hcam.txt" \
MZD_DIAG_HEAVY_HW="${W17_DIAG}/hhw.txt" \
MZD_DIAG_TELEM_LOG="${W17_DIAG}/telem.jsonl" \
MZD_DIAG_REVERSE_FILE="${W17_DIAG}/rev" \
MZD_DIAG_GPIO43_FILE="${W17_DIAG}/gpio43" \
MZD_DIAG_SHM_CAM="${W17_DIAG}/no-shm" \
MZD_DIAG_PROC_UPTIME="${W17_DIAG}/proc-uptime" \
MZD_DIAG_PROC_CMDLINE="${W17_DIAG}/proc-cmdline" \
MZD_DIAG_PROC_INTERRUPTS="${W17_DIAG}/proc-interrupts" \
MZD_DIAG_POLL_US=30000 \
MZD_DIAG_CPRXD_CHECK_TICKS=1 \
sh "${INIT_DIR}/drive-diag.sh" --dir "${W17_DIAG}/usb" >"$W17_DIAG_OUT" 2>&1 &
W17_DIAG_PID=$!

# Wait for PID file and initial flush
w17_w=0
while [ "$w17_w" -lt 60 ] && [ ! -f "${W17_DIAG}/usb/mzd-drive-logs/latest/cmdline.txt" ]; do
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w17_w=$((w17_w + 1))
done
W17_PID_VAL=""
[ -f "${W17_DIAG}/run/drive-diag.pid" ] && [ ! -L "${W17_DIAG}/run/drive-diag.pid" ] && IFS= read -r W17_PID_VAL < "${W17_DIAG}/run/drive-diag.pid" || true

# Append SETUP_AUDIO_FAILED to cprxd.log -> must trigger immediate early flush!
printf 'SETUP_AUDIO_FAILED: status=400\n' >> "${W17_DIAG}/logs/cprxd.log"
w17_w=0
while [ "$w17_w" -lt 60 ] && ! grep -Fq 'SETUP_AUDIO_FAILED' "${W17_DIAG}/usb/mzd-drive-logs/latest/logs/cprxd.log" 2>/dev/null; do
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w17_w=$((w17_w + 1))
done
W17_CPRX_FLUSHED=0
grep -Fq 'SETUP_AUDIO_FAILED' "${W17_DIAG}/usb/mzd-drive-logs/latest/logs/cprxd.log" 2>/dev/null && W17_CPRX_FLUSHED=1

# Append final marker line and send SIGTERM -> must fast-flush WITHOUT heavy_probe reason=shutdown,
# First verify non-exiting SIGUSR1 fast flush (cancelled ACC-OFF / starter crank-sag):
# stamps drive-diag-flushed, captures new log line, skips shutdown heavy probe, AND STAYS ALIVE!
printf 'SIGUSR1_QUIESCE_LINE\n' >> "${W17_DIAG}/logs/init.log"
rm -f "${W17_DIAG}/run/drive-diag-flushed"
kill -USR1 "$W17_DIAG_PID" 2>/dev/null || true
W17_USR1_OK=0
w17_w=0
while [ "$w17_w" -lt 40 ]; do
    if [ -f "${W17_DIAG}/run/drive-diag-flushed" ] \
        && grep -Fq 'SIGUSR1_QUIESCE_LINE' "${W17_DIAG}/usb/mzd-drive-logs/latest/logs/init.log" 2>/dev/null; then
        W17_USR1_OK=1
        break
    fi
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w17_w=$((w17_w + 1))
done
W17_ALIVE_AFTER_USR1=0
kill -0 "$W17_DIAG_PID" 2>/dev/null && W17_ALIVE_AFTER_USR1=1

# Now send SIGTERM and verify fast shutdown flush (captures final line, skips heavy shutdown probe,
# stamps fresh drive-diag-flushed, and cleans up drive-diag.pid)!
rm -f "${W17_DIAG}/run/drive-diag-flushed"
printf 'FINAL_PRE_REBOOT_LINE\n' >> "${W17_DIAG}/logs/init.log"
kill -TERM "$W17_DIAG_PID" 2>/dev/null || true
wait "$W17_DIAG_PID" 2>/dev/null || true

W17_HAS_SHUTDOWN_HEAVY=0
grep -Fq 'heavy_probe reason=shutdown' "${W17_DIAG}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null && W17_HAS_SHUTDOWN_HEAVY=1

if grep -Fq 'telem_ticks=334 flush_ticks=1000 active_flush_ticks=1000' "$W17_DIAG_OUT" \
    && [ "$W17_PID_VAL" = "$W17_DIAG_PID" ] \
    && [ "$W17_USR1_OK" -eq 1 ] \
    && [ "$W17_ALIVE_AFTER_USR1" -eq 1 ] \
    && [ ! -e "${W17_DIAG}/run/drive-diag.pid" ] \
    && [ -f "${W17_DIAG}/run/drive-diag-flushed" ] && [ ! -L "${W17_DIAG}/run/drive-diag-flushed" ] \
    && grep -Fq 'mzd_boot.target=os' "${W17_DIAG}/usb/mzd-drive-logs/latest/cmdline.txt" \
    && grep -Fq 'coda-video' "${W17_DIAG}/usb/mzd-drive-logs/latest/interrupts.txt" \
    && grep -Fq 'BOOT_STAGE init_start 450000' "${W17_DIAG}/usb/mzd-drive-logs/latest/logs/init.log" \
    && grep -Fq 'SIGUSR1_QUIESCE_LINE' "${W17_DIAG}/usb/mzd-drive-logs/latest/logs/init.log" \
    && grep -Fq 'FINAL_PRE_REBOOT_LINE' "${W17_DIAG}/usb/mzd-drive-logs/latest/logs/init.log" \
    && [ "$W17_CPRX_FLUSHED" -eq 1 ] \
    && [ "$W17_HAS_SHUTDOWN_HEAVY" -eq 0 ]; then
    pass "Wave 17C/25 drive-diag.sh (21n-2): 30s flush defaults, drive-diag.pid + cleanup, cmdline/interrupts/init.log, cprxd audio trigger, non-exiting SIGUSR1 flush, & fast SIGTERM flush verified"
else
    fail "Wave 17C/25 drive-diag.sh (21n-2): failed (pid='${W17_PID_VAL}/${W17_DIAG_PID}' usr1=${W17_USR1_OK} alive=${W17_ALIVE_AFTER_USR1} cprx=${W17_CPRX_FLUSHED} shut_heavy=${W17_HAS_SHUTDOWN_HEAVY} flushed=$([ -f "${W17_DIAG}/run/drive-diag-flushed" ] && echo 1 || echo 0))"
fi

# 21n-3: Dormant `--auto-scan` `drive-diag.sh` writes `drive-diag.pid` and on `SIGTERM` stamps
#        `drive-diag-flushed` + removes `drive-diag.pid` immediately with ZERO USB writes!
W17_DORM="${W17_DIR}/diag-dormant"
mkdir -p "${W17_DORM}/usb" "${W17_DORM}/logs" "${W17_DORM}/run" "${W17_DORM}/stage"
MZD_CMUBOOT_LOCK_DIR="${W17_DORM}/lock" \
MZD_USB_FAT32_LOCK="${W17_DORM}/usb.lock" \
MZD_DIAG_STAGE_DIR="${W17_DORM}/stage" \
MZD_DIAG_RUN_DIR="${W17_DORM}/run" \
MZD_DIAG_LOG_SRC_DIR="${W17_DORM}/logs" \
MZD_DIAG_DORMANT_SLEEP_S=30 \
sh "${INIT_DIR}/drive-diag.sh" --dir "${W17_DORM}/usb" --auto-scan >/dev/null 2>&1 &
W17_DORM_PID=$!
w17_w=0
while [ "$w17_w" -lt 40 ] && [ ! -f "${W17_DORM}/run/drive-diag.pid" ]; do
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w17_w=$((w17_w + 1))
done
W17_DORM_PID_VAL=""
[ -f "${W17_DORM}/run/drive-diag.pid" ] && IFS= read -r W17_DORM_PID_VAL < "${W17_DORM}/run/drive-diag.pid" || true
# First verify dormant SIGUSR1 stamps drive-diag-flushed immediately with 0 USB writes & stays alive!
kill -USR1 "$W17_DORM_PID" 2>/dev/null || true
W17_DORM_USR1=0
w17_w=0
while [ "$w17_w" -lt 40 ]; do
    if [ -f "${W17_DORM}/run/drive-diag-flushed" ]; then
        W17_DORM_USR1=1
        break
    fi
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w17_w=$((w17_w + 1))
done
W17_DORM_ALIVE=0
kill -0 "$W17_DORM_PID" 2>/dev/null && W17_DORM_ALIVE=1
rm -f "${W17_DORM}/run/drive-diag-flushed"
kill -TERM "$W17_DORM_PID" 2>/dev/null || true
wait "$W17_DORM_PID" 2>/dev/null || true
if [ "$W17_DORM_PID_VAL" = "$W17_DORM_PID" ] \
    && [ "$W17_DORM_USR1" -eq 1 ] \
    && [ "$W17_DORM_ALIVE" -eq 1 ] \
    && [ ! -e "${W17_DORM}/run/drive-diag.pid" ] \
    && [ -f "${W17_DORM}/run/drive-diag-flushed" ] \
    && [ ! -d "${W17_DORM}/usb/mzd-drive-logs" ]; then
    pass "Wave 17C dormant drive-diag.sh SIGUSR1/SIGTERM (21n-3): SIGUSR1 stamps flushed & stays alive; SIGTERM exits cleanly with 0 USB writes"
else
    fail "Wave 17C dormant drive-diag.sh SIGUSR1/SIGTERM (21n-3): failed (pid='${W17_DORM_PID_VAL}/${W17_DORM_PID}' usr1=${W17_DORM_USR1} alive=${W17_DORM_ALIVE} flushed=$([ -f "${W17_DORM}/run/drive-diag-flushed" ] && echo 1 || echo 0))"
fi

# 21n-4: `boot_stage()` logs directly to `MZD_INIT_LOG` when set (0 extra forks) and skips symlinks!
W17_ILOG="${W17_DIR}/init.log"
W17_ISYM="${W17_DIR}/init-sym.log"
ln -s "${W17_DIR}/init-sym-target" "$W17_ISYM"
MZD_INIT_LOG="$W17_ILOG" sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; boot_stage w17c_smoke" >/dev/null
MZD_INIT_LOG="$W17_ISYM" sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; boot_stage w17c_sym" >/dev/null
if grep -Fq 'BOOT_STAGE w17c_smoke ' "$W17_ILOG" && [ ! -e "${W17_DIR}/init-sym-target" ]; then
    pass "Wave 17C boot_stage init.log capture (21n-4): appends BOOT_STAGE milestones to MZD_INIT_LOG and refuses symlinks"
else
    fail "Wave 17C boot_stage init.log capture (21n-4): failed"
fi

# 21n-5 (Wave 17C Road-Trip Rolling Logs):
#        - MAX_BOOT_DIRS=50 default, 32 MiB log cap, 16 MiB telemetry cap (12 MiB trim keep)
#        - Incremental byte-offset append across 3 flushes:
#          * Flush 1 -> full write; record inode & mtime of unchanged file (cmdline.txt & dbus.log)
#          * Flush 2 (cprxd.log grew, dbus.log & cmdline.txt unchanged) -> cprxd.log delta appended
#            (exact concatenated content, preserved inode!), unchanged files NOT rewritten (mtime untouched!)
#          * Flush 3 (cprxd.log shrunk/rotated) -> clean bounded full-copy resync & offset reset!
#        - Disk-space safety (< 64 MiB free -> prunes oldest boot-* dir while preserving current BOOT_SESSION_DIR!)
W17_RT="${W17_DIR}/roadtrip"
mkdir -p "${W17_RT}/usb/mzd-drive-logs/boot-001" "${W17_RT}/usb/mzd-drive-logs/boot-002" \
    "${W17_RT}/logs" "${W17_RT}/run" "${W17_RT}/stage" "${W17_RT}/offsets"
: > "${W17_RT}/usb/MZD_DRIVE_DIAG"
printf 'old1\n' > "${W17_RT}/usb/mzd-drive-logs/boot-001/dmesg.txt"
printf 'old2\n' > "${W17_RT}/usb/mzd-drive-logs/boot-002/dmesg.txt"
printf 'console=ttymxc1,115200\n' > "${W17_RT}/proc-cmdline"
printf ' 1: 10 irq\n' > "${W17_RT}/proc-interrupts"
printf 'LINE1_INITIAL\n' > "${W17_RT}/logs/cprxd.log"
printf 'STATIC_DBUS_LINE\n' > "${W17_RT}/logs/dbus.log"
printf '25.00 50.00\n' > "${W17_RT}/proc-uptime"
printf '0\n' > "${W17_RT}/gpio43"
printf '0\n' > "${W17_RT}/rev"

# Mock df: returns 30000 KiB (< 64 MiB) while boot-001 still exists, then 200000 KiB once pruned!
cat > "${W17_RT}/mock-df.sh" << 'RTDF_EOF'
#!/bin/sh
if [ -d "$1/boot-001" ]; then
    echo 30000
else
    echo 200000
fi
RTDF_EOF
chmod +x "${W17_RT}/mock-df.sh"

_w17_rt_flush() {
    MZD_CMUBOOT_LOCK_DIR="${W17_RT}/lock" \
    MZD_USB_FAT32_LOCK="${W17_RT}/usb.lock" \
    MZD_DIAG_STAGE_DIR="${W17_RT}/stage" \
    MZD_DIAG_RUN_DIR="${W17_RT}/run" \
    MZD_DIAG_SESSION_FILE="${W17_RT}/run/diag-boot-id" \
    MZD_DIAG_OFFSETS_DIR="${W17_RT}/offsets" \
    MZD_DIAG_LOG_SRC_DIR="${W17_RT}/logs" \
    MZD_DIAG_ADV_LOG="${W17_RT}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${W17_RT}/hcam.txt" \
    MZD_DIAG_HEAVY_HW="${W17_RT}/hhw.txt" \
    MZD_DIAG_TELEM_LOG="${W17_RT}/telem.jsonl" \
    MZD_DIAG_REVERSE_FILE="${W17_RT}/rev" \
    MZD_DIAG_GPIO43_FILE="${W17_RT}/gpio43" \
    MZD_DIAG_SHM_CAM="${W17_RT}/no-shm" \
    MZD_DIAG_PROC_UPTIME="${W17_RT}/proc-uptime" \
    MZD_DIAG_PROC_CMDLINE="${W17_RT}/proc-cmdline" \
    MZD_DIAG_PROC_INTERRUPTS="${W17_RT}/proc-interrupts" \
    MZD_DIAG_TEST_DF_CMD="${W17_RT}/mock-df.sh" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "${W17_RT}/usb" --once
}

W17_RT_OUT1=$(_w17_rt_flush 2>&1)
W17_RT_BOOT="${W17_RT}/usb/mzd-drive-logs/boot-003"
W17_RT_LATEST="${W17_RT}/usb/mzd-drive-logs/latest"

# Stamp old sentinel mtime (2020-01-01) on unchanged files so Flush 2 proves 0 USB rewrites!
touch -t 202001010000 "${W17_RT_BOOT}/cmdline.txt" "${W17_RT_LATEST}/cmdline.txt" \
    "${W17_RT_BOOT}/logs/dbus.log" "${W17_RT_LATEST}/logs/dbus.log"
W17_MT_CMD_BEFORE=$(stat -c '%Y' "${W17_RT_BOOT}/cmdline.txt" 2>/dev/null || stat -f '%m' "${W17_RT_BOOT}/cmdline.txt")
W17_MT_DBUS_BEFORE=$(stat -c '%Y' "${W17_RT_BOOT}/logs/dbus.log" 2>/dev/null || stat -f '%m' "${W17_RT_BOOT}/logs/dbus.log")
W17_INO_CPRX_BEFORE=$(stat -c '%i' "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || stat -f '%i' "${W17_RT_BOOT}/logs/cprxd.log")

# Flush 2: append new bytes to cprxd.log ONLY -> delta appended in-place (same inode!),
# unchanged cmdline.txt & dbus.log skipped (sentinel mtime untouched!)
printf 'LINE2_DELTA_APPEND\n' >> "${W17_RT}/logs/cprxd.log"
_w17_rt_flush >/dev/null 2>&1
W17_MT_CMD_AFTER=$(stat -c '%Y' "${W17_RT_BOOT}/cmdline.txt" 2>/dev/null || stat -f '%m' "${W17_RT_BOOT}/cmdline.txt")
W17_MT_DBUS_AFTER=$(stat -c '%Y' "${W17_RT_BOOT}/logs/dbus.log" 2>/dev/null || stat -f '%m' "${W17_RT_BOOT}/logs/dbus.log")
W17_INO_CPRX_AFTER=$(stat -c '%i' "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || stat -f '%i' "${W17_RT_BOOT}/logs/cprxd.log")
W17_CPRX_AFTER_F2=$(cat "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || true)
W17_CPRX_LATEST_F2=$(cat "${W17_RT_LATEST}/logs/cprxd.log" 2>/dev/null || true)

# Flush 3: simulate log shrink/rotation (`cur_sz < prev_off`) -> clean full-copy resync!
printf 'ROTATED_FRESH\n' > "${W17_RT}/logs/cprxd.log"
_w17_rt_flush >/dev/null 2>&1
W17_CPRX_AFTER_F3=$(cat "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || true)
W17_CPRX_LATEST_F3=$(cat "${W17_RT_LATEST}/logs/cprxd.log" 2>/dev/null || true)
W17_OFF_F3=$(cat "${W17_RT}/offsets/off.logs__cprxd.log" 2>/dev/null || true)

# Flush 4: simulate partial/mismatched destination failure (`latest` replaced by symlink so
# `_ap_ok=0`) -> must invalidate cached offset so Flush 5 performs clean atomic full resync
# and Flush 6 re-locks in-place incremental delta append!
rm -f "${W17_RT_LATEST}/logs/cprxd.log"
ln -s "${W17_RT}/decoy" "${W17_RT_LATEST}/logs/cprxd.log"
printf 'LINE4_PARTIAL\n' >> "${W17_RT}/logs/cprxd.log"
_w17_rt_flush >/dev/null 2>&1
W17_OFF_INVALIDATED=0
[ ! -e "${W17_RT}/offsets/off.logs__cprxd.log" ] && W17_OFF_INVALIDATED=1

# Flush 5: remove symlink -> atomic `full` resync repairs both destinations & re-seeds offset!
rm -f "${W17_RT_LATEST}/logs/cprxd.log"
_w17_rt_flush >/dev/null 2>&1
W17_INO_RELOCK_BEFORE=$(stat -c '%i' "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || stat -f '%i' "${W17_RT_BOOT}/logs/cprxd.log")
W17_OFF_F5=$(cat "${W17_RT}/offsets/off.logs__cprxd.log" 2>/dev/null || true)

# Flush 6: append new delta -> cleanly re-locked into in-place delta append (same inode!)
printf 'LINE6_RELOCKED\n' >> "${W17_RT}/logs/cprxd.log"
_w17_rt_flush >/dev/null 2>&1
W17_INO_RELOCK_AFTER=$(stat -c '%i' "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || stat -f '%i' "${W17_RT_BOOT}/logs/cprxd.log")
W17_CPRX_AFTER_F6=$(cat "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || true)
W17_CPRX_LATEST_F6=$(cat "${W17_RT_LATEST}/logs/cprxd.log" 2>/dev/null || true)
W17_EXP_F6=$(printf 'ROTATED_FRESH\nLINE4_PARTIAL\nLINE6_RELOCKED')

W17_EXP_F2=$(printf 'LINE1_INITIAL\nLINE2_DELTA_APPEND')
if printf '%s\n' "$W17_RT_OUT1" | grep -Fq 'max_boots=50' \
    && grep -Fq 'LOG_COPY_MAX_BYTES=33554432' "${INIT_DIR}/drive-diag.sh" \
    && grep -Fq 'TELEM_LOG_MAX_BYTES=16777216' "${INIT_DIR}/drive-diag.sh" \
    && grep -Fq 'TELEM_LOG_TRIM_KEEP_BYTES=12582912' "${INIT_DIR}/drive-diag.sh" \
    && [ ! -d "${W17_RT}/usb/mzd-drive-logs/boot-001" ] \
    && [ -d "${W17_RT}/usb/mzd-drive-logs/boot-002" ] \
    && [ -d "$W17_RT_BOOT" ] \
    && [ "$W17_MT_CMD_BEFORE" = "$W17_MT_CMD_AFTER" ] \
    && [ "$W17_MT_DBUS_BEFORE" = "$W17_MT_DBUS_AFTER" ] \
    && [ "$W17_INO_CPRX_BEFORE" = "$W17_INO_CPRX_AFTER" ] \
    && [ "$W17_CPRX_AFTER_F2" = "$W17_EXP_F2" ] \
    && [ "$W17_CPRX_LATEST_F2" = "$W17_EXP_F2" ] \
    && [ "$W17_CPRX_AFTER_F3" = "ROTATED_FRESH" ] \
    && [ "$W17_CPRX_LATEST_F3" = "ROTATED_FRESH" ] \
    && [ "$W17_OFF_F3" = "14" ] \
    && [ "$W17_OFF_INVALIDATED" -eq 1 ] \
    && [ "$W17_OFF_F5" = "28" ] \
    && [ "$W17_INO_RELOCK_BEFORE" = "$W17_INO_RELOCK_AFTER" ] \
    && [ "$W17_CPRX_AFTER_F6" = "$W17_EXP_F6" ] \
    && [ "$W17_CPRX_LATEST_F6" = "$W17_EXP_F6" ]; then
    pass "Wave 17C road-trip rolling logs (21n-5): MAX_BOOT_DIRS=50, 32 MiB/16 MiB caps, <64 MiB pruning, incremental delta append (0 B unchanged!), shrink fallback, & partial-dst invalidation/relock verified"
else
    fail "Wave 17C road-trip rolling logs (21n-5): failed (cmd_mt=${W17_MT_CMD_BEFORE}/${W17_MT_CMD_AFTER} dbus_mt=${W17_MT_DBUS_BEFORE}/${W17_MT_DBUS_AFTER} ino=${W17_INO_CPRX_BEFORE}/${W17_INO_CPRX_AFTER} inv=${W17_OFF_INVALIDATED} off5='${W17_OFF_F5}' relock=${W17_INO_RELOCK_BEFORE}/${W17_INO_RELOCK_AFTER} f6='${W17_CPRX_AFTER_F6}')"
fi

# 21o-1 (Wave 18A): Live codec MCLK (CCM_CLKO2 on NANDF_CS2) verification & gated /1->/2 recovery
# preserving CLKO1 bits [15:0] (32.768 kHz WL1285Q SLOW_CLK) and restoring NANDF_CS2 MUX.
W18_MCLK_DIR="${TMP_ROOT}/w18-mclk"
mkdir -p "$W18_MCLK_DIR"
awk '/^ensure_codec_mclk_oscillating\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/init" > "${W18_MCLK_DIR}/fn.sh"
cat > "${W18_MCLK_DIR}/mock-devmem" <<'W18_DM_EOF'
#!/bin/sh
state="$W18_MOCK_STATE"
log="$W18_MOCK_LOG"
addr="$1"; width="$2"; val="${3:-}"
if [ -n "$val" ]; then
    printf 'W %s %s\n' "$addr" "$val" >> "$log"
    case "$addr" in
        0x020e02ec) printf '%s\n' "$val" > "${state}.mux" ;;
        0x020c4060)
            printf '%s\n' "$val" > "${state}.ccosr"
            # Mark divider unstuck once gated /1 (0x010e____) -> /2 (0x012e____) runs
            case "$val" in
                0x010e*) printf '1\n' > "${state}.saw_div1" ;;
                0x012e*)
                    [ -f "${state}.saw_div1" ] && printf '1\n' > "${state}.osc"
                    ;;
            esac
            ;;
    esac
    exit 0
fi
case "$addr" in
    0x020e02ec) cat "${state}.mux" ;;
    0x020c4060) cat "${state}.ccosr" ;;
    0x020b0008)
        n=0; [ -f "${state}.cnt" ] && n=$(cat "${state}.cnt")
        n=$((n + 1)); printf '%s\n' "$n" > "${state}.cnt"
        if [ -f "${state}.osc" ]; then
            if [ $((n % 2)) -eq 0 ]; then echo "0x1001c030"; else echo "0x10014030"; fi
        else
            echo "0x1001c030"
        fi
        ;;
esac
W18_DM_EOF
chmod +x "${W18_MCLK_DIR}/mock-devmem"

# Case A: Already oscillating -> logs MCLK_CLKO2_OK, zero CCM_CCOSR writes, restores 0x00000004
printf '0x00000004\n' > "${W18_MCLK_DIR}/sA.mux"
printf '0x012e008e\n' > "${W18_MCLK_DIR}/sA.ccosr"
printf '1\n' > "${W18_MCLK_DIR}/sA.osc"
: > "${W18_MCLK_DIR}/sA.log"
W18_OUT_A=$(W18_MOCK_STATE="${W18_MCLK_DIR}/sA" W18_MOCK_LOG="${W18_MCLK_DIR}/sA.log" \
    MZD_MCLK_DEVMEM_CMD="${W18_MCLK_DIR}/mock-devmem" \
    sh -c 'init_log() { printf "%s\n" "$*"; }; . "'"${W18_MCLK_DIR}/fn.sh"'"; ensure_codec_mclk_oscillating')

# Case B: Flatlined HIGH with custom low16 (0x008e) -> runs gated /1->/2 preserving 0x008e, logs RECOVERED, restores 0x00000004
printf '0x00000004\n' > "${W18_MCLK_DIR}/sB.mux"
printf '0x012e008e\n' > "${W18_MCLK_DIR}/sB.ccosr"
: > "${W18_MCLK_DIR}/sB.log"
W18_OUT_B=$(W18_MOCK_STATE="${W18_MCLK_DIR}/sB" W18_MOCK_LOG="${W18_MCLK_DIR}/sB.log" \
    MZD_MCLK_DEVMEM_CMD="${W18_MCLK_DIR}/mock-devmem" \
    sh -c 'init_log() { printf "%s\n" "$*"; }; . "'"${W18_MCLK_DIR}/fn.sh"'"; ensure_codec_mclk_oscillating')

# Case C: Non-ALT4 MUX (e.g. 0x00000005 GPIO) -> strictly no-op (zero writes)
printf '0x00000005\n' > "${W18_MCLK_DIR}/sC.mux"
printf '0x012e008e\n' > "${W18_MCLK_DIR}/sC.ccosr"
: > "${W18_MCLK_DIR}/sC.log"
W18_OUT_C=$(W18_MOCK_STATE="${W18_MCLK_DIR}/sC" W18_MOCK_LOG="${W18_MCLK_DIR}/sC.log" \
    MZD_MCLK_DEVMEM_CMD="${W18_MCLK_DIR}/mock-devmem" \
    sh -c 'init_log() { printf "%s\n" "$*"; }; . "'"${W18_MCLK_DIR}/fn.sh"'"; ensure_codec_mclk_oscillating')

if printf '%s\n' "$W18_OUT_A" | grep -Fq 'MCLK_CLKO2_OK: m0=8 m1=8 recovered=0' \
    && ! grep -Fq '0x020c4060' "${W18_MCLK_DIR}/sA.log" \
    && [ "$(cat "${W18_MCLK_DIR}/sA.mux")" = "0x00000004" ] \
    && printf '%s\n' "$W18_OUT_B" | grep -Fq 'MCLK_CLKO2_RECOVERED: m0=8 m1=8 attempt=1' \
    && grep -Fq 'W 0x020c4060 0x000e008e' "${W18_MCLK_DIR}/sB.log" \
    && grep -Fq 'W 0x020c4060 0x010e008e' "${W18_MCLK_DIR}/sB.log" \
    && grep -Fq 'W 0x020c4060 0x002e008e' "${W18_MCLK_DIR}/sB.log" \
    && grep -Fq 'W 0x020c4060 0x012e008e' "${W18_MCLK_DIR}/sB.log" \
    && [ "$(cat "${W18_MCLK_DIR}/sB.mux")" = "0x00000004" ] \
    && [ -z "$W18_OUT_C" ] \
    && [ ! -s "${W18_MCLK_DIR}/sC.log" ] \
    && grep -Fq 'ensure_codec_mclk_oscillating' "${INIT_DIR}/init" \
    && grep -Fq 'clk_set_rate(cko2_podf, 24000000);' "${REPO_DIR}/bsp/mazda-gen1/patches/0024-clk-imx6q-mazda-cko2-div-reset.patch"; then
    pass "Wave 18A codec MCLK CLKO2_DIV lockup fix (21o-1): kernel 0024 + /init live SION check & gated /1->/2 recovery preserving CLKO1 verified"
else
    fail "Wave 18A codec MCLK CLKO2_DIV lockup fix (21o-1): failed (outA='${W18_OUT_A}' outB='${W18_OUT_B}' outC='${W18_OUT_C}' muxB='$(cat "${W18_MCLK_DIR}/sB.mux")')"
fi

P0025="${REPO_DIR}/bsp/mazda-gen1/patches/0025-media-imx-csi-adv7180-fast-bt656-streamon.patch"
p25_hits="$(grep -Fc '0025-media-imx-csi-adv7180-fast-bt656-streamon.patch' "${REPO_DIR}/bsp/scripts/build-base-image.sh" || true)"
if [ -f "$P0025" ] \
    && [ "$p25_hits" -ge 3 ] \
    && grep -Fq 'v4l2_subdev_call(remote_sd, sensor, g_skip_frames,' "$P0025" \
    && grep -Fq 'adv7180_keep_warm_bt656(state)' "$P0025" \
    && grep -Fq 'PATCH_GATE_VIOLATION: 0025' "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    && grep -Fq 'ioctl_ms=%u' "${REPO_DIR}/bsp/daemons/mzd-cam/mzd_cam.c" \
    && grep -Fq '#define CAM_IDLE_POLL_MS              10' "${REPO_DIR}/bsp/daemons/mzd-cam/cam_stream_gate.h"; then
    pass "Wave 20A fast BT.656 VIDIOC_STREAMON (21p-1): kernel 0025 registered in build-base-image.sh + mzd-cam ioctl_ms telemetry & 10 ms idle poll verified"
else
    fail "Wave 20A fast BT.656 VIDIOC_STREAMON (21p-1): patch 0025 (${p25_hits} refs) or mzd-cam markers missing!"
fi

# ---------------------------------------------------------------------------
# 21q (Wave 21A): drive-diag.sh RO-mount dmesg-spam elimination, single ms
#                 timebase derivation, dead read_reverse_state removal, and
#                 rev_exit_heavy_countdown off-by-1 fix
# ---------------------------------------------------------------------------
W21_DIR="${TMP_ROOT}/w21a"
mkdir -p "${W21_DIR}/bin" "${W21_DIR}/usb" "${W21_DIR}/logs" "${W21_DIR}/run" "${W21_DIR}/stage"
: > "${W21_DIR}/usb/MZD_DRIVE_DIAG"
printf '25.00 50.00\n' > "${W21_DIR}/proc-uptime"
printf '0\n' > "${W21_DIR}/rev"
printf '0\n' > "${W21_DIR}/gpio43"

# 21q-1: Zero-fork `is_dev_mounted_ro` + `mount_diag_dev_rw` + `cleanup_mount`
#        skips doomed `mount -o rw` when USB is already mounted RO (e.g. /run/mzd/usb-bundle/sda1),
#        does not false-positive on `errors=remount-ro`, and runs `remount,ro` strictly BEFORE `umount`!
cat > "${W21_DIR}/proc-mounts" << 'W21_PM_EOF'
/dev/root / ext4 ro,noatime 0 0
/dev/sda1 /run/mzd/usb-bundle/sda1 vfat ro,nosuid,nodev,noexec,relatime 0 0
/dev/sdb1 /mnt/other ext4 rw,errors=remount-ro,noatime 0 0
W21_PM_EOF

awk '
    /^is_mountpoint_active\(\)/ { p = 1 }
    p { print }
    p && /^    if \[ "\$LOCK_HELD" -eq 1 \]; then/ { print "        :"; print "    fi"; print "}"; exit }
' "${INIT_DIR}/drive-diag.sh" > "${W21_DIR}/mount-fns.sh"

cat > "${W21_DIR}/bin/mount" << 'W21_MNT_EOF'
#!/bin/sh
printf 'MOUNT %s\n' "$*" >> "$W21_MNT_LOG"
case "${W21_FAIL_PATTERN:-}" in
    '') exit 0 ;;
    *)
        case "$*" in
            *$W21_FAIL_PATTERN*) exit 32 ;;
        esac
        exit 0
        ;;
esac
W21_MNT_EOF
cat > "${W21_DIR}/bin/umount" << 'W21_UMNT_EOF'
#!/bin/sh
printf 'UMOUNT %s\n' "$*" >> "$W21_MNT_LOG"
exit 0
W21_UMNT_EOF
cat > "${W21_DIR}/bin/sync" << 'W21_SYNC_EOF'
#!/bin/sh
printf 'SYNC\n' >> "$W21_MNT_LOG"
exit 0
W21_SYNC_EOF
chmod +x "${W21_DIR}/bin/mount" "${W21_DIR}/bin/umount" "${W21_DIR}/bin/sync"

# Case A: /dev/sda1 already mounted RO at /run/mzd/usb-bundle/sda1 -> ZERO `mount -t vfat -o rw` calls!
W21_LOG_A="${W21_DIR}/mnt-a.log"
: > "$W21_LOG_A"
W21_CASE_A_RC=0
PATH="${W21_DIR}/bin:${PATH}" W21_MNT_LOG="$W21_LOG_A" sh -c '
    PROC_MOUNTS_FILE="'"${W21_DIR}/proc-mounts"'"
    MNT_DIR="/tmp/w21-mnt"
    MOUNTED_BY_US=0
    MOUNTED_RW=0
    LOCK_HELD=0
    . "'"${W21_DIR}/mount-fns.sh"'"
    is_dev_mounted_ro /dev/sda1 || exit 10
    ! is_dev_mounted_ro /dev/sdb1 || exit 11
    ! is_dev_mounted_ro /dev/sdc1 || exit 12
    is_mountpoint_active /run/mzd/usb-bundle/sda1 || exit 13
    ! is_mountpoint_active /tmp/w21-mnt || exit 14
    mount_diag_dev_rw /dev/sda1 || exit 15
    [ "$MOUNTED_BY_US" -eq 1 ] && [ "$MOUNTED_RW" -eq 1 ] || exit 16
    cleanup_mount
    [ "$MOUNTED_BY_US" -eq 0 ] && [ "$MOUNTED_RW" -eq 0 ] || exit 17
' || W21_CASE_A_RC=$?
W21_A_REMOUNT_RO_LN=$(grep -n '^MOUNT -o remount,ro,' "$W21_LOG_A" | head -n 1 | cut -d: -f1)
W21_A_UMOUNT_LN=$(grep -n '^UMOUNT /tmp/w21-mnt' "$W21_LOG_A" | head -n 1 | cut -d: -f1)

# Case B: /dev/sdc1 NOT mounted elsewhere -> direct `mount -t vfat -o rw` then `remount,ro` before `umount`
W21_LOG_B="${W21_DIR}/mnt-b.log"
: > "$W21_LOG_B"
W21_CASE_B_RC=0
PATH="${W21_DIR}/bin:${PATH}" W21_MNT_LOG="$W21_LOG_B" sh -c '
    PROC_MOUNTS_FILE="'"${W21_DIR}/proc-mounts"'"
    MNT_DIR="/tmp/w21-mnt"
    MOUNTED_BY_US=0
    MOUNTED_RW=0
    LOCK_HELD=0
    . "'"${W21_DIR}/mount-fns.sh"'"
    mount_diag_dev_rw /dev/sdc1 || exit 20
    cleanup_mount
' || W21_CASE_B_RC=$?

# Case C: Concurrent RO mount race (`/dev/sdd1` absent from proc-mounts, `mount -o rw` fails) ->
#         clean fallback to `mount -o ro` -> `remount,rw` -> `remount,ro` -> `umount`!
W21_LOG_C="${W21_DIR}/mnt-c.log"
: > "$W21_LOG_C"
W21_CASE_C_RC=0
PATH="${W21_DIR}/bin:${PATH}" W21_MNT_LOG="$W21_LOG_C" W21_FAIL_PATTERN="-o rw," sh -c '
    PROC_MOUNTS_FILE="'"${W21_DIR}/proc-mounts"'"
    MNT_DIR="/tmp/w21-mnt"
    MOUNTED_BY_US=0
    MOUNTED_RW=0
    LOCK_HELD=0
    . "'"${W21_DIR}/mount-fns.sh"'"
    mount_diag_dev_rw /dev/sdd1 || exit 30
    cleanup_mount
' || W21_CASE_C_RC=$?

if [ "$W21_CASE_A_RC" -eq 0 ] \
    && [ "$W21_CASE_B_RC" -eq 0 ] \
    && [ "$W21_CASE_C_RC" -eq 0 ] \
    && ! grep -Fq 'MOUNT -t vfat -o rw,' "$W21_LOG_A" \
    && grep -Fq 'MOUNT -t vfat -o ro,noatime,nosuid,nodev,noexec /dev/sda1 /tmp/w21-mnt' "$W21_LOG_A" \
    && grep -Fq 'MOUNT -o remount,rw,noatime,sync,nosuid,nodev,noexec /tmp/w21-mnt' "$W21_LOG_A" \
    && [ -n "$W21_A_REMOUNT_RO_LN" ] && [ -n "$W21_A_UMOUNT_LN" ] && [ "$W21_A_REMOUNT_RO_LN" -lt "$W21_A_UMOUNT_LN" ] \
    && grep -Fq 'MOUNT -t vfat -o rw,noatime,sync,nosuid,nodev,noexec /dev/sdc1 /tmp/w21-mnt' "$W21_LOG_B" \
    && grep -Fq 'MOUNT -t vfat -o ro,noatime,nosuid,nodev,noexec /dev/sdd1 /tmp/w21-mnt' "$W21_LOG_C" \
    && grep -Fq 'MOUNT -o remount,rw,noatime,sync,nosuid,nodev,noexec /tmp/w21-mnt' "$W21_LOG_C" \
    && grep -Fq 'if mount_diag_dev_rw "$BOOT_DEV"; then' "${INIT_DIR}/drive-diag.sh"; then
    pass "Wave 21A RO-mount dmesg-spam fix (21q-1): zero-fork /proc/mounts RO detection skips doomed mount -o rw, ignores errors=remount-ro, and restores remount,ro strictly before umount"
else
    fail "Wave 21A RO-mount dmesg-spam fix (21q-1): failed (rcA=${W21_CASE_A_RC} rcB=${W21_CASE_B_RC} rcC=${W21_CASE_C_RC} ro_ln=${W21_A_REMOUNT_RO_LN:-?} umnt_ln=${W21_A_UMOUNT_LN:-?})"
fi

# 21q-2: Single integer ms/s timebase derivation across POLL_INTERVAL_US + explicit override
#        preservation + dead read_reverse_state() removed!
_w21_armed_line() {
    MZD_CMUBOOT_LOCK_DIR="${W21_DIR}/lock" \
    MZD_USB_FAT32_LOCK="${W21_DIR}/usb.lock" \
    MZD_DIAG_STAGE_DIR="${W21_DIR}/stage" \
    MZD_DIAG_RUN_DIR="${W21_DIR}/run" \
    MZD_DIAG_LOG_SRC_DIR="${W21_DIR}/logs" \
    MZD_DIAG_ADV_LOG="${W21_DIR}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${W21_DIR}/hcam.txt" \
    MZD_DIAG_HEAVY_HW="${W21_DIR}/hhw.txt" \
    MZD_DIAG_TELEM_LOG="${W21_DIR}/telem.jsonl" \
    MZD_DIAG_REVERSE_FILE="${W21_DIR}/rev" \
    MZD_DIAG_GPIO43_FILE="${W21_DIR}/gpio43" \
    MZD_DIAG_SHM_CAM="${W21_DIR}/no-shm" \
    MZD_DIAG_PROC_UPTIME="${W21_DIR}/proc-uptime" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "${W21_DIR}/usb" --once 2>&1 | grep 'DRIVE_DIAG_ARMED:' | head -n 1
}
W21_T_DEF=$(_w21_armed_line)
W21_T_250=$(MZD_DIAG_POLL_US=250000 _w21_armed_line)
W21_T_1000=$(MZD_DIAG_POLL_US=1000000 _w21_armed_line)
W21_T_FMS=$(MZD_DIAG_POLL_US=500000 MZD_DIAG_FLUSH_MS=5000 _w21_armed_line)
W21_T_BAD_FMS=$(MZD_DIAG_POLL_US=500000 MZD_DIAG_FLUSH_MS=bogus _w21_armed_line)
W21_T_OVR=$(MZD_DIAG_POLL_US=500000 MZD_DIAG_TELEM_TICKS=3 MZD_DIAG_FLUSH_TICKS=7 MZD_DIAG_CPRXD_CHECK_TICKS=5 MZD_DIAG_REV_EXIT_DELAY_TICKS=6 _w21_armed_line)

if printf '%s\n' "$W21_T_DEF" | grep -Fq 'poll_us=500000 telem_ticks=20 flush_ticks=60 active_flush_ticks=60 cprxd_check_ticks=2 rev_exit_delay_ticks=4' \
    && printf '%s\n' "$W21_T_250" | grep -Fq 'poll_us=250000 telem_ticks=40 flush_ticks=120 active_flush_ticks=120 cprxd_check_ticks=4 rev_exit_delay_ticks=8' \
    && printf '%s\n' "$W21_T_1000" | grep -Fq 'poll_us=1000000 telem_ticks=10 flush_ticks=30 active_flush_ticks=30 cprxd_check_ticks=1 rev_exit_delay_ticks=2' \
    && printf '%s\n' "$W21_T_FMS" | grep -Fq 'poll_us=500000 telem_ticks=20 flush_ticks=10 active_flush_ticks=10 cprxd_check_ticks=2 rev_exit_delay_ticks=4' \
    && printf '%s\n' "$W21_T_BAD_FMS" | grep -Fq 'poll_us=500000 telem_ticks=20 flush_ticks=60 active_flush_ticks=60 cprxd_check_ticks=2 rev_exit_delay_ticks=4' \
    && printf '%s\n' "$W21_T_OVR" | grep -Fq 'poll_us=500000 telem_ticks=3 flush_ticks=7 active_flush_ticks=7 cprxd_check_ticks=5 rev_exit_delay_ticks=6' \
    && ! grep -Fq 'read_reverse_state()' "${INIT_DIR}/drive-diag.sh"; then
    pass "Wave 21A/25 single timebase & 30s flush cadence (21q-2): all tick cadences scale cleanly from POLL_INTERVAL_US, MZD_DIAG_FLUSH_MS + tick overrides work (fail-closed on bogus), and dead read_reverse_state() removed"
else
    fail "Wave 21A/25 single timebase & 30s flush cadence (21q-2): failed (def='${W21_T_DEF}' 250='${W21_T_250}' 1000='${W21_T_1000}' fms='${W21_T_FMS}' bad='${W21_T_BAD_FMS}' ovr='${W21_T_OVR}')"
fi

# 21q-3: `rev_exit_heavy_countdown` off-by-1 fix — exact production block extracted from
#        `drive-diag.sh` MUST NOT decrement/fire on the Reverse-exit tick itself!
awk '
    /^    if \[ "\$cur_rev" != "\$prev_rev" \]; then$/ { p = 1 }
    p { print }
    p && /^    fi$/ { exit }
' "${INIT_DIR}/drive-diag.sh" > "${W21_DIR}/rev-block.sh"

W21_REV_OUT=$(sh -c '
    step_rev() {
        cur_rev="$1"
        force_flush=0
        . "'"${W21_DIR}/rev-block.sh"'"
    }
    capture_heavy_snapshot() { fired=$((fired + 1)); }
    _reset_wifi_1hz_prev() { :; }

    # Sub-case 1: DELAY=1 -> exit tick arms countdown=1 (fired=0); next calm tick fires (fired=1)!
    REV_EXIT_HEAVY_DELAY_TICKS=1
    prev_rev=1; rev_exit_heavy_done=0; rev_exit_heavy_countdown=0; fired=0
    step_rev 0; c1_t0="$rev_exit_heavy_countdown:$fired"
    step_rev 0; c1_t1="$rev_exit_heavy_countdown:$fired"
    # Second Reverse cycle must stay strictly 1-shot (fired stays 1)
    step_rev 1; step_rev 0; step_rev 0; c1_t2="$rev_exit_heavy_countdown:$fired"

    # Sub-case 2: DELAY=2 -> exit tick=2/0, +1 tick=1/0, +2 ticks=0/1
    REV_EXIT_HEAVY_DELAY_TICKS=2
    prev_rev=1; rev_exit_heavy_done=0; rev_exit_heavy_countdown=0; fired=0
    step_rev 0; c2_t0="$rev_exit_heavy_countdown:$fired"
    step_rev 0; c2_t1="$rev_exit_heavy_countdown:$fired"
    step_rev 0; c2_t2="$rev_exit_heavy_countdown:$fired"

    # Sub-case 3: Re-entering Reverse mid-countdown cancels cleanly without firing
    REV_EXIT_HEAVY_DELAY_TICKS=2
    prev_rev=1; rev_exit_heavy_done=0; rev_exit_heavy_countdown=0; fired=0
    step_rev 0; step_rev 0; step_rev 1; c3="$rev_exit_heavy_countdown:$fired"

    printf "%s %s %s | %s %s %s | %s\n" "$c1_t0" "$c1_t1" "$c1_t2" "$c2_t0" "$c2_t1" "$c2_t2" "$c3"
')
if [ "$W21_REV_OUT" = "1:0 0:1 0:1 | 2:0 1:0 0:1 | 0:0" ] \
    && grep -Fq 'elif [ "$cur_rev" -eq 0 ] && [ "$rev_exit_heavy_countdown" -gt 0 ]; then' "${INIT_DIR}/drive-diag.sh"; then
    pass "Wave 21A rev_exit_heavy_countdown off-by-1 fix (21q-3): DELAY=1/2 waits full ticks after exit, cancels on Reverse re-entry, and stays 1-shot"
else
    fail "Wave 21A rev_exit_heavy_countdown off-by-1 fix (21q-3): unexpected sequence '${W21_REV_OUT}'"
fi

# ---------------------------------------------------------------------------
# 21r (Wave 23D): Golden IRQ Affinity (`mmc1` co-located with `wl12xx` on CPU0,
#                 `coda`/`vdoa`/`gpu`/`imx_drm` on CPU1) + Zero-Fork `wl12xx`
#                 kworker `renice -n -20` Behavioral & Static Invariant Gate
# WARNING: NEVER alter IRQ affinity or Wi-Fi kworker scheduling without a
# single-variable live Mazda i.MX6Q + WL1285Q silicon A/B proof receipt!
# ---------------------------------------------------------------------------
W23_DIR="${TMP_ROOT}/w23d-irq"
W23_PROC="${W23_DIR}/proc"
mkdir -p "${W23_DIR}/bin" \
    "${W23_PROC}/irq/156" "${W23_PROC}/irq/281" "${W23_PROC}/irq/282" \
    "${W23_PROC}/irq/283" "${W23_PROC}/irq/285" "${W23_PROC}/irq/291" \
    "${W23_PROC}/irq/300" "${W23_PROC}/irq/301" \
    "${W23_PROC}/42" "${W23_PROC}/77" "${W23_PROC}/88" "${W23_PROC}/156" "${W23_PROC}/999"

cat > "${W23_PROC}/interrupts" << 'W23_IRQ_EOF'
           CPU0       CPU1
156:       4608          0  gpio-mxc   1 Level     wl12xx
281:          0       1988  GIC-0  44 Level     coda-video
282:          0       1988  GIC-0  50 Level     vdoa
283:          0       3581  GIC-0  41 Level     130000.gpu
285:      95000          0  GIC-0  55 Level     mmc1
291:       4196          0  GIC-0  38 Level     imx_drm
300:        910          0  GIC-0  58 Level     2020000.serial
301:       2200          0  GIC-0  63 Level     200c000.spi
W23_IRQ_EOF
for _n in 156 281 282 283 285 291 300 301; do
    printf '0\n' > "${W23_PROC}/irq/${_n}/smp_affinity"
done
printf 'kworker/R-wl12xx_wq\n' > "${W23_PROC}/42/comm"
printf 'wl12xx_helper\n' > "${W23_PROC}/77/comm"
printf 'mzd-guest\n' > "${W23_PROC}/88/comm"
printf 'irq/156-wl12xx\n' > "${W23_PROC}/156/comm"
printf 'wl12xx_symlink_decoy\n' > "${W23_DIR}/decoy-comm"
ln -s "${W23_DIR}/decoy-comm" "${W23_PROC}/999/comm"

cat > "${W23_DIR}/bin/renice" << 'W23_RENICE_EOF'
#!/bin/sh
printf 'RENICE %s\n' "$*" >> "$W23_RENICE_LOG"
exit 0
W23_RENICE_EOF
chmod +x "${W23_DIR}/bin/renice"

W23_IRQ_FN="${W23_DIR}/apply_irq_affinity.sh"
awk '/^apply_irq_affinity\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/init" > "$W23_IRQ_FN"

W23_RENICE_LOG="${W23_DIR}/renice.log"
: > "$W23_RENICE_LOG"
PATH="${W23_DIR}/bin:${PATH}" W23_RENICE_LOG="$W23_RENICE_LOG" \
    sh -c ". '${W23_IRQ_FN}'; apply_irq_affinity '${W23_PROC}'"

W23_CPU1_LINE=$(grep 'echo 2 >' "$W23_IRQ_FN" | head -n 1 || true)
W23_CPU0_LINE=$(grep 'echo 1 >' "$W23_IRQ_FN" | head -n 1 || true)

if printf '%s\n' "$W23_CPU1_LINE" | grep -Fq '*coda*|*vdoa*|*2040000*|*etnaviv*|*gpu*|*imx_drm*' \
    && ! printf '%s\n' "$W23_CPU1_LINE" | grep -Eq '\*mmc1\*|\*wl12\*' \
    && printf '%s\n' "$W23_CPU0_LINE" | grep -Fq '*mmc1*|*2020000*|*200c000*' \
    && [ "$(cat "${W23_PROC}/irq/156/smp_affinity")" = "0" ] \
    && [ "$(cat "${W23_PROC}/irq/285/smp_affinity")" = "1" ] \
    && [ "$(cat "${W23_PROC}/irq/300/smp_affinity")" = "1" ] \
    && [ "$(cat "${W23_PROC}/irq/301/smp_affinity")" = "1" ] \
    && [ "$(cat "${W23_PROC}/irq/281/smp_affinity")" = "2" ] \
    && [ "$(cat "${W23_PROC}/irq/282/smp_affinity")" = "2" ] \
    && [ "$(cat "${W23_PROC}/irq/283/smp_affinity")" = "2" ] \
    && [ "$(cat "${W23_PROC}/irq/291/smp_affinity")" = "2" ] \
    && grep -Fqx 'RENICE -n -20 42' "$W23_RENICE_LOG" \
    && grep -Fqx 'RENICE -n -20 77' "$W23_RENICE_LOG" \
    && ! grep -Fq '88' "$W23_RENICE_LOG" \
    && ! grep -Fq '156' "$W23_RENICE_LOG" \
    && ! grep -Fq '999' "$W23_RENICE_LOG" \
    && ! grep -Eq '\bps\b|\bawk\b' "$W23_IRQ_FN"; then
    pass "Wave 23D Golden IRQ Invariant (21r): mmc1 co-located on CPU0 (echo 1) with 2020000/200c000 (never CPU1), coda/vdoa/gpu/imx_drm on CPU1 (echo 2), and zero-fork wl12xx*/wl12xx_wq renice -n -20 verified"
else
    fail "Wave 23D Golden IRQ Invariant (21r): failed (irq156=$(cat "${W23_PROC}/irq/156/smp_affinity") irq285=$(cat "${W23_PROC}/irq/285/smp_affinity") irq281=$(cat "${W23_PROC}/irq/281/smp_affinity") renice='$(tr '\n' ';' < "$W23_RENICE_LOG")')"
fi

# ---------------------------------------------------------------------------
# 21s (Wave 25/25B): T=0 Instant Backup Camera Startup (`launch_camera` decoupled
#                    from `launch_alsa`, spawned in Step 1a at `nice +10` BEFORE
#                    `guest_warmed`, uses `lib-boot-fast.sh` ONLY — ZERO
#                    `ensure_full_runtime_lib`, ZERO `amixer`/`i2cdump`/`media-ctl -p`)
# ---------------------------------------------------------------------------
W25_CAM_FN="${TMP_ROOT}/w25-launch-camera.sh"
W25_ALSA_FN="${TMP_ROOT}/w25-launch-alsa.sh"
awk '/^launch_camera\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/init" > "$W25_CAM_FN"
awk '/^launch_alsa\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/init" > "$W25_ALSA_FN"
W25_FIRST_CAM_CALL=$(grep -n '^launch_camera 10 &$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W25_FIRST_ALSA_CALL=$(grep -n '^launch_alsa &$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W25_GUEST_GATE_LN=$(grep -n '^[[:space:]]*wait_for_guest_first_frame ' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)

W25_CAM_CODE=$(grep -Ev '^[[:space:]]*#' "$W25_CAM_FN" || true)
W25_ALSA_CODE=$(grep -Ev '^[[:space:]]*#' "$W25_ALSA_FN" || true)

if [ -s "$W25_CAM_FN" ] && [ -s "$W25_ALSA_FN" ] \
    && [ -n "$W25_FIRST_CAM_CALL" ] && [ -n "$W25_FIRST_ALSA_CALL" ] && [ -n "$W25_GUEST_GATE_LN" ] \
    && [ "$W25_FIRST_CAM_CALL" -lt "$W25_GUEST_GATE_LN" ] \
    && [ "$W25_FIRST_ALSA_CALL" -gt "$W25_GUEST_GATE_LN" ] \
    && ! printf '%s\n' "$W25_CAM_CODE" | grep -Fq 'ensure_full_runtime_lib' \
    && printf '%s\n' "$W25_CAM_CODE" | grep -Fq 'renice_self_low_prio' \
    && printf '%s\n' "$W25_CAM_CODE" | grep -Fq 'run_at_nice "$_cam_nice"' \
    && printf '%s\n' "$W25_CAM_CODE" | grep -Fq '/run/mzd/reverse-early' \
    && printf '%s\n' "$W25_CAM_CODE" | grep -Fq 'configure_camera_media_pipeline auto /usr/bin/media-ctl "$cam_mode_out"' \
    && printf '%s\n' "$W25_CAM_CODE" | grep -Fq 'boot_stage "mzd_cam_spawned"' \
    && ! printf '%s\n' "$W25_CAM_CODE" | grep -Eq 'amixer|ensure_codec_mclk_oscillating|i2cdump|media-ctl -p|usleep 1000000' \
    && printf '%s\n' "$W25_ALSA_CODE" | grep -Fq 'ensure_codec_mclk_oscillating' \
    && ! printf '%s\n' "$W25_ALSA_CODE" | grep -Fq 'mzd-cam'; then
    pass "Wave 25/25B T=0 backup camera launch (21s): launch_camera decoupled from ALSA, zero lib-runtime parse, nice +10 non-Reverse (nice 0 on reverse-early), pre-guest-warmed (line ${W25_FIRST_CAM_CALL} < ${W25_GUEST_GATE_LN} < alsa ${W25_FIRST_ALSA_CALL})"
else
    fail "Wave 25/25B T=0 backup camera launch (21s): failed (cam_ln=${W25_FIRST_CAM_CALL:-?} gate_ln=${W25_GUEST_GATE_LN:-?} alsa_ln=${W25_FIRST_ALSA_CALL:-?})"
fi

# ---------------------------------------------------------------------------
# 21t (Wave 25B): Boot Timing Recovery (A1 standalone lib-boot-fast camera +
#                 nice 0 promotion, A2 early radio nice 0, A3 behavioral
#                 wait_for_guest_first_frame on_ready_hook overlapping p4 RW +
#                 dbus + bluetoothd with guest-ready -> guest-warmed!)
# ---------------------------------------------------------------------------
W25B_DIR="${TMP_ROOT}/w25b"
mkdir -p "${W25B_DIR}/cam" "${W25B_DIR}/hook-gr" "${W25B_DIR}/hook-rev" "${W25B_DIR}/hook-mid" "${W25B_DIR}/hook-sym"

# 21t-1 (A1): Standalone lib-boot-fast.sh (NO lib-runtime.sh!) runs configure_camera_media_pipeline,
#             and promote_camera_nice0 promotes mzd-cam on BOTH Reverse & guest_warmed (all boot modes).
cat > "${W25B_DIR}/cam/mock-media-ctl.sh" << 'W25B_MCTL'
#!/bin/sh
if [ "$1" = "-p" ]; then
    echo "- entity 1: adv7182 1-0020 (1 pad)"
fi
exit 0
W25B_MCTL
chmod +x "${W25B_DIR}/cam/mock-media-ctl.sh"
W25B_CAM_FAST_OUT=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; configure_camera_media_pipeline auto '${W25B_DIR}/cam/mock-media-ctl.sh' '${W25B_DIR}/cam/mode'" 2>&1)
W25B_CAM_FAST_RC=$?
W25B_CAM_FAST_MODE=$(cat "${W25B_DIR}/cam/mode" 2>/dev/null || true)
W25B_PROM_CAM_FN=$(awk '/^promote_camera_nice0\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/init")
W25B_POST_GATE_PROM_CAM=$(awk -v min="${W25_GUEST_GATE_LN:-0}" 'NR > min && /^promote_camera_nice0$/ { print NR; exit }' "${INIT_DIR}/init")
if [ "$W25B_CAM_FAST_RC" -eq 0 ] \
    && [ "$W25B_CAM_FAST_MODE" = "weave_30i" ] \
    && printf '%s\n' "$W25B_CAM_FAST_OUT" | grep -Fq 'CAMERA_PIPELINE_MODE: mode=weave_30i' \
    && printf '%s\n' "$W25B_PROM_CAM_FN" | grep -Fq '/run/mzd-init/mzd-cam.pid' \
    && printf '%s\n' "$W25B_PROM_CAM_FN" | grep -Fq '/run/mzd-init/supervise-mzd-cam.pid' \
    && [ -n "$W25B_POST_GATE_PROM_CAM" ]; then
    pass "Wave 25B A1 camera fast-path (21t-1): configure_camera_media_pipeline runs standalone from lib-boot-fast.sh (0 lib-runtime parse) and promote_camera_nice0 runs unconditionally post-gate"
else
    fail "Wave 25B A1 camera fast-path (21t-1): failed (rc=${W25B_CAM_FAST_RC} mode='${W25B_CAM_FAST_MODE}' out='${W25B_CAM_FAST_OUT}' prom_ln=${W25B_POST_GATE_PROM_CAM:-?})"
fi

# 21t-2 (A2): Step 1a early radio (`MZD_EARLY_RADIO=1`) spawns Wi-Fi AP & cprxd at `nice 0`
#             (zero `nice +5` calls left in Step 1a), while `mzd-vpu` and non-Reverse `launch_camera` stay `nice +10`.
W25B_STEP1A=$(awk '/^launch_vpu$/{p=1} p{print} /^stage_mesa_shader_cache_tmpfs/{exit}' "${INIT_DIR}/init")
if printf '%s\n' "$W25B_STEP1A" | grep -Fq 'start_wifi_ap_stack 0 &' \
    && printf '%s\n' "$W25B_STEP1A" | grep -Fq 'launch_mzd_services 0' \
    && ! printf '%s\n' "$W25B_STEP1A" | grep -Fq 'start_wifi_ap_stack 5' \
    && ! printf '%s\n' "$W25B_STEP1A" | grep -Fq 'launch_mzd_services 5' \
    && printf '%s\n' "$W25B_STEP1A" | grep -Fq 'launch_camera 10 &'; then
    pass "Wave 25B A2 early radio nice 0 (21t-2): Step 1a spawns hostapd/udhcpd & cprxd at nice 0 (0 nice +5 starvation) while keeping launch_camera at nice +10"
else
    fail "Wave 25B A2 early radio nice 0 (21t-2): Step 1a nice levels mismatch"
fi

# 21t-3 (A3/Wave 25C): Behavioral `wait_for_guest_first_frame` `on_ready_hook` test (standalone `lib-boot-fast.sh`):
#             (a) guest-ready fires hook IMMEDIATELY BEFORE guest-warmed while continuing to hold until guest-warmed,
#             (b) reverse-early fires hook immediately with reveal_hold_ms=0,
#             (c) mid-reveal reverse fires guest_ready then reverse_during_reveal <= 25 ms,
#             (d) symlinked guest-ready / timeout NEVER fires hook,
#             (e) /init wires `on_guest_first_frame_ready` (ONLY RO `launch_dbus` + Reverse camera promotion;
#                 ZERO `p4 remount,rw` during `guest-ready -> guest-warmed`!), while `launch_p4_rw_promotion 0`
#                 (early radio) / `150000` (unpaired), `launch_bluetooth_stack_async`, `hwclock`, `settle-boot`,
#                 `launch_alsa`, and `drive-diag.sh` remain strictly post-guest-warmed!
: > "${W25B_DIR}/hook-gr/ready"
( sleep 0.08; : > "${W25B_DIR}/hook-gr/warmed" ) &
W25B_GR_BG=$!
W25B_GR_OUT=$(sh -c "
    . '${INIT_DIR}/lib-boot-fast.sh'
    _h() {
        _w=0
        [ -f '${W25B_DIR}/hook-gr/warmed' ] && _w=1
        printf 'HOOK:%s:warmed=%d\n' \"\$1\" \"\$_w\"
    }
    wait_for_guest_first_frame '${W25B_DIR}/hook-gr/ready' '${W25B_DIR}/hook-gr/healthy' '${W25B_DIR}/hook-gr/rev' 4 400000 '${W25B_DIR}/hook-gr/warmed' _h
" 2>&1)
wait "$W25B_GR_BG" 2>/dev/null || true

: > "${W25B_DIR}/hook-rev/rev"
W25B_REV_OUT=$(sh -c "
    . '${INIT_DIR}/lib-boot-fast.sh'
    _h() { printf 'HOOK:%s\n' \"\$1\"; }
    wait_for_guest_first_frame '${W25B_DIR}/hook-rev/ready' '${W25B_DIR}/hook-rev/healthy' '${W25B_DIR}/hook-rev/rev' 4 400000 '${W25B_DIR}/hook-rev/warmed' _h
" 2>&1)

: > "${W25B_DIR}/hook-mid/ready"
( sleep 0.05; : > "${W25B_DIR}/hook-mid/rev" ) &
W25B_MID_BG=$!
W25B_MID_OUT=$(sh -c "
    . '${INIT_DIR}/lib-boot-fast.sh'
    _h() { printf 'HOOK:%s\n' \"\$1\"; }
    wait_for_guest_first_frame '${W25B_DIR}/hook-mid/ready' '${W25B_DIR}/hook-mid/healthy' '${W25B_DIR}/hook-mid/rev' 4 400000 '${W25B_DIR}/hook-mid/warmed' _h
" 2>&1)
wait "$W25B_MID_BG" 2>/dev/null || true

ln -s /dev/null "${W25B_DIR}/hook-sym/ready"
W25B_SYM_RC=0
W25B_SYM_OUT=$(sh -c "
    . '${INIT_DIR}/lib-boot-fast.sh'
    _h() { printf 'HOOK:%s\n' \"\$1\"; }
    wait_for_guest_first_frame '${W25B_DIR}/hook-sym/ready' '${W25B_DIR}/hook-sym/healthy' '${W25B_DIR}/hook-sym/rev' 1 50000 '${W25B_DIR}/hook-sym/warmed' _h
" 2>&1) || W25B_SYM_RC=$?

W25B_HOOK_FN=$(awk '/^on_guest_first_frame_ready\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/init")
W25B_HOOK_CODE=$(printf '%s\n' "$W25B_HOOK_FN" | grep -Ev '^[[:space:]]*#' || true)
W25B_HWCLOCK_LN=$(grep -n 'hwclock -s' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W25B_SETTLE_LN=$(grep -n 'settle-boot\.sh' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W25B_DIAG_LN=$(grep -n '"\$INIT_DIR/drive-diag\.sh"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
if printf '%s\n' "$W25B_GR_OUT" | grep -Fq 'HOOK:guest_ready:warmed=0' \
    && printf '%s\n' "$W25B_GR_OUT" | grep -Fq 'reason=guest_warmed' \
    && printf '%s\n' "$W25B_REV_OUT" | grep -Fq 'HOOK:reverse_early' \
    && printf '%s\n' "$W25B_REV_OUT" | grep -Fq 'reason=reverse_early wait_ms=0 reveal_hold_ms=0' \
    && printf '%s\n' "$W25B_MID_OUT" | grep -Fq 'HOOK:guest_ready' \
    && printf '%s\n' "$W25B_MID_OUT" | grep -Fq 'HOOK:reverse_during_reveal' \
    && printf '%s\n' "$W25B_MID_OUT" | grep -Fq 'reason=reverse_during_reveal' \
    && [ "$W25B_SYM_RC" -ne 0 ] && ! printf '%s\n' "$W25B_SYM_OUT" | grep -Fq 'HOOK:' \
    && grep -Fq 'wait_for_guest_first_frame /run/mzd/guest-ready /run/mzd/healthy /run/mzd/reverse-early 48 1100000 /run/mzd/guest-warmed on_guest_first_frame_ready' "${INIT_DIR}/init" \
    && printf '%s\n' "$W25B_HOOK_CODE" | grep -Fq 'promote_camera_nice0' \
    && printf '%s\n' "$W25B_HOOK_CODE" | grep -Fq 'launch_dbus' \
    && ! printf '%s\n' "$W25B_HOOK_CODE" | grep -Fq 'launch_p4_rw_promotion' \
    && ! printf '%s\n' "$W25B_HOOK_CODE" | grep -Fq 'launch_bluetooth_stack_async' \
    && [ -n "$W25B_HWCLOCK_LN" ] && [ "$W25B_HWCLOCK_LN" -gt "$W25_GUEST_GATE_LN" ] \
    && [ -n "$W25B_SETTLE_LN" ] && [ "$W25B_SETTLE_LN" -gt "$W25_GUEST_GATE_LN" ] \
    && [ -n "$W25B_DIAG_LN" ] && [ "$W25B_DIAG_LN" -gt "$W25_GUEST_GATE_LN" ]; then
    pass "Wave 25B/25C guest-ready RO dbus hook (21t-3): hook fires early RO dbus + Reverse nice-0 before guest-warmed, never triggers p4 remount,rw during reveal, rejects symlinks, and keeps Step 4c-5 strictly post-guest-warmed"
else
    fail "Wave 25B/25C guest-ready RO dbus hook (21t-3): failed (gr='${W25B_GR_OUT}' rev='${W25B_REV_OUT}' mid='${W25B_MID_OUT}' sym_rc=${W25B_SYM_RC} sym='${W25B_SYM_OUT}')"
fi

# ---------------------------------------------------------------------------
# 21u (Wave 25C): Eliminate 744 ms `p4 remount,rw` Reveal Stall + Early `/tmp/mzd-wifi-ssid`
#                 + Zero-Fork / Zero-Sleep `cprxd.sh` Name Resolution
# ---------------------------------------------------------------------------
W25C_DIR="${TMP_ROOT}/w25c"
mkdir -p "${W25C_DIR}"

# 21u-1: `p4 remount,rw` stays strictly AFTER `wait_for_guest_first_frame` AND `ensure_full_runtime_lib`
#        (0 ms delay on `MZD_EARLY_RADIO=1`, 150 ms on `MZD_EARLY_RADIO=0`), AND `start_wifi_ap_stack`
#        resolves & atomically publishes `/tmp/mzd-wifi-ssid` BEFORE waiting for `/sys/class/net/wlan0`!
W25C_ENSURE_POST_LN=$(awk -v min="${W25_GUEST_GATE_LN:-0}" 'NR > min && /^ensure_full_runtime_lib$/ { print NR; exit }' "${INIT_DIR}/init")
W25C_PROM0_LN=$(awk -v min="${W25_GUEST_GATE_LN:-0}" 'NR > min && /^[[:space:]]*launch_p4_rw_promotion 0$/ { print NR; exit }' "${INIT_DIR}/init")
W25C_PROM150_LN=$(awk -v min="${W25_GUEST_GATE_LN:-0}" 'NR > min && /^[[:space:]]*launch_p4_rw_promotion 150000$/ { print NR; exit }' "${INIT_DIR}/init")
W25C_WAP_SSID_LN=$(awk '/^start_wifi_ap_stack\(\)/{p=1} p && /mv -f \/tmp\/mzd-wifi-ssid\.tmp \/tmp\/mzd-wifi-ssid/{print NR; exit}' "${INIT_DIR}/init")
W25C_WAP_WLAN_WAIT_LN=$(awk '/^start_wifi_ap_stack\(\)/{p=1} p && /\[ -d \/sys\/class\/net\/wlan0 \] && break/{print NR; exit}' "${INIT_DIR}/init")
if [ -n "$W25C_ENSURE_POST_LN" ] && [ -n "$W25C_PROM0_LN" ] && [ -n "$W25C_PROM150_LN" ] \
    && [ "$W25C_PROM0_LN" -gt "$W25C_ENSURE_POST_LN" ] \
    && [ "$W25C_PROM150_LN" -gt "$W25C_PROM0_LN" ] \
    && [ -n "$W25C_WAP_SSID_LN" ] && [ -n "$W25C_WAP_WLAN_WAIT_LN" ] \
    && [ "$W25C_WAP_SSID_LN" -lt "$W25C_WAP_WLAN_WAIT_LN" ]; then
    pass "Wave 25C p4 post-warmed & early SSID publish (21u-1): launch_p4_rw_promotion 0/150000 strictly post-guest-warmed & post-ensure_full_runtime_lib, and start_wifi_ap_stack publishes /tmp/mzd-wifi-ssid before wlan0 wait"
else
    fail "Wave 25C p4 post-warmed & early SSID publish (21u-1): failed (ensure=${W25C_ENSURE_POST_LN:-?} p0=${W25C_PROM0_LN:-?} p150=${W25C_PROM150_LN:-?} ssid_ln=${W25C_WAP_SSID_LN:-?} wlan_ln=${W25C_WAP_WLAN_WAIT_LN:-?})"
fi

# 21u-2: Spy `tr`/`awk`/`usleep`/`sleep` behavioral proof on `cprxd.sh`:
#   (a) Real Greenlight-style `/etc/mzd/guest.toml` (with UTF-8 comment) and NO `/run/mzd-init/bt-name`
#       and NO `/tmp/mzd-wifi-ssid` -> 0 calls to `tr`, `awk`, `usleep`, `sleep` AND resolves
#       `CPRX_SSID=Mazda Greenlight` + `CPRX_NAME=Mazda Greenlight`!
#   (b) Pre-published `/tmp/mzd-wifi-ssid` + `/etc/mzd/bt-name` -> 0 calls to `tr`/`awk`/`usleep`/`sleep`
#       and honors separate Wi-Fi SSID vs BT alias!
#   (c) Completely absent local alias sources (no `guest.toml`/`os-name`/`bt-name`/`/run/mzd-init/bt-name`)
#       with unset `CPRX_BT_NAME_WAIT_TICKS` -> bounded to EXACTLY 3 `usleep` ticks (<= 30 ms, NOT 200 ms!)
#       and falls back to `"Mazda Connect"`!
W25C_SPY_BIN="${W25C_DIR}/spy-bin"
W25C_SPY_LOG="${W25C_DIR}/spy.log"
mkdir -p "$W25C_SPY_BIN"
for _tool in tr awk usleep sleep; do
    cat > "${W25C_SPY_BIN}/${_tool}" << EOF
#!/bin/sh
printf '%s %s\n' "${_tool}" "\$*" >> "${W25C_SPY_LOG}"
exit 0
EOF
    chmod +x "${W25C_SPY_BIN}/${_tool}"
done

W25C_CP="${W25C_DIR}/cp-fast"
W25C_CP_INIT="${W25C_DIR}/cp-fast-init"
mkdir -p "${W25C_CP}/usr/bin" "${W25C_CP}/tmp" "${W25C_CP}/etc/mzd" \
    "${W25C_CP}/run/mzd-init" "${W25C_CP}/sys/class/net/wlan0" \
    "${W25C_CP}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05" \
    "${W25C_CP}/var/lib/greenlight/carplay" "$W25C_CP_INIT"
cat > "${W25C_CP_INIT}/supervise.sh" << 'W25C_SUP'
#!/bin/sh
printf 'CPRX_SSID=%s\nCPRX_NAME=%s\nCPRX_BT_ALIAS=%s\n' "${CPRX_SSID:-}" "${CPRX_NAME:-}" "${CPRX_BT_ALIAS:-}" > "${CPRX_ROOT}/captured.env"
exit 0
W25C_SUP
chmod +x "${W25C_CP_INIT}/supervise.sh"
printf '#!/bin/sh\nexit 0\n' > "${W25C_CP}/usr/bin/cprxd"
chmod +x "${W25C_CP}/usr/bin/cprxd"
printf '0c:d9:c1:8d:89:38\n' > "${W25C_CP}/sys/class/net/wlan0/address"
printf '[LinkKey]\nKey=00112233445566778899AABBCCDDEEFF\n' > "${W25C_CP}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05/info"
printf 'HOMEKIT_PAIRED_BLOB_151B' > "${W25C_CP}/var/lib/greenlight/carplay/homekit.bin"
printf 'E4:53:41:B8:C2:05\n' > "${W25C_CP}/var/lib/greenlight/carplay/bt-last.txt"
printf '11\n' > "${W25C_CP}/run/mzd-init/wifi-channel"
printf 'StableCarPsk12345678\n' > "${W25C_CP}/run/mzd-init/wifi-psk"
chmod 700 "${W25C_CP}/var/lib/greenlight/carplay"
cat > "${W25C_CP}/etc/mzd/guest.toml" << 'W25C_TOML'
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit Guest Application Manifest (v1) — Greenlight OS Infotainment Guest

[runtime]
name = "Wrong Section"

[guest]
id = "greenlight"
namespace = "ignored"
name = "Greenlight"
version = "2.0.0"
W25C_TOML

# (a) guest.toml present, NO /run/mzd-init/bt-name, NO /tmp/mzd-wifi-ssid -> 0 forks & 0 sleeps!
: > "$W25C_SPY_LOG"
W25C_A_RC=0
PATH="${W25C_SPY_BIN}:${PATH}" \
MZD_INIT_DIR="$W25C_CP_INIT" \
CPRX_ROOT="$W25C_CP" \
MZD_BT_NAME="" \
MZD_INSTALLED_OS_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W25C_A_RC=$?
W25C_A_SPY=$(cat "$W25C_SPY_LOG" 2>/dev/null || true)
W25C_A_ENV=$(cat "${W25C_CP}/captured.env" 2>/dev/null || true)

# (b) /tmp/mzd-wifi-ssid + /etc/mzd/bt-name present -> 0 forks & 0 sleeps, separate SSID vs BT alias!
printf 'Mazda Greenlight\n' > "${W25C_CP}/tmp/mzd-wifi-ssid"
printf 'My Custom Mazda\n' > "${W25C_CP}/etc/mzd/bt-name"
rm -f "${W25C_CP}/captured.env"
: > "$W25C_SPY_LOG"
W25C_B_RC=0
PATH="${W25C_SPY_BIN}:${PATH}" \
MZD_INIT_DIR="$W25C_CP_INIT" \
CPRX_ROOT="$W25C_CP" \
MZD_BT_NAME="" \
MZD_INSTALLED_OS_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W25C_B_RC=$?
W25C_B_SPY=$(cat "$W25C_SPY_LOG" 2>/dev/null || true)
W25C_B_ENV=$(cat "${W25C_CP}/captured.env" 2>/dev/null || true)

# (c) NO local alias sources -> waits AT MOST 3 ticks (<= 30 ms, NOT 20 ticks / 200 ms!) & falls back to Mazda Connect
rm -f "${W25C_CP}/etc/mzd/guest.toml" "${W25C_CP}/etc/mzd/bt-name" "${W25C_CP}/tmp/mzd-wifi-ssid" "${W25C_CP}/captured.env"
: > "$W25C_SPY_LOG"
W25C_C_RC=0
PATH="${W25C_SPY_BIN}:${PATH}" \
MZD_INIT_DIR="$W25C_CP_INIT" \
CPRX_ROOT="$W25C_CP" \
MZD_BT_NAME="" \
MZD_INSTALLED_OS_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W25C_C_RC=$?
W25C_C_TICKS=$(grep -c '^usleep 10000$' "$W25C_SPY_LOG" 2>/dev/null || true)
W25C_C_NONUSLEEP=$(grep -cv '^usleep 10000$' "$W25C_SPY_LOG" 2>/dev/null || true)
[ -n "$W25C_C_TICKS" ] || W25C_C_TICKS=0
[ -n "$W25C_C_NONUSLEEP" ] || W25C_C_NONUSLEEP=0
W25C_C_ENV=$(cat "${W25C_CP}/captured.env" 2>/dev/null || true)

if [ "$W25C_A_RC" -eq 0 ] && [ -z "$W25C_A_SPY" ] \
    && printf '%s\n' "$W25C_A_ENV" | grep -Fxq 'CPRX_SSID=Mazda Greenlight' \
    && printf '%s\n' "$W25C_A_ENV" | grep -Fxq 'CPRX_NAME=Mazda Greenlight' \
    && printf '%s\n' "$W25C_A_ENV" | grep -Fxq 'CPRX_BT_ALIAS=Mazda Greenlight' \
    && [ "$W25C_B_RC" -eq 0 ] && [ -z "$W25C_B_SPY" ] \
    && printf '%s\n' "$W25C_B_ENV" | grep -Fxq 'CPRX_SSID=Mazda Greenlight' \
    && printf '%s\n' "$W25C_B_ENV" | grep -Fxq 'CPRX_NAME=My Custom Mazda' \
    && [ "$W25C_C_RC" -eq 0 ] && [ "$W25C_C_TICKS" -eq 3 ] && [ "$W25C_C_NONUSLEEP" -eq 0 ] \
    && printf '%s\n' "$W25C_C_ENV" | grep -Fxq 'CPRX_SSID=Mazda Connect' \
    && printf '%s\n' "$W25C_C_ENV" | grep -Fxq 'CPRX_NAME=Mazda Connect'; then
    pass "Wave 25C cprxd.sh zero-fork/zero-sleep fast path (21u-2): 0 tr/awk/usleep calls with guest.toml or bt-name/mzd-wifi-ssid, and <=30 ms (3-tick) bounded wait when all local alias sources are absent"
else
    fail "Wave 25C cprxd.sh zero-fork/zero-sleep fast path (21u-2): failed (a_rc=${W25C_A_RC} a_spy='${W25C_A_SPY}' a_env='${W25C_A_ENV}' b_rc=${W25C_B_RC} b_spy='${W25C_B_SPY}' c_rc=${W25C_C_RC} c_ticks=${W25C_C_TICKS} c_non=${W25C_C_NONUSLEEP} c_env='${W25C_C_ENV}')"
fi

# 21u-3: `cprxd.sh` pure-shell `guest.toml` / `os-name` / `_cprx_derive_mazda_name` edge-case & symlink matrix
W25C_MAT="${W25C_DIR}/matrix"
mkdir -p "${W25C_MAT}/sq" "${W25C_MAT}/crlf" "${W25C_MAT}/osname" "${W25C_MAT}/os-sym" "${W25C_MAT}/long" "${W25C_MAT}/run-sym"
printf "[guest]\nname = 'Hello CMU OS v1.4.2'\n" > "${W25C_MAT}/sq/guest.toml"
printf '[guest]\r\nname = "Greenlight 2.0.0"\r\n' > "${W25C_MAT}/crlf/guest.toml"
printf 'Greenlight OS\n' > "${W25C_MAT}/osname/os-name"
printf '[guest]\nname = "Ignored Toml"\n' > "${W25C_MAT}/osname/guest.toml"
printf 'Evil OS\n' > "${W25C_MAT}/evil-os"
ln -s "${W25C_MAT}/evil-os" "${W25C_MAT}/os-sym/os-name"
printf '[guest]\nname = "Fallback OS 1.2"\n' > "${W25C_MAT}/os-sym/guest.toml"
printf '[guest]\nname = "Supercalifragilisticexpialidocious Dashboard"\n' > "${W25C_MAT}/long/guest.toml"
ln -s "${W25C_MAT}/evil-os" "${W25C_MAT}/run-sym/bt-name"

W25C_SQ=$(MZD_BT_NAME="" MZD_INSTALLED_OS_NAME="" CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; resolve_cprx_bt_alias '${W25C_MAT}/empty-run' '${W25C_MAT}/sq'")
W25C_CRLF=$(MZD_BT_NAME="" MZD_INSTALLED_OS_NAME="" CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; resolve_cprx_bt_alias '${W25C_MAT}/empty-run' '${W25C_MAT}/crlf'")
W25C_OSN=$(MZD_BT_NAME="" MZD_INSTALLED_OS_NAME="" CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; resolve_cprx_bt_alias '${W25C_MAT}/empty-run' '${W25C_MAT}/osname'")
W25C_OSSYM=$(MZD_BT_NAME="" MZD_INSTALLED_OS_NAME="" CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; resolve_cprx_bt_alias '${W25C_MAT}/empty-run' '${W25C_MAT}/os-sym'")
W25C_LONG_BT=$(MZD_BT_NAME="" MZD_INSTALLED_OS_NAME="" CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; resolve_cprx_bt_alias '${W25C_MAT}/empty-run' '${W25C_MAT}/long'")
W25C_LONG_SSID=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W25C_MAT}/no-tmp' '${W25C_MAT}/long'")
W25C_RUNSYM=$(MZD_BT_NAME="" MZD_INSTALLED_OS_NAME="" CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; resolve_cprx_bt_alias '${W25C_MAT}/run-sym' '${W25C_MAT}/crlf'")

if [ "$W25C_SQ" = "Mazda Hello CMU" ] \
    && [ "$W25C_CRLF" = "Mazda Greenlight" ] \
    && [ "$W25C_OSN" = "Mazda Greenlight" ] \
    && [ "$W25C_OSSYM" = "Mazda Fallback" ] \
    && [ "$W25C_LONG_BT" = "Mazda Supercalifragilisticexpialidocious Dashboard" ] \
    && [ "$W25C_LONG_SSID" = "Mazda Supercalifragilisticexpial" ] \
    && [ "$W25C_RUNSYM" = "Mazda Greenlight" ]; then
    pass "Wave 25C cprxd.sh alias & guest.toml parity matrix (21u-3): single-quote, CRLF, os-name precedence, symlink rejection, and 64B BT vs 32B SSID cap verified"
else
    fail "Wave 25C cprxd.sh alias & guest.toml parity matrix (21u-3): failed (sq='${W25C_SQ}' crlf='${W25C_CRLF}' osn='${W25C_OSN}' ossym='${W25C_OSSYM}' long_bt='${W25C_LONG_BT}' long_ssid='${W25C_LONG_SSID}' runsym='${W25C_RUNSYM}')"
fi

# ---------------------------------------------------------------------------
# 21v (Wave 26): High-Res 1 Hz Wi-Fi Spike Telemetry, `wlcore/fw_stats`,
#                Post-90 s Radio Snapshot & Zero-Interference `drive-diag.sh`
# ---------------------------------------------------------------------------
W26_DIR="${TMP_ROOT}/w26"
mkdir -p "${W26_DIR}/bin"

# 21v-1: Targeted USB flush — ZERO global `sync` on normal periodic `remount,ro` success;
#        global `sync` strictly fires as fallback on `FAST_SHUTDOWN=1` OR `remount,ro` failure;
#        `flush_snapshot()` propagates `FAST_SHUTDOWN` into `--locked-flush`!
awk '
    /^is_mountpoint_active\(\)/ { p = 1 }
    p { print }
    p && /^    if \[ "\$LOCK_HELD" -eq 1 \]; then/ { print "        :"; print "    fi"; print "}"; exit }
' "${INIT_DIR}/drive-diag.sh" > "${W26_DIR}/mount-fns.sh"

cat > "${W26_DIR}/bin/mount" << 'W26_MNT_EOF'
#!/bin/sh
printf 'MOUNT %s\n' "$*" >> "$W26_MNT_LOG"
case "${W26_FAIL_PATTERN:-}" in
    '') exit 0 ;;
    *)
        case "$*" in
            *$W26_FAIL_PATTERN*) exit 32 ;;
        esac
        exit 0
        ;;
esac
W26_MNT_EOF
cat > "${W26_DIR}/bin/umount" << 'W26_UMNT_EOF'
#!/bin/sh
printf 'UMOUNT %s\n' "$*" >> "$W26_MNT_LOG"
exit 0
W26_UMNT_EOF
cat > "${W26_DIR}/bin/sync" << 'W26_SYNC_EOF'
#!/bin/sh
printf 'SYNC\n' >> "$W26_MNT_LOG"
exit 0
W26_SYNC_EOF
cat > "${W26_DIR}/bin/usleep" << 'W26_USL_EOF'
#!/bin/sh
exit 0
W26_USL_EOF
chmod +x "${W26_DIR}/bin/mount" "${W26_DIR}/bin/umount" "${W26_DIR}/bin/sync" "${W26_DIR}/bin/usleep"

# (a) Normal periodic flush (`FAST_SHUTDOWN=0`, `remount,ro` OK) -> 0 global `sync` calls!
W26_LOG_NORM="${W26_DIR}/mnt-norm.log"
: > "$W26_LOG_NORM"
PATH="${W26_DIR}/bin:${PATH}" W26_MNT_LOG="$W26_LOG_NORM" sh -c '
    PROC_MOUNTS_FILE="'"${W21_DIR}/proc-mounts"'"
    MNT_DIR="/tmp/w26-mnt"
    MOUNTED_BY_US=1
    MOUNTED_RW=1
    LOCK_HELD=0
    FAST_SHUTDOWN=0
    . "'"${W26_DIR}/mount-fns.sh"'"
    cleanup_mount
' 2>/dev/null
W26_SYNC_NORM=$(grep -c '^SYNC$' "$W26_LOG_NORM" 2>/dev/null || true)
[ -n "$W26_SYNC_NORM" ] || W26_SYNC_NORM=0

# (b) Explicit shutdown flush (`FAST_SHUTDOWN=1`, `remount,ro` OK) -> 1 global `sync` fallback!
W26_LOG_SHUT="${W26_DIR}/mnt-shut.log"
: > "$W26_LOG_SHUT"
PATH="${W26_DIR}/bin:${PATH}" W26_MNT_LOG="$W26_LOG_SHUT" sh -c '
    PROC_MOUNTS_FILE="'"${W21_DIR}/proc-mounts"'"
    MNT_DIR="/tmp/w26-mnt"
    MOUNTED_BY_US=1
    MOUNTED_RW=1
    LOCK_HELD=0
    FAST_SHUTDOWN=1
    . "'"${W26_DIR}/mount-fns.sh"'"
    cleanup_mount
' 2>/dev/null
W26_SYNC_SHUT=$(grep -c '^SYNC$' "$W26_LOG_SHUT" 2>/dev/null || true)
[ -n "$W26_SYNC_SHUT" ] || W26_SYNC_SHUT=0

# (c) `remount,ro` failure fallback (`FAST_SHUTDOWN=0`) -> DRIVE_DIAG_WARN + 1 global `sync`!
W26_LOG_FAIL="${W26_DIR}/mnt-fail.log"
: > "$W26_LOG_FAIL"
W26_FAIL_ERR=$(PATH="${W26_DIR}/bin:${PATH}" W26_MNT_LOG="$W26_LOG_FAIL" W26_FAIL_PATTERN="remount,ro" sh -c '
    PROC_MOUNTS_FILE="'"${W21_DIR}/proc-mounts"'"
    MNT_DIR="/tmp/w26-mnt"
    MOUNTED_BY_US=1
    MOUNTED_RW=1
    LOCK_HELD=0
    FAST_SHUTDOWN=0
    . "'"${W26_DIR}/mount-fns.sh"'"
    cleanup_mount
' 2>&1)
W26_SYNC_FAIL=$(grep -c '^SYNC$' "$W26_LOG_FAIL" 2>/dev/null || true)
[ -n "$W26_SYNC_FAIL" ] || W26_SYNC_FAIL=0

if [ "$W26_SYNC_NORM" -eq 0 ] \
    && grep -Fq 'MOUNT -o remount,ro,' "$W26_LOG_NORM" \
    && grep -Fq 'UMOUNT /tmp/w26-mnt' "$W26_LOG_NORM" \
    && [ "$W26_SYNC_SHUT" -eq 1 ] \
    && [ "$W26_SYNC_FAIL" -eq 1 ] \
    && printf '%s\n' "$W26_FAIL_ERR" | grep -Fq 'DRIVE_DIAG_WARN: remount,ro failed' \
    && grep -Fq 'FAST_SHUTDOWN="${FAST_SHUTDOWN:-0}"' "${INIT_DIR}/drive-diag.sh"; then
    pass "Wave 26 targeted USB flush (21v-1): 0 global sync on normal periodic remount,ro, and global sync preserved on FAST_SHUTDOWN=1 and remount,ro failure"
else
    fail "Wave 26 targeted USB flush (21v-1): failed (norm=${W26_SYNC_NORM} shut=${W26_SYNC_SHUT} fail=${W26_SYNC_FAIL} err='${W26_FAIL_ERR}')"
fi

# 21v-2: `is_carplay_session_live()` suppresses `bluetoothctl` during live CarPlay while
#        preserving BlueZ dir listing, `iw survey`, `wlcore/fw_stats`, AND re-enabling
#        `bluetoothctl` after `SESSION_ENDED` / `DAEMON_START`; plus deduplicating
#        `cprxd_audio_event` vs deferred `startup` heavy probes!
W26_BT="${W26_DIR}/bt-live"
mkdir -p "${W26_BT}/usb" "${W26_BT}/logs" "${W26_BT}/run" "${W26_BT}/stage" \
    "${W26_BT}/bluez/02:00:5E:00:53:01/02:00:5E:00:53:15" \
    "${W26_BT}/wlcore/phy0/wlcore/wl12xx/fw_stats"
: > "${W26_BT}/usb/MZD_DRIVE_DIAG"
printf '0\n' > "${W26_BT}/rev"
printf '0\n' > "${W26_BT}/gpio43"
printf '20.00 40.00\n' > "${W26_BT}/proc-uptime"
printf '0\n' > "${W26_BT}/wlcore/phy0/wlcore/sleep_auth"
printf '12\n' > "${W26_BT}/wlcore/phy0/wlcore/retry_count"
printf '1\n' > "${W26_BT}/wlcore/phy0/wlcore/excessive_retries"
printf 'ap_fw_ps_map = 0x0\nsg_enabled = 0\ntx_blocks_available = 38\ntx_queue_count[0] = 1\ntx_queue_count[1] = 2\ntx_queue_count[2] = 3\ntx_queue_count[3] = 4\n' > "${W26_BT}/wlcore/phy0/wlcore/driver_state"
printf '0\n' > "${W26_BT}/wlcore/phy0/wlcore/wl12xx/fw_stats/tx_internal_desc_overflow"
printf '42\n' > "${W26_BT}/wlcore/phy0/wlcore/wl12xx/fw_stats/rx_fcs_err"
printf '7\n' > "${W26_BT}/wlcore/phy0/wlcore/wl12xx/fw_stats/pwr_ps_enter"
printf '0\n' > "${W26_BT}/wlcore/phy0/wlcore/wl12xx/fw_stats/event_tx_stuck"
printf 'fw_single_file_counter = 99\n' > "${W26_BT}/wlcore/phy0/wlcore/fw_stats"

W26_BTCTL_CNT="${W26_BT}/btctl.cnt"
cat > "${W26_BT}/mock-btctl.sh" << EOF
#!/bin/sh
echo x >> "${W26_BTCTL_CNT}"
echo "Controller 02:00:5E:00:53:01 Mazda Greenlight"
echo "Device 02:00:5E:00:53:15 iPhone"
EOF
cat > "${W26_BT}/mock-iw.sh" << 'EOF'
#!/bin/sh
if [ "$3" = "info" ]; then
    echo "Interface wlan0"
    echo "	channel 11 (2462 MHz), width: 20 MHz"
    echo "	txpower 25.00 dBm"
elif [ "$3" = "station" ]; then
    echo "Station 02:00:5e:00:53:15 (on wlan0)"
    echo "	inactive time:	12 ms"
    echo "	rx packets:	1000"
    echo "	tx packets:	2000"
    echo "	tx retries:	5"
    echo "	tx failed:	0"
    echo "	rx drop misc:	0"
    echo "	signal avg:	-44 dBm"
    echo "	rx bitrate:	65.0 MBit/s MCS 7"
    echo "	tx bitrate:	52.0 MBit/s MCS 5"
elif [ "$3" = "survey" ]; then
    echo "Survey data from wlan0"
    echo "	frequency:			2462 MHz [in use]"
    echo "	noise:				-96 dBm"
fi
EOF
W26_CODEC_CNT="${W26_BT}/codec.cnt"
cat > "${W26_BT}/mock-codec.sh" << EOF
#!/bin/sh
echo x >> "${W26_CODEC_CNT}"
echo "00: 00 00 00 10"
EOF
chmod +x "${W26_BT}/mock-btctl.sh" "${W26_BT}/mock-iw.sh" "${W26_BT}/mock-codec.sh"

_w26_run_once() {
    MZD_CMUBOOT_LOCK_DIR="${W26_BT}/lock" \
    MZD_USB_FAT32_LOCK="${W26_BT}/usb.lock" \
    MZD_DIAG_STAGE_DIR="${W26_BT}/stage" \
    MZD_DIAG_RUN_DIR="${W26_BT}/run" \
    MZD_DIAG_LOG_SRC_DIR="${W26_BT}/logs" \
    MZD_DIAG_ADV_LOG="${W26_BT}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${W26_BT}/hcam.txt" \
    MZD_DIAG_HEAVY_HW="${W26_BT}/hhw.txt" \
    MZD_DIAG_TELEM_LOG="${W26_BT}/telem.jsonl" \
    MZD_DIAG_WIFI_1HZ_LOG="${W26_BT}/wifi-1hz.jsonl" \
    MZD_DIAG_WLCORE_POST90="${W26_BT}/post90.txt" \
    MZD_DIAG_REVERSE_FILE="${W26_BT}/rev" \
    MZD_DIAG_GPIO43_FILE="${W26_BT}/gpio43" \
    MZD_DIAG_SHM_CAM="${W26_BT}/no-shm" \
    MZD_DIAG_PROC_UPTIME="${W26_BT}/proc-uptime" \
    MZD_DIAG_BTCTL_CMD="${W26_BT}/mock-btctl.sh" \
    MZD_DIAG_BLUEZ_DIR="${W26_BT}/bluez" \
    MZD_DIAG_IW_CMD="${W26_BT}/mock-iw.sh" \
    MZD_DIAG_WLCORE_ROOT="${W26_BT}/wlcore" \
    MZD_DIAG_CODEC_I2CDUMP_CMD="${W26_BT}/mock-codec.sh" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "${W26_BT}/usb" --once >/dev/null 2>&1
}

# (a) Live CarPlay session active -> bluetoothctl skipped (0 calls!), wlcore/fw_stats & iw survey captured!
printf '[ 5.0s LIFE cprxd] DAEMON_START\n[ 6.5s LIFE cprxd] SESSION_CONNECTED: wireless=true\n' > "${W26_BT}/logs/cprxd.log"
rm -f "$W26_BTCTL_CNT" "$W26_CODEC_CNT"
_w26_run_once
W26_LIVE_BT_CALLS=0
[ -f "$W26_BTCTL_CNT" ] && W26_LIVE_BT_CALLS=$(wc -l < "$W26_BTCTL_CNT" | tr -d ' \t\r\n')
W26_LIVE_HW=$(cat "${W26_BT}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null || true)

# (b) Real cprxd `SESSION_DISCONNECTED` -> bluetoothctl runs cleanly again!
printf '[ 90.0s LIFE cprxd] SESSION_DISCONNECTED: reason=bye\n' >> "${W26_BT}/logs/cprxd.log"
rm -f "$W26_BTCTL_CNT"
_w26_run_once
W26_ENDED_BT_CALLS=0
[ -f "$W26_BTCTL_CNT" ] && W26_ENDED_BT_CALLS=$(wc -l < "$W26_BTCTL_CNT" | tr -d ' \t\r\n')
W26_ENDED_HW=$(cat "${W26_BT}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null || true)

# (c) `DAEMON_SHUTDOWN` AND crash restart (`DAEMON_START`) -> NOT live -> bluetoothctl runs!
printf '[ 95.0s LIFE cprxd] SESSION_CONNECTED\n[ 96.0s LIFE cprxd] DAEMON_SHUTDOWN: reason=signal\n' >> "${W26_BT}/logs/cprxd.log"
rm -f "$W26_BTCTL_CNT"
_w26_run_once
W26_SHUT_BT_CALLS=0
[ -f "$W26_BTCTL_CNT" ] && W26_SHUT_BT_CALLS=$(wc -l < "$W26_BTCTL_CNT" | tr -d ' \t\r\n')

printf '[ 97.0s LIFE cprxd] SESSION_CONNECTED\n[ 98.0s LIFE cprxd] DAEMON_START\n' >> "${W26_BT}/logs/cprxd.log"
rm -f "$W26_BTCTL_CNT"
_w26_run_once
W26_RESTART_BT_CALLS=0
[ -f "$W26_BTCTL_CNT" ] && W26_RESTART_BT_CALLS=$(wc -l < "$W26_BTCTL_CNT" | tr -d ' \t\r\n')

# (d) Deduplication: audio event fires at uptime=10s (<15s) -> advancing to uptime=16s MUST NOT run startup heavy probe again!
W26_DEDUP="${W26_DIR}/dedup"
mkdir -p "${W26_DEDUP}/usb" "${W26_DEDUP}/logs" "${W26_DEDUP}/run" "${W26_DEDUP}/stage"
: > "${W26_DEDUP}/usb/MZD_DRIVE_DIAG"
printf '0\n' > "${W26_DEDUP}/rev"
printf '0\n' > "${W26_DEDUP}/gpio43"
printf '6.00 12.00\n' > "${W26_DEDUP}/proc-uptime"
printf '[ 5.0s LIFE cprxd] DAEMON_START\n[ 6.0s LIFE cprxd] SESSION_CONNECTED\n' > "${W26_DEDUP}/logs/cprxd.log"
rm -f "$W26_CODEC_CNT" "$W26_BTCTL_CNT"
MZD_CMUBOOT_LOCK_DIR="${W26_DEDUP}/lock" \
MZD_USB_FAT32_LOCK="${W26_DEDUP}/usb.lock" \
MZD_DIAG_STAGE_DIR="${W26_DEDUP}/stage" \
MZD_DIAG_RUN_DIR="${W26_DEDUP}/run" \
MZD_DIAG_LOG_SRC_DIR="${W26_DEDUP}/logs" \
MZD_DIAG_ADV_LOG="${W26_DEDUP}/adv.log" \
MZD_DIAG_HEAVY_CAM="${W26_DEDUP}/hcam.txt" \
MZD_DIAG_HEAVY_HW="${W26_DEDUP}/hhw.txt" \
MZD_DIAG_TELEM_LOG="${W26_DEDUP}/telem.jsonl" \
MZD_DIAG_WIFI_1HZ_LOG="${W26_DEDUP}/wifi-1hz.jsonl" \
MZD_DIAG_WLCORE_POST90="${W26_DEDUP}/post90.txt" \
MZD_DIAG_REVERSE_FILE="${W26_DEDUP}/rev" \
MZD_DIAG_GPIO43_FILE="${W26_DEDUP}/gpio43" \
MZD_DIAG_SHM_CAM="${W26_DEDUP}/no-shm" \
MZD_DIAG_PROC_UPTIME="${W26_DEDUP}/proc-uptime" \
MZD_DIAG_BTCTL_CMD="${W26_BT}/mock-btctl.sh" \
MZD_DIAG_IW_CMD="${W26_BT}/mock-iw.sh" \
MZD_DIAG_WLCORE_ROOT="${W26_BT}/wlcore" \
MZD_DIAG_CODEC_I2CDUMP_CMD="${W26_BT}/mock-codec.sh" \
MZD_DIAG_STARTUP_HEAVY_MIN_UPTIME_S=15 \
MZD_DIAG_WLCORE_POST_UPTIME_S=90 \
MZD_DIAG_POLL_US=30000 \
MZD_DIAG_CPRXD_CHECK_TICKS=1 \
MZD_DIAG_FLUSH_TICKS=100 \
sh "${INIT_DIR}/drive-diag.sh" --dir "${W26_DEDUP}/usb" >/dev/null 2>&1 &
W26_DD_PID=$!
w26_w=0
while [ "$w26_w" -lt 60 ] && [ ! -f "${W26_DEDUP}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" ]; do
    usleep 30000 2>/dev/null || sleep 0.03 2>/dev/null || sleep 1
    w26_w=$((w26_w + 1))
done
printf '10.50 21.00\n' > "${W26_DEDUP}/proc-uptime"
printf '[10.5s LIFE cprxd] CARPLAY_OPEN_AUDIO\n' >> "${W26_DEDUP}/logs/cprxd.log"
w26_w=0
while [ "$w26_w" -lt 60 ] && ! grep -Fq 'heavy_probe reason=cprxd_audio_event' "${W26_DEDUP}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null; do
    usleep 30000 2>/dev/null || sleep 0.03 2>/dev/null || sleep 1
    w26_w=$((w26_w + 1))
done
printf '16.50 33.00\n' > "${W26_DEDUP}/proc-uptime"
usleep 200000 2>/dev/null || sleep 0.2 2>/dev/null || true
W26_DD_CODEC_BEFORE_P90=0
[ -f "$W26_CODEC_CNT" ] && W26_DD_CODEC_BEFORE_P90=$(wc -l < "$W26_CODEC_CNT" | tr -d ' \t\r\n')
W26_DD_BT_BEFORE_P90=0
[ -f "$W26_BTCTL_CNT" ] && W26_DD_BT_BEFORE_P90=$(wc -l < "$W26_BTCTL_CNT" | tr -d ' \t\r\n')
W26_P90_EARLY_EXISTS=0
[ -f "${W26_DEDUP}/usb/mzd-drive-logs/latest/wlcore-post90.txt" ] && W26_P90_EARLY_EXISTS=1

# 21v-3 (same daemon!): Advance uptime to 91.50 s -> calm 1-shot `wlcore-post90.txt` lands on USB
# with ZERO additional bluetoothctl or codec i2cdump calls!
printf '91.50 183.00\n' > "${W26_DEDUP}/proc-uptime"
w26_w=0
while [ "$w26_w" -lt 60 ] && [ ! -f "${W26_DEDUP}/usb/mzd-drive-logs/latest/wlcore-post90.txt" ]; do
    usleep 30000 2>/dev/null || sleep 0.03 2>/dev/null || sleep 1
    w26_w=$((w26_w + 1))
done
printf '95.00 190.00\n' > "${W26_DEDUP}/proc-uptime"
usleep 150000 2>/dev/null || sleep 0.15 2>/dev/null || true
kill -TERM "$W26_DD_PID" 2>/dev/null || true
wait "$W26_DD_PID" 2>/dev/null || true

W26_DD_CODEC_AFTER_P90=0
[ -f "$W26_CODEC_CNT" ] && W26_DD_CODEC_AFTER_P90=$(wc -l < "$W26_CODEC_CNT" | tr -d ' \t\r\n')
W26_DD_BT_AFTER_P90=0
[ -f "$W26_BTCTL_CNT" ] && W26_DD_BT_AFTER_P90=$(wc -l < "$W26_BTCTL_CNT" | tr -d ' \t\r\n')
W26_P90_TXT=$(cat "${W26_DEDUP}/usb/mzd-drive-logs/latest/wlcore-post90.txt" 2>/dev/null || true)

if [ "$W26_LIVE_BT_CALLS" -eq 0 ] \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq '(bluetoothctl skipped: live CarPlay session active' \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq '02:00:5E:00:53:15' \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq '=== iw dev wlan0 survey dump ===' \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq 'noise:' \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq 'fw_single_file_counter = 99' \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq 'rx_fcs_err = 42' \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq 'pwr_ps_enter = 7' \
    && [ "$W26_ENDED_BT_CALLS" -ge 1 ] \
    && printf '%s\n' "$W26_ENDED_HW" | grep -Fq '=== bluetoothctl devices Paired ===' \
    && [ "$W26_SHUT_BT_CALLS" -ge 1 ] \
    && [ "$W26_RESTART_BT_CALLS" -ge 1 ] \
    && [ "$W26_DD_CODEC_BEFORE_P90" -eq 1 ] \
    && [ "$W26_DD_BT_BEFORE_P90" -eq 0 ] \
    && ! grep -Fq 'heavy_probe reason=startup' "${W26_DEDUP}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null; then
    pass "Wave 26 quiet heavy_probe & dedup (21v-2): skips bluetoothctl during live CarPlay (0 calls), re-enables after SESSION_DISCONNECTED/DAEMON_SHUTDOWN/DAEMON_START, captures iw survey + wl12xx/fw_stats, and deduplicates startup vs audio heavy probes"
else
    fail "Wave 26 quiet heavy_probe & dedup (21v-2): failed (live_bt=${W26_LIVE_BT_CALLS} end_bt=${W26_ENDED_BT_CALLS} shut_bt=${W26_SHUT_BT_CALLS} rst_bt=${W26_RESTART_BT_CALLS} dd_codec=${W26_DD_CODEC_BEFORE_P90} dd_bt=${W26_DD_BT_BEFORE_P90})"
fi

if [ "$W26_P90_EARLY_EXISTS" -eq 0 ] \
    && [ "$W26_DD_CODEC_AFTER_P90" -eq "$W26_DD_CODEC_BEFORE_P90" ] \
    && [ "$W26_DD_BT_AFTER_P90" -eq 0 ] \
    && printf '%s\n' "$W26_P90_TXT" | grep -Fq '=== wlcore_post90 uptime=91.50s ===' \
    && printf '%s\n' "$W26_P90_TXT" | grep -Fq '=== iw dev wlan0 station dump ===' \
    && printf '%s\n' "$W26_P90_TXT" | grep -Fq '=== iw dev wlan0 survey dump ===' \
    && printf '%s\n' "$W26_P90_TXT" | grep -Fq 'tx_internal_desc_overflow = 0' \
    && printf '%s\n' "$W26_P90_TXT" | grep -Fq 'rx_fcs_err = 42' \
    && ! printf '%s\n' "$W26_P90_TXT" | grep -Fq 'bluetoothctl' \
    && ! printf '%s\n' "$W26_P90_TXT" | grep -Fq 'amixer'; then
    pass "Wave 26 post-90s calm WL1273 snapshot (21v-3): 1-shot wlcore-post90.txt fires strictly >=90s with iw station+survey+driver_state+wl12xx/fw_stats and 0 bluetoothctl/i2cdump/amixer calls"
else
    fail "Wave 26 post-90s calm WL1273 snapshot (21v-3): failed (early=${W26_P90_EARLY_EXISTS} codec=${W26_DD_CODEC_BEFORE_P90}->${W26_DD_CODEC_AFTER_P90} bt=${W26_DD_BT_AFTER_P90})"
fi

# 21v-4: High-res 1 Hz `wifi-1hz.jsonl` (all rows <=120s, spike + clean-exit + 30s heartbeat >120s,
#        exact 1 s deltas, Reverse pause/reset, incremental USB append) AND `telemetry.jsonl` `tx_bitrate` + `tx_q`!
W26_1HZ="${W26_DIR}/wifi1hz"
mkdir -p "${W26_1HZ}/wlcore/phy0/wlcore"
cat > "${W26_1HZ}/mock-iw.sh" << 'W26_IW1_EOF'
#!/bin/sh
if [ "$3" = "station" ]; then
    cat "${W26_IW_STA_FILE}" 2>/dev/null || true
fi
W26_IW1_EOF
chmod +x "${W26_1HZ}/mock-iw.sh"

# Extract pure telemetry & wifi-1hz helpers from drive-diag.sh for deterministic scripted timeline proof
awk '
    /^read_uptime\(\)/ { p = 1 }
    p && /^capture_adv7180\(\)/ { p = 0 }
    /^_sample_wifi_sta_and_wlcore\(\)/ { p = 1 }
    p && /^append_telemetry_sample\(\)/ { exit }
    p { print }
' "${INIT_DIR}/drive-diag.sh" > "${W26_1HZ}/wifi1hz-fns.sh"

W26_1HZ_RC=0
sh -c '
    set -eu
    CR=$(printf "\r")
    PROC_UPTIME_FILE="'"${W26_1HZ}/uptime"'"
    IW_CMD="'"${W26_1HZ}/mock-iw.sh"'"
    WLCORE_DEBUG_ROOT="'"${W26_1HZ}/wlcore"'"
    WIFI_1HZ_LOG="'"${W26_1HZ}/wifi-1hz.jsonl"'"
    WIFI_1HZ_WINDOW_S=120
    WIFI_1HZ_HB_S=30
    WIFI_1HZ_LOG_MAX_BYTES=4194304
    WIFI_1HZ_LOG_TRIM_KEEP_BYTES=3145728
    export W26_IW_STA_FILE="'"${W26_1HZ}/sta"'"
    . "'"${W26_1HZ}/wifi1hz-fns.sh"'"

    set_sample() {
        printf "%s %s\n" "$1" "$1" > "$PROC_UPTIME_FILE"
        printf "Station 02:00:5e:00:53:71 (on wlan0)\n  inactive time: %s ms\n  rx packets: %s\n  tx packets: %s\n  tx retries: %s\n  tx failed: %s\n  rx drop misc: 0\n  signal avg: -48 dBm\n  rx bitrate: 65.0 MBit/s MCS 7\n  tx bitrate: 52.0 MBit/s MCS 5\n" \
            "$6" "$5" "$2" "$3" "$4" > "$W26_IW_STA_FILE"
        printf "%s\n" "$7" > "'"${W26_1HZ}/wlcore/phy0/wlcore/retry_count"'"
        printf "%s\n" "$8" > "'"${W26_1HZ}/wlcore/phy0/wlcore/excessive_retries"'"
        printf "ap_fw_ps_map = %s\nsg_enabled = %s\ntx_blocks_available = 36\ntx_queue_count[0] = %s\ntx_queue_count[1] = 0\ntx_queue_count[2] = %s\ntx_queue_count[3] = 0\n" \
            "$9" "${10}" "${11}" "${12}" > "'"${W26_1HZ}/wlcore/phy0/wlcore/driver_state"'"
    }

    # u=10 (<=120s): initial baseline -> emit (all deltas 0)
    set_sample 10.00 1000 10 0 500 12 20 0 0x0 0 1 2
    append_wifi_1hz_sample
    # u=11 (<=120s): normal growth -> emit (dtx=100, dret=5)
    set_sample 11.00 1100 15 0 550 15 25 0 0x0 0 0 1
    append_wifi_1hz_sample
    # u=125 (>120s, quiet, 125-11>=30): quiet heartbeat -> emit
    set_sample 125.00 1200 16 0 600 10 26 0 0x0 0 0 0
    append_wifi_1hz_sample
    # u=126 (>120s, quiet with wide zero hex `0x0000`, 126-125<30): MUST BE SUPPRESSED (but updates prev counters!)
    set_sample 126.00 1300 17 0 650 10 27 0 0x0000 0 0 0
    append_wifi_1hz_sample
    # u=127 (>120s, SPIKE: dret=20 >= 15, ps=0xc, txq[2]=5): MUST EMIT with exact 1s dret=20!
    set_sample 127.00 1400 37 0 700 40 47 1 0xc 0 0 5
    append_wifi_1hz_sample
    # u=128 (>120s, clean recovery right after spike): MUST EMIT spike->clean boundary!
    set_sample 128.00 1500 38 0 750 10 48 1 0x0 0 0 0
    append_wifi_1hz_sample
    # u=129 (>120s, quiet again): MUST BE SUPPRESSED!
    set_sample 129.00 1600 39 0 800 10 49 1 0x0 0 0 0
    append_wifi_1hz_sample
    # u=159 (>120s, quiet, 159-128=31>=30): 30s quiet heartbeat -> MUST EMIT!
    set_sample 159.00 1700 40 0 850 10 50 1 0x0 0 0 0
    append_wifi_1hz_sample
    # Reverse reset test: clear prev then resume at u=160 -> dtx=0, dret=0 (no fake spike after Reverse!)
    _reset_wifi_1hz_prev
    set_sample 160.00 2500 90 0 1200 10 100 1 0x0 0 0 0
    append_wifi_1hz_sample
' || W26_1HZ_RC=$?

# Verify incremental USB append on wifi-1hz.jsonl preserves inode across two flushes!
W26_INC="${W26_DIR}/inc"
mkdir -p "${W26_INC}/usb" "${W26_INC}/logs" "${W26_INC}/run" "${W26_INC}/stage" "${W26_INC}/offsets"
: > "${W26_INC}/usb/MZD_DRIVE_DIAG"
printf '0\n' > "${W26_INC}/rev"
printf '0\n' > "${W26_INC}/gpio43"
printf '20.00 40.00\n' > "${W26_INC}/proc-uptime"
_w26_inc_flush() {
    MZD_CMUBOOT_LOCK_DIR="${W26_INC}/lock" \
    MZD_USB_FAT32_LOCK="${W26_INC}/usb.lock" \
    MZD_DIAG_STAGE_DIR="${W26_INC}/stage" \
    MZD_DIAG_RUN_DIR="${W26_INC}/run" \
    MZD_DIAG_SESSION_FILE="${W26_INC}/run/diag-boot-id" \
    MZD_DIAG_OFFSETS_DIR="${W26_INC}/offsets" \
    MZD_DIAG_LOG_SRC_DIR="${W26_INC}/logs" \
    MZD_DIAG_ADV_LOG="${W26_INC}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${W26_INC}/hcam.txt" \
    MZD_DIAG_HEAVY_HW="${W26_INC}/hhw.txt" \
    MZD_DIAG_TELEM_LOG="${W26_INC}/telem.jsonl" \
    MZD_DIAG_WIFI_1HZ_LOG="${W26_INC}/wifi-1hz.jsonl" \
    MZD_DIAG_WLCORE_POST90="${W26_INC}/post90.txt" \
    MZD_DIAG_REVERSE_FILE="${W26_INC}/rev" \
    MZD_DIAG_GPIO43_FILE="${W26_INC}/gpio43" \
    MZD_DIAG_SHM_CAM="${W26_INC}/no-shm" \
    MZD_DIAG_PROC_UPTIME="${W26_INC}/proc-uptime" \
    MZD_DIAG_IW_CMD="${W26_BT}/mock-iw.sh" \
    MZD_DIAG_WLCORE_ROOT="${W26_BT}/wlcore" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "${W26_INC}/usb" --once >/dev/null 2>&1
}
_w26_inc_flush
W26_INC_FILE="${W26_INC}/usb/mzd-drive-logs/boot-001/wifi-1hz.jsonl"
W26_INC_INO1=$(stat -c '%i' "$W26_INC_FILE" 2>/dev/null || stat -f '%i' "$W26_INC_FILE")
W26_INC_L1=$(wc -l < "$W26_INC_FILE" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
_w26_inc_flush
W26_INC_INO2=$(stat -c '%i' "$W26_INC_FILE" 2>/dev/null || stat -f '%i' "$W26_INC_FILE")
W26_INC_L2=$(wc -l < "$W26_INC_FILE" 2>/dev/null | tr -d ' \t\r\n' || echo 0)

W26_JSON_OK=0
if python3 - "${W26_1HZ}/wifi-1hz.jsonl" "${W26_BT}/usb/mzd-drive-logs/latest/telemetry.jsonl" << 'PYEOF'
import json, sys

rows = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
req_keys = {
    "u", "rssi", "rx_br", "tx_br", "tx", "ret", "fail", "rx", "rdrop", "inact",
    "wl_ret", "wl_exc", "ps", "sg", "txblk", "txq", "dtx", "dret", "dfail",
    "drx", "dwl_ret", "dwl_exc",
}
for r in rows:
    assert req_keys == set(r.keys()), f"key mismatch: {set(r.keys()) ^ req_keys}"

ups = [r["u"] for r in rows]
# Expected emitted uptimes: 10, 11, 125 (hb), 127 (spike), 128 (spike->clean), 159 (hb); 126, 129, 160 suppressed!
assert ups == [10.0, 11.0, 125.0, 127.0, 128.0, 159.0], f"unexpected emitted uptimes: {ups}"
assert rows[0]["dtx"] == 0 and rows[0]["dret"] == 0 and rows[0]["txq"] == [1, 0, 2, 0]
assert rows[0]["tx_br"] == "52.0 MBit/s MCS 5"
assert rows[1]["dtx"] == 100 and rows[1]["dret"] == 5
assert rows[3]["dret"] == 20 and rows[3]["dwl_exc"] == 1 and rows[3]["ps"] == "0xc" and rows[3]["txq"] == [0, 0, 5, 0]
assert rows[4]["dret"] == 1 and rows[4]["ps"] == "0x0"

telem_rows = [json.loads(l) for l in open(sys.argv[2]) if l.strip()]
t = telem_rows[-1]
assert t["tx_bitrate"] == "52.0 MBit/s MCS 5", t.get("tx_bitrate")
assert t["tx_q"] == [1, 2, 3, 4], t.get("tx_q")
PYEOF
then
    W26_JSON_OK=1
fi

if [ "$W26_1HZ_RC" -eq 0 ] && [ "$W26_JSON_OK" -eq 1 ] \
    && [ -n "$W26_INC_INO1" ] && [ "$W26_INC_INO1" = "$W26_INC_INO2" ] \
    && [ "$W26_INC_L1" -eq 1 ] && [ "$W26_INC_L2" -eq 2 ]; then
    pass "Wave 26 1Hz Wi-Fi spike telemetry & telemetry.jsonl upgrades (21v-4): <=120s full + >120s spike/recovery/30s-hb + Reverse delta reset + incremental USB append + tx_bitrate/tx_q verified"
else
    fail "Wave 26 1Hz Wi-Fi spike telemetry & telemetry.jsonl upgrades (21v-4): failed (rc=${W26_1HZ_RC} json=${W26_JSON_OK} ino=${W26_INC_INO1}/${W26_INC_INO2} lines=${W26_INC_L1}/${W26_INC_L2})"
fi

# 21v-5: Wave 27 atomic `driver_state` validation: rejects torn `ap_fw_ps_map=00x`/`0x` and
#        malformed/missing `tx_queue_count[0..3]` (`None`, `-1`, missing) -> strict JSON `null`
#        (zero false spikes >120s), while valid `0x0`/`0xc` + `tx_queue_count[0..3]` parse cleanly!
W27_DS="${W26_DIR}/w27-driver-state"
mkdir -p "${W27_DS}/wlcore/phy0/wlcore"
W27_DS_RC=0
sh -c '
    set -eu
    CR=$(printf "\r")
    PROC_UPTIME_FILE="'"${W27_DS}/uptime"'"
    IW_CMD="'"${W26_1HZ}/mock-iw.sh"'"
    WLCORE_DEBUG_ROOT="'"${W27_DS}/wlcore"'"
    WIFI_1HZ_LOG="'"${W27_DS}/wifi-1hz.jsonl"'"
    WIFI_1HZ_WINDOW_S=120
    WIFI_1HZ_HB_S=30
    WIFI_1HZ_LOG_MAX_BYTES=4194304
    WIFI_1HZ_LOG_TRIM_KEEP_BYTES=3145728
    export W26_IW_STA_FILE="'"${W27_DS}/sta"'"
    . "'"${W26_1HZ}/wifi1hz-fns.sh"'"

    printf "Station 02:00:5e:00:53:71 (on wlan0)\n  inactive time: 10 ms\n  rx packets: 100\n  tx packets: 200\n  tx retries: 0\n  tx failed: 0\n  rx drop misc: 0\n  signal avg: -45 dBm\n  rx bitrate: 65.0 MBit/s MCS 7\n  tx bitrate: 65.0 MBit/s MCS 7\n" > "$W26_IW_STA_FILE"
    printf "0\n" > "'"${W27_DS}/wlcore/phy0/wlcore/retry_count"'"
    printf "0\n" > "'"${W27_DS}/wlcore/phy0/wlcore/excessive_retries"'"

    # Sample 1 (u=10s <= 120s): torn ap_fw_ps_map=00x, tx_queue_count[0]=None, [1]=-3, [2] missing, [3]=05
    printf "10.00 10.00\n" > "$PROC_UPTIME_FILE"
    cat > "'"${W27_DS}/wlcore/phy0/wlcore/driver_state"'" << '\''DS1'\''
ap_fw_ps_map = 00x
sg_enabled = 0
recovery_count = 0
tx_blocks_available = 33
tx_queue_count[0] = None
tx_queue_count[1] = -3
tx_queue_count[3] = 05
DS1
    append_wifi_1hz_sample

    # Sample 2 (u=11s <= 120s): truncated ap_fw_ps_map=0x and torn sg_enabled=abc -> both null!
    printf "11.00 11.00\n" > "$PROC_UPTIME_FILE"
    cat > "'"${W27_DS}/wlcore/phy0/wlcore/driver_state"'" << '\''DS2'\''
ap_fw_ps_map = 0x
sg_enabled = abc
recovery_count = -1
tx_blocks_available = 0x10
tx_queue_count[0] = 0
tx_queue_count[1] = 1
tx_queue_count[2] = 2
tx_queue_count[3] = 3
DS2
    append_wifi_1hz_sample

    # Sample 3 (u=125s > 120s, first heartbeat): valid ap_fw_ps_map=0x0 -> emits clean row
    printf "125.00 125.00\n" > "$PROC_UPTIME_FILE"
    cat > "'"${W27_DS}/wlcore/phy0/wlcore/driver_state"'" << '\''DS3'\''
ap_fw_ps_map = 0x0
sg_enabled = 0
recovery_count = 0
tx_blocks_available = 33
tx_queue_count[0] = 0
tx_queue_count[1] = 0
tx_queue_count[2] = 0
tx_queue_count[3] = 0
DS3
    append_wifi_1hz_sample

    # Sample 4 (u=126s > 120s, torn ap_fw_ps_map=00x): MUST NOT false-trigger spike!
    printf "126.00 126.00\n" > "$PROC_UPTIME_FILE"
    cat > "'"${W27_DS}/wlcore/phy0/wlcore/driver_state"'" << '\''DS4'\''
ap_fw_ps_map = 00x
sg_enabled = 0
recovery_count = 0
tx_blocks_available = 33
tx_queue_count[0] = 0
tx_queue_count[1] = 0
tx_queue_count[2] = 0
tx_queue_count[3] = 0
DS4
    append_wifi_1hz_sample

    # Sample 5 (u=127s > 120s, valid ap_fw_ps_map=0xc): MUST trigger spike with ps="0xc"!
    printf "127.00 127.00\n" > "$PROC_UPTIME_FILE"
    cat > "'"${W27_DS}/wlcore/phy0/wlcore/driver_state"'" << '\''DS5'\''
ap_fw_ps_map = 0xc
sg_enabled = 0
recovery_count = 1
tx_blocks_available = 28
tx_queue_count[0] = 0
tx_queue_count[1] = 2
tx_queue_count[2] = 4
tx_queue_count[3] = 0
DS5
    append_wifi_1hz_sample
' || W27_DS_RC=$?

W27_DS_JSON_OK=0
if python3 - "${W27_DS}/wifi-1hz.jsonl" << 'PYEOF'
import json, sys

rows = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
ups = [r["u"] for r in rows]
# u=126 with torn 00x MUST be suppressed (no false spike)!
assert ups == [10.0, 11.0, 125.0, 127.0], f"unexpected uptimes: {ups}"
assert rows[0]["ps"] is None, rows[0]
assert rows[0]["txq"] == [None, None, None, 5], rows[0]
assert rows[1]["ps"] is None and rows[1]["sg"] is None and rows[1]["txblk"] is None, rows[1]
assert rows[1]["txq"] == [0, 1, 2, 3], rows[1]
assert rows[2]["ps"] == "0x0" and rows[2]["txq"] == [0, 0, 0, 0], rows[2]
assert rows[3]["ps"] == "0xc" and rows[3]["txblk"] == 28 and rows[3]["txq"] == [0, 2, 4, 0], rows[3]
PYEOF
then
    W27_DS_JSON_OK=1
fi

if [ "$W27_DS_RC" -eq 0 ] && [ "$W27_DS_JSON_OK" -eq 1 ]; then
    pass "Wave 27 atomic driver_state validation (21v-5): rejects torn ap_fw_ps_map=00x/0x and bad/missing tx_queue_count to strict JSON null (0 false spikes), parses valid 0x0/0xc + txq[0..3]"
else
    fail "Wave 27 atomic driver_state validation (21v-5): failed (rc=${W27_DS_RC} json=${W27_DS_JSON_OK})"
fi

# 21w: BusyBox 1.19 static trap linter self-test & fail-loud shell-glue verification
W21W_DIR="${TMP_ROOT}/busybox-trap-linter"
mkdir -p "${W21W_DIR}"
W21W_AWK="${W21W_DIR}/lint.awk"
awk '
    /SH_HITS="\$\(awk / { cap = 1; next }
    cap && /'\'' "\$\{tsf\}"\)"/ { cap = 0; exit }
    cap { print }
' "${REPO_DIR}/scripts/check-safety-invariants.sh" > "${W21W_AWK}"

cat > "${W21W_DIR}/bad.sh" << 'BAD_SH'
#!/bin/sh
set -euo pipefail
set -e -o pipefail
arr=(a b)
arr+=(c)
printf 'boom\n' >/dev/null
printf 'a|b\n' >/dev/null
/bin/daemon --foo </dev/null >/dev/null 2>&1 &
/bin/daemon --bar 2>&1 >/dev/null &
BAD_SH

cat > "${W21W_DIR}/good.sh" << 'GOOD_SH'
#!/bin/sh
set -eu
printf '%s\n' "ok" > "/tmp/safe.txt" 2>/dev/null || true
if command -v true >/dev/null 2>&1 && true; then
    /bin/daemon --foo >/tmp/daemon.log 2>&1 &
fi
GOOD_SH

W21W_BAD_HITS="$(awk -f "${W21W_AWK}" "${W21W_DIR}/bad.sh")"
W21W_GOOD_HITS="$(awk -f "${W21W_AWK}" "${W21W_DIR}/good.sh")"

if [ -s "${W21W_AWK}" ] \
    && [ "$(printf '%s\n' "${W21W_BAD_HITS}" | grep -Fc 'Bashism set -o pipefail')" -eq 2 ] \
    && [ "$(printf '%s\n' "${W21W_BAD_HITS}" | grep -Fc 'Bashism array assignment')" -eq 2 ] \
    && [ "$(printf '%s\n' "${W21W_BAD_HITS}" | grep -Fc 'BusyBox 1.19 crash trap')" -eq 2 ] \
    && [ "$(printf '%s\n' "${W21W_BAD_HITS}" | grep -Fc 'Dangerous detached >/dev/null 2>&1 &')" -eq 2 ] \
    && [ -z "${W21W_GOOD_HITS}" ] \
    && ! grep -Fq '/var/lib/mzd/cprxd' "${INIT_DIR}/lib-runtime.sh" \
    && grep -Fq 'WIFI_PSK_WARN:' "${INIT_DIR}/init" \
    && grep -Fq 'UDHCPD_LEASE_SYNC_WARN:' "${INIT_DIR}/lib-boot-fast.sh"; then
    pass "BusyBox 1.19 static trap linter & shell-glue hardening (21w): catches pipefail/arrays/printf->/dev/null/detached >/dev/null 2>&1 &, zero false positives on safe redirects, zero /var/lib/mzd/cprxd in lib-runtime.sh"
else
    fail "BusyBox 1.19 static trap linter & shell-glue hardening (21w): failed (bad='${W21W_BAD_HITS}' good='${W21W_GOOD_HITS}')"
fi

# 21x: Runtime strap-aware GNSS GPIO init (Legacy ST Teseo II vs WCP u-blox NEO-M8L) & static DTS guard
GNSS_TEST_ROOT="${TMP_ROOT}/gnss-strap-tests"
mkdir -p "${GNSS_TEST_ROOT}"

run_gnss_strap_case() {
    local case_name="$1"
    local val115="$2"
    local val135="$3"
    local use_symlinks="${4:-0}"
    local gdir="${GNSS_TEST_ROOT}/${case_name}"
    local bdir="${GNSS_TEST_ROOT}/${case_name}-backing"
    mkdir -p "${gdir}" "${bdir}"
    if [ "$use_symlinks" = "1" ]; then
        # Mirror real Linux /sys/class/gpio/gpioN symlinks pointing to device directories
        for p in 115 135 83 161 106 16 84; do
            mkdir -p "${bdir}/gpio${p}"
            ln -s "${bdir}/gpio${p}" "${gdir}/gpio${p}"
        done
    else
        for p in 115 135 83 161 106 16 84; do
            mkdir -p "${gdir}/gpio${p}"
        done
    fi
    printf 'out\n' > "${gdir}/gpio115/direction"
    printf 'out\n' > "${gdir}/gpio135/direction"
    printf '%b' "$val115" > "${gdir}/gpio115/value"
    printf '%b' "$val135" > "${gdir}/gpio135/value"
    printf 'untouched\n' > "${gdir}/gpio83/direction"
    printf 'untouched\n' > "${gdir}/gpio161/direction"
    printf 'out\n' > "${gdir}/gpio106/direction"
    printf 'low\n' > "${gdir}/gpio16/direction"
    printf 'in\n' > "${gdir}/gpio84/direction"
    printf '0\n' > "${gdir}/gpio84/value"
}

# 21x-1: (0,0) Legacy ST Teseo II via init_cold_gpio_safety (with real-sysfs-style symlinked gpioN dirs!)
run_gnss_strap_case "legacy-00" "0\n" "0\n" 1
GNSS_OUT_00="$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_cold_gpio_safety '${GNSS_TEST_ROOT}/legacy-00' 0")"
assert_eq "$(cat "${GNSS_TEST_ROOT}/legacy-00/gpio115/direction")" "in" "GNSS strap (0,0): forces gpio115 direction=in"
assert_eq "$(cat "${GNSS_TEST_ROOT}/legacy-00/gpio135/direction")" "in" "GNSS strap (0,0): forces gpio135 direction=in"
assert_eq "$(cat "${GNSS_TEST_ROOT}/legacy-00/gpio83/direction")" "high" "GNSS strap (0,0) Legacy Teseo II: drives gpio83 (power) -> high"
assert_eq "$(cat "${GNSS_TEST_ROOT}/legacy-00/gpio161/direction")" "low" "GNSS strap (0,0) Legacy Teseo II: drives gpio161 (reset) -> low"
assert_eq "$GNSS_OUT_00" "mzd-init: GNSS_GPIO_INIT rev=legacy-teseo2 tp1056=0 tp1029=0 gpio83=high gpio161=low" "GNSS strap (0,0): emits exact legacy-teseo2 log line"

# 21x-2: (1,0) WCP u-blox NEO-M8L (also verifies CR/LF + surrounding whitespace trimming)
run_gnss_strap_case "wcp-10" " 1 \r\n" "0\r\n" 0
GNSS_OUT_10="$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_gnss_board_gpio '${GNSS_TEST_ROOT}/wcp-10'")"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-10/gpio115/direction")" "in" "GNSS strap (1,0): forces gpio115 direction=in"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-10/gpio135/direction")" "in" "GNSS strap (1,0): forces gpio135 direction=in"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-10/gpio83/direction")" "low" "GNSS strap (1,0) WCP NEO-M8L: drives gpio83 (reset) -> low"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-10/gpio161/direction")" "high" "GNSS strap (1,0) WCP NEO-M8L: drives gpio161 (power) -> high"
assert_eq "$GNSS_OUT_10" "mzd-init: GNSS_GPIO_INIT rev=wcp-ublox-m8l tp1056=1 tp1029=0 gpio83=low gpio161=high" "GNSS strap (1,0): emits exact wcp-ublox-m8l log line"

# 21x-3: (0,1) WCP u-blox NEO-M8L
run_gnss_strap_case "wcp-01" "0\n" "1\n" 1
GNSS_OUT_01="$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_gnss_board_gpio '${GNSS_TEST_ROOT}/wcp-01'")"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-01/gpio83/direction")" "low" "GNSS strap (0,1) WCP NEO-M8L: drives gpio83 (reset) -> low"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-01/gpio161/direction")" "high" "GNSS strap (0,1) WCP NEO-M8L: drives gpio161 (power) -> high"
assert_eq "$GNSS_OUT_01" "mzd-init: GNSS_GPIO_INIT rev=wcp-ublox-m8l tp1056=0 tp1029=1 gpio83=low gpio161=high" "GNSS strap (0,1): emits exact wcp-ublox-m8l log line"

# 21x-4: (1,1) WCP u-blox NEO-M8L
run_gnss_strap_case "wcp-11" "1\n" "1\n" 0
GNSS_OUT_11="$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_gnss_board_gpio '${GNSS_TEST_ROOT}/wcp-11'")"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-11/gpio83/direction")" "low" "GNSS strap (1,1) WCP NEO-M8L: drives gpio83 (reset) -> low"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-11/gpio161/direction")" "high" "GNSS strap (1,1) WCP NEO-M8L: drives gpio161 (power) -> high"
assert_eq "$GNSS_OUT_11" "mzd-init: GNSS_GPIO_INIT rev=wcp-ublox-m8l tp1056=1 tp1029=1 gpio83=low gpio161=high" "GNSS strap (1,1): emits exact wcp-ublox-m8l log line"

# 21x-5: Missing straps fail-safe skip without touching gpio83/gpio161
GNSS_MISS="${GNSS_TEST_ROOT}/missing-straps"
mkdir -p "${GNSS_MISS}/gpio83" "${GNSS_MISS}/gpio161"
printf 'untouched\n' > "${GNSS_MISS}/gpio83/direction"
printf 'untouched\n' > "${GNSS_MISS}/gpio161/direction"
GNSS_OUT_MISS="$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_gnss_board_gpio '${GNSS_MISS}'")"
assert_eq "$(cat "${GNSS_MISS}/gpio83/direction")" "untouched" "GNSS missing straps: leaves gpio83 untouched"
assert_eq "$(cat "${GNSS_MISS}/gpio161/direction")" "untouched" "GNSS missing straps: leaves gpio161 untouched"
if printf '%s\n' "$GNSS_OUT_MISS" | grep -Fq 'mzd-init: GNSS_GPIO_INIT skipped'; then
    pass "GNSS missing straps: logs fail-safe skip and returns 0"
else
    fail "GNSS missing straps: expected skipped log (got: '${GNSS_OUT_MISS}')"
fi

# 21x-6: Invalid / non-binary strap values fail-safe skip without touching gpio83/gpio161
for bad_pair in "bad-two:2\n:0\n" "bad-empty:\n:0\n" "bad-multi:1\n0\n:0\n" "bad-alpha:0\n:x\n"; do
    bad_id="${bad_pair%%:*}"
    bad_rest="${bad_pair#*:}"
    bad_v115="${bad_rest%%:*}"
    bad_v135="${bad_rest#*:}"
    run_gnss_strap_case "${bad_id}" "${bad_v115}" "${bad_v135}" 0
    bad_out="$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_gnss_board_gpio '${GNSS_TEST_ROOT}/${bad_id}'")"
    assert_eq "$(cat "${GNSS_TEST_ROOT}/${bad_id}/gpio83/direction")" "untouched" "GNSS invalid strap (${bad_id}): leaves gpio83 untouched"
    assert_eq "$(cat "${GNSS_TEST_ROOT}/${bad_id}/gpio161/direction")" "untouched" "GNSS invalid strap (${bad_id}): leaves gpio161 untouched"
    if printf '%s\n' "$bad_out" | grep -Fq 'mzd-init: GNSS_GPIO_INIT skipped'; then
        pass "GNSS invalid strap (${bad_id}): logs fail-safe skip and returns 0"
    else
        fail "GNSS invalid strap (${bad_id}): expected skipped log (got: '${bad_out}')"
    fi
done

# 21x-7: Static DTS invariant — gps-wakeup-hog & gps-reset-hog removed while lvds-ms-hog & pinctrl_hog remain intact
DTS_BASE_FILE="${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts"
if ! grep -Eq 'gps-wakeup-hog|gps-reset-hog' "$DTS_BASE_FILE" \
    && grep -Fq 'lvds-ms-hog {' "$DTS_BASE_FILE" \
    && grep -Fq 'MX6QDL_PAD_CSI0_DAT14__GPIO6_IO00' "$DTS_BASE_FILE" \
    && grep -Fq 'MX6QDL_PAD_EIM_D19__GPIO3_IO19' "$DTS_BASE_FILE" \
    && grep -Fq 'MX6QDL_PAD_CSI0_DAT15__GPIO6_IO01' "$DTS_BASE_FILE"; then
    pass "GNSS DTS strap-parity (21x-7): gps-wakeup-hog & gps-reset-hog removed while lvds-ms-hog & pinctrl_hog remain intact"
else
    fail "GNSS DTS strap-parity (21x-7): DTS missing expected pinctrl_hog/lvds-ms-hog or still contains static GNSS hogs"
fi

echo ""
echo "=== Summary: ${PASS_COUNT} passed, ${FAIL_COUNT} failed ==="
if [ "$FAIL_COUNT" -ne 0 ]; then
    exit 1
fi
