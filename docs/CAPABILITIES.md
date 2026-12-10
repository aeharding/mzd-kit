# Mazda Connect Gen-1 Capability Catalog (`mzd-kit`)

> **Plain-English answer to: *"What can my custom OS and my Mazda actually exchange?"***
>
> This page sits **above** the wire contract ([`docs/PROTOCOL_V1.md`](PROTOCOL_V1.md) and [`sdk/include/mzd.h`](../sdk/include/mzd.h)). It is organized by what a human OS author cares about — display, knobs, Bose audio, radio, camera, telemetry, power, CarPlay — rather than by socket or opcode. Every row states its direction, its **honest verification tier** (Design Principle #6), and a direct link down to the exact wire details.
>
> All tables below are generated from [`mzd-protocol::catalog`](../sdk/crates/mzd-protocol/src/catalog.rs) and drift-checked in CI via `cargo xtask docs --check`.

---

## Verification Tiers at a Glance

Every `Verified on car` and `Verified on bench` row is backed by a real trace replay, test, or hardware driver symbol inside this repository — checked automatically by `cargo xtask docs --check`.

<!-- generated:capabilities-summary:start -->
| Verification Tier | Count | Meaning |
| --- | ---: | --- |
| **Verified on car** | `18` | Proven on real Mazda Connect Gen-1 vehicle hardware with an in-repo trace or test receipt |
| Verified on bench | `9` | Proven on real Gen-1 bench CMU silicon (no vehicle CAN/BCM) with an in-repo receipt |
| Simulator only | `8` | Implemented in `mzd-vm` / `mzdd-sim`; not yet confirmed on car or bench hardware |
| **Known in stock, not yet decoded** | `4` | Known in Stock Mazda Connect firmware, not yet decoded or wired in `mzd-kit` |
| Not possible on Gen-1 | `2` | Physically limited or permanently blocked by Gen-1 zero-brick safety invariants |
| **Total cataloged capabilities** | **`41`** | Covers 100% of `PROTOCOL_V1` (59 HAL opcodes, 20 `state.shm` fields, 21 status flags) plus documented Gen-1 gaps |
<!-- generated:capabilities-summary:end -->

> **Hardware stewardship, eMMC wear, `1970-01-01` cold-boot TLS traps, thermal/1 GiB RAM budgets, and explicit safety opt-outs** are documented in [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md).
> **7″ TN-LVDS legibility, Commander spatial grammar, Bose mute-latch, and GC2000 60 fps rules** live in [`docs/mazda-ux-invariants.md`](mazda-ux-invariants.md).

---

## Capabilities by Human Domain

<!-- generated:capabilities-catalog:start -->
### Display & Backlight

Direct 800x480 @ 60 Hz DRM/GBM/GLES2 output, Stock 74.00.324A LVDS PWM curves, night trim, and DRM handover.

| Capability | Direction | Status | Notes | Wire details |
| --- | --- | --- | --- | --- |
| Direct 800x480 @ 60 Hz DRM/GBM/GLES2 display | OS → Car (write) | **Verified on car** | Open `$MZD_DRM_DEVICE` (or use `mzd-display`); never hardcode `/dev/dri/card0` (`etnaviv` probes `card0` before `imx-drm` claims `card1`). | [PROTOCOL_V1 §1](PROTOCOL_V1.md#1-what-lives-in-runmzd-layer-1-only-0750-l1-binds-all) |
| LVDS backlight, Day/Night curves, night trim & screen-off | Bidirectional | **Verified on car** | Normalized `0..=100%`, Stock `74.00.324A` 11-step Day/Night curves, night trim `-5..=+5`, smooth `800 ms` screen-off dim, unbounded `u16` auto-dim timeout, and Reverse brightness floors. | [PROTOCOL_V1 §6.3 (0x0110..0x0116)](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |
| Cooperative DRM yield & crash-proof Reverse failover | Bidirectional | **Verified on car** | Default Guests (`caps=0`) yield DRM within `150 ms` on Reverse so `mzdd` renders `camera.shm` directly; `CmdClaimDrmMaster` atomically hands DRM back to the Guest. | [PROTOCOL_V1 §3 & §6.2 (0x0012, 0x0115/17)](PROTOCOL_V1.md#3-hard-timing-ceilings--safe-by-default-fmvss-111-model) |
| Simulator display framebuffer (`$MZD_SIM_DISPLAY_SHM`) | OS → Car (write) | Simulator only | Language-agnostic `800x480` 2-slot `XRGB8888`/`RGBA8888` SHM created only by `mzd-vm` for GUI & headless PNG screenshots; never exists on car hardware. | [PROTOCOL_V1 §7.4](PROTOCOL_V1.md#74-simulator-only-display-shared-memory-mzd_sim_display_shm) |
| Heavy multi-pass / double-composited Wayland over 60 fps video | OS → Car (write) | Not possible on Gen-1 | Vivante GC2000 uses ~97.5% of the `16.67 ms` VSync budget on live DMABUF video; keep rendering single-pass (`fullscreen_passes <= 1`, `fullscreen_blended_passes == 0`). | [HARDWARE_GUIDANCE §3](HARDWARE_GUIDANCE.md#3-enclosed-dashboard-thermal-cpu--1-gib-ram-discipline) |

### Driver Input (Commander, Touch & SWC)

100 Hz LVDS capacitive multi-touch, center-console Commander dial, and steering-wheel controls.

| Capability | Direction | Status | Notes | Wire details |
| --- | --- | --- | --- | --- |
| 100 Hz LVDS capacitive multi-touch (4 slots, 800x480) | Car → OS (event) | **Verified on car** | 16-byte binary `input.sock` packets decoded from `/dev/ttymxc0` checksummed touch frames (`Down`, `Move`, `Up`, `Cancel`). | [PROTOCOL_V1 §5](PROTOCOL_V1.md#5-runmzdinputsock--16-byte-binary-input-stream--5-µs) |
| Commander rotary dial, 4-way bump/push & console keys | Car → OS (event) | **Verified on car** | Center-console Commander rotary (`delta`), Push/Up/Down/Left/Right, plus `Nav`, `Home`, `Music`, `Back`, and `Favorites` keys. | [PROTOCOL_V1 §5](PROTOCOL_V1.md#5-runmzdinputsock--16-byte-binary-input-stream--5-µs) |
| Volume knob & steering-wheel controls (SWC) | Car → OS (event) | **Verified on car** | Volume knob & SWC Vol±/Mute are consumed strictly below the API by L1 into `state.shm` + `EvtAudio` + `EvtVolumeUi` (never emitted raw on `input.sock`); Track/Voice/Call keys stream on `input.sock`. | [PROTOCOL_V1 §5 & §6.6](PROTOCOL_V1.md#5-runmzdinputsock--16-byte-binary-input-stream--5-µs) |
| Hardware `Back + Nav` (5 s) Stock Mazda escape chord | Car → OS (event) | Verified on bench | Monitored inside `mzdd` regardless of Guest state; safely reboots back into Stock Mazda Connect if a Guest hangs. | [PROTOCOL_V1 §3](PROTOCOL_V1.md#3-hard-timing-ceilings--safe-by-default-fmvss-111-model) |

### Audio & Bose EQ

Multi-stream Bose/TAU volume, music-only mute, mic bias, and 7-parameter DSP EQ.

| Capability | Direction | Status | Notes | Wire details |
| --- | --- | --- | --- | --- |
| Multi-stream Bose/TAU volume, music-only mute & `EvtVolumeUi` | Bidirectional | **Verified on car** | Independent `Media`/`Nav`/`Voice`/`Call`/`Chime` volumes (`0..=63` Bose, `0..=100` Std); `mzdd` suppresses `500 ms` `0x019b` boot bursts & echoes (`EvtVolumeUi.user_initiated == false`). | [PROTOCOL_V1 §6.6](PROTOCOL_V1.md#66-audio-bose-eq-evtvolumeui-and-night-trim-ranges) |
| Audio focus priority, ducking & hands-free mic bias | Bidirectional | **Verified on car** | Priority `Call > Voice > Nav\|Chime > Media`; `Call`/`Voice` automatically enables `MSG_MIC_PWR_EN` (`0x004a`); `180 ms` post-nav silence hold. | [PROTOCOL_V1 §6.3 (0x0103) & §6.6](PROTOCOL_V1.md#66-audio-bose-eq-evtvolumeui-and-night-trim-ranges) |
| Bose & Standard 7-parameter DSP EQ (`CmdSetEq`) | Bidirectional | **Verified on car** | Canonical bounds in `mzd-protocol`: Bass/Treble (`-6..=+6`), Fade/Balance (`-8..=+8`), SpeedVolume (`0..=7`), plus Bose-only Centerpoint & AudioPilot (`0..=1`); inspect `EvtHello.verified_eq_mask`. | [PROTOCOL_V1 §6.6](PROTOCOL_V1.md#66-audio-bose-eq-evtvolumeui-and-night-trim-ranges) |

### FM/AM Radio

Direct FM/AM tuning in kHz, hardware TAU seek, and RS-485 UART5 RDS metadata.

| Capability | Direction | Status | Notes | Wire details |
| --- | --- | --- | --- | --- |
| Direct FM/AM tune (kHz) & hardware TAU seek | OS → Car (write) | Verified on bench | VIP `0x01A1`/`0x0192` wire encoding + canonical regional grids (`RadioBand::region_grid`: NA silicon-verified, EU/JP enforced by `EvtHello.region`); live bus TX currently opt-in (`bus_tx_enabled`). | [PROTOCOL_V1 §6.5](PROTOCOL_V1.md#65-fmam-radio-units-band-bounds-and-commands) |
| Tuner state & RS-485 UART5 RDS metadata (`PS`/`RT`/`PTY`) | Car → OS (event) | Verified on bench | `EvtTuner` reports band, kHz, signal, stereo, and provisional `/dev/ttymxc4` RS-485 RDS strings; HD subchannel currently simulator-only. | [PROTOCOL_V1 §6.2 (0x000B) & §6.5](PROTOCOL_V1.md#65-fmam-radio-units-band-bounds-and-commands) |

### Backup Camera (FMVSS 111)

Dual-source GPIO43 + VIP Reverse detection, ADV7182/IPU2 60p zero-copy DMABUF video, and crash-proof DRM failover.

| Capability | Direction | Status | Notes | Wire details |
| --- | --- | --- | --- | --- |
| Dual-source Reverse detection (`GPIO43` + VIP) & camera keep-warm | Bidirectional | **Verified on car** | `< 50 ns` `state.shm` `REVERSE_ACTIVE` + `EvtReverse`, `0x004b` camera power keep-warm; opt-in `CAP_REVERSE_RENDER=1` Guests are trusted while connected with immediate `0 ms` crash failover. | [PROTOCOL_V1 §3 & §4](PROTOCOL_V1.md#3-hard-timing-ceilings--safe-by-default-fmvss-111-model) |
| Zero-copy 60p VDIC camera DMABUFs (`camera.sock`) & failover ring (`camera.shm`) | Car → OS (event) | **Verified on car** | ADV7182/IPU2 `800x480` `RG16` DMABUF frames (4 weave / 6 VDIC 60p), `EvtCamera` NTSC/PAL lock status, plus `camera.shm` RGB565 crash-failover ring. | [PROTOCOL_V1 §7.1 & §7.2](PROTOCOL_V1.md#7-zero-copy-media-endpoints-camerasock-camerashm-videosock-vpu-streamsock) |
| Diagnostic camera test pattern (`CmdCameraTestPattern`) | OS → Car (write) | Verified on bench | Bench diagnostic helper only; `mzdd` rejects with `InhibitedByReverse` / `BlockedByInterlock` in Reverse or while moving. | [PROTOCOL_V1 §6.3 (0x0170)](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |

### Vehicle Telemetry

Live vehicle bus observations, honest unverified-signal caveats, and unmapped VIP frame gaps.

| Capability | Direction | Status | Notes | Wire details |
| --- | --- | --- | --- | --- |
| Vehicle speed (`0.1 km/h`, VIP `0x0100`) | Car → OS (read) | Verified on bench | Decoded from VIP `0x0100` into `state.shm.speed_kph_x10` and `EvtVehicle`; treat `0` as stationary only alongside ACC/battery checks. | [PROTOCOL_V1 §4 (26..28) & §6.2 (0x000A)](PROTOCOL_V1.md#4-runmzdstateshm--64-byte-mzds-atomic-seqlock--50-ns) |
| Headlight day/night illumination & cluster dimmer (VIP `0x00e0`) | Car → OS (event) | Verified on bench | Decoded from VIP `0x00e0` into `EvtVehicle.night_mode` / `dimmer_level` and `state.shm` `NIGHT_MODE` when policy is `Auto`. | [PROTOCOL_V1 §6.2 (0x000A)](PROTOCOL_V1.md#62-events-mzdd--guest-0x00010x0013--0x00ff) |
| Steering wheel angle (`0.1 deg`, `steering_deg_x10`) | Car → OS (read) | Simulator only | Wire field exists in `state.shm` (`28..30`) and `EvtVehicle`, populated in `mzd-vm` for Reverse-guide testing; real-car VIP MsgID not yet decoded (#8). | [PROTOCOL_V1 §4 (28..30)](PROTOCOL_V1.md#4-runmzdstateshm--64-byte-mzds-atomic-seqlock--50-ns) |
| PRNDL gear & parking brake (`gear`, `PARKING_BRAKE`) | Car → OS (read) | Simulator only | Not reliably confirmed emitted on Gen-1 (6MT & trim variance); never gate safety interlocks on them — use `REVERSE_ACTIVE` for Reverse and keep `ign_run` separate from `acc_on`. | [PROTOCOL_V1 §4 (35, bit 13)](PROTOCOL_V1.md#4-runmzdstateshm--64-byte-mzds-atomic-seqlock--50-ns) |
| Driver / key-fob identity (stock i-DM) | Car → OS (read) | **Known in stock, not yet decoded** | Static RE points to VIP `0x0176` (`Eng_StartKey`) as best candidate; awaiting live in-car confirmation whether Gen-1 broadcasts per-key ID. | [Issue #7](https://github.com/aeharding/mzd-kit/issues/7) |
| ~100 unmapped VIP SPI car frames (doors, lights, wipers, fuel, temps, TPMS, odometer) | Car → OS (read) | **Known in stock, not yet decoded** | Real-car captures contain ~115 distinct VIP RX MsgIDs (`0x0100..0x01ff`); ~12 are decoded today. Systematic stock VBS RE & promotion tracked in #8. | [Issue #8](https://github.com/aeharding/mzd-kit/issues/8) |
| Wall-clock time (SNVS RTC) & GNSS/GPS UTC | Car → OS (read) | **Known in stock, not yet decoded** | Linux 7.3.7 currently omits `CONFIG_RTC_DRV_SNVS` and `&uart3` GNSS is disabled in DTS; bench cold-boots to `1970-01-01` (breaks TLS until synced — see `HARDWARE_GUIDANCE.md`). | [Issue #22](https://github.com/aeharding/mzd-kit/issues/22) |
| Vehicle maintenance intervals, dash wrench reset & i-ELOOP telemetry | Bidirectional | **Known in stock, not yet decoded** | Stock Mazda Connect (`schedmaint` VBS) tracks Scheduled/Tire/Oil intervals, cluster wrench reset, and i-ELOOP over VehicleBus/BCM; not yet decoded (#25). Until car-verified, track intervals locally in `$MZD_GUEST_DIR`. | [Issue #25](https://github.com/aeharding/mzd-kit/issues/25) |

### Vehicle Settings (BCM) & ADD HUD

Fail-closed BCM vehicle customization schema and Active Driving Display (ADD) turn-by-turn HUD.

| Capability | Direction | Status | Notes | Wire details |
| --- | --- | --- | --- | --- |
| BCM vehicle customization settings (`key_id 1..=10`) | Bidirectional | Simulator only | Typed schema covers walk-away lock, 3-blink turn signal, auto headlights, rain wipers, door locks, and HUD offsets; `mzdd` fails closed (`Unsupported`, `verified_bcm_mask = 0`) until trim-verified. | [PROTOCOL_V1 §6.7](PROTOCOL_V1.md#67-vehicle-settings-schema-and-maintenance-reminders) |
| Active Driving Display (ADD) turn-by-turn HUD & brightness | OS → Car (write) | Simulator only | `CmdSetHudNav`, `CmdSetHudBrightness`, and `CmdClearHud` enforce TBT exclusivity and fail closed (`Unsupported`) until verified on an ADD-equipped trim. | [PROTOCOL_V1 §6.3 (0x0130..0x0132)](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |

### Power, Ignition & Battery

12 V battery rail telemetry, ACC-OFF quiesce window, hardware watchdog, and boot readiness.

| Capability | Direction | Status | Notes | Wire details |
| --- | --- | --- | --- | --- |
| 12 V battery rail voltage (`battery_mv`, ATOD `0x0080`/`0x0081`) | Car → OS (read) | **Verified on car** | Plausibility-checked (`5.0..=20.0 V`, `0` = unknown) with `BATTERY_FRESH` (`15 s` TTL), polled every `5 s` on VIP ATOD channel 3; guards flash/revert interlocks. | [PROTOCOL_V1 §4 (24..26) & §6.2 (0x0006)](PROTOCOL_V1.md#4-runmzdstateshm--64-byte-mzds-atomic-seqlock--50-ns) |
| ACC/ignition state, `power_phase`, crank-sag debounce & ACC-OFF quiesce | Bidirectional | **Verified on car** | Distinguishes ACC-only (`0x00e2 = [0x00]`) from genuine ACC-OFF (`0x0041 = [0x02]` + 6 s debounce), reports `power_phase` (`0..=5`) & `POWER_HOLD_ACTIVE`; `250 ms` flush budget inside `410 ms` USB cut; `CmdPowerHold <= 50 s`. | [PROTOCOL_V1 §3 & §6.2 (0x0006, 0x0008)](PROTOCOL_V1.md#3-hard-timing-ceilings--safe-by-default-fmvss-111-model) |
| Hardware watchdog (`DO_WDI` + VIP `0x0030`) & `CmdGuestReady` | Bidirectional | **Verified on car** | `mzdd` feeds `400 ms` `DO_WDI` + VIP heartbeat unconditionally, writes `/run/mzd/healthy` on `CmdGuestReady` (keeping `/run/mzd` read-only to Guests), and tracks optional `CmdGuestHeartbeat`. | [PROTOCOL_V1 §3 & §6.3 (0x0161, 0x0163)](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |
| Door-unlock / key-fob stealth pre-wake (`EvtDoorUnlockWake`) | Car → OS (event) | Simulator only | State machine (`PREWAKE_ACTIVE`, `STEALTH_DARK`) implemented in `mzdd-core`, but real-car VIP unlock trigger is unverified (#10; bench CMU has no BCM/CAN). | [Issue #10](https://github.com/aeharding/mzd-kit/issues/10) |

### Bluetooth & Wi-Fi Coex

Single-writer TI WL1285Q SoftGemini BT/Wi-Fi coexistence and Bluetooth pairing/device management.

| Capability | Direction | Status | Notes | Wire details |
| --- | --- | --- | --- | --- |
| WL1285Q single-writer BT/Wi-Fi coex (`CmdSetRadioCoex`) | Bidirectional | Verified on bench | `mzdd` is the sole writer of `wl12xx/bt_coex_state`; `CmdBtStartPairing` unconditionally forces `bt_coex_state = 1` and sets `BT_PAIRING_ACTIVE`. | [PROTOCOL_V1 §6.3 (0x0157) & §8](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |
| BlueZ pairing, 6-digit SSP & bonded device control | Bidirectional | Simulator only | Protocol opcodes (`0x000C..0x000E`, `0x0150..0x0156`) and `mzdd-core` state machine work in simulator; live BlueZ D-Bus adapter wiring in `mzdd` is still pending. | [PROTOCOL_V1 §6.2 (0x000C..0E) & §6.3 (0x0150..56)](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |

### Optional CarPlay Sidecar (cprxd)

Zero-copy CODA960 H.264 hardware decode and the quarantined aeharding/cprxd wireless CarPlay sidecar.

| Capability | Direction | Status | Notes | Wire details |
| --- | --- | --- | --- | --- |
| Zero-copy CODA960 H.264 hardware decode (`video.sock`) | Bidirectional | **Verified on car** | Feed H.264 Annex-B into `/run/mzd/vpu-stream.sock` and bind zero-copy `NV12`/`YU12` DMABUF textures from `/run/mzd/video.sock` at 60 fps via `mzd-dmabuf-egl`. | [PROTOCOL_V1 §7.1 & §7.3](PROTOCOL_V1.md#7-zero-copy-media-endpoints-camerasock-camerashm-videosock-vpu-streamsock) |
| Wireless CarPlay receiver sidecar (`aeharding/cprxd`) | Bidirectional | **Verified on car** | Optional pinned `mzd-pack` layer quarantined in `/run/cprxd/{control,hid}.sock` (zero JSON in `/run/mzd/*`); streams H.264 to `vpu-stream.sock`. | [PROTOCOL_V1 §8](PROTOCOL_V1.md#8-optional-external-carplay-sidecar-runcprxd--quarantined-outside-mzd-kit) |

### Storage & Diagnostics

Crash-safe Guest storage, safe Stock revert/update interlocks, flight recorder, and zero-brick boundaries.

| Capability | Direction | Status | Notes | Wire details |
| --- | --- | --- | --- | --- |
| Capability handshake (`EvtHello`), `Ack` & `state.shm` seqlock | Bidirectional | **Verified on car** | `EvtHello` advertises board ID, display size, region, verified EQ/BCM masks, and Guest storage quota; `< 50 ns` lock-free `MZDS` seqlock mirrors hot state. | [PROTOCOL_V1 §4 & §6.1](PROTOCOL_V1.md#61-frame-header-mzdhalhdr--struct-mzd_hal_hdr-16-b-le--tlv-framing) |
| Isolated crash-safe Guest storage (`$MZD_GUEST_DIR`) | Bidirectional | **Verified on car** | `mzd-persist` syncs small atomic user preferences to Live-USB or double-buffered CRC32 `mmcblk0boot1` (`CmdSyncGuestStorage`); keep logs/bulk caches off eMMC (see `HARDWARE_GUIDANCE.md`). | [PROTOCOL_V1 §9](PROTOCOL_V1.md#9-guest-storage-varlibmzdguestid--migration-map) |
| Interlock-guarded Stock reboot, bit-exact uninstall & USB update | Bidirectional | Verified on bench | `EvtLifecycle` + `CmdRebootStock` / `CmdUninstall` / `CmdUsbUpdate` enforce stationary, `ACC_ON`, `>= 11.8 V`, non-Reverse, and verified-backup interlocks. | [PROTOCOL_V1 §6.2 (0x0010) & §6.3 (0x0165..67)](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |
| 64 KiB diagnostic flight recorder (`CmdDumpFlightRecorder`) | Bidirectional | Verified on bench | Streams bounded `64 KiB` Layer-1 ring via chunked `EvtFlightRecorder` frames (`mzdctl diag`) and sweeps Guest logs via `MZD_DRIVE_DIAG`. | [PROTOCOL_V1 §6.2 (0x0013) & §6.3 (0x0168)](PROTOCOL_V1.md#62-events-mzdd--guest-0x00010x0013--0x00ff) |
| Simulator hardware signal injection (`CmdSimInject` `0x0F00`) | OS → Car (write) | Simulator only | Drives Reverse, ACC, battery, vehicle, tuner, camera, and input in `mzd-vm` / `mzdd-sim`; real hardware `mzdd` always fails closed with `AckStatus::Unsupported`. | [PROTOCOL_V1 §6.3 (0x0F00)](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |
| Direct writes to SPI-NOR, OCOTP eFuses, eMMC `boot0`/`rpmb`, or Stock `mmcblk0p2` | OS → Car (write) | Not possible on Gen-1 | Permanently locked off in Linux DTS and Kconfig (`&ecspi1`, `&ocotp`, `CONFIG_MTD`, `CONFIG_NVMEM` disabled) to enforce zero-brick safety. | [AGENTS.md §1](../AGENTS.md#1-zero-brick-hardware-invariants-non-negotiable) |
<!-- generated:capabilities-catalog:end -->

---

## What's Not Possible (Yet)

Some signals exist in Stock Mazda Connect firmware but haven't been decoded and verified on real hardware yet; other operations are permanently blocked by Gen-1 hardware limits or zero-brick invariants.

> **Also not yet car-verified (`Simulator only` above):** Steering wheel angle (`steering_deg_x10`), PRNDL gear & parking brake, BCM vehicle customization settings (`key_id 1..=10`), Active Driving Display (ADD) HUD, live BlueZ D-Bus pairing, and door-unlock pre-wake (`#10`) have wire schemas in `PROTOCOL_V1` and work in `mzd-vm`, but are not yet verified on real Mazda hardware.

<!-- generated:capabilities-gaps:start -->
### Known in Stock Mazda Connect, Not Yet Decoded

| Capability | Direction | Notes | Tracking |
| --- | --- | --- | --- |
| Driver / key-fob identity (stock i-DM) | Car → OS (read) | Static RE points to VIP `0x0176` (`Eng_StartKey`) as best candidate; awaiting live in-car confirmation whether Gen-1 broadcasts per-key ID. | [Issue #7](https://github.com/aeharding/mzd-kit/issues/7) |
| ~100 unmapped VIP SPI car frames (doors, lights, wipers, fuel, temps, TPMS, odometer) | Car → OS (read) | Real-car captures contain ~115 distinct VIP RX MsgIDs (`0x0100..0x01ff`); ~12 are decoded today. Systematic stock VBS RE & promotion tracked in #8. | [Issue #8](https://github.com/aeharding/mzd-kit/issues/8) |
| Wall-clock time (SNVS RTC) & GNSS/GPS UTC | Car → OS (read) | Linux 7.3.7 currently omits `CONFIG_RTC_DRV_SNVS` and `&uart3` GNSS is disabled in DTS; bench cold-boots to `1970-01-01` (breaks TLS until synced — see `HARDWARE_GUIDANCE.md`). | [Issue #22](https://github.com/aeharding/mzd-kit/issues/22) |
| Vehicle maintenance intervals, dash wrench reset & i-ELOOP telemetry | Bidirectional | Stock Mazda Connect (`schedmaint` VBS) tracks Scheduled/Tire/Oil intervals, cluster wrench reset, and i-ELOOP over VehicleBus/BCM; not yet decoded (#25). Until car-verified, track intervals locally in `$MZD_GUEST_DIR`. | [Issue #25](https://github.com/aeharding/mzd-kit/issues/25) |

### Not Possible / Hardware-Limited on Gen-1

| Limitation | Notes | Reference |
| --- | --- | --- |
| Heavy multi-pass / double-composited Wayland over 60 fps video | Vivante GC2000 uses ~97.5% of the `16.67 ms` VSync budget on live DMABUF video; keep rendering single-pass (`fullscreen_passes <= 1`, `fullscreen_blended_passes == 0`). | [HARDWARE_GUIDANCE §3](HARDWARE_GUIDANCE.md#3-enclosed-dashboard-thermal-cpu--1-gib-ram-discipline) |
| Direct writes to SPI-NOR, OCOTP eFuses, eMMC `boot0`/`rpmb`, or Stock `mmcblk0p2` | Permanently locked off in Linux DTS and Kconfig (`&ecspi1`, `&ocotp`, `CONFIG_MTD`, `CONFIG_NVMEM` disabled) to enforce zero-brick safety. | [AGENTS.md §1](../AGENTS.md#1-zero-brick-hardware-invariants-non-negotiable) |
<!-- generated:capabilities-gaps:end -->

---

## Footguns & Stock Quirks Worth Knowing First

A short index of sharp edges handled by `mzdd` (or owned by your Guest OS) — see [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) for full details:

- **`/dev/dri/card0` is not the LVDS display:** `etnaviv` probes `card0` (0 connectors) before `imx-drm` claims `card1`. Always open `$MZD_DRM_DEVICE` or use [`mzd-display`](../sdk/crates/mzd-display/README.md).
- **Reverse takeover is on by default, explicit opt-out:** Blank Guests (`CAP_REVERSE_RENDER = 0`) get automatic `mzdd` Reverse failover (`150 ms` cooperative DRM yield). Opting into `CAP_REVERSE_RENDER = 1` trusts your live Guest with direct Reverse camera rendering (zero live watchdog/SIGKILL policing; `mzdd` still arms `0 ms` DRM failover if your Guest crashes or disconnects).
- **`~410 ms` ACC-OFF USB power cut & `53 s` VIP ceiling:** Flush `$MZD_GUEST_DIR` and reply `CmdPowerdownReady` within `250 ms` of `EvtShutdownRequested`; `CmdPowerHold` is capped at `<= 50 s`.
- **Amp boot storms & stream-switch echoes:** Mazda's Bose/TAU amp emits `~500 ms` `0x019b` boot bursts and echoes; hardware volume/mute controls are normalized below the API into `state.shm` + `EvtAudio` + `EvtVolumeUi` (check `user_initiated == true` before popping up a volume overlay).
- **Unreliable / unemitted Gen-1 signals:** PRNDL gear and parking brake are not reliably emitted across all trims (especially 6MT); keep `ign_run` separate from `acc_on` and check `EvtHello` verified masks (`verified_eq_mask`, `verified_bcm_mask`, `hud_support`).
- **`1970-01-01` cold-boot clock:** Without GPS/RTC sync, TLS handshakes fail until `CLOCK_REALTIME` is set — all `mzd-kit` safety timers stay strictly monotonic (`CLOCK_MONOTONIC`).

---

## Backing Verification Evidence

<details>
<summary>Inspect every trace replay, unit test, and driver receipt verified by <code>cargo xtask docs --check</code></summary>

<!-- generated:capabilities-evidence:start -->
| Capability | Status | Backing Evidence (`cargo xtask docs --check` verified) | Conformance Suite (`mzd-conformance`) |
| --- | --- | --- | --- |
| Direct 800x480 @ 60 Hz DRM/GBM/GLES2 display | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | — |
| LVDS backlight, Day/Night curves, night trim & screen-off | **Verified on car** | [`mzdd/crates/mzdd-core/src/backlight.rs`](../mzdd/crates/mzdd-core/src/backlight.rs) (`fn stock_74_00_324a_curves_map_normalized_percent_verbatim`) | [`scenario_display_brightness_steps_night_trim_auto_mode_and_unbounded_timeout`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Cooperative DRM yield & crash-proof Reverse failover | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | [`scenario_reverse_drm_handover_default_guest_cooperative_yield_and_150ms_timeout`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| 100 Hz LVDS capacitive multi-touch (4 slots, 800x480) | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/lvds_uart.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/lvds_uart.rs) (`fn touch_frame_decodes_zero_alloc_batch`) | — |
| Commander rotary dial, 4-way bump/push & console keys | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn vip_frame_codec_command_encoder_and_switch_map`) | — |
| Volume knob & steering-wheel controls (SWC) | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_cold_boot_handshake_acc_only_0x00e2_and_bose_0x019b_boot_burst_deglitching`) | [`scenario_volume_up_3_via_knob_updates_shm_and_volume_ui_without_raw_input`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Hardware `Back + Nav` (5 s) Stock Mazda escape chord | Verified on bench | [`mzdd/crates/mzdd-core/src/power.rs`](../mzdd/crates/mzdd-core/src/power.rs) (`fn interlocks_and_escape_hatch_and_camera_power_policy`) | — |
| Multi-stream Bose/TAU volume, music-only mute & `EvtVolumeUi` | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | [`scenario_swc_volume_and_music_only_mute_preserve_nav_latch_without_raw_input`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Audio focus priority, ducking & hands-free mic bias | **Verified on car** | [`mzdd/crates/mzdd-core/src/audio.rs`](../mzdd/crates/mzdd-core/src/audio.rs) (`fn audio_controller_enforces_bose_eq_music_mute_and_mic_bias`) | — |
| Bose & Standard 7-parameter DSP EQ (`CmdSetEq`) | **Verified on car** | [`mzdd/crates/mzdd-core/src/audio.rs`](../mzdd/crates/mzdd-core/src/audio.rs) (`fn audio_controller_enforces_bose_eq_music_mute_and_mic_bias`) | [`scenario_audio_eq_canonical_ranges_bose_gating_and_reverse_inhibit`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Direct FM/AM tune (kHz) & hardware TAU seek | Verified on bench | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn vip_frame_codec_command_encoder_and_switch_map`) | [`scenario_tuner_na_bounds_and_seek`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Tuner state & RS-485 UART5 RDS metadata (`PS`/`RT`/`PTY`) | Verified on bench | [`mzdd/crates/mzd-hal-mazda-gen1/src/linux_hw.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/linux_hw.rs) (`pub struct Rs485RdsPort`) | — |
| Dual-source Reverse detection (`GPIO43` + VIP) & camera keep-warm | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | [`scenario_reverse_drm_handover_opt_in_guest_trusted_and_crash_failover_with_claim`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Zero-copy 60p VDIC camera DMABUFs (`camera.sock`) & failover ring (`camera.shm`) | **Verified on car** | [`bsp/daemons/mzd-cam/test_cam_dmabuf_ipc.c`](../bsp/daemons/mzd-cam/test_cam_dmabuf_ipc.c) (`test_six_buffer_vdic_60p_vsync_headroom`) | — |
| Diagnostic camera test pattern (`CmdCameraTestPattern`) | Verified on bench | [`mzdd/crates/mzdd-core/src/engine.rs`](../mzdd/crates/mzdd-core/src/engine.rs) (`HalCommand::CameraTestPattern`) | — |
| Vehicle speed (`0.1 km/h`, VIP `0x0100`) | Verified on bench | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`MSG_WHEEL_SPEED`) | — |
| Headlight day/night illumination & cluster dimmer (VIP `0x00e0`) | Verified on bench | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`MSG_CAN_DAY_MODE`) | — |
| 12 V battery rail voltage (`battery_mv`, ATOD `0x0080`/`0x0081`) | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | — |
| ACC/ignition state, `power_phase`, crank-sag debounce & ACC-OFF quiesce | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | [`scenario_acc_off_shutdown_request_powerdown_ready_and_reverse_power_inhibit`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Hardware watchdog (`DO_WDI` + VIP `0x0030`) & `CmdGuestReady` | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | — |
| WL1285Q single-writer BT/Wi-Fi coex (`CmdSetRadioCoex`) | Verified on bench | [`mzdd/crates/mzd-hal-mazda-gen1/src/linux_hw.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/linux_hw.rs) (`pub fn write_wl12xx_bt_coex`) | [`scenario_bluetooth_pairing_coex_override_and_unicast_flight_recorder`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Zero-copy CODA960 H.264 hardware decode (`video.sock`) | **Verified on car** | [`sdk/crates/mzd-dmabuf-egl/src/lib.rs`](../sdk/crates/mzd-dmabuf-egl/src/lib.rs) (`fn e2e_stream_connects_registers_presents_releases_and_restarts_cleanly`) | — |
| Wireless CarPlay receiver sidecar (`aeharding/cprxd`) | **Verified on car** | [`bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh`](../bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh) (`CPRX_RUN_DIR`) | — |
| Capability handshake (`EvtHello`), `Ack` & `state.shm` seqlock | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | [`scenario_connect_burst_hello_capabilities_and_unknown_opcode`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Isolated crash-safe Guest storage (`$MZD_GUEST_DIR`) | **Verified on car** | [`bsp/daemons/mzd-persist/src/boot1.rs`](../bsp/daemons/mzd-persist/src/boot1.rs) (`fn full_boot1_runtime_sync_and_zero_write_restore_preserves_vaults_psk_tz_and_shaders`) | — |
| Interlock-guarded Stock reboot, bit-exact uninstall & USB update | Verified on bench | [`boot/crates/mzd-option-a2-ffx00/tests/option_a2_tests.rs`](../boot/crates/mzd-option-a2-ffx00/tests/option_a2_tests.rs) (`fn phase2b_pid1_flash_helper_update_and_uninstall_round_trip`) | — |
| 64 KiB diagnostic flight recorder (`CmdDumpFlightRecorder`) | Verified on bench | [`mzdd/crates/mzdd-core/src/flight.rs`](../mzdd/crates/mzdd-core/src/flight.rs) (`fn flight_recorder_enforces_64k_cap_and_chunks_cleanly`) | [`scenario_bluetooth_pairing_coex_override_and_unicast_flight_recorder`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
<!-- generated:capabilities-evidence:end -->

</details>

---

## Related References

- [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) — Single entry point for building, simulating (`mzd-vm`), checking (`mzd-check`), and packing (`mzd-pack`) a custom Mazda OS
- [`docs/PROTOCOL_V1.md`](PROTOCOL_V1.md) & [`sdk/include/mzd.h`](../sdk/include/mzd.h) — Exact zero-JSON binary C-ABI + TLV wire specification
- [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) — Soldered eMMC stewardship, `1970-01-01` TLS trap, thermal/RAM discipline, and safety opt-outs
- [`docs/mazda-ux-invariants.md`](mazda-ux-invariants.md) — Hardware-verified Commander, Bose/TAU, ISO 15008 legibility, and GC2000 UX laws
- [`docs/NORTH_STAR.md`](NORTH_STAR.md) — Mission, three-repo architecture, and the 7 Design Principles
