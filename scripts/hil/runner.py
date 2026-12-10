# SPDX-License-Identifier: GPL-3.0-or-later
"""Live silicon and offline replay orchestrators with guaranteed fail-safe bench recovery."""

from __future__ import annotations

import json
import re
import shutil
import socketserver
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

from hil.evaluate import assemble_report, evaluate_image_run, parse_json_scalar
from hil.report import render_html_report
from hil.safety import (
    BenchHardwareAdapters,
    HilError,
    detect_idevicesyslog_running,
    sanitize_log_text,
    utc_now_iso,
    validate_probe_url,
    verify_active_voltage_safe,
)
from hil.target import (
    SuiteConfig,
    UartSession,
    build_http_stage_commands,
    build_phase_scripts,
    build_uart_b64_stage_commands,
    start_ephemeral_http,
    verify_stage_output,
)


def resolve_image_plan(cfg: SuiteConfig) -> List[Tuple[str, str]]:
    if cfg.mode == "base-only":
        return [(cfg.base_image_id, "base-only")]
    if cfg.mode == "composed":
        return [(cfg.composed_image_id, "composed")]
    return [(cfg.base_image_id, "base-only"), (cfg.composed_image_id, "composed")]


def execute_acc_off_sleep_sequence(
    adapters: BenchHardwareAdapters,
    uart: Optional[Any],
    cfg: SuiteConfig,
    log_path: Path,
    *,
    sleep_fn=time.sleep,
) -> Dict[str, Any]:
    """Perform genuine ACC-OFF -> deep-sleep monitoring -> optional clean B+ power-off."""
    trace: Dict[str, Any] = {
        "started_at": utc_now_iso(),
        "acc_on_observed_false": False,
        "sleep_settle_s": None,
        "sleep_current_a": None,
        "sleep_power_w": None,
        "final_output_on": None,
        "final_power_w": None,
        "samples": [],
    }
    t0 = time.monotonic()
    adapters.acc_set("off")
    if uart is not None:
        sleep_fn(2.0)
        _ok, acc_out = uart.run_commands(
            ["echo ACC_STATUS_JSON=$(/usr/bin/mzdctl status --json 2>/dev/null || echo ERR)"],
            "HIL_ACC_CHK",
            timeout_s=4.0,
        )
        st = parse_json_scalar(acc_out, "ACC_STATUS_JSON")
        if st and st.get("acc_on") is False:
            trace["acc_on_observed_false"] = True
        (log_path.parent / "acc_off_uart.log").write_text(sanitize_log_text(acc_out), encoding="utf-8")

    consec_sleep = 0
    deadline = t0 + cfg.sleep_timeout_s
    while time.monotonic() < deadline:
        rd = adapters.power_status()
        elapsed = round(time.monotonic() - t0, 2)
        trace["samples"].append({"elapsed_s": elapsed, **rd})
        cur_a = rd.get("current_a")
        if isinstance(cur_a, (int, float)) and cur_a <= cfg.thresholds.sleep_max_current_a:
            consec_sleep += 1
            if consec_sleep >= 2:
                trace["sleep_settle_s"] = elapsed
                trace["sleep_current_a"] = round(float(cur_a), 4)
                trace["sleep_power_w"] = rd.get("power_w")
                break
        else:
            consec_sleep = 0
        sleep_fn(1.0)

    if cfg.power_off_on_exit:
        adapters.power_set("off")
        sleep_fn(0.5)
    fin = adapters.power_status()
    trace["final_output_on"] = fin.get("output_on")
    trace["final_power_w"] = fin.get("power_w")

    log_path.write_text(json.dumps(trace, indent=2) + "\n", encoding="utf-8")
    return trace


def run_live_image(
    *,
    image_id: str,
    image_profile: str,
    cfg: SuiteConfig,
    adapters: BenchHardwareAdapters,
    out_dir: Path,
) -> Dict[str, Any]:
    """Run one complete live-silicon image verification with guaranteed fail-closed cleanup."""
    img_logs = out_dir / "logs" / image_id
    img_snaps = out_dir / "snapshots" / image_id
    img_logs.mkdir(parents=True, exist_ok=True)
    img_snaps.mkdir(parents=True, exist_ok=True)

    scripts = build_phase_scripts(image_profile, cfg)
    for fname, body in scripts.items():
        (img_logs / fname).write_text(body, encoding="utf-8")

    if cfg.forbid_idevicesyslog and detect_idevicesyslog_running():
        raise HilError("idevicesyslog is running; stop it before cold-boot stopwatch runs (prevents 1.2-2.0 s XPC freeze)")

    adapters.deploy_image(image_id, image_profile)

    httpd: Optional[socketserver.TCPServer] = None
    tmp_serve: Optional[Path] = None
    uart: Optional[UartSession] = None
    phases: Dict[str, str] = {}
    snapshots: Dict[str, Dict[str, Any]] = {}
    acc_trace: Dict[str, Any] = {}
    cold_boot_s: Optional[float] = None
    gpio43_touched = False
    power_turned_on = False
    acc_turned_on = False
    power_fault = False

    try:
        boot_t0 = time.monotonic()
        if not cfg.allow_no_power:
            power_turned_on = True
            rd_on = adapters.power_set("on")
            try:
                verify_active_voltage_safe(rd_on)
            except BaseException:
                power_fault = True
                raise
            boot_t0 = time.monotonic()
            acc_turned_on = True
            adapters.acc_set("on")

        uart = UartSession(cfg.uart)
        cold_boot_s, boot_log = uart.wait_for_shell(timeout_s=50.0)
        (img_logs / "boot_uart.log").write_text(sanitize_log_text(boot_log), encoding="utf-8")

        rem_settle = float(cfg.cold_settle_s) - (time.monotonic() - boot_t0)
        if rem_settle > 0.0:
            time.sleep(rem_settle)
        if not cfg.allow_no_cam:
            snapshots["cold_boot_home"] = adapters.cam_snap(img_snaps / "cold_boot_home.jpg")

        stage_names = sorted(scripts.keys())
        if cfg.cmu_ip and (cfg.host_ip or cfg.probe_url):
            if cfg.probe_url:
                stage_url = cfg.probe_url
            else:
                tmp_serve = Path(tempfile.mkdtemp(prefix="mzd-hil-http-"))
                for fname, body in scripts.items():
                    (tmp_serve / fname).write_text(body, encoding="utf-8")
                if cfg.probes_dir:
                    for probe_bin in ("drag_60fps", "ab_wire_prof"):
                        src_b = Path(cfg.probes_dir) / probe_bin
                        if src_b.is_file():
                            shutil.copy2(src_b, tmp_serve / probe_bin)
                            stage_names.append(probe_bin)
                httpd, port = start_ephemeral_http(tmp_serve, bind_addr=cfg.host_ip)
                stage_url = validate_probe_url(f"http://{cfg.host_ip}:{port}")
            stage_cmds = build_http_stage_commands(cfg.cmu_ip, stage_url, stage_names)
            _ok, stage_out = uart.run_commands(stage_cmds, "HIL_STAGE_DONE", timeout_s=40.0)
        else:
            stage_chunks: List[str] = []
            for fname in stage_names:
                _ok, chunk_out = uart.run_commands(
                    build_uart_b64_stage_commands(fname, scripts[fname]),
                    f"HIL_STG_{re.sub(r'[^A-Za-z0-9]', '', fname)[:8].upper()}",
                    timeout_s=45.0,
                )
                stage_chunks.append(chunk_out)
            stage_out = "\n".join(stage_chunks)

        (img_logs / "stage.log").write_text(sanitize_log_text(stage_out), encoding="utf-8")
        st_ok, st_detail = verify_stage_output(stage_out, stage_names)
        if not st_ok:
            raise HilError(f"target script staging failed: {st_detail}")

        _ok, phases["phase1"] = uart.run_commands(["/tmp/hil/phase1_preflight.sh"], "HIL_P1_DONE", timeout_s=35.0)
        (img_logs / "phase1.log").write_text(sanitize_log_text(phases["phase1"]), encoding="utf-8")

        if image_profile == "composed":
            _ok, phases["phase2"] = uart.run_commands(
                ["/tmp/hil/phase2_carplay.sh"], "HIL_P2_DONE", timeout_s=float(cfg.carplay_wait_s + 20)
            )
            (img_logs / "phase2.log").write_text(sanitize_log_text(phases["phase2"]), encoding="utf-8")
            if not cfg.allow_no_cam:
                snapshots["carplay_live"] = adapters.cam_snap(img_snaps / "carplay_live.jpg")

        _ok, phases["phase3"] = uart.run_commands(
            ["/tmp/hil/phase3_perf.sh"], "HIL_P3_DONE", timeout_s=float(cfg.perf_sec + 35)
        )
        (img_logs / "phase3.log").write_text(sanitize_log_text(phases["phase3"]), encoding="utf-8")

        if image_profile == "composed":
            _ok, phases["phase4"] = uart.run_commands(
                ["/tmp/hil/phase4_pair_coex.sh"], "HIL_P4_DONE", timeout_s=float(cfg.pair_samples + 35)
            )
            (img_logs / "phase4.log").write_text(sanitize_log_text(phases["phase4"]), encoding="utf-8")

        gpio43_touched = True
        _ok, phases["phase5a"] = uart.run_commands(["/tmp/hil/phase5a_rev_engage.sh"], "HIL_P5A_DONE", timeout_s=20.0)
        (img_logs / "phase5a.log").write_text(sanitize_log_text(phases["phase5a"]), encoding="utf-8")
        if not cfg.allow_no_cam:
            snap_key = "reverse_cap0" if image_profile == "base-only" else "kill9_failover"
            snapshots[snap_key] = adapters.cam_snap(img_snaps / f"{snap_key}.jpg")

        if image_profile == "composed":
            _ok, phases["phase5b"] = uart.run_commands(["/tmp/hil/phase5b_rev_reclaim.sh"], "HIL_P5B_DONE", timeout_s=30.0)
            (img_logs / "phase5b.log").write_text(sanitize_log_text(phases["phase5b"]), encoding="utf-8")
            if not cfg.allow_no_cam:
                snapshots["reclaimed_reverse"] = adapters.cam_snap(img_snaps / "reclaimed_reverse.jpg")

        _ok, phases["phase5c"] = uart.run_commands(["/tmp/hil/phase5c_rev_release.sh"], "HIL_P5C_DONE", timeout_s=15.0)
        gpio43_touched = False
        (img_logs / "phase5c.log").write_text(sanitize_log_text(phases["phase5c"]), encoding="utf-8")

        _ok, phases["phase6"] = uart.run_commands(["/tmp/hil/phase6_final.sh"], "HIL_P6_DONE", timeout_s=25.0)
        (img_logs / "phase6.log").write_text(sanitize_log_text(phases["phase6"]), encoding="utf-8")

        if not cfg.allow_no_power:
            acc_trace = execute_acc_off_sleep_sequence(adapters, uart, cfg, img_logs / "acc_off_power.json")

        return evaluate_image_run(
            image_id=image_id,
            image_profile=image_profile,
            cfg=cfg,
            phases=phases,
            snapshots=snapshots,
            acc_off_trace=acc_trace,
            cold_boot_s=cold_boot_s,
        )
    finally:
        if gpio43_touched and uart is not None:
            try:
                uart.run_commands(
                    [
                        "SUP_PID=$(head -n 1 /run/mzd-init/supervise-mzd-guest.pid 2>/dev/null); "
                        "[ -n \"$SUP_PID\" ] && kill -CONT \"$SUP_PID\" 2>/dev/null || true",
                        "echo 0 > /sys/class/gpio/gpio43/active_low 2>/dev/null || true",
                    ],
                    "HIL_SAFE_REL",
                    timeout_s=5.0,
                )
            except Exception:
                pass
        if uart is not None:
            uart.close()
        if not cfg.allow_no_power and not acc_trace:
            if acc_turned_on:
                try:
                    adapters.acc_set("off")
                except Exception:
                    pass
                if cfg.power_off_on_exit or power_fault:
                    try:
                        dl = time.monotonic() + 20.0
                        while time.monotonic() < dl:
                            rd = adapters.power_status()
                            cur_a = rd.get("current_a")
                            if isinstance(cur_a, (int, float)) and cur_a <= 0.05:
                                break
                            time.sleep(1.0)
                    except Exception:
                        time.sleep(8.0)
                    try:
                        adapters.power_set("off")
                    except Exception:
                        pass
            elif power_turned_on and (cfg.power_off_on_exit or power_fault):
                # Overvoltage / DPS-150 protection fault (or abort before ACC ON): cut B+ immediately!
                try:
                    adapters.power_set("off")
                except Exception:
                    pass
        if httpd is not None:
            httpd.shutdown()
            httpd.server_close()
        if tmp_serve is not None:
            shutil.rmtree(tmp_serve, ignore_errors=True)


def run_replay_dir(replay_dir: Path, cfg: SuiteConfig, out_dir: Path) -> Dict[str, Any]:
    """Replay recorded/synthetic phase logs + JSON fixtures offline into report.json + index.html."""
    started_at = utc_now_iso()
    t0 = time.monotonic()
    runs: List[Dict[str, Any]] = []
    for image_id, image_profile in resolve_image_plan(cfg):
        sub = replay_dir / image_id
        if not sub.is_dir():
            sub = replay_dir / image_profile
        if not sub.is_dir():
            raise HilError(f"replay directory missing subfolder for {image_id} or {image_profile}: {replay_dir}")
        phases: Dict[str, str] = {}
        for pname in ("phase1", "phase2", "phase3", "phase4", "phase5a", "phase5b", "phase5c", "phase6"):
            pf = sub / f"{pname}.log"
            if pf.is_file():
                phases[pname] = pf.read_text(encoding="utf-8")
        snap_file = sub / "snapshots.json"
        snaps: Dict[str, Dict[str, Any]] = json.loads(snap_file.read_text(encoding="utf-8")) if snap_file.is_file() else {}
        acc_file = sub / "acc_off_power.json"
        acc_trace: Dict[str, Any] = json.loads(acc_file.read_text(encoding="utf-8")) if acc_file.is_file() else {}
        runs.append(
            evaluate_image_run(
                image_id=image_id,
                image_profile=image_profile,
                cfg=cfg,
                phases=phases,
                snapshots=snaps,
                acc_off_trace=acc_trace,
                cold_boot_s=8.5,
            )
        )
    report = assemble_report(
        cfg=cfg,
        runs=runs,
        started_at=started_at,
        finished_at=utc_now_iso(),
        duration_s=time.monotonic() - t0,
        dry_run=False,
    )
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    (out_dir / "index.html").write_text(render_html_report(report), encoding="utf-8")
    return report
