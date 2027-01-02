# `mzd-kit` Runtime Contract (`PROTOCOL_V1.md`)

**License:** `GPL-3.0-or-later` · **ABI Version:** `v1` · **Platform:** Mazda Connect Gen-1 (`i.MX6` / Vivante GC2000 / `800×480 @ 60 Hz`)

`mzd-kit` encapsulates Mazda Connect Gen-1's hardware quirks (Renesas VIP SPI, Stock `74.00.324A` LVDS PWM curves (`100..=9800` Day / `10..=1500` Night / Reverse floors), Bose vs. non-Bose TAU routing, `0x004b` camera keep-warm, `MSG_MIC_PWR_EN` mic bias, GPIO43/VIP Reverse fusion, 400 ms `DO_WDI` watchdog, ADV7182/IPU2 mem2mem VDIC progressive capture, CODA960 H.264 decode, MFi 2.0C, WL1285Q single-writer coex, and Mazda's 410 ms ACC-OFF power-cut window) behind a **pure binary C-ABI + Netlink-style TLV** `/run/mzd/` interface.

> **Looking for a plain-English overview of what your OS and your Mazda can exchange?** Start with the human-scannable [**Capability Catalog (`docs/CAPABILITIES.md`)**](CAPABILITIES.md). For exact compiler-synced Rust signatures, helpers, and cookbook patterns (`mzd-protocol`, `mzd-display`, `mzd-dmabuf-egl`), see [**Rust SDK Reference (`docs/RUST_SDK.md`)**](RUST_SDK.md).
>
> **Zero JSON, zero `serde`, zero external crates beyond `libc`:** every `/run/mzd/` endpoint uses identical little-endian C-ABI structs shared 1:1 between [`sdk/include/mzd.h`](../sdk/include/mzd.h) (C11/C++17) and [`sdk/crates/mzd-protocol`](../sdk/crates/mzd-protocol) (Rust). Tables marked `<!-- generated:... -->` are generated from `mzd-protocol::catalog` and drift-checked by `cargo xtask docs --check`.

---

## 1. What Lives in `/run/mzd/` (Daemon-Bound Convention, Not a Sandbox)

When the default optional `mzdd` daemon is enabled, Layer-1 daemons bind every `/run/mzd/` endpoint by convention (Wayland/PipeWire model) so Guests only `connect()` / `mmap(RO)` (enabling zero Guest socket boilerplate, multi-Guest switching, and seamless restarts without losing CODA960 pre-warm, ADV7182 lock, or `DO_WDI`. There is **no Guest sandbox** and no `[permissions]` wall) Guests run with full Linux root freedom above the unbrickable boot/USB boundary (power users may also disable `mzdd` entirely and drive hardware directly via `libmzd`, see §11).

| Path | Owner (L1) | Transport & Wire Format | Rate / Latency | Purpose |
|---|---|---|---|---|
| `/run/mzd/state.shm` | `mzdd` | `mmap` `RO` (64 B `MZDS` seqlock) | 60 Hz (`< 50 ns`) | Zero-syscall live vehicle snapshot for render loops |
| `/run/mzd/input.sock` | `mzdd` | `AF_UNIX` `SOCK_SEQPACKET` (16 B C-ABI) | 100 Hz (`< 5 µs`) | Binary 100 Hz LVDS touch, Commander dial, & non-volume buttons (volume/mute consumed in L1) |
| `/run/mzd/hal.sock` | `mzdd` | `AF_UNIX` `SOCK_SEQPACKET` (16 B hdr + LE + TLV) | `~0–5 msgs/s` | Binary control, capabilities, RDS, HUD, BT, coex, DRM yield, flight log, & `Ack` |
| `/run/mzd/camera.sock` | `mzd-cam` | `AF_UNIX` `SOCK_SEQPACKET` + `SCM_RIGHTS` | ~30p (0% CPU) | Zero-copy `RG16` (`800×480`) progressive rear camera DMABUF frames (4 slots) |
| `/run/mzd/camera.shm` | `mzd-cam` | `mmap` `RO` (`1,388,544 B` `GLPR` RGB565 ring) | ~30p | Crash-failover 2-slot ping-pong RGB565 backing buffer for `mzdd` DRM takeover |
| `/run/mzd/video.sock` | `mzd-vpu` | `AF_UNIX` `SOCK_SEQPACKET` + `SCM_RIGHTS` | 60 fps (0% CPU) | Zero-copy CODA960 `NV12`/`YU12` (`800×480`) decoded video DMABUF frames |
| `/run/mzd/vpu-stream.sock` | `mzd-vpu` | `AF_UNIX` `SOCK_STREAM` | 60 fps | Raw `[u32 LE len][H.264 Annex-B]` producer ingress (e.g. `cprxd` → `mzd-vpu`) |
| `/run/mzd/healthy` | `mzdd` | Sentinel file | Once at boot | Written by `mzdd` upon `CmdGuestReady` (stops early `DO_WDI` kicker & settles `MZB1 v2` trial) |

**Optional external CarPlay sidecar (strictly outside `/run/mzd/`):** `OpenMZD/cprxd` is quarantined in `/run/cprxd/` (`0750`), where `cprxd` binds `/run/cprxd/control.sock` and `/run/cprxd/hid.sock` (`0660`, see §8). Core `mzd-kit` has zero JSON and zero `cprxd` coupling.

**macOS dev/sim parity (`mzd-vm`):** `mzd-vm` is the single unified virtual CMU simulator, running the exact production `mzdd-core::MzdCoreEngine` and `MzdRuntimeServer` state machines directly (verified against trace-driven raw VIP/GPIO `mzdd-core` by `mzd-conformance`). Where Darwin lacks `AF_UNIX` `SOCK_SEQPACKET`, `mzd-protocol` transparently carries the exact same 16-byte `input.sock` records and `[MzdHalHdr(16) || payload]` `hal.sock` frames over `AF_UNIX` `SOCK_STREAM`.

**Environment exported to every Guest:** `MZD_DRM_DEVICE` (discovered `imx-drm` KMS node; **never** hardcode `/dev/dri/card0`), `MZD_RUN_DIR` (default `/run/mzd`, overridden by `mzd-vm`), `MZD_GUEST_ID`, and `MZD_GUEST_DIR` (default `/var/lib/mzd/guest/$MZD_GUEST_ID`). Inside `mzd-vm` only (never on car hardware), `MZD_SIM_DISPLAY_SHM` is also exported (see §7.4).

---

## 2. 10-Second Quickstart

> Full compiler-synced Rust API signatures (`HalClient`, `InputClient`, `StateShmReader`, `CooperativeDrmYield`, `EnergyEconomyEvent`, `MaintenanceEvent`, `VehicleSettingKey`, etc.): [`docs/RUST_SDK.md`](RUST_SDK.md).

```sh
mzdctl status
mzdctl watch
mzdctl set-volume 24
mzdctl set-brightness 70
mzdctl set-night-mode night
```

```rust
use mzd_protocol::{HalClient, HalCommand, InputClient, StateShmReader};

let shm = StateShmReader::open_default()?;        // < 50 ns zero-syscall 60 Hz read
let mut input = InputClient::connect_default()?;  // < 5 us 16-byte binary touch/dial/buttons
let mut hal = HalClient::connect_default()?;      // 16-byte binary C-ABI + TLV control
let live = shm.read();
if let Some(ev) = input.try_recv()? { /* 16-byte MzdInputEvent */ }
hal.send_cmd(1, true, HalCommand::SetBrightness { percent: 70 })?;
```

```c
#include "mzd.h"
struct mzd_state_shm snap;
if (mzd_state_shm_read(shm, &snap) && (snap.flags & MZD_FLAG_REVERSE_ACTIVE)) { /* FMVSS 111 */ }
```

---

## 3. Hard Timing Ceilings & Safe-by-Default FMVSS 111 Model

All Layer-1 safety timers use **`CLOCK_MONOTONIC`** exclusively, never wall-clock `CLOCK_REALTIME`. When default optional `mzdd` is enabled, safety defaults are active on every boot (`CmdGuestReady { caps: 0 }`) and overridable on purpose via explicit opt-out (`CAP_REVERSE_RENDER = 1` gives true zero DRM interference even across Guest crashes) or by disabling `mzdd` entirely (see §11).

| Constant | Value | Hardware / Safety Origin |
|---|---:|---|
| `mzdd` early socket ready | **`< 20 ms`** | Sync `GPIO43`+`GPIO106` read (`~0.5 ms`) → `state.shm` → bind `input.sock` + `hal.sock` before VIP/LVDS settle (`boot_phase=0→1→2`) |
| `DO_WDI` hardware watchdog | **`400 ms`** | `mzdd` owns `DO_WDI` + VIP `0x0030` keepalive when enabled (user OS owns both if `mzdd` is disabled) |
| Cooperative DRM yield (`CAP_REVERSE_RENDER=0`) | **`<= 150 ms`** | Default safe mode: on Gear-R, `mzdd` sends `EvtYieldDrmMaster(deadline_ms=150)`; Guest drops DRM master & replies `CmdDrmYielded` (`SO_PEERCRED` verified); `mzdd` renders `camera.shm` directly without killing Guest (evicts only if Guest hangs past `150 ms`) |
| Zero-interference opt-out (`CAP_REVERSE_RENDER=1`) | **True zero interference** | Guest explicitly owns Reverse camera rendering with **zero DRM interference even if the Guest crashes or disconnects** (never emits `EvtYieldDrmMaster`, never evicts Guest, never arms `DRM_FAILOVER=1`); `mzdd` still delivers `REVERSE_ACTIVE`, `EvtReverse`, `0x004b` camera keep-warm, and `camera.sock` DMABUFs. Only explicit `CmdGuestReady { caps: 0 }` re-enables automatic `mzdd` Reverse failover |
| Non-lethal BootPrompt yield (`GUEST_CAP_BOOT_UI=0`) | **`500 ms` (non-lethal)** | Default safe mode when a verified removable USB OS bundle is inserted while parked & non-Reverse: `mzdd` sends `EvtYieldDrmMaster(BootPrompt, 500 ms)` and hosts `mzd-boot usb-prompt` if the Guest confirms `CmdDrmYielded` (**never** `SIGKILL`s an uncooperative Guest). `GUEST_CAP_BOOT_UI=1` opts out with zero DRM interference; Reverse / motion / ACC-OFF / unplug preempts in `<= 15 ms` |
| `Hold Back while booting` recovery | **`0 ms` idle overhead** | Universal bootloader menu & Stock recovery shortcut (`EarlyBootBackTrigger` + early-boot `mzd-boot menu`, retiring legacy `Back + Nav` 5 s hold); unplugging Live-USB also returns to Stock anytime |
| ACC-OFF USB power cut | **`410 ms`** | Switched-ACC power drops `~410 ms` after `ACC_OFF`; Guest MUST flush `$MZD_GUEST_DIR` & send `CmdPowerdownReady` within **`250 ms`** |
| `power_hold` / VIP cut | **`50 s` cap / `~60 s` HW cut** | VIP hard-cuts PMIC rails `~60 s` after Public CAN sleep (`~63.8 s` post-ACC-OFF); `mzdd` bounds `CmdPowerHold` to `<= 50 s` (`53 s` software safety ceiling) |
| Nav silence hold | **`180 ms`** | Audio mixer / Bose L-R split silence hold after last spoken nav frame |
| LVDS backlight PWM curves | **`0..=100%`** | Mapped internally by `mzdd` onto Stock `74.00.324A` 11-step Day (`100..=9800`), Night (`10..=1500`), & Reverse floors (`>= 233` Night / `>= 1500` Day / `>= 2500` pre-wake) |

### 3.1 Reverse & DRM Master Handover State Machine

| Current State | Trigger | Layer-1 Action & Wire Contract | Next State |
|---|---|---|---|
| **Normal** (`REV=0`, `DRM_FAILOVER=0`) | Gear-R (`REVERSE_ACTIVE=1`), no ready Guest | Immediately claim DRM master (`DRM_FAILOVER=1`), render `/run/mzd/camera.shm`, emit `EvtReverse(true)` + `EvtDisplay` | **L1 Failover** (`DRM_FAILOVER=1`) |
| **Normal** (`REV=0`, `caps=0` ready Guest) | Gear-R (`REVERSE_ACTIVE=1`) | Emit `EvtReverse(true)` + `EvtYieldDrmMaster(Reverse, 150 ms)`; start `150 ms` monotonic timer | **Yield Pending** (`DRM_FAILOVER=0`) |
| **Yield Pending** (`caps=0`) | Primary Guest sends `CmdDrmYielded` (`0x0117`, `SO_PEERCRED` verified) | Cancel timer, claim DRM master (`DRM_FAILOVER=1`), render `camera.shm`, emit `EvtDisplay` (Guest stays alive & `GUEST_READY=1`) | **L1 Failover** (`DRM_FAILOVER=1`) |
| **Yield Pending** (`caps=0`) | `150 ms` deadline expires without `CmdDrmYielded` | Evict wedged primary Guest (`SO_PEERCRED` `SIGKILL`), unlink `/run/mzd/healthy`, clear `GUEST_READY`, claim DRM master (`DRM_FAILOVER=1`) | **L1 Failover** (`DRM_FAILOVER=1`) |
| **Normal** (`REV=0`, `CAP_REVERSE_RENDER=1`) | Gear-R (`REVERSE_ACTIVE=1`) | Emit `EvtReverse(true)`, drive `camera.shm` `demand=1`, enforce Reverse backlight/power floors; **zero DRM interference** (no `EvtYieldDrmMaster`, no eviction, `DRM_FAILOVER=0`) | **Opt-Out Reverse** (`DRM_FAILOVER=0`) |
| **Opt-Out Reverse** (`CAP_REVERSE_RENDER=1`) | Primary Guest crashes / closes `hal.sock` (or Reverse re-engages while disconnected) | Unlink `/run/mzd/healthy`, clear `GUEST_READY`; **preserve opt-out (`DRM_FAILOVER=0`, zero DRM takeover)**: Guest OS owns crash recovery | **Opt-Out Reverse** (`DRM_FAILOVER=0`) |
| **Opt-Out Reverse** (`CAP_REVERSE_RENDER=1`) | Guest explicitly sends `CmdGuestReady { caps: 0 }` | Clear opt-out and re-enable safe-by-default cooperative `EvtYieldDrmMaster(Reverse, 150 ms)` / `DRM_FAILOVER` policy | **Yield Pending** (`caps=0`) |
| **L1 Failover** (`REV=1`, `DRM_FAILOVER=1`, `caps=0`) | Respawned Guest sends `CmdClaimDrmMaster` (`0x0115`) | Synchronously drop DRM master **strictly BEFORE** clearing `DRM_FAILOVER=0` in `state.shm` and sending `Ack::Ok`; Guest then binds KMS & sends `CmdGuestReady` | **Claimed** (`DRM_FAILOVER=0`) |
| **L1 Failover** (`REV=1`, `DRM_FAILOVER=1`) | Gear-R exits (`REVERSE_ACTIVE=0`) | Drop DRM master, clear `DRM_FAILOVER=0`, emit `EvtReverse(false)` + `EvtDisplay`; cooperative `caps=0` Guest re-acquires display | **Normal** (`DRM_FAILOVER=0`) |

---

## 4. `/run/mzd/state.shm`: 64-Byte `MZDS` Atomic Seqlock (`< 50 ns`)

Open `O_RDONLY`, `mmap(64, PROT_READ, MAP_SHARED)` (`struct mzd_state_shm`, `#[repr(C, align(64))]`, zero implicit padding on ARMv7, ARM64, and x86_64):

<!-- generated:protocol-state-shm-fields:start -->
| Offset | Size | Field | Type | Meaning |
|---:|---:|---|---|---|
| `0` | 4 | `magic` | `[u8; 4]` | `*b"MZDS"` (`0x5344_5A4D` LE) |
| `4` | 2 | `version` | `u16` | `1` |
| `6` | 2 | `size_bytes` | `u16` | `64` |
| `8` | 4 | `seq` | `AtomicU32` | Seqlock: **odd** = writer active, **even** = stable snapshot |
| `12` | 4 | `flags` | `u32` | `MZD_FLAG_*` bitmask (below) |
| `16` | 8 | `mono_ms` | `u64` | `CLOCK_MONOTONIC` ms of last write (8-byte aligned) |
| `24` | 2 | `battery_mv` | `u16` | Plausibility-checked 12 V rail mV (`0` = unknown/invalid; `<= 20000`) |
| `26` | 2 | `speed_kph_x10` | `u16` | Vehicle speed (`0.1 km/h`, e.g. `540` = `54.0 km/h`) |
| `28` | 2 | `steering_deg_x10` | `i16` | Signed steering wheel angle (`0.1 deg`; simulator-only: Gen-1 VIP `0x0119` never populates bit 0) |
| `30` | 1 | `backlight_pct` | `u8` | Normalized display brightness `0..=100` (`0` = off) |
| `31` | 1 | `scrim_alpha` | `u8` | Smooth 380 ms dim-to-black compositor scrim (`0..=255`) |
| `32` | 1 | `volume` | `u8` | Active stream hardware step (`0..=max_volume`) |
| `33` | 1 | `max_volume` | `u8` | Exact hardware volume ceiling (`63` on both Bose and Standard Gen-1 TAU) |
| `34` | 1 | `active_stream` | `u8` | `0`=media, `1`=nav, `2`=voice, `3`=call, `4`=chime |
| `35` | 1 | `gear` | `u8` | `0`=unknown, `1`=park, `2`=reverse, `3`=neutral, `4`=drive, `5`=low |
| `36` | 1 | `ignition` | `u8` | `0`=off, `1`=acc, `2`=run, `3`=start |
| `37` | 1 | `camera_sig_state` | `u8` | `0`=unknown, `1`=no_signal, `2`=locked |
| `38` | 1 | `boot_phase` | `u8` | `0`=early_sock (`< 20 ms`), `1`=hal_ready, `2`=normal_mode |
| `39` | 1 | `power_phase` | `u8` | `0`=running, `1`=prewake, `2`=acc_off_debounce, `3`=power_hold, `4`=quiescing, `5`=powering_down |
| `40` | 1 | `display_power_mode` | `u8` | `0`=awake (incl. crank ride-through), `1`=stealth_dark, `2`=quiescing (authoritative iff `HAS_DISPLAY_POWER_MODE`) |
| `41` | 23 | `_reserved` | `[u8; 23]` | Zero-filled for additive v1 fields |
<!-- generated:protocol-state-shm-fields:end -->

<!-- generated:protocol-state-shm-flags:start -->
**`flags` (`12..16`):**
`0` `REVERSE_GPIO` · `1` `REVERSE_VIP` · `2` `REVERSE_ACTIVE` (fused FMVSS 111) · `3` `ACC_ON` · `4` `STEALTH_DARK` · `5` `NIGHT_MODE` · `6` `SCREEN_OFF` · `7` `MUTED` · `8` `BOSE_AMP` · `9` `DRM_FAILOVER` · `10` `PREWAKE_ACTIVE` · `11` `QUIESCING` · `12` `HAL_READY` · `13` `PARKING_BRAKE` · `14` `DUCKED` · `15` `CAMERA_LOCKED` · `16` `GUEST_READY` · `17` `BT_PAIRING_ACTIVE` · `18` `CRASH_RECOVERY` · `19` `POWER_HOLD_ACTIVE` · `20` `BATTERY_FRESH` · `21` `LIVE_USB` (Live-USB Try mode) · `22` `HAS_DISPLAY_POWER_MODE` (byte 40 display_power_mode valid) · `23` `HAS_AUDIO_OUTPUT_READY` (bit 24 audio_output_ready valid) · `24` `AUDIO_OUTPUT_READY` (external TAU/speakers online).
<!-- generated:protocol-state-shm-flags:end -->

**UB-free seqlock reader (`< 50 ns`):** Loop: `s1 = seq.load(Acquire)`; if `s1 & 1 != 0` retry; copy 16 × `u32` words via relaxed atomic loads (`[AtomicU32; 16]`); `fence(Acquire)`; `s2 = seq.load(Relaxed)`; accept when `s1 == s2`. In Rust, [`StateShmReader::read()`](RUST_SDK.md#2-mzd-protocol-api-reference) provides this lock-free read plus typed flag accessors (`is_reverse()`, `is_muted()`, `is_bose_amp()`, `is_night_mode()`, `is_drm_failover()`, `display_power_mode()`, `is_display_awake()`, etc.).

**Normalized `DisplayPowerMode` (byte `40` + `MZD_FLAG_HAS_DISPLAY_POWER_MODE` bit `22`):** Exposes Layer 1's single authoritative UI display power mode (`0`=`Awake`, `1`=`StealthDark`, `2`=`Quiescing`), mirroring `EvtPower` (`0x0006` byte `5` + `MZD_POWER_FLAG_HAS_DISPLAY_MODE` bit `6`). Absorbs `< 3 s` starter-crank `AccOffDebounce` ride-through as `Awake` so Guests never need to re-derive sleep/wake heuristics from raw `acc_on`/`stealth_dark`/`power_phase` flags; readers automatically fall back to legacy derivation when `HAS_DISPLAY_POWER_MODE` is unset (`MzdStateShm::display_power_mode()` / `mzd_state_shm_display_power_mode()` / `mzd_evt_power_display_power_mode()`).

**External audio sink readiness (`MZD_FLAG_HAS_AUDIO_OUTPUT_READY` bit `23` + `MZD_FLAG_AUDIO_OUTPUT_READY` bit `24`, mirrored on `EvtAudio` `0x0004` `flags` bits `4`/`5`):** Authoritatively reports whether the external vehicle audio sink (TAU / vehicle speakers) is online for the current awake session (`display_power_mode().is_awake() && tau_session_ready`). Stays `false` on bench CMUs without a physical TAU, during ACC-OFF / Door-Open Stealth Pre-Wake, during ACC-OFF Reverse camera wake, and across PowerHold/Quiescing; rides through `< 3 s` starter-crank `AccOffDebounce` dips once confirmed; and drops immediately on sleep or explicit TAU disconnect (`0x0195` `Disconnected`). Guests read `MzdStateShm::is_audio_output_ready()` / `mzd_state_shm_audio_output_ready()` (falling back to `is_display_awake()` when bit `23` is unset) or `HalEvent::Audio::audio_output_ready` / `mzd_evt_audio_output_ready(&e, display_awake)`. When `AUDIO_FLAG_HAS_OUTPUT_READY` (bit `4`) is unset by a pre-`0.4.9` v1 daemon, Rust `HalEvent::Audio::audio_output_ready` decodes as `true`, so Rust guests requiring Stealth Pre-Wake / Quiescing parity against older daemons should combine `display_power_mode.is_awake() && audio_output_ready` or read `MzdStateShm::is_audio_output_ready()`.

---

## 5. `/run/mzd/input.sock`: 16-Byte Binary Input Stream (`< 5 µs`)

100 Hz phase-locked dual-slot LVDS touch + Commander rotary + non-volume console/steering buttons. Zero JSON, zero heap allocations.

**Normalized volume/mute boundary:** Hardware volume and mute controls (`RotaryId::Volume`, `CarKey::SwcVolUp`, `CarKey::SwcVolDown`, `CarKey::SwcMute`) are consumed strictly below the API by Layer 1 (updating `state.shm` (`volume`, `MUTED`, `active_stream`) and broadcasting `EvtAudio` + `EvtVolumeUi`) and are **NEVER emitted on `/run/mzd/input.sock`** (the enum codes remain defined solely for internal HAL ingestion and `CmdSimInject`).

| Offset | Size | Field | Type | Meaning |
|---:|---:|---|---|---|
| `0` | 4 | `ts_ms` | `u32` | `CLOCK_MONOTONIC` ms (wrapping `u32`) |
| `4` | 1 | `kind` | `u8` | `1`=`Rotary`, `2`=`Button`, `3`=`Touch` |
| `5` | 1 | `code` | `u8` | `Rotary`: `0`=commander (`1`=volume, L1-only) · `Button`: `CarKey` (`0..=17`) · `Touch`: slot (`0..=3`) |
| `6` | 1 | `phase` | `u8` | `Button`: `0`=up, `1`=down · `Touch`: `0`=up, `1`=down, `2`=move, `3`=cancel · `Rotary`: `0` |
| `7` | 1 | `flags` | `u8` | `bit 0`=`SIM` · `bit 1`=`REPEAT` · `bit 2`=`WAKE_CONSUMED` *(factual: L1 woke dimmed/off display on this input)* · `bit 3`=`REVERSE_ACTIVE` · `bit 4`=`STEALTH_DARK` *(bit 5 reserved)* |
| `8` | 2 | `x` | `i16` | `Touch`: `x` (`0..=800`) · `Rotary`: signed detent `delta` · `Button`: `0` |
| `10` | 2 | `y` | `i16` | `Touch`: `y` (`0..=480`) · otherwise `0` |
| `12` | 4 | `seq` | `u32` | Monotonic per-event sequence number |

**`CarKey` codes (`kind == 2`, `0..=17`):**
`0` `Nav` · `1` `Home` · `2` `Music` · `3` `Back` · `4` `Favorites` · `5` `CommanderPush` · `6` `CommanderUp` · `7` `CommanderDown` · `8` `CommanderLeft` · `9` `CommanderRight` · `10` `SwcVolUp` *(L1-consumed)* · `11` `SwcVolDown` *(L1-consumed)* · `12` `SwcMute` *(L1-consumed)* · `13` `SwcTrackNext` · `14` `SwcTrackPrev` · `15` `SwcVoice` · `16` `SwcCallAnswer` · `17` `SwcCallHangup`.

In Rust, [`InputClient`](RUST_SDK.md#2-mzd-protocol-api-reference) implements `AsRawFd` and `set_nonblocking(bool)` for zero-spin `poll(2)` / `epoll(7)` loops alongside `HalClient` and `GlDisplay::drm_fd()`.

---

## 6. `/run/mzd/hal.sock`: Binary C-ABI + Netlink-Style TLV (`v1`)

Strictly low-rate (`~0–5 msgs/s`): **never carries 100 Hz input or pixel data**. Max `4` concurrent clients; max payload **`16,384 B`**. For the exact Rust enum/struct signatures and helper methods matching every opcode below, see [`docs/RUST_SDK.md`](RUST_SDK.md#2-mzd-protocol-api-reference).

### 6.1 Frame Header (`MzdHalHdr` / `struct mzd_hal_hdr`, 16 B LE) & TLV Framing

| Offset | Size | Field | Type | Meaning |
|---:|---:|---|---|---|
| `0` | 2 | `magic_ver` | `u16` | `0x4D01` (`'M' << 8 \| 1`): fail closed on mismatch |
| `2` | 2 | `op` | `u16` | `MZD_OP_*` opcode (`0x0001..=0x00FF` events/ack, `0x0100..=0x0170` commands) |
| `4` | 2 | `flags` | `u16` | `bit 0`=`CMD`, `bit 1`=`EVENT`, `bit 2`=`ACK`, `bit 3`=`WANT_ACK`, `bit 4`=`PERSISTED` |
| `6` | 2 | `status` | `u16` | `AckStatus` on `ACK` frames (`0` otherwise) |
| `8` | 4 | `id` | `u32` | Client correlation ID (`0` = unsolicited) |
| `12` | 4 | `payload_len` | `u32` | Exact payload byte length following header (`<= 16384`) |

- **Payload layout:** `[fixed LE struct (4-byte multiple, 0 implicit padding)][0..N TLVs]`.
- **TLV attribute (`NLA_ALIGNTO = 4`):** `[tag: u16 LE][len: u16 LE][val: len bytes][0..3 zero pad]` where the next TLV begins at `4 + ((len + 3) & !3)`. Unknown TLV tags are skipped in `O(1)`; unknown opcodes fail closed with `AckStatus::UnknownOpcode`.
- **Connect burst:** Immediately on `accept()`, `mzdd` sends `EvtHello` + initial snapshots (`EvtPower`, `EvtDisplay`, `EvtAudio`, `EvtReverse`, `EvtCamera`, `EvtVehicle`, `EvtTuner`, `EvtBluetooth`, `EvtLifecycle`).
- **Fail-closed `AckStatus` (`u16`):** `0`=`Ok` · `1`=`Unsupported` · `2`=`DisabledByPolicy` · `3`=`InhibitedByReverse` · `4`=`InhibitedByTbtOwner` · `5`=`BlockedByInterlock` · `6`=`InvalidValue` · `7`=`BadRequest` · `8`=`UnknownOpcode`.
- **Fail-closed `CapabilitySupport` (`u8`):** `0`=`Unsupported` (default) · `1`=`Verified` · `2`=`OptInExperimental`. Production UIs render only `Verified` controls by default.

### 6.2 Events (`mzdd` → Guest, `0x0001..=0x0025` + `0x00FF`)

<!-- generated:protocol-hal-events:start -->
| Opcode | Name | Fixed Size | Fixed Fields + Optional TLVs |
|---|---|---:|---|
| `0x0001` | `EvtHello` | `40 B` | `display[2]`, `caps_flags` (+`bit 5` `HUD`), `hud_support`, `max_volume`, `storage_backing`, `region` (`0`=unk,`1`=NA,`2`=EU,`3`=JP), `verified_eq_mask:u32`, `quota_bytes:u64`, `boot1_bytes:u64`, `verified_bcm_mask:u32` + TLVs: `BOARD_ID`, `GUEST_STORAGE_PATH`, `AUDIO_EQ_DESC`*, `VEH_SETTING_DESC`* (`8 B` hdr w/ typed `key_id:u16`, `flags` `HAS_BOUNDS`, signed `min_val`/`max_val`) |
| `0x0002` | `EvtReverse` | `4 B` | `engaged:u8`, `source:u8` (`0`=gpio, `1`=vip, `2`=sim); mirrored `< 50 ns` in `state.shm` |
| `0x0003` | `EvtCamera` | `4 B` | `signal:u8`, `standard:u8` (`0`=unk, `1`=ntsc, `2`=pal), `power_good:u8` (`0x004b` keep-warm owned by `mzdd`) |
| `0x0004` | `EvtAudio` | `12 B` | `active_stream`, `latched_stream`, `volume`, `media/nav/call_volume`, `max_volume`, `flags` (`muted/ducked/mic/bose/has_output_ready/output_ready`) + `EQ_ENTRY`* (`[param, val, 0, 0]`) |
| `0x0005` | `EvtDisplay` | `8 B` | `backlight_pct`, `scrim_alpha`, `flags` (`night/screen_off/drm_failover/reverse_override`) + opt `LAST_WAKE` |
| `0x0006` | `EvtPower` | `8 B` | `ignition`, `flags` (`acc_on/prewake/stealth_dark/quiescing/power_hold_active/battery_fresh/has_display_mode`), `battery_mv:u16` (`0`=unknown, `<= 20000`), `power_phase:u8` (`0..=5`), `display_power_mode:u8` (`0`=awake, `1`=stealth_dark, `2`=quiescing) |
| `0x0007` | `EvtDoorUnlockWake` | `0 B` | Stealth pre-wake trigger (detected on Gen-1 via `GPIO106` `ACC OFF` at boot; `0x0002` carries no wake-reason byte; simulator-only event until `#10` validation) |
| `0x0008` | `EvtShutdownRequested` | `8 B` | `reason:u8` (`0`=acc_off, `1`=low_v, `2`=thermal, `3`=user), `deadline_ms:u32` (`250 ms`) |
| `0x0009` | `EvtWatchdogHeartbeat` | `16 B` | `seq:u32`, `uptime_ms:u64` (offset 8) |
| `0x000A` | `EvtVehicle` | `12 B` | `speed_kph_x10:u16`, `steering_deg_x10:i16`, `gear`, `dimmer_level`, `flags` (`parking_brake/night_mode`) |
| `0x000B` | `EvtTuner` | `12 B` | `freq_khz:u32`, `band`, `signal:0..=100`, `hd_subchannel` (`0xFF`=none), `flags` (`stereo`) + opt `STATION_NAME`, `RADIO_TEXT`, `PTY_TEXT` |
| `0x000C` | `EvtBluetooth` | `8 B` | `remaining_s:u16`, `flags` (`discoverable/pairable/bt_ready`) + `BT_ADAPTER_NAME`, `BT_DEVICE`*, opt `BT_FAULT` |
| `0x000D` | `EvtBtSspRequest` | `4 B` | `passkey:u32` (`0..=999999`) + `BT_ADDRESS`, `BT_NAME` |
| `0x000E` | `EvtBtSspCleared` | `0 B` | Dismiss SSP confirmation |
| `0x000F` | `EvtVehicleSetting` | `8 B` | `value_kind:u8` (`0`=bool, `1`=i32), `key_id:u16` (`MZD_VEH_SETTING_*`, `0`=custom TLV), `value_i32:i32` + opt `SETTING_KEY` |
| `0x0010` | `EvtLifecycle` | `8 B` | `storage`, `interlock_block` (`0`=none, `1`=rev, `2`=not_parked, `3`=acc_off, `4`=low_batt, `5`=stale_vip, `6`=unverified_backup), `flags` |
| `0x0011` | `EvtVolumeUi` | `8 B` | `display_stream`, `latched_stream`, `level`, `max_level`, `music_muted`, `user_initiated` (`1`=driver action, `0`=silent HW sync), `event_origin` (`0`=UserKnob, `1`=UserSwc, `2`=UserMute, `3`=HwSync) |
| `0x0012` | `EvtYieldDrmMaster` | `4 B` | `reason:u8` (`1`=Reverse, `2`=Recovery, `3`=BootPrompt), `deadline_ms:u16` (`150 ms` FMVSS 111 Reverse; `500 ms` non-lethal BootPrompt) |
| `0x0013` | `EvtFlightRecorder` | `12 B` | `chunk_index:u16`, `total_chunks:u16`, `total_entries:u32`, `dropped_entries:u32` + `FLIGHT_LOG` TLV |
| `0x0014` | `EvtTimeObservation` | `32 B` | `utc_ms:i64`, `observed_mono_ms:u64`, `uncertainty_ms:u32`, `utc_offset_min:i16`, `dst_offset_min:i16`, `source:u8` (`0..=4`), `flags:u8` (`valid/has_offset/has_dst/has_uncertainty`) |
| `0x0015` | `EvtUsbBundleReady` | `16 B` + TLVs | `flags` (`present/can_install/has_initramfs`), `schema:u8`, `kernel_bytes:u32`, `initramfs_bytes:u32`, `total_bytes:u32` + opt `BUNDLE_NAME`, `BUNDLE_VERSION`, `BUNDLE_BOARD`, `BUNDLE_SHA256`, `BUNDLE_PATH` |
| `0x0016` | `EvtPowertrain` | `32 B` | `valid_mask:u32` (`MZD_PT_VALID_*`), `odometer_km:u32`, `engine_rpm:u16`, `pcm_speed_kph_x100:u16`, `accel_pedal_raw:u16`, `baro_kpa:u16`, `can_battery_mv:u16`, `coolant_temp_c:i16`, `ambient_temp_c:i16`, `fuel_level_raw:u8`, `steering_torque:i8`, `epas_assist_power:u8` |
| `0x0017` | `EvtGnssFix` | `48 B` + TLVs | `observed_mono_ms:u64`, `utc_ms:i64` (rollover-normalized), `valid_mask:u32` (`MZD_GNSS_VALID_*`), `lat_e7:i32`, `lon_e7:i32`, `alt_mm:i32`, `geoid_sep_mm:i32`, `speed_cm_s:u32`, `heading_mdeg:u32`, `hdop_e2:u16`, `fix_quality:u8` (`0..=3`), `satellites:u8` + `0..=4` `NMEA_SENTENCE` (`0x0019`, `<= 120 B` checksum-verified ASCII) |
| `0x0018` | `EvtVehicleCapabilities` | `32 B` | Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `observed_blocks_mask:u32` (`MZD_VEH_CAP_BLK_*`), `feature_flags:u32` (`MZD_VEH_CAP_FEAT_*`), `vehicle_type:u16`, `tire_circumference_mm:u16`, `brand`/`body_style`/`fuel_capability`/`gearbox_type` (`0x0123 C103`), `amp_type`/`regen_type` (`BF10`), `bsm_type` (`BF07`), `pcs_mrcc_type` (`BF05`), `psm_type` (`BF04`), `hud_type` (`0x0134`), `destination_region`/`drive_type` (`BF01`/`BF11`) |
| `0x0019` | `EvtKeylessAndDriver` | `20 B` | Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u32` (`MZD_KEYLESS_VALID_*`), `engine_start_key:u16` (`0x0176` `0..=5`, `0xFFFF` unseen), `transmitter_no` (`0x0105 p[11]`), `door_lock_state`, `key_flags` (`MZD_KEY_FLAG_*`), `lamp_key_red`, `escl_display` |
| `0x001A` | `EvtBodyLightingWipers` | `24 B` | Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u32` (`MZD_BODY_VALID_*`), `doors_ajar_mask` (4 cabin doors `0x0122`), `turn_hazard_mask`, `exterior_lamp_mask`, `headlight_mode`, `rls_*`, `front_wiper_state`, `rear_wiper_active`, `washer_fluid_level`, `brake_fluid_level`, `oil_pressure_warn` |
| `0x001B` | `EvtSafetyAndAdas` | `32 B` | Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u32` (`MZD_SAFETY_VALID_*`), `occupant_flags` (`0x010D` belts/airbag/crash `0x0A`), `rcm_ril_req`/`ocs_status`/`pad_ind`, `bsm_*`/`rcta_*` (`0x0110`), indirect `tpms_*` (`0x0120`), `dsc_active_flags`/`abs_lamp`/`slip_lamp` (`0x0104`), `scbs_status` (`0x010C`), `adas_lamps_acc_ldw_hbc` (`0x010E`), `adas_fault_flags` (`0x010C`/`0x010E`/`0x0151`) |
| `0x001C` | `EvtParkingSensors` | `16 B` | Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u8` (`MZD_PARKING_VALID_*`), `status_flags:u8` (`MZD_PARKING_STATUS_*`), `sys_variation` (`0x0114 p[9]`), `zones[6]` (`[fl, fc, fr, rl, rc, rr]` `0..=7`), `camera_view_status` (`0x0102 p[9]`), `view_system_status` (`0x0102 p[7]`) |
| `0x001D` | `EvtVehicleDynamics` | `24 B` | Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`, rate-limited `<= 20 Hz`): `valid_mask:u32` (`MZD_DYNAMICS_VALID_*`), raw counts + QF (`0x0116` yaw/long/brake, `0x0169 0xD902` lat), and calibrated `yaw_rate_deg_s_x10:i16`, `lat_accel_cm_s2:i16`, `long_accel_cm_s2:i16`, `brake_pressure_kpa:i16` (`i16::MIN` = invalid/SNA) |
| `0x001E` | `EvtEnergyEconomy` | `48 B` | Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u32` (`MZD_EEM_VALID_*`, bits `0..=15`), unwrapped mod-255 `odo_pulse_total`/`fuel_pulse_total`, `cluster_avg_fuel_raw`, i-ELOOP `svd_fuel_*`/`regen_power`/`elec_load`/bars/flow/SOC/`regen_ctl_stat`, `0x0153` DC-DC (`dcdc_flags`, `dcdc_out_u_rq`, `dcdc_soc_chrg_over_u_rq`), live 12 V `battery_soc_pct_x10` (`0x015E` `0.1%` / `0x0123 BF00` `0.5%`), `istop_flags` (`MZD_ISTOP_FLAG_*`), `siss_*`, `cyl_state`, units & race-free equipment flags |
| `0x0020` | `EvtHudStatus` | `12 B` | Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u32` (`MZD_HUD_VALID_*`), `equipped` (`0x0124 p[9]`), `active` (`0x0134 p[10]`), `hud_type` (`0`=None,`1`=Mono,`2`=Color,`3`=J78), `owner` (`MZD_HUD_SRC_*` or `0xFF`), `tsr_status` (`0x014F p[2]`), `tsr_mode` (`0x014F p[1]`) |
| `0x0021` | `EvtMaintenance` | `24 B` | Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u32` (`MZD_MAINT_VALID_*`), `oil_deterioration_pct` (`0..=100` in 10% steps or `0xFF` SNA), oil warn/active/reset_echo (`0x0157`), `oil_level_monitor`/`sens_warn` (`0x011E`), `maint_wrench_active` (`0x0143` slot 1 `MntSwtch_B_Actl`: HEC fixed-schedule / Canada flexible-oil inhibit, NOT a live dash wrench telltale; `MAINT_VALID_FIXED_SCHED_INHIBIT`), `fuel_type`/`ols_variant` (`0x0121`) |
| `0x0022` | `EvtVehicleWarnings` | `24 B` | Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `warning_bits_lo:u64` (29 pairwise-disjoint `MZD_WARN_*` telltales across `0x0157`/`0x0106`/`0x0143`/`0x0102`/`0x0158`), `valid_mask:u32` (`MZD_WARN_SRC_*`), `tpms_state_raw` (`0x0143 p[8]`), `coolant_warn_raw` (`0x0143 p[4]`: `1`/`2`=overheat, `3`=cold blue), `epb_disp_raw` (`0x0102 p[2]`) |
| `0x0023` | `EvtBtDeviceBonded` | `4 B` + TLVs | Opt-in (`GUEST_CAP_BT_PAIRING_EVENTS`): `flags:u8` (`bit0`=connected, `bit1`=repaired) + `BT_ADDRESS`, opt `BT_NAME`; authoritative edge event for newly bonded or same-phone re-paired device |
| `0x0024` | `EvtBtPairingEnded` | `4 B` | Opt-in (`GUEST_CAP_BT_PAIRING_EVENTS`): `reason:u8` (`0`=bonded, `1`=cancelled, `2`=timed_out, `3`=fault); authoritative edge event when a Layer-1 pairing window closes |
| `0x0025` | `EvtVehicleClock` | `16 B` | Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `observed_mono_ms:u64`, `global_real_time_ds:u32` (`0x0123 0xC000`, `0.1 s/LSB`, `u32::MAX` SNA), `ig_on_timer_s:u16` (`0x0123 0xBF00`, `1 s/LSB`, `u16::MAX` SNA), `flags:u8` (`MZD_VEHICLE_CLOCK_FLAG_*`), `power_mode_raw:u8` (`0x0123 0xC000 p[6]` `pwMdeExtern_D_Actl`); emitted immediately on first observation, power-mode change, or discontinuity, and rate-limited (`>= 10 s`) during steady monotonic ticking |
| `0x0026` | `EvtTunerState` | `8 B` | Opt-in (`GUEST_CAP_TUNER_STATE`) `freq_khz:u32` (nonzero only when tuned), `state:u8` (0 unavailable, 1 released, 2 tuning, 3 tuned, 4 releasing, 5 lost), 3 reserved bytes |
| `0x00FF` | `Ack` | `0 B` | Header carries `status`, `id`, and `PERSISTED` flag + opt `DETAIL_TEXT` TLV |
<!-- generated:protocol-hal-events:end -->

### 6.3 Commands (Guest → `mzdd`, `0x0100..=0x0170` + `0x0F00`)

<!-- generated:protocol-hal-commands:start -->
| Opcode | Name | Payload | Semantics & Safety Guards |
|---|---|---|---|
| `0x0100` | `CmdSetVolume` | `4 B`: `[level:u8, stream:u8]` | Clamped `0..=max_volume` (`stream=0xFF` active latched, else `0..=4`) |
| `0x0101` | `CmdAdjustVolume` | `4 B`: `[delta:i32]` | Scale-agnostic relative step on active latched stream |
| `0x0102` | `CmdSetMute` | `4 B`: `[muted:u8]` | Music-only mute invariant (`media` only; preserves `latched_stream`) |
| `0x0103` | `CmdSetAudioFocus` | `4 B`: `[stream:u8, active:u8]` | Priority `call > voice > nav\|chime > media`; `voice`/`call` auto-enables `MSG_MIC_PWR_EN` |
| `0x0104` | `CmdSetVolumeHudHold` | `4 B`: `[active:u8]` | Keeps `nav`/`voice`/`call` latched during ~3 s Volume HUD hold |
| `0x0105` | `CmdSetEq` | `4 B`: `[param:u8, value:i8]` | `0`=bass/`1`=treble (`-6..=6`), `2`=fade/`3`=bal (`-8..=8`), `4`=speed_vol (`0..=7`), `5`=centerpoint/`6`=audiopilot (`0..=1`, Bose); blocked in Reverse |
| `0x0110` | `CmdSetBrightness` | `4 B`: `[percent:u8]` | `0..=100`, mapped through Stock `74.00.324A` Day / Night / Reverse-floor curves |
| `0x0111` | `CmdSetBrightnessStep` | `4 B`: `[step:i8]` | Direct Stock 11-step Day trim index (`-5..=5`) |
| `0x0112` | `CmdSetNightMode` | `4 B`: `[mode:u8]` | `0`=auto, `1`=day, `2`=night |
| `0x0113` | `CmdSetScreenOff` | `4 B`: `[off:u8]` | Smooth 380 ms dim-to-black; Layer 1 auto-wakes smoothly on input (`0 ms` Reverse bypass) |
| `0x0114` | `CmdSetScreenOffTimeout` | `4 B`: `[secs:u16, wake_nav:u8]` | Any `u16` (`0`=off, `1..=65535` s night auto-dim); `wake_nav`: `0`/`1`/`0xFF`=unchanged |
| `0x0115` | `CmdClaimDrmMaster` | `0 B` | Atomically yields `mzdd` DRM Reverse failover (`DRM_FAILOVER -> 0`) before Guest `drmSetMaster` |
| `0x0116` | `CmdSetNightTrimStep` | `4 B`: `[step:i8]` | Direct Stock `74.00.324A` Night curve trim step (`-5..=+5`) |
| `0x0117` | `CmdDrmYielded` | `0 B` | Default (`caps=0`) Guest confirms DRM master dropped after `EvtYieldDrmMaster` (`SO_PEERCRED` verified) |
| `0x0119` | `CmdSetBacklightScale` | `4 B`: `[scale_pct:u8, rsv:u8, ramp_ms:u16]` | Transient LVDS PWM multiplier (`0..=100%`, `0..=3000 ms` perceptual gamma-2.0, `0`=LED off; never persists, `0 ms` Reverse bypass & auto-reset on Guest disconnect) |
| `0x0120` | `CmdTuneRadio` | `8 B`: `[freq_khz:u32, band:u8]` | NA FM `87700..=107900` (200 kHz), AM `530..=1710` (10 kHz) |
| `0x0121` | `CmdSeekRadio` | `4 B`: `[up:u8]` | Hardware TAU seek up/down |
| `0x0122` | `CmdReleaseTuner` | `0 B` | Return native FM to CMU media. Await `EvtTunerState` with state `Released` before handing over playback. |
| `0x0130` | `CmdSetHudNav` | `8 B` + TLVs | `[dist_m:u32, speed_lim:u16, src:u8]` + `HUD_MANEUVER`, opt `HUD_ROAD`; enforces TBT exclusivity & verified-HUD gate |
| `0x0131` | `CmdSetHudBrightness` | `4 B`: `[percent:u8]` | Fails closed (`Unsupported`/`DisabledByPolicy`) if ADD HUD absent |
| `0x0132` | `CmdClearHud` | `4 B`: `[source:u8]` | Clears active ADD HUD owned by `source` |
| `0x0140` | `CmdSetVehicleSetting` | `8 B` + opt `SETTING_KEY` | `[kind:u8, _, key_id:u16, val:i32]` (`MZD_VEH_SETTING_*`, `0`=custom TLV); range-checked, blocked in Reverse |
| `0x0142` | `CmdMaintenanceAction` | `8 B`: `[action:u8, val:u8, _, _, dist:u32]` | `0`=PollEngineConf (read-only), `1`=ResetOilDeterioration (`0x0131 [DD 4A 03]` + 2 s `0x00` release), `2..=8`=sched dist/period/resets (`DD 4F 01` + 1 s `0x00` release)/oil-mode (`DD 4A 01\|02` + 2 s `0x00` release); writes require parked + IG-ON (`IgnitionState::Run`) + non-Reverse |
| `0x0150` | `CmdBtStartPairing` | `0 B` | CarPlay-blind: forces `bt_coex_state=1`, sets `BT_PAIRING_ACTIVE` in `state.shm`, opens 120 s BlueZ pairing |
| `0x0151` | `CmdBtCancelPairing` | `0 B` | Immediately disables BlueZ `Discoverable` + `Pairable` & clears `BT_PAIRING_ACTIVE` |
| `0x0152` | `CmdBtRespondSsp` | `4 B`: `[accepted:u8]` + `BT_ADDRESS` | Confirms/cancels 6-digit SSP request |
| `0x0153` | `CmdBtConnect` | `0 B` + `BT_ADDRESS` | 1-step phone switch / connect bonded Bluetooth device |
| `0x0154` | `CmdBtDisconnect` | `0 B` + `BT_ADDRESS` | Non-destructive disconnect of active Bluetooth device |
| `0x0155` | `CmdBtForget` | `0 B` + `BT_ADDRESS` | Remove single Bluetooth bond |
| `0x0156` | `CmdBtClearAll` | `0 B` | Clears all BT bonds on `hci0` |
| `0x0157` | `CmdSetRadioCoex` | `4 B`: `[wifi_priority:u8]` | Sole-writer `wl12xx/bt_coex_state` (`1`=`coex=0`, `0`=`coex=1`); unconditionally forced to `coex=1` while `CmdBtStartPairing` is active |
| `0x0158` | `CmdEvictWifiSta` | `4 B`: `[ipv4:u8; 4]` | Async local AP (`wlan0`) STA eviction via live `hostapd` `DEAUTHENTICATE`: targeted client IPv4 in `192.168.100.100..=200`, or `0.0.0.0` to evict all non-service STAs while preserving protected `192.168.100.1:80` / `:22` TCP peers (other IPs return `BadRequest`) |
| `0x0160` | `CmdPowerHold` | `4 B`: `[hold:u8]` | Bounded `<= 50 s` inside `mzdd` (`53 s` safety ceiling inside VIP's `~60 s` post-CAN-sleep / `~63.8 s` post-ACC-OFF HW cut); `hold=0` returns `InhibitedByReverse` in Reverse |
| `0x0161` | `CmdGuestReady` | `4 B`: `[caps:u32]` | `MZD_GUEST_CAP_REVERSE_RENDER` (`1 << 0` zero-interference Reverse opt-out) \| `MZD_GUEST_CAP_BOOT_UI` (`1 << 1` zero-interference USB prompt opt-out) \| `MZD_GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2` opt-in for `0x0018`..=`0x001E`/`0x0020`/`0x0021`/`0x0022`/`0x0025`) \| `MZD_GUEST_CAP_BT_PAIRING_EVENTS` (`1 << 3` opt-in for `0x0023`/`0x0024`) \| `MZD_GUEST_CAP_TUNER_STATE` (`1 << 4` opt-in for `0x0026`); `mzdd` writes `/run/mzd/healthy`, sets `GUEST_READY`, enters `boot_phase=2` |
| `0x0162` | `CmdPowerdownReady` | `0 B` | Guest finished flushing `$MZD_GUEST_DIR` after `EvtShutdownRequested`; returns `InhibitedByReverse` in Reverse |
| `0x0163` | `CmdGuestHeartbeat` | `4 B`: `[seq:u32]` | Optional 1 Hz Guest liveness signal |
| `0x0164` | `CmdSyncGuestStorage` | `0 B` | Requests immediate crash-safe flush of `$MZD_GUEST_DIR` |
| `0x0165` | `CmdRebootStock` | `0 B` | Interlock-guarded reboot to Stock OS (stationary `0 km/h`, `ACC ON`, `>= 11.0 V`, not Reverse) |
| `0x0166` | `CmdUninstall` | `0 B` | Interlock-guarded bit-exact uninstall back to Stock (requires verified backup) |
| `0x0167` | `CmdUsbUpdate` | `0..=1 B`: `[mode:u8]` | `0`=Install Fast-Boot (default on empty `0 B` payload; requires full flash interlock), `1`=Try Live (stationary, `ACC ON`, non-Reverse), `2`=Apply Staged OTA from `p4` (requires full flash interlock; no USB required) |
| `0x0168` | `CmdDumpFlightRecorder` | `0 B` | Streams bounded `64 KiB` flight-recorder ring via `EvtFlightRecorder` (`0x0013`) |
| `0x0169` | `CmdEnterBootMenu` | `0 B` | Interlock-guarded reboot/handover into standalone `mzd-boot` menu (stationary `0 km/h`, `ACC ON`, not Reverse) |
| `0x016A` | `CmdPing` | `0 B` | Zero-side-effect utility ping; identifies read-only CLI peers (`mzdctl bt info`, `mzdctl watch`) so disconnect never increments Guest crash-loop failover |
| `0x0170` | `CmdCameraTestPattern` | `4 B`: `[enabled:u8]` | Bench diagnostic only; rejected while moving or in Reverse |
| `0x0F00` | `CmdSimInject` | `4 B` `[sim_kind:u8]` + body | **Simulator only (`mzd-vm`)**; real `mzdd` ALWAYS fails closed with `Unsupported` |
<!-- generated:protocol-hal-commands:end -->

- **Local AP Wi-Fi STA eviction (`CmdEvictWifiSta`, `0x0158`):** CarPlay-blind 4-byte fixed command (`struct mzd_cmd_evict_wifi_sta`, zero `GUEST_CAP` bit required; older `mzdd` builds return `UnknownOpcode` / `Unsupported` gracefully). Eviction requires a live non-symlink `hostapd` control socket (`/var/run/hostapd/wlan0`) and fails closed when AP mode is paused or `hostapd` rejects the request (never invoking `iw` behind `hostapd`). Passing a client IPv4 in `192.168.100.100..=200` resolves the peer's `wlan0` MAC via `/proc/net/arp` with `/var/lib/misc/udhcpd.leases` and `/tmp/udhcpd.conf` (`static_lease`) fallback (rejecting stale lease MACs bound to a different live ARP IP) and sends asynchronous `hostapd` `DEAUTHENTICATE <mac> reason=4`; passing `0.0.0.0` evicts all associated `wlan0` STAs except peers protected in `/proc/net/tcp` on `192.168.100.1:80` (`ESTABLISHED`, `SYN_RECV`, `FIN_WAIT1`, `FIN_WAIT2`, `TIME_WAIT`, `CLOSE_WAIT`, `LAST_ACK`) or `192.168.100.1:22` (`ESTABLISHED`, `SYN_RECV`). The same IP and MAC protection applies to targeted eviction and `mzdd`'s passive dual-STA PS sweeper, and passive sweeps pause automatically whenever a `LISTEN` socket is bound to `192.168.100.1:80`. Any IPv4 outside `0.0.0.0` and `192.168.100.100..=200` (including the `.1` gateway) fails closed with `BadRequest`.
- **Utility CLI ping (`CmdPing`, `0x016A`):** Zero-payload, zero-side-effect probe used by read-only `hal.sock` CLI tools (`mzdctl bt info`, `mzdctl watch`) to identify themselves as non-primary peers so disconnecting never increments Guest crash-loop failover (`mzdctl status` strictly `mmap`-reads `state.shm` in `< 50 ns` without opening `hal.sock`).

### 6.4 TLV Tag Registry (`u16`)

`0x0001` `DETAIL_TEXT` · `0x0002` `BOARD_ID` · `0x0003` `GUEST_STORAGE_PATH` · `0x0004` `AUDIO_EQ_DESC` (`8 B`) · `0x0005` `VEH_SETTING_DESC` (`8 B` hdr + opt key) · `0x0006` `LAST_WAKE` · `0x0007` `STATION_NAME` · `0x0008` `RADIO_TEXT` · `0x0009` `PTY_TEXT` · `0x000A` `BT_ADAPTER_NAME` · `0x000B` `BT_DEVICE` (`4 B + addr + name`) · `0x000C` `BT_FAULT` · `0x000D` `BT_ADDRESS` · `0x000E` `BT_NAME` · `0x000F` `SETTING_KEY` · `0x0010` `HUD_MANEUVER` · `0x0011` `HUD_ROAD` · `0x0012` `EQ_ENTRY` (`4 B`) · `0x0013` `FLIGHT_LOG` · `0x0014` `BUNDLE_NAME` · `0x0015` `BUNDLE_BOARD` · `0x0016` `BUNDLE_SHA256` · `0x0017` `BUNDLE_PATH` · `0x0018` `BUNDLE_VERSION` · `0x0019` `NMEA_SENTENCE`.

### 6.5 FM/AM Radio Units, Band Bounds, and Commands

- **Wire unit:** `freq_khz: u32` in kilohertz (e.g., `89_900` = `89.9 MHz` FM; `1_000` = `1000 kHz` AM). `band: u8` is `0`=`RadioBand::Fm` or `1`=`RadioBand::Am`.

| `EvtHello.region` (`VehicleRegion`) | FM Range & Step (`kHz`) | AM Range & Step (`kHz`) | Enforcement Status |
|---|---|---|---|
| `1` `NorthAmerica` *(default)* | `87_700..=107_900`, step `200` *(default `89_900`)* | `530..=1_710`, step `10` | **Silicon-verified & enforced** via `RadioBand::region_grid` |
| `2` `Europe` | `87_500..=108_000`, step `100` | `531..=1_602`, step `9` | Enforced when `EvtHello.region == Europe` (`mzd-protocol` single source of truth) |
| `3` `Japan` | `76_000..=95_000`, step `100` | `522..=1_629`, step `9` | Enforced when `EvtHello.region == Japan` (`mzd-protocol` single source of truth) |
| `0` `Unknown` | Falls back to NA grid | Falls back to NA grid | Validates `(freq_khz - min) % step == 0` against NA fallback grid |

**Hardware support.** The VIP codecs have bench coverage. End-to-end station reception and prompt restoration still need parked verification. Hardware transmission is disabled by default (`EvtHello.has_tuner=false`, `DisabledByPolicy`). The trial requires Live USB Try, `MZD_REGION=NA`, `MZD_FM_LIVE_TX=1`, Bose configuration and a positive Bose amplifier observation on the bus. A missing or ambiguous amp report blocks tuning. Installed systems and standard amplifiers cannot opt in. The simulator retains all regional grids, synthetic station state and stepped seek behavior.

**Ownership.** Subscribe with `GUEST_CAP_TUNER_STATE` (bit 4) in `CmdGuestReady`. The server unicasts its current `EvtTunerState` before the ready acknowledgment. Subsequent transitions go only to subscribed connections. Older servers may ignore the bit. Wait for the replay and check `EvtHello.has_tuner` before using this extension. An `Ok` acknowledgment means the command was accepted. Use `EvtTunerState` for ownership, never the acknowledgment persistence flag or the presence or absence of RDS metadata.

| State | Meaning |
|---|---|
| `Unavailable` (0) | Native FM control disabled for this session. |
| `Released` (1) | No switch away from CMU was needed, or the return to CMU was confirmed. Also the initial idle state. |
| `Tuning` (2) | A new frequency or a seek awaits feedback. |
| `Tuned` (3) | Confirmed station. This is the only state with nonzero `freq_khz`. |
| `Releasing` (4) | Explicit release pending, including during temporary interruptions. |
| `Lost` (5) | Acquisition failed, the source was lost, or release was interrupted or unconfirmed. This event does not request automatic playback. |

- **Direct tune (`CmdTuneRadio` `0x0120`).** Reject off-grid requests with `InvalidValue`. Require an awake, connected TAU, active media focus and no Reverse. An accepted request selects FM (`0x03`) through the existing spaced EventMute sequence. The latest dial target wins. After source confirmation, send `0x01A1` with sub-band 0 and one-based step `1 + (freq_khz - min) / step`.
- **Seek (`CmdSeekRadio` `0x0121`).** The encoder writes `0x01` for up and `0x00` for down; the decoder treats any nonzero value as up. Require a confirmed FM station with no pending tune. Send `0x0192` (`[0xA0, 0x03, 0x02]` up, `[0xA0, 0x03, 0x03]` down; `0x01` is stop) and await a different valid channel. A seek never predicts the next frequency on hardware.
- **Feedback.** A fresh matching `0x019D` source response followed by a full `0x0198` channel reply confirms the station. A tuned FM report starts with mask `0x07`, mode `0x01`, band `0x00`, then a nonzero in-range little-endian channel index. Source and channel replies count if processed after dispatch, including within the same millisecond. Both three-byte and four-byte source reports use the normal decoder. Amplifier volume alone cannot confirm an explicit switch.
- **Missing stations.** Compare `FM dispatch` with `FM confirmed` or `FM fallback to CMU` in the flight recorder. During acquisition, `stale` counts pre-dispatch reports and `rx0198` counts subsequent reports. A rejected first reply and the terminal result include the last payload length, up to five header bytes and the decoder decision. No station name is copied. A 5.8 s acquisition timeout, interruption or lost FM route invalidates the station and requests CMU fallback when safe.
- **Return to CMU media (`CmdReleaseTuner` `0x0122`).** Send this command to leave FM. Wait for `Released` before restoring USB or projection. A release while already on CMU still emits `Released`. A temporary call, prompt or Reverse defers switching, with a fresh 5.8 s confirmation window when switching can resume. `CmdSetAudioFocus` continues to manage temporary focus independently. An idle or unknown `EvtTuner.freq_khz=0` is never a release acknowledgment.
- **RDS/RBDS & HD metadata (`EvtTuner` `0x000B`):** Layer 1 absorbs Mazda's dual-bus radio split below the API; UART5 RS-485 (`/dev/ttymxc4`, `500 kbps` 8N1 SDLP) carries RDS-TMC 4-block groups, HD Radio data services, Japan VICS, and HD DSQM, while VIP SPI (`VBS_RADIO`) carries analog FM `PS`/`RT`/`PTY`/`PI` strings (see [`docs/UART5_SDLP_RDS.md`](UART5_SDLP_RDS.md); currently `SimulatorOnly` pending live-car TAU verification).
- **Presets:** Guest-owned (no hardware TAU preset opcode). Persist `{band, freq_khz, label}` in `$MZD_GUEST_DIR` and recall via `CmdTuneRadio`.

### 6.6 Audio, Bose EQ, EvtVolumeUi, and Night Trim Ranges

- **Volume ceilings & per-stream bounds:** Read `EvtHello.max_volume` / `state.shm.max_volume` (`0..=63` on both Bose and Standard Mazda Gen-1 TAU; `MZD_FLAG_BOSE_AMP` indicates Bose trim). Defaults: `Media` = `24` (`0..=max_volume`), `Nav`/`Chime` = `28` (`4..=max_volume`, `PROMPT_MIN_VOLUME = 4`), `Voice` = `28` (`0x0245[1]` ringtone/voice prompt slot), `Call` = `30` (`0x0245[0]` BTHF slot).
- **Focus priority & latch:** `Call > Voice > Nav|Chime > Media`. Active `Call`/`Voice` automatically enables `MSG_MIC_PWR_EN`. After a prompt/call ends, `latched_stream` holds for `2,500 ms` (`STICKY_LATCH_MS`) or while `CmdSetVolumeHudHold { active: true }` (`0x0104`) is held. `CmdSetMute` (`0x0102`) mutes `Media` only and never clears an active prompt latch.

<!-- generated:protocol-audio-eq:start -->
| `AudioEqParam` (`u8`) | Range (`i8`) | Default | Hardware Scope | VIP PID (`0x0189`) |
|---|---|---|---|---|
| `0` `Bass` | `-6..=+6` | `0` | Bose & Standard (`Verified`) | `0x2C` (signed `i8` `-6..=+6`) |
| `1` `Treble` | `-6..=+6` | `0` | Bose & Standard (`Verified`) | `0x2E` (signed `i8` `-6..=+6`) |
| `2` `Fade` | `-8..=+8` | `0` | Bose & Standard (`Verified`) | `0x30` (signed `i8` `-8..=+8`) |
| `3` `Balance` | `-8..=+8` | `0` | Bose & Standard (`Verified`) | `0x32` (signed `i8` `-8..=+8`) |
| `4` `SpeedVolume (ALC)` | `0..=7` | `0` | **Standard only** (`Unsupported` if `bose_amp`) | `0x34` (`0..=7`) |
| `5` `Centerpoint` | `0..=1` *(bool)* | `0` | **Bose only** (`Unsupported` if `!bose_amp`) | `0x83` (TX `1`=off/`2`=on; RX `0`/`1`) |
| `6` `Audiopilot` | `0..=1` *(bool)* | `0` | **Bose only** (`Unsupported` if `!bose_amp`) | `0x84` (TX `1`=off/`2`=on; RX `0`/`1`) |
<!-- generated:protocol-audio-eq:end -->

- **EQ guards & single source of truth:** Canonical bounds live in `mzd-protocol` (`AudioEqParam::bounds()` / `canonical_descriptors()`) and `sdk/include/mzd.h` (`MZD_EQ_*_MIN`/`MAX`). `CmdSetEq` (`0x0105`) returns `AckStatus::InhibitedByReverse` in Reverse, `Unsupported` for trim-incompatible params (Bose-only `Centerpoint`/`Audiopilot` on standard trims, or Standard-only `SpeedVolume` on Bose trims), and `InvalidValue` out of range. Inspect `EvtHello.verified_eq_mask` (`1 << param`) and `EvtHello.audio_eq` (or call `HalHello::eq_descriptor()` / `HalHello::is_eq_live()` in Rust).
- **`EvtVolumeUi` (`0x0011`) semantics:** Layer 1 consumes `RotaryId::Volume`, `CarKey::SwcVolUp`, `SwcVolDown`, and `SwcMute` completely below the API (never emitting them raw on `input.sock`) and publishes normalized volume state via `state.shm`, `EvtAudio`, and `EvtVolumeUi`. `user_initiated == 1` reports a genuine driver-initiated volume/mute change (`event_origin`: `0`=`UserKnob`, `1`=`UserSwc`, `2`=`UserMute`, `3`=`HardwareSync`); initial `500 ms` TAU `0x019b` boot bursts, stream-switch echoes, and unchanged resyncs emit `user_initiated == 0`. Guests choose how to present volume feedback. `SwcMute` sets `display_stream = Media` while keeping `latched_stream` intact.
- **Night brightness trim (`CmdSetNightTrim` `0x0116`) & perceptual gamma-2.0 start/stop fade choreography:** Signed `step: i8` in **`-5..=+5`** (default `0`, `InvalidValue` outside range; persisted in Layer-1 `hw-prefs.cfg`). Maps directly onto the Stock `74.00.324A` 11-step Night PWM table `[10, 20, 30, 50, 90, 150, 250, 390, 620, 940, 1500]` (step `-5` = PWM `10`, never `0`; Reverse enforces Night floor `>= 233`) without modifying Day brightness (`CmdSetBrightness` `0x0110` / `CmdSetBrightnessStep` `0x0111`, Day table `[100, 230, 500, 1140, 2430, 5000, 5890, 6670, 7440, 8450, 9800]`, Reverse Day floor `>= 1500`). All smooth LVDS backlight transitions interpolate in perceptual gamma-2.0 luminance space (`L = sqrt(v)`): `340 ms` wake reveal, `380 ms` screen-off dim, `0..=3000 ms` transient `CmdSetBacklightScale` (`0x0119`), and `180 ms` ACC-OFF / dark `PowerHold` power-sleep fade-out followed by a `30 ms` LVDS `SleepMode(6)` settle (`210 ms` total, inside the `250 ms` quiesce budget before VIP `PowerdownReady`). FMVSS 111 Reverse cancels any active fade in `0 ms` with Reverse-floor PWM, and emergency `LowVoltage`/`Thermal` shutdowns cut dark in `0 ms`.

### 6.7 Vehicle Settings Schema and Maintenance Reminders

<!-- generated:protocol-vehicle-settings:start -->
| `key_id` (`u16`) | Enum / Canonical Key | `value_kind` | Wire Type & Meaning |
|---:|---|---|---|
| `0` | `Custom` (`""`) | `0` or `1` | Custom string key carried in `MZD_TLV_SETTING_KEY` (`0x000F`); `mask_bit() == 0` |
| `1` | `WalkAwayLock` (`walk_away_lock`) | `0` (`Bool`) | `0`=off, `1`=on: SSU `0x013B p[1]` / `0x0135 [DD 84]` Auto-lock doors on walk-away |
| `2` | `ThreeBlinkTurnSignal` (`three_blink_turn_signal`) | `0` (`Bool`) | `0`=off, `1`=on: RBCM `0x013A p[5]` / `0x0129 [DD 16]` 3-flash lane-change turn signal |
| `3` | `AutoHeadlightSensitivity` (`auto_headlight_sensitivity`) | `1` (`Int`) | `1..=5` (`1`=Dark..`5`=Light): RBCM `0x013A p[7]` / `0x0129 [DD 18]` auto headlamp sensitivity |
| `4` | `HudHeight` (`hud_height`) | `1` (`Int`) | `-13..=+13`: ADD HUD `0x0124 b6`/`0x0115` (`14 - wire`) / `0x0133 [DD 5C]` vertical height |
| `5` | `InteriorLightTimeoutSec` (`interior_light_timeout_sec`) | `1` (`Int`) | `7\|15\|30\|60` s (`7`=7.5 s): RBCM `0x013A p[2]` / `0x0129 [DD 13]` door-closed fade timeout (LUT `1↔15,2↔7,3↔30,4↔60`) |
| `6` | `AutoRelockTimeSec` (`auto_relock_time_sec`, alias `auto_relock_s`) | `1` (`Int`) | `30\|60\|90` s: SSU `0x013B p[2]` / `0x0135 [DD 85]` auto-relock delay if no door opens |
| `7` | `RainSensingWipers` (`rain_sensing_wipers`) | `0` (`Bool`) | `0`=off, `1`=on: RBCM `0x013A p[6]` / `0x0129 [DD 17]` automatic rain-sensing wipers |
| `8` | `DoorLockMode` (`door_lock_mode`) | `1` (`Int`) | `0..=5` (AT6 `DA 24` `5↔0x0A`), `0..=4` (AT5 `DD 12`), or `0..=2` (MT `DD 1A`): RBCM `0x013A` auto door-lock mode |
| `9` | `HudBrightness` (`hud_brightness`) | `1` (`Int`) | `-20..=+20`: ADD HUD `0x0161` / `0x0133 [DD 60]` (`wire = b + 20`) manual brightness offset |
| `10` | `HudTilt` (`hud_tilt`) | `1` (`Int`) | `-3..=+3`: WHUD/J78 (`hud_type == 2`) `0x0124 b12` / `0x0133 [D9 1C]` (`wire = r + 3`) horizon tilt |
| `11` | `InteriorLightDoorOpenMin` (`interior_light_door_open_min`) | `1` (`Int`) | `10\|30\|60` min: RBCM `0x013A p[3]` / `0x0129 [DD 14]` door-open interior light timeout (LUT `1↔30,2↔60,3↔10`) |
| `12` | `HeadlightOffTimerSec` (`headlight_off_timer_sec`) | `1` (`Int`) | `0\|30\|60\|90\|120` s: RBCM `0x013A p[4]` / `0x0129 [DD 15]` headlight auto-off timer |
| `13` | `KeylessUnlockMode` (`keyless_unlock_mode`) | `1` (`Int`) | `0`=All Doors, `1`=Driver Once / All Twice: SSU `0x013B p[3]` / `0x0135 [DD 86]` |
| `14` | `KeylessBeepVolume` (`keyless_beep_volume`) | `1` (`Int`) | `0..=3` (`0`=Off, `1`=Low, `2`=Medium, `3`=High): SSU `0x013B p[4]` / `0x0135 [DD 87]` |
| `15` | `TurnSignalVolume` (`turn_signal_volume`) | `1` (`Int`) | `0`=Low, `1`=High: HEC `0x0139 p[5]` / `0x012F [DD 7A]` turn signal click volume |
| `16` | `HeadlightOnWarningVol` (`headlight_on_warning_vol`) | `1` (`Int`) | `0..=2` (`0`=Off, `1`=Low, `2`=High): HEC `0x0139 p[3]` / `0x012F [DD 78]` lights-on chime volume |
| `17` | `BsmVolume` (`bsm_volume`) | `1` (`Int`) | `0..=2` (`0`=Off, `1`=Low, `2`=High): HEC `0x0139 p[9]` / `0x012F [DD 7E]` blind-spot monitor alert volume |
| `18` | `BsmEnabled` (`bsm_enabled`) | `0` (`Bool`) | `0`=off, `1`=on: HEC2 `0x016E p[6]` / `0x012F [D9 36]` blind-spot monitoring master enable |
| `19` | `FuelTripASync` (`fuel_trip_a_sync`) | `0` (`Bool`) | `0`=off, `1`=on: HEC `0x0139 p[11]` / `0x012F [DD 80]` sync avg fuel economy reset with Trip A |
| `20` | `HighBeamControl` (`high_beam_control`) | `0` (`Bool`) | `0`=off, `1`=on: FSC2 `0x013F p[1]` / `0x0127 [DD 0B]` automatic high-beam control (HBC) |
| `21` | `LdwsAlertSound` (`ldws_alert_sound`) | `1` (`Int`) | `0`=Beep, `1`=Rumble, `2`=Vibration: HEC `0x0139 p[4]` / `0x012F [DD 79]` LDWS alert sound |
| `22` | `LdwsVolume` (`ldws_volume`) | `1` (`Int`) | `0`=Low, `1`=Medium, `2`=High: HEC `0x0139 p[8]` / `0x012F [DD 7D]` LDWS alert volume |
| `23` | `HudActive` (`hud_active`) | `0` (`Bool`) | `0`=off, `1`=on: ADD HUD `0x0134 b8` / `0x0133 [DD 5D]` display active enable |
| `24` | `HudAutoBrightness` (`hud_auto_brightness`) | `0` (`Bool`) | `1`=Auto (`wire 0`), `0`=Manual (`wire 1`): ADD HUD `0x0178` / `0x0133 [DD 5F]` auto brightness control |
| `25` | `HudCalibration` (`hud_calibration`) | `1` (`Int`) | `-2..=+2`: ADD HUD `0x0177` / `0x0133 [DD 5E]` (`wire = c + 2`) auto-brightness calibration trim |
| `26` | `DistanceUnitMiles` (`distance_unit_miles`) | `0` (`Bool`) | `0`=km (`wire 1`), `1`=mi (`wire 2`): Cluster `0x0124 b1/b2` / `0x0131 [DD 4C]` distance unit |
| `27` | `TempUnitFahrenheit` (`temp_unit_fahrenheit`) | `0` (`Bool`) | `0`=°C (`wire 1`), `1`=°F (`wire 2`): Cluster `0x0124 b3/b4` / `0x0131 [DD 4E]` temperature unit |
| `28` | `DrlEnabled` (`drl_enabled`) | `0` (`Bool`) | `0`=off, `1`=on: RBCM `0x013A p[8]` / `0x0129 [DD 19]` daytime running lights (trim-dependent) |
| `29` | `ComingHomeLightSec` (`coming_home_light_sec`) | `1` (`Int`) | `0\|30\|60\|90\|120` s: RBCM `0x013A p[11]` / `0x0129 [DA 22]` coming-home light timer (trim-dependent) |
| `30` | `LeavingHomeLight` (`leaving_home_light`) | `0` (`Bool`) | `0`=off, `1`=on: RBCM `0x013A p[12]` / `0x0129 [DA 23]` leaving-home light enable (trim-dependent) |
| `31` | `AfsEnabled` (`afs_enabled`) | `0` (`Bool`) | `0`=off, `1`=on: HEC `0x0139 p[14]` / `0x012F [DF 51]` adaptive front-lighting system (AFS, trim-dependent) |
| `32` | `SbsEnabled` (`sbs_enabled`) | `0` (`Bool`) | `0`=off (`wire 1`), `1`=on (`wire 2`): CCM `0x0142 p[1]` / `0x012D [DD 30 01 DD 31]` Smart Brake Support (SBS) enable (gated on `0x0123 BF05` SBS trim; unified under `ScbsEnabled` on camera SCBS trims) |
| `33` | `SbsWarningDistance` (`sbs_warning_distance`) | `1` (`Int`) | `0`=Far, `1`=Near (`0..=1`, CCM `0x0142 p[2]` / `0x012D [DD 32]`, hidden in EU/UK `BF01=3\|4`) or `0`=Far, `1`=Medium, `2`=Near (`0..=2`, camera FSC1 `0x013E p[8]` / `0x0125 [DA 27]`, active on camera SCBS trims `BF09=4\|5`); exact trim bounds in `VEH_SETTING_DESC` |
| `34` | `DrssEnabled` (`drss_enabled`) | `0` (`Bool`) | `0`=off (`wire 1`), `1`=on (`wire 2`): CCM `0x0142 p[3]` / `0x012D [DD 30 01 DD 33]` Distance Recognition Support System (DRSS) enable (gated on `0x0123 BF05`) |
| `35` | `DrssWarningDistance` (`drss_warning_distance`) | `1` (`Int`) | `0`=Far (`wire 1`), `1`=Medium (`wire 2`), `2`=Near (`wire 3`): CCM `0x0142 p[4]` / `0x012D [DD 30 01 DD 34]` DRSS alert distance (gated on `0x0123 BF05`) |
| `36` | `SbsVolume` (`sbs_volume`) | `1` (`Int`) | `0`=Off (`wire 1`), `1`=Low (`wire 2`), `2`=High (`wire 3`): HEC `0x0139 p[6]` / `0x012F [DD 76 01 DD 7B]` SBS/SCBS buzzer volume (gated on `0x0123 BF05` SBS or `BF09=4\|5` camera SCBS) |
| `37` | `ScbsEnabled` (`scbs_enabled`) | `0` (`Bool`) | `0`=off, `1`=on: Smart City Brake Support (SCBS) enable gated on `0x0123 BF09`: laser trims (`2\|3`) use HEC `0x0118 p[6]` / `0x0131 [DD 51 0\|1]`; camera trims (`4\|5`) use FSC1 `0x013E p[7]` / `0x0125 [DD 01 01 DA 26 1\|2]` |
| `38` | `LdwsTiming` (`ldws_timing`) | `1` (`Int`) | `0`=Adaptive (`wire 1`), `1`=Before Line (`wire 2`), `2`=At Line (`wire 3`), `3`=After Line (`wire 4`): FSC1 `0x013E p[1]` / `0x0125 [DD 01 01 DD 02]` (gated on `0x0123 BF06` LDW trim; NA advertises `1..=2`, non-NA `0..=3`) |
| `39` | `LdwsWarningSensitivity` (`ldws_warning_sensitivity`) | `1` (`Int`) | `0`=Often (`wire 1`), `1`=Medium (`wire 3`, non-NA only), `2`=Rare (`wire 4`): FSC1 `0x013E p[2]` / `0x0125 [DD 01 01 DD 03]` LDWS warning sensitivity (sparse LUT, gated on `0x0123 BF06` LDW trim) |
<!-- generated:protocol-vehicle-settings:end -->

- **Dynamic trim discovery (`EvtHello.verified_bcm_mask`, per-trim bounds & live re-broadcast):** Bit `(1u32 << (key_id as u16))` covers `key_id 1..=31` and is set **only** when the real car ECU proves capability (`status_byte in 1..=254` on `0x013A`/`0x013B`/`0x0139`/`0x016E`/`0x013F`, `hud_equipped == true` on `0x0124`, or uninhibited `*_Actl != 1 && unit in 1..=2` on `0x0124`; `HudTilt` gated strictly on WHUD/J78 `hud_type == 2` or verified non-zero rotation RX). **Important (`key_id >= 32`):** Because `verified_bcm_mask` is a `u32`, safety settings with `key_id >= 32` (`32..=39`: `SbsEnabled`, `SbsWarningDistance`, `DrssEnabled`, `DrssWarningDistance`, `SbsVolume`, `ScbsEnabled`, `LdwsTiming`, `LdwsWarningSensitivity`) have `mask_bit() == 0` (bit 0 of `verified_bcm_mask` is never set for them) and **must be discovered via `EvtHello.vehicle_settings` (`VEH_SETTING_DESC` TLVs) or `HalHello::is_setting_live()` / `HalHello::setting_descriptor()`**, never via `verified_bcm_mask` alone. Each `VEH_SETTING_DESC` (`0x0005`, `8 B` header) carries additive signed per-trim bounds (`flags` bit `0` = `MZD_VEH_SETTING_DESC_FLAG_HAS_BOUNDS`, bytes `6..=7` = `min_val: i8`, `max_val: i8`) exposing exact live trim limits (notably `DoorLockMode` `0..=2` MT, `0..=4` AT5, or `0..=5` AT6, plus regional `SbsWarningDistance` / `LdwsTiming` bounds) via `HalHello::setting_bounds()` / `VehicleSettingDescriptor::effective_bounds()` (falling back to canonical defaults on legacy daemons). `mzdd` starts strictly fail-closed (`verified_bcm_mask = 0` -> `Unsupported` on bench CMUs and unequipped trims), broadcasts a fresh `HalFrame::Hello` followed by `EvtVehicleSetting` whenever capabilities or bounds change at runtime, and replays cached values on connect. `CmdSetVehicleSetting` (`0x0140`) enforces `InhibitedByReverse` in Reverse, `Unsupported` when unregistered, `DisabledByPolicy` when `MZD_BCM_LIVE_TX=0`, `BlockedByInterlock` when ignition is not `Run` (IG-ON) / `!acc_on` / `stealth_dark` / `quiescing` or (for chassis/door/lighting/turn/safety writes) while moving / in Drive-Low-Reverse, `InvalidValue` on kind/range/discrete LUT mismatch (including dynamic `DoorLockMode` AT6/AT5/MT bounds), and a `450 ms` per-key TX echo guard against stale periodic RX frames (cleared across ACC wake/sleep transitions). ADD HUD manual brightness (`HudBrightness`, `-20..=+20` <-> `0..=100%` <-> wire `0..=40`) shares canonical pure-integer helpers across `mzd-protocol` (`hud_brightness_step_to_pct`, `hud_brightness_pct_to_step`, `hud_brightness_pct_to_step_checked`) and `sdk/include/mzd.h` (`mzd_hud_brightness_*`). Render only settings present in `EvtHello.vehicle_settings` (or call `HalHello::setting_descriptor()` / `HalHello::is_setting_live()` in Rust).
- **Maintenance Reminders & i-ELOOP:** Native Mazda VIP/CAN i-ELOOP / i-stop / fuel-economy (`EvtEnergyEconomy` `0x001E`), flexible oil life & cluster maintenance wrench (`EvtMaintenance` `0x0021`), and fail-closed maintenance actions (`CmdMaintenanceAction` `0x0142`) are exposed opt-in behind `MZD_GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`); see **`§6.12`** below. Custom Guest-defined service schedules (date or locally tracked mileage) remain plain atomic files in `$MZD_GUEST_DIR` (`/var/lib/mzd/guest/<id>/`).

### 6.8 Time Sources & Plain-Linux System Clock

`mzd-kit` separates **time observations** (car/hardware facts) from **system clock policy** (plain Linux):

- **No custom set-clock HAL opcode and no `[permissions]` sandbox wall:** Guests run with full Linux root freedom above the unbrickable boot/USB boundary (zero capability stripping) and call standard Linux `clock_settime(CLOCK_REALTIME, ...)` / `settimeofday()` / `/dev/rtc0` ioctls directly whenever they want to update the wall clock (any representable date is allowed (including `1975`) while all Layer-1 safety timers remain strictly on `CLOCK_MONOTONIC`).
- **Independent observations (`EvtTimeObservation`, `0x0014`, 32 B):** Layer 1 reports each source independently without choosing a winner, replaying the latest observation per active source on `hal.sock` connect:
  - `source` (`TimeSource` / `MZD_TIME_SRC_*`): `0`=`Unknown`, `1`=`Gnss` (NMEA-0183 UTC with 1024-week GPS rollover normalized below the API; Mazda Gen-1 UART3 @ `115200 8N1` read-only driver wired with `T=0` `gpio-115`/`gpio-135` strap-aware GPIO init for Legacy ST Teseo II `STA8088` and WCP u-blox `NEO-M8L`; live sky-antenna and WCP silicon confirmation pending), `2`=`Rtc` (read-only `/dev/rtc0` i.MX6Q SNVS RTC probe), `3`=`VehicleBus`, `4`=`Sim`. Phone/CarPlay time originates independently from `cprxd` (`/run/cprxd/control.sock` `time_observation` with identical field semantics).
  - `utc_ms: i64`: signed Unix epoch ms (`1970-01-01T00:00:00Z`, negative pre-1970 and 1975 allowed; zero opinionated year bounds).
  - `observed_mono_ms: u64`: `CLOCK_MONOTONIC` ms at RX (immune to `CLOCK_REALTIME` steps; compute age & forward projection via `now_mono_ms - observed_mono_ms`).
  - `flags`: `bit 0`=`VALID` (`0` = source lost / unavailable), `bit 1`=`HAS_UTC_OFFSET` (total local-minus-UTC minutes including DST), `bit 2`=`HAS_DST_OFFSET` (DST component minutes), `bit 3`=`HAS_UNCERTAINTY` (`±uncertainty_ms`).
- **Continuous vehicle uptime clock (`EvtVehicleClock`, `0x0025`, fixed `16 B` `struct mzd_evt_vehicle_clock`, opt-in `MZD_GUEST_CAP_EXTENDED_TELEMETRY`):** Exposes Mazda's continuous `0x0123 0xC000` `GlobalRealTime` counter (`u32 LE`, `0.1 s/LSB` deciseconds, `0xFFFFFFFF` = SNA) + `pwMdeExtern_D_Actl` (`power_mode_raw`) and `0x0123 0xBF00` `ig_OnTimer` (`u16 LE`, `1 s/LSB`, `0xFFFF` = SNA). Layer 1 emits immediately on first observation, any newly-valid flag bit (`MZD_VEHICLE_CLOCK_FLAG_HAS_GRT | HAS_IG_TIMER | HAS_POWER_MODE`), any `power_mode_raw` change, or a counter discontinuity (`> 2 s` `global_real_time_ds` jump / backwards roll or `> 3 s` `ig_on_timer_s` jump / reset), throttles steady ticks to `>= 10 s`, anchors `observed_mono_ms` to the latest valid `global_real_time_ds` sample once `HAS_GRT` is set (so interleaved `0xBF00` ticks never skew projection), and replays the latched snapshot on `CmdGuestReady(MZD_GUEST_CAP_EXTENDED_TELEMETRY)`. Simulator injection uses `CmdSimInject` kind `22` (`MZD_SIM_INJECT_VEHICLE_CLOCK`; `flags == 0` resets).
- **Optional Guest-side helpers (outside Layer 1):** `mzd_protocol::time_helper` (`TimePolicyTracker`, `GlobalRealTimeAnchor`, `set_system_clock_utc_ms`) is an optional convenience helper Guests may use, customize, copy, or ignore. Persisting a `GlobalRealTimeAnchor { anchor_utc_ms, anchor_grt_ds }` in `$MZD_GUEST_DIR` whenever a trusted wall clock (GNSS / phone / manual) coincides with a live `EvtVehicleClock` lets a Guest reconstruct offline `TimeObservation { source: TimeSource::VehicleBus, .. }` across cold boots with no RTC/GNSS/phone (`u32` deciseconds span `~13.62 years`; wrap-aware reconstruction accepts forward deltas `<= i32::MAX` deciseconds `≈ 6.8 years` and rejects SNA, backward rolls, and `i64` overflow fail-closed).

### 6.9 USB OS Bundle Prompt & Boot UI

`mzd-kit` lets any Guest OS participate in (or opt out of) safe Live-USB OS boot and Fast-Boot installation using the same safe-default / clean-opt-out pattern as Reverse camera rendering:

- **Removable-only probe (`EvtUsbBundleReady`, `0x0015`, 16 B + TLVs):** Optional default `mzdd` scans removable `/sys/block/sd*` USB devices (`removable == 1`, `size > 0`; never touches `mmcblk*` or `mtd*`), fast-filters for regular non-dot `*.mzd` ZIP archives (`PK\x03\x04`, `< 1 ms`, silently ignoring music/charging USBs), and verifies bundles read-only via `/bin/mzd-boot verify-bundle --bundle <FILE.mzd> --json`. When valid, Layer 1 broadcasts `EvtUsbBundleReady` (`present=1`, `can_install`, `has_initramfs`, `schema`, `kernel_bytes`, `initramfs_bytes`, `total_bytes`, plus optional TLVs `BUNDLE_NAME`, `BUNDLE_VERSION`, `BUNDLE_BOARD`, `BUNDLE_SHA256`, `BUNDLE_PATH`), sets `EvtLifecycle.usb_update_ready = true`, and replays `EvtUsbBundleReady` to newly connecting clients. Unplugging emits `EvtUsbBundleReady` with `flags = 0` (`present = 0`). Both `name` and `version` are optional (`""` when omitted; Guests may fall back to `<unnamed>`).
- **Safe-by-default hosted prompt (`GUEST_CAP_BOOT_UI = 0`):** When parked (`speed_kph_x10 == 0`), `ACC_ON`, and non-Reverse, `mzdd` requests a **non-lethal** cooperative DRM yield (`EvtYieldDrmMaster { reason: BootPrompt (3), deadline_ms: 500 }`).
  - If the Guest replies `CmdDrmYielded` (`0x0117`), `mzdd` sets `DRM_FAILOVER=1`, isolates non-volume input from `input.sock` (while keeping Layer-1 volume controls active), and hosts `/bin/mzd-boot usb-prompt --stdin-keys --no-hw-io --bundle <FILE.mzd>` (DRM + `stdin` only: `mzdd` retains exclusive VIP/WDI/GPIO43/LVDS ownership).
  - If the Guest ignores `EvtYieldDrmMaster(BootPrompt)` past `500 ms`, `mzdd` cancels the prompt **without evicting or `SIGKILL`ing the Guest** (`GUEST_READY=1` and `/run/mzd/healthy` remain intact).
  - Reverse (`FMVSS 111`), vehicle motion (`speed > 0`), `ACC_OFF`, or USB unplug preempts an active prompt in `<= 15 ms` and dismisses it for that insertion so stopping at a red light does not re-pop the prompt.
- **Zero-interference opt-out (`GUEST_CAP_BOOT_UI = 1 << 1`):** Guests that render their own USB OS prompt/update UI pass `MZD_GUEST_CAP_BOOT_UI` in `CmdGuestReady { caps }` (`0x0161`). Layer 1 still verifies USB bundles and delivers `EvtUsbBundleReady` (`0x0015`), with **zero** `EvtYieldDrmMaster(BootPrompt)` and **zero** `DRM_FAILOVER` interference.
- **Interlock-guarded actions (`CmdUsbUpdate` `0x0167` & `CmdUninstall` `0x0166`):** `CmdUsbUpdate` accepts an optional 1-byte `mode` (`0` = `MZD_USB_UPDATE_INSTALL` [also default for legacy `0 B` frames], `1` = `MZD_USB_UPDATE_TRY`, `2` = `MZD_USB_UPDATE_APPLY_STAGED`). `Install` and `Try` require a verified USB bundle (`BadRequest` if absent); `ApplyStaged` requires no USB stick and consumes a Guest-staged `.mzd` bundle at `p4:/mzd-boot/persist/mzd/staged-update.mzd` (quarantined to `p4:/mzd-boot/staged-update.verifying.mzd`, verified by `mzdd` via `/bin/mzd-boot verify-bundle --bundle <FILE.mzd> --json` requiring `initramfs_install_error == null`, atomically renamed in one syscall to `p4:/mzd-boot/staged-update.mzd`, arming `p4:/mzd-boot/next-action = apply-staged-update` and `MZB1 = boot-menu`, and returning an honest non-OK `CmdAck` without stopping Guest/workers if pre-reboot verification or handoff fails). All modes fail closed (`BlockedByInterlock`) in Reverse, while moving, or with `ACC_OFF`; `Install`, `ApplyStaged`, and `CmdUninstall` additionally enforce calibrated battery `>= 11.0 V` (`MIN_SAFE_BATTERY_MV` / `MZD_MIN_SAFE_BATTERY_MV`) and a verified Two-Stage installation (`p4:/mzd-boot/os/meta.toml` + kernel-RO `p3:/mzd-boot/factory/` Stock backups, rejecting Live-USB Try). Simulator injection uses `CmdSimInject` kind `12` (`MZD_SIM_INJECT_USB_BUNDLE`).

### 6.10 Powertrain, Environmental, Fuel & EPAS Telemetry (`EvtPowertrain`, `0x0016`)

Additive fixed `32 B` C-ABI event (`struct mzd_evt_powertrain` in `sdk/include/mzd.h`) aggregating car-verified Tier-1 vehicle bus telemetry without changing `state.shm` or `EvtVehicle`:

- **Explicit presence bitmask (`valid_mask: u32`, `MZD_PT_VALID_*`):** Bits `0..=10` indicate which fields have been observed so `0 RPM` or `0 °C` is never confused with an unobserved field. Unknown upper bits are ignored cleanly by decoders for v1 forward compatibility.
- **Car-verified Mazda Gen-1 sources (`docs/VIP_SPI_MAP.md`):**
  - `0x015B` (`MSG_ENGINE_VEHICLE_THROTTLE`): `engine_rpm` (`u16@3 * 2`, bit 0), `pcm_speed_kph_x100` (`u16@1` in `0.01 km/h`, bit 1), `accel_pedal_raw` (`u16@5`, bit 2).
  - `0x0107` (`MSG_POWERTRAIN_DATA`): `coolant_temp_c` (`b1 - 40` °C, bit 3), `baro_kpa` (`b4 * 2` kPa, bit 4).
  - `0x0123` (`MSG_GCC_TELEMETRY`, little-endian `u16` sub-opcodes): `0xC001` `odometer_km` (`u32@2`, bit 5) and `ambient_temp_c` (`b6 - 40` °C, bit 6); `0xC000` `can_battery_mv` (`b7 * 250` mV, bit 7; coarse CAN rail kept separate from the calibrated `18 mV` ATOD ADC rail in `EvtPower`/`state.shm`).
  - `0x011B` (`MSG_HEC_MULTI_SWITCH_FUEL`, strictly `mask == 0x04`): `fuel_level_raw` (`b1`, bit 8).
  - `0x0119` (`MSG_EPAS_CONTROL`): `steering_torque` (`b2 - 128`, signed, bit 9) and `epas_assist_power` (`b1`, bit 10). When `bit 0` (PID `0xD904` `SteWhlComp_An_Est`, `(raw - 16000) * 0.1°`, fault `>= 0x7FFE`) is present, it updates `state.shm.steering_deg_x10` and `EvtVehicle`; trailing `payload[7..10]` stale `0x0116` buffer bleed on `mask=0x7E` frames is ignored.
- **Incremental merge & connect replay:** Layer 1 merges partial deltas from each CAN frame into a single coherent `PowertrainTelemetry` snapshot, suppresses duplicate unchanged broadcasts, and replays the latest non-empty `EvtPowertrain` to newly connecting clients (omitted before any field is observed). Simulator injection uses `CmdSimInject` kind `13` (`MZD_SIM_INJECT_POWERTRAIN`; passing `valid_mask == 0` clears the snapshot).

### 6.11 On-Board GNSS Fix & Verified NMEA Stream (`EvtGnssFix`, `0x0017`)

Additive fixed `48 B` C-ABI event (`struct mzd_evt_gnss_fix` in `sdk/include/mzd.h`) plus `0..=4` optional `MZD_TLV_NMEA_SENTENCE` (`0x0019`) TLVs streaming normalized on-board GNSS fixes to any Guest OS without coupling Layer 1 to any companion daemon:

- **Explicit presence bitmask (`valid_mask: u32`, `MZD_GNSS_VALID_*`):** Bits `0..=6` mark presence of `lat_e7`/`lon_e7` (`1e-7°` WGS84, bit 0), `alt_mm` (bit 1), `geoid_sep_mm` (bit 2), `speed_cm_s` (bit 3), `heading_mdeg` (`0..360_000`, bit 4), `hdop_e2` (`×0.01`, bit 5), and rollover-normalized `utc_ms` (bit 6). `fix_quality` (`MZD_GNSS_FIX_*`): `0`=`Invalid`, `1`=`Gps`, `2`=`Dgps`, `3`=`DeadReckoning`.
- **Bounded verified NMEA-0183 TLVs (`0x0019`):** Up to `4` checksum-verified ASCII sentences (`<= 120 B` each, `$xxGGA`/`$xxRMC`/`$xxVTG`/`$xxHDT`, no CR/LF; proprietary `$PSTM*` frames filtered out). Decoders reject malformed/bad-checksum/oversized NMEA TLVs fail-closed. When the Mazda Gen-1 ST Teseo II `STA8088` exhibits a 1024-week GPS date rollover, Layer 1 unfolds both `utc_ms` and the forwarded `$xxRMC` date field (with recomputed checksum) below the API.
- **Strictly read-only hardware transport:** On Mazda Gen-1 (`&uart3`, `115200 8N1` raw, with `T=0` runtime `gpio-115`/`gpio-135` strap-aware init in `/init` selecting Legacy ST Teseo II [`gpio-83=high`, `gpio-161=low`] vs WCP u-blox `NEO-M8L` [`gpio-83=low`, `gpio-161=high`] without static DTS hogs; live WCP silicon and sky-antenna confirmation pending), `mzdd` opens the serial port `O_RDONLY | O_NOCTTY | O_NOFOLLOW | O_CLOEXEC` (zero writes to the receiver), feeds both `EvtTimeObservation` (`0x0014`, `TimeSource::Gnss`) and `EvtGnssFix` (`0x0017`), and replays the latest `EvtGnssFix` to newly connecting clients. Simulator injection uses `CmdSimInject` kind `14` (`MZD_SIM_INJECT_GNSS_FIX`).

### 6.12 Extended Energy Economy & Maintenance Telemetry (`0x001E`, `0x0021`, `0x0142`)

Additive fixed-size C-ABI telemetry & fail-closed maintenance controls gated strictly behind client capability opt-in so earlier Guests sending `caps = 0x0003` **never** receive unknown opcodes:

- **Capability Opt-In (`MZD_GUEST_CAP_EXTENDED_TELEMETRY = 1 << 2`):** `mzdd` and `mzd-vm` deliver all additive extended telemetry opcodes (`EvtVehicleCapabilities` (`0x0018`, `32 B`), `EvtKeylessAndDriver` (`0x0019`, `20 B`), `EvtBodyLightingWipers` (`0x001A`, `24 B`), `EvtSafetyAndAdas` (`0x001B`, `32 B`), `EvtParkingSensors` (`0x001C`, `16 B`), `EvtVehicleDynamics` (`0x001D`, `24 B`), `EvtEnergyEconomy` (`0x001E`, `48 B`), `EvtHudStatus` (`0x0020`, `12 B`), `EvtMaintenance` (`0x0021`, `24 B`), `EvtVehicleWarnings` (`0x0022`, `24 B`), and `EvtVehicleClock` (`0x0025`, `16 B`)) **exclusively** to `hal.sock` clients that pass `MZD_GUEST_CAP_EXTENDED_TELEMETRY` in `CmdGuestReady { caps }` (`0x0161`). On opt-in, Layer 1 immediately unicasts any non-empty cached extended telemetry snapshots before replying `AckStatus::Ok`.
- **`EvtEnergyEconomy` (`0x001E`, fixed `48 B` `struct mzd_evt_energy_economy`):**
  - `valid_mask: u32` (`MZD_EEM_VALID_*`, bits `0..=15`) guards every signal group: unwrapped monotonic mod-`255` `0x0107` `odo_pulse_total` (`0.20 m/pulse`) and `fuel_pulse_total` (`200 µL/pulse`, `0xFF` SNA ignored), `0x0124` `cluster_avg_fuel_raw` (`0.01 L/100km`, `0xFFFD` over-range, `0xFFFF` SNA) + `AvgFuelEco_Rst_HEC` edge, `0x0124`/`0x0134` cluster distance & fuel units, `0x0147` i-ELOOP regen/capacitor bars, `0x0149` saved fuel & i-ELOOP Watts (`1 W/LSB`), `0x0179` energy flow enum & capacitor SOC level (`8` = VDM keep-prior sentinel), `0x0112` (`mask=0x02`) `regen_ctl_stat` (`0`=off, `1`=standby, `2`=active decel regen) & capacitor SOC `%`, `0x0153` (`CAN 0x20A`, `MZD_EEM_VALID_DCDC = 1 << 12`) DC-DC converter & bypass relay (`dcdc_flags`: `MZD_DCDC_FLAG_*` bits `0..=4`, `dcdc_out_u_rq`, `dcdc_soc_chrg_over_u_rq` `17`=12 V recovery cap / `31`=full 25 V EDLC regen), `0x0108` (`mask=0x01` only, ignoring `mask=0x02` EATC HVAC) & `0x0159` i-stop readiness/inhibit flags (`MZD_ISTOP_FLAG_*`, bits `0..=11`), `0x0175` (`b1:0xD802`) cylinder deactivation state, race-free equipment validity bits `MZD_EEM_VALID_REGEN_EQUIP (1 << 13)` (`regen_type == 2` = i-ELOOP via `0x0123 BF10`, `hw-prefs.cfg`, or live passive hardware proof from `0x0153`/`0x0112`/`0x0147`/`0x0149`) & `MZD_EEM_VALID_FUEL_EQUIP (1 << 14)` (`fuel_type ∈ {10, 11}` = i-stop via `0x0121`/`0x0123 C103`, matching factory energy-monitor trim gating; legacy `MZD_EEM_VALID_EQUIP_FLAGS = 1 << 10` remains set whenever either is set), live 12 V battery state of charge `MZD_EEM_VALID_BATT_SOC (1 << 15)` (`battery_soc_pct_x10`, `0..=1000` in `0.1%` units from `0x015E` `mask=0x01` `w2` at `0.1%/LSB` with `0x0123 0xBF00 p[6]` `0.5%/LSB` fallback), `0x011E` (`mask=0x02`) raw oil deterioration level, and `0x0139` `trip_reset_sync_mode`.
  - Continuous `0x0149` / `0x0107` / `0x0153` (`dcdc_out_u_rq`-only) updates are rate-limited to `<= 5 Hz` (`200 ms`); discrete state transitions (i-ELOOP flow/bars, `0x0153` `dcdc_flags` / `dcdc_soc_chrg_over_u_rq`, `regen_ctl_stat`, i-stop readiness/lamps, cylinder deactivation, equipment/unit changes) emit immediately. Rust Guests can use the safe semantic helpers on `EnergyEconomyEvent` (`fuel_unit`, `cluster_avg_fuel_l_per_100km_x100`, `cluster_avg_fuel_us_mpg_x10`, `cluster_avg_fuel_km_per_l_x10`, `cap_charge_bars`, `cap_soc_pct`, `regen_watts`, `elec_load_watts`, `is_regen_active`, `merge_from`) to handle Mazda SNA sentinels, `x <= 235` `99.9 US MPG` / `x <= 166` `60.0 km/L` clamping, and `0x0149`-over-`0x0147` active-regen precedence without duplicating edge cases. Simulator injection uses `CmdSimInject` kind `15` (`MZD_SIM_INJECT_ENERGY_ECONOMY`).
- **`EvtMaintenance` (`0x0021`, fixed `24 B` `struct mzd_evt_maintenance`):**
  - `valid_mask: u32` (`MZD_MAINT_VALID_*`, bits `0..=8`) reports flexible oil life (`0x011E b1+5`: `10 * (raw - 1)` for `raw in 1..=11`, `0xFF` SNA), PCM oil deterioration warning / active / reset-echo (`0x0157 p[7, 11, 8]`), oil level status monitor & sensor fault (`0x011E b1+8..9`), cluster maintenance wrench (`0x0143 p[3]`), and engine configuration (`0x0121 b0/b1` `fuel_type` & `ols_variant`).
  - **Polarity note:** Despite the CAN signal name, `oil_deterioration_pct` reports **oil life remaining** (`100` = fresh oil after reset, `0` = oil change due, `0xFF` = SNA). Rust Guests should prefer `MaintenanceEvent::oil_life_pct()`, `is_oil_warning_active()`, `is_wrench_active()`, and `merge_from()`. Simulator injection uses `CmdSimInject` kind `16` (`MZD_SIM_INJECT_MAINTENANCE`); Bluetooth SSP and bonded-device simulation use kinds `17` (`MZD_SIM_INJECT_BT_SSP`) and `18` (`MZD_SIM_INJECT_BT_DEVICES`).
- **`CmdMaintenanceAction` (`0x0142`, fixed `8 B` `struct mzd_cmd_maintenance_action`):**
  - `action: u8`: `0`=`PollEngineConf` (`0x01D5 [21 01]`, read-only), `1`=`ResetOilDeterioration` (`0x0131 [DD 4A 03]`; **always `0x03`, never `0x01`**), `2`=`SetScheduledDist` (`0x0145 [D9 30 u32 LE]`, `MZD_MAINT_SCHED_DIST_MAX = 0x0001FFFF` inactive sentinel), `3`=`SetScheduledPeriod` (`0x0145 [D9 31 period_u8]`, `<= 67 && != 31`, `MZD_MAINT_SCHED_PERIOD_INACTIVE = 67`), `4`=`ResetScheduledMaint` (`0x0131 [DD 52 val]`: `0`=clear, `1`=due), `5`=`ResetTireRotation` (`0x0131 [DD 53 val]`: `0`=clear, `1`=due), `6`=`ResetOilChange` (`0x0131 [DD 54 val]`: `0`=clear, `1`=due), `7`=`ResetAvgFuel` (`0x0131 [DD 4F val]`: `1`=reset), `8`=`SetOilMonitorMode` (`0x0131 [DD 4A 01=Fixed | 02=Flexible]`).
  - **Typed Rust constructors (avoid polarity & period-`31` traps):** Prefer `MaintenanceAction::set_scheduled_period_days`, `clear_scheduled_dist`, `clear_scheduled_period`, `clear_scheduled_maint`/`set_scheduled_maint_due`, `clear_tire_rotation`/`set_tire_rotation_due`, `clear_oil_change`/`set_oil_change_due`, `reset_avg_fuel` (note `0 = clear / 1 = due` on `DD 52/53/54` vs `1 = reset` on `DD 4F`), and `set_oil_monitor_fixed`/`set_oil_monitor_flexible`.
  - **Fail-closed safety interlocks (write actions `1..=8`):** Rejects with `InhibitedByReverse` in Reverse, `BlockedByInterlock` when moving (`speed_kph_x10 > 0`), `ignition != IgnitionState::Run` (IG1 OFF / ACC / cranking), `!acc_on`, `stealth_dark`, or `quiescing`, and `InvalidValue` on out-of-range actions or parameter values. Every executed action is recorded in `FlightRecorder`.

### 6.13 Extended Keyless, Body Lighting & Safety/ADAS Telemetry (`0x0019`..=`0x001B`)

Additive, strictly read-only fixed-size C-ABI telemetry events gated behind `MZD_GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`) with zero speculative VIP/CAN TX writes. Layer 1 merges incoming deltas into cached snapshots, suppresses duplicate unchanged frames (zero spam from high-rate `0x010C` ticks), and replays non-empty cached snapshots before `AckStatus::Ok` when a client opts in via `CmdGuestReady { caps }`.

- **`EvtKeylessAndDriver` (`0x0019`, fixed `20 B` `struct mzd_evt_keyless_driver`):**
  - `valid_mask: u32` (`MZD_KEYLESS_VALID_*`): `bit 0` = `0x0105` SmartKey status (`KeyLessControl_Status`, observed on car), `bit 1` = `0x0176` start-key driver ID (`Eng_StartKey`, statically decoded, `0` corpus hits in baseline 31-drive captures), `bit 2` = reserved for future `0x0136` DSM memory recall.
  - `engine_start_key: u16` (`0` = Unknown, `1..=5` = Driver `1..=5`, values `> 5` clamped to `0`, `0xFFFF` = `MZD_KEYLESS_START_KEY_UNSEEN`), `transmitter_no: u8` (`0x0105 p[11]`, separate CAN `0x274` bitfield unused by stock DriverID), `door_lock_state: u8` (`0x0105 p[12]`), `key_flags: u8` (`MZD_KEY_FLAG_*`: green ready, battery low, fob not found, power not off, buzzer, system check), `lamp_key_red: u8` (`0x0105 p[5]`), `escl_display: u8` (`0x0105 p[6]`).
  - Rust helpers: `KeylessDriverEvent::{driver_id, is_key_green, is_key_battery_low, is_key_not_found, merge_from}`. Simulator injection uses `CmdSimInject` kind `19` (`MZD_SIM_INJECT_KEYLESS_AND_DRIVER`; empty `valid_mask == 0` resets).
- **`EvtBodyLightingWipers` (`0x001A`, fixed `24 B` `struct mzd_evt_body_lighting_wipers`):**
  - `valid_mask: u32` (`MZD_BODY_VALID_*`): `bit 0` = `0x0122` 4 cabin doors + rear fog indicator, `bit 1` = `0x0101` turn signals/ESS/headlights/fogs/park/wipers/RLS/fluids, `bit 2` = `0x0120` hazard + stop lamp, `bit 3` = `0x0162` FBCM rear wiper, oil pressure warning, headlight fault.
  - `doors_ajar_mask: u8` (`MZD_DOOR_AJAR_*`: `bit 0` Driver `0x0122 p[4]`, `bit 1` Passenger `p[3]`, `bit 2` Rear-Left `p[2]`, `bit 3` Rear-Right `p[1]`; **Gen-1 VIP does not expose trunk/liftgate or hood ajar**). `EXT_LAMP_REAR_FOG` coalesces `0x0101 p[7]` and `0x0122 p[5]` without clobbering across frames. Instant cabin/lighting/wiper states emit with zero delay; live-CAN fluid/fault warning fields (`brake_fluid_level`, `washer_fluid_level` + `0x0143` slot-5 sensor equipment check, `EXT_LAMP_HEADLIGHT_FAULT`, and `oil_pressure_warn`) follow the Layer-1 5-second ignition allowable gate and `1.0 s` Set/Reset debounce (`§6.15`).
  - Rust helpers: `BodyLightingWipersEvent::{any_door_ajar, driver_door_ajar, passenger_door_ajar, rear_left_door_ajar, rear_right_door_ajar, is_high_beam, is_hazard_active, is_brake_lamp_on, is_front_wiper_active, merge_from}`. Simulator injection uses `CmdSimInject` kind `20` (`MZD_SIM_INJECT_BODY_LIGHTING_WIPERS`).
- **`EvtSafetyAndAdas` (`0x001B`, fixed `32 B` `struct mzd_evt_safety_adas`):**
  - `valid_mask: u32` (`MZD_SAFETY_VALID_*`): `bit 0` = `0x010D` RCM seatbelts/airbags/OCS/PAD, `bit 1` = `0x0110` BSM/RCTA, `bit 2` = `0x0120` indirect ABS TPMS, `bit 3` = `0x0104` ABS/DSC/TCS, `bit 4` = `0x010C` SCBS, `bit 5` = `0x010E` SmartBrake/ACC/LDW/HBC, `bit 6` = `0x0151` CCM radar blocked & DRSS fail.
  - **Polarity, corroboration, allowable gating & hardware limits:** `OCCUPANT_BUCKLE_DRIVER` (`0x010D p[9]`) and `OCCUPANT_BUCKLE_PASSENGER` (`p[10]`) are 1-bit booleans (`0` = unbuckled, `1` = buckled); `OCCUPANT_CRASH_FUEL_CUTOFF` is asserted strictly when `0x010D p[1] == 0x0A` (`6` = normal). On healthy Gen-1 IR-laser SCBS trims (`0x0123 0xBF09 p[7]` `ICA_Types == 2`), `0x010C p[10]` (`Camera_high_temperature`) toggles continuously at `~5 Hz`; matching factory warning logic, Layer 1 sets `MZD_ADAS_FAULT_CAM_OVERTEMP` (`bit 2`) strictly when `0x010C p[10] == 1` is corroborated by `LDW_Status_Lamp == 3`, `HBC_Status_Lamp == 3`, or `SCBS_OnOff == 1` (`0x0118 p[6]`) on camera-based SCBS trims (`ICA_Types ∈ {4, 5}`). Live-CAN `adas_fault_flags` (all 7 `MZD_ADAS_FAULT_*` bits, plus `0x0123 0xBF05` `pcs_mrcc_type` trim gates for `ACC_FAIL`/`PCS_FAIL`/`DRSS_FAIL`/`RADAR_BLOCKED`) and all three `0x0120` indirect TPMS warning fields (`tpms_lamp`, `tpms_display`, `tpms_buzzer`, non-HEV `fuel_type != 5`) require the Layer-1 5-second IG-ON allowable gate and `1.0 s` Set/Reset debounce (`§6.15`), while seatbelts, BSM/RCTA, DSC/ABS, `scbs_status`, and `adas_lamps_acc_ldw_hbc` remain 0 ms instant. Gen-1 Mazda3 uses **indirect ABS wheel-speed TPMS** (`0x0120` warning lamp/display/buzzer only; **zero per-wheel PSI bytes exist**; non-HEV vehicles emit TPMS alerts on `0x0120` `tpms_lamp`/`tpms_display`/`tpms_buzzer`, whereas HEV trims emit cluster TPMS alerts on `0x0143 p[8]` `MZD_WARN_TPMS`).
  - Rust helpers: `SafetyAdasEvent::{is_tpms_warning, is_bsm_left_alert, is_bsm_right_alert, is_airbag_warning, driver_seatbelt_buckled, passenger_seatbelt_buckled, merge_from}`. Simulator injection uses `CmdSimInject` kind `21` (`MZD_SIM_INJECT_SAFETY_AND_ADAS`).

### 6.14 Extended Vehicle Capabilities, Parking Sensors & Dynamics (`0x0018`, `0x001C`, `0x001D`)

Additive, strictly read-only fixed-size C-ABI telemetry events gated behind `MZD_GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`) with zero speculative VIP/CAN TX writes. Layer 1 merges incoming deltas into cached snapshots, suppresses duplicate unchanged frames, and unicast-replays any non-empty cached snapshots before `AckStatus::Ok` when a client opts in via `CmdGuestReady { caps }`.

- **`EvtVehicleCapabilities` (`0x0018`, fixed `32 B` `struct mzd_evt_vehicle_capabilities`, align `4`, zero padding):**
  - `observed_blocks_mask: u32` (`MZD_VEH_CAP_BLK_*`): per-block presence tracking across `bit 0..=9` (`0x0123 0xBF01..=0xBF10`), `bit 10` (`0xBF11` page `0x01`), `bit 11` (`0xBF11` page `0x11`), `bit 12` (`0xC103` model/body/fuel/gearbox/LHD), `bit 13` (`0xC104` `tire_circumference_mm`, rejecting `0`/`0xFFFF` SNA), `bit 14` (`0x0134` `HUD_ACTIVE_B` & `HUD_TYPE`), and `bit 15` (`0x0101 p[9]` `auto_light_off`). Allows Guests to distinguish an unobserved GCC block from an explicitly unequipped option. (`0xBF01` always takes precedence over `0xBF11` page `0x01` for `destination_region`.)
  - `feature_flags: u32` (`MZD_VEH_CAP_FEAT_*`): `bit 0` Bose amp (`BF10 p[7] == 2`), `bit 1` BSM (`BF07 p[6]`), `bit 2` i-ELOOP (`BF10 p[2] == 2`), `bit 3` BISG (`BF10 p[13]`), `bit 4` HUD active (`0x0134 p[10]`), `bit 5` Driver-ID UI (`BF11 p1[12]`), `bit 6` PSM sonar (`BF04 p[7]`), `bit 7` MRCC/PCS (`BF05 p[2]`), `bit 8` FSC/LKA (`BF06 p[2]` or `p[8]`), `bit 9` Auto-light-off (`0x0101 p[9]`), `bit 10` OEM CarPlay (`BF11 p1[15]`), `bit 11` OEM Android Auto (`BF11 p2[4]`), `bit 12` Top-View 360 (`BF11 p1[5]`), `bit 13` Rear Wide View (`BF11 p1[6]`), `bit 14` Left-Hand Drive (`C103 p[8] == 0x01`).
  - Raw trim scalars: `vehicle_type: u16` (`C103 p[3..=4]`), `tire_circumference_mm: u16` (`C104 p[2..=3]`), `brand` (`C103 p[2]`), `body_style` (`C103 p[6]`), `fuel_capability` (`C103 p[5]`), `gearbox_type` (`C103 p[7]`), `amp_type` (`BF10 p[7]`), `bsm_type` (`BF07 p[6]`), `regen_type` (`BF10 p[2]`), `pcs_mrcc_type` (`BF05 p[2]`), `psm_type` (`BF04 p[7]`), `hud_type` (`0x0134 p[11]`), `destination_region` (`BF01 p[2]` / `BF11 p1[7]`), `drive_type` (`BF01 p[3]`). Never includes VIN bytes (`0xC100..=0xC102`).
  - Rust helpers: `VehicleCapabilitiesEvent::{has_block, has_feature, has_bose_amp, has_bsm, has_ieloop, has_hud_active, has_psm, is_lhd, tire_circumference_mm, merge_from}`. Simulator injection uses `CmdSimInject` kind `23` (`MZD_SIM_INJECT_VEHICLE_CAPABILITIES`; `observed_blocks_mask == 0` resets).
- **`EvtParkingSensors` (`0x001C`, fixed `16 B` `struct mzd_evt_parking_sensors`, align `1`, zero padding):**
  - `valid_mask: u8` (`MZD_PARKING_VALID_*`): `bit 0` = `0x0114` 6-zone ultrasonic PSM sonar (`PARKING_VALID_SONAR_0114`), `bit 1` = `0x0102` camera view status (`PARKING_VALID_VIEW_0102`).
  - `status_flags: u8` (`MZD_PARKING_STATUS_*`): `bit 0` active (`0x0114 p[1]`), `bit 1` error (`0x0114 p[2]`), `bit 2` popup display request (`0x0114 p[10]`). `sys_variation: u8` (`0x0114 p[9]`).
  - `zones: [u8; 6]`: normalized from Mazda's `0x0114` wire byte order `[p[5], p[3], p[4], p[8], p[6], p[7]]` into intuitive **`[front_l, front_c, front_r, rear_l, rear_c, rear_r]`** (`0..=7` per zone; `0` = clear / unobserved). `camera_view_status: u8` (`0x0102 p[9]`), `view_system_status: u8` (`0x0102 p[7]`).
  - Rust helpers: `ParkingSensorsEvent::{has_sonar, has_view, is_active, is_error, is_display_requested, front_zones, rear_zones, any_zone_active, merge_from}`. Simulator injection uses `CmdSimInject` kind `24` (`MZD_SIM_INJECT_PARKING_SENSORS`; `valid_mask == 0` resets).
- **`EvtVehicleDynamics` (`0x001D`, fixed `24 B` `struct mzd_evt_vehicle_dynamics`, align `4`, zero padding, rate-limited `<= 20 Hz`):**
  - Right-handed **ISO 8855 / SAE Z-up** coordinates: **`+X` = Forward**, **`+Y` = Left**, **`+Z` = Up (`+CCW / Left turn`)**.
  - `valid_mask: u32` (`MZD_DYNAMICS_VALID_*`): `bit 0` yaw rate (`0x0116 p[1..=3]`), `bit 1` longitudinal acceleration (`0x0116 p[4..=6]`), `bit 2` hydraulic brake pressure (`0x0116 p[7..=9]`), `bit 3` lateral acceleration (`0x0169` `mask == 0x02` `0xD902 p[1..=3]`).
  - Exposes **both** raw wire counts/QFs (`yaw_rate_sum_raw`, `yaw_sample_count`, `long_accel_raw`, `long_accel_qf`, `brake_pressure_raw`, `brake_pressure_qf`, `lat_accel_raw`, `lat_accel_qf`) **and** factory-calibrated fixed-point `i16` values (`MZD_DYNAMICS_INVALID_I16 = -32768` / `i16::MIN` whenever unobserved or SNA):
    - `yaw_rate_deg_s_x10: i16` (`0.1 °/s`, `+CCW / Left`): `round((sum / cnt - 2047.0) * 10.0 / 26.5)` (`cnt > 0`, `sum < 4094 * cnt`).
    - `long_accel_cm_s2: i16` (`0.01 m/s²`, `+Forward`): `raw - 4000` (`qf == 3`, `raw <= 8191`).
    - `lat_accel_cm_s2: i16` (`0.01 m/s²`, `+Left`): `raw - 4000` (`qf == 3`, `raw <= 8191`).
    - `brake_pressure_kpa: i16` (`kPa`): `round(raw * 32.768 - 5000.0)` (`qf == 3`, `raw <= 762`; resting `152 ≈ -19 kPa`).
  - **Rate discipline & `0x0119` isolation:** `0x0116` and `0x0169` arrive at `~100 Hz` on HS-CAN. Layer 1 merges both frames, suppresses identical unchanged snapshots, emits immediately on first observation or any sensor's first-ever valid transition, coalesces subsequent updates (including `valid <-> SNA` transitions) to **`<= 20 Hz` (`>= 50 ms` minimum cadence)**, and flushes any trailing pending change on `tick()`. Trailing `0x0119 p[7..=9]` stale stack bleed from `0x0116` on `mask=0x7E` EPAS frames is strictly isolated and never feeds `EvtVehicleDynamics`.
  - Rust helpers: `VehicleDynamicsEvent::{yaw_rate_deg_s_x10, lat_accel_cm_s2, long_accel_cm_s2, brake_pressure_kpa, has_any_valid_sensor, merge_from, apply_source_group}` plus pure `const fn` calibrators `calibrate_yaw_rate_deg_s_x10`, `calibrate_accel_cm_s2`, `calibrate_brake_pressure_kpa`. Simulator injection uses `CmdSimInject` kind `25` (`MZD_SIM_INJECT_VEHICLE_DYNAMICS`; `valid_mask == 0` resets).

### 6.15 Extended HUD Status & Vehicle Warnings (`0x0020`, `0x0022`)

Additive, strictly read-only fixed-size C-ABI telemetry events gated behind `MZD_GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`) with zero speculative VIP/CAN TX writes. Layer 1 merges incoming deltas into cached snapshots, suppresses duplicate unchanged frames, and unicast-replays any non-empty cached snapshots before `AckStatus::Ok` when a client opts in via `CmdGuestReady { caps }`.

- **`EvtHudStatus` (`0x0020`, fixed `12 B` `struct mzd_evt_hud_status`, align `4`, zero padding):**
  - `valid_mask: u32` (`MZD_HUD_VALID_*`): `MZD_HUD_VALID_EQUIPPED` (`1 << 0`, `0x0124 p[9]` `HUD_Equip_B_Status`), `MZD_HUD_VALID_ACTIVE` (`1 << 1`, `0x0134 p[10]` `HUD_ACTIVE_B`), `MZD_HUD_VALID_TYPE` (`1 << 2`), `MZD_HUD_VALID_TSR` (`1 << 3`, `0x014F` `p[1]`/`p[2]`), `MZD_HUD_VALID_OWNER` (`1 << 4`, Layer-1 guidance ownership).
  - `equipped: u8` (`0`/`1`), `active: u8` (`0`/`1`), `hud_type: u8` (`MZD_HUD_TYPE_NONE = 0` on confirmed unequipped vehicles, `MZD_HUD_TYPE_MONO_COMBINER = 1` from `0x0134 p[11] == 0` when equipped, `MZD_HUD_TYPE_COLOR_COMBINER = 2` from `raw == 1`, `MZD_HUD_TYPE_J78_WINDSHIELD = 3` from `raw == 2`; raw `0` while `equipped` is unknown waits for `0x0124` or `active == 1` to avoid falsely reporting Mono Combiner on unequipped cars; raw `>= 3` / `0xFF` fails closed).
  - `owner: u8`: active Layer-1 guidance arbitration owner (`0`=`NativeMaps`, `1`=`Carplay`, `2`=`Guest`, or `MZD_HUD_OWNER_NONE = 0xFF` when unowned); updates live on `CmdSetHudNav`, `CmdClearHud`, and safety clears (Reverse / ACC-off / Guest disconnect).
  - `tsr_status: u8` (`0x014F p[2]` `TSR_Feature_Status`), `tsr_mode: u8` (`0x014F p[1]` `TSR_Feature_Mode`; SNA `0xFF` rejected fail-closed).
  - Rust helpers: `HudStatusEvent::{is_empty, has_valid, map_wire_hud_type, is_equipped, is_active, hud_type, guidance_owner, tsr, merge_from}`. Simulator injection uses `CmdSimInject` kind `26` (`MZD_SIM_INJECT_HUD_STATUS`; `valid_mask == 0` resets).
- **`EvtVehicleWarnings` (`0x0022`, fixed `24 B` `struct mzd_evt_vehicle_warnings`, align `8`, zero padding):**
  - `valid_mask: u32` (`MZD_WARN_SRC_*`): per-VIP-source presence mask (`MZD_WARN_SRC_0157 = 1 << 0`, `MZD_WARN_SRC_0106 = 1 << 1`, `MZD_WARN_SRC_0143 = 1 << 2`, `MZD_WARN_SRC_0102 = 1 << 3`, `MZD_WARN_SRC_0158 = 1 << 4`). Each source owns a compile-time-verified disjoint bitmask inside `warning_bits_lo: u64`, so updating one VIP source cleanly sets or clears its warnings without disturbing sibling sources. Any partial SNA (`0xFF`) in a frame's decoded bytes fails closed without corrupting cached state.
  - `warning_bits_lo: u64` (`MZD_WARN_*`, bits `0..=28`; upper bits reserved `0`):
    - **`0x0157` (`MZD_WARN_SRC_0157`, 12 bits):** `MZD_WARN_MIL` (`bit 0`, `p[1] ∈ {1,2}`), `MZD_WARN_GLOWPLUG` (`bit 1`, `p[2]==1`), `MZD_WARN_BATTERY_CHARGING` (`bit 2`, `p[3]==1`), `MZD_WARN_FUEL_CAP_OFF` (`bit 3`, `p[4]==1`), `MZD_WARN_OIL_PRESSURE` (`bit 4`, `p[5]==1`), `MZD_WARN_FUEL_FILTER` (`bit 5`, `p[6]==1`), `MZD_WARN_OIL_DETERIORATE` (`bit 6`, `p[7]==1`), `MZD_WARN_DPF` (`bit 7`, `p[9]==1`), `MZD_WARN_SEDIMENT` (`bit 8`, `p[10]==1`), `MZD_WARN_OIL_LEVEL` (`bit 9`, `p[12] ∈ {1,2}`), `MZD_WARN_ETC` (`bit 10`, `p[13] ∈ {1,2}`), `MZD_WARN_AFTER_RUN_COOL` (`bit 11`, `p[14]==1`). Platform-specific `0x0157 p[15]` is intentionally omitted (toggles continuously at idle on healthy vehicles).
    - **Ignition-settle & trim allowable gating (live CAN only):** Matching Mazda's factory warning-manager preconditions, Layer 1 starts fail-closed at boot and caches raw telltale state until ignition settles via `0x0167` (`mask & 0x01`, 5 s settled status) or a `5,000 ms` sustained `0x0118[9]` monotonic fallback (for mid-drive reboots where one-shot `0x0167` already fired):
      - **Engine-running `>= 5 s` (`0x0118[9] == 5`, non-HEV `fuel_type != 5`):** `MZD_WARN_MIL`, `MZD_WARN_BATTERY_CHARGING`, `MZD_WARN_FUEL_CAP_OFF`, `MZD_WARN_OIL_PRESSURE`, and `EvtBodyLightingWipers.oil_pressure_warn`; suppressing KOEO (`0x0118[9] == 4`) engine-off bulb-check false alarms and clearing immediately when the engine stops (`5 -> 4/2/0/6`).
      - **Ignition-ON `>= 5 s` (`0x0118[9] >= 4`):** All remaining `EvtVehicleWarnings` bits (plus `tpms_state_raw`, `epb_disp_raw`, and overheat `coolant_warn_raw ∈ {1, 2}`, while preserving informational blue cold-coolant `coolant_warn_raw == 3`), all 7 `MZD_ADAS_FAULT_*` bits + `0x0120` indirect TPMS (`tpms_lamp`, `tpms_display`, `tpms_buzzer`) in `EvtSafetyAndAdas`, and `brake_fluid_level` / `washer_fluid_level` / `EXT_LAMP_HEADLIGHT_FAULT` in `EvtBodyLightingWipers`; cleared immediately on ACC/Off (`0x0118[9] <= 3` or ACC-OFF).
      - **Trim/equipment preconditions (fail-open until observed):** Diesel-only (`MZD_WARN_GLOWPLUG`/`FUEL_FILTER`/`DPF`/`SEDIMENT`) require `fuel_type ∈ {3, 4, 11}`; `MZD_WARN_OIL_LEVEL` requires non-HEV (`fuel_type != 5`); `MZD_WARN_TPMS` (`0x0143 p[8]`) requires HEV (`fuel_type == 5`) while `EvtSafetyAndAdas` `0x0120` TPMS (`tpms_lamp`, `tpms_display`, `tpms_buzzer`) requires non-HEV (`fuel_type != 5`); `MZD_WARN_REGEN_BRK_FAIL` requires i-ELOOP (`regen_type == 2`); `MZD_WARN_AWD_4X4` requires AWD (`drive_type == 4`); `washer_fluid_level` requires `0x0143` slot-5 sensor presence (`!= 0`); `ADAS_FAULT_{ACC,PCS,DRSS}_FAIL` and `RADAR_BLOCKED` enforce `0x0123 0xBF05` `pcs_mrcc_type` sets.
      - **Per-warning Set/Reset debounce (live CAN only):** Once allowable preconditions hold, live-CAN warnings require continuous assertion before emission (`5.0 s` for `MZD_WARN_BATTERY_CHARGING`, `300 ms` for `MZD_WARN_ACTIVE_BONNET`, `1.0 s` for all other warning bits/fields) and continuous de-assertion before clearing while still allowable (`6.0 s` for `MZD_WARN_ACTIVE_BONNET`, `1.0 s` for all others). Dropping an ignition or trim allowable precondition clears affected warnings immediately (`0 ms`). `CmdSimInject` overrides bypass both allowable gating and debounce timers deterministically (`0 ms`).
    - **`0x0106` (`MZD_WARN_SRC_0106`, 5 bits):** `MZD_WARN_GLOBAL_CONFIG` (`bit 12`, `p[4]==1`), `MZD_WARN_OIL_PSOL` (`bit 13`, `p[5]==1`), `MZD_WARN_BRAKE_SW_FAIL` (`bit 14`, `p[8]==1`), `MZD_WARN_BMS` (`bit 15`, `p[10]==1`), `MZD_WARN_REGEN_BRK_FAIL` (`bit 16`, `p[11]==1`). Non-warning status bytes (`p[1]`, `p[7]`, `p[12]`) are ignored.
    - **`0x0143` (`MZD_WARN_SRC_0143`, 5 bits):** `MZD_WARN_COOLANT_TEMP_HIGH` (`bit 17`, strictly `p[4] ∈ {1, 2}` red solid/flash overheat; **never** blue cold-coolant `3`), `MZD_WARN_FREEZE_ICE` (`bit 18`, `p[5]==1`), `MZD_WARN_LOW_FUEL` (`bit 19`, `p[6]==1`), `MZD_WARN_TPMS` (`bit 20`, `p[8] ∈ 1..=5`), `MZD_WARN_AWD_4X4` (`bit 21`, `p[10] != 0`). Raw `coolant_warn_raw` (`p[4]`, `3` = blue cold-coolant indicator) and `tpms_state_raw` (`p[8]`) are preserved alongside the bitmask.
    - **`0x0102` (`MZD_WARN_SRC_0102`, 5 bits):** `MZD_WARN_EPB_RED` (`bit 22`, `p[1]==2`), `MZD_WARN_EPB_MALFUNCTION` (`bit 23`, `p[2]==1`, raw `epb_disp_raw = p[2]`), `MZD_WARN_ACTIVE_BONNET` (`bit 24`, `p[3]==3`), `MZD_WARN_EVP_MALFUNCTION` (`bit 25`, `p[4]==1 || p[5]==1`), `MZD_WARN_RUNFLAT` (`bit 26`, `p[6]==1`).
    - **`0x0158` (`MZD_WARN_SRC_0158`, 2 bits):** `MZD_WARN_OIL_LEVEL_PT` (`bit 27`, `p[1]==1`), `MZD_WARN_OVER_REV` (`bit 28`, `p[3]==1`). Strictly ignores `p[4]` (coolant quality factor, `0x03` on healthy vehicles).
  - Rust helpers: `VehicleWarningsEvent::{is_empty, has_source, active_warning_bits, has_warning, any_warning_active, active_warning_count, is_coolant_cold, is_coolant_overheat, merge_from}`. Simulator injection uses `CmdSimInject` kind `27` (`MZD_SIM_INJECT_VEHICLE_WARNINGS`; `valid_mask == 0` resets).

### 6.16 Opt-In Bluetooth Pairing Edge Events (`0x0023`, `0x0024`)

Additive edge-triggered Bluetooth pairing events gated strictly behind client capability opt-in so legacy Guests that omit `MZD_GUEST_CAP_BT_PAIRING_EVENTS` (`1 << 3`) in `CmdGuestReady { caps }` **never** receive `0x0023` or `0x0024`:

- **`EvtBtDeviceBonded` (`0x0023`, fixed `4 B` `struct mzd_evt_bt_device_bonded` + `BT_ADDRESS` + opt `BT_NAME`):** Emitted authoritatively by Layer 1 (`mzdd` and `mzd-vm`) whenever a Bluetooth device is newly bonded or re-paired during an active pairing session (`flags`: `bit 0` = `MZD_BT_BOND_FLAG_CONNECTED`, `bit 1` = `MZD_BT_BOND_FLAG_REPAIRED`). Pre-existing bonds observed at cold boot or during idle snapshots never emit `EvtBtDeviceBonded`, removing the need for Guests to diff `EvtBluetooth` device lists or guess whether a same-MAC re-pair occurred.
- **`EvtBtPairingEnded` (`0x0024`, fixed `4 B` `struct mzd_evt_bt_pairing_ended`):** Emitted authoritatively whenever an active Layer-1 pairing window closes, carrying `reason: u8` (`0` = `Bonded`, `1` = `Cancelled`, `2` = `TimedOut`, `3` = `Fault`).

---

## 7. Zero-Copy Media Endpoints (`camera.sock`, `camera.shm`, `video.sock`, `vpu-stream.sock`)

### 7.1 `camera.sock` (`mzd-cam` binds) & `video.sock` (`mzd-vpu` binds)

Layer 1 (`mzd-cam`, `mzd-vpu`) binds `/run/mzd/camera.sock` and `/run/mzd/video.sock` as `AF_UNIX` `SOCK_SEQPACKET` listeners (`0660`). Guests `connect()` as clients and receive `SCM_RIGHTS` DMABUF FDs (`<= 16` buffers, packed LE `u32` words from `sdk/include/mzd.h`):

| Message | `cmd` | Dir | Size | Layout (`u32` words) + Ancillary |
|---|---:|---|---:|---|
| `REGISTER_BUFFERS_V2` | `4` | L1 → Guest | `40 B` | `[4, count, width, height, y_stride, u_offset, v_offset, uv_stride, buf_size, fourcc]` + `count` DMABUF FDs |
| `REGISTER_BUFFERS` *(v1)* | `1` | L1 → Guest | `36 B` | Same without `fourcc` (infers `'NV12'` if `v_offset==0`, else `'YU12'`) |
| `PRESENT` | `2` | L1 → Guest | `20 B` | `[2, buf_idx, seq, fps_x10, meta_word]` |
| `STOP` | `3` | L1 → Guest | `4 B` | `[3]` (stream ended: hide surface, keep socket & VPU warm) |
| `RELEASE` | `10` | Guest → L1 | `8 B` | `[10, buf_idx]` (return buffer post-VSYNC so producer can `QBUF`) |

- **FourCCs:** `camera.sock` = `'RG16'` (`0x3631_4752`, `800×480` progressive, `y_stride=1600`, `buf_size=768000`, `4` buffers); `video.sock` = `'NV12'` (`0x3231_564E`) or `'YU12'` (`0x3231_5559`).
- **`PRESENT.meta_word`:** `0x100 | avg_y` = right-edge Y luma (`0..=255`, `video.sock`); `0x200 | sig_state` = camera lock state (`0`=unknown, `1`=no_signal → clear black immediately, `2`=locked, `camera.sock`).
- **Ownership:** Producers never `QBUF` a presented `buf_idx` until `RELEASE(buf_idx)`. Guests MUST immediately `RELEASE` superseded frames and close any unexpected/excess `SCM_RIGHTS` FDs.

### 7.2 `/run/mzd/camera.shm` (Crash-Failover RGB565 Ring)

Created and owned by `mzd-cam` (`1,388,544 B`: 64-byte `struct mzd_cam_shm_hdr` with magic `0x474C5052` `"GLPR"`, `provider_kind=3`, `pixel_format=1` RGB565 ping-pong, followed by 2 slots at offset `4096`, stride `692,224 B` [`0xA9000`]). Enables `mzdd` to render live rear camera straight to DRM/KMS during default (`CAP_REVERSE_RENDER=0`) cooperative yield or crash failover with zero socket round-trips.

### 7.3 `/run/mzd/vpu-stream.sock` (`mzd-vpu` binds)

`AF_UNIX` `SOCK_STREAM` (`SO_SNDBUF`/`SO_RCVBUF = 1 MiB`): `[body_len: u32 LE][H.264 Annex-B bytes]`. `0` = keepalive; `> 4 MiB` fails closed; prepend `SPS+PPS` before every `IDR`; EOF emits `STOP` on `video.sock`.

### 7.4 Simulator-Only Display Shared Memory (`$MZD_SIM_DISPLAY_SHM`)

Created exclusively by `mzd-vm` (`<run_dir>/display.shm`, `0660`, `3,076,096 B`): **never created by `mzdd` on real car hardware**. Allows any simulated Guest (Rust, C11, C++, Zig) to present tear-free `800×480` frames to both `mzd-vm run --gui` (native Cocoa / Linux Wayland-only / Win32) and headless `mzd-vm screenshot` / `--screenshot-on-end` with zero GUI dependencies:

- **Header (`0..64`, `struct mzd_display_shm_hdr` / `DisplayShmHeader`, `#[repr(C, align(64))]`):**
  - `0..4` `magic: u32` (`0x4644_5A4D`, `"MZDF"` LE) · `4..6` `version: u16` (`1`) · `6..8` `size_bytes: u16` (`64`)
  - `8..12` `seq: u32` (seqlock: `0` = no frame yet; **odd** = header/slot flip in progress; **even >= 2** = published)
  - `12..16` `flags: u32` (`0`) · `16..20` `width: u32` (`800`) · `20..24` `height: u32` (`480`) · `24..28` `stride_bytes: u32` (`3200`)
  - `28..32` `pixel_format: u32` (`1` = `XRGB8888` `0x00RRGGBB` LE, `2` = `RGBA8888` `[R,G,B,A]`)
  - `32..36` `active_slot: u32` (`0` or `1`) · `36..40` `slot_stride_bytes: u32` (`1,536,000`) · `40..64` `_reserved: [u8; 24]`
- **Ping-pong slots:** Slot `0` at offset `4096` (`1,536,000 B`), Slot `1` at offset `1,540,096` (`1,536,000 B`). Guests draw into `1 - (active_slot & 1)` and atomically flip `seq` (`odd -> update pixel_format & active_slot -> even`, `Release`) via `DisplayShmGuest` (Rust) or `mzd_display_shm_present()` (`sdk/include/mzd.h`).
- **DRM Failover Override:** Whenever `state.shm` sets `MZD_FLAG_DRM_FAILOVER`, `mzd-vm` (both `--gui` and headless `screenshot`) overrides Guest pixels with a live simulated Reverse camera test card when `MZD_FLAG_REVERSE_ACTIVE` is set, or the simulated USB Boot Prompt overlay outside Reverse.

## 8. Optional External CarPlay Sidecar (`/run/cprxd/*`: Quarantined Outside `mzd-kit`)

[`OpenMZD/cprxd`](https://github.com/OpenMZD/cprxd) is a standalone, head-unit-agnostic GPL-3.0 Wireless CarPlay receiver packaged as an optional pinned `mzd-pack` layer (`[[layers]]` / `/etc/mzd/services.d/`). It stays strictly outside `/run/mzd/` and binds its own namespace (`CPRX_RUN_DIR=/run/cprxd`, `0750`):

- **Authoritative `cprxd` wire schemas:** Do not duplicate or guess `/run/cprxd/{control,hid}.sock` JSON/ASCII schemas here; read [**`OpenMZD/cprxd/docs/IPC_V1.md`**](https://github.com/OpenMZD/cprxd/blob/main/docs/IPC_V1.md) as the single source of truth for `control.sock` NDJSON (`v: 1`) commands/events (including `change_modes`, `request_keyframe`, `set_pairing_mode`, `set_night_mode`, `time_observation`, etc.) and `hid.sock` `AF_UNIX` `SOCK_DGRAM` touch/knob datagrams.
- **Video & Radio Coex:** `cprxd` connects as a client to `/run/mzd/vpu-stream.sock` for zero-copy CODA960 decode (which `mzd-vpu` publishes to your Guest on `/run/mzd/video.sock`). On `mzd-kit`, `cprxd` runs with `--bt-coex-path=none` so `mzdd` remains the sole writer of `wl12xx/bt_coex_state` via `CmdSetRadioCoex` (while `cprxd` also watches BlueZ `Adapter1.Discoverable` for headless `mzdctl bt pair` defense-in-depth).

### 8.1 `mzd-kit` ↔ `cprxd` Integration Seam

1. **Declare and pin the layer in `mzd-guest.toml`** (pass `--layer cprxd=<PATH>` to **both** `mzd-pack lock` and `mzd-pack pack`):
   ```toml
   [[layers]]
   id = "cprxd"
   optional = false
   ```
2. **Bridge `cprxd` events & lifecycle to `mzdd` (`/run/mzd/hal.sock`):**
   - `radio_priority` → `HalCommand::SetRadioCoex { wifi_priority }` (`0x0157`) so `mzdd` stays sole writer of `wl12xx/bt_coex_state`.
   - `alt_audio_state` → `HalCommand::SetAudioFocus { stream: AudioStream::Nav, active }` (`0x0103`).
   - `call_state` → `HalCommand::SetAudioFocus { stream: AudioStream::Call, active }` (`0x0103`); automatically asserts `MSG_MIC_PWR_EN`.
   - **Bluetooth pairing order:** Send `set_pairing_mode` to `/run/cprxd/control.sock` **before** sending `HalCommand::BtStartPairing` (`0x0150`) to `mzdd` so `cprxd` yields Wi-Fi priority cleanly before BlueZ enters discoverable mode.
   - **Mid-CarPlay Reverse (`EvtYieldDrmMaster`):** Send `change_modes` (screen borrow) on `/run/cprxd/control.sock` when yielding DRM master for Reverse, and send `change_modes` (unborrow) + `request_keyframe` on `/run/cprxd/control.sock` after reclaiming DRM master so CODA960 resumes immediately on a fresh IDR frame.
   - **Night-mode sync on reconnect:** Replay `set_night_mode` whenever `cprxd` sends its `hello` banner on `/run/cprxd/control.sock` (as well as whenever `state.shm.is_night_mode()` changes).
3. **Bind zero-copy decoded frames from `/run/mzd/video.sock` with [`sdk/crates/mzd-dmabuf-egl`](../sdk/crates/mzd-dmabuf-egl/README.md):**
   - Gate Linux EGL/DMABUF binding under `#[cfg(target_os = "linux")]` and construct with `DmabufTextureStream::new_disconnected(resolve_video_sock_path(), importer, tex_id)` so your OS boots cleanly even before `mzd-vpu` binds `/run/mzd/video.sock` (see [`sdk/templates/hello-gles2/src/renderer.rs`](../sdk/templates/hello-gles2/src/renderer.rs) and [`docs/RUST_SDK.md`](RUST_SDK.md#14-cross-platform-glsl-macos-cgl-vs-gc2000-gles-20--zero-copy-dmabuf)).
   - Reference shaders (`mzd_dmabuf_egl::shaders::{FULLSCREEN_QUAD_VERT, EXTERNAL_OES_FRAG, TEXTURE_2D_FRAG}`) use attributes `aPos`, `aUv` and uniforms `uUvCrop`, `uTex`, `uFlipY`, `uAlpha`.
   - **Strict drop order:** Always drop `DmabufTextureStream` / `EglDmabufImporter` **before** dropping `GlDisplay` so `eglDestroyImageKHR` runs while the `EGLDisplay` is still valid.

---

## 9. Guest Storage (`/var/lib/mzd/guest/<id>/`) & Migration Map

- **Crash-Safe Storage:** Write plain files under `$MZD_GUEST_DIR` (`write .tmp -> fsync -> rename`, within `hello.quota_bytes`, zero symlinks escaping the dir). Persistence depends on boot mode:
  - **Live-USB Try-Once:** Intentionally volatile/zero-write (`tmpfs` backing; `CmdSyncGuestStorage` reports `persisted = false` and never writes to the USB drive or internal eMMC).
  - **Two-Stage `p4`:** `p4:/mzd-boot/persist/mzd` on the sole writable user-area ext4 partition (`mmcblk0p4`) is bind-mounted directly at `/var/lib/mzd` by `mzd-init` (covering `system/`, `guest/`, and `diag-queue/`); `mzdd` flushes it via `syncfs(2)` and quiesces it read-only within `250 ms` of `EvtShutdownRequested` before the VIP PMIC cut (`mmcblk0boot1` holds exclusively `MZB1 v2` boot-control and `MZF1` factory anchors).
- **Migration Map (`greenlight` → `mzd-kit` v1):**
  - Embedded HAL + `/run/greenlight/vehicle-hal.sock` → `/run/mzd/state.shm` + `/run/mzd/input.sock` + `/run/mzd/hal.sock` (`mzdd` binds)
  - `/run/greenlight/{camera,video,vpu-stream}.sock` → `/run/mzd/{camera,camera.shm,video,vpu-stream}.sock` (L1 `mzd-cam`/`mzd-vpu` bind all; Guests `connect()`)
  - `/run/greenlight/carplay-continuity.sock` + UDP `:49876` → `/run/cprxd/{control,hid}.sock` (`cprxd` binds both; quarantined external sidecar)
  - Guest readiness file → `CmdGuestReady(caps)` (`mzdd` writes `/run/mzd/healthy`)
  - `<USB>/greenlight-data` → `/var/lib/mzd/guest/<id>/` (Two-Stage `p4:/mzd-boot/persist/mzd` direct ext4 bind-mount; volatile `tmpfs` in Live-USB Try-Once mode)

---

## 10. Footguns, Stock Behavior & Hardware Limits

- **Cold-boot wall clock (`1970-01-01`):** Mazda Connect Gen-1 cold-boots without a trusted wall clock until GNSS/phone/manual sync runs, which breaks TLS certificate validation (including Android Auto / HTTPS). Layer-1 safety timers strictly use `CLOCK_MONOTONIC`; Guests setting system time should use standard Linux `clock_settime()`.
- **410 ms ACC-OFF USB power cut & `~60 s` post-CAN-sleep VIP cut:** Switched USB/SD power drops ~410 ms after `ACC_OFF`, and the Renesas VIP MCU hard-cuts PMIC rails `~60 s` after Public CAN sleep (`~63.8 s` post-ACC-OFF) even with `CmdPowerHold` (`mzdd` bounds holds to `<= 50 s` / `53 s` software safety ceiling). Flush `$MZD_GUEST_DIR` and reply `CmdPowerdownReady` within `250 ms` of `EvtShutdownRequested`.
- **Never hardcode `/dev/dri/card0`:** On i.MX6Q with `etnaviv`, `etnaviv` probes `card0` (0 connectors) while `imx-drm` KMS probes `card1`. Always open `$MZD_DRM_DEVICE` or scan `/dev/dri/card0..7` for a KMS connector.
- **Mazda Bose/TAU `0x019b` boot storms & echoes:** Stock Bose amps emit duplicate `0x019b` volume frames during the first `500 ms` after boot and echo frames on stream switches; Layer 1 filters these below the API (`EvtVolumeUi.user_initiated == 0`).
- **Unemitted / trim-dependent signals on Gen-1:** Steering-wheel angle (`steering_deg_x10`, `0x0119` bit 0) is never populated by Gen-1 VIP, PRNDL `gear` is omitted on manual-transmission trims, and `EvtDoorUnlockWake` (`0x0007`) is simulator-only on Gen-1; never gate critical drive behavior on unemitted or trim-dependent signals (check `EvtHello` verified masks).
- **Executable conformance guarantee:** Both trace-driven raw VIP/GPIO `mzdd-core` and the unified `mzd-vm` simulator (which runs the exact production `mzdd-core::MzdCoreEngine` and `MzdRuntimeServer` directly) are continuously verified against the same `/run/mzd/*` scenario suite (`sdk/crates/mzd-conformance`).

---

## 11. Disabling `mzdd` & Direct Hardware via `libmzd`

`mzdd` is the **optional** default system daemon. Power users who want zero daemon hop and direct ownership of Mazda Connect Gen-1 hardware can disable `mzdd` cleanly while keeping the unbrickable boot/USB boundary, UART2 recovery shell, and Stock escape intact:

- **Disable at package time (`mzd-guest.toml`):** Set `mzdd = false` under `[runtime]`. `mzd-pack` stages the protected regular marker `/etc/mzd/mzdd-disabled` in the guest overlay CPIO so `/init` skips `/bin/mzdd` and launches your entrypoint directly.
- **Override at boot time (kernel command line):** Pass `mzd.mzdd=0` to skip `mzdd` without repacking, or `mzd.mzdd=1` to force `mzdd` back on even if `/etc/mzd/mzdd-disabled` is present.
- **Direct-hardware ownership contract:** When `mzdd` is disabled, your OS owns `DO_WDI` (`GPIO84`, 400 ms) + VIP `0x0030` keepalive, Reverse camera takeover, LVDS backlight PWM, ACC-OFF clean shutdown, and writing `status=healthy` to `/run/mzd/healthy` (to settle `MZB1 v2` trial boot and stop the early init kicker). Never run `mzdd` and a direct-hardware `libmzd` process simultaneously on the same CMU.
- **Clean `libmzd` Rust library boundary:** Link `mzdd/crates/mzd-hal-mazda-gen1` directly; it re-exports `mzd_hal_mazda_gen1::core` (`mzdd-core` board-agnostic deterministic subsystems and `MzdCoreEngine`) and `mzd_hal_mazda_gen1::protocol` (`mzd-protocol` C-ABI types) alongside the zero-allocation Gen-1 silicon codecs and Linux drivers (`vip`, `lvds_uart`, `sdlp`, `linux_hw`), while keeping `mzdd-core`, `mzd-vm`, and `sdk/*` cleanly decoupled from board HAL crates under Safety Gate `[12/20]`.
- **End-to-end guide & compilable example:** See [`docs/LIBMZD.md`](LIBMZD.md) and [`mzdd/crates/mzd-hal-mazda-gen1/examples/libmzd_direct.rs`](../mzdd/crates/mzd-hal-mazda-gen1/examples/libmzd_direct.rs) for the full single-writer ownership table, cold-boot VIP/LVDS/UART5 wiring, and `/run/mzd/healthy` settle recipe.
