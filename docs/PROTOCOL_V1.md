# `mzd-kit` Runtime Contract (`PROTOCOL_V1.md`)

**License:** `GPL-3.0-or-later` · **ABI Version:** `v1` *(Working Draft — co-evolving with `mzd-protocol`, `mzdd`, and `mzdctl`)* · **Platform:** Mazda Connect Gen-1 (`i.MX6Q` / Vivante GC2000 / `800×480 @ 60 Hz`)

`mzd-kit` is a low-level, zero-dependency, deterministic automotive runtime built for systems developers and coding agents. It encapsulates every hard-earned Mazda Connect Gen-1 quirk — Renesas VIP SPI opcodes, Stock `74.00.324A` LVDS PWM curves (`100..=9800` Day / `10..=1500` Night / Reverse floors), Bose vs. non-Bose TAU routing, `0x004b` camera keep-warm, `MSG_MIC_PWR_EN` mic bias, GPIO43/VIP Reverse fusion, 400 ms `DO_WDI` watchdog, ADV7182/IPU2 60p VDIC capture, CODA960 H.264 decode, MFi 2.0C, BlueZ/WL1285Q coex, and Mazda's 410 ms ACC-OFF power-cut window — behind a **pure binary C-ABI + Netlink-style TLV** `/run/mzd/` interface.

**Zero JSON, zero `serde`, zero external crates beyond `libc`:** every `mzd-kit` endpoint (`state.shm`, `input.sock`, `hal.sock`, `camera.sock`, `video.sock`, `vpu-stream.sock`) uses identical little-endian C-ABI structs shared 1:1 between [`sdk/include/mzd.h`](../sdk/include/mzd.h) (C11/C++17) and [`sdk/crates/mzd-protocol`](../sdk/crates/mzd-protocol) (Rust).

---

## 1. What Lives in `/run/mzd/`

Layer 1 (`mzd-kit`) owns `/run/mzd/` (`0770`, sockets `0660`) and binds the core HAL & ingress endpoints (`state.shm`, `input.sock`, `hal.sock`, `vpu-stream.sock`, `carplay-hid.sock`). Layer 2 (Guest) binds the zero-copy media sink and CarPlay continuity endpoints (`camera.sock`, `video.sock`, `carplay.sock`) plus `/run/mzd/healthy`, while Layer 1 producers (`mzd-cam`, `mzd-vpu`, `cprxd`) automatically reconnect cleanly across Guest restarts and hot-swaps without losing CODA960 pre-warm, ADV7182 lock, live CarPlay, or `DO_WDI`.

| Path | Binder | Transport & Wire Format | Rate / Latency | Purpose |
|---|---|---|---|---|
| `/run/mzd/state.shm` | `mzdd` (L1) | `mmap` `RO` (64 B `MZDS` seqlock) | 60 Hz (`< 50 ns`) | Zero-syscall live vehicle snapshot for render loops |
| `/run/mzd/input.sock` | `mzdd` (L1) | `AF_UNIX` `SOCK_SEQPACKET` (16 B C-ABI) | 100 Hz (`< 5 µs`) | Binary 100 Hz LVDS touch, Commander/Volume dials, & all 18 buttons |
| `/run/mzd/hal.sock` | `mzdd` (L1) | `AF_UNIX` `SOCK_SEQPACKET` (16 B hdr + LE + TLV) | `~0–5 msgs/s` | Binary control, capabilities, RDS, HUD, BT, lifecycle, & fail-closed `Ack` |
| `/run/mzd/camera.sock` | Guest (`mzd-cam` connects) | `AF_UNIX` `SOCK_SEQPACKET` + `SCM_RIGHTS` | 30i / 60p (0% CPU) | Zero-copy `RG16` (`800×480`) rear camera DMABUF frames (4 weave / 6 VDIC 60p) |
| `/run/mzd/video.sock` | Guest (`mzd-vpu` connects) | `AF_UNIX` `SOCK_SEQPACKET` + `SCM_RIGHTS` | 60 fps (0% CPU) | Zero-copy CODA960 `NV12`/`YU12` (`800×480`) decoded video DMABUF frames |
| `/run/mzd/vpu-stream.sock` | `mzd-vpu` (L1) | `AF_UNIX` `SOCK_STREAM` | 60 fps | Raw `[u32 LE len][H.264 Annex-B]` producer input (`cprxd` → `mzd-vpu`) |
| `/run/mzd/carplay.sock` | Guest (`cprxd` connects) | `AF_UNIX` `SOCK_STREAM` NDJSON (`v1`) | `~0–5 msgs/s` | Standalone upstream `cprxd` CarPlay session, modes, route guidance, & audio cues |
| `/run/mzd/carplay-hid.sock` | `cprxd` (L1) | `AF_UNIX` `SOCK_DGRAM` ASCII (`<= 128 B`) | 60–100 Hz | Low-latency CarPlay touch & Commander knob HID bridge |
| `/run/mzd/healthy` | Guest | Regular file (`touch`) | Once at boot | Guest readiness sentinel (stops early `DO_WDI` kicker & settles A/B slot) |

**macOS dev/sim parity (`mzdd-sim`):** Where Darwin lacks `AF_UNIX` `SOCK_SEQPACKET`, `mzd-protocol` transparently carries the exact same 16-byte `input.sock` records and `[MzdHalHdr(16) || payload]` `hal.sock` frames over `AF_UNIX` `SOCK_STREAM`.

**Environment exported to every Guest:** `MZD_DRM_DEVICE` (discovered `imx-drm` KMS node — **never** hardcode `/dev/dri/card0`), `MZD_RUN_DIR` (default `/run/mzd`, overridden by `mzdd-sim` / `mzd-vm`), `MZD_GUEST_ID`, and `MZD_GUEST_DIR` (default `/var/lib/mzd/guest/$MZD_GUEST_ID`).

---

## 2. 10-Second Quickstart

```sh
# Inspect live state.shm + hal.sock / input.sock events and send commands via mzdctl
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
// mmap /run/mzd/state.shm read-only as `const struct mzd_state_shm *shm`
struct mzd_state_shm snap;
if (mzd_state_shm_read(shm, &snap) && (snap.flags & MZD_FLAG_REVERSE_ACTIVE)) { /* FMVSS 111 */ }
```

---

## 3. Hard Timing Ceilings & Safety Invariants

| Constant | Value | Hardware / Safety Origin |
|---|---:|---|
| `mzdd` early socket ready | **`< 20 ms`** | Sync `GPIO43`+`GPIO106` read (`~0.5 ms`) → `state.shm` → bind `input.sock` + `hal.sock` *before* VIP SPI / LVDS settle (`boot_phase=0` → `1` on VIP/LVDS attach → `2` on `CmdGuestReady`) |
| `DO_WDI` hardware watchdog | **`400 ms`** | `mzdd` owns `DO_WDI` + VIP `0x0030` keepalive unconditionally |
| FMVSS 111 Reverse failover | **`< 5 ms`** | Dormant `0% CPU` normally; if Guest crashes/stalls with `REVERSE_ACTIVE=1`, `mzdd` reclaims DRM master, sets `DRM_FAILOVER=1`, and renders `mzd-cam` directly to LVDS |
| `Back + Nav` escape hatch | **`5,000 ms`** | Always monitored inside `mzdd` regardless of Guest state → safe reboot to Stock OS |
| ACC-OFF USB/SD power cut | **`410 ms`** | Switched-ACC power drops `~410 ms` after `ACC_OFF`; Guest MUST flush `$MZD_GUEST_DIR` & send `CmdPowerdownReady` within **`250 ms`** (`160 ms` headroom for Layer-1 sync + RO remount) |
| `power_hold` / VIP ceiling | **`50 s` / `53 s`** | VIP enforces `~53 s` absolute ACC-OFF power-cut ceiling; `mzdd` bounds `CmdPowerHold` to `<= 50 s` |
| Nav silence hold | **`180 ms`** | Audio mixer / Bose L-R split silence hold after last spoken nav frame |
| LVDS backlight PWM curves | **`0..=100%`** | Mapped internally by `mzdd` onto verbatim Stock `74.00.324A` 11-step Day (`100..=9800`), Night (`10..=1500`), & Reverse floors (`>= 233` Night / `>= 1500` Day / `>= 2500` pre-wake) |

---

## 4. `/run/mzd/state.shm` — 64-Byte `MZDS` Atomic Seqlock (`< 50 ns`)

Open `O_RDONLY`, `mmap(64, PROT_READ, MAP_SHARED)` (plain file under `$MZD_RUN_DIR/state.shm` on `mzdd-sim`). Exact `#[repr(C, align(64))]` layout (`struct mzd_state_shm`) with **zero implicit padding** on 32-bit ARMv7 AAPCS and 64-bit ARM64/x86_64:

| Offset | Size | Field | Type | Meaning |
|---:|---:|---|---|---|
| `0` | 4 | `magic` | `[u8; 4]` | `*b"MZDS"` (`0x5344_5A4D` LE) |
| `4` | 2 | `version` | `u16` | `1` |
| `6` | 2 | `size_bytes` | `u16` | `64` |
| `8` | 4 | `seq` | `AtomicU32` | Seqlock: **odd** = writer updating, **even** = stable snapshot |
| `12` | 4 | `flags` | `u32` | `MZD_FLAG_*` bitmask (below) |
| `16` | 8 | `mono_ms` | `u64` | `CLOCK_MONOTONIC` ms of last write (8-byte aligned) |
| `24` | 2 | `battery_mv` | `u16` | Plausibility-checked 12 V rail mV (`0` = unknown/invalid; `<= 20000`) |
| `26` | 2 | `speed_kph_x10` | `u16` | Vehicle speed (`0.1 km/h`, e.g. `540` = `54.0 km/h`) |
| `28` | 2 | `steering_deg_x10` | `i16` | Signed steering wheel angle (`0.1°`) |
| `30` | 1 | `backlight_pct` | `u8` | Normalized display brightness `0..=100` (`0` = off) |
| `31` | 1 | `scrim_alpha` | `u8` | Smooth 800 ms dim-to-black compositor scrim (`0..=255`) |
| `32` | 1 | `volume` | `u8` | Active stream hardware step (`0..=max_volume`) |
| `33` | 1 | `max_volume` | `u8` | Exact hardware volume ceiling (`63` TAU/Bose, `100` Standard) |
| `34` | 1 | `active_stream` | `u8` | `0`=media, `1`=nav, `2`=voice, `3`=call, `4`=chime |
| `35` | 1 | `gear` | `u8` | `0`=unknown, `1`=park, `2`=reverse, `3`=neutral, `4`=drive, `5`=low |
| `36` | 1 | `ignition` | `u8` | `0`=off, `1`=acc, `2`=run, `3`=start |
| `37` | 1 | `camera_sig_state` | `u8` | `0`=unknown, `1`=no_signal, `2`=locked |
| `38` | 1 | `boot_phase` | `u8` | `0`=early_sock (`< 20 ms`), `1`=vip_ready, `2`=normal_mode |
| `39` | 1 | `_pad` | `u8` | `0` |
| `40` | 24 | `_reserved` | `[u8; 24]` | Zero-filled for additive v1 fields |

**`flags` (`12..16`):**
`0` `REVERSE_GPIO` · `1` `REVERSE_VIP` · `2` `REVERSE_ACTIVE` (fused FMVSS 111) · `3` `ACC_ON` · `4` `STEALTH_DARK` · `5` `NIGHT_MODE` · `6` `SCREEN_OFF` · `7` `MUTED` · `8` `BOSE_AMP` · `9` `DRM_FAILOVER` · `10` `PREWAKE_ACTIVE` · `11` `QUIESCING` · `12` `HAL_READY` · `13` `PARKING_BRAKE` · `14` `DUCKED` · `15` `CAMERA_LOCKED`.

**UB-free seqlock reader (`< 50 ns`):** Loop: `s1 = seq.load(Acquire)`; if `s1 & 1 != 0` retry; copy 16 × `u32` words via relaxed atomic loads (`[AtomicU32; 16]`); `fence(Acquire)`; `s2 = seq.load(Relaxed)`; accept when `s1 == s2`.

---

## 5. `/run/mzd/input.sock` — 16-Byte Binary Input Stream (`< 5 µs`)

100 Hz phase-locked dual-slot LVDS touch + Commander/Volume rotary + all 18 console/steering buttons. Zero JSON, zero heap allocations.

| Offset | Size | Field | Type | Meaning |
|---:|---:|---|---|---|
| `0` | 4 | `ts_ms` | `u32` | `CLOCK_MONOTONIC` ms (wrapping `u32`) |
| `4` | 1 | `kind` | `u8` | `1`=`Rotary`, `2`=`Button`, `3`=`Touch` |
| `5` | 1 | `code` | `u8` | `Rotary`: `0`=commander, `1`=volume · `Button`: `CarKey` (`0..=17`) · `Touch`: slot (`0..=3`) |
| `6` | 1 | `phase` | `u8` | `Button`: `0`=up, `1`=down · `Touch`: `0`=up, `1`=down, `2`=move, `3`=cancel · `Rotary`: `0` |
| `7` | 1 | `flags` | `u8` | `bit 0`=`SIM` · `bit 1`=`REPEAT` · `bit 2`=`WAKE_CONSUMED` · `bit 3`=`REVERSE_ACTIVE` · `bit 4`=`STEALTH_DARK` |
| `8` | 2 | `x` | `i16` | `Touch`: `x` (`0..=800`) · `Rotary`: signed detent `delta` · `Button`: `0` |
| `10` | 2 | `y` | `i16` | `Touch`: `y` (`0..=480`) · otherwise `0` |
| `12` | 4 | `seq` | `u32` | Monotonic per-event sequence number |

**`CarKey` codes (`kind == 2`, `0..=17`):**
`0` `Nav` · `1` `Home` · `2` `Music` · `3` `Back` · `4` `Favorites` · `5` `CommanderPush` · `6` `CommanderUp` · `7` `CommanderDown` · `8` `CommanderLeft` · `9` `CommanderRight` · `10` `SwcVolUp` · `11` `SwcVolDown` · `12` `SwcMute` · `13` `SwcTrackNext` · `14` `SwcTrackPrev` · `15` `SwcVoice` · `16` `SwcCallAnswer` · `17` `SwcCallHangup`.

---

## 6. `/run/mzd/hal.sock` — Binary C-ABI + Netlink-Style TLV (`v1`)

Strictly low-rate (`~0–5 msgs/s`) — **never carries 100 Hz input or pixel data**. Max `4` concurrent clients; max payload **`16,384 B`**.

### 6.1 Frame Header (`MzdHalHdr` / `struct mzd_hal_hdr`, 16 B LE) & TLV Framing

| Offset | Size | Field | Type | Meaning |
|---:|---:|---|---|---|
| `0` | 2 | `magic_ver` | `u16` | `0x4D01` (`'M' << 8 \| 1`) — fail closed on mismatch |
| `2` | 2 | `op` | `u16` | `MZD_OP_*` opcode (`0x0001..=0x00FF` events/ack, `0x0100..=0x0170` commands) |
| `4` | 2 | `flags` | `u16` | `bit 0`=`CMD`, `bit 1`=`EVENT`, `bit 2`=`ACK`, `bit 3`=`WANT_ACK`, `bit 4`=`PERSISTED` |
| `6` | 2 | `status` | `u16` | `AckStatus` on `ACK` frames (`0` otherwise) |
| `8` | 4 | `id` | `u32` | Client correlation ID (`0` = unsolicited) |
| `12` | 4 | `payload_len` | `u32` | Exact payload byte length following header (`<= 16384`) |

- **Payload layout:** `[fixed LE struct (4-byte multiple, 0 implicit padding)][0..N TLVs]`.
- **TLV attribute (`NLA_ALIGNTO = 4`):** `[tag: u16 LE][len: u16 LE][val: len bytes][0..3 zero pad]` where the next TLV begins at `4 + ((len + 3) & !3)`. Unknown TLV tags are skipped cleanly in `O(1)` for additive v1 evolution; unknown opcodes fail closed with `AckStatus::UnknownOpcode`.
- **Connect burst:** Immediately on `accept()`, `mzdd` sends `EvtHello` + initial snapshots (`EvtPower`, `EvtDisplay`, `EvtAudio`, `EvtReverse`, `EvtCamera`, `EvtVehicle`, `EvtTuner`, `EvtBluetooth`, `EvtLifecycle`).
- **Fail-closed `AckStatus` (`u16`):** `0`=`Ok` · `1`=`Unsupported` · `2`=`DisabledByPolicy` · `3`=`InhibitedByReverse` · `4`=`InhibitedByTbtOwner` · `5`=`BlockedByInterlock` · `6`=`InvalidValue` · `7`=`BadRequest` · `8`=`UnknownOpcode`.
- **Fail-closed `CapabilitySupport` (`u8`):** `0`=`Unsupported` (default) · `1`=`Verified` · `2`=`OptInExperimental`. Production UIs render only `Verified` controls by default.

### 6.2 Events (`mzdd` → Guest, `0x0001..=0x0010` + `0x00FF`)

| Opcode | Name | Fixed Size | Fixed Fields + Optional TLVs |
|---|---|---:|---|
| `0x0001` | `EvtHello` | `24 B` | `display[2]`, `caps_flags`, `hud_support`, `max_volume`, `storage_backing`, `quota_bytes` + TLVs: `BOARD_ID`, `GUEST_STORAGE_PATH`, `AUDIO_EQ_DESC`*, `VEH_SETTING_DESC`* |
| `0x0002` | `EvtReverse` | `4 B` | `engaged:u8`, `source:u8` (`0`=gpio, `1`=vip, `2`=sim); also mirrored `< 50 ns` in `state.shm` |
| `0x0003` | `EvtCamera` | `4 B` | `signal:u8`, `standard:u8` (`0`=unk, `1`=ntsc, `2`=pal), `power_good:u8` (`0x004b` keep-warm owned by `mzdd`) |
| `0x0004` | `EvtAudio` | `12 B` | `active_stream`, `latched_stream`, `volume`, `media/nav/call_volume`, `max_volume`, `flags` (`muted/ducked/mic/bose`) + `EQ_ENTRY`* (`[param, val, 0, 0]`) |
| `0x0005` | `EvtDisplay` | `8 B` | `backlight_pct`, `scrim_alpha`, `flags` (`night/screen_off/drm_failover/reverse_override`) + opt `LAST_WAKE` |
| `0x0006` | `EvtPower` | `8 B` | `ignition`, `flags` (`acc_on/prewake/stealth_dark/quiescing`), `battery_mv:u16` (`0`=unknown, `<= 20000`) |
| `0x0007` | `EvtDoorUnlockWake` | `0 B` | BCM key-fob pre-wake trigger |
| `0x0008` | `EvtShutdownRequested` | `8 B` | `reason:u8` (`0`=acc_off, `1`=low_v, `2`=thermal, `3`=user), `deadline_ms:u32` (`250 ms`) |
| `0x0009` | `EvtWatchdogHeartbeat` | `16 B` | `seq:u32`, `uptime_ms:u64` (offset 8) |
| `0x000A` | `EvtVehicle` | `12 B` | `speed_kph_x10:u16`, `steering_deg_x10:i16`, `gear`, `dimmer_level`, `flags` (`parking_brake/night_mode`) |
| `0x000B` | `EvtTuner` | `12 B` | `freq_khz:u32`, `band`, `signal:0..=100`, `hd_subchannel` (`0xFF`=none), `flags` (`stereo`) + opt `STATION_NAME`, `RADIO_TEXT`, `PTY_TEXT` |
| `0x000C` | `EvtBluetooth` | `8 B` | `remaining_s:u16`, `flags` (`discoverable/pairable`) + `BT_ADAPTER_NAME`, `BT_DEVICE`*, opt `BT_FAULT` |
| `0x000D` | `EvtBtSspRequest` | `4 B` | `passkey:u32` (`0..=999999`) + `BT_ADDRESS`, `BT_NAME` |
| `0x000E` | `EvtBtSspCleared` | `0 B` | Dismiss SSP confirmation |
| `0x000F` | `EvtVehicleSetting` | `8 B` | `value_kind:u8` (`0`=bool, `1`=i32), `value_i32:i32` + `SETTING_KEY` |
| `0x0010` | `EvtLifecycle` | `8 B` | `storage`, `interlock_block` (`0`=none, `1`=rev, `2`=not_parked, `3`=acc_off, `4`=low_batt, `5`=stale_vip, `6`=unverified_backup), `flags` |
| `0x00FF` | `Ack` | `0 B` | Header carries `status`, `id`, and `PERSISTED` flag + opt `DETAIL_TEXT` TLV |

### 6.3 Commands (Guest → `mzdd`, `0x0100..=0x0170`)

| Opcode | Name | Payload | Semantics & Safety Guards |
|---|---|---|---|
| `0x0100` | `CmdSetVolume` | `4 B`: `[level:u8, stream:u8]` | Clamped `0..=max_volume` (`stream=0xFF` active latched, else `0..=4`) |
| `0x0101` | `CmdAdjustVolume` | `4 B`: `[delta:i32]` | Scale-agnostic relative step on active latched stream |
| `0x0102` | `CmdSetMute` | `4 B`: `[muted:u8]` | Music-only mute invariant (`media` only) |
| `0x0103` | `CmdSetAudioFocus` | `4 B`: `[stream:u8, active:u8]` | Priority `call > voice > nav\|chime > media`; `voice`/`call` auto-enables `MSG_MIC_PWR_EN` |
| `0x0104` | `CmdSetVolumeHudHold` | `4 B`: `[active:u8]` | Keeps `nav`/`voice`/`call` latched during ~3 s Volume HUD hold |
| `0x0105` | `CmdSetEq` | `4 B`: `[param:u8, value:i8]` | `0`=bass/`1`=treble (`-6..=6`), `2`=fade/`3`=bal (`-8..=8`), `4`=speed_vol (`0..=7`), `5`=centerpoint/`6`=audiopilot (`0..=1`, Bose); blocked in Reverse |
| `0x0110` | `CmdSetBrightness` | `4 B`: `[percent:u8]` | `0..=100`, mapped through Stock `74.00.324A` Day / Night / Reverse-floor curves |
| `0x0111` | `CmdSetBrightnessStep` | `4 B`: `[step:i8]` | Direct Stock 11-step trim index (`-5..=5`) |
| `0x0112` | `CmdSetNightMode` | `4 B`: `[mode:u8]` | `0`=auto, `1`=day, `2`=night; syncs backlight & CarPlay night mode |
| `0x0113` | `CmdSetScreenOff` | `4 B`: `[off:u8]` | Smooth 800 ms dim-to-black; Layer 1 auto-wakes on Reverse/input |
| `0x0114` | `CmdSetScreenOffTimeout` | `4 B`: `[secs:u16, wake_nav:u8]` | `0`=off, `15\|30\|60\|120` s night auto-dim; `wake_nav`: `0`/`1`/`0xFF`=unchanged |
| `0x0115` | `CmdClaimDrmMaster` | `0 B` | Atomically yields `mzdd` DRM Reverse failover (`DRM_FAILOVER -> 0`) before Guest `drmSetMaster` |
| `0x0120` | `CmdTuneRadio` | `8 B`: `[freq_khz:u32, band:u8]` | NA FM `87700..=107900` (200 kHz), AM `530..=1710` (10 kHz) |
| `0x0121` | `CmdSeekRadio` | `4 B`: `[up:u8]` | Hardware TAU seek up/down |
| `0x0130` | `CmdSetHudNav` | `8 B` + TLVs | `[dist_m:u32, speed_lim:u16, src:u8]` + `HUD_MANEUVER`, opt `HUD_ROAD`; enforces TBT exclusivity & verified-HUD gate |
| `0x0131` | `CmdSetHudBrightness` | `4 B`: `[percent:u8]` | Fails closed (`Unsupported`/`DisabledByPolicy`) if ADD HUD absent |
| `0x0132` | `CmdClearHud` | `4 B`: `[source:u8]` | Clears active ADD HUD owned by `source` |
| `0x0140` | `CmdSetVehicleSetting` | `8 B` + `SETTING_KEY` | `[kind:u8, _, val:i32]`; range-checked, blocked in Reverse / policy gate |
| `0x0150` | `CmdBtStartPairing` | `0 B` | Unconditionally sends `disconnect_session` to `cprxd` (`bt_coex_state=1` + mDNS cooldown) & opens 120 s pairing |
| `0x0151` | `CmdBtCancelPairing` | `0 B` | Immediately disables BlueZ `Discoverable` + `Pairable` |
| `0x0152` | `CmdBtRespondSsp` | `4 B`: `[accepted:u8]` + `BT_ADDRESS` | Confirms/cancels 6-digit SSP request |
| `0x0153..0x0155` | `CmdBtConnect` / `Disconnect` / `Forget` | `0 B` + `BT_ADDRESS` | 1-step phone switch / non-destructive disconnect / remove bond |
| `0x0156` | `CmdBtClearAll` | `0 B` | Clears all BT bonds + CarPlay pairings + active session |
| `0x0160` | `CmdPowerHold` | `4 B`: `[hold:u8]` | Bounded `<= 50 s` inside `mzdd` (`53 s` VIP ceiling) |
| `0x0161` | `CmdGuestReady` | `0 B` | Guest rendered Frame 0 → VIP normal mode + `boot_phase=2` |
| `0x0162` | `CmdPowerdownReady` | `0 B` | Guest finished flushing `$MZD_GUEST_DIR` after `EvtShutdownRequested` |
| `0x0163` | `CmdGuestHeartbeat` | `4 B`: `[seq:u32]` | Optional 1 Hz Guest liveness signal |
| `0x0164` | `CmdSyncGuestStorage` | `0 B` | Requests immediate crash-safe flush of `$MZD_GUEST_DIR` |
| `0x0165..0x0167` | `CmdRebootStock` / `Uninstall` / `UsbUpdate` | `0 B` | Double-checked interlocks (`Park`, `ACC ON`, `>= 11.8 V`, not Reverse) |
| `0x0170` | `CmdCameraTestPattern` | `4 B`: `[enabled:u8]` | Bench diagnostic only; rejected while moving or in Reverse |
| `0x0F00` | `CmdSimInject` | `4 B` `[sim_kind:u8]` + body | **Simulator only (`mzdd-sim`)**: injects Reverse, ACC, DoorUnlock, Battery mV, Vehicle, Illumination, 16 B `MzdInputEvent`, Tuner, Bose/Std, Camera; **real `mzdd` ALWAYS fails closed with `Unsupported`** |

### 6.4 TLV Tag Registry (`u16`)

`0x0001` `DETAIL_TEXT` · `0x0002` `BOARD_ID` · `0x0003` `GUEST_STORAGE_PATH` · `0x0004` `AUDIO_EQ_DESC` (`8 B`) · `0x0005` `VEH_SETTING_DESC` (`4 B + key`) · `0x0006` `LAST_WAKE` · `0x0007` `STATION_NAME` · `0x0008` `RADIO_TEXT` · `0x0009` `PTY_TEXT` · `0x000A` `BT_ADAPTER_NAME` · `0x000B` `BT_DEVICE` (`4 B + addr + name`) · `0x000C` `BT_FAULT` · `0x000D` `BT_ADDRESS` · `0x000E` `BT_NAME` · `0x000F` `SETTING_KEY` · `0x0010` `HUD_MANEUVER` · `0x0011` `HUD_ROAD` · `0x0012` `EQ_ENTRY` (`4 B`).

---

## 7. Zero-Copy Media Sockets (`camera.sock`, `video.sock`, `vpu-stream.sock`)

### 7.1 `camera.sock` (`mzd-cam` → Guest) & `video.sock` (`mzd-vpu` → Guest)

The Guest binds `/run/mzd/camera.sock` and `/run/mzd/video.sock` as `AF_UNIX` `SOCK_SEQPACKET` listeners; Layer 1 (`mzd-cam`, `mzd-vpu`) auto-connects (retrying seamlessly across Guest restarts) and pushes `SCM_RIGHTS` DMABUF FDs (`<= 16` buffers, packed LE `u32` words from `sdk/include/mzd.h`):

| Message | `cmd` | Dir | Size | Layout (`u32` words) + Ancillary |
|---|---:|---|---:|---|
| `REGISTER_BUFFERS_V2` | `4` | L1 → Guest | `40 B` | `[4, count, width, height, y_stride, u_offset, v_offset, uv_stride, buf_size, fourcc]` + `count` DMABUF FDs |
| `REGISTER_BUFFERS` *(v1)* | `1` | L1 → Guest | `36 B` | Same without `fourcc` (infers `'NV12'` if `v_offset==0`, else `'YU12'`) |
| `PRESENT` | `2` | L1 → Guest | `20 B` | `[2, buf_idx, seq, fps_x10, meta_word]` |
| `STOP` | `3` | L1 → Guest | `4 B` | `[3]` (stream ended — hide surface, keep socket & VPU warm) |
| `RELEASE` | `10` | Guest → L1 | `8 B` | `[10, buf_idx]` (return buffer post-VSYNC so producer can `QBUF`) |

- **FourCCs:** `camera.sock` = `'RG16'` (`0x3631_4752`, `800×480`, `y_stride=1600`, `buf_size=768000`, `4` weave 30i or `6` VDIC 60p buffers); `video.sock` = `'NV12'` (`0x3231_564E`) or `'YU12'` (`0x3231_5559`).
- **`PRESENT.meta_word`:** `0x100 | avg_y` = right-edge Y luma (`0..=255`, `video.sock`); `0x200 | sig_state` = camera lock state (`0`=unknown, `1`=no_signal → clear black immediately, `2`=locked, `camera.sock`).
- **Ownership:** Producers never `QBUF` a presented `buf_idx` until `RELEASE(buf_idx)`. Guests MUST immediately `RELEASE` superseded frames and close any unexpected/excess `SCM_RIGHTS` FDs.

### 7.2 `vpu-stream.sock` (`cprxd` / Producer → `mzd-vpu`)

`AF_UNIX` `SOCK_STREAM` (`SO_SNDBUF`/`SO_RCVBUF = 1 MiB`): `[body_len: u32 LE][H.264 Annex-B bytes]`. `0` = keepalive; `> 4 MiB` fails closed; prepend `SPS+PPS` before every `IDR`; EOF emits `STOP` on `video.sock`.

---

## 8. Wireless CarPlay Sidecar (`carplay.sock` & `carplay-hid.sock`)

- **`/run/mzd/carplay.sock`** (`AF_UNIX` `SOCK_STREAM`, NDJSON `v: 1`, `<= 16 KiB` / line): Bound by the Guest; standalone upstream `cprxd` auto-connects and emits `hello` + current `session_state` on connect.
  - **Commands (`Guest → cprxd`):** `set_night_mode`, `change_modes`, `request_ui`, `request_keyframe`, `send_hid`, `set_oem_icons`, `send_location`, `set_nav_gain` (`-24..=+12 dB`), `disconnect_session` (restores `bt_coex_state=1` & pauses mDNS re-invite).
  - **Events (`cprxd → Guest`):** `hello`, `session_state`, `modes_changed`, `route_guidance`, `call_state`, `oem_icon_requested`, `location_control`, `night_mode_ack`, `hid_set_input_mode`, `disable_bluetooth`, `alt_audio_state`.
- **`/run/mzd/carplay-hid.sock`** (`AF_UNIX` `SOCK_DGRAM`, `<= 128 B` ASCII; optional UDP `127.0.0.1:49876` alias):
  `T <0|1> <x> <y>` · `MT <n> <slot> <0|1> <x> <y> ...` · `K <sel> <back> <home> <dx> <dy> <wheel>` · `M take|untake|keyframe`.

---

## 9. Guest Storage (`/var/lib/mzd/guest/<id>/`) & Migration Map

- **Isolated Crash-Safe Storage:** Write plain files under `$MZD_GUEST_DIR` (`write .tmp -> fsync -> rename`, within `hello.guest_storage.quota_bytes`, zero symlinks escaping the dir). `mzd-persist` transparently syncs to removable `GL_DATA` or double-buffered CRC32 `mmcblk0boot1` inside Mazda's `410 ms` ACC-OFF window. Layer-1 secrets (`/var/lib/mzd/system/`, `0700`) are never exposed to Guests.
- **Migration Map (`greenlight` → `mzd-kit` v1):**
  - Embedded HAL + `/run/greenlight/vehicle-hal.sock` → `/run/mzd/state.shm` + `/run/mzd/input.sock` + `/run/mzd/hal.sock` (`mzdd` binds)
  - `/run/greenlight/{camera,video,vpu-stream}.sock` → `/run/mzd/{camera,video,vpu-stream}.sock` (Guest binds `camera.sock` & `video.sock`, Layer 1 connects; `mzd-vpu` binds `vpu-stream.sock`)
  - `/run/greenlight/carplay-continuity.sock` + UDP `:49876` → `/run/mzd/carplay.sock` (Guest binds, `cprxd` connects) + `/run/mzd/carplay-hid.sock` (`cprxd` binds)
  - `/mnt/data/greenlight-data` → `/var/lib/mzd/guest/<id>/` (`mzd-persist` managed)
