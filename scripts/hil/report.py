# SPDX-License-Identifier: GPL-3.0-or-later
"""Self-contained zero-CDN HTML report renderer for mzd-kit HIL runs."""

from __future__ import annotations

import html
from typing import Any, Dict, List


def _esc(val: Any) -> str:
    return html.escape("" if val is None else str(val), quote=True)


def _status_pill(status: str) -> str:
    cls = {"pass": "ok", "fail": "fail", "skipped_prereq": "warn"}.get(status, "warn")
    label = {"pass": "PASS", "fail": "FAIL", "skipped_prereq": "PREREQ"}.get(status, status.upper())
    return f'<span class="tag {cls}">{_esc(label)}</span>'


def render_html_report(report: Dict[str, Any]) -> str:
    """Render a self-contained dark-theme HTML summary from `report.json`."""
    overall = bool(report.get("overall_pass"))
    verdict = "PASS" if overall else "FAIL"
    banner_cls = "banner-ok" if overall else "banner-fail"
    meta = report.get("metadata", {})
    counts = report.get("counts", {})
    runs = report.get("runs", [])

    prereq_notes: List[str] = []
    for run in runs:
        for g in run.get("gates", []):
            if g.get("status") == "skipped_prereq":
                prereq_notes.append(f"{run['image_id']} / {g['id']}: {g['detail']}")

    prereq_html = ""
    if prereq_notes:
        items = "".join(f"<li>{_esc(n)}</li>" for n in prereq_notes)
        prereq_html = (
            '<div class="banner banner-warn"><strong>Hardware Prerequisite Notice:</strong>'
            f"<ul>{items}</ul></div>"
        )

    snap_cards: List[str] = []
    for run in runs:
        run_id = run["image_id"]
        for key, snap in run.get("snapshots", {}).items():
            fname = snap.get("filename") or f"{run_id}_{key}.jpg"
            luma = snap.get("mean_luma")
            dark = snap.get("frame_dark")
            rel_img = f"snapshots/{run_id}/{fname}"
            tag = _status_pill("fail" if dark else "pass")
            snap_cards.append(
                "<div class=\"card\">"
                f"<img src=\"{_esc(rel_img)}\" alt=\"{_esc(run_id + ' ' + key)}\">"
                f"<div>{tag} <strong>{_esc(run_id)} &middot; {_esc(key)}</strong></div>"
                f"<div class=\"subtitle\"><code>mean_luma={_esc(luma)}</code> &middot; "
                f"<code>frame_dark={_esc(dark)}</code></div>"
                "</div>"
            )

    snaps_section = ""
    if snap_cards:
        snaps_section = f"<h2>1. Webcam Verification Captures</h2><div class=\"grid\">{''.join(snap_cards)}</div>"

    run_sections: List[str] = []
    for idx, run in enumerate(runs, start=1):
        rows: List[str] = []
        for g in run.get("gates", []):
            rows.append(
                "<tr>"
                f"<td><code>{_esc(g['id'])}</code></td>"
                f"<td>{_esc(g['title'])}</td>"
                f"<td>{_status_pill(g['status'])}</td>"
                f"<td><code>{_esc(g['detail'])}</code></td>"
                "</tr>"
            )
        m = run.get("metrics", {})
        perf_rows: List[str] = []
        for dname, ds in (m.get("perf_daemons") or {}).items():
            fd_d = ds.get("fd_delta")
            rss_d = ds.get("rss_delta_kb")
            fd_d_s = f"{int(fd_d):+d}" if isinstance(fd_d, int) else str(fd_d)
            rss_d_s = f"{int(rss_d):+d}" if isinstance(rss_d, int) else str(rss_d)
            perf_rows.append(
                "<tr>"
                f"<td><code>{_esc(dname)}</code></td>"
                f"<td><code>{_esc(ds.get('pid'))}</code></td>"
                f"<td><code>{_esc(ds.get('fds_pre'))} &rarr; {_esc(ds.get('fds_post'))} ({_esc(fd_d_s)})</code></td>"
                f"<td><code>{_esc(ds.get('rss_kb_post'))} kB ({_esc(rss_d_s)})</code></td>"
                f"<td><code>{_esc(ds.get('cpu_pct'))}%</code></td>"
                "</tr>"
            )
        perf_tbl = ""
        if perf_rows:
            perf_tbl = (
                "<h3>Daemon Performance &amp; FD-Leak Sampling</h3>"
                "<table><thead><tr><th>Daemon</th><th>PID</th><th>FDs (pre &rarr; post)</th>"
                "<th>VmRSS</th><th>CPU</th></tr></thead>"
                f"<tbody>{''.join(perf_rows)}</tbody></table>"
            )
        run_sections.append(
            f"<h2>Image {idx}: <code>{_esc(run['image_id'])}</code> ({_esc(run['image_profile'])}) "
            f"{_status_pill('pass' if run['overall_pass'] else 'fail')}</h2>"
            f"<div class=\"subtitle\">Passed {run['counts']['passed']}/{run['counts']['total']} &middot; "
            f"Failed {run['counts']['failed']} &middot; Prereq skipped {run['counts']['skipped_prereq']} &middot; "
            f"<code>shm_ns={_esc(m.get('shm_ns'))}</code> &middot; "
            f"<code>sleep={_esc(m.get('sleep_current_a'))} A @ {_esc(m.get('sleep_settle_s'))} s</code> &middot; "
            f"<code>final_power={_esc(m.get('final_power_w'))} W</code></div>"
            "<table><thead><tr><th>Gate</th><th>Check</th><th>Verdict</th><th>Details</th></tr></thead>"
            f"<tbody>{''.join(rows)}</tbody></table>"
            f"{perf_tbl}"
        )

    return f"""<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>mzd-kit HIL Release Candidate Report &mdash; {_esc(verdict)}</title>
<style>
  :root {{ --bg:#0d1117; --card:#161b22; --border:#30363d; --fg:#e6edf3; --muted:#8b949e; --ok:#3fb950; --fail:#f85149; --warn:#d29922; --accent:#58a6ff; }}
  body {{ font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif; background:var(--bg); color:var(--fg); margin:0; padding:24px; line-height:1.5; }}
  .wrap {{ max-width:1180px; margin:0 auto; }}
  h1 {{ margin:0 0 8px; font-size:1.7rem; }}
  h2 {{ margin:26px 0 10px; font-size:1.22rem; border-bottom:1px solid var(--border); padding-bottom:6px; }}
  h3 {{ margin:16px 0 8px; font-size:1.02rem; color:var(--muted); }}
  .subtitle {{ color:var(--muted); margin-bottom:14px; font-size:0.9rem; }}
  .banner {{ padding:14px 18px; border-radius:8px; margin-bottom:16px; }}
  .banner-ok {{ border:1px solid var(--ok); background:rgba(63,185,80,0.12); }}
  .banner-fail {{ border:1px solid var(--fail); background:rgba(248,81,73,0.14); }}
  .banner-warn {{ border:1px solid var(--warn); background:rgba(210,153,34,0.12); }}
  .grid {{ display:grid; grid-template-columns:repeat(auto-fit,minmax(300px,1fr)); gap:16px; }}
  .card {{ background:var(--card); border:1px solid var(--border); border-radius:8px; padding:12px; }}
  .card img {{ width:100%; border-radius:6px; border:1px solid var(--border); display:block; margin-bottom:8px; }}
  .tag {{ display:inline-block; padding:2px 8px; border-radius:999px; font-size:0.76rem; font-weight:600; }}
  .ok {{ background:rgba(63,185,80,0.18); color:var(--ok); }}
  .fail {{ background:rgba(248,81,73,0.20); color:var(--fail); }}
  .warn {{ background:rgba(210,153,34,0.20); color:var(--warn); }}
  table {{ width:100%; border-collapse:collapse; background:var(--card); border:1px solid var(--border); border-radius:8px; overflow:hidden; margin:10px 0; font-size:0.9rem; }}
  th, td {{ text-align:left; padding:8px 11px; border-bottom:1px solid var(--border); vertical-align:top; }}
  th {{ background:#1c2128; color:var(--muted); font-weight:600; }}
  code {{ font-family:ui-monospace,SFMono-Regular,Menlo,monospace; font-size:0.84rem; word-break:break-word; }}
  a {{ color:var(--accent); text-decoration:none; }}
</style>
</head>
<body>
<div class="wrap">
  <h1>mzd-kit Automated HIL Bench Report &mdash; {_status_pill('pass' if overall else 'fail')}</h1>
  <div class="subtitle">
    Suite: <code>{_esc(report.get('suite'))}</code> (schema v{_esc(report.get('schema_version'))}) &middot;
    Mode: <code>{_esc(meta.get('mode'))}</code> &middot;
    Profile: <code>{_esc(meta.get('board_profile'))}</code> &middot;
    Kit: <code>{_esc(meta.get('kit_version'))}</code> &middot;
    Window: <code>{_esc(report.get('started_at'))}</code> &rarr; <code>{_esc(report.get('finished_at'))}</code> ({_esc(report.get('duration_s'))} s)
  </div>
  <div class="banner {banner_cls}">
    <strong>VERDICT: {_esc(verdict)}</strong> &mdash;
    Passed: <strong>{_esc(counts.get('passed'))}</strong> &middot;
    Failed: <strong>{_esc(counts.get('failed'))}</strong> &middot;
    Prereq Skipped: <strong>{_esc(counts.get('skipped_prereq'))}</strong> &middot;
    Total: <strong>{_esc(counts.get('total'))}</strong>
    &middot; <a href="report.json">report.json</a>
  </div>
  {prereq_html}
  {snaps_section}
  {''.join(run_sections)}
</div>
</body>
</html>
"""
