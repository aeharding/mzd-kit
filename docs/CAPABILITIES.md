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
| **Verified on car** | `22` | Proven on real Mazda Connect Gen-1 vehicle hardware with an in-repo trace or test receipt |
| Verified on bench | `6` | Proven on real Gen-1 bench CMU silicon (no vehicle CAN/BCM) with an in-repo receipt |
| Simulator only | `17` | Implemented in `mzd-vm` / `mzdd-sim`; not yet confirmed on car or bench hardware |
| **Known in stock, not yet decoded** | `1` | Known in Stock Mazda Connect firmware, not yet decoded or wired in `mzd-kit` |
| Not possible on Gen-1 | `2` | Physically limited or permanently blocked by Gen-1 zero-brick safety invariants |
| **Total cataloged capabilities** | **`48`** | Covers 100% of `PROTOCOL_V1` (77 HAL opcodes, 20 `state.shm` fields, 22 status flags) plus documented Gen-1 gaps |
<!-- generated:capabilities-summary:end -->

> **Hardware stewardship, eMMC wear, `1970-01-01` cold-boot TLS traps, thermal/1 GiB RAM budgets, and zero-interference safety opt-outs (including disabling `mzdd` to drive hardware via `libmzd`)** are documented in [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md).
> **7″ TN-LVDS legibility, Commander spatial grammar, Bose mute-latch, and GC2000 60 fps rules** live in [`docs/mazda-ux-invariants.md`](mazda-ux-invariants.md).

---

## Capabilities by Human Domain

<!-- generated:capabilities-catalog:start -->
### 01. Screen & Camera

The 7-inch dashboard display, automatic backup camera, and day/night screen brightness.

| Capability | Direction | Status | Plain-English Summary | Wire details |
| --- | --- | --- | --- | --- |
| **Full-screen 60 fps display** | OS → Car (write) | **Verified on car** | Draw your own interface directly onto the 7-inch dashboard screen at a smooth 60 frames per second, in Rust, C, C++, or any language. | [PROTOCOL_V1 §1](PROTOCOL_V1.md#1-what-lives-in-runmzd-daemon-bound-convention-not-a-sandbox) |
| **Day & night brightness** | Bidirectional | **Verified on car** | Set screen brightness from 0 to 100%, match Mazda's factory day and night curves, fine-tune night dimness, or smoothly fade the screen off while keeping the backup camera bright. | [PROTOCOL_V1 §6.3 (0x0110..0x0116)](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |
| **Automatic backup camera** | Bidirectional | **Verified on car** | Even a minimal OS with zero camera code gets a working backup camera automatically in Reverse, and smoothly gets the screen back the moment you shift out. | [PROTOCOL_V1 §3 & §6.2 (0x0012, 0x0115/17)](PROTOCOL_V1.md#3-hard-timing-ceilings--safe-by-default-fmvss-111-model) |
| **Reverse gear detection** | Bidirectional | **Verified on car** | Know the instant the car shifts into Reverse, with dual-sensor reliability and automatic camera warm-up. Apps that opt out to draw their own Reverse screen get full control with zero interference—even if the app crashes. | [PROTOCOL_V1 §3 & §4](PROTOCOL_V1.md#3-hard-timing-ceilings--safe-by-default-fmvss-111-model) |
| **Live backup camera feed** | Car → OS (event) | **Verified on car** | Stream live 60 fps video straight from the rear bumper camera into your own UI if you want custom guidelines or overlays, plus live signal-lock status so you never display static. | [PROTOCOL_V1 §7.1 & §7.2](PROTOCOL_V1.md#7-zero-copy-media-endpoints-camerasock-camerashm-videosock-vpu-streamsock) |
| **Camera test pattern** | OS → Car (write) | Verified on bench | Turn on a built-in diagnostic test card on the workbench when no physical camera is plugged in. Automatically blocked while driving or in Reverse. | [PROTOCOL_V1 §6.3 (0x0170)](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |
| **Laptop simulator screen** | OS → Car (write) | Simulator only | Render your OS directly into the laptop simulator window and capture pixel-exact screenshots without spare dashboard hardware. Exists only in the simulator. | [PROTOCOL_V1 §7.4](PROTOCOL_V1.md#74-simulator-only-display-shared-memory-mzd_sim_display_shm) |

### 02. Controls & Touch

Everything the driver touches, turns, or presses in the cabin.

| Capability | Direction | Status | Plain-English Summary | Wire details |
| --- | --- | --- | --- | --- |
| **Multi-touch screen** | Car → OS (event) | **Verified on car** | Responsive 100 Hz capacitive multi-touch across the full 7-inch display, supporting up to four simultaneous fingers for taps, drags, and gestures. | [PROTOCOL_V1 §5](PROTOCOL_V1.md#5-runmzdinputsock--16-byte-binary-input-stream--5-µs) |
| **Commander knob & buttons** | Car → OS (event) | **Verified on car** | Receive every click of the center-console rotary dial, 4-way nudge and press, plus the Nav, Home, Music, Back, and Favorites console buttons. | [PROTOCOL_V1 §5](PROTOCOL_V1.md#5-runmzdinputsock--16-byte-binary-input-stream--5-µs) |
| **Volume & steering buttons** | Car → OS (event) | **Verified on car** | Receive steering-wheel Track, Voice, and Call buttons directly, while hardware volume twists and Mute presses are handled smoothly below the API so volume never double-steps. | [PROTOCOL_V1 §5 & §6.6](PROTOCOL_V1.md#5-runmzdinputsock--16-byte-binary-input-stream--5-µs) |
| **Bootloader menu & Stock recovery** | Car → OS (event) | Verified on bench | Hold Back while the head unit boots to open the bootloader menu, switch operating systems, or return to factory Mazda Connect even if an app freezes. Unplugging a Live-USB also returns to Stock anytime. | [PROTOCOL_V1 §3](PROTOCOL_V1.md#3-hard-timing-ceilings--safe-by-default-fmvss-111-model) |

### 03. Audio & Radio

Bose and standard speakers, independent volume streams, and the built-in FM/AM tuner.

| Capability | Direction | Status | Plain-English Summary | Wire details |
| --- | --- | --- | --- | --- |
| **Volume & music-only mute** | Bidirectional | **Verified on car** | Control music, navigation, voice, and phone call volumes independently, and mute music without silencing directions or calls. Noisy amp startup bursts are filtered out automatically. | [PROTOCOL_V1 §6.6](PROTOCOL_V1.md#66-audio-bose-eq-evtvolumeui-and-night-trim-ranges) |
| **Nav, voice & call audio** | Bidirectional | **Verified on car** | Switch cleanly between music, navigation prompts, voice assistants, and phone calls, automatically powering the cabin microphone whenever a call or voice session starts. | [PROTOCOL_V1 §6.3 (0x0103) & §6.6](PROTOCOL_V1.md#66-audio-bose-eq-evtvolumeui-and-night-trim-ranges) |
| **Bose & tone equalizer** | Bidirectional | **Verified on car** | Adjust Bass, Treble, Fade, Balance, and speed-compensated volume—plus Bose Centerpoint and AudioPilot on Bose-equipped cars. Unsupported controls hide automatically on standard trims. | [PROTOCOL_V1 §6.6](PROTOCOL_V1.md#66-audio-bose-eq-evtvolumeui-and-night-trim-ranges) |
| **FM & AM radio tuning** | OS → Car (write) | Verified on bench | The simulator supports regional FM and AM grids. Experimental hardware tuning is opt-in for North American FM in Live USB Try mode. In-car station reception still needs verification. | [PROTOCOL_V1 §6.5](PROTOCOL_V1.md#65-fmam-radio-units-band-bounds-and-commands) |
| **Station name & song info** | Car → OS (event) | Simulator only | Read the current FM/AM frequency, signal strength, stereo lock, and live radio station and song text. Works in the simulator today with a clean-room decoder; awaiting live in-car verification against a real Mazda tuner unit. | [PROTOCOL_V1 §6.2 (0x000B) & §6.5](PROTOCOL_V1.md#65-fmam-radio-units-band-bounds-and-commands) |

### 04. Car Data & Settings

Live vehicle telemetry, headlights, customizable car preferences, and the windshield head-up display.

| Capability | Direction | Status | Plain-English Summary | Wire details |
| --- | --- | --- | --- | --- |
| **Vehicle speed** | Car → OS (read) | **Verified on car** | Read live driving speed from the car at 0.1 km/h precision for speed-aware displays, trip meters, or parked-only safety checks. | [PROTOCOL_V1 §4 (26..28) & §6.2 (0x000A)](PROTOCOL_V1.md#4-runmzdstateshm--64-byte-mzds-atomic-seqlock--50-ns) |
| **Headlights & dash dimmer** | Car → OS (event) | **Verified on car** | Know when the car's headlights switch to night mode and read the dashboard dimmer dial so your OS switches cleanly between day and night themes automatically. | [PROTOCOL_V1 §6.2 (0x000A)](PROTOCOL_V1.md#62-events-mzdd--guest-0x00010x0025--0x00ff) |
| **Gear & parking brake** | Car → OS (read) | **Verified on car** | Read automatic shifter position (P/R/N/D/L) and parking brake state live from the car. Always use dedicated reverse-gear detection rather than shifter telemetry for backup camera safety. | [PROTOCOL_V1 §4 (35, bit 13)](PROTOCOL_V1.md#4-runmzdstateshm--64-byte-mzds-atomic-seqlock--50-ns) |
| **Engine RPM, coolant, fuel & odometer** | Car → OS (event) | **Verified on car** | Read live engine RPM, PCM speed, accelerator pedal, coolant and outside ambient temperatures, barometric pressure, fuel tank gauge level, total odometer, CAN supply voltage, and EPAS steering torque/assist power. | [PROTOCOL_V1 §6.2 (0x0016) & §6.10](PROTOCOL_V1.md#610-powertrain-environmental-fuel--epas-telemetry-evtpowertrain-0x0016) |
| **Steering wheel angle** | Car → OS (read) | Simulator only | Read how far the steering wheel is turned for curved backup camera guidelines. Works in the laptop simulator; Gen-1 VIP firmware does not broadcast steering wheel angle on the car bus (only steering torque). | [PROTOCOL_V1 §4 (28..30)](PROTOCOL_V1.md#4-runmzdstateshm--64-byte-mzds-atomic-seqlock--50-ns) |
| **As-built trim & vehicle config** | Car → OS (event) | Simulator only | Read factory Mazda as-built trim data—including model code, body style, gearbox, left- or right-hand drive, tire circumference, Bose amp, BSM, i-ELOOP, HUD, and safety equipment—with block-level presence tracking. | [PROTOCOL_V1 §6.14 (0x0018)](PROTOCOL_V1.md#614-extended-vehicle-capabilities-parking-sensors--dynamics-0x0018-0x001c-0x001d) |
| **Driver & key-fob identity** | Car → OS (event) | Simulator only | Read SmartKey readiness, low-battery alerts, key-absent status, steering-lock state, and driver fob identity when broadcast by the car so your OS can react to key state or switch driver profiles. | [PROTOCOL_V1 §6.13 (0x0019)](PROTOCOL_V1.md#613-extended-keyless-body-lighting--safetyadas-telemetry-0x00190x001b) |
| **Doors, lights & wipers** | Car → OS (event) | Simulator only | Read all four cabin doors ajar, turn signals, hazards, headlights, fog lamps, brake stop lamp, front and rear wipers, washer and brake fluid levels, and oil pressure warnings. Gen-1 cars expose only the four cabin doors, not trunk or hood ajar. | [PROTOCOL_V1 §6.13 (0x001A)](PROTOCOL_V1.md#613-extended-keyless-body-lighting--safetyadas-telemetry-0x00190x001b) |
| **Safety, seatbelts, TPMS & BSM** | Car → OS (event) | Simulator only | Read front seatbelt buckles, airbag and crash fuel-cutoff state, blind-spot and rear cross-traffic alerts, indirect tire pressure warnings, stability control activity, and forward safety camera status. Gen-1 cars report tire warnings only, not per-wheel PSI. | [PROTOCOL_V1 §6.13 (0x001B)](PROTOCOL_V1.md#613-extended-keyless-body-lighting--safetyadas-telemetry-0x00190x001b) |
| **Six-zone parking sonar & camera view** | Car → OS (event) | Simulator only | Read front and rear ultrasonic parking sensor proximity zones, system active or error status, and factory parking camera view state on equipped trims. | [PROTOCOL_V1 §6.14 (0x001C)](PROTOCOL_V1.md#614-extended-vehicle-capabilities-parking-sensors--dynamics-0x0018-0x001c-0x001d) |
| **Yaw rate, G-forces & brake pressure** | Car → OS (event) | Simulator only | Read factory-calibrated yaw rate, longitudinal and lateral acceleration, and hydraulic brake line pressure at up to 20 Hz for performance gauges, G-meters, and drive logging. | [PROTOCOL_V1 §6.14 (0x001D)](PROTOCOL_V1.md#614-extended-vehicle-capabilities-parking-sensors--dynamics-0x0018-0x001c-0x001d) |
| **Dashboard warning telltales** | Car → OS (event) | Simulator only | Read live engine, oil pressure, battery charging, coolant overheat and cold-engine indicators, low fuel, TPMS, electric parking brake, and powertrain fault telltales directly from the vehicle bus. | [PROTOCOL_V1 §6.15 (0x0022)](PROTOCOL_V1.md#615-extended-hud-status--vehicle-warnings-0x0020-0x0022) |
| **Clock, GPS time & GNSS fix** | Car → OS (event) | Simulator only | Receive normalized GPS fixes, bounded NMEA sentences, and separate time readings from GPS, the hardware clock, and the car—and set the Linux system clock directly as root. Strap-aware T=0 GNSS GPIO init (Legacy Teseo II and WCP u-blox NEO-M8L) and read-only UART3 NMEA wiring are active; live sky-antenna fix, WCP silicon verification, and RTC retention await car confirmation. | [PROTOCOL_V1 §6.2 & §6.8 (0x0014/0x0017/0x0025)](PROTOCOL_V1.md#68-time-sources--plain-linux-system-clock) |
| **i-ELOOP, i-stop & maintenance** | Bidirectional | Simulator only | Read live i-ELOOP capacitor power, fuel economy pulses, i-stop readiness flags, oil life percentage, and maintenance wrench state—and send interlock-guarded maintenance reset commands when parked. | [PROTOCOL_V1 §6.12 (0x001E/0x0021/0x0142)](PROTOCOL_V1.md#612-extended-energy-economy--maintenance-telemetry-0x001e-0x0021-0x0142) |
| **Car customization settings** | Bidirectional | Simulator only | Read and toggle factory Mazda door locks, interior and exterior lighting, turn signals, blind-spot monitoring, lane warnings, wipers, cluster units, and windshield HUD settings automatically detected for your car's trim. | [PROTOCOL_V1 §6.7](PROTOCOL_V1.md#67-vehicle-settings-schema-and-maintenance-reminders) |
| **Windshield HUD (ADD)** | Bidirectional | Simulator only | Read live windshield HUD equipment, active state, hardware type, traffic-sign recognition status, and guidance ownership—and send turn-by-turn navigation arrows, speed limits, and height or brightness adjustments on equipped trims. | [PROTOCOL_V1 §6.15 (0x0020) & §6.3 (0x0130..0x0132)](PROTOCOL_V1.md#615-extended-hud-status--vehicle-warnings-0x0020-0x0022) |

### 05. Power & Storage

Ignition awareness, 12 V battery protection, crash-safe settings, and safe Stock recovery.

| Capability | Direction | Status | Plain-English Summary | Wire details |
| --- | --- | --- | --- | --- |
| **12 V battery health** | Car → OS (read) | **Verified on car** | Monitor the car's live 12 V battery voltage with built-in freshness checks so your OS can guard updates and never drain the battery while parked. | [PROTOCOL_V1 §4 (24..26) & §6.2 (0x0006)](PROTOCOL_V1.md#4-runmzdstateshm--64-byte-mzds-atomic-seqlock--50-ns) |
| **Ignition & clean shutdown** | Bidirectional | **Verified on car** | Track accessory power, engine-run, and shutdown states without false drops during engine cranking, get warned to save before USB power cuts on key-off, or hold power up to 50 seconds after parking. | [PROTOCOL_V1 §3 & §6.2 (0x0006, 0x0008)](PROTOCOL_V1.md#3-hard-timing-ceilings--safe-by-default-fmvss-111-model) |
| **Watchdog & boot health** | Bidirectional | **Verified on car** | By default, the system daemon keeps the dashboard's hardware watchdog fed automatically so the car never randomly resets your OS, and records when your OS finishes booting cleanly. Power users who disable the daemon can feed it directly. | [PROTOCOL_V1 §3 & §6.3 (0x0161, 0x0163)](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |
| **Startup capability discovery** | Bidirectional | **Verified on car** | On startup, your OS learns exactly what the car supports—screen size, region, Bose amp, verified controls, and storage limit—and reads live car state with practically zero delay. | [PROTOCOL_V1 §4 & §6.1](PROTOCOL_V1.md#61-frame-header-mzdhalhdr--struct-mzd_hal_hdr-16-b-le--tlv-framing) |
| **Crash-safe user settings** | Bidirectional | **Verified on car** | Save small preferences like themes and radio presets into a dedicated folder that survives sudden key-offs cleanly. Keep bulky logs, maps, and caches on a removable SD card or USB drive to protect internal flash. | [PROTOCOL_V1 §9](PROTOCOL_V1.md#9-guest-storage-varlibmzdguestid--migration-map) |
| **Safe Stock revert & USB OS install** | Bidirectional | Verified on bench | Reboot back to Stock Mazda Connect, try or install a verified OS bundle from a USB drive, or uninstall back to factory—automatically gated so it only runs when parked, powered, and backed up. | [PROTOCOL_V1 §6.9 & §6.3 (0x0165..69)](PROTOCOL_V1.md#69-usb-os-bundle-prompt--boot-ui) |
| **Drive flight recorder** | Bidirectional | Verified on bench | Capture compact drive diagnostics and hardware logs onto a plain FAT32 USB stick so you can debug issues after a drive without cables or laptops in the car. | [PROTOCOL_V1 §6.2 (0x0013) & §6.3 (0x0168)](PROTOCOL_V1.md#62-events-mzdd--guest-0x00010x0025--0x00ff) |
| **Door-unlock pre-wake** | Car → OS (event) | Simulator only | Wake the OS silently in the background when you open the doors so it's ready the instant you start the car. Stealth pre-wake is detected via hardware accessory sense at boot; dedicated event semantics remain simulator-only pending full lifecycle validation. | [Issue #10](https://github.com/aeharding/mzd-kit/issues/10) |
| **Simulator test triggers** | OS → Car (write) | Simulator only | Script fake Reverse shifts, knob twists, low-battery events, and radio stations inside the laptop simulator for automated testing. Permanently disabled on real cars. | [PROTOCOL_V1 §6.3 (0x0F00)](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |

### 06. Wireless & CarPlay

Hardware video acceleration, optional open-source Wireless CarPlay, and Wi-Fi / Bluetooth harmony.

| Capability | Direction | Status | Plain-English Summary | Wire details |
| --- | --- | --- | --- | --- |
| **Hardware H.264 video decode** | Bidirectional | **Verified on car** | Decode 60 fps H.264 video streams (like Wireless CarPlay) directly in dedicated hardware so the CPU stays cool and your interface stays silky smooth. | [PROTOCOL_V1 §7.1 & §7.3](PROTOCOL_V1.md#7-zero-copy-media-endpoints-camerasock-camerashm-videosock-vpu-streamsock) |
| **Wireless CarPlay receiver** | Bidirectional | **Verified on car** | Add open-source Wireless CarPlay as an optional plug-in layer alongside your OS—with touch, Commander knob, night mode, phone calls, and audio routing. | [PROTOCOL_V1 §8](PROTOCOL_V1.md#8-optional-external-carplay-sidecar-runcprxd--quarantined-outside-mzd-kit) |
| **Wi-Fi & Bluetooth harmony** | Bidirectional | Verified on bench | Coordinates the shared Wi-Fi and Bluetooth antenna chip automatically so pairing a new phone never fights with active Wi-Fi streaming. | [PROTOCOL_V1 §6.3 (0x0157) & §8](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |
| **Bluetooth phone pairing** | Bidirectional | Simulator only | Open pairing windows, confirm 6-digit passkeys, and switch or forget paired phones. Works in the simulator today; live car Bluetooth adapter wiring is still in progress. | [PROTOCOL_V1 §6.2 (0x000C..0E) & §6.3 (0x0150..56)](PROTOCOL_V1.md#63-commands-guest--mzdd-0x01000x0170--0x0f00) |
<!-- generated:capabilities-catalog:end -->

---

## What's Not Possible (Yet)

Some signals exist in Stock Mazda Connect firmware but haven't been decoded and verified on real hardware yet; other operations are permanently blocked by Gen-1 hardware limits or zero-brick invariants.

> **Also not yet car-verified (`Simulator only` above):** Steering wheel angle (`steering_deg_x10` — unpopulated on Gen-1 VIP `0x0119`), FM/AM RDS tuner status (`EvtTuner`), GNSS/clock observations (`EvtGnssFix`/`EvtTimeObservation`), i-ELOOP/i-stop/maintenance (`EvtEnergyEconomy`/`EvtMaintenance`/`CmdMaintenanceAction`), BCM vehicle customization settings (`key_id 1..=31`), Active Driving Display (ADD) HUD, live BlueZ D-Bus pairing, and door-unlock pre-wake (`#10`) have wire schemas in `PROTOCOL_V1` and work in `mzd-vm`, but are not yet verified end-to-end on real Mazda hardware.

<!-- generated:capabilities-gaps:start -->
### Known in Stock Mazda Connect, Not Yet Decoded

| Capability | Direction | Notes | Tracking |
| --- | --- | --- | --- |
| Forward laser range & niche frames | Car → OS (read) | Short-range forward city-safety laser target distance and closing rate, plus niche diagnostic and regional bus frames, are wire-documented in the atlas and queued for future IPC promotion. | [Issue #8](https://github.com/aeharding/mzd-kit/issues/8) |

### Not Possible / Hardware-Limited on Gen-1

| Limitation | Notes | Reference |
| --- | --- | --- |
| Heavy desktop compositing | Direct 60 fps apps run fast with plenty of headroom, but heavy multi-pass full-screen blur or a double-compositing desktop server will strain the 2012-era graphics chip. An opt-in direct-scanout Wayland shim is planned for Phase 4. | [HARDWARE_GUIDANCE §3](HARDWARE_GUIDANCE.md#3-enclosed-dashboard-thermal-cpu--1-gib-ram-discipline) |
| Protected factory flash | The factory bootloader, hardware security fuses, and stock Mazda data partitions are permanently locked read-only at the boot and kernel boundary so your car stays unbrickable—while giving you full Linux root freedom everywhere above it. | [AGENTS.md §1](../AGENTS.md#1-zero-brick-hardware-invariants-non-negotiable) |
<!-- generated:capabilities-gaps:end -->

---

## Footguns & Stock Quirks Worth Knowing First

A short index of sharp edges handled by `mzdd` (or owned by your Guest OS) — see [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) for full details:

- **`/dev/dri/card0` is not the LVDS display:** `etnaviv` probes `card0` (0 connectors) before `imx-drm` claims `card1`. Always open `$MZD_DRM_DEVICE` or use [`mzd-display`](../sdk/crates/mzd-display/README.md).
- **Reverse takeover is on by default, explicit opt-out:** Blank Guests (`CAP_REVERSE_RENDER = 0`) get automatic `mzdd` Reverse failover (`150 ms` cooperative DRM yield). Opting into `CAP_REVERSE_RENDER = 1` trusts your live Guest with direct Reverse camera rendering (zero live watchdog/SIGKILL policing; `mzdd` still arms `0 ms` DRM failover if your Guest crashes or disconnects).
- **`~410 ms` ACC-OFF USB power cut & `~60 s` post-CAN-sleep VIP cut (`50 s` `mzdd` hold cap):** Flush `$MZD_GUEST_DIR` and reply `CmdPowerdownReady` within `250 ms` of `EvtShutdownRequested`; `CmdPowerHold` is capped at `<= 50 s` (`53 s` software safety ceiling inside VIP's `~60 s` post-CAN-sleep / `~63.8 s` post-ACC-OFF hardware cut).
- **Amp boot storms & stream-switch echoes:** Mazda's Bose/TAU amp emits `~500 ms` `0x019b` boot bursts and echoes; hardware volume/mute controls are normalized below the API into `state.shm` + `EvtAudio` + `EvtVolumeUi` (check `user_initiated == true` before popping up a volume overlay).
- **Unreliable / unemitted Gen-1 signals:** Steering wheel angle (`0x0119` bit 0) is never emitted by Gen-1 VIP, and manual-transmission trims omit AT PRNDL lever detents; keep `ign_run` separate from `acc_on` and check `EvtHello` verified masks (`verified_eq_mask`, `verified_bcm_mask`, `hud_support`).
- **`1970-01-01` cold-boot clock:** Without GPS/RTC sync, TLS handshakes fail until `CLOCK_REALTIME` is set — all `mzd-kit` safety timers stay strictly monotonic (`CLOCK_MONOTONIC`).

---

## Backing Verification Evidence

<details>
<summary>Inspect every trace replay, unit test, and driver receipt verified by <code>cargo xtask docs --check</code></summary>

<!-- generated:capabilities-evidence:start -->
| Capability | Status | Backing Evidence (`cargo xtask docs --check` verified) | Conformance Suite (`mzd-conformance`) |
| --- | --- | --- | --- |
| Full-screen 60 fps display | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | — |
| Day & night brightness | **Verified on car** | [`mzdd/crates/mzdd-core/src/backlight.rs`](../mzdd/crates/mzdd-core/src/backlight.rs) (`fn stock_74_00_324a_curves_map_normalized_percent_verbatim`) | [`scenario_display_brightness_steps_night_trim_auto_mode_and_unbounded_timeout`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Automatic backup camera | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | [`scenario_reverse_drm_handover_default_guest_cooperative_yield_and_150ms_timeout`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Multi-touch screen | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/lvds_uart.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/lvds_uart.rs) (`fn touch_frame_decodes_zero_alloc_batch`) | — |
| Commander knob & buttons | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn vip_frame_codec_command_encoder_and_switch_map`) | — |
| Volume & steering buttons | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_cold_boot_handshake_acc_only_0x00e2_and_bose_0x019b_boot_burst_deglitching`) | [`scenario_volume_up_3_via_knob_updates_shm_and_volume_ui_without_raw_input`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Bootloader menu & Stock recovery | Verified on bench | [`mzdd/crates/mzdd-core/src/power.rs`](../mzdd/crates/mzdd-core/src/power.rs) (`fn interlocks_and_early_boot_back_and_camera_power_policy`) | — |
| Volume & music-only mute | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | [`scenario_swc_volume_and_music_only_mute_preserve_nav_latch_without_raw_input`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Nav, voice & call audio | **Verified on car** | [`mzdd/crates/mzdd-core/src/audio.rs`](../mzdd/crates/mzdd-core/src/audio.rs) (`fn audio_controller_enforces_bose_eq_music_mute_and_mic_bias`) | — |
| Bose & tone equalizer | **Verified on car** | [`mzdd/crates/mzdd-core/src/audio.rs`](../mzdd/crates/mzdd-core/src/audio.rs) (`fn audio_controller_enforces_bose_eq_music_mute_and_mic_bias`) | [`scenario_audio_eq_canonical_ranges_bose_gating_and_reverse_inhibit`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| FM & AM radio tuning | Verified on bench | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn vip_frame_codec_command_encoder_and_switch_map`) | [`scenario_tuner_na_bounds_and_seek`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Reverse gear detection | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | [`scenario_reverse_drm_opt_out_zero_interference_across_crash_and_re_enable`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Live backup camera feed | **Verified on car** | [`bsp/daemons/mzd-cam/test_cam_dmabuf_ipc.c`](../bsp/daemons/mzd-cam/test_cam_dmabuf_ipc.c) (`test_six_buffer_vdic_60p_vsync_headroom`) | — |
| Camera test pattern | Verified on bench | [`mzdd/crates/mzdd-core/src/engine.rs`](../mzdd/crates/mzdd-core/src/engine.rs) (`HalCommand::CameraTestPattern`) | — |
| Vehicle speed | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn vip_0x0100_wheel_speed_decodes_real_car_standstill_moving_and_rejects_sna`) | — |
| Headlights & dash dimmer | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn vip_0x0118_hec_illumination_never_emits_reverse_and_decodes_parking_brake_and_dimmer`) | — |
| Gear & parking brake | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn vip_0x011a_trans_gear_decodes_at_lever_and_combined_pid_mask`) | — |
| Engine RPM, coolant, fuel & odometer | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn decode_real_car_tier1_powertrain_telemetry_frames`) | [`scenario_powertrain_telemetry_merge_replay_and_steering_angle`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| 12 V battery health | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | — |
| Ignition & clean shutdown | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | [`scenario_acc_off_shutdown_request_powerdown_ready_and_reverse_power_inhibit`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Watchdog & boot health | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | — |
| Wi-Fi & Bluetooth harmony | Verified on bench | [`mzdd/crates/mzd-hal-mazda-gen1/src/linux_hw.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/linux_hw.rs) (`pub fn write_wl12xx_bt_coex`) | [`scenario_bluetooth_pairing_coex_override_and_unicast_flight_recorder`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Hardware H.264 video decode | **Verified on car** | [`sdk/crates/mzd-dmabuf-egl/src/lib.rs`](../sdk/crates/mzd-dmabuf-egl/src/lib.rs) (`fn e2e_stream_connects_registers_presents_releases_and_restarts_cleanly`) | — |
| Wireless CarPlay receiver | **Verified on car** | [`bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh`](../bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh) (`CPRX_RUN_DIR`) | — |
| Startup capability discovery | **Verified on car** | [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs) (`fn replay_sanitized_mazda3_gen1_golden_silicon_trace`) | [`scenario_connect_burst_hello_capabilities_and_unknown_opcode`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Crash-safe user settings | **Verified on car** | [`bsp/daemons/mzd-persist/tests/persistence_tests.rs`](../bsp/daemons/mzd-persist/tests/persistence_tests.rs) (`fn atomic_bluez_and_carplay_vaults_sync_dedup_preserve_0600_and_recover_from_backup`) | — |
| Safe Stock revert & USB OS install | Verified on bench | [`boot/crates/mzd-option-a2-ffx00/tests/option_a2_tests.rs`](../boot/crates/mzd-option-a2-ffx00/tests/option_a2_tests.rs) (`fn phase2b_pid1_flash_helper_uninstall_and_backup_stock_round_trip`) | [`scenario_usb_bundle_default_non_lethal_yield_cooperative_prompt_and_preemption`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
| Drive flight recorder | Verified on bench | [`mzdd/crates/mzdd-core/src/flight.rs`](../mzdd/crates/mzdd-core/src/flight.rs) (`fn flight_recorder_enforces_64k_cap_and_chunks_cleanly`) | [`scenario_bluetooth_pairing_coex_override_and_unicast_flight_recorder`](../sdk/crates/mzd-conformance/tests/contract_conformance.rs) |
<!-- generated:capabilities-evidence:end -->

</details>

---

## Related References

- [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) — Single entry point for building, simulating (`mzd-vm`), checking (`mzd-check`), and packing (`mzd-pack`) a custom Mazda OS
- [`docs/PROTOCOL_V1.md`](PROTOCOL_V1.md) & [`sdk/include/mzd.h`](../sdk/include/mzd.h) — Exact zero-JSON binary C-ABI + TLV wire specification
- [`docs/VIP_SPI_MAP.md`](VIP_SPI_MAP.md) — Complete Renesas VIP SPI wire reference (`0x0002..=0x0245`, `310` cataloged MsgIDs)
- [`docs/BOARD_BUS_MAP.md`](BOARD_BUS_MAP.md) — Physical UART1 (Display MCU), UART3 (GNSS Teseo II vs WCP u-blox), UART5, Audio SSI/I2C, USB FlexConnect & GPIO map
- [`docs/UART5_SDLP_RDS.md`](UART5_SDLP_RDS.md) — TAU RS-485 (`SDLP`) & IEC 62106 FM RDS/RBDS architecture
- [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) — Soldered eMMC stewardship, `1970-01-01` TLS trap, thermal/RAM discipline, and safety opt-outs
- [`docs/mazda-ux-invariants.md`](mazda-ux-invariants.md) — Hardware-verified Commander, Bose/TAU, ISO 15008 legibility, and GC2000 UX laws
- [`docs/NORTH_STAR.md`](NORTH_STAR.md) — Mission, three-repo architecture, and the 7 Design Principles
