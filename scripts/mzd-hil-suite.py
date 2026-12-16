#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""
mzd-kit — Automated Hardware-in-the-Loop (HIL) Bench Suite for Release Candidates (#19)

Repeatable, fail-closed release-candidate silicon verifier emitting machine-readable
JSON (`report.json`) and a self-contained HTML summary (`index.html`).

Dry-run by default: zero live UART2 / ACC / DPS-150 / webcam operations unless `--live`.
All lab parameters come strictly from `--config`, `MZD_HIL_*` env vars, or CLI flags.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import signal
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

sys.path.insert(0, str(Path(__file__).resolve().parent))

from hil.evaluate import assemble_report  # noqa: E402
from hil.report import render_html_report  # noqa: E402
from hil.runner import resolve_image_plan, run_live_image, run_replay_dir  # noqa: E402
from hil.safety import (  # noqa: E402
    BenchHardwareAdapters,
    ResourceLock,
    install_sigterm_as_keyboard_interrupt,
    utc_now_iso,
    validate_cmd_prefix,
    validate_cmu_ip,
    validate_expect_sha,
    validate_host_ip,
    validate_iface,
    validate_image_id,
    validate_positive_int,
    validate_probe_url,
    validate_sha256,
)
from hil.selftest import run_selftest  # noqa: E402
from hil.target import SuiteConfig, build_phase_scripts  # noqa: E402


# Fail-closed cold-boot regression budgets (ACC ON -> painted Home).
# Walk-Up #4 baseline regressed to stage1_us=1,399,000 / mzd_guest_spawned_ms=2,310 /
# first_painted_home_ms=7,030; these budgets catch boot regressions automatically in HIL.
DEFAULT_COLD_BOOT_BUDGETS: Dict[str, int] = {
    "stage1_us": 1_000_000,
    "mzd_guest_spawned_ms": 1_500,
    "first_painted_home_ms": 3_800,
}

# Default fail-closed cold-boot -> first CarPlay frame on screen budget (ACC ON ->
# `mzd_guest`'s `vpu_first_idr_presented`, including Stage 1). Walk-Up #7 real-car baseline
# was ~12,533 ms (Wave 11 bench SE 15,170-16,300 ms); target is <= 10,000 ms (10.0 s).
DEFAULT_CARPLAY_COLD_BOOT_BUDGET_MS: float = 10_000.0

_RE_STAGE1_US = re.compile(r"\bmzd_boot\.stage1_us=(\d+)\b")
_RE_BOOT_STAGE_KV = re.compile(r"\bBOOT_STAGE\s+stage=([A-Za-z0-9_.-]+)\s+ts_us=(\d+)\b")
_RE_BOOT_STAGE_POS = re.compile(r"\bBOOT_STAGE\s+([A-Za-z][A-Za-z0-9_.-]*)\s+(\d+)\b")

_WATERFALL_HOPS: Tuple[Tuple[str, str, str], ...] = (
    ("guest_spawned_to_backlight_ms", "mzd_guest_spawned", "backlight_revealed"),
    ("backlight_to_kodo_warmed_ms", "backlight_revealed", "kodo_warmed"),
    ("kodo_warmed_to_gate_warmed_ms", "kodo_warmed", "guest_first_frame_gate_warmed"),
    ("gate_warmed_to_p4_rw_ready_ms", "guest_first_frame_gate_warmed", "p4_rw_ready"),
    ("kodo_warmed_to_bt_ready_ms", "kodo_warmed", "bt_ready"),
    ("kodo_warmed_to_wifi_ap_ready_ms", "kodo_warmed", "wifi_ap_ready"),
    ("kodo_warmed_to_cprxd_spawned_ms", "kodo_warmed", "svc_cprxd_spawned"),
    ("kodo_warmed_to_bt_page_ms", "kodo_warmed", "bt_page_sent"),
    ("cprxd_spawned_to_bt_page_ms", "svc_cprxd_spawned", "bt_page_sent"),
    ("bt_page_to_iap2_ms", "bt_page_sent", "iap2_connected"),
    ("iap2_to_wifi_sent_ms", "iap2_connected", "iap2_wifi_sent"),
    ("wifi_sent_to_mdns_ctrl_ms", "iap2_wifi_sent", "mdns_ctrl_found"),
    ("mdns_ctrl_to_ctrl_invite_ms", "mdns_ctrl_found", "ctrl_invite_ok"),
    ("ctrl_invite_to_rtsp_setup_ms", "ctrl_invite_ok", "rtsp_setup"),
    ("rtsp_setup_to_setup_screen_ms", "rtsp_setup", "setup_screen"),
    ("setup_screen_to_cprxd_first_idr_ms", "setup_screen", "screen_first_idr"),
    ("cprxd_first_idr_to_guest_present_ms", "screen_first_idr", "vpu_first_idr_presented"),
)


def _is_valid_positive_number(val: Any) -> bool:
    return (
        not isinstance(val, bool)
        and isinstance(val, (int, float))
        and math.isfinite(float(val))
        and float(val) > 0.0
    )


def _read_regular_text(path: Path, label: str) -> str:
    if path.is_symlink():
        raise ValueError(f"refusing symlink {label}: {path}")
    if not path.is_file():
        raise ValueError(f"{label} not found: {path}")
    return path.read_text(encoding="utf-8", errors="replace")


def parse_stage1_us_from_text(text: str) -> Optional[int]:
    m = _RE_STAGE1_US.search(text)
    if not m:
        return None
    val = int(m.group(1))
    return val if val > 0 else None


def parse_boot_stages_from_text(text: str) -> Dict[str, int]:
    """Parse first-occurrence `BOOT_STAGE` timestamps (us) from init/guest/cprxd logs.

    Supports both `BOOT_STAGE stage=<name> ts_us=<us>` (mzd-guest/cprxd) and positional
    `BOOT_STAGE <name> <us>` (/init & settle-boot.sh). Preserves the FIRST valid positive
    occurrence per stage so later phone-switch or reconnect cycles never overwrite cold boot.
    """
    stages: Dict[str, int] = {}
    for line in text.splitlines():
        if "BOOT_STAGE" not in line:
            continue
        m = _RE_BOOT_STAGE_KV.search(line)
        if not m:
            m = _RE_BOOT_STAGE_POS.search(line)
        if not m:
            continue
        name = m.group(1)
        ts_us = int(m.group(2))
        if ts_us > 0:
            stages.setdefault(name, ts_us)
    return stages


def _build_cold_boot_waterfall(
    stage1_us: Optional[int],
    init_stages: Dict[str, int],
    guest_stages: Dict[str, int],
    cprxd_stages: Dict[str, int],
) -> Dict[str, Any]:
    merged_us: Dict[str, int] = {}
    for src in (init_stages, cprxd_stages, guest_stages):
        for k, v in src.items():
            if v > 0:
                merged_us[k] = v
    # Preserve `vpu_first_idr_presented` strictly from `mzd-guest` (true on-screen CarPlay draw),
    # never substituting `vpu-daemon` or `cprxd` markers.
    if "vpu_first_idr_presented" in guest_stages:
        merged_us["vpu_first_idr_presented"] = guest_stages["vpu_first_idr_presented"]
    else:
        merged_us.pop("vpu_first_idr_presented", None)
    if "screen_first_idr" not in cprxd_stages and "first_idr" in cprxd_stages:
        merged_us["screen_first_idr"] = cprxd_stages["first_idr"]

    ordered_keys = sorted(merged_us.keys(), key=lambda k: (merged_us[k], k))
    stages_mono_ms: Dict[str, float] = {k: round(merged_us[k] / 1000.0, 3) for k in ordered_keys}
    stage1_ms = round(stage1_us / 1000.0, 3) if stage1_us and stage1_us > 0 else None
    stages_acc_ms: Dict[str, float] = (
        {k: round(stage1_ms + ms, 3) for k, ms in stages_mono_ms.items()}
        if stage1_ms is not None
        else {}
    )
    hops_ms: Dict[str, float] = {}
    if stage1_ms is not None:
        hops_ms["stage1_ms"] = stage1_ms
    if "mzd_guest_spawned" in merged_us:
        hops_ms["linux_to_guest_spawned_ms"] = round(merged_us["mzd_guest_spawned"] / 1000.0, 3)
    for hop_name, start_k, end_k in _WATERFALL_HOPS:
        if start_k in merged_us and end_k in merged_us:
            hops_ms[hop_name] = round((merged_us[end_k] - merged_us[start_k]) / 1000.0, 3)

    return {
        "stages_mono_ms": stages_mono_ms,
        "stages_acc_ms": stages_acc_ms,
        "hops_ms": hops_ms,
    }


def extract_cold_boot_metrics_from_texts(
    *,
    cmdline_text: str = "",
    uart_text: str = "",
    guest_text: str = "",
    cprxd_text: str = "",
) -> Dict[str, Any]:
    stage1_us = parse_stage1_us_from_text(cmdline_text)
    if stage1_us is None and uart_text:
        stage1_us = parse_stage1_us_from_text(uart_text)

    init_stages = parse_boot_stages_from_text(uart_text) if uart_text else {}
    guest_stages = parse_boot_stages_from_text(guest_text) if guest_text else {}
    cprxd_stages = parse_boot_stages_from_text(cprxd_text) if cprxd_text else {}

    out: Dict[str, Any] = {}
    if stage1_us is not None:
        out["stage1_us"] = stage1_us
    if "mzd_guest_spawned" in init_stages:
        out["mzd_guest_spawned_ms"] = round(init_stages["mzd_guest_spawned"] / 1000.0, 3)
    home_us = guest_stages.get("backlight_revealed") or guest_stages.get("kodo_first_frame")
    if stage1_us is not None and home_us is not None:
        out["first_painted_home_ms"] = round((stage1_us + home_us) / 1000.0, 3)

    guest_idr_us = guest_stages.get("vpu_first_idr_presented")
    if guest_idr_us is not None:
        out["vpu_first_idr_presented_us"] = guest_idr_us
        if stage1_us is not None:
            out["acc_to_carplay_first_idr_ms"] = round((stage1_us + guest_idr_us) / 1000.0, 3)

    cprxd_idr_us = cprxd_stages.get("screen_first_idr") or cprxd_stages.get("first_idr")
    if cprxd_idr_us is not None:
        out["cprxd_screen_first_idr_ms"] = round(cprxd_idr_us / 1000.0, 3)
        if stage1_us is not None:
            out["acc_to_cprxd_first_idr_ms"] = round((stage1_us + cprxd_idr_us) / 1000.0, 3)
        if guest_idr_us is not None:
            out["cprxd_first_idr_to_guest_present_ms"] = round(
                (guest_idr_us - cprxd_idr_us) / 1000.0, 3
            )

    if init_stages or guest_stages or cprxd_stages or stage1_us is not None:
        out["waterfall"] = _build_cold_boot_waterfall(
            stage1_us, init_stages, guest_stages, cprxd_stages
        )
    return out


def extract_cold_boot_metrics_from_logs(
    *,
    cmdline_path: Optional[Path] = None,
    uart_log_path: Optional[Path] = None,
    guest_log_path: Optional[Path] = None,
    cprxd_log_path: Optional[Path] = None,
) -> Dict[str, Any]:
    cmdline_text = _read_regular_text(cmdline_path, "cmdline file") if cmdline_path else ""
    uart_text = _read_regular_text(uart_log_path, "UART boot log") if uart_log_path else ""
    guest_text = _read_regular_text(guest_log_path, "mzd-guest log") if guest_log_path else ""
    cprxd_text = _read_regular_text(cprxd_log_path, "cprxd log") if cprxd_log_path else ""
    return extract_cold_boot_metrics_from_texts(
        cmdline_text=cmdline_text,
        uart_text=uart_text,
        guest_text=guest_text,
        cprxd_text=cprxd_text,
    )


def _split_phase2_log_sections(phase2_text: str) -> Tuple[str, str]:
    """Split HIL `phase2.log` into `(cprxd_section, guest_section)` using exact markers."""
    cprxd_lines: List[str] = []
    guest_lines: List[str] = []
    section = ""
    for line in phase2_text.splitlines():
        s = line.strip()
        if s == "--- CPRXD_LOG_TAIL ---":
            section = "cprxd"
            continue
        if s == "--- GUEST_LOG_HEAD ---":
            section = "guest"
            continue
        if s.startswith("=== HIL_PHASE2_END"):
            section = ""
            continue
        if section == "cprxd":
            cprxd_lines.append(line)
        elif section == "guest":
            guest_lines.append(line)
    return "\n".join(cprxd_lines), "\n".join(guest_lines)


def _discover_hil_dir_log_metrics(root: Path) -> Dict[str, Any]:
    """Best-effort harvest of cold-boot + CarPlay logs from a live/replay HIL directory."""
    cmdline_text = ""
    uart_parts: List[str] = []
    guest_text = ""
    cprxd_text = ""

    for cand in (root / "cmdline.txt", root / "logs" / "cmdline.txt"):
        if cand.is_symlink():
            raise ValueError(f"refusing symlink cmdline file: {cand}")
        if cand.is_file():
            cmdline_text = cand.read_text(encoding="utf-8", errors="replace")
            break
    for cand in (root / "mzd-guest.log", root / "logs" / "mzd-guest.log"):
        if cand.is_symlink():
            raise ValueError(f"refusing symlink mzd-guest log: {cand}")
        if cand.is_file():
            guest_text = cand.read_text(encoding="utf-8", errors="replace")
            break
    for cand in (root / "cprxd.log", root / "logs" / "cprxd.log"):
        if cand.is_symlink():
            raise ValueError(f"refusing symlink cprxd log: {cand}")
        if cand.is_file():
            cprxd_text = cand.read_text(encoding="utf-8", errors="replace")
            break
    for cand in (root / "boot.log", root / "uart.log", root / "logs" / "boot.log"):
        if cand.is_symlink():
            raise ValueError(f"refusing symlink UART boot log: {cand}")
        if cand.is_file():
            uart_parts.append(cand.read_text(encoding="utf-8", errors="replace"))

    # Also check per-image live/replay HIL logs (`<root>/logs/<image>/` or `<root>/<image>/`),
    # preferring composed images (which run `phase2.log` containing CarPlay & guest logs).
    scan_dirs: List[Path] = []
    for base in (root / "logs", root):
        if base.is_dir() and not base.is_symlink():
            for child in sorted(base.iterdir()):
                if child.is_dir() and not child.is_symlink():
                    scan_dirs.append(child)
    scan_dirs.sort(key=lambda d: (0 if (d / "phase2.log").is_file() else 1, d.name))
    for img_dir in scan_dirs:
        p2 = img_dir / "phase2.log"
        if p2.is_file() and not p2.is_symlink():
            p2_cprxd, p2_guest = _split_phase2_log_sections(
                p2.read_text(encoding="utf-8", errors="replace")
            )
            if not cprxd_text and p2_cprxd:
                cprxd_text = p2_cprxd
            if not guest_text and p2_guest:
                guest_text = p2_guest
        for fname in ("boot.log", "phase1.log"):
            fpath = img_dir / fname
            if fpath.is_file() and not fpath.is_symlink():
                uart_parts.append(fpath.read_text(encoding="utf-8", errors="replace"))
        if guest_text or cprxd_text:
            break

    return extract_cold_boot_metrics_from_texts(
        cmdline_text=cmdline_text,
        uart_text="\n".join(uart_parts),
        guest_text=guest_text,
        cprxd_text=cprxd_text,
    )


def merge_cold_boot_metrics(
    base: Optional[Dict[str, Any]],
    from_logs: Optional[Dict[str, Any]],
) -> Dict[str, Any]:
    merged: Dict[str, Any] = dict(base) if isinstance(base, dict) else {}
    if isinstance(from_logs, dict):
        for k, v in from_logs.items():
            if k not in merged or merged[k] is None:
                merged[k] = v
    # Recompute derived CarPlay / cprxd ACC totals when `stage1_us` came from JSON and log stages
    # came from `--guest-log` / `--cprxd-log` (or vice versa).
    stage1_us = merged.get("stage1_us")
    if _is_valid_positive_number(stage1_us):
        s1_ms = float(stage1_us) / 1000.0
        guest_idr_us = merged.get("vpu_first_idr_presented_us")
        if "acc_to_carplay_first_idr_ms" not in merged and _is_valid_positive_number(guest_idr_us):
            merged["acc_to_carplay_first_idr_ms"] = round(s1_ms + float(guest_idr_us) / 1000.0, 3)
        cprxd_idr_ms = merged.get("cprxd_screen_first_idr_ms")
        if "acc_to_cprxd_first_idr_ms" not in merged and _is_valid_positive_number(cprxd_idr_ms):
            merged["acc_to_cprxd_first_idr_ms"] = round(s1_ms + float(cprxd_idr_ms), 3)
        wf = merged.get("waterfall")
        if isinstance(wf, dict) and not wf.get("stages_acc_ms") and isinstance(wf.get("stages_mono_ms"), dict):
            wf = dict(wf)
            wf["stages_acc_ms"] = {
                k: round(s1_ms + float(v), 3) for k, v in wf["stages_mono_ms"].items()
            }
            hops = dict(wf.get("hops_ms") or {})
            hops.setdefault("stage1_ms", round(s1_ms, 3))
            wf["hops_ms"] = hops
            merged["waterfall"] = wf
    return merged


def load_cold_boot_metrics_file(path: Path) -> Dict[str, Any]:
    if path.is_symlink():
        raise ValueError(f"refusing symlink cold-boot metrics file: {path}")
    if not path.is_file():
        raise ValueError(f"cold-boot metrics file not found: {path}")
    raw = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError(f"cold-boot metrics file must contain a JSON object: {path}")
    nested = raw.get("cold_boot")
    if isinstance(nested, dict):
        return nested
    return raw


def evaluate_cold_boot_budgets(
    metrics: Any,
    budgets: Optional[Dict[str, Any]] = None,
    *,
    require_carplay: bool = False,
    max_carplay_first_idr_ms: float = DEFAULT_CARPLAY_COLD_BOOT_BUDGET_MS,
) -> Dict[str, Any]:
    if not _is_valid_positive_number(max_carplay_first_idr_ms):
        raise ValueError(
            f"cold-boot budget `acc_to_carplay_first_idr_ms` must be a finite positive number, got {max_carplay_first_idr_ms!r}"
        )
    eff_carplay_budget = float(max_carplay_first_idr_ms)
    eff_budgets: Dict[str, float] = {k: float(v) for k, v in DEFAULT_COLD_BOOT_BUDGETS.items()}
    if budgets:
        for k, v in budgets.items():
            if k == "acc_to_carplay_first_idr_ms":
                if not _is_valid_positive_number(v):
                    raise ValueError(
                        f"cold-boot budget `{k}` must be a finite positive number, got {v!r}"
                    )
                eff_carplay_budget = float(v)
                continue
            if not isinstance(v, int) or isinstance(v, bool) or v <= 0:
                raise ValueError(f"cold-boot budget `{k}` must be a positive integer, got {v!r}")
            eff_budgets[k] = float(v)

    if not isinstance(metrics, dict):
        return {
            "overall_pass": False,
            "verdict": "FAIL",
            "checks": {},
            "failures": ["cold-boot metrics payload must be a JSON object"],
        }

    eff_metrics = merge_cold_boot_metrics(metrics, None)

    checks: Dict[str, Dict[str, Any]] = {}
    failures: List[str] = []
    for key, limit in eff_budgets.items():
        budget_out: Any = int(limit) if float(limit).is_integer() else limit
        if key not in eff_metrics or eff_metrics[key] is None:
            msg = f"missing required cold-boot metric `{key}` (budget <= {budget_out})"
            checks[key] = {"pass": False, "value": None, "budget": budget_out, "reason": msg}
            failures.append(msg)
            continue
        val = eff_metrics[key]
        if not _is_valid_positive_number(val):
            msg = f"invalid cold-boot metric `{key}`={val!r} (expected finite number > 0)"
            checks[key] = {"pass": False, "value": val, "budget": budget_out, "reason": msg}
            failures.append(msg)
            continue
        if float(val) > float(limit):
            msg = f"cold-boot regression on `{key}`: {val} > budget {budget_out}"
            checks[key] = {"pass": False, "value": val, "budget": budget_out, "reason": msg}
            failures.append(msg)
            continue
        checks[key] = {"pass": True, "value": val, "budget": budget_out, "reason": "within budget"}

    # Fail-closed CarPlay cold-boot gate (`acc_to_carplay_first_idr_ms` = Stage 1 + mzd-guest
    # `vpu_first_idr_presented`):
    # - Strictly REQUIRED when `require_carplay=True` (bench SE / CarPlay runs).
    # - Automatically ENFORCED whenever `acc_to_carplay_first_idr_ms` or `vpu_first_idr_presented_us`
    #   is present in `metrics` (even if `None`/corrupt or over budget).
    # - Gracefully skipped when `require_carplay=False` and no CarPlay marker is present.
    cp_key = "acc_to_carplay_first_idr_ms"
    cp_present = cp_key in eff_metrics or "vpu_first_idr_presented_us" in eff_metrics
    carplay_budget_status = "skipped_optional"
    if require_carplay or cp_present:
        if cp_key not in eff_metrics or eff_metrics[cp_key] is None:
            msg = (
                f"missing required cold-boot CarPlay metric `{cp_key}` "
                f"(need mzd_boot.stage1_us + mzd-guest BOOT_STAGE vpu_first_idr_presented; "
                f"budget <= {eff_carplay_budget})"
            )
            checks[cp_key] = {
                "pass": False,
                "value": None,
                "budget": eff_carplay_budget,
                "reason": msg,
            }
            failures.append(msg)
            carplay_budget_status = "fail"
        else:
            val = eff_metrics[cp_key]
            if not _is_valid_positive_number(val):
                msg = f"invalid cold-boot CarPlay metric `{cp_key}`={val!r} (expected finite number > 0)"
                checks[cp_key] = {
                    "pass": False,
                    "value": val,
                    "budget": eff_carplay_budget,
                    "reason": msg,
                }
                failures.append(msg)
                carplay_budget_status = "fail"
            elif float(val) > eff_carplay_budget:
                msg = f"cold-boot CarPlay regression on `{cp_key}`: {val} > budget {eff_carplay_budget}"
                checks[cp_key] = {
                    "pass": False,
                    "value": val,
                    "budget": eff_carplay_budget,
                    "reason": msg,
                }
                failures.append(msg)
                carplay_budget_status = "fail"
            else:
                checks[cp_key] = {
                    "pass": True,
                    "value": val,
                    "budget": eff_carplay_budget,
                    "reason": "within budget",
                }
                carplay_budget_status = "pass"

    ok = len(failures) == 0
    result: Dict[str, Any] = {
        "overall_pass": ok,
        "verdict": "PASS" if ok else "FAIL",
        "checks": checks,
        "failures": failures,
        "carplay_budget_status": carplay_budget_status,
    }
    for extra_key in (
        "cprxd_screen_first_idr_ms",
        "acc_to_cprxd_first_idr_ms",
        "cprxd_first_idr_to_guest_present_ms",
        "waterfall",
    ):
        if extra_key in eff_metrics and eff_metrics[extra_key] is not None:
            result[extra_key] = eff_metrics[extra_key]
    return result


def apply_cold_boot_gate_to_report(
    rep: Dict[str, Any],
    metrics_path: Optional[Path],
    budgets: Dict[str, Any],
    require_present: bool,
    *,
    require_carplay: bool = False,
    max_carplay_first_idr_ms: float = DEFAULT_CARPLAY_COLD_BOOT_BUDGET_MS,
    log_paths: Optional[Dict[str, Optional[Path]]] = None,
    auto_discover_dir: Optional[Path] = None,
) -> None:
    has_explicit_logs = bool(log_paths and any(v is not None for v in log_paths.values()))
    if metrics_path is None and not has_explicit_logs and not require_present and not require_carplay:
        return
    try:
        base_metrics: Optional[Dict[str, Any]] = (
            load_cold_boot_metrics_file(metrics_path) if metrics_path is not None else None
        )
        log_metrics: Optional[Dict[str, Any]] = None
        if has_explicit_logs and log_paths is not None:
            log_metrics = extract_cold_boot_metrics_from_logs(
                cmdline_path=log_paths.get("cmdline"),
                uart_log_path=log_paths.get("uart"),
                guest_log_path=log_paths.get("guest"),
                cprxd_log_path=log_paths.get("cprxd"),
            )
        elif auto_discover_dir is not None and auto_discover_dir.is_dir():
            discovered = _discover_hil_dir_log_metrics(auto_discover_dir)
            if discovered:
                log_metrics = discovered

        if base_metrics is None and not log_metrics:
            reason = (
                "missing required cold_boot_metrics.json or boot logs "
                "(--require-cold-boot-budget / --require-carplay)"
            )
            gate: Dict[str, Any] = {
                "overall_pass": False,
                "verdict": "FAIL",
                "checks": {},
                "failures": [reason],
            }
        else:
            merged = merge_cold_boot_metrics(base_metrics, log_metrics)
            gate = evaluate_cold_boot_budgets(
                merged,
                budgets,
                require_carplay=require_carplay,
                max_carplay_first_idr_ms=max_carplay_first_idr_ms,
            )
    except (OSError, ValueError, json.JSONDecodeError) as exc:
        gate = {
            "overall_pass": False,
            "verdict": "FAIL",
            "checks": {},
            "failures": [f"failed to load cold-boot metrics/logs: {exc}"],
        }
    rep["cold_boot_budget"] = gate
    if not gate["overall_pass"]:
        rep["overall_pass"] = False
        rep["verdict"] = "FAIL"


def run_cold_boot_budget_selftest() -> None:
    healthy = {
        "stage1_us": 720_000,
        "mzd_guest_spawned_ms": 1_120,
        "first_painted_home_ms": 3_250,
    }
    res_ok = evaluate_cold_boot_budgets(healthy)
    assert res_ok["overall_pass"] is True and res_ok["verdict"] == "PASS", f"expected PASS: {res_ok}"

    # Exact budget boundary passes cleanly.
    res_eq = evaluate_cold_boot_budgets(dict(DEFAULT_COLD_BOOT_BUDGETS))
    assert res_eq["overall_pass"] is True, f"exact boundary must PASS: {res_eq}"

    # Individual regressions (including actual Walk-Up #4 measurements) MUST fail closed.
    for key, bad_val in (
        ("stage1_us", 1_399_000),
        ("mzd_guest_spawned_ms", 2_310),
        ("first_painted_home_ms", 7_030),
    ):
        reg = dict(healthy)
        reg[key] = bad_val
        r = evaluate_cold_boot_budgets(reg)
        assert r["overall_pass"] is False and any(key in f for f in r["failures"]), (
            f"expected fail on `{key}`={bad_val}: {r}"
        )

    # Missing, None, bool, zero, negative, NaN, and string inputs MUST fail closed.
    for key in DEFAULT_COLD_BOOT_BUDGETS:
        missing = dict(healthy)
        missing.pop(key)
        assert evaluate_cold_boot_budgets(missing)["overall_pass"] is False
        for bad in (None, True, False, 0, -5, float("nan"), float("inf"), "900"):
            corrupt = dict(healthy)
            corrupt[key] = bad
            assert evaluate_cold_boot_budgets(corrupt)["overall_pass"] is False, (
                f"expected fail-closed for `{key}`={bad!r}"
            )

    # File loader supports nested {"cold_boot": {...}} and rejects symlinks fail-closed.
    with tempfile.TemporaryDirectory(prefix="mzd-hil-boot-gate-") as td:
        p = Path(td) / "cold_boot_metrics.json"
        p.write_text(json.dumps({"cold_boot": healthy}), encoding="utf-8")
        loaded = load_cold_boot_metrics_file(p)
        assert evaluate_cold_boot_budgets(loaded)["overall_pass"] is True
        sym = Path(td) / "link.json"
        sym.symlink_to(p)
        try:
            load_cold_boot_metrics_file(sym)
            raise AssertionError("symlink cold-boot metrics file must be rejected")
        except ValueError:
            pass

    # CarPlay cold-boot gate (`acc_to_carplay_first_idr_ms`):
    # 1. Backwards-compatible graceful skip when omitted and require_carplay=False.
    assert res_ok["carplay_budget_status"] == "skipped_optional"
    assert "acc_to_carplay_first_idr_ms" not in res_ok["checks"]

    # 2. Fail-closed when missing and require_carplay=True.
    res_req_missing = evaluate_cold_boot_budgets(healthy, require_carplay=True)
    assert res_req_missing["overall_pass"] is False
    assert res_req_missing["carplay_budget_status"] == "fail"
    assert any("acc_to_carplay_first_idr_ms" in f for f in res_req_missing["failures"])

    # 3. Under-budget and exact-boundary CarPlay pass cleanly (with and without require_carplay).
    cp_ok = dict(healthy, acc_to_carplay_first_idr_ms=8_950.5)
    r_cp_ok = evaluate_cold_boot_budgets(cp_ok, require_carplay=True)
    assert r_cp_ok["overall_pass"] is True and r_cp_ok["carplay_budget_status"] == "pass"
    r_cp_eq = evaluate_cold_boot_budgets(
        dict(healthy, acc_to_carplay_first_idr_ms=DEFAULT_CARPLAY_COLD_BOOT_BUDGET_MS),
        require_carplay=True,
    )
    assert r_cp_eq["overall_pass"] is True

    # 4. Over-budget CarPlay MUST fail closed BOTH with and without require_carplay when present.
    cp_reg = dict(healthy, acc_to_carplay_first_idr_ms=12_533.134)
    for req_flag in (False, True):
        r_reg = evaluate_cold_boot_budgets(cp_reg, require_carplay=req_flag)
        assert r_reg["overall_pass"] is False and r_reg["carplay_budget_status"] == "fail"
        assert any("acc_to_carplay_first_idr_ms" in f for f in r_reg["failures"])

    # 5. Corrupt/null/bool/non-finite CarPlay values MUST fail closed even without require_carplay.
    for bad in (None, True, False, 0, -10.0, float("nan"), float("inf"), "9500"):
        r_bad = evaluate_cold_boot_budgets(dict(healthy, acc_to_carplay_first_idr_ms=bad))
        assert r_bad["overall_pass"] is False, f"expected fail-closed for CarPlay={bad!r}"

    # 6. Real Walk-Up #7 log fixture (including later phone-switch reconnect at t=305s proving
    #    first-occurrence cold-boot timestamps are preserved and over-budget 12,533 ms fails!).
    w7_cmdline = (
        "console=ttymxc1,115200 cma=128M quiet rdinit=/init "
        "mzd_boot.stage1_ver=2.0.0 mzd_boot.stage1_us=778747 mzd_boot.target=os\n"
    )
    w7_uart = (
        "BOOT_STAGE mzd_guest_spawned 1420000\n"
        "BOOT_STAGE guest_first_frame_gate_warmed 3510000\n"
        "BOOT_STAGE p4_rw_ready 4545000\n"
        "BOOT_STAGE bt_ready 4951000\n"
        "BOOT_STAGE svc_cprxd_spawned 6120000\n"
        "BOOT_STAGE wifi_ap_ready 6708000\n"
    )
    w7_guest = (
        "BOOT_STAGE stage=backlight_revealed ts_us=2475329 detail=brightness_pct=70\n"
        "BOOT_STAGE stage=kodo_warmed ts_us=3489230 detail=backend=kodo_gles2\n"
        "BOOT_STAGE stage=vpu_first_idr_presented ts_us=11754387 detail=dmabuf\n"
    )
    w7_cprxd = (
        "BOOT_STAGE stage=bt_page_sent ts_us=6195410 detail=peer1\n"
        "BOOT_STAGE stage=iap2_connected ts_us=7612698 detail=peer1\n"
        "BOOT_STAGE stage=iap2_wifi_sent ts_us=8139148 detail=peer1\n"
        "BOOT_STAGE stage=mdns_ctrl_found ts_us=9673266 detail=peer1\n"
        "BOOT_STAGE stage=ctrl_invite_ok ts_us=10030429\n"
        "BOOT_STAGE stage=rtsp_setup ts_us=10644330 detail=peer1\n"
        "BOOT_STAGE stage=setup_screen ts_us=11585051 detail=port=46537\n"
        "BOOT_STAGE stage=screen_first_idr ts_us=11723345 detail=297B\n"
        "BOOT_STAGE stage=first_idr ts_us=11723422 detail=screen\n"
        # Later phone switch at t=305s MUST NOT overwrite cold-boot timestamps!
        "BOOT_STAGE stage=bt_page_sent ts_us=298688766 detail=peer2\n"
        "BOOT_STAGE stage=rtsp_setup ts_us=305608964 detail=peer2\n"
        "BOOT_STAGE stage=setup_screen ts_us=307154197 detail=port=39957\n"
    )
    with tempfile.TemporaryDirectory(prefix="mzd-hil-w7-logs-") as td:
        tdir = Path(td)
        p_cmd = tdir / "cmdline.txt"
        p_uart = tdir / "uart.log"
        p_guest = tdir / "mzd-guest.log"
        p_cprxd = tdir / "cprxd.log"
        p_cmd.write_text(w7_cmdline, encoding="utf-8")
        p_uart.write_text(w7_uart, encoding="utf-8")
        p_guest.write_text(w7_guest, encoding="utf-8")
        p_cprxd.write_text(w7_cprxd, encoding="utf-8")

        parsed = extract_cold_boot_metrics_from_logs(
            cmdline_path=p_cmd,
            uart_log_path=p_uart,
            guest_log_path=p_guest,
            cprxd_log_path=p_cprxd,
        )
        assert parsed["stage1_us"] == 778_747
        assert parsed["mzd_guest_spawned_ms"] == 1_420.0
        assert parsed["first_painted_home_ms"] == 3_254.076
        assert parsed["acc_to_carplay_first_idr_ms"] == 12_533.134
        assert parsed["cprxd_screen_first_idr_ms"] == 11_723.345
        assert parsed["acc_to_cprxd_first_idr_ms"] == 12_502.092
        assert parsed["cprxd_first_idr_to_guest_present_ms"] == 31.042
        wf = parsed["waterfall"]
        assert wf["stages_mono_ms"]["bt_page_sent"] == 6_195.41, "later phone-switch overwrote cold boot"
        assert wf["hops_ms"]["cprxd_first_idr_to_guest_present_ms"] == 31.042
        assert wf["hops_ms"]["bt_page_to_iap2_ms"] == 1_417.288

        # Walk-Up #7 12,533 ms fails default 10,000 ms CarPlay budget, passes 13,000 ms override.
        g_w7_fail = evaluate_cold_boot_budgets(parsed, require_carplay=True)
        assert g_w7_fail["overall_pass"] is False and g_w7_fail["checks"]["first_painted_home_ms"]["pass"] is True
        assert g_w7_fail["checks"]["acc_to_carplay_first_idr_ms"]["pass"] is False
        g_w7_relaxed = evaluate_cold_boot_budgets(
            parsed, require_carplay=True, max_carplay_first_idr_ms=13_000.0
        )
        assert g_w7_relaxed["overall_pass"] is True

        # Only cprxd screen_first_idr without mzd-guest vpu_first_idr_presented MUST fail closed
        # under --require-carplay (never substitute cprxd timestamp for true on-screen draw!).
        no_guest_idr = extract_cold_boot_metrics_from_logs(
            cmdline_path=p_cmd, uart_log_path=p_uart, cprxd_log_path=p_cprxd
        )
        assert "acc_to_carplay_first_idr_ms" not in no_guest_idr
        g_no_guest = evaluate_cold_boot_budgets(
            merge_cold_boot_metrics(healthy, no_guest_idr), require_carplay=True
        )
        assert g_no_guest["overall_pass"] is False

        # Symlink log files MUST be rejected fail-closed.
        sym_log = tdir / "cprxd-link.log"
        sym_log.symlink_to(p_cprxd)
        try:
            extract_cold_boot_metrics_from_logs(cprxd_log_path=sym_log)
            raise AssertionError("symlink cprxd log must be rejected")
        except ValueError:
            pass

    # 7. Under-budget Wave 12 target fixture passes <= 10,000 ms with full hop waterfall.
    w12_fast = extract_cold_boot_metrics_from_texts(
        cmdline_text="mzd_boot.stage1_us=740000\n",
        uart_text="BOOT_STAGE mzd_guest_spawned 1280000\nBOOT_STAGE svc_cprxd_spawned 3700000\n",
        guest_text=(
            "BOOT_STAGE stage=backlight_revealed ts_us=2350000\n"
            "BOOT_STAGE stage=kodo_warmed ts_us=3150000\n"
            "BOOT_STAGE stage=vpu_first_idr_presented ts_us=8450000\n"
        ),
        cprxd_text=(
            "BOOT_STAGE stage=bt_page_sent ts_us=3850000\n"
            "BOOT_STAGE stage=screen_first_idr ts_us=8410000\n"
        ),
    )
    assert w12_fast["acc_to_carplay_first_idr_ms"] == 9_190.0
    g_w12 = evaluate_cold_boot_budgets(w12_fast, require_carplay=True)
    assert g_w12["overall_pass"] is True and g_w12["carplay_budget_status"] == "pass"
    print("COLD_BOOT_BUDGET_SELFTEST_OK")


def load_config_file(path: Path) -> Dict[str, Any]:
    raw = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError(f"config file must contain a JSON object: {path}")
    return raw


def build_config(args: argparse.Namespace) -> SuiteConfig:
    file_cfg: Dict[str, Any] = load_config_file(Path(args.config)) if args.config else {}

    def _get(cli_val: Any, env_key: str, json_key: str, default: Any) -> Any:
        if cli_val is not None and cli_val != "":
            return cli_val
        env_v = os.environ.get(env_key)
        if env_v is not None and env_v != "":
            return env_v
        if json_key in file_cfg and file_cfg[json_key] not in (None, ""):
            return file_cfg[json_key]
        return default

    def _get_bool(cli_val: Optional[bool], env_key: str, json_key: str, default: bool) -> bool:
        if cli_val is not None:
            return cli_val
        env_v = os.environ.get(env_key)
        if env_v is not None and env_v != "":
            return env_v.strip().lower() in ("1", "true", "yes", "on")
        if isinstance(file_cfg.get(json_key), bool):
            return bool(file_cfg[json_key])
        return default

    iface = validate_iface(str(_get(args.iface, "MZD_HIL_IFACE", "iface", "wlan0")))
    cmu_ip_raw = str(_get(args.cmu_ip, "MZD_HIL_CMU_IP", "cmu_ip", ""))
    cmu_ip = validate_cmu_ip(cmu_ip_raw) if cmu_ip_raw else ""
    host_ip_raw = str(_get(args.host_ip, "MZD_HIL_HOST_IP", "host_ip", ""))
    host_ip = validate_host_ip(host_ip_raw) if host_ip_raw else ""
    probe_url_raw = str(_get(args.probe_url, "MZD_HIL_PROBE_URL", "probe_url", ""))
    probe_url = validate_probe_url(probe_url_raw) if probe_url_raw else ""

    expect_shas: List[Tuple[str, str]] = []
    for item in list(file_cfg.get("expect_shas") or []) + list(args.expect_sha or []):
        if "=" not in item:
            raise ValueError(f"--expect-sha must be /path=sha256, got: {item!r}")
        p, h = item.split("=", 1)
        expect_shas.append(validate_expect_sha(p, h))

    hk_raw = str(_get(args.expect_homekit_sha, "MZD_HIL_EXPECT_HOMEKIT_SHA", "expect_homekit_sha", ""))
    vl_raw = str(_get(args.expect_vault_sha, "MZD_HIL_EXPECT_VAULT_SHA", "expect_vault_sha", ""))

    return SuiteConfig(
        mode=str(_get(args.mode, "MZD_HIL_MODE", "mode", "rc")),
        board_profile=str(_get(args.board_profile, "MZD_HIL_BOARD_PROFILE", "board_profile", "fastboot-emmc-boot1")),
        kit_version=str(_get(args.kit_version, "MZD_HIL_KIT_VERSION", "kit_version", "0.2.0")),
        uart=str(_get(args.uart, "MZD_HIL_UART", "uart", "")),
        cmu_ip=cmu_ip,
        host_ip=host_ip,
        probe_url=probe_url,
        probes_dir=str(_get(args.probes_dir, "MZD_HIL_PROBES_DIR", "probes_dir", "")),
        iface=iface,
        power_cmd=validate_cmd_prefix(str(_get(args.power_cmd, "MZD_HIL_POWER_CMD", "power_cmd", "")), "power_cmd"),
        acc_cmd=validate_cmd_prefix(str(_get(args.acc_cmd, "MZD_HIL_ACC_CMD", "acc_cmd", "")), "acc_cmd"),
        cam_cmd=validate_cmd_prefix(str(_get(args.cam_cmd, "MZD_HIL_CAM_CMD", "cam_cmd", "")), "cam_cmd"),
        deploy_cmd=validate_cmd_prefix(str(_get(args.deploy_cmd, "MZD_HIL_DEPLOY_CMD", "deploy_cmd", "")), "deploy_cmd"),
        base_image_id=validate_image_id(str(_get(args.base_image_id, "MZD_HIL_BASE_IMAGE_ID", "base_image_id", "hello-cmu-v1"))),
        composed_image_id=validate_image_id(str(_get(args.composed_image_id, "MZD_HIL_COMPOSED_IMAGE_ID", "composed_image_id", "greenlight-v1"))),
        cold_settle_s=validate_positive_int(int(_get(args.cold_settle_s, "MZD_HIL_COLD_SETTLE_S", "cold_settle_s", 9)), "cold_settle_s", 0, 120),
        carplay_wait_s=validate_positive_int(int(_get(args.carplay_wait_s, "MZD_HIL_CARPLAY_WAIT_S", "carplay_wait_s", 35)), "carplay_wait_s", 1, 180),
        perf_sec=validate_positive_int(int(_get(args.perf_sec, "MZD_HIL_PERF_SEC", "perf_sec", 30)), "perf_sec", 1, 600),
        pair_samples=validate_positive_int(int(_get(args.pair_samples, "MZD_HIL_PAIR_SAMPLES", "pair_samples", 10)), "pair_samples", 1, 60),
        sleep_timeout_s=validate_positive_int(int(_get(args.sleep_timeout_s, "MZD_HIL_SLEEP_TIMEOUT_S", "sleep_timeout_s", 45)), "sleep_timeout_s", 5, 180),
        require_cvbs_locked=_get_bool(args.require_cvbs_locked, "MZD_HIL_CVBS_LOCKED", "require_cvbs_locked", False),
        require_prod_cmdline=_get_bool(args.require_prod_cmdline, "MZD_HIL_REQUIRE_PROD_CMDLINE", "require_prod_cmdline", False),
        require_cold_eth0=_get_bool(args.require_cold_eth0, "MZD_HIL_REQUIRE_COLD_ETH0", "require_cold_eth0", False),
        forbid_idevicesyslog=not bool(args.allow_idevicesyslog),
        power_off_on_exit=not bool(args.keep_bplus_on),
        allow_no_cam=bool(args.allow_no_cam),
        allow_no_power=bool(args.allow_no_power),
        expect_shas=expect_shas,
        expect_homekit_sha=validate_sha256(hk_raw, "expect_homekit_sha") if hk_raw else "",
        expect_vault_sha=validate_sha256(vl_raw, "expect_vault_sha") if vl_raw else "",
    )


def main(argv: Optional[Sequence[str]] = None) -> int:
    ap = argparse.ArgumentParser(description="mzd-kit Automated HIL Bench Suite for Release Candidates (#19)")
    ap.add_argument("--selftest", action="store_true", help="Run offline unit & fail-closed gate tests and exit")
    ap.add_argument("--dry-run", action="store_true", help="Render phase scripts without touching live hardware (default unless --live)")
    ap.add_argument("--live", action="store_true", help="Execute live against bench hardware (explicit opt-in; acquires peripheral flock)")
    ap.add_argument("--replay-dir", default="", help="Replay recorded phase logs & fixture JSONs into report.json + index.html")
    ap.add_argument("--render-report", default="", help="Regenerate index.html from an existing report.json")
    ap.add_argument("--config", default=os.environ.get("MZD_HIL_CONFIG", ""), help="Path to local JSON bench config (never committed)")
    ap.add_argument("--out-dir", default=os.environ.get("MZD_HIL_OUT_DIR", "./dist/hil-latest"), help="Output directory")
    ap.add_argument("--mode", choices=("base-only", "composed", "rc"), default=None)
    ap.add_argument("--board-profile", choices=("sd-only", "fastboot-emmc-boot1"), default=None)
    ap.add_argument("--kit-version", default=None)
    ap.add_argument("--uart", default=None)
    ap.add_argument("--cmu-ip", default=None)
    ap.add_argument("--host-ip", default=None)
    ap.add_argument("--probe-url", default=None)
    ap.add_argument("--probes-dir", default=None)
    ap.add_argument("--iface", default=None)
    ap.add_argument("--power-cmd", default=None)
    ap.add_argument("--acc-cmd", default=None)
    ap.add_argument("--cam-cmd", default=None)
    ap.add_argument("--deploy-cmd", default=None)
    ap.add_argument("--base-image-id", default=None)
    ap.add_argument("--composed-image-id", default=None)
    ap.add_argument("--cold-settle-s", type=int, default=None)
    ap.add_argument("--carplay-wait-s", type=int, default=None)
    ap.add_argument("--perf-sec", type=int, default=None)
    ap.add_argument("--pair-samples", type=int, default=None)
    ap.add_argument("--sleep-timeout-s", type=int, default=None)
    ap.add_argument("--require-cvbs-locked", action="store_true", default=None, help="Fail closed unless real NTSC CVBS camera is locked at 60p VDIC")
    ap.add_argument("--require-prod-cmdline", action="store_true", default=None)
    ap.add_argument("--require-cold-eth0", action="store_true", default=None)
    ap.add_argument("--allow-idevicesyslog", action="store_true", help="Override idevicesyslog stopwatch safety guard (debug only)")
    ap.add_argument("--keep-bplus-on", action="store_true", help="Leave DPS-150 B+ ON at exit (default: cut B+ cleanly to 0.00 W)")
    ap.add_argument("--allow-no-cam", action="store_true", help="Allow running without webcam adapter (marks g3 as skipped_prereq)")
    ap.add_argument("--allow-no-power", action="store_true", help="Allow running without DPS-150/ACC adapters (marks g10 as skipped_prereq)")
    ap.add_argument("--expect-sha", action="append", default=[], help="Expected target binary SHA as /path=sha256 (repeatable)")
    ap.add_argument("--expect-homekit-sha", default=None)
    ap.add_argument("--expect-vault-sha", default=None)
    ap.add_argument(
        "--check-cold-boot-metrics",
        default="",
        help="Validate a cold-boot metrics JSON file against fail-closed boot budgets and exit",
    )
    ap.add_argument(
        "--check-cold-boot-logs",
        action="store_true",
        help="Parse --cmdline-file/--uart-log/--guest-log/--cprxd-log against fail-closed cold-boot budgets and exit",
    )
    ap.add_argument(
        "--cold-boot-metrics",
        default="",
        help="Optional cold-boot metrics JSON file to enforce during --replay-dir or --live runs",
    )
    ap.add_argument(
        "--cmdline-file",
        default="",
        help="Optional /proc/cmdline file for parsing mzd_boot.stage1_us",
    )
    ap.add_argument(
        "--uart-log",
        default="",
        help="Optional UART / /init boot log for parsing BOOT_STAGE init milestones",
    )
    ap.add_argument(
        "--guest-log",
        default="",
        help="Optional /tmp/mzd-guest.log for parsing backlight_revealed, kodo_warmed, and vpu_first_idr_presented",
    )
    ap.add_argument(
        "--cprxd-log",
        default="",
        help="Optional /tmp/cprxd.log for parsing CarPlay BOOT_STAGE hop milestones and screen_first_idr",
    )
    ap.add_argument(
        "--require-cold-boot-budget",
        action="store_true",
        help="Fail closed in --replay-dir/--live unless cold-boot metrics are present and within budget",
    )
    ap.add_argument(
        "--require-carplay",
        action="store_true",
        help="Fail closed unless acc_to_carplay_first_idr_ms (stage1_us + mzd-guest vpu_first_idr_presented) is present and within budget",
    )
    ap.add_argument(
        "--max-stage1-us",
        type=int,
        default=DEFAULT_COLD_BOOT_BUDGETS["stage1_us"],
        help="Cold-boot regression budget for Stage 1 execution time in microseconds",
    )
    ap.add_argument(
        "--max-guest-spawned-ms",
        type=int,
        default=DEFAULT_COLD_BOOT_BUDGETS["mzd_guest_spawned_ms"],
        help="Cold-boot regression budget for Linux mono -> mzd_guest_spawned in milliseconds",
    )
    ap.add_argument(
        "--max-first-painted-home-ms",
        type=int,
        default=DEFAULT_COLD_BOOT_BUDGETS["first_painted_home_ms"],
        help="Cold-boot regression budget for ACC ON -> first painted Home UI in milliseconds",
    )
    ap.add_argument(
        "--max-carplay-first-idr-ms",
        type=float,
        default=DEFAULT_CARPLAY_COLD_BOOT_BUDGET_MS,
        help="Cold-boot regression budget for ACC ON -> mzd-guest vpu_first_idr_presented in milliseconds (default: 10000.0)",
    )
    args = ap.parse_args(argv)

    cold_boot_budgets: Dict[str, Any] = {
        "stage1_us": args.max_stage1_us,
        "mzd_guest_spawned_ms": args.max_guest_spawned_ms,
        "first_painted_home_ms": args.max_first_painted_home_ms,
    }
    for k, v in cold_boot_budgets.items():
        if v <= 0:
            ap.error(f"cold-boot budget `{k}` must be > 0, got {v}")
    if not _is_valid_positive_number(args.max_carplay_first_idr_ms):
        ap.error(
            f"cold-boot budget `acc_to_carplay_first_idr_ms` must be finite and > 0, got {args.max_carplay_first_idr_ms!r}"
        )

    explicit_log_paths: Dict[str, Optional[Path]] = {
        "cmdline": Path(args.cmdline_file) if args.cmdline_file else None,
        "uart": Path(args.uart_log) if args.uart_log else None,
        "guest": Path(args.guest_log) if args.guest_log else None,
        "cprxd": Path(args.cprxd_log) if args.cprxd_log else None,
    }

    if args.selftest:
        rc = run_selftest()
        if rc != 0:
            return rc
        run_cold_boot_budget_selftest()
        return 0

    if args.check_cold_boot_metrics or args.check_cold_boot_logs:
        try:
            base_metrics = (
                load_cold_boot_metrics_file(Path(args.check_cold_boot_metrics))
                if args.check_cold_boot_metrics
                else None
            )
            log_metrics = (
                extract_cold_boot_metrics_from_logs(
                    cmdline_path=explicit_log_paths["cmdline"],
                    uart_log_path=explicit_log_paths["uart"],
                    guest_log_path=explicit_log_paths["guest"],
                    cprxd_log_path=explicit_log_paths["cprxd"],
                )
                if any(v is not None for v in explicit_log_paths.values())
                else None
            )
            metrics = merge_cold_boot_metrics(base_metrics, log_metrics)
            gate = evaluate_cold_boot_budgets(
                metrics,
                cold_boot_budgets,
                require_carplay=args.require_carplay,
                max_carplay_first_idr_ms=args.max_carplay_first_idr_ms,
            )
        except (OSError, ValueError, json.JSONDecodeError) as exc:
            gate = {
                "overall_pass": False,
                "verdict": "FAIL",
                "checks": {},
                "failures": [str(exc)],
            }
        print(json.dumps(gate, indent=2))
        return 0 if gate["overall_pass"] else 1

    if args.render_report:
        src = Path(args.render_report)
        rep = json.loads(src.read_text(encoding="utf-8"))
        out_dir = Path(args.out_dir) if args.out_dir != "./dist/hil-latest" else src.parent
        out_dir.mkdir(parents=True, exist_ok=True)
        html_path = out_dir / "index.html"
        html_path.write_text(render_html_report(rep), encoding="utf-8")
        print(f"RENDER_REPORT_OK: {html_path}")
        return 0

    try:
        cfg = build_config(args)
    except ValueError as exc:
        ap.error(str(exc))

    out_dir = Path(args.out_dir)
    if args.replay_dir:
        replay_root = Path(args.replay_dir)
        rep = run_replay_dir(replay_root, cfg, out_dir)
        metrics_path: Optional[Path] = None
        if args.cold_boot_metrics:
            metrics_path = Path(args.cold_boot_metrics)
        else:
            auto_metrics = replay_root / "cold_boot_metrics.json"
            if auto_metrics.exists() or auto_metrics.is_symlink():
                metrics_path = auto_metrics
        apply_cold_boot_gate_to_report(
            rep,
            metrics_path,
            cold_boot_budgets,
            args.require_cold_boot_budget,
            require_carplay=args.require_carplay,
            max_carplay_first_idr_ms=args.max_carplay_first_idr_ms,
            log_paths=explicit_log_paths,
            auto_discover_dir=replay_root,
        )
        (out_dir / "report.json").write_text(json.dumps(rep, indent=2) + "\n", encoding="utf-8")
        print(json.dumps({"verdict": rep["verdict"], "counts": rep["counts"], "out_dir": str(out_dir)}, indent=2))
        return 0 if rep["overall_pass"] else 1

    if args.dry_run or not args.live:
        out_dir.mkdir(parents=True, exist_ok=True)
        plan = resolve_image_plan(cfg)
        written: List[str] = []
        for image_id, image_profile in plan:
            pdir = out_dir / "dry-run-scripts" / image_id
            pdir.mkdir(parents=True, exist_ok=True)
            for fname, body in build_phase_scripts(image_profile, cfg).items():
                dest = pdir / fname
                dest.write_text(body, encoding="utf-8")
                written.append(str(dest))
        print(
            f"DRY_RUN_OK: mode={cfg.mode} profile={cfg.board_profile} "
            f"images={[i for i, _ in plan]} scripts={len(written)} out_dir={out_dir}"
        )
        return 0

    if not cfg.uart:
        ap.error("--uart (or MZD_HIL_UART / config.uart) is required for --live")
    if cfg.mode == "rc" and not cfg.deploy_cmd:
        ap.error(
            "--mode rc with --live requires --deploy-cmd (to switch between base-only and composed images safely), "
            "or run --mode base-only and --mode composed separately"
        )
    if not cfg.allow_no_power and (not cfg.power_cmd or not cfg.acc_cmd):
        ap.error("--power-cmd and --acc-cmd are required for --live (or pass --allow-no-power for debug)")
    if not cfg.allow_no_cam and not cfg.cam_cmd:
        ap.error("--cam-cmd is required for --live (or pass --allow-no-cam for debug)")

    adapters = BenchHardwareAdapters(
        power_cmd=cfg.power_cmd,
        acc_cmd=cfg.acc_cmd,
        cam_cmd=cfg.cam_cmd,
        deploy_cmd=cfg.deploy_cmd,
    )

    prev_sigterm = install_sigterm_as_keyboard_interrupt()
    started_at = utc_now_iso()
    t0 = time.monotonic()
    runs: List[Dict[str, Any]] = []
    try:
        with ResourceLock("bench-cmu", purpose=f"hil-{cfg.mode}"):
            for image_id, image_profile in resolve_image_plan(cfg):
                runs.append(
                    run_live_image(
                        image_id=image_id,
                        image_profile=image_profile,
                        cfg=cfg,
                        adapters=adapters,
                        out_dir=out_dir,
                    )
                )
    finally:
        signal.signal(signal.SIGTERM, prev_sigterm)

    rep = assemble_report(
        cfg=cfg,
        runs=runs,
        started_at=started_at,
        finished_at=utc_now_iso(),
        duration_s=time.monotonic() - t0,
        dry_run=False,
    )
    live_metrics_path = Path(args.cold_boot_metrics) if args.cold_boot_metrics else None
    apply_cold_boot_gate_to_report(
        rep,
        live_metrics_path,
        cold_boot_budgets,
        args.require_cold_boot_budget,
        require_carplay=args.require_carplay,
        max_carplay_first_idr_ms=args.max_carplay_first_idr_ms,
        log_paths=explicit_log_paths,
        auto_discover_dir=out_dir,
    )
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "report.json").write_text(json.dumps(rep, indent=2) + "\n", encoding="utf-8")
    (out_dir / "index.html").write_text(render_html_report(rep), encoding="utf-8")
    print(json.dumps({"verdict": rep["verdict"], "counts": rep["counts"], "report": str(out_dir / "report.json")}, indent=2))
    return 0 if rep["overall_pass"] else 1


if __name__ == "__main__":
    sys.exit(main())
