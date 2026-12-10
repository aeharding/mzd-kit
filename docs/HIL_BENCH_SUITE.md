# Automated HIL Bench Suite for Release Candidates (`mzd-kit#19`)

`scripts/mzd-hil-suite.py` turns the manual Mazda Connect Gen-1 silicon verification battery into a repeatable, fail-closed hardware-in-the-loop (HIL) runner emitting machine-readable `report.json` (schema v1) and a self-contained `index.html` summary.

---

## 1. Non-Negotiable Hardware Safety Invariants

1. **Dry-run by default:** Zero live UART2, ACC relay, DPS-150, webcam, or image-staging calls execute unless `--live` is passed explicitly.
2. **Serialized hardware locking:** Acquires a private `0700` per-user non-blocking `flock(2)` lock (`bench-cmu`) so concurrent jobs can never race on bench hardware.
3. **Read-only DPS-150 voltage/current policy:** Only invokes configured `status`, `on`, and `off` output adapters. Active rail voltage is strictly verified inside `[11.0 V, 14.4 V]` with `protection == NONE`.
4. **Guaranteed `SIGTERM`/`SIGINT`-safe cleanup:** Converts `SIGTERM` into `KeyboardInterrupt` so `finally` blocks always:
   - Resume any paused `supervise-mzd-guest` process (`SIGCONT`) and release `GPIO43` Reverse (`active_low=0`),
   - Assert genuine ACC-OFF and wait for i.MX6Q shutdown before cutting B+ power,
   - Leave the bench cleanly powered OFF (`0.00 W`) unless `--keep-bplus-on` is explicitly set.
5. **Cold-boot stopwatch hygiene:** Refuses to start if `idevicesyslog` is running locally (prevents the `1.2-2.0 s` iOS XPC freeze on bench iPhones).
6. **Zero pairing/vault mutation:** Never wipes `homekit.bin` or `greenlight-vault.bin`; optional `--expect-homekit-sha` / `--expect-vault-sha` perform strictly read-only `sha256sum` checks.
7. **Zero hardcoded lab secrets:** All device paths, IPs, adapter commands, and expected hashes are parameterized via `--config` (local gitignored JSON), `MZD_HIL_*` environment variables, or CLI flags. All archived logs pass through `sanitize_log_text()` to scrub RFC1918 IPs (preserving the documented `192.168.100.0/24` AP subnet), local domains, MACs, link-local interface IDs, home paths, and PSKs.

---

## 2. Parameterization & Bench Adapters

Copy [`scripts/hil-bench-config.example.json`](../scripts/hil-bench-config.example.json) to a local gitignored path (e.g. `.bench-local/hil.json`) and supply your lab's commands:

| Setting / Env Var | Purpose | Expected Adapter Interface |
| --- | --- | --- |
| `uart` / `MZD_HIL_UART` | CMU UART2 console (`115200 8N1`) | Serial device path (e.g. `/dev/ttyUSB0`) |
| `power_cmd` / `MZD_HIL_POWER_CMD` | DPS-150 B+ power supply | `<cmd> status\|on\|off` returning JSON `{voltage_v, current_a, power_w, output_on, protection}` |
| `acc_cmd` / `MZD_HIL_ACC_CMD` | Switched 12 V ACC relay | `<cmd> on\|off` |
| `cam_cmd` / `MZD_HIL_CAM_CMD` | Bench display webcam | `<cmd> snap --out <jpg>` returning JSON `{snapshot: {mean_luma, max_luma, frame_dark}}` |
| `deploy_cmd` / `MZD_HIL_DEPLOY_CMD` | Image switcher for `--mode rc` | Command template receiving `{image}` and `{profile}` while bench power is OFF |
| `cmu_ip` + `host_ip` / `probe_url` | Optional temporary `eth0` HTTP staging | Optional; when omitted, target phase scripts transfer purely over UART2 via verified base64 chunks |
| `require_cvbs_locked` / `MZD_HIL_CVBS_LOCKED` | Enforce locked 60p ADV7182 CVBS camera | `0`/`false` until physical NTSC CVBS camera is wired to bench ADV7182; `1`/`true` once wired |

---

## 3. Release-Candidate Gate Matrix

Running `--mode rc` executes both **Image 1 (`base-only`, e.g. `hello-cmu-v1`)** and **Image 2 (`composed`, e.g. `greenlight-v1 + cprxd`)** sequentially with clean ACC-OFF deep sleep and B+ power-off between images:

| Gate | Profiles | Verification Criteria (Fail-Closed) |
| --- | --- | --- |
| `g0_zero_brick_boot` | Both | `MTD_COUNT=0`, `MMCBLK_RPMB_COUNT=0` (and zero `mmcblk*` on `sd-only`, `/dev/mmcblk0boot1` present on `fastboot-emmc-boot1`), `DMESG_ERRORS=0`, optional production cmdline & cold `eth0=down`. |
| `g1_zero_legacy_runtime` | Both | Zero `/run/greenlight`, zero `/dev/shm/greenlight-*`, `/run/mzd` `750`, `/run/mzd-init` `700`, `/tmp/mzd-guest-logs` `755`, `/run/mzd/healthy` present, `mzd-vpu-h264.ring` present. `base-only` asserts zero `cprxd` & empty `/etc/mzd/services.d/`; `composed` asserts live `cprxd` & `/run/cprxd` `750` sockets. |
| `g2_mzd_check_live` | Both | `mzd-check live --require-healthy` exits `0` (`passed >= 7`, `shm_ns <= 1500.0`); `mzd-check live --test-sim-interlocks` rejects `SimInject` fail-closed on `--cmu`; `mzdctl status --json` valid. |
| `g3_webcam_luma` | Both | Zero-touch cold-boot display snapshot (`frame_dark=false`, `mean_luma >= 15` base / `>= 35` composed) captured before any brightness writes; `composed` also verifies `cprxd` `SCREEN_FIRST_IDR`, `0` errors, and CarPlay `mean_luma >= 50`. |
| `g4_reverse_cap0_failover` | `base-only` | `GPIO43` Reverse ON -> `reverse=true`, `drm_failover=true`, `camera.shm` `GLPR` seq advancing, webcam `mean_luma >= 15`, flight recorder confirms `EvtYieldDrmMaster -> CmdDrmYielded`, clean release to `reverse=false`. |
| `g5_reverse_cap1_kill9_reclaim` | `composed` | `GPIO43` Reverse ON (`drm_failover=false`, steady PID) -> `kill -9` Guest mid-Reverse -> `healthy` cleared (`0`), `drm_failover=true`, `camera.shm` advancing, webcam `kill9_failover` `mean_luma >= 15` -> supervisor respawn Attempt-1 clean reclaim (`healthy=1`, `drm_failover=false`, `RECLAIM_PID_STABLE_3S=1`, `mzd-cam` RG16 reconnected, webcam `reclaimed_reverse` `mean_luma >= 15`) -> clean release. |
| `g6_cvbs_locked_60p` | Both | Verifies `camera_locked=true` in `mzdctl status --json`, `mzd-cam` `sig=1`, `deint=vdic_60p`, `bytes=768000`, `fps_x10 >= 550` (`>= 55.0 fps`). Reports explicit `skipped_prereq` (never a fake `PASS`) until `--require-cvbs-locked` is enabled with a real NTSC CVBS camera on ADV7182. |
| `g7_perf_and_fd_leak` | Both | Pre/post `/proc/<pid>` FD, `VmRSS`, and CPU tick sampling across all daemons over `perf_sec` (`30 s` default): `0` restarts, `fd_delta <= 1`, bounded RSS growth; `composed` verifies `UI_FPS >= 55.0 fps` & `missed_vsync <= 2`. |
| `g8_pair_phone_coex_hold` | `composed` | `PRE_PAIR_COEX=0` -> `mzdctl bt pair` holds `bt_coex_state=1` for `10/10` samples -> `mzdctl bt cancel` restores `POST_PAIR_COEX=0` -> CarPlay reconnects within `<= 15 s`. |
| `g9_diag_and_vault_integrity` | Both | `mzdctl diag` exits `0` with `dropped_entries=0`, `FINAL_DMESG_ERRORS=0`, and optional read-only `HOMEKIT_SHA` / `VAULT_SHA` integrity match. |
| `g10_acc_off_deep_sleep` | Both | Genuine ACC-OFF (`acc_on=false` observed before power-down) -> DPS-150 settles to `<= 0.015 A` (nominal `0.002 A`) -> clean B+ power-off (`<= 0.05 W`). |

---

## 4. Hardware Prerequisite: Real NTSC CVBS Camera on Bench ADV7182

Without a physical NTSC CVBS camera wired to the bench CMU's differential CVBS input (`AIN1/AIN2` on ADV7182), the decoder runs in black free-run mode (`camera_locked=false`).

- Before the CVBS camera is wired: run without `--require-cvbs-locked`. `g6_cvbs_locked_60p` is explicitly reported as `PREREQ` (`status: "skipped_prereq"`) in both `report.json` and the `index.html` banner so the hardware gap stays visible.
- Once the NTSC CVBS camera is wired to the bench harness: set `"require_cvbs_locked": true` (or `MZD_HIL_CVBS_LOCKED=1` / `--require-cvbs-locked`) so locked 60p VDIC video (`sig=1`, `deint=vdic_60p`, `fps_x10 >= 550`) becomes a hard release gate.

---

## 5. Offline Verification & Usage Examples

```bash
# 1. Run full offline self-test & POSIX BusyBox lint (CI gate, zero hardware)
./scripts/test-hil-suite.sh

# 2. Dry-run script generation for a release candidate
python3 scripts/mzd-hil-suite.py --dry-run --mode rc --out-dir ./dist/hil-dry

# 3. Live bench execution (single image or full RC with deploy adapter)
python3 scripts/mzd-hil-suite.py --live --config .bench-local/hil.json --mode composed --out-dir ./dist/hil-rc1

# 4. Re-render HTML summary from an archived report.json
python3 scripts/mzd-hil-suite.py --render-report ./dist/hil-rc1/report.json
```
