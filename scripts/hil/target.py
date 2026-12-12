# SPDX-License-Identifier: GPL-3.0-or-later
"""UART2 transport, staging helpers, suite configuration & BusyBox-ash target phase scripts."""

from __future__ import annotations

import base64
import dataclasses
import functools
import hashlib
import http.server
import os
import re
import select
import shlex
import socketserver
import termios
import threading
import time
from pathlib import Path
from typing import Dict, List, Optional, Sequence, Tuple

from hil.safety import (
    validate_cmu_ip,
    validate_iface,
    validate_positive_int,
    validate_probe_url,
)

DEFAULT_BAUD = 115200
MAX_UART_LINE_BYTES = 220
DEFAULT_SLEEP_MAX_CURRENT_A = 0.015
DEFAULT_POWEROFF_MAX_WATTS = 0.05
DEFAULT_MAX_SHM_NS = 1500.0


def parse_scalar(text: str, key: str) -> Optional[str]:
    m = re.search(rf"^{re.escape(key)}=(.*)$", text, re.MULTILINE)
    return m.group(1).strip() if m else None


class UartSession:
    """Blocking termios UART2 runner with 16-byte pacing and <220 B line discipline."""

    def __init__(self, device: str, baud: int = DEFAULT_BAUD) -> None:
        self.fd = os.open(device, os.O_RDWR | os.O_NOCTTY)
        try:
            attrs = termios.tcgetattr(self.fd)
            attrs[0] = 0
            attrs[1] = 0
            attrs[2] = termios.CS8 | termios.CREAD | termios.CLOCAL
            attrs[3] = 0
            speed = getattr(termios, f"B{baud}")
            attrs[4] = speed
            attrs[5] = speed
            attrs[6][termios.VMIN] = 0
            attrs[6][termios.VTIME] = 1
            termios.tcsetattr(self.fd, termios.TCSANOW, attrs)
            self.drain()
        except Exception:
            self.close()
            raise

    def close(self) -> None:
        if self.fd >= 0:
            os.close(self.fd)
            self.fd = -1

    def drain(self, idle_s: float = 0.05) -> bytes:
        buf = bytearray()
        while select.select([self.fd], [], [], idle_s)[0]:
            chunk = os.read(self.fd, 4096)
            if not chunk:
                break
            buf.extend(chunk)
        return bytes(buf)

    def send_line(self, cmd: str) -> None:
        if len(cmd.encode("utf-8")) > MAX_UART_LINE_BYTES:
            raise ValueError(f"UART command exceeds {MAX_UART_LINE_BYTES}B limit: {cmd[:60]}...")
        encoded = (cmd + "\n").encode("utf-8")
        for i in range(0, len(encoded), 16):
            os.write(self.fd, encoded[i : i + 16])
            time.sleep(0.015)

    def wait_for_shell(self, timeout_s: float = 45.0) -> Tuple[float, str]:
        """Wait for Linux 7 /init UART2 recovery shell to respond after cold boot."""
        t0 = time.monotonic()
        buf = bytearray()
        deadline = t0 + timeout_s
        next_probe = t0 + 2.5
        token = b"HIL_SHELL_READY_OK"
        while time.monotonic() < deadline:
            now = time.monotonic()
            if now >= next_probe:
                self.send_line("echo HIL_SH''ELL_READY_OK")
                next_probe = now + 1.5
            r, _, _ = select.select([self.fd], [], [], 0.25)
            if r:
                chunk = os.read(self.fd, 8192)
                if chunk:
                    buf.extend(chunk)
                    if token in buf:
                        return round(time.monotonic() - t0, 3), buf.decode("utf-8", "replace")
        return round(time.monotonic() - t0, 3), buf.decode("utf-8", "replace")

    def run_commands(self, cmds: Sequence[str], marker: str, timeout_s: float) -> Tuple[bool, str]:
        """Run UART2 commands and wait for echo-safe completion marker."""
        split_marker = f"{marker[:4]}''{marker[4:]}"
        for cmd in cmds:
            self.send_line(cmd)
            time.sleep(0.20)
        self.send_line(f"echo {split_marker}")
        out = bytearray()
        deadline = time.monotonic() + timeout_s
        token = marker.encode("utf-8")
        matched = False
        while time.monotonic() < deadline:
            r, _, _ = select.select([self.fd], [], [], 0.2)
            if r:
                chunk = os.read(self.fd, 8192)
                if chunk:
                    out.extend(chunk)
                    if token in out:
                        matched = True
                        break
        return matched, out.decode("utf-8", "replace")


class ReusableTCPServer(socketserver.TCPServer):
    allow_reuse_address = True


def start_ephemeral_http(
    serve_dir: Path, bind_addr: str = "127.0.0.1", port: int = 0
) -> Tuple[socketserver.TCPServer, int]:
    class QuietHandler(http.server.SimpleHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            pass

    handler = functools.partial(QuietHandler, directory=str(serve_dir))
    httpd = ReusableTCPServer((bind_addr or "127.0.0.1", port), handler)
    actual_port = int(httpd.server_address[1])
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()
    return httpd, actual_port


def build_http_stage_commands(cmu_ip: str, probe_url: str, files: Sequence[str]) -> List[str]:
    """Generate UART2-safe (<220 B) temporary eth0 + HTTP staging commands.

    Snapshots `/sys/class/net/eth0/operstate` into `/tmp/hil/eth0_cold` BEFORE bringing
    `eth0` up so `phase1_preflight.sh` evaluates the genuine cold-boot state.
    """
    cmds = [
        "mkdir -p /tmp/hil",
        "cat /sys/class/net/eth0/operstate 2>/dev/null > /tmp/hil/eth0_cold || echo missing > /tmp/hil/eth0_cold",
    ]
    if cmu_ip:
        cmu_ip_v = validate_cmu_ip(cmu_ip)
        cmds.append(f"ip addr add {shlex.quote(cmu_ip_v)} dev eth0 2>/dev/null; ip link set eth0 up")
        cmds.append(
            "i=0; while [ $i -lt 16 ]; do grep -q '^1$' /sys/class/net/eth0/carrier 2>/dev/null && break; "
            "usleep 500000 2>/dev/null || sleep 1; i=$((i+1)); done"
        )
        cmds.append("echo ETH0_CARRIER=$(cat /sys/class/net/eth0/carrier 2>/dev/null || echo 0)")
    url_v = validate_probe_url(probe_url)
    for fname in files:
        src = shlex.quote(f"{url_v}/{fname}")
        dst = shlex.quote(f"/tmp/hil/{fname}")
        tag = re.sub(r"[^A-Za-z0-9_]", "_", fname)
        cmds.append(f"wget -q -O {dst} {src} && chmod +x {dst}; echo STAGE_RC_{tag}=$?")
    return cmds


def build_uart_b64_stage_commands(fname: str, content: str) -> List[str]:
    """Generate UART2-safe (<220 B) pure-serial base64 upload + sha256 verification commands."""
    raw = content.encode("utf-8")
    digest = hashlib.sha256(raw).hexdigest()
    b64 = base64.b64encode(raw).decode("ascii")
    dst = f"/tmp/hil/{fname}"
    tag = re.sub(r"[^A-Za-z0-9_]", "_", fname)
    cmds = ["mkdir -p /tmp/hil", f": > {shlex.quote(dst + '.b64')}"]
    chunk_sz = 120
    for i in range(0, len(b64), chunk_sz):
        part = b64[i : i + chunk_sz]
        cmds.append(f"printf '%s' '{part}' >> {shlex.quote(dst + '.b64')}")
    cmds.append(f"base64 -d {shlex.quote(dst + '.b64')} > {shlex.quote(dst)} && chmod +x {shlex.quote(dst)}")
    cmds.append(
        f"got=$(sha256sum {shlex.quote(dst)} | awk '{{print $1}}'); "
        f"[ \"$got\" = '{digest}' ]; echo STAGE_RC_{tag}=$?"
    )
    return cmds


def verify_stage_output(stage_text: str, files: Sequence[str]) -> Tuple[bool, str]:
    """Fail-closed verification that every staged script/probe returned rc=0."""
    carrier = parse_scalar(stage_text, "ETH0_CARRIER")
    failed: List[str] = []
    for fname in files:
        tag = re.sub(r"[^A-Za-z0-9_]", "_", fname)
        rc = parse_scalar(stage_text, f"STAGE_RC_{tag}")
        if rc != "0":
            failed.append(f"{fname}(rc={rc or 'MISSING'})")
    if failed:
        return False, f"eth0_carrier={carrier} failed={','.join(failed)}"
    return True, f"eth0_carrier={carrier} staged={len(files)}/{len(files)}"


@dataclasses.dataclass
class SuiteThresholds:
    max_shm_ns: float = DEFAULT_MAX_SHM_NS
    min_home_luma_base: float = 15.0
    min_home_luma_composed: float = 35.0
    min_carplay_luma: float = 50.0
    min_reverse_luma: float = 15.0
    min_fps_composed: float = 55.0
    max_missed_vsync_steady: int = 2
    max_fd_delta: int = 1
    max_rss_growth_kb: int = 8192
    min_cvbs_fps_x10: int = 550
    sleep_max_current_a: float = DEFAULT_SLEEP_MAX_CURRENT_A
    poweroff_max_watts: float = DEFAULT_POWEROFF_MAX_WATTS


@dataclasses.dataclass
class SuiteConfig:
    mode: str = "rc"  # base-only | composed | rc
    board_profile: str = "fastboot-emmc-boot1"  # sd-only | fastboot-emmc-boot1
    kit_version: str = "0.2.0"
    uart: str = ""
    cmu_ip: str = ""
    host_ip: str = ""
    probe_url: str = ""
    probes_dir: str = ""
    iface: str = "wlan0"
    power_cmd: List[str] = dataclasses.field(default_factory=list)
    acc_cmd: List[str] = dataclasses.field(default_factory=list)
    cam_cmd: List[str] = dataclasses.field(default_factory=list)
    deploy_cmd: List[str] = dataclasses.field(default_factory=list)
    base_image_id: str = "hello-cmu-v1"
    composed_image_id: str = "greenlight-v1"
    cold_settle_s: int = 9
    carplay_wait_s: int = 35
    perf_sec: int = 30
    pair_samples: int = 10
    sleep_timeout_s: int = 45
    require_cvbs_locked: bool = False
    require_prod_cmdline: bool = False
    require_cold_eth0: bool = False
    forbid_idevicesyslog: bool = True
    power_off_on_exit: bool = True
    allow_no_cam: bool = False
    allow_no_power: bool = False
    expect_shas: List[Tuple[str, str]] = dataclasses.field(default_factory=list)
    expect_homekit_sha: str = ""
    expect_vault_sha: str = ""
    thresholds: SuiteThresholds = dataclasses.field(default_factory=SuiteThresholds)


_POSIX_COMMON_HELPERS = r"""#!/bin/sh
set -u

svc_pid() {
  name="$1"
  pf="/run/mzd-init/${name}.pid"
  if [ -f "$pf" ] && [ ! -L "$pf" ]; then
    p=$(head -n 1 "$pf" 2>/dev/null | tr -d ' \t\r\n')
    case "$p" in
      ''|*[!0-9]*) ;;
      *)
        if [ -d "/proc/$p" ]; then
          printf '%s\n' "$p"
          return 0
        fi
        ;;
    esac
  fi
  pidof "$name" 2>/dev/null | awk '{print $1}'
}

fd_count_for_pid() {
  p="$1"
  if [ -n "$p" ] && [ -d "/proc/$p/fd" ]; then
    ls "/proc/$p/fd" 2>/dev/null | wc -l | awk '{print $1+0}'
  else
    echo 0
  fi
}

rss_kb_for_pid() {
  p="$1"
  if [ -n "$p" ] && [ -r "/proc/$p/status" ]; then
    awk '/^VmRSS:/{print $2+0; found=1} END{if(!found) print 0}' "/proc/$p/status" 2>/dev/null
  else
    echo 0
  fi
}

cpu_ticks_for_pid() {
  p="$1"
  if [ -n "$p" ] && [ -r "/proc/$p/stat" ]; then
    awk '{
      s=$0
      sub(/^[^)]*\) /, "", s)
      split(s, a, " ")
      print (a[12]+0) + (a[13]+0)
    }' "/proc/$p/stat" 2>/dev/null
  else
    echo 0
  fi
}

read_bt_coex() {
  for p in /sys/bus/platform/devices/wl12xx*/bt_coex_state /sys/kernel/debug/ieee80211/phy*/wlcore/bt_coex_state; do
    if [ -r "$p" ]; then
      tr -d ' \t\r\n' < "$p" 2>/dev/null
      return 0
    fi
  done
  echo "ERR"
}

stat_octal_mode() {
  target="$1"
  if [ ! -e "$target" ]; then
    echo "MISSING"
    return 0
  fi
  stat -c '%a' "$target" 2>/dev/null || echo "ERR"
}

read_cam_shm_hdr() {
  if [ -r /run/mzd/camera.shm ]; then
    dd if=/run/mzd/camera.shm bs=64 count=1 2>/dev/null | od -An -tx4 2>/dev/null | tr '\n' ' '
    echo ""
  else
    echo "MISSING"
  fi
}
"""


def build_phase_scripts(image_profile: str, cfg: SuiteConfig) -> Dict[str, str]:
    """Build discrete BusyBox-ash target phase scripts for `base-only` or `composed`."""
    if image_profile not in ("base-only", "composed"):
        raise ValueError(f"invalid image_profile: {image_profile!r}")
    iface_v = validate_iface(cfg.iface)
    perf_sec_v = validate_positive_int(cfg.perf_sec, "perf_sec", 1, 600)
    carplay_wait_v = validate_positive_int(cfg.carplay_wait_s, "carplay_wait_s", 1, 180)
    pair_samples_v = validate_positive_int(cfg.pair_samples, "pair_samples", 1, 60)

    sha_checks = "\n".join(
        f'got=$(sha256sum {shlex.quote(p)} 2>/dev/null | awk \'{{print $1}}\'); '
        f'[ "$got" = {shlex.quote(h)} ] && echo "SHA_MATCH path={p} sha=$got" '
        f'|| echo "SHA_MISMATCH path={p} expected={h} got=${{got:-MISSING}}"'
        for p, h in cfg.expect_shas
    )
    if not sha_checks:
        sha_checks = 'echo "NO_EXPECTED_SHAS"'

    daemons = "mzdd mzd-guest mzd-vpu mzd-cam"
    if image_profile == "composed":
        daemons = "mzdd mzd-guest cprxd mzd-vpu mzd-cam"

    p1 = (
        _POSIX_COMMON_HELPERS
        + f"""
echo "=== HIL_PHASE1_START profile={image_profile} ==="
echo "UNAME=$(uname -a)"
echo "CMDLINE=$(cat /proc/cmdline 2>/dev/null || true)"
echo "UPTIME=$(cut -d' ' -f1 /proc/uptime 2>/dev/null || echo 0)"
if [ -r /tmp/hil/eth0_cold ]; then
  echo "ETH0_COLD=$(head -n 1 /tmp/hil/eth0_cold 2>/dev/null | tr -d '\\r\\n ')"
else
  echo "ETH0_COLD=$(cat /sys/class/net/eth0/operstate 2>/dev/null || echo missing)"
fi
echo "MTD_COUNT=$(ls /dev/mtd* 2>/dev/null | wc -l | awk '{{print $1+0}}')"
echo "MMCBLK_LIST=$(ls /dev/mmcblk* 2>/dev/null | tr '\\n' ' ')"
echo "MMCBLK_RPMB_COUNT=$(ls /dev/mmcblk*rpmb* 2>/dev/null | wc -l | awk '{{print $1+0}}')"
echo "DMESG_ERRORS=$(dmesg 2>/dev/null | grep -icE 'oops|BUG:|Call Trace|kernel panic' || true)"
echo "RUN_MZD_MODE=$(stat_octal_mode /run/mzd)"
echo "RUN_MZD_INIT_MODE=$(stat_octal_mode /run/mzd-init)"
echo "RUN_CPRXD_MODE=$(stat_octal_mode /run/cprxd)"
echo "GUEST_LOG_DIR_MODE=$(stat_octal_mode /tmp/mzd-guest-logs)"
[ -e /run/greenlight ] && echo "RUN_GL_EXISTS=1" || echo "RUN_GL_EXISTS=0"
echo "LEGACY_SHM_GL=$(ls /dev/shm/greenlight-* 2>/dev/null | wc -l | awk '{{print $1+0}}')"
echo "SHM_LIST=$(ls /dev/shm 2>/dev/null | tr '\\n' ' ')"
[ -f /run/mzd/healthy ] && [ ! -L /run/mzd/healthy ] && echo "HEALTHY_PRESENT=1" || echo "HEALTHY_PRESENT=0"
[ -S /run/mzd/camera.sock ] && echo "CAM_SOCK=1" || echo "CAM_SOCK=0"
[ -S /run/mzd/video.sock ] && echo "VID_SOCK=1" || echo "VID_SOCK=0"
[ -S /run/cprxd/control.sock ] && echo "CPRXD_CTRL_SOCK=1" || echo "CPRXD_CTRL_SOCK=0"
[ -S /run/cprxd/hid.sock ] && echo "CPRXD_HID_SOCK=1" || echo "CPRXD_HID_SOCK=0"
echo "SERVICES_D_COUNT=$(ls -1 /etc/mzd/services.d/*.sh 2>/dev/null | wc -l | awk '{{print $1+0}}')"
echo "CPRXD_PID=$(svc_pid cprxd)"
echo "MZDD_PID=$(svc_pid mzdd)"
echo "GUEST_PID=$(svc_pid mzd-guest)"
{sha_checks}
echo "STATUS_JSON=$(/usr/bin/mzdctl status --json 2>/dev/null || echo ERR)"
echo "--- MZD_CHECK_LIVE_START ---"
/usr/bin/mzd-check live --require-healthy 2>&1
echo "MZD_CHECK_RC=$?"
echo "--- MZD_CHECK_LIVE_END ---"
echo "--- MZD_CHECK_SIM_START ---"
/usr/bin/mzd-check live --test-sim-interlocks 2>&1
echo "MZD_CHECK_SIM_RC=$?"
echo "--- MZD_CHECK_SIM_END ---"
echo "=== HIL_PHASE1_END ==="
"""
    )

    p2 = (
        _POSIX_COMMON_HELPERS
        + f"""
echo "=== HIL_PHASE2_START ==="
i=0
idr_seen=0
while [ "$i" -lt {carplay_wait_v} ]; do
  if grep -qE 'SCREEN_FIRST_IDR|stage=(screen_first_idr|first_idr)' /tmp/cprxd.log 2>/dev/null; then
    idr_seen=1
    break
  fi
  sleep 1
  i=$((i + 1))
done
echo "CARPLAY_IDR_SEEN=$idr_seen"
echo "CARPLAY_IDR_WAIT_S=$i"
echo "CPRXD_COEX=$(read_bt_coex)"
echo "CPRXD_ERROR_COUNT=$(grep -cE 'ERROR cprxd\\]|CARPLAY_MFI_ERROR|CARPLAY_PAIR_VERIFY_FAIL|SCREEN_ERROR:|BT_ERROR:' /tmp/cprxd.log 2>/dev/null || true)"
echo "--- CPRXD_LOG_TAIL ---"
tail -n 30 /tmp/cprxd.log 2>/dev/null || true
echo "--- GUEST_LOG_HEAD ---"
head -n 30 /tmp/mzd-guest.log 2>/dev/null || true
echo "=== HIL_PHASE2_END ==="
"""
    )

    p3 = (
        _POSIX_COMMON_HELPERS
        + f"""
echo "=== HIL_PHASE3_START ==="
IFACE={shlex.quote(iface_v)}
PERF_SEC={perf_sec_v}
U0=$(cut -d' ' -f1 /proc/uptime 2>/dev/null || echo 0)
echo "PERF_U0=$U0"
for d in {daemons}; do
  p=$(svc_pid "$d")
  echo "PROC_ROW tag=PRE name=$d pid=${{p:-0}} fds=$(fd_count_for_pid "$p") rss_kb=$(rss_kb_for_pid "$p") ticks=$(cpu_ticks_for_pid "$p")"
done
GUEST_L0=$(wc -l < /tmp/mzd-guest.log 2>/dev/null | awk '{{print $1+0}}')
if [ "{image_profile}" = "composed" ] && [ -x /tmp/hil/drag_60fps ]; then
  if [ -x /tmp/hil/ab_wire_prof ]; then
    /tmp/hil/ab_wire_prof "$IFACE" $((PERF_SEC + 1)) > /tmp/hil/wire_perf.out 2>&1 &
    WPID=$!
  else
    WPID=""
  fi
  /tmp/hil/drag_60fps "$PERF_SEC" 60 >/tmp/hil/drag_perf.out 2>&1 || true
  [ -n "$WPID" ] && wait "$WPID" 2>/dev/null || true
  [ -f /tmp/hil/wire_perf.out ] && cat /tmp/hil/wire_perf.out
else
  sleep "$PERF_SEC"
fi
U1=$(cut -d' ' -f1 /proc/uptime 2>/dev/null || echo 0)
echo "PERF_U1=$U1"
for d in {daemons}; do
  p=$(svc_pid "$d")
  echo "PROC_ROW tag=POST name=$d pid=${{p:-0}} fds=$(fd_count_for_pid "$p") rss_kb=$(rss_kb_for_pid "$p") ticks=$(cpu_ticks_for_pid "$p")"
done
echo "--- PERF_FPS_LINES ---"
tail -n +$((GUEST_L0 + 1)) /tmp/mzd-guest.log 2>/dev/null | grep 'UI_FPS:' | tail -n 10 || true
echo "=== HIL_PHASE3_END ==="
"""
    )

    p4 = (
        _POSIX_COMMON_HELPERS
        + f"""
echo "=== HIL_PHASE4_START ==="
echo "PRE_PAIR_COEX=$(read_bt_coex)"
/usr/bin/mzdctl bt pair >/dev/null 2>&1 || true
hits=0
i=0
while [ "$i" -lt {pair_samples_v} ]; do
  sleep 1
  c=$(read_bt_coex)
  [ "$c" = "1" ] && hits=$((hits + 1))
  i=$((i + 1))
done
echo "PAIR_COEX_HITS=$hits"
echo "PAIR_COEX_TOTAL={pair_samples_v}"
CP_L0=$(wc -l < /tmp/cprxd.log 2>/dev/null | awk '{{print $1+0}}')
/usr/bin/mzdctl bt cancel >/dev/null 2>&1 || true
sleep 1
echo "POST_PAIR_COEX=$(read_bt_coex)"
reconn=0
j=0
while [ "$j" -lt 15 ]; do
  if tail -n +$((CP_L0 + 1)) /tmp/cprxd.log 2>/dev/null | grep -q 'SESSION_CONNECTED'; then
    reconn=1
    break
  fi
  sleep 1
  j=$((j + 1))
done
echo "POST_PAIR_RECONNECTED=$reconn"
echo "POST_PAIR_RECONNECT_S=$j"
echo "=== HIL_PHASE4_END ==="
"""
    )

    if image_profile == "base-only":
        p5a = (
            _POSIX_COMMON_HELPERS
            + """
echo "=== HIL_PHASE5A_START ==="
echo 1 > /sys/class/gpio/gpio43/active_low 2>/dev/null || true
sleep 1
echo "REV_ON_JSON=$(/usr/bin/mzdctl status --json 2>/dev/null || echo ERR)"
echo "CAP0_SHM_1=$(read_cam_shm_hdr)"
sleep 1
echo "CAP0_SHM_2=$(read_cam_shm_hdr)"
echo "=== HIL_PHASE5A_END ==="
"""
        )
        p5b = ""
    else:
        p5a = (
            _POSIX_COMMON_HELPERS
            + """
echo "=== HIL_PHASE5A_START ==="
PRE_PID=$(svc_pid mzd-guest)
echo 1 > /sys/class/gpio/gpio43/active_low 2>/dev/null || true
sleep 1
MID_PID=$(svc_pid mzd-guest)
[ -n "$PRE_PID" ] && [ "$PRE_PID" = "$MID_PID" ] && echo "CAP1_PRE_KILL_PID_UNCHANGED=1" || echo "CAP1_PRE_KILL_PID_UNCHANGED=0"
echo "OLD_GUEST_PID=${PRE_PID:-0}"
echo "REV_ON_JSON=$(/usr/bin/mzdctl status --json 2>/dev/null || echo ERR)"
SUP_PID=$(head -n 1 /run/mzd-init/supervise-mzd-guest.pid 2>/dev/null | tr -d ' \\t\\r\\n')
echo "SUP_PID=${SUP_PID:-0}"
if [ -n "$SUP_PID" ] && [ -d "/proc/$SUP_PID" ]; then
  kill -STOP "$SUP_PID" 2>/dev/null || true
  ( sleep 15; kill -CONT "$SUP_PID" 2>/dev/null || true ) </dev/null >/dev/null 2>&1 &
fi
if [ -n "$PRE_PID" ] && [ -d "/proc/$PRE_PID" ]; then
  kill -9 "$PRE_PID" 2>/dev/null || true
fi
sleep 1
[ -f /run/mzd/healthy ] && echo "KILL9_HEALTHY_PRESENT=1" || echo "KILL9_HEALTHY_PRESENT=0"
echo "KILL9_STATUS_JSON=$(/usr/bin/mzdctl status --json 2>/dev/null || echo ERR)"
echo "KILL9_SHM_1=$(read_cam_shm_hdr)"
sleep 1
echo "KILL9_SHM_2=$(read_cam_shm_hdr)"
echo "=== HIL_PHASE5A_END ==="
"""
        )
        p5b = (
            _POSIX_COMMON_HELPERS
            + """
echo "=== HIL_PHASE5B_START ==="
SUP_PID=$(head -n 1 /run/mzd-init/supervise-mzd-guest.pid 2>/dev/null | tr -d ' \\t\\r\\n')
if [ -n "$SUP_PID" ] && [ -d "/proc/$SUP_PID" ]; then
  kill -CONT "$SUP_PID" 2>/dev/null || true
fi
i=0
new_pid=""
while [ "$i" -lt 24 ]; do
  p=$(svc_pid mzd-guest)
  if [ -n "$p" ] && [ -f /run/mzd/healthy ]; then
    new_pid="$p"
    break
  fi
  usleep 500000 2>/dev/null || sleep 1
  i=$((i + 1))
done
echo "RESPAWN_GUEST_PID=${new_pid:-0}"
[ -f /run/mzd/healthy ] && echo "RECLAIM_HEALTHY_PRESENT=1" || echo "RECLAIM_HEALTHY_PRESENT=0"
echo "RECLAIM_STATUS_JSON=$(/usr/bin/mzdctl status --json 2>/dev/null || echo ERR)"
sleep 3
after_pid=$(svc_pid mzd-guest)
[ -n "$new_pid" ] && [ "$new_pid" = "$after_pid" ] && echo "RECLAIM_PID_STABLE_3S=1" || echo "RECLAIM_PID_STABLE_3S=0"
echo "CAM_RECONNECT_LINE=$(grep 'V4L2_CAM_DMABUF_IPC: accepted' /tmp/v4l2_cam.log 2>/dev/null | tail -n 1 || true)"
echo "=== HIL_PHASE5B_END ==="
"""
        )

    p5c = (
        _POSIX_COMMON_HELPERS
        + """
echo "=== HIL_PHASE5C_START ==="
SUP_PID=$(head -n 1 /run/mzd-init/supervise-mzd-guest.pid 2>/dev/null | tr -d ' \\t\\r\\n')
[ -n "$SUP_PID" ] && kill -CONT "$SUP_PID" 2>/dev/null || true
echo 0 > /sys/class/gpio/gpio43/active_low 2>/dev/null || true
sleep 1
echo "REV_OFF_JSON=$(/usr/bin/mzdctl status --json 2>/dev/null || echo ERR)"
echo "=== HIL_PHASE5C_END ==="
"""
    )

    p6 = (
        _POSIX_COMMON_HELPERS
        + """
echo "=== HIL_PHASE6_START ==="
echo "FINAL_STATUS_JSON=$(/usr/bin/mzdctl status --json 2>/dev/null || echo ERR)"
echo "CAM_PIPELINE_MODE=$(cat /run/mzd-init/camera-pipeline-mode 2>/dev/null || echo unknown)"
echo "CAM_LAST_FRAME=$(grep -E 'V4L2_CAM_(FRAME|WARM_DMA|FMT):' /tmp/v4l2_cam.log 2>/dev/null | tail -n 1 || true)"
echo "CAM_SIG1_COUNT=$(grep -cE 'V4L2_CAM_FRAME:.*sig=1' /tmp/v4l2_cam.log 2>/dev/null || true)"
echo "FINAL_DMESG_ERRORS=$(dmesg 2>/dev/null | grep -icE 'oops|BUG:|Call Trace|kernel panic' || true)"
if [ -r /var/lib/greenlight/carplay/homekit.bin ]; then
  echo "HOMEKIT_SHA=$(sha256sum /var/lib/greenlight/carplay/homekit.bin | awk '{print $1}')"
elif [ -r /var/lib/mzd/cprxd/homekit.bin ]; then
  echo "HOMEKIT_SHA=$(sha256sum /var/lib/mzd/cprxd/homekit.bin | awk '{print $1}')"
else
  echo "HOMEKIT_SHA=ABSENT"
fi
if [ -r /mnt/cmuboot/mzd-vault.bin ]; then
  echo "VAULT_SHA=$(sha256sum /mnt/cmuboot/mzd-vault.bin | awk '{print $1}')"
elif [ -r /mnt/cmuboot/greenlight-vault.bin ]; then
  echo "VAULT_SHA=$(sha256sum /mnt/cmuboot/greenlight-vault.bin | awk '{print $1}')"
else
  echo "VAULT_SHA=ABSENT"
fi
echo "--- MZDCTL_DIAG_START ---"
/usr/bin/mzdctl diag 2>&1
echo "DIAG_RC=$?"
echo "--- MZDCTL_DIAG_END ---"
echo "=== HIL_PHASE6_END ==="
"""
    )

    scripts: Dict[str, str] = {
        "phase1_preflight.sh": p1,
        "phase3_perf.sh": p3,
        "phase5a_rev_engage.sh": p5a,
        "phase5c_rev_release.sh": p5c,
        "phase6_final.sh": p6,
    }
    if image_profile == "composed":
        scripts["phase2_carplay.sh"] = p2
        scripts["phase4_pair_coex.sh"] = p4
        scripts["phase5b_rev_reclaim.sh"] = p5b
    return scripts
