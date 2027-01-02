# Mazda Connect Gen-1 Renesas VIP SPI Wire Reference (`0x0002..=0x0245`)

Clean-room wire reference for the full-duplex Renesas VIP MCU SPI bus on Mazda Connect Gen-1 head units (i.MX6Q `ECSPI2` `/dev/spidev1.0`, `4 MHz`, SPI Mode 3, IRQ `GPIO42`).

> **Machine-readable catalog:** [`mzdd/crates/mzd-hal-mazda-gen1/src/vip_catalog.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip_catalog.rs) (`310` sorted entries covering all `220` VIP→host emitters and all `47` host→VIP dispatchers; `VIP_MSG_CATALOG`, `lookup_vip_msg`).
>
> **Companion hardware & protocol guides:**
> - [`docs/BOARD_BUS_MAP.md`](BOARD_BUS_MAP.md): Physical UART1 (Display MCU), UART3 (GNSS Teseo II vs WCP u-blox `NEO-M8L`), UART5 (RS-485), Audio SSI/I2C, USB FlexConnect, and complete GPIO/SPI map
> - [`docs/UART5_SDLP_RDS.md`](UART5_SDLP_RDS.md): TAU RS-485 SDLP (`500 kbps 8N1`) framing and RDS/HD/VICS/DSQM payloads
> - [`docs/PROTOCOL_V1.md`](PROTOCOL_V1.md): Layer-1 (`mzdd`) to Layer-2 Guest binary IPC contract
> - [`docs/CAPABILITIES.md`](CAPABILITIES.md): End-to-end verification status ledger

---

## 1. Transport Framing, Provenance Tiers & Wire Quirks

### 1.1 SPI Transport Frame (20 Bytes Fixed)

Every full-duplex transaction on `/dev/spidev1.0` exchanges exactly `20` bytes:

- **Control frames:** Idle `[0x00; 20]`, ACK `[0xC1, 0x03, 0x00..]`, NACK `[0xC2, 0x03, 0x00..]`.
- **Data frames:** `[msg_id_lo, msg_id_hi, len, payload[0..len], pad..., csum_u8]` where `frame[0..2]` is the 10-bit `msg_id` (`u16 LE`, `0x0000..=0x03FF`), **`frame[2]` is `len` (`0..=16`)**, payload bytes occupy **`frame[3..3 + len]`** (zero-padded through `frame[18]`), and **`frame[19]` is a 1-byte (`u8`) wrapping sum `sum(frame[0..19]) & 0xFF`**, encoded/decoded by `mzd_hal_mazda_gen1::vip::VipMessage::encode` / `VipFrame::decode`.
- **Integer endianness:** Multi-byte fields inside VIP SPI payloads are **little-endian (`LE`)** unless explicitly marked big-endian (`BE`). Most host→VIP CAN TX commands carry a 2-byte big-endian `[pid_hi, pid_lo]` prefix (`0xA0 xx` for Private MS-CAN, `0xD9..=0xFE xx` for Public HS-CAN).

### 1.2 Payload Framing Modes

| Framing | Wire Convention |
|---|---|
| **`Raw`** | Direct fixed-offset binary or ASCII payload without a PID mask prefix. |
| **`PidMask1B`** | `p[0]` is an 8-bit presence mask (`b0..=b7`); present field blocks pack contiguously starting at `p[1]`. |
| **`PidMaskCont`** | 2-byte continuation mask (`15` PIDs = `7 + 8`): **`p[0]` bits `0..=6`** select slots `0..=6`, **`p[0]` bit 7 (`0x80`)** is the continuation flag (never a PID), and **`p[1]` bits `0..=7`** select slots `7..=14`; data starts at `p[2]`. |
| **`ModeData`** | 2-byte sub-opcode prefix (`u16 LE` on `0x0123` RX; 2-byte BE `[pid_hi, pid_lo]` on CAN TX commands). |
| **`SpecialMask`** | Extended 2-byte mask used by HEC customization frames (`0x012F`, `0x0130`, `0x0139`). |

### 1.3 Provenance Tiers

Every entry in this document and [`vip_catalog.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip_catalog.rs) carries an explicit provenance tier:

- **Verified on car (`VerifiedOnCar`)**: Wire layout, framing, and scaling empirically confirmed on live vehicle hardware / 31-drive baseline corpus (`85,181` frames: `78,893` RX + `6,288` TX; `116` unique RX MsgIDs, `0` length mismatches).
- **Observed on car, partial (`ObservedOnCarUnverified`)**: MsgID, framing, and length confirmed on live vehicle hardware; individual fault/option bits or full dynamic range not yet exercised live.
- **Decoded statically (`DecodedStaticUnverified`)**: Framing and field layout determined via clean-room protocol analysis; `0` frames captured on the baseline vehicle (unequipped option, event-triggered, or TX-only).
- **Observed unknown (`ObservedUnknown`)**: **`0` entries remain** across all `116` live-vehicle RX MsgIDs in the baseline corpus (`0x0039`, `0x0153`, and `0x01AF` are all resolved below; the enum variant is retained for future unknown observations).

<!-- generated:vip-catalog-summary:start -->
**Machine-readable catalog totals (`VIP_MSG_CATALOG`, synced via `cargo xtask docs`):** `310` entries (Direction: `Rx` `217`, `Tx` `80`, `BiDi` `13` (`230` `Rx+BiDi`, `93` `Tx+BiDi`) · Provenance: `VerifiedOnCar` `88`, `ObservedOnCarUnverified` `58`, `DecodedStaticUnverified` `164`, `ObservedUnknown` `0` · `car_observed`: `129`).

| Domain (`VipDomain`) | Total | Rx | Tx | BiDi | Verified | Observed | Static | Unknown | Car Observed |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `System` | `35` | `13` | `17` | `5` | `17` | `0` | `18` | `0` | `15` |
| `Input` | `30` | `30` | `0` | `0` | `24` | `0` | `6` | `0` | `10` |
| `PublicCan` | `124` | `104` | `15` | `5` | `36` | `38` | `50` | `0` | `74` |
| `PrivateCan` | `78` | `50` | `26` | `2` | `0` | `18` | `60` | `0` | `18` |
| `Audio` | `16` | `8` | `8` | `0` | `11` | `1` | `4` | `0` | `11` |
| `Diagnostics` | `27` | `12` | `14` | `1` | `0` | `1` | `26` | `0` | `1` |
| **Total** | **`310`** | **`217`** | **`80`** | **`13`** | **`88`** | **`58`** | **`164`** | **`0`** | **`129`** |
<!-- generated:vip-catalog-summary:end -->

### 1.4 Critical Wire-Level Quirks & Hardware Footguns

1. **`0x0119` (`EPAS_Control`) uninitialized stack leak:** VIP hardcodes `p[0] = 0x7E` (bit 0 steering-wheel angle is never populated; HS-CAN `0x086`/`0x082` are absent from the Gen-1 VIP RX table) and sets `len = 10` while writing only `p[0..=6]`. Trailing bytes **`p[7..=9]` leak uninitialized stack bytes verbatim from the preceding `0x0116[7..=9]`** (hydraulic brake pressure + QF, matching in `2,330 / 2,331` live frames). Always ignore `0x0119[7..=9]`.
2. **`0x0158` (`PowerTrainGroup2`) omitted mask bit:** VIP packs `8` bytes (`p[0] = 0x1F`, omitting bit 5 `0x20`) even though `u16 LE p[6..=7]` streams live 10-bit `AIR_AMB_ACTL` (`((CAN 0x420[6] & 3) << 8) | CAN 0x420[7]`, live `517..=533`, raw-to-°C uncalibrated).
3. **`0x013A` (`RBCM`) & `0x01D9` (`DAB`) mask width:** `0x013A` arrives as `15` bytes with a **1-byte** mask `p[0] = 0x01` and data at **`p[1..=14]`** (NOT `p[2..]`). Conversely, `0x01D9` arrives as `15` bytes with a **2-byte** continuation mask `[0xFF, 0x01]`.
4. **`0x0131` (`CMUControl_Response`) sole bit-7-clear 2-byte mask & reset ACK asymmetry:** RX `0x0131` is `3` bytes `[0x00, 0x04, val]` (bit 7 of `p[0]` is `0`, selecting slot `9` = `0xDD59` HFL status only). VIP **never** echoes maintenance, oil, or fuel resets (`0xDD4A`, `0xDD4F`, `0xDD52..=0xDD54`) on RX `0x0131`.
5. **`0x017E` (`WarningBitmapReqTx`) 16-byte requirement:** VIP unconditionally reads `16` bytes (`4 × u32 LE`, `W = 1..=104`). Sending only `12` bytes (as legacy firmware does) causes a 4-byte VIP buffer over-read when testing `W = 97..=104`. Always transmit all `16` bytes.
6. **`0x005A` (`GnssPowerState`) endianness swap & EEPROM hazard:** Host TX uses **big-endian** `[0xA0, 0xF0, state]`, whereas VIP RX replies with **little-endian** `[0xF0, 0xA0, state]`. **`state = 0` persists to VIP EEPROM**: never toggle `state = 0` repeatedly in a loop.
7. **`0x0160` (`SpiCommReady`, `0 B`):** VIP ignores `len = 0` SPI TX on `0x0160` as a no-op (stock host synthesizes `0x0160` locally upon `0x0002` handshake).
8. **`0x0033`, `0x0034`, `0x0172`, `0x01B0` RX, `0x01C5`:** Dead legacy host handlers (`0` VIP MCU emitters in Gen-1 VIP firmware). `0x01AB` is dead unreferenced VIP code (`0` callers).

---

## 2. Core VIP System, Power, Watchdog, Clock & GNSS Control (`0x0002..=0x00E2`, `0x0144`, `0x01D5`)

| MsgID | Dir | Len | Payload Layout & Semantics | Provenance |
|---|---|---:|---|---|
| `0x0002` | BiDi | `0` | Cold-boot / link-sync `SysHello` handshake (strictly `0 B` both ways: carries **no** wake-reason byte). | Verified on car |
| `0x0030` | Tx | `0` | Host watchdog heartbeat reply (sent every `~900 ms` or on `0x0031`; missing 60 cycles triggers VIP reset). | Verified on car |
| `0x0031` | Rx | `0` | VIP MCU watchdog heartbeat request requiring `0x0030` reply. | Verified on car |
| `0x0037` | Rx | `1..=2` | `1 B` `u8` or `2 B` `u16 LE` VIP self-imposed reset / watchdog diagnostic reason status. | Decoded statically |
| `0x0038` | Tx | var | VIP CPU-idle monitor control frame paired with `0x0039`. | Decoded statically |
| **`0x0039`** | Rx | `4` | **`u32 LE` VIP MCU CPU-idle loop counter** (`idle_iterations / 100` over each `5,000 ms` nominal / `~5.10 s` live window; higher = more VIP idle headroom; live `26,431..=32,845` car, `56,395..=68,088` bench). | **Verified on car** |
| `0x003A` / `0x003F` | BiDi | `16` / var | SPI transport buffer / queue error diagnostic frames. | Decoded statically |
| `0x003B` → `0x003C` | Tx / Rx | var / `15` | Requests (`0x003B`) and reads (`0x003C`, `4 B` header + `11 B` ASCII chunks) the 19 × 30 B VIP module version table (e.g. `VIP_APP-MAZ150_10.13.012`). | Decoded statically |
| `0x003D` → `0x003E` | Tx / Rx | var / `15` | Controlled VIP software reset request (`0x003D`) and `15 B` pre-reboot ACK (`0x003E`). | Decoded statically |
| **`0x0041`** | Rx | `2` | **`[state, 0x00]` Public CAN Bus Status:** `0=Idle, 1=Active, 2=Sleep/Inactive, 3=Error`. **NOT ACC power**: transition to `2` anchors VIP's `~60.0 s` hard PMIC cut! | Decoded statically |
| **`0x0043`** | Tx | `1` | **PMIC Power Hold (ASCII `'0'`/`'1'`):** **`'0'` (`0x30`) releases power hold / signals shutdown ready**; `'1'` (`0x31`) leaves hold asserted. | Verified on car |
| `0x0044` | Rx | `2` | **`[state, 0x00]` Private MS-CAN Bus Status:** `0=Idle, 1=Active, 2=Sleep/Inactive, 3=Error` (**NOT ACC power**). | Decoded statically |
| `0x0046` | Tx | `1` | `[0xFF]` polls Public CAN bus status (triggers `0x0041`). | Decoded statically |
| `0x0047` | BiDi | `1` | `[0x01]` VIP power-manager state acknowledgement / wake notify. | Decoded statically |
| `0x0048` | Tx | `1` | ASCII `'1'`/`'0'` emergency shutdown signal asserted immediately before `0x0043 = '0'` on `0x00E1` / thermal cutoff. | Decoded statically |
| `0x004A` | Tx | `1` | ASCII `'1'`/`'0'` cabin microphone phantom bias rail enable. | Verified on car |
| `0x004B` | Tx | `1` | ASCII `'1'`/`'0'` backup camera 6 V supply rail enable. | Verified on car |
| `0x004C` | Tx | `1` | VIP power-manager auxiliary peripheral output bit 7 (alongside `0x004A`/`0x004B`). | Decoded statically |
| `0x0050` | Tx | `1` | ASCII `'1'` `MAP_Normal_Mode` startup completion announcement. | Verified on car |
| `0x0051` | Tx | `1` | ASCII `'0'`/`'1'` `MAP_Powerdown_Ready` clean-sleep handshake (set `'1'` immediately before `0x0043 = '0'`). | Verified on car |
| **`0x005A`** | BiDi | `3` | **u-blox GNSS Power State (`state ∈ {0=OFF, 1=ON}`):** TX **BE** `[0xA0, 0xF0, state]` → RX **LE** `[0xF0, 0xA0, state]`. **WARNING: `state = 0` writes VIP EEPROM!** | Decoded statically |
| **`0x005B`** | Tx | `1` | **CMU Board-Type / u-blox I2C Start Notify:** `0x01` = ST Teseo II board, `0x02` = WCP u-blox `NEO-M8L` board (activates VIP I2C `0x42`), `0xFF` = error. Persists `1|2` to VIP EEPROM. | Decoded statically |
| `0x0080` → `0x0081` | Tx / Rx | `1` / `2` | ATOD poll (`[0x03]` = 12 V battery sense) → `u16 LE` count (`18.367 mV/LSB + 186 mV`). | Verified on car |
| `0x0082` → `0x0083` | Tx / Rx | var / `0` | Analog / SWC channel config request (`0x0082`) and `0 B` ACK (`0x0083`). | Decoded statically |
| **`0x00C0`** | Rx | `8` | **VIP Discrete GPIO Snapshot:** `b0` mic PG, `b1` cam PG, `b2` USB PG, **`b3` debounced Reverse**, `b6` USB enable feedback, **`b7` CAN Inhibit Sense** (`1` when Public CAN sleeps). | Verified on car |
| `0x00E0` | Rx | `1` | Authoritative `CAN_Day_Mode` (`0x01 = Day`, `0x00 = Night`). | Verified on car |
| `0x00E1` | Rx | `0` | **`Safe_Shutdown` (`0 B`):** VIP emergency voltage out-of-bounds cutoff (deferred while Reverse is active). | Verified on car |
| `0x00E2` | Rx | `1` | `CAN_Ignition_Status` (`bit 0`: `0 = Off`, `1 = Run`; distinct from `GPIO106` ACC sense). | Verified on car |
| **`0x0167`** | Rx | `2` | **Settled Ignition Timers (`1 B` PID mask):** `p[0] & 0x01` = 5 s settled (`0xFE74`), `p[0] & 0x04` = 6 s (`0xFEAE`), `p[0] & 0x02` = 10 s (`0xFEA7`); `p[1]` = raw 4-bit ignition status (`0=Off, 2=Acc, 4=KOEO, 5=Engine Running, 6=Start`). Strictly one-shot per `ig_raw >= 4` entry (not replayed by `0x0144`); drives Layer-1 warning allowable gating alongside a `5,000 ms` sustained `0x0118[9]` monotonic fallback. | **Verified on car** |
| `0x0144` | BiDi | `1` | `[0x01]` `VBS_Ready`: host TX unlocks vehicle CAN/TAU broadcasts and VIP echoes `0x0144` back. | Verified on car |
| `0x01D5` | Tx | `2` | `[id_lo, id_hi]` generic read-only on-demand VIP snapshot poll (e.g. `0x0121` EngineConf, `0x0195` TAU status). | Verified on car |

### 2.1 Power-State, Pre-Wake & Clock-Sync Architecture

- **Door-Open Stealth Pre-Wake (`GPIO106`):** No VIP wake-reason opcode exists (`0x0002` is `0 B`). Door-open / key-fob pre-wake is detected strictly by sampling physical **`GPIO106` (`DI_ACC_SENSE`, active-LOW: `0 = ACC ON`, `1 = ACC OFF`)** at boot (plus `GPIO43` for Reverse wake). When `GPIO106 == 1` (`ACC OFF`) at boot, the display stays dark and TAU audio remains disconnected until `GPIO106` transitions to `0` (`ACC ON`).
- **Live-Silicon ACC-OFF Shutdown Ceiling (`~60.0 s` post-CAN sleep):**
  - `T + 0.13–0.41 s`: Switched USB/SD 5 V bus power drops (flush USB storage within `250 ms`).
  - `T + 1.0 s`: Private MS-CAN enters sleep (`0x0044 = [0x02, 0x00]`).
  - **`T + 3.7 s`:** Public HS-CAN enters sleep (`0x0041 = [0x02, 0x00]` + `0x00C0[7] = 1`); **VIP's `~60.0 s` hardware PMIC cut countdown starts here.**
  - `T + 16 s`: Peripheral / LVDS power rails drop (`~12 s` after Public CAN sleep) while i.MX6Q + VIP SPI remain alive.
  - **`T + 63.8–64.6 s` (`t_can_sleep + ~60 s`):** VIP hard-cuts 12 V PMIC rails (`0.335 A -> 0.002 A`) even if `0x0043 = '1'` is continuously held. (`mzdd` caps `CmdPowerHold` at `<= 50 s` inside this window.)
- **Clean Sleep vs Emergency vs Board Cold Reset:**
  - *Clean deep sleep (CAN-sleep-gated):* After ACC-OFF quiesce, wait for Public CAN sleep (`0x0041 == 2`, bounded by a `CLOCK_MONOTONIC` safety timeout if CAN never reports Sleep), then send `0x0051 = '1'` (`MAP_Powerdown_Ready`) → `100 ms` → `0x0043 = '0'` (`PowerHold` off), and **immediately cease sending `0x0030` VIP heartbeats** (and `0x0080` ATOD polls) so VIP transitions cleanly to sleep instead of triggering the 48 s PreWake watchdog restart loop (`#59`).
  - *Emergency shutdown:* `0x0048 = '1'` → `0x0043 = '0'` (immediately ceasing `0x0030` heartbeats).
  - *Full board cold reset:* Stop VIP traffic and pulse physical `gpio-103` (`DO_VIP_RESET`, idle HIGH → drive LOW then HIGH). SoC-only warm reboot uses i.MX6 `WDOG1` without resetting VIP.
- **Cluster Clock-Sync Negative Proof:** Mazda Gen-1 has **no** CAN/VIP wall-clock SET or READ protocol (the instrument cluster has no standalone digital clock; the CMU screen is the vehicle's sole clock). For offline cold-boot clock continuity across deep sleep, `0x0123 0xC000` `GlobalRealTime` (`0.1 s/LSB` deciseconds) ticks continuously in the BCM while the 12 V battery remains connected.

---

## 3. Physical HMI Inputs (`0x0084..=0x00B6`)

All input messages are `VIP → Host`, `Raw` framing, `1` byte payload (`step_count` for rotaries; `1 = press, 0 = release` for switches). Volume rotary and SWC Vol±/Mute are consumed strictly below `PROTOCOL_V1` in Layer 1 (`mzdd`) so volume never double-steps.

| MsgID | Control | Layer-1 Policy | Provenance |
|---|---|---|---|
| `0x0084` / `0x0085` | Center Volume knob CW / CCW (`step_count`) | Consumed in L1 (`EvtAudio` / `EvtVolumeUi`) | Verified on car |
| `0x0086` / `0x0087` | Center Commander dial CW / CCW (`step_count`) | Forwarded on `input.sock` (`RotaryId::Commander`) | Verified on car |
| `0x0089` | Commander / LIN auxiliary slot | Unassigned in standard key map | Decoded statically |
| `0x008A` | Global all-buttons-released sentinel | Clears held switch states | Verified on car |
| `0x008B` / `0x008C` | SWC Volume Down / Volume Up (`SW1Button1/2`) | Consumed in L1 | Verified on car |
| `0x008D` / `0x008E` | SWC Track Next (`Seek+`) / Track Prev (`Seek-`) | Forwarded on `input.sock` | Verified on car |
| `0x008F` | SWC Mode / Source switch (`SW1Button5`) | Forwarded on `input.sock` (`CarKey::Music`) | Decoded statically |
| `0x0090` | SWC Mute (`SW1Button6`) | Consumed in L1 | Verified on car |
| `0x0091..=0x0093` | Alternate SWC Vol- / Seek+ / Seek- (`SW1Button7..=9`) | `0x0091` L1-consumed; `0x0092`/`93` forwarded | Decoded statically |
| `0x0094` | Center Volume-knob Mute push (`SW1Button10`) | Consumed in L1 | Verified on car |
| `0x0098` | SWC Voice / Push-to-Talk | Forwarded on `input.sock` (`CarKey::SwcVoice`) | Verified on car |
| `0x0099` / `0x009A` | SWC Call Answer / Call Hang-Up (`SW2Button2/3`) | Forwarded on `input.sock` | Verified on car |
| `0x00A7` / `0x00A8` / `0x00A9` | Console Music / Nav / ★ Favorites hardkeys | Forwarded on `input.sock` | Verified on car |
| `0x00AA..=0x00AE` | Commander Tilt Up (`0xAA`), Push (`0xAB`), Down (`0xAC`), Left (`0xAD`), Right (`0xAE`) | Forwarded on `input.sock` | Verified on car |
| `0x00B2` / `0x00B3` | Console Home (`0xB2`) / Back (`0xB3`, hold on boot = bootloader menu) | Forwarded on `input.sock` | Verified on car |
| `0x00B6` | Legacy ★ Favorites compatibility alias (`SW4Button5`) | Forwarded on `input.sock` (`CarKey::Favorites`) | Decoded statically |

---

## 4. Powertrain, Chassis & Factory-Calibrated IMU / Dynamics

All three IMU axes follow right-handed **ISO 8855 / SAE Z-up**: **`+X` = Forward**, **`+Y` = Left**, **`+Z` = Up (CCW / Left turn positive)**.

| MsgID | Source CAN | Len / Mask | Exact Wire Layout, Factory Scaling & SNA | Provenance |
|---|---|---:|---|---|
| **`0x0100`** | HS `0x215` | `9 B` (`0x0F`) | 4× `u16 LE` wheel speeds `[FL, FR, RL, RR]` at `p[1..=8]`: **`v_kmh = (raw - 10000) * 0.01`** (valid `0..=40000` = `-100..=+300 km/h`; `0x2710 = 0.00`; `65534/65535 = SNA`). | **Verified on car** (`EvtVehicle` / `state.shm`) |
| **`0x0107`** | HS `0x420` | `5 B` (`0x0F`) | `p[1]` Coolant **`raw - 40 °C`** (`0xFF = SNA`); **`p[2]` `OdoCount`** mod-`255` (`0..=254`, `0xFF = SNA`, **`0.20 m/pulse`** = `5,000 p/km`); **`p[3]` `FuelPulse`** mod-`255` (`0..=254`, `0xFF = SNA`, **`200 µL/pulse`** = `5,000 p/L`); `p[4]` `AirAmb_P_Actl` (6-bit `0..=62`, `63 = SNA`, inferred `~2 kPa/LSB`). | **Verified on car** (`EvtPowertrain` / `EvtEnergyEconomy`) |
| **`0x0116`** | HS `0x078` | `10 B` (`0x07`) | **Yaw Rate:** `u16 LE p[1..=2]` = sum of `p[3]` 12-bit samples (`avg = sum / p[3]`, SNA `4094/4095`, `p[3]=0` invalid) → **`omega_deg_s = (avg - 2047) / 26.5`** (`0.03773585 °/s/LSB`, `0.000658615 rad/s/LSB`, **+CCW/Left**).<br>**Longitudinal Accel:** `p[4]` QF (`3=valid, 1=4000, 0=SNA`), `u16 LE p[5..=6]` 13-bit (`0..=8191`, `0xFFFF=SNA`) → **`a_long = (raw - 4000) * 0.01 m/s²`** (**+Forward**).<br>**Hydraulic Brake Pressure:** `u16 LE p[7..=8]` 13-bit (`0..=762`), `p[9]` QF (`3=valid, 1=152, 0=SNA`) → **`P_MPa = raw * 0.032768 - 5.0`** (resting `152 ≈ 0 MPa`). | **Verified on car** (`EvtVehicleDynamics` `0x001D`) |
| **`0x0169`** | HS `0x079` | `4 B` (`0x02`) | **Lateral Accel:** `p[1]` QF (`3=valid, 1=4000, 0=SNA`), `u16 LE p[2..=3]` 13-bit (`0..=8191`, `0xFFFF=SNA`) → **`a_lat = (raw - 4000) * 0.01 m/s²`** (**+Left**). *(b0 `0xFEA1` BMS info 2 unseen on ICE trims.)* | **Verified on car** (`EvtVehicleDynamics` `0x001D`) |
| **`0x0118`** | HS `0x09F` | `11 B` (`0x1F`) | `p[1]` un-debounced CAN reverse lamp (**NEVER** mix into FMVSS 111 Reverse!); `p[2]` parking brake; `p[4]` cluster dimmer (`28..=100%`); `p[5]` dimmer cancel; `p[6]` `LowSpeedCMbBOnOff` (`SCBS_OnOff`, `0/1`); `p[9]` ignition ctrl (`0=Off, 2=Acc, 4/5=Run, 6=Start`). | **Verified on car** (`EvtVehicle` / `state.shm`) |
| **`0x0119`** | HS `0x240` | `10 B` (`0x7E`) | EPAS: `p[1]` motor current (A); `p[2]` signed steering column torque (`raw - 128`); `p[4]` EPAS status. **Bit 0 (`0xD904` steering wheel angle `(raw-16000)*0.1°`) is NEVER emitted by Gen-1 VIP** (`0x086`/`0x082` absent from VIP RX table), and **`p[7..=9]` is an uninitialized stack leak from `0x0116[7..=9]`** (must be ignored!). | **Verified on car** (`EvtPowertrain`) |
| **`0x011A`** | HS `0x228`/`0x4FA` | `5/9/13 B` | `mask=0x01` (`5 B`): `p[1]` engine load (`0..=127`), neutral/clutch; `mask=0x02` (`9 B`): AT gear & lever (`1=P, 2=R, 3=N, 4=D, 5/6=L`; omitted on MT). | **Verified on car** (`state.shm.gear`) |
| **`0x011B`** | HS `0x09E`/`0x09F`/`0x4F3` | `2/4 B` (`0x04`) | `mask=0x04`: `p[1]` indicated fuel gauge level. | **Verified on car** (`EvtPowertrain`) |
| **`0x011E`** | HS `0x4FA`/`0x49C` | `3/11 B` | `mask=0x01` (`0x4FA`, `3 B`) / `mask=0x04` (`0x49C`, `3 B`): `p[1]` 6-bit road slope (`raw - 32`, `0..=63`), `p[2]` active flag. `mask=0x02` (`11 B`): see §§5–6. `mask=0x08` (`3 B`) dropped by stock host. | **Verified on car** |
| **`0x0158`** | HS `0x420[6..=7]` | `8 B` (`0x1F`) | `p[1]` oil-level warn & `p[3]` over-rev warn (`EvtVehicleWarnings` `0x0022`), `p[4]` coolant quality factor (`0x03` healthy: NOT a warning), `p[5]` ambient QF, **`u16 LE p[6..=7]` hidden 10-bit `AIR_AMB_ACTL`** (live `517..=533`, raw-to-°C uncalibrated; VIP mask `0x1F` omits bit 5). | Observed on car (partial; `EvtVehicleWarnings`) |
| **`0x015B`** | HS `0x202` | `12 B` (`0x2F`) | `u16 LE p[1..=2]` PCM speed **`raw * 0.01 km/h`** (no `-100` offset); `u16 LE p[3..=4]` engine speed **`raw * 2.0 rpm`** (`0..=8190`, `8191=SNA`); `u16 LE p[5..=6]` 10-bit accel pedal (`0..=1023`); `p[7]` accel pedal QF (`3=valid`); `p[11]` speed QF (`3=valid`). *(Always emits mask `0x2F` = bits `0..=3` + bit `5`.)* | **Verified on car** (`EvtPowertrain`) |

---

## 5. i-ELOOP, DC-DC (`0x0153`), Fuel Economy, i-stop (SISS), i-DM & Battery Monitors

Wired live in `PROTOCOL_V1` via `EvtEnergyEconomy` (`0x001E`, opt-in `GUEST_CAP_EXTENDED_TELEMETRY`) for i-ELOOP / DC-DC / fuel pulses / i-stop, with i-DM and battery monitors fully documented below.

| MsgID | Source CAN | Len / Mask | Exact Wire Layout, Units & Semantics | Provenance |
|---|---|---:|---|---|
| **`0x0147`** | HS `0x4DB` | `4 B` (`0x07`) | `p[1]` `RgnPwr_Lvl_D_Actl` (`0..=10`, UI bars `0..=5`); `p[2]` `CpctCrg_Lvl_D_Actl` (`0..=6` cap bars); `p[3]` `CapToElc_B_Actl` (`0/1` capacitor powering cabin loads). *(HEV traction battery lives in `0x0146`, not `0x0147`.)* | **Verified on car** (`EvtEnergyEconomy`) |
| **`0x0149`** | HS `0x4DC` | `9 B` (`0x0F`) | 4× `u16 LE`: `p[1..=2]` `SvdFuelRate_D_Actl` (**`8 nL/s`** = `0.008 µL/s`, `0xFFFF=SNA`, live `32,500 = 0.936 L/h`); `p[3..=4]` `SvdFuelByIEL` (`/10` accum, `1.25 × RgnGrtPwr`); `p[5..=6]` `RgnGrtPwr_IEL` (**`1 W/LSB`**, live up to `2,827 W`); `p[7..=8]` `PwrCons_IEL` (**`1 W/LSB`**, live `114..=1,173 W`). | **Verified on car** (`EvtEnergyEconomy`) |
| **`0x0112`** | HS `0x08A`/`0x20A` | `2/6 B` | `mask=0x01` (`2 B`): `p[1]` regen state warning. `mask=0x02` (`6 B`, `0xDC11`): `p[1]` `RegenCtlStat` (`0`=off, `1`=standby/discharging, `2`=active regen), `p[2]` `CapaSOC` (**`1 %/LSB`**, live `34..=94%`), `p[3]` `RegenPw` bar (`0..=10`, NOT raw Watts), `p[4]` `DcdcWarningDisp` + `p[5]` trailing warning byte *(both always hardcoded `0x0000` in Gen-1 VIP firmware)*. | **Verified on car** (`EvtEnergyEconomy`) |
| **`0x0153`** | HS `0x20A` | `13 B` (`[0xFF, 0x0F]`) | **VIP-only i-ELOOP / DC-DC / EDLC controller (11 signals, `p[2..=12]`):** `p[2]` `DcdcForcedTermination`; **`p[3]` `DcdcCtlStrt`** (`1` iff `RPM > 0`, 100% live match); **`p[4]` `DirCnnctRlyCtl`** (bypass relay closed); `p[5]` `RstrtSwtchCtl`; **`p[6]` `DcdcOut_U_Rq`** (`100..=180`, `R²=0.977` vs `0x0123 C000` supply voltage); `p[7]` `CapaDchrg`; `p[8]` `CapaSenseCapacity`; `p[9]` `DcdcSocChrg_U_Rq`; `p[10]` `EDLCChrgCtl`; `p[11]` `RegenSave`; **`p[12]` `DcdcSocChrgOver_U_Rq`** (`{17, 31}`). | **Verified on car** (`EvtEnergyEconomy`) |
| **`0x0179`** | HS `0x4D9` | `3 B` (`0x01`) | `p[1]` `EnergyFlowState_Req` (`0=INITIAL, 1=READY, 2=REGEN, 3=NOGEN, 4=ASSIST, 5=ISTOP, 6=IDLE_COAST, 7=STOP_COAST, 8=IDLEGEN, 9..=14=RSV, 15=MALF`); `p[2]` `CAP_SocLevel` (`0=NA, 1..=6=bars, 7=RSV, 8=keep-prior`). | **Verified on car** (`EvtEnergyEconomy`) |
| **`0x0124`** | HS `0x4F3` | `16 B` (`[0xFF, 0x3F]`) | `u16 LE p[11..=12]` `CmltAvlFuelE_D_HEC` = **`0.01 L/100km per LSB`** (`0..=16100`; `0xFFFD` over-range; `0xFFFF` SNA; `0.1 US MPG = 999` if `x <= 235` else `(2_351_808 / x + 5) / 10`, i.e. divide by `10.0` for `US MPG` with `99.9` clamp). `p[7]` `AvgFuelEco_Rst_HEC`. | **Verified on car** (`EvtEnergyEconomy`) |
| **`0x0108`** | HS `0x130`/`0x436` | `8/9 B` | `mask=0x01` (`8 B`, SISS): `p[1]` `SISSStatus`, `p[2]` buzzer, `p[3]` green lamp, `p[4]` red lamp (`W=41`), `p[5]` `SISS_EngineState`, `p[6]` `Deny_DPF`, `p[7]` `Deny_Nrange`. `mask=0x02` (`9 B`): EATC HVAC group. | **Verified on car** (`EvtEnergyEconomy`) |
| **`0x0159`** | HS `0x130`+ | `15 B` (`[0xFF, 0x1F]`) | 12-PID SISS readiness: `p[4]` `Deny_Batt` (`!p[4]` = Battery ready), `p[6]` `Deny_AC` (`!p[6]` = A/C ready), `p[7]` `KeySta`, `p[8]` `DenyPwStr`, `p[9]` `DenyBrk`, **`p[10]` `PTiStp_Rdy`** (Engine ready), `p[11]` `Raw_EngineSpeedFaultbit`, **`u16 LE p[12..=13]` `Raw_EngineSpeed`**, **`p[14]` `iStpReady_Rq`** (master ready). | **Verified on car** (`EvtEnergyEconomy`) |
| **`0x0175`** | HS | `2/4/5 B` | `mask=0x01`: `p[1]` `IDM_SD_Evl_D_Num` (analysis code, NOT advice text). `mask=0x02` (`4 B`): `p[1]` `FuelPulse_for_DispCylState` (`0..=7`), `p[2]` `SISS_EngineState`, `p[3]` `CylState` (`0=NONE, 1=0_4, 2=2_4, 3=4_4`). | **Verified on car** (`EvtEnergyEconomy`) |
| **`0x011E`** (`mask=0x02`) | HS `0x4FA` | `11 B` (`0x02`) | `p[1]` intake temp; `p[2]` smooth lamp (`0..=2`); `p[3]` active/brisk lamp (`0..=1`); **`p[4]` i-DM advice enum** (`0=none, 1..=7` = `NoFrequentAccel`, `NoFrequentBrake`, `NoFrequentSteer`, `AccelSmoothly`, `DecelSmoothly`, `GentleSteering`, `OperateClutch`); **`p[5]` i-DM score** (`0..=50` = `0.0..=5.0`); `p[6]` oil life; `p[7..=8]` calc category/value; `p[9..=10]` oil level. | **Verified on car** |
| **`0x0174`** | HS | `13 B` (`0x01`) | i-DM drive breakdown: `p[1..=3]` accel/brake/steer evals (`0.1/LSB`), `p[4]` brisk count, **`p[5]` clutch pts `= (raw - 60) * 2`**, `p[6]` MT clutch eval, **`u16 LE p[7..=8]` brisk pts `= (raw - 850) * 2`**, **`u16 LE p[9..=10]` smooth pts `= (raw - 510) * 2`**, `p[11..=12]` smooth/clutch counts. | **Verified on car** |
| `0x0111` / `0x0143` / `0x015A` / `0x015C` | HS | `9/13/2-4/2 B` | `0x0111`: 8 B accel/brake/steer soft/swing & flap counts. `0x0143 p[11]`: average i-DM score (`0.1/LSB`, `0..=50`). `0x015A` (`mask=0x08 -> p[1]`) / `0x015C p[1]`: current / achieved i-DM stage (`0..=5`). | Observed on car |
| `0x0117` / `0x015D` / `0x015E` / `0x015F` / `0x016B` / `0x017B` | HS `0x4D0..=0x4D8` | `5..=14 B` | 12 V battery & VDT monitors: `0x015E` (`b0` = 4× `u16 LE` `IDMMntr_A..=D`, `b1` = 7 B `DR_StaticMon`), `0x015F` (`b0` = 4× `u16 LE` `IDMMntr_E..=H`, `b1` = 7 B `DR_StaticMon`), `0x017B` (12 B battery analysis group). | Observed on car (partial) |

**Fuel Economy & i-DM TX Commands:** `0x0131 [0xDD, 0x4F, 1]` followed `1,000 ms` later by momentary release `[0xDD, 0x4F, 0]` (Reset Avg Fuel), `0x012F` (`[0xDD, 0x76, 0x01, 0xDD, 0x80, 0..=2]` HEC customize or 3 B `[0xDD, 0x80, 0..=2]`, Sync Trip A & Avg Fuel), `0x012F` (`[0xDD, 0x76, 0x01, 0xDD, 0x7F, 0..=2]` or 3 B `[0xDD, 0x7F, 0..=2]`, i-DM Cluster LED Bar), `0x0131 [0xDD, 0x49, driver 0..=5, 0xFF, 0xFF, 0xFF]` (Driver ID reliable delivery), `0x0132 [0xFE, 0xAF, score 0..=50, 0xFF×5]` (Post i-DM score to HEC).

### 5.1 Empirical i-ELOOP Two-Stage Behavior & 12V Battery Telemetry

Live multi-drive vehicle captures show that i-ELOOP operates in two distinct electrical stages governed by 12V battery state of charge, with an important deceleration fuel cut-off (DFCO) reporting subtlety in Stage 1:

1. **Stage 1 (Direct-Connect Bypass Closed: `0x0153 DirCnnctRlyCtl = 1`, `DcdcSocChrgOver_U_Rq = 17` / low 12V SOC):**
   - The EDLC supercapacitor is physically bypassed; `0x0112 CapaSOC` rests around `35..=38%` (`1 LSB` = `1.72%` of the `[36..=94]` usable span, producing `36 <-> 37` parked/bypassed quantization flaps).
   - The alternator holds a steady `~14.2 to 14.5 V` (`DcdcOut_U_Rq = 158..=180`, `0x0123 0xC000 p[7]` measured `14.25 to 14.50 V`) across both cruise and deceleration, supplying cabin load (`0x0149 PwrCons_IEL`) plus steady constant-voltage 12V battery recharge.
   - **DFCO reporting pitfall (empirically verified on real drives):** during deceleration fuel cut-off (`0x0107 FuelPulse` flat), the ECU still reports `0x0149 RgnGrtPwr_IEL` (`~300 to 687 W`, roughly matching cabin load and sometimes `< PwrCons_IEL`) and illuminates `0x0147 RgnPwr_Lvl_D_Actl` regen bars, even though measured bus voltage (`14.29 V` cruise vs `14.28 V` decel) and 12V `BATT_SOC` charge rate (`0x015E w2`: median `14.6 s` cruise vs `15.7 s` decel per `+0.1%` SOC) do not increase during deceleration. In Stage 1, `RgnGrtPwr_IEL` reflects fuel-cut alternator generation at existing bus voltage, NOT active EDLC capture or boosted 12V surge charging.
2. **Stage 2 (Active EDLC Supercapacitor: `0x0153 DirCnnctRlyCtl = 0`, `DcdcSocChrgOver_U_Rq = 31`):**
   - Engages once 12V SOC recovers (`~65.5%+` observed); `DcdcOut_U_Rq` steps down (`~156..=158`) as the DC-DC converter regulates the 12V rail from the EDLC.
   - Deceleration captures true high-power bursts (`0x0149 RgnGrtPwr_IEL = 1,000 to 2,827 W`, `+750 to +2,400 W` above cabin load), visibly charging `0x0112 CapaSOC` (`40% -> 94%`), followed by `0x0147 CapToElc_B_Actl = 1` capacitor-supplied cabin load.
3. **12V Battery / IBS Signals Observed vs Verified Absent on Gen-1 VIP SPI:**
   - **Present:** `0x015E` (`mask=0x01`, `9 B`, `w2 = u16 LE p[5..=6]`) = `BATT_SOC` (`0.1%/LSB`, `0..=1000`, updating on every `0.1%` tick every `~3.8 to 18 s` while charging; paired with `0x0123 0xBF00 p[6]` at `0.5%/LSB`); `0x015E` (`mask=0x01`, `w1 = u16 LE p[3..=4]`) = monotonic cumulative Ah throughput (`~1 Ah/LSB`); `0x015F` (`mask=0x01`, `w1 = u16 LE p[3..=4]`) = rested open-circuit voltage OCV (`mV`); `0x015F` (`mask=0x01`, `w2 = u16 LE p[5..=6]`) = battery temperature candidate; `0x0123 0xC000 p[7]` = CMU supply voltage (`250 mV/LSB`) alongside calibrated ATOD ADC `battery_mv`.
   - **Verified absent on Gen-1 VIP SPI:** no fast instantaneous signed 12V battery current (`I_batt` in Amps) exists on any Gen-1 VIP SPI frame across the 31-drive live corpus (`0x015D`, `0x016B`, and `0x014E` remain constant; `0x017B` carries a `0/1` flag; `0x0117` reports ignition-off soak time).

---

## 6. Maintenance, Flexible Oil Life & Warning Bitmap (`0x011E`, `0x0121`, `0x0143`, `0x0157`, `0x0106`, `0x0131`, `0x0145`, `0x017E`)

Wired in `PROTOCOL_V1` via `EvtMaintenance` (`0x0021`), `EvtVehicleWarnings` (`0x0022`, opt-in `GUEST_CAP_EXTENDED_TELEMETRY`), and `CmdMaintenanceAction` (`0x0142`, parked IG-ON non-Reverse interlock).

### 6.1 Maintenance & Warning RX Frames

- **`0x011E` (`mask=0x02`, `11 B`):**
  - `p[6]` (`DR_Oil_deteriorate_Level`): **`oil_life_pct = 10 * (raw - 1)`** for `raw ∈ 1..=11` (`0%..=100%` in 10% steps); `raw == 0` or `raw ∈ 12..=15` (`0x0F` observed live on non-flexible trims) = **SNA**.
  - `p[9]` (`OilLevelStatusMonitor`): `0=NotReady`, `1=Measuring`, `2=Low`, `3..=6=OK (1/4–Full)`, `7=OverHigh(Gas)`, `8=OverHigh(Diesel)`, `9=ExtremeLow`, `10=ExtremeHigh`, `>10 -> 11` (GrayOut/SNA).
  - `p[10]` (`OilLevelSensWarn_B_Rq`): non-zero overrides `p[9]` to state `12` (`SystemMalfunction`, `W=92`).
- **`0x0121` (`1 B` mask, polled via `0x01D5 [0x21, 0x01]`):** Gen-1 VIP emits `2 B` per frame (`[0x01, fuel_type]` or `[0x02, ols_variant]` separately; a standard `PidMask1B` parser also tolerates a `3 B` `mask=0x03` frame). Bit 0 (`0xDC25`) = `FuelType_Delivery`; bit 1 (`0xCB14`) = `OLS_Monitor_Variants`.
- **`0x0157` (`16 B`, `mask=0x01`, `PID 0xDA0A`: PCM Warning Status 2, wired to `EvtVehicleWarnings` + `EvtMaintenance`):** `p[1]` MIL (`W=32`, `1|2`), `p[2]` Glowplug (`W=83`), `p[3]` BattCharging (`W=3`), `p[4]` FuelCap (`W=29`), `p[5]` OilPressure (`W=18`), `p[6]` FuelFilter (`W=75`), **`p[7]` `Oil_deteriorate_warning`** (Flexible oil due), **`p[8]` `OilDtrWrn_Init_B_Eco`** (Flexible oil reset ACK), `p[9]` DPF (`W=26,46`), `p[10]` Sediment (`W=74`), **`p[11]` `OilDtrWrn_Stat_B_Actl`** (Flexible mode active), `p[12]` OilLevel (`W=90,91`, `1|2`), `p[13]` ETC (`W=95`, `1|2`), `p[14]` AfterRunCool (`W=93`), `p[15]` ColdStartDisable (`W=94`, platform-specific: toggles benignly on healthy Gen-1 vehicles and intentionally omitted from `EvtVehicleWarnings`).
- **`0x0106` (`14 B`, `mask=0x01`, `PID 0xD916`: PCM Warning Status 1, wired to `EvtVehicleWarnings`):** `p[4]` GlobalConfg (`W=76`), `p[5]` OilPSol (`W=77,78`), `p[8]` BrakeSwFail (`W=49`), `p[10]` BmsWarn (`W=48`), `p[11]` `RegenBrkFailWarning` (`W=19`; also carried on `0x014E` `PID 0xDF14`). Non-warning status bytes (`p[1]`, `p[7]`, `p[12]`) are ignored.
- **`0x0143` (`13 B`, `mask=[0xFF, 0x0F]`, `PID 0xFE57`, wired to `EvtMaintenance` + `EvtVehicleWarnings`):** **`p[3]` (slot 1) `MntSwtch_B_Actl`** (HEC **fixed-schedule / Canada flexible-oil inhibit** flag — `1` inhibits flexible oil monitoring; **not** a live dash maintenance wrench telltale; exposed on `EvtMaintenance` via `MAINT_VALID_FIXED_SCHED_INHIBIT` / legacy `MAINT_VALID_MAINT_WRENCH`), `p[4]` Coolant temp (`W=6,24,82`: `1|2` = red overheat, `3` = blue cold-coolant indicator, exposed separately via `coolant_warn_raw`), `p[5]` Ambient freeze/ice (`W=27`), `p[6]` Low fuel (`W=28`), **`p[7]` (slot 5) `WshrLvl_Cnfg_B_Stat`** (`0`=unequipped, `1`=equipped; gates `0x0101 p[11]` washer-fluid low alert), `p[8]` TPMS (`W=23,43`, `1..=5`; HEV cluster TPMS: non-HEV vehicles emit TPMS alerts via `0x0120 p[2]`), `p[10]` AWD 4x4 (`W=25,45`), `p[11]` i-DM avg score.
- **`0x0167` (`2 B`, `mask=0x01|0x02|0x04`: Settled Ignition Timers, wired to Layer-1 warning allowable gate):** `p[0] & 0x01` fires one-shot 5 s after ignition enters `>= 4` (`p[1] ∈ {0,2,4,5,6}`); pairs with `0x0118[9]` (`5,000 ms` sustained fallback on mid-drive reboot), vehicle trim config (`0x0121`, `0x0123 BF01/BF05/BF10/C103`, `0x0143` slot 5), and per-warning live-CAN Set/Reset debounce timers (`5.0 s`/`1.0 s` charging, `300 ms`/`6.0 s` active bonnet, `1.0 s`/`1.0 s` default; `0 ms` immediate clear on ignition/trim loss) to suppress pre-5 s bulb-check, KOEO (`4`) engine-off false alarms (`MIL`, charging, oil pressure, fuel cap), and transient glitches across `EvtVehicleWarnings`, `EvtSafetyAndAdas`, and `EvtBodyLightingWipers`.

### 6.2 Maintenance TX Commands & Critical Safety Warnings

| Action | TX MsgID | Wire Payload (`len`) | Real ACK / Verification Path |
|---|---|---:|---|
| Poll EngineConf (`0x0121`) | `0x01D5` | `[0x21, 0x01]` (`2 B`) | RX `0x0121` |
| **Flexible Oil Mode / Reset** | **`0x0131`** | **`[0xDD, 0x4A, val]` (`3 B`)** | **`val=1` = Fixed (disables Flexible!), `val=2` = Flexible, `val=3` = Reset Oil Life! Follow with momentary release `[0xDD, 0x4A, 0x00]` after `2,000 ms` (`CLOCK_MONOTONIC`).** **NEVER send `0x01` to reset!** NOT echoed on RX `0x0131`; verify via `0x0157 p[8]` (`OilDtrWrn_Init_B_Eco`) & `p[11]` (`OilDtrWrn_Stat_B_Actl`) within `2,000 ms`. |
| Scheduled / Tire / Oil Due Flag | `0x0131` | `[0xDD, 0x52\|0x53\|0x54, 0\|1]` (`3 B`) | One-way cluster TX (NOT echoed on RX `0x0131`, and does NOT drive `0x0143 p[3]` `MntSwtch_B_Actl`, which is the fixed-schedule/Canada inhibit flag). |
| Set Maint Distance | `0x0145` | `[0xD9, 0x30, d0..=d3]` (`6 B`, `u32 LE` km) | Valid `0..=0x0001FFFF` (`0x0001FFFF` = inactive sentinel). |
| Set Maint Period | `0x0145` | `[0xD9, 0x31, period]` (`3 B`) | `0..=30` = literal days; `32..=66` = `ceil(days/30) + 30` months (up to `1,080 d`); `67` = inactive sentinel (`31` & `>67` invalid). |
| Warning Re-Emit Bitmap | **`0x017E`** | `16 B` (`4 × u32 LE`, MSB-first) | Packs 1-based `W ∈ 1..=113` (`W=105` aliases to `W=5`): `wire_byte = ((W-1)/32)*4 + (3 - (((W-1)%32)/8))`, `wire_bit = 7 - ((W-1)%8)` (so `W=1` is `p[3] bit 7`). Triggers `25` VIP dirty flags for `W=1..=104` with **0 CAN TX**. Always send full **16 B** (avoiding 4 B VIP over-read past legacy 12 B host frame). |

---

## 7. Global Car Configuration (`0x0123`, All 19 Sub-Blocks) & Cluster Capability Frames (`0x0124`, `0x0134`)

`0x0123` is pushed unsolicited by VIP after `0x0144 [0x01]` (`VBS_Ready`). `p[0..=1]` is a **`u16 LE` sub-opcode** spanning **exactly 19 valid blocks**; data begins at `p[2]`. As-built trim blocks (`0xBF01..=0xBF11`, `0xC103`, `0xC104`) (together with `0x0134` (`HUD_ACTIVE_B`, `HUD_TYPE`) and `0x0101 p[9]` (`auto_light_off`)) are exposed opt-in via `EvtVehicleCapabilities` (`0x0018`, `PROTOCOL_V1 §6.14`), excluding raw VIN blocks `0xC100..=0xC102`:

| Sub-Op (`u16 LE`) | Wire Len | Exact Layout (`p[2..]`) | Key Uses |
|---|---:|---|---|
| **`0xBF00`** | `7` | `p[2..=3]` `runningStatus_Diag` (`u16 LE`), **`p[4..=5]` `ig_OnTimer` (`u16 LE`, `1 s/LSB`, `0xFFFF = SNA`)**, `p[6]` `state_Of_Charge` | Periodic (`~1 Hz`) IG timer (`EvtVehicleClock` `0x0025`) & battery SoC |
| `0xBF01` | `4` | `p[2]` `Destination` (market), `p[3]` `DriveType` | Market / FWD-vs-AWD detection |
| `0xBF02` | `8` | `p[2]` `ABS_DSC_Types`, `p[3..=6]` `DSC_Config1` (`u32 LE`), `p[7]` `DSC_Config2` | Chassis / DSC trim |
| `0xBF03` | `6` | `p[2]` `LightTypes`, `p[3..=4]` `LightConfig` (`u16 LE`), `p[5]` `LiftGateTypes` | Lighting / liftgate equipment |
| `0xBF04` | `12` | `p[2]` `EPAS_Types`, `p[3..=6]` `EPAS_Config`, `p[7]` `PSM_Types`, `p[8..=11]` `PSM_Config` | Parking sensor (PSM) & EPAS trim |
| `0xBF05` | `9` | `p[2]` `PCS_MRCC_Types`, `p[3..=6]` `PCS_MRCC_Config1`, `p[7..=8]` `PCS_MRCC_Config2` | SBS / MRCC / FOW gating |
| `0xBF06` | `10` | `p[2]` `FSC_Types`, `p[3]` `RVM_Types`, `p[4..=7]` `RVM_Config`, `p[8]` `LKA_Types`, `p[9]` `TJA_Naming_Types` | LDW / LKA / HBC / TSR / RVM gating |
| `0xBF07` | `11` | `p[2..=5]` `ACU_Config`, `p[6]` `BSM_Types`, `p[7..=10]` `BSM_Config` | BSM trim gating (`2 = BSM`) |
| `0xBF08` | `7` | `p[2]` `HeaterTypes`, `p[3]` `PTC_HeaterTypes`, `p[4]` `AC_CompressorTypes`, `p[5..=6]` `EATC_Config` | HVAC equipment |
| `0xBF09` | `12` | `p[2]` `ASC_Types`, `p[3..=6]` `ASC_Config`, **`p[7]` `ICA_Types`** (`2` = Gen-1 IR-laser SCBS; `4`/`5` = Gen-2 camera SCBS gating `0x010C p[10]` overtemp corroboration), `p[8..=11]` `ICA_Config` | Active sound / ICA & SCBS trim gating |
| **`0xBF10`** | `14` | **`p[2]` `REGEN_Types`** (`2` = i-ELOOP; `0` = none), `p[3..=6]` `REGEN_Config`, **`p[7]` `AMP_Types`** (`2` = Bose), `p[8..=11]` `AMP_Config`, `p[12]` `RoofType`, **`p[13]` `BISG_Types`** (mild hybrid) | **Authoritative i-ELOOP, Bose & BISG as-built** |
| **`0xBF11`** | `16` (`0x01`) / `12` (`0x11`) | Multiplexed by `p[2]`: **`0x01`** (`16 B`): `p[4]` `cmu_Types`, `p[5]` `topView`, **`p[6]` `rearWideView` / `PSM_UN_R158`** (74.00.333A), `p[7]` `destination_1`, `p[8]` `HD_Radio_Traffic`, **`p[12]` `driverIdentification`** (HMI UI gate only), `p[13..=14]` `st/endDis_IDM`, `p[15]` `Car_Play`; **`0x11`** (`12 B`): `p[4]` `Android_Auto`, `p[6]` `Mic_Type`, `p[7]` `hiCamera`, `p[8]` `DSP_mic`, `p[9]` `vehiclePic`, `p[11]` `Siri` | Factory CMU, CarPlay/AA, camera, mic & DriverID UI config |
| **`0xC000`** | `8` | **`p[2..=5]` `globalRealTime` (`u32 LE`, `0.1 s/LSB` deciseconds, `0xFFFFFFFF = SNA`, `~1 Hz`)**, **`p[6]` `pwMdeExtern_D_Actl`**, **`p[7]` `mecu_supply_voltage` (`* 250 mV`)** | Continuous offline clock anchor (`EvtVehicleClock` `0x0025`) & CAN supply rail (`EvtPowertrain`) |
| **`0xC001`** | `7` | **`p[2..=5]` `total_Distance` (`u32 LE`, km)**, **`p[6]` `out_car_temperature` (`raw - 40 °C`)** | Odometer & outside ambient temperature |
| `0xC100..=0xC102` | `8` | `p[2..=7]` = 6 ASCII bytes each → 17-char VIN (e.g. synthetic `JM1XX000000000000`; **redact before sharing logs!**) | Vehicle identification |
| **`0xC103`** | `9` | `p[2]` `Brand`, `p[3..=4]` `VehicleType` (`u16 LE`), `p[5]` `EngineFuelCap`, `p[6]` `BodyStyle`, **`p[7]` `GearboxType`**, **`p[8]` `SteeringWheelLocation`** (`0x01 = LHD`) | Model, fuel cap, MT/AT & LHD/RHD detection |
| `0xC104` | `4` | `p[2..=3]` `TireCircumference` (`u16 LE`, mm) | Tire metadata |

### 7.1 Companion Cluster & HUD Capability Frames (`0x0124`, `0x0134`)

- **`0x0124` (`16 B`, 2-byte continuation mask `[0xFF, 0x3F]`):** `p[2]` Language (`DD 4B`), `p[3]` `DistncUnitCnfg_D_Init` (`0..=2`), `p[4]` `DistncUnitCnfg_Inh_B_Actl` (`0..=1`), `p[5]` `TempUnitCnfg_D_Init` (`0..=2`), `p[6]` `TempUnitCnfg_Inh_B_Actl` (`0..=1`), `p[7]` `AvgFuelEco_Rst_HEC`, **`p[8]` `HUD_Tilt_Level` (`DD 5C`)**, **`p[9]` `HUD_Equip_B_Status` (`!=0` = ADD HUD equipped)**, `p[10]` `HUD_Cnt`, **`u16 LE p[11..=12]` `CmltAvlFuelE` (`0.01 L/100km`)**, `p[13]` `DESTINATION_CANADA`, **`p[14]` `HUD_VERSION_D_STATUS`** (selects HUD Lane Table A vs B), **`p[15]` `HUD_Rotation` (`D9 1C`)**.
- **`0x0134` (`14 B`, 2-byte continuation mask `[0xFF, 0x1F]`, 12 slots):** `p[2..=9]` multi-display LDW/MRCC/FOW/DRS init & inhibit flags (`0xDD6E..=0xDD75`), **`p[10]` `HUD_ACTIVE_B`** (`0/1` combiner up), **`p[11]` `MULTIDISPLD_HUD_TYPE`** (`0`=Mono C-HUD, `1`=Color C-HUD, `2`=WHUD windshield projection), **`p[12]` `MULTIDISPLD_IELOOPCHARGEWG`**, **`p[13]` `AVGFUELUNITCNFG_D_INIT`** (cluster fuel economy unit).

---

## 8. Vehicle Settings Customization Map (All 12 ECU Groups & Wire Traps)

### 8.1 Wire Formats & Dynamic Availability Rule

- **ECU Set (`0x0125/27/29/2B/2D/2F/35/3C/71`):** `6 B` `[grp_hi, grp_lo, 0x01, item_hi, item_lo, val]`.
- **ECU Reset:** `4 B` `[grp_hi, grp_lo, 0x02, mask_u8]` (`0x0129` RBCM uses `5 B` `u16 LE` mask; `0x012F` HEC uses `7 B` `u32 LE` mask).
- **CMUControl / Units / HUD (`0x0131`, `0x0132`, `0x0133`):** `3 B` `[pid_hi, pid_lo, val]`.
- **Global Factory Reset (`0x0170`):** `2 B` `[0xFE, 0x80]` (keep strictly out of default `PROTOCOL_V1`).
- **Dynamic Availability Predicate:** For standard RBCM, SSU, and non-ADAS/non-HUD HEC/PSM items (`Seatbelt`, `Light-On`, `Turn Vol`, `AFS`, `Speed Alarm`, `BSM System`, `DAA`), an item is supported by the vehicle when its live RX status byte satisfies **`val ∈ 1..=254`** (`0x00` = unequipped/uninitialized, `0xFF` = SNA/unsupported). Factory firmware gates ADAS, `FSC1`, `FSC2` (`0x0127`/`0x013F` via `0xBF06 p[2]` `FSC_Types`), `CCM`, `BSM` (`BSM Vol`/Indicator), `LDW`/`TSR`, `PSM` Sonar, `HUD`/`HUD GSI`, and `Unit` items via `0x0123` GCC trim blocks and `0x0124 p[9]` (`HUD_Equip`) (note: `mzdd` also applies a live `1..=254` heuristic on `0x013F p[1]` for `HighBeamControl` when `0xBF06` is absent). All write commands require `IG_ON`, non-Reverse, and parked safety interlocks.

### 8.2 Master 12-Group Table

| # | ECU Group | TX MsgID / Grp | RX Status (`len`) | RX Resp | Items (`wire_byte: Item PID`; Wire Values & Traps) |
|---:|---|---|---|---|---|
| 1 | **RBCM** (Locks, Lights, Wipers) | `0x0129` `DD 11` | **`0x013A`** (`15 B`, **`p[1..=14]`**) | `0x012A` | `p[1]` `DD 12` AutoLock AT5 (`1..=5`); **`p[2]` `DD 13` IntLight Close (NON-MONOTONIC: `1=15s, 2=7.5s, 3=30s, 4=60s`)**; **`p[3]` `DD 14` IntLight Open (NON-MONOTONIC: `1=30m, 2=60m, 3=10m`)**; `p[4]` `DD 15` Headlight Off (`1=Off, 2..=5=30..=120s`); `p[5]` `DD 16` 3-Flash (`1=Off, 2=On`); `p[6]` `DD 17` Rain Wiper (`1=Off, 2=On`); `p[7]` `DD 18` AutoLight Sens (`1=Dark..=5=Light`); `p[8]` `DD 19` DRL (`1=Off, 2=On`); `p[9]` `DD 1A` AutoLock MT (`1..=3`); `p[10]` alt sens RO; `p[11]` `DA 22` Coming Home (`1..=5`); `p[12]` `DA 23` Leaving Home (`1=Off, 2=On`); **`p[13]` `DA 24` AutoLock AT6 (SPARSE: `1..=5, 10=0x0A`)**; `p[14]` `D9 21` Ambient Illum (`1..=4`). |
| 2 | **SSU** (Keyless) | `0x0135` `DD 83` | `0x013B` (`5 B`, `p[1..=4]`) | `0x0136` | `p[1]` `DD 84` Walk-Away Lock (`1=Off, 2=On`); `p[2]` `DD 85` Auto-Relock (`1=30s, 2=60s, 3=90s`); `p[3]` `DD 86` Unlock Mode (`1=All, 2=Driver Once`); `p[4]` `DD 87` Keyless Beep Vol (`1=Off..=4=High`). |
| 3 | **HEC** (Cluster Chimes, AFS, Alarm, BSM) | `0x012F` `DD 76` | `0x0139` (`16 B`, `p[2..=15]`) & `0x016E` (`7 B`, `p[1..=6]`) | `0x0130` | `0x0139`: `p[2]` `DD 77` Seatbelt Vol (`1..=2`), `p[3]` `DD 78` Light-On Vol (`1..=3`), `p[4]` `DD 79` LDW Sound (`1=Beep, 2=Rumble, 3=Vib`), `p[5]` `DD 7A` Turn Vol (`1=Low, 2=High`), `p[6]` `DD 7B` SBS Vol, `p[7]` `DD 7C` RVM Vol, `p[8]` `DD 7D` LDW Vol, `p[9]` `DD 7E` BSM Vol, `p[10]` `DD 7F` i-DM Ambient LED Bar (`Ind_Clr_OnOff`), `p[11]` `DD 80` Trip A Fuel Sync, `p[13]` `DD 82` i-DM Max Stage, **`p[14]` `DF 51` AFS (`1=Off, 2=On`)**, **`p[15]` `D9 17` Speed Alarm (`1=Off`, `0` invalid, `wire=(S/5)+1` for `S=20..=250`, min On `5`/`7`)**.<br>`0x016E`: **`p[1]` `D9 06` TSR Speed Limit Display (INVERTED: `1=On, 2=Off`!)**, `p[2..=3]` `D9 07..=08` TSR Caution/Threshold, `p[4]` `DA 01` Nav Guidance Timing, `p[5]` `DA 04` HUD GSI, **`p[6]` `D9 36` BSM System On/Off (`1=Off, 2=On`)**. *(TX-only: `D9 8F` Turn Nav, `D9 18` CHUD Nav `1..=4`.)* |
| 4 | **FSC1** (LDW/LKA/AEB) | `0x0125` `DD 01` | **`0x013E`** (`9 B`, `p[1..=8]`) | `0x0126` | `p[1]` `DD 02` LDW Timing, `p[2]` `DD 03` LDW Cancel (`1, 3, 4`), `p[3]` `DD 04` LDW Vib, **REORDERED `p[4..=6]`:** **`p[4]` `DA 1C` LKA Buzzer/Timing**, **`p[5]` `DA 1D` LKA Intervention Mode (`2=Off, 3=On`)**, **`p[6]` `DA 21` LKA Alert**, `p[7]` `DA 26` AEB On/Off, `p[8]` `DA 27` AEB Distance. |
| 5 | **FSC2** (HBC) | `0x0127` `DD 0A` | `0x013F` (`3 B`, `p[1..=2]`) | `0x0128` | `p[1]` `DD 0B` High Beam Control (`1=Off, 2=On`); `p[2]` `DD 0C` HBC Sensitivity. |
| 6 | **CCM** (Radar) | `0x012D` `DD 30` | `0x0142` (`6 B`, `p[1..=5]`) | `0x012E` | `p[1]` `DD 31` SBS On/Off, `p[2]` `DD 32` SBS Dist, `p[3]` `DD 33` FOW/DRSS On/Off, `p[4]` `DD 34` FOW/DRSS Dist, `p[5]` `DD 9A` MRCC Dist. |
| 7 | **BSM** | `0x012B` `DD 26` | `0x0137` (`4 B`, `p[1..=3]`) | `0x012C` | `p[1]` `DD 27` Indicator Brightness, `p[2]` `DD 28` Warning Area, `p[3]` `DD 29` Pattern. |
| 8 | **PSM / DAA** | `0x0171` `FE 81` | `0x0141` (`4 B`, `p[1..=3]`) | `0x0140` | `p[1]` `FE 82` Front Sonar Vol, `p[2]` `FE 83` Rear Sonar Vol, `p[3]` `DA 25` Driver Attention Alert (`1=Off, 2=On`). *(Non-TVM Parking Sensor Indication is local CMU NVRAM, not CAN `0x0171`.)* |
| 9 | **CamView** (360°) | `0x013C` `D9 3C` | `0x0148` (`5 B`, `p[1..=4]`) | `0x0148` | `p[1]` `D9 3D` Parking Sensor Ind, `p[2]` `D9 3E` IG-ON Auto View, `p[3]` `D9 3F` Guide Lines, `p[4]` `D9 40` Front View. (`0x013D [D9 39 val]` switches view.) |
| 10 | **CMUControl** (Units / SCBS) | `0x0131` / `0x0132` | `0x0124` / `0x0131` | `0x0131` (`0xDD59` only) | `0x0131`: `DD 4B` Language, `DD 4C` Distance (`1=km, 2=mi`), `DD 4E` Temp (`1=°C, 2=°F`), `DD 51` SCBS (`0=Off, 1=On`), `DD 59` HFL (`0=Off, 1=On`). |
| 11 | **HUD / ADD** | **`0x0133`** (`3 B`) | `0x0124` / `0x0134` + **1 B raw** `0x0115`/`0x0161`/`0x0177`/`0x0178` | *(readbacks)* | **`DD 5C` Height (`wire = 14 - h`, `h ∈ -13..=+13`, `0x0115`/`0x0124 p[8]`)**; `DD 5D` Active (`0=Off, 1=On`); **`DD 5E` Calibration (`wire = c + 2`, `c ∈ -2..=+2`, `0x0177`)**; **`DD 5F` Auto Brightness (`0=Auto, 1=Manual`, `0x0178`)**; **`DD 60` Manual Brightness (`wire = b + 20`, `b ∈ -20..=+20`, `0x0161`)**; **`D9 1C` WHUD Rotation (`wire = t + 3`, `t ∈ -3..=+3`, `0x0124 p[15]`, gated on `hud_type == 2`)**. |
| 12 | **Global Reset & Beep** | `0x0170` / `0x0188` | - | - | `0x0170 [0xFE, 0x80]` Global Factory Reset; `0x0188 [0xA0, 0x27, int, dec, cyc, on, off]` hardware chime. |

---

## 9. Active Driving Display (Windshield ADD HUD) Turn-by-Turn (`0x0145`, `0x0156`, `0x0132`)

### 9.1 All 6 HUD / Navigation TX Frames

| TX MsgID | Len | PID | Exact Wire Layout & Semantics |
|---|---:|---|---|
| **`0x0145`** | `10` | `0xDE 0x5E` | `[0xDE, 0x5E, dirIcon (0..=60), dist_x10_lo, dist_x10_hi, dist_unit, spd_lo, spd_hi, spd_unit, syncBit (0..=7)]`. Distance is `u16 LE` fixed-point `× 10` (`dist_unit`: `0=None, 1=m, 2=mi, 3=km, 4=yd, 5=ft`). **`spd_unit` is remapped: `0=None, 1=MPH, 2=km/h, 3=Unused`!** No bar-graph byte; ADD renders countdown bars locally. |
| **`0x0145`** | `14` | `0xDE 0x5F` | `[0xDE, 0x5F, page_info, syncBit (0..=7), 5 × u16 LE UCS-2 chars]`. `page_info = ((total_chars & 0x1F) << 3) | (page_num & 0x07)` (`page_num = 1..=N`, `total_chars <= 21`, max 5 pages, trailing slots `0x0000`). Empty/Clear forces `total_chars = 1`, `page_num = 1` (`page_info = 0x09`) with NUL `0x0000`. |
| **`0x0156`** | `10` | `0xFE 0x62` | `[0xFE, 0x62, lane[0..8]]`: 8 left-to-right lane codes (`0x00 = hide`). Delta-only emission. `HUD_VERSION_D_STATUS` (`0x0124 p[14]`) selects Table A (`0..=35` when `0`) vs Table B (`0..=62` when `!= 0`). |
| **`0x0156`** | `6` | `0xDF 0x19` | `[0xDF, 0x19, iso_country (0..=249), map_avail (0/1), built_up (0/1), road_class (0x00..=0x0F, 0x1F=unk)]`: TSR map context (`236=USA, 40=CAN, 14=AUS, 235=GBR, 83=DEU, 112=JPN`). |
| **`0x0132`** | `3` | `0xDD 0x57` | `[0xDD, 0x57, compass_16d]`: 16 directions clockwise from True North in `22.5°` bins (`0x00=N ..= 0x0F=NNW`; `0x10 = invalid/hide`), refreshed at `0.5 Hz` (`2,000 ms`). |
| **`0x0132`** | `3` | `0xDD 0x58` | `[0xDD, 0x58, navi_state]`: `0x00=None, 0x01=NNG Active, 0x02=JP Active`. Emit `0x01` on HUD activation so ADD gates TBT rendering on. |

### 9.2 Emission Order, `syncBit` State Machine & Exact Clear Sequence

1. **Order:** (1) `0x0145 0xDE5E` → (2) `0x0145 0xDE5F` (`1..=5` pages with identical `syncBit`) → (3) `0x0156 0xFE62` (only when lane array changed). Event-driven; no periodic keepalive timer is required.
2. **`syncBit`:** Rolls `1..=7` (`7 -> 1`) whenever street text changes (or icon changes while street text is empty); holds constant across pure distance countdown ticks; **`0` exclusively on Clear**.
3. **Clear sequence:**
   - `0x0145 (10 B)`: `DE 5E 00 00 00 00 00 00 00 00`
   - `0x0145 (14 B)`: `DE 5F 09 00 00 00 00 00 00 00 00 00 00 00`
   - `0x0156 (10 B)`: `FE 62 00 00 00 00 00 00 00 00` (if lanes were non-zero)

### 9.3 Maneuver Codes (`0..=60`) & 30-Range UCS-2 Allowlist

- **Non-roundabout maneuvers (`0..=36`; `28` and `29` unused):** `0` Clear, `1` Straight, `2` Turn Left, `3` Turn Right, `4` Slight Left, `5` Slight Right, `6` Enter Motorway, `7` Exit Motorway Right, `8` Destination, `9` Sharp Right, `10` U-Turn Right, `11` Sharp Left, `12` Waypoint, `13` U-Turn Left, `14` Fork Right, `15` Fork Left, `16` Merge Left, `17` Merge Right, `18` Board Ferry, `19` Leave Ferry, `20` Turn Right onto Main, `21` Turn Left onto Main, `22` Dual-Carriageway U-Turn Left, `23` Dual-Carriageway U-Turn Right, `24` Enter Expressway, `25` Leave Expressway, `26` Board Car Train, `27` Leave Car Train, `30` Exit Motorway Left, `31` T-Junction Left, `32` T-Junction Right, `33` Dest Left, `34` Dest Right, `35` Waypoint Left, `36` Waypoint Right.
- **Roundabout exit sectors (`37..=48` RHT CCW, `49..=60` LHT CW): 12 × 30° clock-face exit angles (NOT sequential exit numbers!):** Entry is always 6:00 (180°): `6:00` U-turn `37`/`49`, `5:00` `38`/`60`, `4:00` `39`/`59`, `3:00` right `40`/`58`, `2:00` `41`/`57`, `1:00` `42`/`56`, `12:00` straight `43`/`55`, `11:00` `44`/`54`, `10:00` `45`/`53`, `9:00` left `46`/`52`, `8:00` `47`/`51`, `7:00` `48`/`50`.
- **30-Range UCS-2 BMP Allowlist (transliterate or strip any outside code point / non-BMP surrogate before TX):**
  `0020..=007E`, `00A0..=00FF`, `0100..=017F`, `0180..=024F`, `02C6..=02C7`, `02D8..=02D9`, `02DB..=02DD`, `0384..=0386`, `0388..=038A`, `038C`, `038E..=03A1`, `03A3..=03CE`, `0401..=040C`, `040E..=044F`, `0451..=045C`, `045E..=045F`, `0490..=0491`, `04D8`, `2013..=2015`, `2018..=201A`, `201C..=201E`, `2020..=2022`, `2026`, `2030`, `2039..=203A`, `20AC`, `20B1`, `2116`, `2122`, `FEFF`.

---

## 10. Body, Cabin, Keyless Identity, Safety & ADAS

`0x0123`/`0x0134`/`0x0101` (`EvtVehicleCapabilities` `0x0018`), `0x0105`/`0x0176` (`EvtKeylessAndDriver` `0x0019`), `0x0122`/`0x0101`/`0x0120`/`0x0162` (`EvtBodyLightingWipers` `0x001A`), `0x010D`/`0x0110`/`0x0120`/`0x0104`/`0x010C`/`0x010E`/`0x0151` (`EvtSafetyAndAdas` `0x001B`), `0x0114`/`0x0102` (`EvtParkingSensors` `0x001C`), `0x0116`/`0x0169` (`EvtVehicleDynamics` `0x001D`, `<= 20 Hz`), `0x0124`/`0x0134`/`0x014F` (`EvtHudStatus` `0x0020`), and `0x0157`/`0x0106`/`0x0143`/`0x0102`/`0x0158` (`EvtVehicleWarnings` `0x0022`) are actively decoded by `mzdd` into `PROTOCOL_V1 §§6.13–6.15` behind `GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`). Remaining wire-decoded frames below (`0x010B` SCBS NIR laser, `0x0136` DSM) are documented and ready for future additive `PROTOCOL_V1` promotion.

| MsgID | Len / Mask | Exact Decoded Signals & Notes | Provenance |
|---|---:|---|---|
| **`0x0122`** | `6 B` (`0x01`) | **4 Cabin Doors Ajar:** `p[1]` Rear-Right, `p[2]` Rear-Left, **`p[3]` Front Passenger** (toggled live), `p[4]` Front Driver (`0=closed, 1=open`); `p[5]` Rear Fog indicator. *(Negative finding: Gen-1 VIP does NOT expose trunk/liftgate or hood ajar.)* | Observed on car (`p[3]` verified) |
| **`0x0101`** | `15 B` (`0x0F`, bulk `p[1..=14]`) | `p[1]` Right turn, `p[2]` Left turn, `p[3]` ESS, `p[4]` High beam, `p[5]` Headlight mode (`0/2/3`), `p[6]` Front fog, `p[7]` Rear fog, `p[8]` TNS/park lamps, `p[9]` Auto-light equipped, `p[10]` RLS headlight req, `p[11]` Washer fluid (`0..=3`), `p[12]` Front wiper, `p[13]` RLS wiper req, `p[14]` Brake fluid (`0..=3`). | Observed on car (lights/wipers/turns verified) |
| **`0x010D`** | `11 B` (`0x01`) | **RCM Safety:** `p[1]` `Fuel_Cutof_Rq` (**`0x0A` = crash accident trigger**, `6` normal), `p[2]` fuel cutoff state, `p[3..=4]` front/rear airbag deploy, `p[5]` RIL (`0..=3`), `p[6]` airbag warn, `p[7]` PAD, `p[8]` OCS, **`p[9]` Driver seatbelt buckle** (toggled live), `p[10]` Passenger seatbelt buckle. | Observed on car (`p[7..=9]` verified) |
| **`0x0110`** | `14 B` (`0x01`) | **BSM / RCTA:** `p[1]` BSM buzzer, `p[2]` BSM off, `p[3]` Right alert, **`p[4]` Left alert** (toggled live), `p[5]` BSM status (`0..=3`), `p[6..=11]` RCTA R/L status, indicators, buzzer & off, `p[12]` RCTA status (`0..=3`), `p[13]` BSM ext status. (`0x011F` `4/9 B` = legacy RVM.) | Observed on car (`p[4,5,12]` verified) |
| **`0x0114`** | `11 B` (`0x01`) | **6-Zone Ultrasonic PSM Sonar:** `p[1]` active, `p[2]` error, `p[3..=8]` `[front_c, front_r, front_l, rear_c, rear_r, rear_l]` (`0..=7` per zone; normalized to `[front_l, front_c, front_r, rear_l, rear_c, rear_r]` in `EvtParkingSensors` `0x001C`), `p[9]` sys variation (`0..=3`), `p[10]` popup req. | Observed on car (partial; `EvtParkingSensors`) |
| **`0x0120`** | `7 B` (`0x01`) | **Indirect TPMS, Hazard & Stop Lamp:** `p[1]` TPMS buzzer, `p[2]` TPMS display, `p[3]` TPMS lamp (`0..=3`), `p[4]` reset ack, `p[5]` Hazard lights, `p[6]` Brake stop lamp ON. *(Negative finding: Gen-1 uses indirect ABS TPMS; **zero per-wheel PSI bytes** exist.)* | Observed on car (partial) |
| **`0x010B`** | `11 B` (`0x01`, CAN `0x21D`) | **SCBS Windshield NIR Laser:** `p[1..=3]` L/C/R object range (**`0.25 m/LSB`**, `0..=62` → `0..=15.5 m`, **`63 = no target`**), `p[4..=6]` return amplitude (`0` when no target), `p[7..=9]` relative closing rate (**`20 = 0 m/s`**, `<20` closing, **`31 = SNA`**), `p[10]` EBA engine-brake req. | **Verified on car** |
| **`0x010C` / `0x010E` / `0x010F` / `0x0151`** | `12/15/16/9 B` | ADAS: `0x010C` SCBS service/blockage/unavail/EBA/camera overtemp (`p[10]` toggles benignly at `~5 Hz` on healthy Gen-1 IR-laser SCBS `ICA_Types == 2` trims; `mzdd` requires factory corroboration `LDW == 3`, `HBC == 3`, or `0x0118 p[6] && 0x0123 0xBF09 p[7] ∈ {4, 5}`) & status (`p[11]`); `0x010E` ACC/LDW/HBC lamps, leading vehicle (`p[7]`), DRSS distance (`p[11]`), SBS/PCS faults; `0x010F` MRCC/CCM control; `0x0151` DRSS fail (`p[2]`), FSC status (`p[4]`), radar blocked (`p[5]`), TJA (`p[8]`). | Observed on car (partial) |
| `0x0102` / `0x0104` / `0x014F` / `0x0150` / `0x0162` | `10/14/3/8/9 B` | `0x0102` EPB/active bonnet/EVP/run-flat (`p[1..=6]` in `EvtVehicleWarnings` `0x0022`) & 360 view (`p[7]`/`p[9]` in `EvtParkingSensors`); `0x0104` ABS/DSC/TCS active & lamps (**no TPMS**); `0x014F` (CAN `0x35F`) TSR `p[1]=Mode, p[2]=Status` (`EvtHudStatus` `0x0020`); `0x0150` brake status & stop-lamp counter (`p[7]`); `0x0162` FBCM rear wiper (`p[1]`), oil pressure warn (`p[7]`), headlight warn (`p[8]`). | `0x0102`/`0x0104`/`0x0150`/`0x0162`: Observed on car (partial); `0x014F`: Decoded statically |
| **`0x0105` / `0x0176` / `0x0136` / `0x0163`** | `14/2/7 or 10/10 B` | **Keyless & Driver Identity (CAN `0x274`):**<br>• **`0x0176` (`2 B` `[0x01, (0x274[4]>>1)&7]`):** `Eng_StartKey` (`0=Unknown, 1..=5=Driver 1..=5, >5->0`), fired one-shot per `IGN_ON`/`CRANK` once `0x0144` is received (zero VIP `BF11` gate; `0` hits in baseline corpus).<br>• **`0x0105` (`14 B`, `mask=0x01`):** `p[4]` Key Green (live), `p[5]` Key Red, `p[6]` ESCL (live), `p[8]` Power Not Off, `p[9]` Key Battery Low, `p[10]` Key Not Found, **`p[11]` `TransmitterNo`** (`CAN 0x274[4][0]:[5][7:6]`; distinct bitfield from `0x0176`, unused by stock DriverID, always `0` in corpus), `p[12]` Door Lock State.<br>• **`0x0136` (`10 B`: `1 B` mask `0x02` + `9 B` DSM struct `p[1..=9]`, `PID 0xD91B`; `7 B` on `mask=0x01`):** DSM seat/key memory recall (HUD height/intensity/auto/brightness/rotation, 3-flash, Nav timing, TA, GSI).<br>• **`0x0163` (`10 B`, VIP-only):** `[0x01, 0x00, (0x274[3]>>5)&7, 0..]` (semantics unidentified; `0` hits). *(Note: `0x0164` is Drive Recorder low-voltage, NOT driver ID.)* | `0x0105`: Observed; `0x0176`/`0x0136`/`0x0163`: Decoded statically |

---

## 11. Private MS-CAN Audio, Bose DSP, VolMgr & Radio / RDS / HD / XM / DAB (`0x0180..=0x01E5`, `0x0240..=0x0245`)

### 11.1 Audio Routing, Volume, Bose DSP & Hardware Beep

Audio routing, volume (`0..=63` on **both** Bose and Standard Gen-1 TAU; TLV320 `PCM Playback Volume` stays at unity `127` on both trims while hardware attenuation lives strictly in the TAU), mute, and split-channel NAVI ducking are wire-identical between Bose and Non-Bose trims. Bose sets `0x019C` PID slot 2 (`p[4]` on full mask) `= 1` and exposes Centerpoint/AudioPilot instead of Non-Bose ALC. No Mid EQ band exists on Gen-1 TAU/Bose. **Mute authority (`#52`):** Drive UI/music mute strictly from `0x01AA` (`EntertainmentMuteStatus`) and `0x0242` (`LastModeStatus` byte 0), **never** from `0x019B` `sw_mute` (which flashes transiently during engine cranking and focus transitions).

| MsgID | Dir | Len | Exact Wire Layout & Gotchas | Provenance |
|---|---|---:|---|---|
| **`0x01B4`** | Tx | `4` | `[0xA0, 0x68, on_src, off_src]`: TAU input mux source select (e.g. `0x10 = CMUMEDIA`, `0x03 = FM`, `0x13 = BTHF`, `0x18 = RINGTONEVOL`). Bracket non-Navi switches with `50 ms` EventMute settle to eliminate pop. | **Verified on car** |
| **`0x0187`** | Tx | `3/4` | • **Mute/Unmute (`4 B`):** `[0xA0, 0x24, action (1=Unmute, 2=Mute), type (1=Soft, 2=Event)]`.<br>• **Volume (`3 B`):** `[0xA0, 0x25, vol (0..=63)]`.<br>• **NAVI Split-Channel Interrupt (`4 B`, exclusively source `0x14`):** `[0xA0, 0x4D, mode, 0x01]` (`0x01=Off`, **`0x02=InterruptOn`** [locks knob to Nav + Bose Ch-1 duck], `0x03=DuckingOff` [note `0x03` drops Nav latch on knob turn on Bose]). | **Verified on car** |
| **`0x0188`** | Tx | `7` | **`[0xA0, 0x27, tone_int, tone_dec, cycle, on_time, off_time]`**: Hardware TAU chime/beep synthesizer (independent of ALSA PCM). | Decoded statically |
| **`0x0189`** | Tx | `3` | `[0xA0, pid, val]` EQ / DSP: `0x2C` Bass (`i8 -6..=+6`), `0x2E` Treble (`i8 -6..=+6`), `0x30` Fader (`i8 -8..=+8`), `0x32` Balance (`i8 -8..=+8`), `0x34` Non-Bose ALC (`0..=7`), **`0x36` ACU Factory Reset (`0x00`)**, **`0x83` Bose Centerpoint & `0x84` Bose AudioPilot (CRITICAL TX/RX POLARITY INVERSION: TX `0x01=OFF, 0x02=ON` vs RX `0x019C` `0x00=OFF, 0x01=ON`!)**. | **Verified on car** |
| **`0x019B`** | Rx | `4..=14` | `AMP_Status #2`: `slot 0..=2` (`p[2..=4]`) Event/Soft/SysMute (`0/1`), **`slot 3..=9` (`p[5..=11]`) active-group booleans (`0/1`, NOT volumes!)** `[TA, AUX, BTHF, RingTone, NAVI, TV, DVD]`. Standard 12-PID layout (2 B mask `[0xFF, 0x1F]`, `14 B`): `slot 10` (`p[12]`) `DABTA_VOL`, **`slot 11` (`p[13]`) single shared active volume (`0..=63`)**. Pre-v70 11-PID VIP firmware (`13 B`, mask `[0xFF, 0x0F]`, omitting `DABTA_VOL`): **`slot 10` (`p[12]`) carries the shared active volume (`0..=63`)**: auto-detected by `mzdd` whenever all ten flag bytes are valid `0/1` and permanently locked out the instant slot `11` is ever observed. | **Verified on car** |
| **`0x019C`** | Rx | `2..=10` | `AMP_Status #1` (2 B mask `[0xFF, 0x01]`, **8 PID slots `0..=7`, full-mask `p[2..=9]`**): `slot 0` (`p[2]`) AudioPilot (`0/1`), `slot 1` (`p[3]`) Centerpoint (`0/1`), **`slot 2` (`p[4]`) Bose amp (`0=Std, 1=Bose`)**, `slot 3` (`p[5]`) Bass (`i8`), `slot 4` (`p[6]`) Treble (`i8`), `slot 5` (`p[7]`) Balance (`i8`), `slot 6` (`p[8]`) Fader (`i8`), `slot 7` (`p[9]`) Non-Bose ALC (`0..=7`). | **Verified on car** |
| **`0x019D`** | Rx | `3/4` | `[0x01, active_src, interrupt_idx]` (`3 B` on pre-v70 VIP firmware omitting `ducking_state`) or `[0x01, active_src, interrupt_idx, ducking_state]` (`4 B`): TAU active audio source confirmation (`0x10 = CMUMEDIA`). | **Verified on car** |
| **`0x01AA`** / **`0x01B3`** | Rx | `1` / `3` | `0x01AA`: Entertainment mute (`0x01=Unmuted, 0x02=Muted`). `0x01B3`: `[0x01, src_on, src_off]` source-change ack. | `0x01AA`: **Verified on car**; `0x01B3`: Observed on car (partial) |
| **`0x0240..=0x0242`** | Tx/Rx | `3/1/8` | VIP LastMode (raw, no `0xA0` header): `0x0240 [active, prev, bcast]` write; `0x0241 [0xFF]` poll → `0x0242 [ent_mute, active, prev, bcast, current, cd_stat, cd_type, aux_stat]`. Extended source indices `0x1C..=0x25` (`0x23 = CarPlay`). | **Verified on car** |
| **`0x0243..=0x0245`** | Tx/Rx | `3/1/3` | VIP VolMgr prompt volumes (raw, no `0xA0` header): `0x0243 [bthf, ring, nav]` (`0..=63`) persist; `0x0244 [0xFF]` poll → `0x0245 [bthf, ring, nav]` snapshot. | Decoded statically *(bench-verified)* |

**Audio Source Indices (`0x01B4` / `0x019D`):** `0x00=NONE`, `0x01=LastMode`, `0x02=AM`, `0x03=FM`, `0x05=TA`, `0x06=ALARM`, `0x07=HAR`, `0x09=DAB`, `0x0E=CD`, `0x0F=AUX`, `0x10=CMUMEDIA`, `0x13=BTHF`, `0x14=NAVI` (uses `0x0187 0x4D`, not `0x01B4`), `0x15=TV`, `0x16=DVD`, `0x17=XM`, `0x18=RINGTONEVOL`. Extended `0x0240`/`0x0242` only: `0x1C=iPod`, `0x1D=Pandora`, `0x1E=Stitcher`, `0x1F=AHA`, `0x20=BTMusic`, `0x21=USBA`, `0x22=USBB`, **`0x23=CarPlay`**, `0x24=AndroidAuto`, `0x25=CarPlayNoAudio`.

### 11.2 TAU Radio, RDS, RadioText, HD Radio, SiriusXM, DAB & `0x01AF`

| MsgID | Dir | Len | Source MS-CAN | Exact Wire Layout & Semantics | Provenance |
|---|---|---:|---|---|---|
| **`0x0195`** | Rx | `8` (`0x7F`) | `0x411[4..=5]` | **TAU Regional & Feature Config (NOT frequency/stereo!):** `p[1]` `TAU_TYPES_CODE`, `p[2]` `TAU_DEST_CODE`, `p[3]` `XM_CONFIG`, **`p[4]` `CONNECT_STANDBY` (`0/1` live MS-CAN `0x411[5]` bit 3; `2` on query)**, `p[5]` `RSES_CONNECT`, `p[6]` `AUX_CONNECT`, `p[7]` `DAB_CONFIG`. | **Verified on car** |
| **`0x0196`** | Rx | `3` (`0x03`) | `0x414[4]` | `p[1]` `RDIO_ANB_STATUS` (`0..=3`), **`p[2]` `RDIO_STEREO`** (`0=Mono, 1=Stereo`). | Observed on car |
| **`0x0198`** | Rx | `13` (`0x07`) | `0x414[0..=3]` + `0x416[0..=7]` | **Active Tuner State & 8-Char PSN:** `p[1]` `Mode` (`0x00=Idle`, `0x01=Tuned/Normal`, Seek `6/7`, Scan `8`, AutoM `10`), `p[2]` `Band` (`0x00=FM`, `0xFF=Idle`, AM/MW/LW region-encoded), **`u16 LE p[3..=4]` 1-based channel step**, **`p[5..=12]` 8-char ASCII/ISO-8859 RDS PSN**.<br>*Frequency formula (`step > 0`):* `freq = base + (step - 1) * step_size`; NA FM `87.7 + 0.2 MHz` (`1..=102`), NA AM `530 + 10 kHz`, EU FM `87.5 + 0.1 MHz`, EU MW `531 + 9 kHz`, EU LW `153 + 9 kHz`, JP FM `76.0 + 0.1 MHz`. | Observed on car |
| **`0x0197`** / **`0x01B6`** | Rx | `16` (`[0xFF, 0x1F]`) / `3` | `0x415[0..=5]` (`0x0197`) / `0x415[6]` (`0x01B6`) | **12-PID RDS Status:** `p[2..=3]` PTY, `p[4]` AF, `p[5]` TP, `p[6]` REG, `p[7]` TA, `p[8]` PSN_Status, `p[9]` NewData, **`p[10]` `RDS_MESSAGE` (`1` triggers `0x01BB` RT poll!)**, `p[11]` AlarmInt, `p[12]` TrafficInt, `p[13]` Lock, **`u16 LE p[14..=15]` PI code**. (`0x01B6` = 3 B HAR status. Note: RDS CT Group `4A` travels strictly over UART5 RS-485, never VIP SPI.) | Observed on car |
| **`0x01BB` → `0x01BC`** | Tx / Rx | `3` / `5,8,9` | - | **Polled 64 B RDS RadioText:** TX `0x01BB [0xA0, 0x45, val]` → 10-chunk RX `0x01BC`: Chunk `0` (`8 B`: `[0x01, 0x00, flags, text[0..5]]`), Chunks `1..=8` (`9 B` each: `[0x01, idx, text[7 B]]`), Chunk `9` (`5 B`: `[0x01, 0x09, text[61..64]]`; `5 + 8×7 + 3 = 64 B`). | Decoded statically |
| `0x0192` / `0x01A1` / `0x0182..=0x0185` / `0x018B` | Tx | `3..=8` | - | Tuner TX: `0x0192` (`0x02` Tune, `0x03` Seek, `0x05` QuickSeek, `0x06` Scan), `0x01A1` (`0x09` DirectControl 8 B), `0x0182` (AutoM/RSSI/Test), `0x0183` (PTY/AF/REG/HD/TA toggles `0x13..=0x17`), `0x0184` (SubTuner), `0x0185` (HD subchannel/diag), `0x018B` (Station list scan). Seek `[0xA0, 0x03, value]` uses `0x01` to stop, `0x02` to seek up, and `0x03` to seek down. | `0x0192`/`0x01A1` TX verified on bench. FM seek up/down verified on a 2016 CX-5 (North American tuner, `74.00.324A`). |
| `0x0199` / `0x019A` / `0x019F`→`0x01A0` / `0x01BD`→`0x01BE` / `0x01B9`→`0x01B8` / `0x01C7` | BiDi | `3..=15` | `0x417`, `0x366`, `0x41B` | **HD Radio:** `0x0199` (HD on/off, 8 B SPS subchannel bitmap, program #), `0x019A` (blend/BER/metadata + `HD_RADIO_NUM_BLEND`), `0x019F→0x01A0` (19-chunk PSD title/artist/album), `0x01BD→0x01BE` (2-chunk SIS callsign), `0x01B9→0x01B8` (7-chunk error status), `0x01C7` (background HD tuner 2). | Observed / Decoded statically |
| `0x01B7` / `0x018A` / `0x01BA` / `0x01C1` / `0x01A5` / `0x01A6`→`0x019E` / `0x01E0`→`0x01E1` | BiDi | `3..=16` | `0x421`, `0x393` | **Legacy XM over Private CAN:** `0x01B7` (14 B XM status/song/mute/signal), `0x018A` (channel map), `0x01BA` (module data), **`0x01C1` (9 B ESN; NEVER log raw bytes!)**, `0x01A6→0x019E` (signal info), `0x01E0→0x01E1` (SXi control/status). *(SiriusXM-HB uses USB CDC-ACM `460800 8N1`, not UART5.)* | Observed / Decoded statically |
| `0x01D6..=0x01DF` / `0x01E5` | BiDi | `4..=15` | `0x392`, `0x397`, `0x423`, `0x424` | **EU/ADR DAB Tuner** over Private CAN (`0x01D9` uses 2 B mask `[0xFF, 0x01]`). Never uses UART5. | Decoded statically |
| **`0x01AF`** | Rx | **`6`** (`0x03`) | **`0x36C`** | **Resolved: TAU Failure & RoutineTest Status (VIP-only):** `p[1]` 2-bit status, `p[2]` sub-status, `p[3..=5]` 3 fault slots driving VIP DTCs `47..=50`: `0x11 -> B1A89-13` (SXM/TAU Antenna Open), `0x12 -> B1A89-42` (Antenna Short/Memory), `0x10 -> B1238-01` (TAU Electrical), `0x03 -> B1238-16` (TAU Undervoltage). *(Sibling of `0x01AE` CD/DVD `0x37C` → DTCs `51..=54`.)* | **Observed on car (partial)** |

---

## 12. Diagnostics, 54-Entry VIP UDS DTC Table & GGDS Proxy (`0x0201..=0x023F`, `0x01AD`)

VIP runs the UDS/ISO-TP server internally on Public HS-CAN (`0x70E..=0x7EA` & `0x7DF`): there is **no** raw ISO-TP pass-through over SPI. Multi-page diagnostic frames pack `page_info = (current_page << 4) | total_pages` (`0`-based `current_page`, final when `current_page == total_pages`, max `16 B`).

| MsgID | Dir | Len | Payload Format & Role |
|---|---|---:|---|
| `0x0202` / `0x020C` / `0x020D` | Tx | `3..=14` / `1` / `1` | Read-only DTC queries: specific fault IDs (`0x0202 [page, cnt, ids..]`), all CMU DTCs (`0x020C [0x00]`), all AVC/TAU DTCs (`0x020D [0x00]`) → replied via **`0x0236`**. |
| **`0x0236`** | Rx | `2..=16` | Paged `[page_info, pad_or_len, (fault_id_0, status_0), ...]` for Fault IDs `1..=54`. |
| `0x0203` → `0x0235` | Tx / Rx | `2` / `2..=16` | Read diagnostic DID (`[0x00, data_id]`) → paged response (up to `100 B`). |
| `0x0233` → `0x020E`, `0x020F` | Tx / Rx | `1` / `2..=16` | Read Permanent DTC Log (`[0x00]`) → paged log bytes (`0x020E`) & `u16 LE` occurrence counters (`0x020F`). |
| **`0x0210`** / **`0x022A`** / `0x0221` | Rx | `3` / `2` / `2` | Unsolicited health & session alerts: `0x0210 [0x00, err, sub]` (system failure); **`0x022A [fault_id (19..=22 = B119F-*), status]`** (GNSS antenna open/short/overcurrent DTC); `0x0221 [0x00, state]` (UDS extended diagnostic session active). |
| `0x0205`↔`0x023C`, `0x0206`↔`0x023B` | Rx / Tx | `2..=16` | OBD-II GGDS proxy: VIP forwards external tester routine (`0x0205`) / DID (`0x0206`) requests to host and expects `0x023C` / `0x023B` replies. |
| `0x01AD` → `0x0234` | Tx / Rx | `3` / `13` | `0x01AD [0xA0, 0x87, tau_num]` polls TAU vehicle info → `0x0234` (`13 B`). TX `0x0234 [0x00, esn[0..=7]]` (`9 B`) reports SXM ESN. |
| `0x0201` / `0x0207` / `0x0204` / `0x0220` | Tx | `2..=14` | **Write / Test-Mode Commands (keep gated out of default `PROTOCOL_V1`):** `0x0201`/`0x0207` clear DTCs in VIP EEPROM (reply `0x023F`/`0x023D`), `0x0204` RoutineControl (reply `0x023E`), `0x0220` TestScreen mode (`0..=3`). `0x020A` = MAP boot fail; `0x0211` = internal diag aux handler; `0x0230` = host fault bitmap (`8..=22`). |

### 12.1 Complete 54-Entry VIP UDS DTC Table (`Fault ID 1..=54`)

| Fault IDs | ISO 14229 DTCs | Subsystem |
|---|---|---|
| `1..=2`, `25` | `B116A-11`, `B116A-12`, `B116A-92` | Bluetooth Microphone (short GND/Batt, perf) |
| `3` | `U3003-16` | Battery Voltage Below Threshold |
| `4..=7`, `18`, `46` | `B11BA-11/-15`, `B1201-11/-15`, `B100E-87`, `B1087-87` | SWC, Commander, LIN Switch module |
| `8` | `B1238-87` | TAU / Audio Control Missing Message |
| `9..=12` | `B108E-87`, `-1C`, `-04`, `-06` | Center Display (LVDS) comm / voltage / internal / algorithm |
| `13..=16`, `24` | `B12B8-1D/-87`, `B1252-1D/-87/-09` | SD/Aux Hub & USB port overcurrent / missing / component |
| `17`, `23` | `B12BD-87`, `B12BD-11` | Rear-View Camera missing / GND short |
| **`19..=22`** | **`B119F-92`, `-13`, `-11`, `-1D`** | **GPS Antenna** (perf, open, short-GND, overcurrent; also `0x022A`) |
| `26..=37` | `U0100`, `U0101`, `U0121`, `U0131`, `U0140`, `U0151`, `U0155`, `U0182`, `U0214`, `U023A`, `U0235`, `U0293` (`-00`) | Public HS-CAN Lost Comm (PCM, TCM, ABS/DSC, EPS, BCM, RCM, IC, AFS, SSU, etc.) |
| `38..=40` | `U0184-00`, `U0191-00`, `U0187-00` | Private MS-CAN Lost Comm (TAU, TV, CD/DVD) |
| `41..=42` | `U0028-88`, `U0001-88` | Private MS-CAN Bus Off, Public HS-CAN Bus Off |
| `43..=45` | `U2300-54`, `U2300-55`, `U3000-42` | Central Config missing/unconfigured, CMU General Memory Failure |
| **`47..=50`** | **`B1A89-13`, `-42`, `B1238-01`, `-16`** | **TAU/SXM Antenna & TAU Power/Electrical** (fed by `0x01AF` / CAN `0x36C`) |
| `51..=54` | `B1D19-79`, `-64`, `-98`, `-00` | CD/DVD Player Mechanism/Thermal/General (fed by `0x01AE` / CAN `0x37C`) |

---

## 13. Capturing Additional Live Vehicle Traces (Opt-In & Bounded)

To capture raw VIP SPI traffic for new trims or model years, `mzdd` supports a strictly bounded, symlink-safe (`O_NOFOLLOW`, `<= 64 MiB` cap) passive JSONL capture mode:

```sh
MZD_VIP_CAPTURE=1 MZD_VIP_CAPTURE_PATH=/tmp/vip-capture.jsonl mzdd
```

**Privacy & Redaction Rule:** Before publishing or attaching any capture, strip or mask `0x0123` sub-blocks `0xC100..=0xC102` (17-character VIN ASCII, replace with synthetic `JM1XX000000000000`) and `0x01C1` (SiriusXM ESN serial number).

All `310` catalog entries, strict ascending order, 10-bit MsgID bounds, and `0` `ObservedUnknown` status are enforced in CI by `cargo test -p mzd-hal-mazda-gen1 vip_catalog`.
