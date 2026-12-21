# Direct Hardware via `libmzd` (Model B — Running Without `mzdd`)

> **TL;DR:** Most Guest OSes should keep `mzdd` enabled (**Model A**) and talk to `/run/mzd/*` ([`PROTOCOL_V1.md`](PROTOCOL_V1.md)). If you are a power user who wants **zero daemon hop** and direct ownership of Mazda Connect Gen-1 silicon in your own Rust process (**Model B**), disable `mzdd` cleanly and link `mzd-hal-mazda-gen1` directly — while keeping `mzd-kit`'s unbrickable boot/USB boundary, UART2 recovery shell, and Stock escape intact.

A complete, compiler-checked standalone example lives at [`mzdd/crates/mzd-hal-mazda-gen1/examples/libmzd_direct.rs`](../mzdd/crates/mzd-hal-mazda-gen1/examples/libmzd_direct.rs).

---

## 1. Choosing Model A (`mzdd`) vs Model B (`libmzd` Direct)

| Aspect | Model A — Default Optional `mzdd` | Model B — Direct `libmzd` (`mzdd` disabled) |
|---|---|---|
| **Interface** | `/run/mzd/{state.shm,input.sock,hal.sock}` (`PROTOCOL_V1`, C/C++/Rust/any language) | Direct Rust crate linkage: `mzd-hal-mazda-gen1` (re-exports `core` + `protocol`) |
| **Hardware Watchdog (`DO_WDI`) & VIP Keepalive** | Owned automatically by `mzdd` | Owned directly by your process (`WdiKicker` + `VipSpiFramer`) |
| **Reverse Camera & DRM Handover** | Safe-by-default automatic DRM failover (or true zero-interference opt-out via `CAP_REVERSE_RENDER = 1`) | Fully owned by your process (`LinuxReverseGpio` + `DualSourceReverse` + your DRM/V4L2 stack) |
| **Boot / Recovery Safety** | Full unbrickable boot boundary (`Hold Back while booting`, UART2 shell, Stock revert) | Identical unbrickable boot boundary — `/init` still owns early boot & recovery |
| **Best For** | Custom HMIs, multi-process OSes, C/C++/Qt/SDL/Python stacks, fastest time to working car UI | Monolithic Rust OSes, experimental bus research, custom real-time loops with zero IPC hop |

---

## 2. Disabling `mzdd` Cleanly

Never delete `/bin/mzdd` or hack `/init`. Use the supported disable hooks:

1. **Package-time disable (`mzd-guest.toml`):**
   ```toml
   [runtime]
   mzdd = false
   ```
   `mzd-pack` writes the protected regular marker `/etc/mzd/mzdd-disabled` into your guest overlay CPIO. At boot, `/init` skips launching `/bin/mzdd` and runs your guest entrypoint directly as full Linux `root`.

2. **Boot-time kernel command-line override (no repack needed):**
   - `mzd.mzdd=0` — disable `mzdd` for this boot even if the guest image normally enables it.
   - `mzd.mzdd=1` — force `mzdd` back on even if `/etc/mzd/mzdd-disabled` is present.

---

## 3. Single-Writer Hardware Ownership Contract

> **CRITICAL:** Never run `mzdd` and a direct `libmzd` consumer at the same time on the same CMU. Every bus below has a single hardware FIFO/IRQ/register state and must have **one** writer.

| Hardware Resource | Mazda Gen-1 Device / Pin | Model B Owner Responsibility |
|---|---|---|
| **Renesas VIP MCU SPI** | `/dev/spidev1.0` (4 MHz Mode 3) + `GPIO42` (`IRQ`) | Run the 6-frame cold-boot handshake (`startup_handshake_messages()`), service 20-byte `VipSpiFramer` ACK/NACK transfers per `GPIO42` edge, and transmit `0x0030` heartbeats every `900 ms`. |
| **Hardware Watchdog (`DO_WDI`)** | `GPIO84` (`300 µs` high pulse every `<= 400 ms`) | Run `WdiKicker::open()` and call `kick_if_due()` on a reliable `<= 400 ms` loop. Missing `DO_WDI` triggers a hard CMU power-cycle reset. |
| **Reverse Interlock** | `GPIO43` (`DI_VIP_SHIFTR`) + VIP `0x00C0[3]` | Poll `LinuxReverseGpio` (`5 ms`) and fuse with debounced VIP `0x00C0[3]` via `DualSourceReverse`. **Never** feed CAN `0x0118[1]` into `ReverseRaw` (it leads `0x00C0[3]` by ~430 ms and pulses on P↔D sweeps). |
| **7" LVDS Display MCU** | `/dev/ttymxc0` (`230400 8E1`) | Send the 4-frame cold-wake sequence (`send_cold_wake()`) **after** your initial KMS `drmModeSetCrtc` establishes LVDS pixel-clock lock, apply brightness PWM (`0..=10000` via `set_brightness()`), and poll 100 Hz multi-touch (`poll_touch_frame()`). |
| **UART5 RS-485 Tuner Data** | `/dev/ttymxc4` (`500000 8N1`, RX-only) + `GPIO102` (`LOW`) | Open via `Rs485RdsPort::open_default()` and stream bytes into `SdlpDecoder` (literal `0x7D` escaping, CRC-16/KERMIT). |
| **Audio Codec (ALSA Card 0)** | TI `TLV320AIC310x` (`hw:0`) + Bose TAU VIP `0x0187`/`0x0189`/`0x01B4` | Use `AsyncAlsaWorker` alongside `AudioController` (`mzdd-core`) so hardware mute/volume and Bose `0..=63` vs Standard `0..=100` curves stay synchronized. |
| **DRM / KMS Display** | `$MZD_DRM_DEVICE` (never hardcode `/dev/dri/card0`!) | Probe for a connector-bearing KMS card (`imx-drm` is `card1` when `etnaviv` probes `card0`). |
| **`MZB1 v2` Health Settlement** | `/run/mzd/healthy` (`status=healthy\n`) | Atomically write `/run/mzd/healthy` once your process owns `DO_WDI` and is healthy so `/init` stops its early boot kicker and settles the `MZB1 v2` trial into zero-write steady state (`mzb_w = 0`). |

---

## 4. Linking `libmzd` (`mzd-hal-mazda-gen1`)

`mzd-hal-mazda-gen1` is strictly **`libc`-only with zero `serde` / `tokio` / X11** dependencies and re-exports the entire Layer-1 Rust stack through a single crate entry point:

```toml
[dependencies]
mzd-hal-mazda-gen1 = { path = "../mzd-kit/mzdd/crates/mzd-hal-mazda-gen1" }
```

| Module Path | Contents | Portability |
|---|---|---|
| `mzd_hal_mazda_gen1::vip` | 20-byte VIP SPI codec, `VipSpiFramer`, `VipLinkState`, `encode_hw_command`, ATOD battery calibration, Tier-1 decoders (`0x0100`, `0x0107`, `0x0118`, `0x0119`, `0x011A`, `0x011B`, `0x0123`, `0x015B`), and `linux::{VipSpiBus, WdiKicker}` | Codec portable; `vip::linux` is Linux-only |
| `mzd_hal_mazda_gen1::lvds_uart` | 11-byte LVDS PWM encoder, 4-slot zero-alloc touch decoder, and `linux::LvdsUart` | Codec portable; `lvds_uart::linux` is Linux-only |
| `mzd_hal_mazda_gen1::sdlp` | `#![forbid(unsafe_code)]` UART5 SDLP (`0x7E`/`0x7D`, CRC-16/KERMIT) & RDS-TMC / HD Radio / VICS / DSQM payload decoders | Portable (macOS + Linux) |
| `mzd_hal_mazda_gen1::linux_hw` | `LinuxReverseGpio` (`pread` `GPIO43`), `AsyncAlsaWorker`, `Rs485RdsPort`, `write_wl12xx_bt_coex`, read-only `read_rtc_observation` | Linux-only (`#[cfg(target_os = "linux")]`) |
| `mzd_hal_mazda_gen1::vip_capture` & `vip_catalog` | Bounded zero-`serde` JSONL VIP frame capture (`<= 64 MiB`, `O_NOFOLLOW`) and 310-entry sorted MsgID reference catalog | Portable |
| `mzd_hal_mazda_gen1::core` | Re-export of board-agnostic `mzdd-core` (`MzdCoreEngine`, `DualSourceReverse`, `AudioController`, `BacklightController`, `PowerSupervisor`, `TunerController`, `RdsDecoder`, `TimeSourceRegistry`) | Portable |
| `mzd_hal_mazda_gen1::protocol` | Re-export of `mzd-protocol` (`HalEvent`, `PowertrainTelemetry`, `MzdInputEvent`, `StateSnapshot`, C-ABI constants & timing ceilings) | Portable |

> **Architectural Decoupling (Safety Gate `[12/20]`):** `mzdd-core`, `mzd-vm`, and all `sdk/*` crates never depend on `mzd-hal-mazda-gen1`. Dependency arrows strictly point `mzd-hal-mazda-gen1 -> mzdd-core -> mzd-protocol`.

---

## 5. End-to-End Lifecycle & Safety Recipe

See [`mzdd/crates/mzd-hal-mazda-gen1/examples/libmzd_direct.rs`](../mzdd/crates/mzd-hal-mazda-gen1/examples/libmzd_direct.rs) for the full compilable implementation of every step below:

1. **Open `WdiKicker` (`GPIO84`) first:** Kick immediately and on every `<= 400 ms` loop iteration using monotonic elapsed time (`Instant::elapsed()`, never wall clock or `Instant::now() -`).
2. **Start VIP SPI (`VipSpiBus` + `VipSpiFramer`):** Call `framer.enqueue_startup_handshake()` to transmit the exact 6-frame Mazda Gen-1 cold-boot / hot-kexec sequence (`0x0030`, `0x0043 "1"`, `0x0050 "1"`, `0x0051 "0"`, `0x0002`, `0x0160`), then queue `0x0030` every `900 ms` and `0x0080 [0x03]` ATOD battery polls every `5 s` once `framer.is_link_ready()`.
3. **Wire `VipLinkState` → `MzdCoreEngine` → `encode_hw_command`:** Pass every decoded `VipFrame::Data(msg)` through `vip_link.handle_rx(msg, now_ms)` into `engine.on_bus_events(&bus_events, now_ms)`, enqueueing both `vip_link.next_tx_frame()` replies (`0x0160`, `0x004a`, `0x0030`) and `step.bus_tx` commands (`encode_hw_command(cmd)`) back onto `VipSpiFramer`.
4. **Fuse Reverse & drive LVDS backlight/touch:** Poll `LinuxReverseGpio` (`GPIO43`) into `engine.on_gpio43_edge(engaged, now_ms)`, wake `/dev/ttymxc0` with `send_cold_wake()` **after** your initial DRM/KMS `drmModeSetCrtc` locks the LVDS pixel clock (cold-boot Display MCU ignores wake/PWM frames sent before pixel clock lock), apply `step.desired_pwm` via `set_brightness()`, and feed `poll_touch_frame()` batches into `engine.process_input()` (applying the resulting `EngineStepOutput` so touch wakes a blanked display).
5. **Settle `/run/mzd/healthy`:** Once your process owns `DO_WDI` and your main loop is live, atomically write `status=healthy\n` via temp-file + `rename` (rejecting symlinks) to `/run/mzd/healthy`. `/init` stops its temporary early watchdog kicker and settles `MZB1 v2` on `mmcblk0boot1` into zero-write steady state.
6. **Handle `ACC_OFF` cleanly:** Drain `HalEvent::ShutdownRequested` from **both** `engine.tick(now_ms)` (where `PowerSupervisor` emits it after the 6-second crank-sag debounce or 30 s prewake timeout) and `engine.on_bus_events(...)`. Flush your persistent data inside the **250 ms** budget (before the ~410 ms switched USB power cut), then enqueue `VipMessage::ascii_bool(MSG_MAP_POWERDOWN_READY, true)` (`0x0051 "1"`). Remember the Renesas VIP MCU hard-cuts PMIC rails `~60 s` after Public CAN sleep (`~63.8 s` post-ACC-OFF) even while `MSG_POWER_HOLD` (`0x0043 "1"`) is asserted (`mzdd` enforces a conservative `<= 50 s` hold cap / `53 s` safety ceiling).

---

## 6. Building & Running the Example

Run the portable deterministic self-test directly on macOS or Linux (zero CMU hardware required):

```bash
cargo run -p mzd-hal-mazda-gen1 --example libmzd_direct
```

Cross-compile the exact same binary for Mazda Connect Gen-1 (`i.MX6Q` ARMv7 hard-float):

```bash
cargo build -p mzd-hal-mazda-gen1 --example libmzd_direct \
  --target armv7-unknown-linux-gnueabihf --release
```

On a Mazda Gen-1 CMU booted with `mzd.mzdd=0` (or `[runtime] mzdd = false`), run the live hardware loop with `--live`:

```sh
./libmzd_direct --live
```

---

## See Also

- [`PROTOCOL_V1.md`](PROTOCOL_V1.md) (§11: Disabling `mzdd` & Direct Hardware via `libmzd`)
- [`VIP_SPI_MAP.md`](VIP_SPI_MAP.md) (complete 310-entry Mazda Connect Gen-1 VIP SPI reference map) and [`BOARD_BUS_MAP.md`](BOARD_BUS_MAP.md) (physical UART/I2C/Audio/USB/GPIO bus map)
- [`UART5_SDLP_RDS.md`](UART5_SDLP_RDS.md) (UART5 RS-485 `jciTds` SDLP wire framing & RDS-TMC)
- [`HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) (Mazda Connect Gen-1 hardware quirk & safety catalog)
