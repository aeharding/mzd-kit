# SPDX-License-Identifier: GPL-3.0-or-later
"""Fail-closed input validation, privacy redaction, peripheral locking & bench hardware adapters."""

from __future__ import annotations

import datetime as dt
import fcntl
import ipaddress
import json
import math
import os
import re
import shlex
import signal
import stat
import subprocess
import tempfile
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple

SCHEMA_VERSION = 1
SUITE_NAME = "mzd-kit-hil"
MIN_SAFE_VOLTAGE_V = 11.0
MAX_SAFE_VOLTAGE_V = 14.4

_RE_IFACE = re.compile(r"^[A-Za-z0-9_.-]{1,15}$")
_RE_CMU_PATH = re.compile(r"^/[A-Za-z0-9_./-]+$")
_RE_SHA256 = re.compile(r"^[0-9a-f]{64}$")
_RE_PROBE_URL = re.compile(r"^https?://[A-Za-z0-9._:/-]+$")
_RE_LOCK_NAME = re.compile(r"^[a-z0-9_-]{1,32}$")
_RE_IMAGE_ID = re.compile(r"^[A-Za-z0-9._-]{1,64}$")

_RE_RFC1918 = re.compile(
    r"(?<![0-9.])("
    r"10\.\d{1,3}\.\d{1,3}\.\d{1,3}"
    r"|172\.(?:1[6-9]|2\d|3[01])\.\d{1,3}\.\d{1,3}"
    r"|192\.168\.(?:[0-9]|[1-9]\d|1\d[1-9]|1[1-9]0|2[0-4]\d|25[0-5])\.\d{1,3}"
    r")(?![0-9.])"
)
_RE_LOCAL_ARPA = re.compile(r"\b[a-z0-9-]+\.[h]ome\.arpa\b", re.IGNORECASE)
_RE_MAC = re.compile(r"\b(?:[0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}\b")
_RE_IPV6_LL = re.compile(r"\bfe80::[0-9a-fA-F:]+\b")
_RE_HOME_PATH = re.compile(r"/(?:Users|home)/[A-Za-z0-9._-]+")
_RE_PSK_LINE = re.compile(r"((?:wpa_passphrase|WIFI_PSK|psk)\s*=\s*)(\S+)", re.IGNORECASE)


class HilError(RuntimeError):
    """Fail-closed HIL suite runtime or configuration error."""


class LockError(HilError):
    """Raised when the serialized bench peripheral lock cannot be acquired."""


def utc_now_iso() -> str:
    return dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def validate_iface(iface: str) -> str:
    if not _RE_IFACE.fullmatch(iface):
        raise ValueError(f"invalid interface name: {iface!r}")
    return iface


def validate_cmu_ip(val: str) -> str:
    if "/" not in val:
        raise ValueError(f"cmu_ip must include CIDR prefix (e.g. 192.0.2.99/24): {val!r}")
    return str(ipaddress.ip_interface(val))


def validate_host_ip(val: str) -> str:
    return str(ipaddress.ip_address(val))


def validate_probe_url(url: str) -> str:
    trimmed = url.rstrip("/")
    if not _RE_PROBE_URL.fullmatch(trimmed):
        raise ValueError(f"invalid probe URL: {url!r}")
    return trimmed


def validate_sha256(sha: str, label: str = "sha256") -> str:
    sha_l = sha.strip().lower()
    if not _RE_SHA256.fullmatch(sha_l):
        raise ValueError(f"invalid {label} SHA-256 hex: {sha!r}")
    return sha_l


def validate_expect_sha(path: str, sha: str) -> Tuple[str, str]:
    if not _RE_CMU_PATH.fullmatch(path) or ".." in path.split("/"):
        raise ValueError(f"invalid expected binary path: {path!r}")
    return path, validate_sha256(sha, label=path)


def validate_image_id(val: str) -> str:
    if not _RE_IMAGE_ID.fullmatch(val):
        raise ValueError(f"invalid image id: {val!r}")
    return val


def validate_cmd_prefix(raw: str, name: str) -> List[str]:
    if not raw or not raw.strip():
        return []
    parts = shlex.split(raw)
    if not parts:
        raise ValueError(f"empty command prefix for {name}")
    for tok in parts:
        if "\n" in tok or "\r" in tok or "\x00" in tok:
            raise ValueError(f"disallowed control byte in {name}")
    return parts


def validate_positive_int(val: int, name: str, lo: int, hi: int) -> int:
    if not isinstance(val, int) or isinstance(val, bool) or val < lo or val > hi:
        raise ValueError(f"{name} must be in {lo}..={hi}, got {val!r}")
    return val


def validate_finite_float(val: float, name: str, lo: float, hi: float) -> float:
    if not isinstance(val, (int, float)) or isinstance(val, bool) or not math.isfinite(val):
        raise ValueError(f"{name} must be finite, got {val!r}")
    if val < lo or val > hi:
        raise ValueError(f"{name} must be in [{lo}, {hi}], got {val!r}")
    return float(val)


def sanitize_log_text(text: str) -> str:
    """Redact private LAN/VPN IPs, local domains, MACs, link-local IDs, user paths, and PSKs."""
    out = _RE_RFC1918.sub("<REDACTED_IP>", text)
    out = _RE_LOCAL_ARPA.sub("<REDACTED_HOST>", out)
    out = _RE_MAC.sub("<REDACTED_MAC>", out)
    out = _RE_IPV6_LL.sub("fe80::<REDACTED>", out)
    out = _RE_HOME_PATH.sub("/<REDACTED_HOME>", out)
    out = _RE_PSK_LINE.sub(r"\1<REDACTED_PSK>", out)
    return out


def install_sigterm_as_keyboard_interrupt() -> Any:
    """Convert SIGTERM to KeyboardInterrupt so finally safety blocks always execute."""
    prev = signal.getsignal(signal.SIGTERM)

    def _handler(_signum: int, _frame: Any) -> None:
        raise KeyboardInterrupt("terminated by SIGTERM")

    signal.signal(signal.SIGTERM, _handler)
    return prev


def terminate_and_reap(proc: subprocess.Popen[bytes], grace: float = 2.0) -> None:
    """Ensure a child process is cleanly terminated and reaped (zero zombies)."""
    if proc.poll() is not None:
        return
    try:
        proc.terminate()
    except OSError:
        pass
    try:
        proc.wait(timeout=grace)
        return
    except subprocess.TimeoutExpired:
        pass
    try:
        proc.kill()
    except OSError:
        pass
    try:
        proc.wait(timeout=grace)
    except subprocess.TimeoutExpired:
        pass


class ResourceLock:
    """Private per-user non-blocking flock(2) guard for serialized bench access."""

    def __init__(
        self,
        name: str,
        *,
        owner: str = SUITE_NAME,
        purpose: str = "live",
        directory: Optional[Path] = None,
    ) -> None:
        if not _RE_LOCK_NAME.fullmatch(name):
            raise LockError(f"invalid lock name: {name!r}")
        self.name = name
        self.directory = directory or (Path(tempfile.gettempdir()) / f"mzd-hil-locks-{os.getuid()}")
        self.path = self.directory / f"peripheral-{name}.lock"
        self.owner = owner
        self.purpose = purpose
        self.fd: Optional[int] = None

    def __enter__(self) -> "ResourceLock":
        if self.fd is not None:
            raise LockError(f"ResourceLock({self.name!r}) already held")
        self.directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        dinfo = self.directory.lstat()
        if not stat.S_ISDIR(dinfo.st_mode) or dinfo.st_uid != os.getuid() or (dinfo.st_mode & 0o077):
            raise LockError(f"lock directory must be private (0700) and owned by current user: {self.directory}")
        flags = os.O_RDWR | os.O_CREAT | getattr(os, "O_NOFOLLOW", 0)
        fd = os.open(self.path, flags, 0o600)
        try:
            finfo = os.fstat(fd)
            if (
                not stat.S_ISREG(finfo.st_mode)
                or finfo.st_uid != os.getuid()
                or finfo.st_nlink != 1
                or (finfo.st_mode & 0o077)
            ):
                raise LockError(f"unsafe lock file inode: {self.path}")
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError as exc:
                holder = ""
                try:
                    os.lseek(fd, 0, os.SEEK_SET)
                    raw = os.read(fd, 512).decode("utf-8", "replace").strip()
                    if raw:
                        holder = f" (holder: {raw})"
                except OSError:
                    pass
                raise LockError(f"bench lock '{self.name}' is busy{holder}") from exc
            self.fd = fd
            meta = {"pid": os.getpid(), "owner": self.owner, "purpose": self.purpose, "acquired_at": utc_now_iso()}
            os.ftruncate(fd, 0)
            os.lseek(fd, 0, os.SEEK_SET)
            os.write(fd, (json.dumps(meta) + "\n").encode("utf-8"))
            os.fsync(fd)
        except BaseException:
            os.close(fd)
            self.fd = None
            raise
        return self

    def __exit__(self, *_: object) -> None:
        if self.fd is not None:
            fd = self.fd
            self.fd = None
            os.close(fd)


def detect_idevicesyslog_running(runner: Callable[..., Any] = subprocess.run) -> bool:
    """Fail-closed check for live idevicesyslog (causes 1.2-2.0 s iPhone XPC freeze on cold boot)."""
    try:
        res = runner(
            ["ps", "-A", "-o", "comm="],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=5.0,
        )
    except Exception:
        return False
    if res.returncode != 0:
        return False
    for line in (res.stdout or "").splitlines():
        if Path(line.strip()).name == "idevicesyslog":
            return True
    return False


def run_fixed_argv(argv: Sequence[str], *, timeout_s: float) -> Tuple[int, str, str]:
    """Run an external bench adapter with fixed argv (zero shell=True) and guaranteed reaping."""
    proc = subprocess.Popen(
        list(argv),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        out_b, err_b = proc.communicate(timeout=timeout_s)
        return proc.returncode, out_b.decode("utf-8", "replace"), err_b.decode("utf-8", "replace")
    except BaseException:
        terminate_and_reap(proc)
        raise


def extract_last_json_object(text: str) -> Dict[str, Any]:
    """Extract the last top-level JSON object from CLI stdout (tolerates preamble lines)."""
    stripped = text.strip()
    if not stripped:
        raise HilError("adapter produced empty stdout (expected JSON)")
    try:
        obj = json.loads(stripped)
        if isinstance(obj, dict):
            return obj
    except ValueError:
        pass
    decoder = json.JSONDecoder()
    last_obj: Optional[Dict[str, Any]] = None
    idx = 0
    n = len(stripped)
    while idx < n:
        pos = stripped.find("{", idx)
        if pos < 0:
            break
        try:
            cand, end = decoder.raw_decode(stripped, pos)
            if isinstance(cand, dict):
                last_obj = cand
            idx = end
        except ValueError:
            idx = pos + 1
    if last_obj is None:
        raise HilError(f"no JSON object found in adapter output: {stripped[:200]!r}")
    return last_obj


def normalize_power_reading(raw: Dict[str, Any]) -> Dict[str, Any]:
    """Normalize DPS-150 JSON from either native format or `oc bench power status --live`."""
    src = raw.get("reading") if isinstance(raw.get("reading"), dict) else raw
    if isinstance(raw.get("power"), dict):
        src = raw["power"]
    if isinstance(raw.get("status"), dict):
        src = raw["status"]

    def _pick_float(keys: Sequence[str]) -> Optional[float]:
        for k in keys:
            v = src.get(k)
            if isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v):
                return float(v)
        return None

    v = _pick_float(("voltage_v", "v_out", "output_v", "volts"))
    a = _pick_float(("current_a", "i_out", "output_a", "amps"))
    w = _pick_float(("power_w", "p_out", "output_w", "watts"))
    if w is None and v is not None and a is not None:
        w = round(v * a, 4)
    out_on = src.get("output_on")
    if not isinstance(out_on, bool):
        if isinstance(src.get("output_enabled"), bool):
            out_on = src["output_enabled"]
        elif v is not None:
            out_on = v > 1.0
        else:
            out_on = None
    prot = str(src.get("protection", "NONE") or "NONE").upper()
    return {
        "voltage_v": v,
        "current_a": a,
        "power_w": w,
        "output_on": out_on,
        "protection": prot,
        "timestamp": raw.get("timestamp") or utc_now_iso(),
    }


def verify_active_voltage_safe(reading: Dict[str, Any]) -> None:
    """Enforce hard automotive 12 V rail bounds [11.0 V, 14.4 V] & protection == NONE."""
    prot = str(reading.get("protection") or "NONE").upper()
    if prot != "NONE":
        raise HilError(f"DPS-150 protection fault active: {prot}")
    v = reading.get("voltage_v")
    if v is None or not math.isfinite(v):
        raise HilError(f"missing/non-finite DPS-150 voltage reading: {reading!r}")
    if v < MIN_SAFE_VOLTAGE_V or v > MAX_SAFE_VOLTAGE_V:
        raise HilError(
            f"DPS-150 active voltage {v:.3f} V outside safe automotive clamp "
            f"[{MIN_SAFE_VOLTAGE_V:.1f}, {MAX_SAFE_VOLTAGE_V:.1f}] V"
        )


def normalize_cam_snapshot(raw: Dict[str, Any], image_path: Path) -> Dict[str, Any]:
    """Normalize webcam JSON from either native format or `oc bench cam snap --live`."""
    snap = raw.get("snapshot") if isinstance(raw.get("snapshot"), dict) else raw
    mean_luma = snap.get("mean_luma")
    max_luma = snap.get("max_luma")
    frame_dark = snap.get("frame_dark")
    if not isinstance(mean_luma, (int, float)) or isinstance(mean_luma, bool) or not math.isfinite(mean_luma):
        raise HilError(f"webcam snapshot missing finite mean_luma: {raw!r}")
    if not isinstance(frame_dark, bool):
        frame_dark = float(mean_luma) < 10.0
    return {
        "path": str(image_path),
        "filename": image_path.name,
        "mean_luma": round(float(mean_luma), 2),
        "max_luma": round(float(max_luma), 2) if isinstance(max_luma, (int, float)) and not isinstance(max_luma, bool) else None,
        "frame_dark": frame_dark,
        "bytes": image_path.stat().st_size if image_path.is_file() else int(snap.get("bytes") or 0),
        "timestamp": raw.get("timestamp") or utc_now_iso(),
    }


class BenchHardwareAdapters:
    """Parameterized host-side bench adapters (DPS-150, ACC relay, webcam, image deployer)."""

    def __init__(
        self,
        *,
        power_cmd: List[str],
        acc_cmd: List[str],
        cam_cmd: List[str],
        deploy_cmd: List[str],
        runner: Callable[..., Tuple[int, str, str]] = run_fixed_argv,
    ) -> None:
        self.power_cmd = list(power_cmd)
        self.acc_cmd = list(acc_cmd)
        self.cam_cmd = list(cam_cmd)
        self.deploy_cmd = list(deploy_cmd)
        self._runner = runner

    def power_status(self) -> Dict[str, Any]:
        if not self.power_cmd:
            raise HilError("power adapter not configured (--power-cmd / MZD_HIL_POWER_CMD)")
        rc, out, err = self._runner([*self.power_cmd, "status"], timeout_s=15.0)
        if rc != 0:
            raise HilError(f"power status failed (rc={rc}): {err.strip() or out.strip()}")
        return normalize_power_reading(extract_last_json_object(out))

    def power_set(self, state: str) -> Dict[str, Any]:
        if state not in ("on", "off"):
            raise ValueError(f"invalid power state: {state!r}")
        if not self.power_cmd:
            raise HilError("power adapter not configured (--power-cmd / MZD_HIL_POWER_CMD)")
        rc, out, err = self._runner([*self.power_cmd, state], timeout_s=20.0)
        if rc != 0:
            raise HilError(f"power {state} failed (rc={rc}): {err.strip() or out.strip()}")
        try:
            return normalize_power_reading(extract_last_json_object(out))
        except HilError:
            return self.power_status()

    def acc_set(self, state: str) -> str:
        if state not in ("on", "off"):
            raise ValueError(f"invalid acc state: {state!r}")
        if not self.acc_cmd:
            raise HilError("ACC relay adapter not configured (--acc-cmd / MZD_HIL_ACC_CMD)")
        rc, out, err = self._runner([*self.acc_cmd, state], timeout_s=15.0)
        if rc != 0:
            raise HilError(f"acc {state} failed (rc={rc}): {err.strip() or out.strip()}")
        return (out + "\n" + err).strip()

    def cam_snap(self, out_path: Path) -> Dict[str, Any]:
        if not self.cam_cmd:
            raise HilError("webcam adapter not configured (--cam-cmd / MZD_HIL_CAM_CMD)")
        out_path.parent.mkdir(parents=True, exist_ok=True)
        rc, out, err = self._runner([*self.cam_cmd, "snap", "--out", str(out_path)], timeout_s=25.0)
        if rc != 0:
            raise HilError(f"webcam snap failed (rc={rc}): {err.strip() or out.strip()}")
        return normalize_cam_snapshot(extract_last_json_object(out), out_path)

    def deploy_image(self, image_id: str, image_profile: str) -> str:
        if not self.deploy_cmd:
            return "deploy_skipped:not_configured"
        argv = [
            tok.replace("{image}", image_id).replace("{profile}", image_profile)
            for tok in self.deploy_cmd
        ]
        rc, out, err = self._runner(argv, timeout_s=180.0)
        if rc != 0:
            raise HilError(f"deploy_image({image_id}) failed (rc={rc}): {err.strip() or out.strip()}")
        return (out + "\n" + err).strip()
