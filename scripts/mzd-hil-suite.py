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
    budgets: Optional[Dict[str, int]] = None,
) -> Dict[str, Any]:
    eff_budgets = dict(DEFAULT_COLD_BOOT_BUDGETS)
    if budgets:
        for k, v in budgets.items():
            if not isinstance(v, int) or isinstance(v, bool) or v <= 0:
                raise ValueError(f"cold-boot budget `{k}` must be a positive integer, got {v!r}")
            eff_budgets[k] = v

    if not isinstance(metrics, dict):
        return {
            "overall_pass": False,
            "verdict": "FAIL",
            "checks": {},
            "failures": ["cold-boot metrics payload must be a JSON object"],
        }

    checks: Dict[str, Dict[str, Any]] = {}
    failures: List[str] = []
    for key, limit in eff_budgets.items():
        if key not in metrics or metrics[key] is None:
            msg = f"missing required cold-boot metric `{key}` (budget <= {limit})"
            checks[key] = {"pass": False, "value": None, "budget": limit, "reason": msg}
            failures.append(msg)
            continue
        val = metrics[key]
        if (
            isinstance(val, bool)
            or not isinstance(val, (int, float))
            or not math.isfinite(float(val))
            or float(val) <= 0.0
        ):
            msg = f"invalid cold-boot metric `{key}`={val!r} (expected finite number > 0)"
            checks[key] = {"pass": False, "value": val, "budget": limit, "reason": msg}
            failures.append(msg)
            continue
        if float(val) > float(limit):
            msg = f"cold-boot regression on `{key}`: {val} > budget {limit}"
            checks[key] = {"pass": False, "value": val, "budget": limit, "reason": msg}
            failures.append(msg)
            continue
        checks[key] = {"pass": True, "value": val, "budget": limit, "reason": "within budget"}

    ok = len(failures) == 0
    return {
        "overall_pass": ok,
        "verdict": "PASS" if ok else "FAIL",
        "checks": checks,
        "failures": failures,
    }


def apply_cold_boot_gate_to_report(
    rep: Dict[str, Any],
    metrics_path: Optional[Path],
    budgets: Dict[str, int],
    require_present: bool,
) -> None:
    if metrics_path is None:
        if not require_present:
            return
        gate = {
            "overall_pass": False,
            "verdict": "FAIL",
            "checks": {},
            "failures": ["missing required cold_boot_metrics.json (--require-cold-boot-budget)"],
        }
    else:
        try:
            metrics = load_cold_boot_metrics_file(metrics_path)
            gate = evaluate_cold_boot_budgets(metrics, budgets)
        except (OSError, ValueError, json.JSONDecodeError) as exc:
            gate = {
                "overall_pass": False,
                "verdict": "FAIL",
                "checks": {},
                "failures": [f"failed to load cold-boot metrics {metrics_path}: {exc}"],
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
        "--cold-boot-metrics",
        default="",
        help="Optional cold-boot metrics JSON file to enforce during --replay-dir or --live runs",
    )
    ap.add_argument(
        "--require-cold-boot-budget",
        action="store_true",
        help="Fail closed in --replay-dir/--live unless cold-boot metrics are present and within budget",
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
    args = ap.parse_args(argv)

    cold_boot_budgets = {
        "stage1_us": args.max_stage1_us,
        "mzd_guest_spawned_ms": args.max_guest_spawned_ms,
        "first_painted_home_ms": args.max_first_painted_home_ms,
    }
    for k, v in cold_boot_budgets.items():
        if v <= 0:
            ap.error(f"cold-boot budget `{k}` must be > 0, got {v}")

    if args.selftest:
        rc = run_selftest()
        if rc != 0:
            return rc
        run_cold_boot_budget_selftest()
        return 0

    if args.check_cold_boot_metrics:
        try:
            metrics = load_cold_boot_metrics_file(Path(args.check_cold_boot_metrics))
            gate = evaluate_cold_boot_budgets(metrics, cold_boot_budgets)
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
            rep, metrics_path, cold_boot_budgets, args.require_cold_boot_budget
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
        rep, live_metrics_path, cold_boot_budgets, args.require_cold_boot_budget
    )
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "report.json").write_text(json.dumps(rep, indent=2) + "\n", encoding="utf-8")
    (out_dir / "index.html").write_text(render_html_report(rep), encoding="utf-8")
    print(json.dumps({"verdict": rep["verdict"], "counts": rep["counts"], "report": str(out_dir / "report.json")}, indent=2))
    return 0 if rep["overall_pass"] else 1


if __name__ == "__main__":
    sys.exit(main())
