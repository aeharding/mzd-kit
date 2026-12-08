# Build a Custom Mazda Connect Gen-1 OS on `mzd-kit`

Single entry point for humans and AI coding agents building a personalized, ground-up OS for **Gen-1 Mazda Connect** head units (`800×480 @ 60 Hz` 7″ LVDS, Vivante GC2000 GLES2) — dual-booted alongside Stock with zero brick risk, and testable locally on macOS or Linux without spare dashboard hardware.

---

## 1. Read These 3 Core References First

1. **Exact Wire Contract:** [`docs/PROTOCOL_V1.md`](PROTOCOL_V1.md) and [`sdk/include/mzd.h`](../sdk/include/mzd.h) — zero-JSON binary `/run/mzd/*` C-ABI (`0750`, Layer 1 binds every socket; Guests only `connect()` / `mmap(RO)`).
2. **Non-Negotiable UX Laws:** [`docs/mazda-ux-invariants.md`](mazda-ux-invariants.md) — Commander spatial grammar, Bose/TAU mute-latch, zero unsolicited Volume HUD popups, ISO 15008 `>= 22 px` sunlight legibility, GC2000 `60 fps` single-pass budget, and FMVSS 111 Reverse safety.
3. **Working Starter Template:** [`sdk/templates/hello-cmu/`](../sdk/templates/hello-cmu/) — minimal working Guest in Rust (`src/main.rs`) or C11 (`c/hello_cmu.c`) plus `mzd-guest.toml`.

---

## 2. Core Car Capability Map (Zero Guessing)

| Capability | How Your Guest Uses It | Key Contract / Safety Rule |
| --- | --- | --- |
| **Display & 60 fps GPU** | Render directly via DRM/GBM/GLES2 on `$MZD_DRM_DEVICE` (`800×480 @ 60 Hz`) in Rust, C, C++, or any language | Never hardcode `/dev/dri/card0`. Send `CmdGuestReady(caps)` (`0x0161`) after Frame 0 so `mzdd` writes `/run/mzd/healthy`. |
| **Input & State (`< 50 ns`)** | `mmap(RO)` `/run/mzd/state.shm` (`MZDS` seqlock) + connect to `/run/mzd/input.sock` (16 B binary) | Skip events carrying `MZD_INPUT_FLAG_L1_CONSUMED` (`1 << 5`) so you never double-step hardware volume. |
| **Backup Camera (FMVSS 111)** | **Default (`CAP_REVERSE_RENDER = 0`):** Zero camera code needed — on Gear-R, `mzdd` sends `EvtYieldDrmMaster` (`0x0012`); drop DRM master and reply `CmdDrmYielded` (`0x0117`) within `150 ms` so `mzdd` renders `/run/mzd/camera.shm` directly. | **Opt-in (`CAP_REVERSE_RENDER = 1`):** Render `/run/mzd/camera.sock` `RG16` DMABUFs directly and ack `CmdReversePresented` (`0x0118`) within `250 ms` (`500 ms` post-claim grace) or `mzdd` reclaims DRM master. |
| **FM/AM Radio & Bose Audio** | `CmdTuneRadio` (`0x0120`), `CmdSeekRadio` (`0x0121`), `EvtTuner` (`0x000B`), `CmdSetVolume` (`0x0100`), `CmdSetMute` (`0x0102`), `CmdSetEq` (`0x0105`) | Music-only Mute never breaks an active Nav/Call volume latch. Show a Volume HUD **only** when `EvtVolumeUi` (`0x0011`) sets `show_overlay == 1`. Check `EvtHello.verified_eq_mask`. |
| **Vehicle & Maintenance Settings + Local State** | Typed `u16` `MZD_VEH_SETTING_*` (`0x000F` / `0x0140`), plus plain atomic files (`tmp -> fsync -> rename`) in `$MZD_GUEST_DIR` (`/var/lib/mzd/guest/<id>/`) for prefs, odometer logs, or maintenance intervals | Render only BCM settings advertised in `EvtHello.verified_bcm_mask` (`Verified`). On `EvtShutdownRequested` (`0x0008`), flush `$MZD_GUEST_DIR` and send `CmdPowerdownReady` (`0x0162`) within **`250 ms`** (`410 ms` ACC-OFF power cut). |
| **Optional Wireless CarPlay (`cprxd`)** | Declare `[[layers]]` (`id = "cprxd"`) in `mzd-guest.toml`, pin in `mzd-kit.lock`, connect to `/run/cprxd/{control,hid}.sock`, and display zero-copy `NV12` DMABUFs from `/run/mzd/video.sock` | `cprxd` stays quarantined outside `/run/mzd/`. Use `CmdSetRadioCoex` (`0x0157`) so `mzdd` stays sole writer of `wl12xx/bt_coex_state`. |

---

## 3. Laptop Build, Verification & Packaging Loop

Zero Linux kernel compiles required — iterate on macOS or Linux in seconds:

```bash
# 1. Boot a local virtual Mazda CMU (mzd-vm) and run live ABI & safety interlock checks (mzd-check)
cargo run --release --bin mzd-vm -- run -- /bin/sh -c \
  'cargo run --release --quiet --bin mzd-check -- live --test-sim-interlocks'

# 2. (First time or when updating base/sidecars) Pin your mzd-kit-base & optional layers in mzd-kit.lock
cargo run --release --bin mzd-pack -- lock \
  --base mzd-kit-base.tar.zst --kit-version 0.2.0 --out mzd-kit.lock

# 3. Pack your ARMv7 Guest binary onto a FAT32 Live-USB folder (< 1 s) — or --format split-toob|both for mzd-boot
cargo run --release --bin mzd-pack -- pack \
  --guest mzd-guest.toml --lock mzd-kit.lock --base mzd-kit-base.tar.zst \
  --format live-usb --out dist/live-usb

# 4. Verify the packed output before copying to your FAT32 thumb drive
cargo run --release --bin mzd-pack -- verify --dir dist/live-usb
```

- **Live-USB ("Live CD"):** Copy `dist/live-usb/` onto a FAT32 thumb drive and plug into your Mazda — zero internal writes; unplug anytime to return to Stock.
- **Dual-Boot (`mzd-boot`):** Pack with `--format split-toob` (or `both`) for instant ~3 s cold boots alongside Stock, while keeping ~12 s Live-USB overrides and 1-tap bit-exact uninstall.

---

## 4. Non-Negotiable Safety Guardrails

- **Never touch internal flash directly:** SPI-NOR (`mtd*`, `ecspi1`), OCOTP eFuses, and Stock `mmcblk0p2` are permanently off-limits (see [`AGENTS.md`](../AGENTS.md) and [`boot/docs/safety-invariants.md`](../boot/docs/safety-invariants.md)).
- **Always pass the safety gate** before shipping or merging changes: `./scripts/check-safety-invariants.sh --strict`.
- **Keep emergency Stock escape intact:** Never fight `mzdd`'s hardware `Back + Nav` (`5 s`) escape chord or Reverse camera takeover.
