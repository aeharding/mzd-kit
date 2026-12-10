#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Offline Verification Harness for the Automated HIL Bench Suite (#19)
#
# Runs 100% unprivileged on macOS and Linux with zero live bench hardware required.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
HIL_PY="${REPO_DIR}/scripts/mzd-hil-suite.py"
EXAMPLE_CFG="${REPO_DIR}/scripts/hil-bench-config.example.json"

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/mzd-hil-test.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "=== [1/6] Python syntax, SPDX headers & strict warning check ==="
for pyf in "$HIL_PY" "${REPO_DIR}/scripts/hil"/*.py; do
  if ! head -n 3 "$pyf" | grep -Fq "SPDX-License-Identifier: GPL-3.0-or-later"; then
    echo "FAIL: missing SPDX-License-Identifier header in $pyf" >&2
    exit 1
  fi
  PYTHONPYCACHEPREFIX="$TMP_DIR/pycache" python3 -W error::SyntaxWarning -W error::DeprecationWarning -B -m py_compile "$pyf"
done

echo "=== [2/6] Run built-in offline --selftest ==="
PYTHONPYCACHEPREFIX="$TMP_DIR/pycache" python3 -W error::SyntaxWarning -W error::DeprecationWarning -B "$HIL_PY" --selftest

echo "=== [3/6] Dry-run all modes (base-only, composed, rc) & verify example config ==="
for mode in base-only composed rc; do
  PYTHONPYCACHEPREFIX="$TMP_DIR/pycache" python3 -B "$HIL_PY" \
    --dry-run --mode "$mode" --out-dir "$TMP_DIR/dry-$mode"
done
PYTHONPYCACHEPREFIX="$TMP_DIR/pycache" python3 -B "$HIL_PY" \
  --dry-run --config "$EXAMPLE_CFG" --out-dir "$TMP_DIR/dry-cfg"

echo "=== [4/6] POSIX sh / BusyBox ash syntax & GNU-flag lint on every generated target script ==="
SH_PARSER="sh"
if command -v busybox >/dev/null 2>&1 && busybox sh -c 'exit 0' >/dev/null 2>&1; then
  SH_PARSER="busybox sh"
fi
SCRIPT_COUNT=0
while IFS= read -r target_sh; do
  [ -n "$target_sh" ] || continue
  SCRIPT_COUNT=$((SCRIPT_COUNT + 1))
  if [ "$SH_PARSER" = "busybox sh" ]; then
    busybox sh -n "$target_sh"
  else
    sh -n "$target_sh"
  fi
  if awk '!/^[[:space:]]*#/ && (/(^|[[:space:];|&()!])\[\[([[:space:]]|$)/ || /ps[[:space:]]+(aux|-ef|-eo)/ || /grep[[:space:]]+-[A-Za-z]*P/ || /sed[[:space:]]+-[A-Za-z]*r/ || /find[[:space:]].*-printf/)' "$target_sh" | grep -q .; then
    echo "FAIL: BusyBox-incompatible construct in generated script: $target_sh" >&2
    exit 1
  fi
done < <(find "$TMP_DIR/dry-rc/dry-run-scripts" -type f -name '*.sh' | sort)
if [ "$SCRIPT_COUNT" -lt 10 ]; then
  echo "FAIL: expected >= 10 generated target scripts across base-only + composed, found $SCRIPT_COUNT" >&2
  exit 1
fi
echo "  [PASS] All ${SCRIPT_COUNT} generated target scripts pass ${SH_PARSER} -n and BusyBox lint"

echo "=== [5/6] End-to-end offline --replay-dir -> report.json + index.html + --render-report ==="
python3 -B - "${REPO_DIR}/scripts" "$TMP_DIR/replay-in" <<'PYEOF'
import json, pathlib, sys
sys.path.insert(0, sys.argv[1])
from hil.selftest import synthetic_base_phases, synthetic_composed_phases
root = pathlib.Path(sys.argv[2])

acc_ok = {
    "acc_on_observed_false": True,
    "sleep_settle_s": 16.8,
    "sleep_current_a": 0.002,
    "sleep_power_w": 0.022,
    "final_output_on": False,
    "final_power_w": 0.0,
}

base_dir = root / "hello-cmu-v1"
base_dir.mkdir(parents=True, exist_ok=True)
for k, v in synthetic_base_phases(cvbs_locked=False).items():
    (base_dir / f"{k}.log").write_text(v, encoding="utf-8")
(base_dir / "snapshots.json").write_text(json.dumps({
    "cold_boot_home": {"filename": "cold_boot_home.jpg", "mean_luma": 24.5, "frame_dark": False},
    "reverse_cap0": {"filename": "reverse_cap0.jpg", "mean_luma": 29.97, "frame_dark": False},
}), encoding="utf-8")
(base_dir / "acc_off_power.json").write_text(json.dumps(acc_ok), encoding="utf-8")

comp_dir = root / "greenlight-v1"
comp_dir.mkdir(parents=True, exist_ok=True)
for k, v in synthetic_composed_phases(cvbs_locked=True).items():
    (comp_dir / f"{k}.log").write_text(v, encoding="utf-8")
(comp_dir / "snapshots.json").write_text(json.dumps({
    "cold_boot_home": {"filename": "cold_boot_home.jpg", "mean_luma": 53.69, "frame_dark": False},
    "carplay_live": {"filename": "carplay_live.jpg", "mean_luma": 71.03, "frame_dark": False},
    "kill9_failover": {"filename": "kill9_failover.jpg", "mean_luma": 41.73, "frame_dark": False},
    "reclaimed_reverse": {"filename": "reclaimed_reverse.jpg", "mean_luma": 44.63, "frame_dark": False},
}), encoding="utf-8")
(comp_dir / "acc_off_power.json").write_text(json.dumps(acc_ok), encoding="utf-8")
PYEOF

PYTHONPYCACHEPREFIX="$TMP_DIR/pycache" python3 -B "$HIL_PY" \
  --replay-dir "$TMP_DIR/replay-in" \
  --mode rc \
  --out-dir "$TMP_DIR/replay-out"

test -s "$TMP_DIR/replay-out/report.json"
test -s "$TMP_DIR/replay-out/index.html"
grep -Fq "VERDICT: PASS" "$TMP_DIR/replay-out/index.html"
grep -Fq "Hardware Prerequisite Notice" "$TMP_DIR/replay-out/index.html"

PYTHONPYCACHEPREFIX="$TMP_DIR/pycache" python3 -B "$HIL_PY" \
  --render-report "$TMP_DIR/replay-out/report.json" \
  --out-dir "$TMP_DIR/rerender-out"
test -s "$TMP_DIR/rerender-out/index.html"

echo "=== [6/6] Fail-closed --require-cvbs-locked check on unlocked replay ==="
if PYTHONPYCACHEPREFIX="$TMP_DIR/pycache" python3 -B "$HIL_PY" \
  --replay-dir "$TMP_DIR/replay-in" \
  --mode base-only \
  --require-cvbs-locked \
  --out-dir "$TMP_DIR/replay-cvbs-fail" >/dev/null 2>&1; then
  echo "FAIL: --require-cvbs-locked must fail closed when camera_locked=false" >&2
  exit 1
fi
grep -Fq "VERDICT: FAIL" "$TMP_DIR/replay-cvbs-fail/index.html"
echo "  [PASS] --require-cvbs-locked fails closed as expected"

echo "=== TEST_HIL_SUITE_ALL_PASS ==="
