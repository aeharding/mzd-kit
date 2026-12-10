# SPDX-License-Identifier: GPL-3.0-or-later
"""Offline self-tests and synthetic fixtures for the mzd-kit Automated HIL Bench Suite."""

from __future__ import annotations

import dataclasses
import json
import tempfile
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple

from hil.evaluate import assemble_report, evaluate_image_run
from hil.report import render_html_report
from hil.runner import execute_acc_off_sleep_sequence, run_live_image
from hil.safety import (
    BenchHardwareAdapters,
    HilError,
    LockError,
    ResourceLock,
    extract_last_json_object,
    normalize_cam_snapshot,
    normalize_power_reading,
    sanitize_log_text,
    validate_cmu_ip,
    validate_expect_sha,
    validate_finite_float,
    validate_host_ip,
    validate_iface,
    validate_image_id,
    validate_positive_int,
    validate_probe_url,
    verify_active_voltage_safe,
)
from hil.target import (
    MAX_UART_LINE_BYTES,
    SuiteConfig,
    build_http_stage_commands,
    build_phase_scripts,
    build_uart_b64_stage_commands,
    start_ephemeral_http,
    verify_stage_output,
)


def synthetic_base_phases(*, cvbs_locked: bool = False) -> Dict[str, str]:
    cam_lock_j = "true" if cvbs_locked else "false"
    sig1_c = "120" if cvbs_locked else "0"
    fps_x10 = "600" if cvbs_locked else "510"
    return {
        "phase1": "\n".join(
            [
                "=== HIL_PHASE1_START profile=base-only ===",
                "UNAME=Linux cmu 7.3.7 #1 SMP armv7l GNU/Linux",
                "CMDLINE=console=ttymxc1,115200 cma=128M quiet rdinit=/init mzd_boot.live_usb=1",
                "ETH0_COLD=down",
                "MTD_COUNT=0",
                "MMCBLK_LIST=/dev/mmcblk0 /dev/mmcblk0boot1",
                "MMCBLK_RPMB_COUNT=0",
                "DMESG_ERRORS=0",
                "RUN_MZD_MODE=750",
                "RUN_MZD_INIT_MODE=700",
                "RUN_CPRXD_MODE=MISSING",
                "GUEST_LOG_DIR_MODE=755",
                "RUN_GL_EXISTS=0",
                "LEGACY_SHM_GL=0",
                "SHM_LIST=mzd-vpu-h264.ring",
                "HEALTHY_PRESENT=1",
                "CAM_SOCK=1",
                "VID_SOCK=1",
                "CPRXD_CTRL_SOCK=0",
                "CPRXD_HID_SOCK=0",
                "SERVICES_D_COUNT=0",
                "CPRXD_PID=",
                "MZDD_PID=132",
                "GUEST_PID=155",
                'STATUS_JSON={"version":1,"size_bytes":64,"flags":["acc_on","bose_amp","hal_ready","parking_brake","guest_ready"],"hal_ready":true,"acc_on":true,"reverse":false,"drm_failover":false,"camera_locked":' + cam_lock_j + "}",
                "--- MZD_CHECK_LIVE_START ---",
                "MZD_CHECK_LIVE_OK: passed=7 shm_ns=162.8",
                "MZD_CHECK_RC=0",
                "--- MZD_CHECK_LIVE_END ---",
                "--- MZD_CHECK_SIM_START ---",
                "  [FAIL] SimInject Reverse=ON rejected or timed out",
                "MZD_CHECK_SIM_RC=1",
                "--- MZD_CHECK_SIM_END ---",
                "=== HIL_PHASE1_END ===",
            ]
        ),
        "phase3": "\n".join(
            [
                "=== HIL_PHASE3_START ===",
                "PERF_U0=20.00",
                "PROC_ROW tag=PRE name=mzdd pid=132 fds=18 rss_kb=1768 ticks=100",
                "PROC_ROW tag=PRE name=mzd-guest pid=155 fds=10 rss_kb=920 ticks=20",
                "PROC_ROW tag=PRE name=mzd-vpu pid=168 fds=17 rss_kb=5216 ticks=40",
                "PROC_ROW tag=PRE name=mzd-cam pid=346 fds=12 rss_kb=1716 ticks=25",
                "PERF_U1=50.00",
                "PROC_ROW tag=POST name=mzdd pid=132 fds=18 rss_kb=1768 ticks=190",
                "PROC_ROW tag=POST name=mzd-guest pid=155 fds=10 rss_kb=920 ticks=35",
                "PROC_ROW tag=POST name=mzd-vpu pid=168 fds=17 rss_kb=5216 ticks=55",
                "PROC_ROW tag=POST name=mzd-cam pid=346 fds=12 rss_kb=1716 ticks=40",
                "=== HIL_PHASE3_END ===",
            ]
        ),
        "phase5a": "\n".join(
            [
                "=== HIL_PHASE5A_START ===",
                'REV_ON_JSON={"version":1,"reverse":true,"drm_failover":true,"acc_on":true}',
                "CAP0_SHM_1= 474c5052 00000001 0000002a 000002d0",
                "CAP0_SHM_2= 474c5052 00000001 00000091 000002d0",
                "=== HIL_PHASE5A_END ===",
            ]
        ),
        "phase5c": "\n".join(
            [
                "=== HIL_PHASE5C_START ===",
                'REV_OFF_JSON={"version":1,"reverse":false,"drm_failover":false,"acc_on":true}',
                "=== HIL_PHASE5C_END ===",
            ]
        ),
        "phase6": "\n".join(
            [
                "=== HIL_PHASE6_START ===",
                'FINAL_STATUS_JSON={"version":1,"camera_locked":' + cam_lock_j + "}",
                "CAM_PIPELINE_MODE=vdic_60p",
                f"CAM_LAST_FRAME=[24.7] V4L2_CAM_FRAME: seq=146 bytes=768000 sig=1 deint=vdic_60p fps_x10={fps_x10}",
                f"CAM_SIG1_COUNT={sig1_c}",
                "FINAL_DMESG_ERRORS=0",
                "HOMEKIT_SHA=" + ("a" * 64),
                "VAULT_SHA=" + ("b" * 64),
                "--- MZDCTL_DIAG_START ---",
                "# mzdd flight recorder (total_entries=10 dropped_entries=0)",
                "[   19307ms] [drm] emitted EvtYieldDrmMaster(Reverse, 150ms)",
                "[   19307ms] [drm] guest confirmed CmdDrmYielded",
                "[   19307ms] [drm] failover_mode=ReverseCamera active=true",
                "DIAG_RC=0",
                "--- MZDCTL_DIAG_END ---",
                "=== HIL_PHASE6_END ===",
            ]
        ),
    }


def synthetic_composed_phases(*, cvbs_locked: bool = True) -> Dict[str, str]:
    cam_lock_j = "true" if cvbs_locked else "false"
    sig1_c = "300" if cvbs_locked else "0"
    fps_x10 = "600" if cvbs_locked else "417"
    return {
        "phase1": "\n".join(
            [
                "=== HIL_PHASE1_START profile=composed ===",
                "UNAME=Linux cmu 7.3.7 #1 SMP armv7l GNU/Linux",
                "CMDLINE=console=ttymxc1,115200 cma=128M quiet rdinit=/init mzd_boot.live_usb=1",
                "ETH0_COLD=down",
                "MTD_COUNT=0",
                "MMCBLK_LIST=/dev/mmcblk0 /dev/mmcblk0boot1",
                "MMCBLK_RPMB_COUNT=0",
                "DMESG_ERRORS=0",
                "RUN_MZD_MODE=750",
                "RUN_MZD_INIT_MODE=700",
                "RUN_CPRXD_MODE=750",
                "GUEST_LOG_DIR_MODE=755",
                "RUN_GL_EXISTS=0",
                "LEGACY_SHM_GL=0",
                "SHM_LIST=mzd-vpu-h264.ring",
                "HEALTHY_PRESENT=1",
                "CAM_SOCK=1",
                "VID_SOCK=1",
                "CPRXD_CTRL_SOCK=1",
                "CPRXD_HID_SOCK=1",
                "SERVICES_D_COUNT=1",
                "CPRXD_PID=326",
                "MZDD_PID=137",
                "GUEST_PID=156",
                'STATUS_JSON={"version":1,"size_bytes":64,"flags":["acc_on","bose_amp","hal_ready","parking_brake","guest_ready"],"hal_ready":true,"acc_on":true,"reverse":false,"drm_failover":false,"camera_locked":' + cam_lock_j + "}",
                "--- MZD_CHECK_LIVE_START ---",
                "MZD_CHECK_LIVE_OK: passed=7 shm_ns=162.9",
                "MZD_CHECK_RC=0",
                "--- MZD_CHECK_LIVE_END ---",
                "--- MZD_CHECK_SIM_START ---",
                "  [FAIL] SimInject Reverse=ON rejected or timed out",
                "MZD_CHECK_SIM_RC=1",
                "--- MZD_CHECK_SIM_END ---",
                "=== HIL_PHASE1_END ===",
            ]
        ),
        "phase2": "\n".join(
            [
                "=== HIL_PHASE2_START ===",
                "CARPLAY_IDR_SEEN=1",
                "CARPLAY_IDR_WAIT_S=12",
                "CPRXD_COEX=0",
                "CPRXD_ERROR_COUNT=0",
                "=== HIL_PHASE2_END ===",
            ]
        ),
        "phase3": "\n".join(
            [
                "=== HIL_PHASE3_START ===",
                "PERF_U0=39.53",
                "PROC_ROW tag=PRE name=mzdd pid=137 fds=18 rss_kb=1768 ticks=204",
                "PROC_ROW tag=PRE name=mzd-guest pid=156 fds=33 rss_kb=20008 ticks=372",
                "PROC_ROW tag=PRE name=cprxd pid=326 fds=19 rss_kb=3284 ticks=182",
                "PROC_ROW tag=PRE name=mzd-vpu pid=172 fds=19 rss_kb=5216 ticks=73",
                "PROC_ROW tag=PRE name=mzd-cam pid=408 fds=13 rss_kb=1716 ticks=28",
                "PERF_U1=70.69",
                "PROC_ROW tag=POST name=mzdd pid=137 fds=18 rss_kb=1768 ticks=367",
                "PROC_ROW tag=POST name=mzd-guest pid=156 fds=33 rss_kb=20008 ticks=523",
                "PROC_ROW tag=POST name=cprxd pid=326 fds=19 rss_kb=3348 ticks=328",
                "PROC_ROW tag=POST name=mzd-vpu pid=172 fds=19 rss_kb=6504 ticks=140",
                "PROC_ROW tag=POST name=mzd-cam pid=408 fds=13 rss_kb=1716 ticks=46",
                "[69.844] UI_FPS: 60.0 fps (view=CarPlay carplay_live=true dmabuf=true overlay_frames=2320 kodo_gles2=true gpu_avg_us=16161 missed_vsync=0)",
                "=== HIL_PHASE3_END ===",
            ]
        ),
        "phase4": "\n".join(
            [
                "=== HIL_PHASE4_START ===",
                "PRE_PAIR_COEX=0",
                "PAIR_COEX_HITS=10",
                "PAIR_COEX_TOTAL=10",
                "POST_PAIR_COEX=0",
                "POST_PAIR_RECONNECTED=1",
                "POST_PAIR_RECONNECT_S=1",
                "=== HIL_PHASE4_END ===",
            ]
        ),
        "phase5a": "\n".join(
            [
                "=== HIL_PHASE5A_START ===",
                "CAP1_PRE_KILL_PID_UNCHANGED=1",
                "OLD_GUEST_PID=156",
                'REV_ON_JSON={"version":1,"reverse":true,"drm_failover":false,"acc_on":true}',
                "SUP_PID=144",
                "KILL9_HEALTHY_PRESENT=0",
                'KILL9_STATUS_JSON={"version":1,"reverse":true,"drm_failover":true,"acc_on":true}',
                "KILL9_SHM_1= 474c5052 00000001 0000006a 000002d0",
                "KILL9_SHM_2= 474c5052 00000001 000000cd 000002d0",
                "=== HIL_PHASE5A_END ===",
            ]
        ),
        "phase5b": "\n".join(
            [
                "=== HIL_PHASE5B_START ===",
                "RESPAWN_GUEST_PID=1370",
                "RECLAIM_HEALTHY_PRESENT=1",
                'RECLAIM_STATUS_JSON={"version":1,"reverse":true,"drm_failover":false,"acc_on":true}',
                "RECLAIM_PID_STABLE_3S=1",
                "CAM_RECONNECT_LINE=[90.394] V4L2_CAM_DMABUF_IPC: accepted sock=/run/mzd/camera.sock bufs=6 800x480 stride=1600 fourcc=RG16",
                "=== HIL_PHASE5B_END ===",
            ]
        ),
        "phase5c": "\n".join(
            [
                "=== HIL_PHASE5C_START ===",
                'REV_OFF_JSON={"version":1,"reverse":false,"drm_failover":false,"acc_on":true}',
                "=== HIL_PHASE5C_END ===",
            ]
        ),
        "phase6": "\n".join(
            [
                "=== HIL_PHASE6_START ===",
                'FINAL_STATUS_JSON={"version":1,"camera_locked":' + cam_lock_j + "}",
                "CAM_PIPELINE_MODE=vdic_60p",
                f"CAM_LAST_FRAME=[91.340] V4L2_CAM_FRAME: seq=300 bytes=768000 sig=1 mode=dmabuf_rg16 deint=vdic_60p fps_x10={fps_x10}",
                f"CAM_SIG1_COUNT={sig1_c}",
                "FINAL_DMESG_ERRORS=0",
                "HOMEKIT_SHA=" + ("a" * 64),
                "VAULT_SHA=" + ("b" * 64),
                "--- MZDCTL_DIAG_START ---",
                "# mzdd flight recorder (total_entries=20 dropped_entries=0)",
                "[   84304ms] [drm] failover_mode=ReverseCamera active=true",
                "[   88786ms] [drm] guest claimed DRM master",
                "DIAG_RC=0",
                "--- MZDCTL_DIAG_END ---",
                "=== HIL_PHASE6_END ===",
            ]
        ),
    }


def _expect_error(exc_type: type, fn: Callable[..., Any], *args: Any, **kwargs: Any) -> None:
    try:
        fn(*args, **kwargs)
    except exc_type:
        return
    raise AssertionError(f"expected {exc_type.__name__} from {fn.__name__}({args!r}, {kwargs!r})")


def run_selftest() -> int:
    """Comprehensive offline self-test covering validation, safety guards, adapters, redaction, and gates."""
    # 1. Input validation & injection rejection
    _expect_error(ValueError, validate_iface, "wlan0;id")
    _expect_error(ValueError, validate_iface, "a" * 16)
    _expect_error(ValueError, validate_cmu_ip, "192.0.2.99")
    _expect_error(ValueError, validate_cmu_ip, "192.0.2.99/24;id")
    _expect_error(ValueError, validate_host_ip, "192.0.2.1;id")
    _expect_error(ValueError, validate_probe_url, "file:///etc/passwd")
    _expect_error(ValueError, validate_expect_sha, "/bin/../etc/passwd", "a" * 64)
    _expect_error(ValueError, validate_expect_sha, "/bin/mzdd", "badsha")
    _expect_error(ValueError, validate_image_id, "../escape")
    _expect_error(ValueError, validate_positive_int, 0, "perf_sec", 1, 600)
    _expect_error(ValueError, validate_finite_float, float("nan"), "luma", 0.0, 255.0)
    assert validate_cmu_ip("192.0.2.99/24") == "192.0.2.99/24"
    assert validate_probe_url("http://192.0.2.10:8080/hil/") == "http://192.0.2.10:8080/hil"

    # 2. Voltage clamp & JSON normalizers
    verify_active_voltage_safe({"voltage_v": 12.02, "protection": "NONE"})
    _expect_error(HilError, verify_active_voltage_safe, {"voltage_v": 10.5, "protection": "NONE"})
    _expect_error(HilError, verify_active_voltage_safe, {"voltage_v": 14.8, "protection": "NONE"})
    _expect_error(HilError, verify_active_voltage_safe, {"voltage_v": 12.02, "protection": "OCP"})
    norm_p = normalize_power_reading(extract_last_json_object('notice\n{"reading":{"v_out":12.02,"i_out":0.002,"output_on":true}}'))
    assert norm_p["voltage_v"] == 12.02 and norm_p["current_a"] == 0.002 and norm_p["output_on"] is True
    norm_c = normalize_cam_snapshot({"snapshot": {"mean_luma": 53.69, "max_luma": 255.0, "frame_dark": False}}, Path("k.jpg"))
    assert norm_c["mean_luma"] == 53.69 and norm_c["frame_dark"] is False

    # 3. Log privacy sanitization (constructed dynamically to keep source 100% clean)
    priv_ip = ".".join(["10", "94", "70", "12"])
    priv_host = ".".join(["labbox", "home", "arpa"])
    priv_home = "/" + "Users" + "/alice/secret"
    raw_sample = f"ip={priv_ip} ap=192.168.100.1 host={priv_host} mac=AA:BB:CC:DD:EE:FF v6=fe80::1234:abcd path={priv_home} wpa_passphrase=TopSecret123"
    redacted = sanitize_log_text(raw_sample)
    assert priv_ip not in redacted and priv_host not in redacted and priv_home not in redacted
    assert "AA:BB:CC:DD:EE:FF" not in redacted and "TopSecret123" not in redacted
    assert "192.168.100.1" in redacted

    # 4. UART2 line-length discipline (<220 B) + staging output verification
    cfg_ok = SuiteConfig(
        mode="rc",
        board_profile="fastboot-emmc-boot1",
        expect_homekit_sha="a" * 64,
        expect_vault_sha="b" * 64,
        require_prod_cmdline=True,
        require_cold_eth0=True,
    )
    for prof in ("base-only", "composed"):
        sc_map = build_phase_scripts(prof, cfg_ok)
        http_cmds = build_http_stage_commands("192.0.2.99/24", "http://192.0.2.10:8080", sorted(sc_map.keys()))
        for cmd in http_cmds:
            assert len(cmd.encode("utf-8")) <= MAX_UART_LINE_BYTES, cmd
        # P1-2: ETH0_COLD must be snapshotted BEFORE bringing eth0 UP
        idx_cold = next(i for i, c in enumerate(http_cmds) if "/tmp/hil/eth0_cold" in c)
        idx_up = next(i for i, c in enumerate(http_cmds) if "ip link set eth0 up" in c)
        assert idx_cold < idx_up, http_cmds
        assert "/tmp/hil/eth0_cold" in sc_map["phase1_preflight.sh"]
        if prof == "composed":
            # P2-1: phase4_pair_coex.sh must scan only lines appended AFTER CP_L0
            assert "CP_L0=" in sc_map["phase4_pair_coex.sh"]
            assert "tail -n +$((CP_L0 + 1))" in sc_map["phase4_pair_coex.sh"]
        for fn, body in sc_map.items():
            for cmd in build_uart_b64_stage_commands(fn, body):
                assert len(cmd.encode("utf-8")) <= MAX_UART_LINE_BYTES, cmd
    assert verify_stage_output("ETH0_CARRIER=1\nSTAGE_RC_a_sh=0\n", ["a.sh"])[0] is True
    assert verify_stage_output("ETH0_CARRIER=1\nSTAGE_RC_a_sh=1\n", ["a.sh"])[0] is False

    # 4b. P2-2: Ephemeral HTTP binds strictly to explicit address (not wildcard 0.0.0.0)
    with tempfile.TemporaryDirectory(prefix="mzd-hil-httpbind-") as td:
        httpd, _port = start_ephemeral_http(Path(td), bind_addr="127.0.0.1")
        try:
            assert httpd.server_address[0] == "127.0.0.1", httpd.server_address
        finally:
            httpd.shutdown()
            httpd.server_close()

    # 5. Mock-adapter ACC-OFF deep-sleep + immediate overvoltage fault cut (P1-3)
    with tempfile.TemporaryDirectory(prefix="mzd-hil-mock-") as td:
        calls: List[List[str]] = []
        status_seq = iter(
            [
                {"voltage_v": 12.02, "current_a": 0.45, "power_w": 5.4, "output_on": True},
                {"voltage_v": 12.02, "current_a": 0.002, "power_w": 0.024, "output_on": True},
                {"voltage_v": 12.02, "current_a": 0.002, "power_w": 0.024, "output_on": True},
                {"voltage_v": 0.0, "current_a": 0.0, "power_w": 0.0, "output_on": False},
            ]
        )

        def mock_runner(argv: List[str], *, timeout_s: float) -> Tuple[int, str, str]:
            calls.append(list(argv))
            if argv[0] == "mock-power" and argv[-1] == "status":
                return 0, json.dumps(next(status_seq)), ""
            return 0, json.dumps({"ok": True}), ""

        class MockUart:
            def run_commands(self, cmds: Any, marker: str, timeout_s: float) -> Tuple[bool, str]:
                return True, 'ACC_STATUS_JSON={"acc_on":false}\nHIL_ACC_CHK\n'

        mock_ad = BenchHardwareAdapters(
            power_cmd=["mock-power"], acc_cmd=["mock-acc"], cam_cmd=["mock-cam"], deploy_cmd=[], runner=mock_runner
        )
        tr = execute_acc_off_sleep_sequence(mock_ad, MockUart(), cfg_ok, Path(td) / "acc.json", sleep_fn=lambda _s: None)
        assert tr["acc_on_observed_false"] is True and tr["sleep_current_a"] == 0.002 and tr["final_output_on"] is False
        assert ["mock-acc", "off"] in calls and ["mock-power", "off"] in calls

        # P1-3: Overvoltage fault on power_set("on") BEFORE acc_set("on") MUST cut B+ immediately (0 ACC calls, 0 sleep-poll status calls)!
        ovp_calls: List[List[str]] = []

        def ovp_runner(argv: List[str], *, timeout_s: float) -> Tuple[int, str, str]:
            ovp_calls.append(list(argv))
            if argv == ["mock-power", "on"]:
                return 0, json.dumps({"voltage_v": 15.2, "current_a": 0.5, "output_on": True, "protection": "NONE"}), ""
            if argv == ["mock-power", "off"]:
                return 0, json.dumps({"voltage_v": 0.0, "current_a": 0.0, "output_on": False, "protection": "NONE"}), ""
            raise AssertionError(f"unexpected call during overvoltage fault cut: {argv}")

        ovp_ad = BenchHardwareAdapters(
            power_cmd=["mock-power"], acc_cmd=["mock-acc"], cam_cmd=["mock-cam"], deploy_cmd=[], runner=ovp_runner
        )
        ovp_cfg = dataclasses.replace(cfg_ok, forbid_idevicesyslog=False, power_off_on_exit=False)
        _expect_error(
            HilError,
            run_live_image,
            image_id="hello-cmu-v1",
            image_profile="base-only",
            cfg=ovp_cfg,
            adapters=ovp_ad,
            out_dir=Path(td) / "ovp-out",
        )
        assert ovp_calls == [["mock-power", "on"], ["mock-power", "off"]], ovp_calls

    # 6. Positive RC evaluation + HTML escaping
    base_snaps = {
        "cold_boot_home": {"filename": "home.jpg", "mean_luma": 24.5, "frame_dark": False},
        "reverse_cap0": {"filename": "rev.jpg", "mean_luma": 29.97, "frame_dark": False},
    }
    comp_snaps = {
        "cold_boot_home": {"filename": "kodo.jpg", "mean_luma": 53.69, "frame_dark": False},
        "carplay_live": {"filename": "cp.jpg", "mean_luma": 71.03, "frame_dark": False},
        "kill9_failover": {"filename": "k9.jpg", "mean_luma": 41.73, "frame_dark": False},
        "reclaimed_reverse": {"filename": "rec.jpg", "mean_luma": 44.63, "frame_dark": False},
    }
    acc_ok = {
        "acc_on_observed_false": True,
        "sleep_settle_s": 16.8,
        "sleep_current_a": 0.002,
        "sleep_power_w": 0.022,
        "final_output_on": False,
        "final_power_w": 0.0,
    }
    r_base = evaluate_image_run(
        image_id="hello-cmu-v1",
        image_profile="base-only",
        cfg=cfg_ok,
        phases=synthetic_base_phases(cvbs_locked=False),
        snapshots=base_snaps,
        acc_off_trace=acc_ok,
        cold_boot_s=6.2,
    )
    assert r_base["overall_pass"] is True
    assert any(g["id"] == "g6_cvbs_locked_60p" and g["status"] == "skipped_prereq" for g in r_base["gates"])

    cfg_cvbs = dataclasses.replace(cfg_ok, require_cvbs_locked=True)
    r_comp = evaluate_image_run(
        image_id="greenlight-v1",
        image_profile="composed",
        cfg=cfg_cvbs,
        phases=synthetic_composed_phases(cvbs_locked=True),
        snapshots=comp_snaps,
        acc_off_trace=acc_ok,
        cold_boot_s=8.9,
    )
    assert r_comp["overall_pass"] is True and r_comp["counts"]["skipped_prereq"] == 0

    rep = assemble_report(
        cfg=cfg_ok,
        runs=[r_base, r_comp],
        started_at="2026-12-09T00:00:00Z",
        finished_at="2026-12-09T00:03:00Z",
        duration_s=180.0,
    )
    html_out = render_html_report(rep)
    assert "VERDICT: PASS" in html_out and "Hardware Prerequisite Notice" in html_out
    xss_rep = json.loads(json.dumps(rep))
    xss_rep["runs"][0]["gates"][0]["detail"] = "<script>alert(1)</script>"
    xss_html = render_html_report(xss_rep)
    assert "<script>alert(1)</script>" not in xss_html and "&lt;script&gt;alert(1)&lt;/script&gt;" in xss_html

    # 7. Fail-closed negative matrix (20 distinct failure modes!)
    def comp_fails(
        mut_phases: Optional[Dict[str, str]] = None,
        mut_snaps: Optional[Dict[str, Dict[str, Any]]] = None,
        mut_acc: Optional[Dict[str, Any]] = None,
        use_cfg: SuiteConfig = cfg_cvbs,
    ) -> set:
        ph = synthetic_composed_phases(cvbs_locked=True)
        if mut_phases:
            ph.update(mut_phases)
        sn = dict(comp_snaps)
        if mut_snaps:
            sn.update(mut_snaps)
        ac = dict(acc_ok)
        if mut_acc:
            ac.update(mut_acc)
        res = evaluate_image_run(
            image_id="greenlight-v1",
            image_profile="composed",
            cfg=use_cfg,
            phases=ph,
            snapshots=sn,
            acc_off_trace=ac,
        )
        assert res["overall_pass"] is False, f"expected fail: {res}"
        return {g["id"] for g in res["gates"] if g["status"] == "fail"}

    ph0 = synthetic_composed_phases(cvbs_locked=True)
    assert "g0_zero_brick_boot" in comp_fails({"phase1": ph0["phase1"].replace("MTD_COUNT=0", "MTD_COUNT=1")})
    assert "g0_zero_brick_boot" in comp_fails({"phase1": ph0["phase1"].replace("MMCBLK_RPMB_COUNT=0", "MMCBLK_RPMB_COUNT=1")})
    assert "g0_zero_brick_boot" in comp_fails({"phase1": ph0["phase1"].replace("/dev/mmcblk0boot1", "")})
    assert "g0_zero_brick_boot" in comp_fails({"phase1": ph0["phase1"].replace("rdinit=/init", "bench=1 rdinit=/init")})
    assert "g1_zero_legacy_runtime" in comp_fails({"phase1": ph0["phase1"].replace("RUN_GL_EXISTS=0", "RUN_GL_EXISTS=1")})
    assert "g1_zero_legacy_runtime" in comp_fails({"phase1": ph0["phase1"].replace("LEGACY_SHM_GL=0", "LEGACY_SHM_GL=1")})
    assert "g1_zero_legacy_runtime" in comp_fails({"phase1": ph0["phase1"].replace("RUN_MZD_MODE=750", "RUN_MZD_MODE=777")})
    assert "g2_mzd_check_live" in comp_fails({"phase1": ph0["phase1"].replace("MZD_CHECK_RC=0", "MZD_CHECK_RC=1")})
    assert "g2_mzd_check_live" in comp_fails({"phase1": ph0["phase1"].replace("MZD_CHECK_SIM_RC=1", "MZD_CHECK_SIM_RC=0")})
    assert "g2_mzd_check_live" in comp_fails({"phase1": ph0["phase1"].replace(',"guest_ready"', "")})
    assert "g3_webcam_luma" in comp_fails(mut_snaps={"cold_boot_home": {"filename": "k.jpg", "mean_luma": 12.0, "frame_dark": False}})
    assert "g3_webcam_luma" in comp_fails(mut_snaps={"carplay_live": {"filename": "c.jpg", "mean_luma": 40.0, "frame_dark": False}})
    assert "g5_reverse_cap1_kill9_reclaim" in comp_fails({"phase5a": ph0["phase5a"].replace("KILL9_HEALTHY_PRESENT=0", "KILL9_HEALTHY_PRESENT=1")})
    assert "g5_reverse_cap1_kill9_reclaim" in comp_fails({"phase5b": ph0["phase5b"].replace("RECLAIM_PID_STABLE_3S=1", "RECLAIM_PID_STABLE_3S=0")})
    assert "g6_cvbs_locked_60p" in comp_fails(synthetic_composed_phases(cvbs_locked=False))
    assert "g7_perf_and_fd_leak" in comp_fails({"phase3": ph0["phase3"].replace("tag=POST name=mzdd pid=137 fds=18", "tag=POST name=mzdd pid=137 fds=21")})
    assert "g7_perf_and_fd_leak" in comp_fails({"phase3": ph0["phase3"].replace("UI_FPS: 60.0 fps", "UI_FPS: 41.2 fps")})
    assert "g8_pair_phone_coex_hold" in comp_fails({"phase4": ph0["phase4"].replace("PAIR_COEX_HITS=10", "PAIR_COEX_HITS=8")})
    assert "g9_diag_and_vault_integrity" in comp_fails({"phase6": ph0["phase6"].replace("HOMEKIT_SHA=" + ("a" * 64), "HOMEKIT_SHA=" + ("f" * 64))})
    assert "g10_acc_off_deep_sleep" in comp_fails(mut_acc={"sleep_current_a": 0.120})
    assert "g10_acc_off_deep_sleep" in comp_fails(mut_acc={"final_output_on": True, "final_power_w": 0.4})

    # 8. ResourceLock mutual exclusion test
    with tempfile.TemporaryDirectory(prefix="mzd-hil-locktest-") as td:
        ldir = Path(td) / "locks"
        with ResourceLock("bench-cmu", directory=ldir):
            _expect_error(LockError, lambda: ResourceLock("bench-cmu", directory=ldir).__enter__())

    print("MZD_HIL_SUITE_SELFTEST_OK (11 validators + 3 voltage + overvoltage cut + mock ACC-OFF + HTTP bind/eth0_cold + privacy + UART2 sizing + 21 fail-closed negatives + lock passed)")
    return 0
