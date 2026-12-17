# SPDX-License-Identifier: GPL-3.0-or-later
"""Strict fail-closed HIL gate evaluation and schema-v1 report assembly."""

from __future__ import annotations

import json
import math
import re
from typing import Any, Dict, List, Optional, Tuple

from hil.safety import SCHEMA_VERSION, SUITE_NAME
from hil.target import SuiteConfig, parse_scalar


def slice_section(text: str, start_marker: str, end_marker: str) -> Optional[str]:
    s = text.find(start_marker)
    if s < 0:
        return None
    e = text.find(end_marker, s + len(start_marker))
    if e < 0:
        return None
    return text[s:e]


def parse_json_scalar(text: str, key: str) -> Optional[Dict[str, Any]]:
    raw = parse_scalar(text, key)
    if not raw or raw == "ERR":
        return None
    try:
        obj = json.loads(raw)
        return obj if isinstance(obj, dict) else None
    except ValueError:
        return None


def parse_cam_shm_seq(hdr_line: Optional[str]) -> Optional[Tuple[str, int]]:
    """Parse `od -An -tx4` header from /run/mzd/camera.shm -> (magic_hex, seq_u32)."""
    if not hdr_line or hdr_line == "MISSING":
        return None
    words = re.findall(r"\b[0-9a-fA-F]{8}\b", hdr_line)
    if len(words) < 3:
        return None
    return words[0].lower(), int(words[2], 16)


def parse_proc_rows(text: str) -> Tuple[Dict[str, Dict[str, int]], Dict[str, Dict[str, int]]]:
    pre: Dict[str, Dict[str, int]] = {}
    post: Dict[str, Dict[str, int]] = {}
    for line in text.splitlines():
        s = line.strip()
        if not s.startswith("PROC_ROW "):
            continue
        kv = dict(re.findall(r"([A-Za-z0-9_]+)=(\S+)", s))
        tag, name = kv.get("tag"), kv.get("name")
        if not (tag and name):
            continue
        row: Dict[str, int] = {}
        ok = True
        for k in ("pid", "fds", "rss_kb", "ticks"):
            v = kv.get(k, "")
            if not v.isdigit():
                ok = False
                break
            row[k] = int(v)
        if not ok:
            continue
        if tag == "PRE":
            pre[name] = row
        elif tag == "POST":
            post[name] = row
    return pre, post


def evaluate_image_run(
    *,
    image_id: str,
    image_profile: str,
    cfg: SuiteConfig,
    phases: Dict[str, str],
    snapshots: Dict[str, Dict[str, Any]],
    acc_off_trace: Dict[str, Any],
    cold_boot_s: Optional[float] = None,
) -> Dict[str, Any]:
    """Evaluate all gates strictly fail-closed for one image profile (`base-only` or `composed`)."""
    th = cfg.thresholds
    gates: List[Dict[str, Any]] = []
    metrics: Dict[str, Any] = {"cold_boot_s": cold_boot_s}

    def add_gate(
        gid: str,
        title: str,
        status: str,
        detail: str,
        *,
        required: bool = True,
        extra: Optional[Dict[str, Any]] = None,
    ) -> None:
        if status not in ("pass", "fail", "skipped_prereq"):
            raise ValueError(f"invalid gate status: {status!r}")
        gates.append(
            {
                "id": gid,
                "title": title,
                "status": status,
                "required": required,
                "detail": detail,
                "metrics": extra or {},
            }
        )

    p1 = slice_section(phases.get("phase1", ""), "=== HIL_PHASE1_START", "=== HIL_PHASE1_END ===")
    p2 = slice_section(phases.get("phase2", ""), "=== HIL_PHASE2_START ===", "=== HIL_PHASE2_END ===")
    p3 = slice_section(phases.get("phase3", ""), "=== HIL_PHASE3_START ===", "=== HIL_PHASE3_END ===")
    p4 = slice_section(phases.get("phase4", ""), "=== HIL_PHASE4_START ===", "=== HIL_PHASE4_END ===")
    p5a = slice_section(phases.get("phase5a", ""), "=== HIL_PHASE5A_START ===", "=== HIL_PHASE5A_END ===")
    p5b = slice_section(phases.get("phase5b", ""), "=== HIL_PHASE5B_START ===", "=== HIL_PHASE5B_END ===")
    p5c = slice_section(phases.get("phase5c", ""), "=== HIL_PHASE5C_START ===", "=== HIL_PHASE5C_END ===")
    p6 = slice_section(phases.get("phase6", ""), "=== HIL_PHASE6_START ===", "=== HIL_PHASE6_END ===")

    # --- g0: Zero-Brick Boot & Kernel Health ---
    if p1 is None:
        add_gate("g0_zero_brick_boot", "Zero-Brick Boot & Kernel Health", "fail", "phase1 missing/truncated")
    else:
        cmdline = parse_scalar(p1, "CMDLINE") or ""
        eth0_cold = parse_scalar(p1, "ETH0_COLD") or ""
        mtd = parse_scalar(p1, "MTD_COUNT")
        mmc_list = (parse_scalar(p1, "MMCBLK_LIST") or "").split()
        rpmb = parse_scalar(p1, "MMCBLK_RPMB_COUNT")
        dmesg_err = parse_scalar(p1, "DMESG_ERRORS")
        if cfg.board_profile == "sd-only":
            mmc_ok = len(mmc_list) == 0
        else:
            mmc_ok = rpmb == "0" and "/dev/mmcblk0boot1" in mmc_list
        prod_ok = (not cfg.require_prod_cmdline) or ("bench=1" not in cmdline and "telnet=1" not in cmdline)
        eth0_ok = (not cfg.require_cold_eth0) or (eth0_cold == "down")
        ok_g0 = bool(cmdline) and mtd == "0" and mmc_ok and dmesg_err == "0" and prod_ok and eth0_ok
        add_gate(
            "g0_zero_brick_boot",
            "Zero-Brick Boot & Kernel Health",
            "pass" if ok_g0 else "fail",
            f"profile={cfg.board_profile} mtd={mtd} mmcblk={len(mmc_list)} rpmb={rpmb} dmesg_err={dmesg_err} eth0_cold={eth0_cold}",
            extra={"cold_boot_s": cold_boot_s, "mtd_count": mtd, "dmesg_errors": dmesg_err},
        )

    # --- g1: Zero-Legacy Runtime Paths & Permissions ---
    if p1 is None:
        add_gate("g1_zero_legacy_runtime", "Zero-Legacy Runtime Paths & Permissions", "fail", "phase1 missing/truncated")
    else:
        run_gl = parse_scalar(p1, "RUN_GL_EXISTS")
        shm_gl = parse_scalar(p1, "LEGACY_SHM_GL")
        mzd_mode = parse_scalar(p1, "RUN_MZD_MODE")
        init_mode = parse_scalar(p1, "RUN_MZD_INIT_MODE")
        cprxd_mode = parse_scalar(p1, "RUN_CPRXD_MODE")
        glog_mode = parse_scalar(p1, "GUEST_LOG_DIR_MODE")
        healthy = parse_scalar(p1, "HEALTHY_PRESENT")
        cam_sock = parse_scalar(p1, "CAM_SOCK")
        vid_sock = parse_scalar(p1, "VID_SOCK")
        cprxd_pid = parse_scalar(p1, "CPRXD_PID") or ""
        cprxd_ctrl = parse_scalar(p1, "CPRXD_CTRL_SOCK")
        cprxd_hid = parse_scalar(p1, "CPRXD_HID_SOCK")
        svc_d_cnt = parse_scalar(p1, "SERVICES_D_COUNT")
        shm_list = (parse_scalar(p1, "SHM_LIST") or "").split()

        base_ok = (
            run_gl == "0"
            and shm_gl == "0"
            and mzd_mode == "750"
            and init_mode == "700"
            and glog_mode == "755"
            and healthy == "1"
            and cam_sock == "1"
            and vid_sock == "1"
            and all(not s.startswith("greenlight-") for s in shm_list)
        )
        if image_profile == "base-only":
            role_ok = cprxd_pid == "" and cprxd_mode == "MISSING" and svc_d_cnt == "0"
            role_desc = f"cprxd_pid={cprxd_pid or 'none'} services_d={svc_d_cnt}"
        else:
            role_ok = (
                cprxd_pid.isdigit()
                and int(cprxd_pid) > 0
                and cprxd_mode == "750"
                and cprxd_ctrl == "1"
                and cprxd_hid == "1"
            )
            role_desc = f"cprxd_pid={cprxd_pid} /run/cprxd={cprxd_mode} ctrl={cprxd_ctrl} hid={cprxd_hid}"

        sha_ok, sha_detail = True, ""
        if cfg.expect_shas:
            mismatches = re.findall(r"^SHA_MISMATCH .*", p1, re.MULTILINE)
            matches = re.findall(r"^SHA_MATCH .*", p1, re.MULTILINE)
            sha_ok = len(mismatches) == 0 and len(matches) == len(cfg.expect_shas)
            sha_detail = f" shas={len(matches)}/{len(cfg.expect_shas)}"

        add_gate(
            "g1_zero_legacy_runtime",
            "Zero-Legacy Runtime Paths & Permissions",
            "pass" if (base_ok and role_ok and sha_ok) else "fail",
            f"run_gl={run_gl} shm_gl={shm_gl} /run/mzd={mzd_mode} /run/mzd-init={init_mode} healthy={healthy} {role_desc}{sha_detail}",
        )

    # --- g2: mzd-check live --require-healthy & SimInject Fail-Closed ---
    if p1 is None:
        add_gate("g2_mzd_check_live", "mzd-check live & SimInject Reject", "fail", "phase1 missing/truncated")
    else:
        chk_sec = slice_section(p1, "--- MZD_CHECK_LIVE_START ---", "--- MZD_CHECK_LIVE_END ---") or ""
        sim_sec = slice_section(p1, "--- MZD_CHECK_SIM_START ---", "--- MZD_CHECK_SIM_END ---") or ""
        chk_rc = parse_scalar(chk_sec, "MZD_CHECK_RC")
        sim_rc = parse_scalar(sim_sec, "MZD_CHECK_SIM_RC")
        m_ok = re.search(r"MZD_CHECK_LIVE_OK:\s+passed=(\d+)\s+shm_ns=([0-9.]+)", chk_sec)
        passed_n = int(m_ok.group(1)) if m_ok else 0
        shm_ns = float(m_ok.group(2)) if m_ok else None
        sim_rejected = (sim_rc is not None and sim_rc != "0") and ("SimInject" in sim_sec and "[FAIL]" in sim_sec)
        st = parse_json_scalar(p1, "STATUS_JSON")
        flags = st.get("flags") if isinstance(st, dict) else None
        guest_ready_ok = (isinstance(flags, list) and "guest_ready" in flags) or (
            isinstance(st, dict) and st.get("guest_ready") is True
        )
        status_ok = bool(
            st
            and st.get("version") == 1
            and st.get("hal_ready") is True
            and guest_ready_ok
            and st.get("acc_on") is True
        )
        ok_g2 = (
            chk_rc == "0"
            and passed_n >= 7
            and shm_ns is not None
            and shm_ns <= th.max_shm_ns
            and sim_rejected
            and status_ok
        )
        metrics["shm_ns"] = shm_ns
        add_gate(
            "g2_mzd_check_live",
            "mzd-check live --require-healthy & SimInject Reject",
            "pass" if ok_g2 else "fail",
            f"rc={chk_rc} passed={passed_n} shm_ns={shm_ns} sim_rejected={sim_rejected} status_ok={status_ok}",
            extra={"passed": passed_n, "shm_ns": shm_ns, "sim_rejected": sim_rejected},
        )

    # --- g3: Webcam Cold-Boot (+ CarPlay Live) mean_luma Gates ---
    min_home = th.min_home_luma_base if image_profile == "base-only" else th.min_home_luma_composed
    home_snap = snapshots.get("cold_boot_home")
    if home_snap is None:
        if cfg.allow_no_cam:
            add_gate("g3_webcam_luma", "Webcam Zero-Touch Display mean_luma Gates", "skipped_prereq", "webcam skipped (--allow-no-cam)", required=False)
        else:
            add_gate("g3_webcam_luma", "Webcam Zero-Touch Display mean_luma Gates", "fail", "missing cold_boot_home snapshot")
    else:
        home_ok = (not home_snap.get("frame_dark")) and float(home_snap["mean_luma"]) >= min_home
        parts = [f"home_luma={home_snap['mean_luma']}(>={min_home})"]
        cp_ok = True
        if image_profile == "composed":
            cp_snap = snapshots.get("carplay_live")
            if p2 is None:
                cp_ok = False
                parts.append("phase2_missing")
            else:
                idr_seen = parse_scalar(p2, "CARPLAY_IDR_SEEN")
                cp_err = parse_scalar(p2, "CPRXD_ERROR_COUNT")
                idr_wait = parse_scalar(p2, "CARPLAY_IDR_WAIT_S")
                metrics["carplay_idr_wait_s"] = int(idr_wait) if idr_wait and idr_wait.isdigit() else None
                if cp_snap is None:
                    cp_ok = False
                    parts.append("carplay_snap_missing")
                else:
                    cp_luma_ok = (not cp_snap.get("frame_dark")) and float(cp_snap["mean_luma"]) >= th.min_carplay_luma
                    cp_ok = idr_seen == "1" and cp_err == "0" and cp_luma_ok
                    parts.append(
                        f"carplay_idr={idr_seen}({idr_wait}s) cprxd_err={cp_err} carplay_luma={cp_snap['mean_luma']}(>={th.min_carplay_luma})"
                    )
        add_gate(
            "g3_webcam_luma",
            "Webcam Zero-Touch Display mean_luma Gates",
            "pass" if (home_ok and cp_ok) else "fail",
            " ".join(parts),
            extra={"home_luma": home_snap["mean_luma"], "carplay_luma": (snapshots.get("carplay_live") or {}).get("mean_luma")},
        )

    # --- g4 / g5: FMVSS 111 Reverse Failover (+ kill -9 Mid-Reverse Reclaim) ---
    if image_profile == "base-only":
        if p5a is None or p5c is None:
            add_gate("g4_reverse_cap0_failover", "Reverse CAP=0 Cooperative Failover", "fail", "phase5a/5c missing/truncated")
        else:
            rev_on = parse_json_scalar(p5a, "REV_ON_JSON")
            rev_off = parse_json_scalar(p5c, "REV_OFF_JSON")
            s1 = parse_cam_shm_seq(parse_scalar(p5a, "CAP0_SHM_1"))
            s2 = parse_cam_shm_seq(parse_scalar(p5a, "CAP0_SHM_2"))
            shm_ok = bool(s1 and s2 and s1[0] == "474c5052" and s2[0] == "474c5052" and s2[1] > s1[1])
            rev_snap = snapshots.get("reverse_cap0")
            snap_ok = cfg.allow_no_cam or (
                rev_snap is not None
                and not rev_snap.get("frame_dark")
                and float(rev_snap["mean_luma"]) >= th.min_reverse_luma
            )
            diag_text = p6 or ""
            diag_ok = ("EvtYieldDrmMaster" in diag_text and "CmdDrmYielded" in diag_text) or ("failover_mode=ReverseCamera" in diag_text)
            ok_g4 = (
                bool(rev_on and rev_on.get("reverse") is True and rev_on.get("drm_failover") is True)
                and bool(rev_off and rev_off.get("reverse") is False and rev_off.get("drm_failover") is False)
                and shm_ok
                and snap_ok
                and diag_ok
            )
            add_gate(
                "g4_reverse_cap0_failover",
                "Reverse CAP=0 Cooperative Failover",
                "pass" if ok_g4 else "fail",
                f"rev_on_failover={rev_on.get('drm_failover') if rev_on else None} shm_seq={s1[1] if s1 else None}->{s2[1] if s2 else None} "
                f"rev_luma={(rev_snap or {}).get('mean_luma')} rev_off={rev_off.get('reverse') if rev_off else None}",
            )
    else:
        if p5a is None or p5b is None or p5c is None:
            add_gate("g5_reverse_cap1_kill9_reclaim", "Reverse CAP=1 & kill -9 Mid-Reverse Reclaim", "fail", "phase5a/5b/5c missing/truncated")
        else:
            pre_unch = parse_scalar(p5a, "CAP1_PRE_KILL_PID_UNCHANGED")
            old_pid = parse_scalar(p5a, "OLD_GUEST_PID") or "0"
            rev_on = parse_json_scalar(p5a, "REV_ON_JSON")
            k9_healthy = parse_scalar(p5a, "KILL9_HEALTHY_PRESENT")
            k9_st = parse_json_scalar(p5a, "KILL9_STATUS_JSON")
            k9_s1 = parse_cam_shm_seq(parse_scalar(p5a, "KILL9_SHM_1"))
            k9_s2 = parse_cam_shm_seq(parse_scalar(p5a, "KILL9_SHM_2"))

            new_pid = parse_scalar(p5b, "RESPAWN_GUEST_PID") or "0"
            rec_healthy = parse_scalar(p5b, "RECLAIM_HEALTHY_PRESENT")
            rec_st = parse_json_scalar(p5b, "RECLAIM_STATUS_JSON")
            rec_stable = parse_scalar(p5b, "RECLAIM_PID_STABLE_3S")
            cam_reconn = parse_scalar(p5b, "CAM_RECONNECT_LINE") or ""
            rev_off = parse_json_scalar(p5c, "REV_OFF_JSON")

            shm_ok = bool(k9_s1 and k9_s2 and k9_s1[0] == "474c5052" and k9_s2[0] == "474c5052" and k9_s2[1] > k9_s1[1])
            snap_k9 = snapshots.get("kill9_failover")
            snap_rec = snapshots.get("reclaimed_reverse")
            snaps_ok = cfg.allow_no_cam or (
                snap_k9 is not None
                and snap_rec is not None
                and not snap_k9.get("frame_dark")
                and not snap_rec.get("frame_dark")
                and float(snap_k9["mean_luma"]) >= th.min_reverse_luma
                and float(snap_rec["mean_luma"]) >= th.min_reverse_luma
            )
            pids_ok = old_pid.isdigit() and new_pid.isdigit() and int(old_pid) > 0 and int(new_pid) > 0 and new_pid != old_pid
            ok_g5 = (
                pre_unch == "1"
                and bool(rev_on and rev_on.get("reverse") is True and rev_on.get("drm_failover") is False)
                and k9_healthy == "0"
                and bool(k9_st and k9_st.get("reverse") is True and k9_st.get("drm_failover") is True)
                and shm_ok
                and pids_ok
                and rec_healthy == "1"
                and bool(rec_st and rec_st.get("reverse") is True and rec_st.get("drm_failover") is False)
                and rec_stable == "1"
                and ("RG16" in cam_reconn or "bufs=6" in cam_reconn)
                and bool(rev_off and rev_off.get("reverse") is False and rev_off.get("drm_failover") is False)
                and snaps_ok
            )
            add_gate(
                "g5_reverse_cap1_kill9_reclaim",
                "Reverse CAP=1 & kill -9 Mid-Reverse Reclaim",
                "pass" if ok_g5 else "fail",
                f"pid={old_pid}->{new_pid} stable3s={rec_stable} k9_healthy={k9_healthy} "
                f"k9_failover={k9_st.get('drm_failover') if k9_st else None} "
                f"reclaim_failover={rec_st.get('drm_failover') if rec_st else None} "
                f"k9_luma={(snap_k9 or {}).get('mean_luma')} rec_luma={(snap_rec or {}).get('mean_luma')}",
            )

    # --- g6: Locked 60p NTSC CVBS Camera (ADV7182 Hardware Prerequisite) ---
    if p6 is None:
        add_gate(
            "g6_cvbs_locked_60p",
            "ADV7182 Locked 60p NTSC CVBS Camera",
            "fail" if cfg.require_cvbs_locked else "skipped_prereq",
            "phase6 missing/truncated" if cfg.require_cvbs_locked else "skipped (CVBS camera prereq not armed)",
            required=cfg.require_cvbs_locked,
        )
    else:
        fin_st = parse_json_scalar(p6, "FINAL_STATUS_JSON")
        cam_line = parse_scalar(p6, "CAM_LAST_FRAME") or ""
        sig1_cnt = parse_scalar(p6, "CAM_SIG1_COUNT") or "0"
        m_fps = re.search(r"\bfps_x10=(\d+)\b", cam_line)
        fps_x10 = int(m_fps.group(1)) if m_fps else 0
        locked_hw = bool(fin_st and fin_st.get("camera_locked") is True)
        vdic_ok = "deint=vdic_60p" in cam_line and "bytes=768000" in cam_line
        sig1_ok = sig1_cnt.isdigit() and int(sig1_cnt) > 0
        cvbs_ok = locked_hw and vdic_ok and sig1_ok and fps_x10 >= th.min_cvbs_fps_x10
        if cfg.require_cvbs_locked:
            add_gate(
                "g6_cvbs_locked_60p",
                "ADV7182 Locked 60p NTSC CVBS Camera",
                "pass" if cvbs_ok else "fail",
                f"camera_locked={locked_hw} vdic_60p={vdic_ok} sig1_frames={sig1_cnt} fps_x10={fps_x10}(>={th.min_cvbs_fps_x10})",
                required=True,
                extra={"camera_locked": locked_hw, "fps_x10": fps_x10},
            )
        else:
            add_gate(
                "g6_cvbs_locked_60p",
                "ADV7182 Locked 60p NTSC CVBS Camera (HW Prereq)",
                "pass" if cvbs_ok else "skipped_prereq",
                (
                    f"locked 60p verified opportunistically (fps_x10={fps_x10})"
                    if cvbs_ok
                    else f"prerequisite pending: no locked NTSC CVBS feed on bench ADV7182 (camera_locked={locked_hw}, fps_x10={fps_x10}; pass --require-cvbs-locked once wired)"
                ),
                required=False,
                extra={"camera_locked": locked_hw, "fps_x10": fps_x10},
            )

    # --- g7: Perf & Zero FD-Leak Sampling ---
    if p3 is None:
        add_gate("g7_perf_and_fd_leak", "Sustained Perf & Zero FD-Leak Sampling", "fail", "phase3 missing/truncated")
    else:
        pre_rows, post_rows = parse_proc_rows(p3)
        expected_daemons = ["mzdd", "mzd-guest", "mzd-vpu", "mzd-cam"] + (
            ["cprxd"] if image_profile == "composed" else []
        )
        issues: List[str] = []
        daemon_stats: Dict[str, Dict[str, Any]] = {}
        u0_s, u1_s = parse_scalar(p3, "PERF_U0"), parse_scalar(p3, "PERF_U1")
        elapsed_s: Optional[float] = None
        if u0_s and u1_s:
            try:
                elapsed_s = round(max(0.0, float(u1_s) - float(u0_s)), 2)
            except ValueError:
                elapsed_s = None

        for d in expected_daemons:
            if d not in pre_rows or d not in post_rows:
                issues.append(f"{d}:missing")
                continue
            pr, po = pre_rows[d], post_rows[d]
            fd_delta = po["fds"] - pr["fds"]
            rss_delta = po["rss_kb"] - pr["rss_kb"]
            tick_delta = max(0, po["ticks"] - pr["ticks"])
            cpu_pct = round((tick_delta / elapsed_s), 2) if elapsed_s and elapsed_s > 0 else None
            daemon_stats[d] = {
                "pid": po["pid"],
                "fds_pre": pr["fds"],
                "fds_post": po["fds"],
                "fd_delta": fd_delta,
                "rss_kb_post": po["rss_kb"],
                "rss_delta_kb": rss_delta,
                "cpu_pct": cpu_pct,
            }
            if pr["pid"] <= 0 or po["pid"] <= 0:
                issues.append(f"{d}:pid_zero({pr['pid']}->{po['pid']})")
            elif pr["pid"] != po["pid"]:
                issues.append(f"{d}:restarted({pr['pid']}->{po['pid']})")
            if pr["fds"] <= 0 or po["fds"] <= 0:
                issues.append(f"{d}:fds_zero")
            elif fd_delta > th.max_fd_delta:
                issues.append(f"{d}:fd_leak(+{fd_delta})")
            if rss_delta > th.max_rss_growth_kb:
                issues.append(f"{d}:rss_growth(+{rss_delta}kB)")

        fps_vals: List[float] = []
        missed_vals: List[int] = []
        for ln in p3.splitlines():
            m_f = re.search(r"UI_FPS:\s+([0-9.]+)\s+fps\b.*missed_vsync=(\d+)", ln)
            if m_f:
                fps_vals.append(float(m_f.group(1)))
                missed_vals.append(int(m_f.group(2)))
        if image_profile == "composed":
            if not fps_vals:
                issues.append("missing_UI_FPS")
            else:
                if fps_vals[-1] < th.min_fps_composed:
                    issues.append(f"low_fps({fps_vals[-1]:.1f}<{th.min_fps_composed:.1f})")
                if missed_vals[-1] > th.max_missed_vsync_steady:
                    issues.append(f"missed_vsync({missed_vals[-1]}>{th.max_missed_vsync_steady})")

        metrics["perf_daemons"] = daemon_stats
        metrics["perf_elapsed_s"] = elapsed_s
        metrics["last_ui_fps"] = fps_vals[-1] if fps_vals else None
        add_gate(
            "g7_perf_and_fd_leak",
            "Sustained Perf & Zero FD-Leak Sampling",
            "pass" if not issues else "fail",
            f"elapsed={elapsed_s}s daemons={len(daemon_stats)}/{len(expected_daemons)} "
            f"last_fps={fps_vals[-1] if fps_vals else 'n/a'} issues={issues}",
            extra={"daemons": daemon_stats, "last_fps": fps_vals[-1] if fps_vals else None},
        )

    # --- g8: Pair-New-Phone Coex Hold (composed only) ---
    if image_profile == "composed":
        if p4 is None:
            add_gate("g8_pair_phone_coex_hold", "Pair-New-Phone Coex Hold & Reconnect", "fail", "phase4 missing/truncated")
        else:
            pre_coex = parse_scalar(p4, "PRE_PAIR_COEX")
            hits = parse_scalar(p4, "PAIR_COEX_HITS")
            tot = parse_scalar(p4, "PAIR_COEX_TOTAL")
            post_coex = parse_scalar(p4, "POST_PAIR_COEX")
            reconn = parse_scalar(p4, "POST_PAIR_RECONNECTED")
            reconn_s = parse_scalar(p4, "POST_PAIR_RECONNECT_S")
            ok_g8 = (
                pre_coex == "0"
                and hits is not None
                and tot is not None
                and hits == tot
                and tot.isdigit()
                and int(tot) >= 1
                and post_coex == "0"
                and reconn == "1"
            )
            add_gate(
                "g8_pair_phone_coex_hold",
                "Pair-New-Phone Coex Hold & Reconnect",
                "pass" if ok_g8 else "fail",
                f"pre_coex={pre_coex} hold={hits}/{tot} post_coex={post_coex} reconnected={reconn}({reconn_s}s)",
            )

    # --- g9: Final Flight Recorder, Zero Kernel Errors & Vault Integrity ---
    if p6 is None:
        add_gate("g9_diag_and_vault_integrity", "Flight Recorder & Vault Integrity", "fail", "phase6 missing/truncated")
    else:
        diag_sec = slice_section(p6, "--- MZDCTL_DIAG_START ---", "--- MZDCTL_DIAG_END ---") or ""
        diag_rc = parse_scalar(diag_sec, "DIAG_RC")
        m_dr = re.search(r"total_entries=(\d+)\s+dropped_entries=(\d+)", diag_sec)
        total_ent = int(m_dr.group(1)) if m_dr else 0
        dropped_ent = int(m_dr.group(2)) if m_dr else -1
        fin_dmesg = parse_scalar(p6, "FINAL_DMESG_ERRORS")
        hk_sha = parse_scalar(p6, "HOMEKIT_SHA") or "ABSENT"
        vl_sha = parse_scalar(p6, "VAULT_SHA") or "ABSENT"
        hk_ok = (not cfg.expect_homekit_sha) or (hk_sha.lower() == cfg.expect_homekit_sha.lower())
        vl_ok = (not cfg.expect_vault_sha) or (vl_sha.lower() == cfg.expect_vault_sha.lower())
        ok_g9 = diag_rc == "0" and total_ent > 0 and dropped_ent == 0 and fin_dmesg == "0" and hk_ok and vl_ok
        add_gate(
            "g9_diag_and_vault_integrity",
            "Flight Recorder & Vault Integrity",
            "pass" if ok_g9 else "fail",
            f"diag_rc={diag_rc} entries={total_ent} dropped={dropped_ent} dmesg_err={fin_dmesg} homekit_ok={hk_ok} vault_ok={vl_ok}",
            extra={"diag_entries": total_ent, "diag_dropped": dropped_ent},
        )

    # --- g10: Genuine ACC-OFF Deep Sleep & Clean Power-Off ---
    if not acc_off_trace:
        if cfg.allow_no_power:
            add_gate("g10_acc_off_deep_sleep", "Genuine ACC-OFF Deep Sleep & Clean Power-Off", "skipped_prereq", "power/ACC telemetry skipped (--allow-no-power)", required=False)
        else:
            add_gate("g10_acc_off_deep_sleep", "Genuine ACC-OFF Deep Sleep & Clean Power-Off", "fail", "missing ACC-OFF deep-sleep trace")
    else:
        acc_obs_false = acc_off_trace.get("acc_on_observed_false") is True
        sleep_a = acc_off_trace.get("sleep_current_a")
        sleep_s = acc_off_trace.get("sleep_settle_s")
        sleep_w = acc_off_trace.get("sleep_power_w")
        final_w = acc_off_trace.get("final_power_w")
        final_off = acc_off_trace.get("final_output_on") is False
        sleep_ok = isinstance(sleep_a, (int, float)) and math.isfinite(sleep_a) and sleep_a <= th.sleep_max_current_a
        poff_ok = (not cfg.power_off_on_exit) or (
            final_off and isinstance(final_w, (int, float)) and math.isfinite(final_w) and final_w <= th.poweroff_max_watts
        )
        ok_g10 = acc_obs_false and sleep_ok and poff_ok
        metrics["sleep_current_a"] = sleep_a
        metrics["sleep_settle_s"] = sleep_s
        metrics["sleep_power_w"] = sleep_w
        metrics["final_power_w"] = final_w
        add_gate(
            "g10_acc_off_deep_sleep",
            "Genuine ACC-OFF Deep Sleep & Clean Power-Off",
            "pass" if ok_g10 else "fail",
            f"acc_on_false={acc_obs_false} sleep={sleep_a}A({sleep_w}W)@{sleep_s}s(<={th.sleep_max_current_a}A) "
            f"poweroff_w={final_w} output_off={final_off}",
            extra={"sleep_current_a": sleep_a, "sleep_settle_s": sleep_s, "final_power_w": final_w},
        )

    passed_c = sum(1 for g in gates if g["status"] == "pass")
    failed_c = sum(1 for g in gates if g["status"] == "fail")
    skipped_c = sum(1 for g in gates if g["status"] == "skipped_prereq")
    overall_pass = failed_c == 0 and all(g["status"] == "pass" for g in gates if g["required"])

    return {
        "image_id": image_id,
        "image_profile": image_profile,
        "overall_pass": overall_pass,
        "verdict": "PASS" if overall_pass else "FAIL",
        "counts": {"passed": passed_c, "failed": failed_c, "skipped_prereq": skipped_c, "total": len(gates)},
        "metrics": metrics,
        "snapshots": {k: {sk: sv for sk, sv in v.items() if sk != "path"} for k, v in snapshots.items()},
        "gates": gates,
    }


def assemble_report(
    *,
    cfg: SuiteConfig,
    runs: List[Dict[str, Any]],
    started_at: str,
    finished_at: str,
    duration_s: float,
    dry_run: bool = False,
) -> Dict[str, Any]:
    """Assemble top-level machine-readable JSON report (schema v1)."""
    passed_c = sum(r["counts"]["passed"] for r in runs)
    failed_c = sum(r["counts"]["failed"] for r in runs)
    skipped_c = sum(r["counts"]["skipped_prereq"] for r in runs)
    total_c = sum(r["counts"]["total"] for r in runs)
    overall_pass = bool(runs) and all(r["overall_pass"] for r in runs)
    return {
        "schema_version": SCHEMA_VERSION,
        "suite": SUITE_NAME,
        "dry_run": dry_run,
        "started_at": started_at,
        "finished_at": finished_at,
        "duration_s": round(duration_s, 2),
        "metadata": {
            "mode": cfg.mode,
            "board_profile": cfg.board_profile,
            "kit_version": cfg.kit_version,
            "cvbs_locked_required": cfg.require_cvbs_locked,
            "power_off_on_exit": cfg.power_off_on_exit,
        },
        "overall_pass": overall_pass,
        "verdict": "PASS" if overall_pass else "FAIL",
        "counts": {"passed": passed_c, "failed": failed_c, "skipped_prereq": skipped_c, "total": total_c},
        "runs": runs,
    }
