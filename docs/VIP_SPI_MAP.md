<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Mazda Connect Gen-1 Renesas VIP SPI Reference Map

> **Scope:** Complete wire-protocol reference, verified signal layouts, honest unknown markers,
> signal-promotion roadmap, and bounded capture guide for the Mazda Connect Gen-1 Renesas VIP
> MCU SPI bus (`/dev/spidev1.0`).
>
> **Machine-readable catalog:** [`mzdd/crates/mzd-hal-mazda-gen1/src/vip_catalog.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip_catalog.rs) (`VIP_MSG_CATALOG`, `lookup_vip_msg`).
> **Runtime decoders:** [`mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs).
> **Bounded capture driver:** [`mzdd/crates/mzd-hal-mazda-gen1/src/vip_capture.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip_capture.rs).

---

## 1. Physical Link & Wire Framing

| Parameter | Value |
|---|---|
| Linux device | `/dev/spidev1.0` (`ecspi2` — **never** `ecspi1` / `/dev/spidev0.0` SPI-NOR!) |
| Clock & Mode | `4 MHz`, SPI Mode 3 (`CPOL=1, CPHA=1`), 8 bits/word, `cs_change = 0` |
| Interrupt line | `GPIO42` active-low falling-edge IRQ (`poll(POLLPRI)` + zero-alloc `pread`) |
| Frame size | Fixed **20 bytes**, full-duplex (one transfer per `GPIO42` IRQ) |
| Data frame layout | `[msg_id_lo, msg_id_hi, len (0..=16), payload[0..16], sum_u8(bytes[0..19])]` |
| MsgID bitmask | 10-bit little-endian (`u16::from_le_bytes([b0, b1]) & 0x03FF`) |
| Control frames | Idle: `00 00 00 ...`, ACK: `c1 03 00 ...`, NACK: `c2 03 00 ...` |

### Verification Provenance Legend

Every entry in this document and in [`vip_catalog.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip_catalog.rs) carries an explicit provenance tier:

- **Verified on car** — Wire layout, scaling, and edge behavior empirically validated against live vehicle captures and golden wire tests.
- **Observed on car (unverified range)** — MsgID and framing observed on live vehicles; full dynamic range or rarely triggered fault bits not yet exercised in-car.
- **Static analysis (unverified on car)** — Framing and purpose identified from protocol analysis; zero frames observed on the baseline test vehicle (trim-dependent or write-only commands). **Never enable automatic TX for unverified write commands without explicit in-car validation.**
- **Observed on car — unknown** — Observed in live vehicle captures, but payload semantics remain unknown (`0x0039`, `0x01AF`).

### Payload Framing Conventions

1. **Raw fixed-offset (`Raw`):** Core VIP system/watchdog/power/GPIO/ADC/HMI frames (`0x0002..=0x00E2`, `0x0144`, `0x0160`, `0x01AA`, `0x0240..=0x0245`).
2. **1-byte PID bitmask (`PidMask1B`):** Most Public CAN (`0x0100..=0x017F`) and Private CAN (`0x0180..=0x01FF`) RX frames place a 1-byte bitmask at `payload[0]`. Each set bit (`0..=7`) consumes its fixed-size field block sequentially starting at `payload[1]`.
3. **Continuation PID bitmask (`PidMaskCont`):** Frames with more than 7 PIDs (e.g. `0x019B` Bose AMP, `0x0197` RDS, `0x0159` i-stop) set bit 7 (`0x80`) of `payload[0]` to indicate that `payload[1]` holds upper mask bits `7..=13`.
4. **2-byte Mode-Data (`ModeData`):** Multiplexed telemetry/command frames carry a 2-byte sub-opcode at `payload[0..2]`. Note endianness per MsgID: `0x0123` GCC telemetry uses **little-endian `u16`** (`[0x00, 0xC0]` = `0xC000`, `[0x01, 0xC0]` = `0xC001`, `[0x00, 0xC1]` = `0xC100`), whereas TX mode commands like `0x0131` (`[0xDD, 0x49]`), `0x0145`/`0x0156`, and Private CAN `0x0187` (`[0xA0, 0x25]`) use big-endian prefix byte pairs.
5. **Extended customization mask (`SpecialMask`):** Multi-byte customization bitmasks used on HEC customization frames (`0x012F`, `0x0130`, `0x0139`).

---

## 2. Verified High-Priority Vehicle Decoders

### 2.1 `0x0100` — Four-Wheel Speed (`MSG_WHEEL_SPEED`, Verified on car)

- **Observed:** 3,505/3,505 live vehicle frames at `len = 9`, `payload[0] = 0x0F`.
- **Wire layout (`PidMask1B`):**
  - `payload[0]`: wheel validity mask (`bit 0` = FL, `bit 1` = FR, `bit 2` = RL, `bit 3` = RR).
  - `payload[1..3]`, `[3..5]`, `[5..7]`, `[7..9]`: `u16 LE` raw wheel speed values.
- **Scaling:** `(raw - 10_000) * 0.01 km/h`. Standstill is `0x2710` (`10_000` -> `0.00 km/h`).
- **Fail-closed bounds:** `raw == 0xFFFF` (CAN SNA) or `raw < 10_000` is discarded per wheel; if zero wheels are valid, the frame is ignored.
- **No gear byte:** `0x0100` carries **only** 4-wheel speeds. Automatic gear lever state lives in `0x011A`.
- **Example wire payloads:**
  - Standstill: `0f 10 27 10 27 10 27 10 27` -> `0.00 km/h` (`speed_kph_x10 = 0`).
  - Moving (~29.6 km/h): `0f ab 32 aa 32 8a 32 9b 32` -> FL `29.71`, FR `29.70`, RL `29.38`, RR `29.55` -> mean `29.6 km/h` (`speed_kph_x10 = 296`).
- **Implementation:** `WheelSpeedFrame::decode()` in [`vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs).

### 2.2 `0x0118` — HEC Illumination, Parking Brake & Cluster Status (`MSG_HEC_ILLUMINATION_STATUS`, Verified on car)

- **Observed:** 454/454 live vehicle frames at `len = 11`, `payload[0] = 0x1F`.
- **Wire layout (`PidMask1B`, 11 bytes):**

| Byte | Field | Encoding / Notes |
|---:|---|---|
| `0` | `pid_mask` | `0x1F` on live vehicles (`bit 0` required) |
| `1` | `reverse_lamp` | Un-debounced CAN reverse-lamp status (`0/1`). **Do NOT feed into `ReverseRaw`** (see note below). |
| `2` | `parking_brake` | Parking brake active (`0 = released`, `1 = applied`; verified 100% applied in Park, 0% while moving) |
| `3` | `headlights_active` | Exterior illumination / headlights active (`0/1`) |
| `4` | `dimmer_pct` | Instrument-cluster dimmer percentage (`28..=100` in 20 steps) |
| `5` | `dimmer_cancel` | Dash dimmer knob clicked to max daylight override (`0/1`) |
| `6` | `scbs_enabled` | Smart City Brake Support (SCBS / low-speed CMbB) enabled (`0/1`) |
| `7` | `oil_dtr_flag` | Oil deterioration reset / DTR flag (`0/1`) |
| `8` | `reserved` | Observed `0x00` |
| `9` | `ignition_ctrl_raw` | HEC ignition control status (`4 = RUN`, `5 = START`) |
| `10` | `cs_denied_by_monitor` | City Safety denied-by-monitor flag (`0/1`) |

> **Safety note (FMVSS 111 Reverse):** Although `0x0118 payload[1]` tracks the raw CAN reverse lamp,
> it leads VIP's debounced `0x00C0[3]` by ~420–435 ms and emits 37–59 ms transient pulses whenever an
> automatic shifter sweeps across `R` between `P` and `D`. Mixing `0x0118[1]` and `0x00C0[3]` into
> the same `ReverseRaw` input causes phase-skew cancellation (because `0x00C0` fires ~40 ms after
> `0x0118[1]=1` with `cam_pg=1, rev=0`). Authoritative Reverse in `mzdd` is strictly owned by
> hardware `GPIO43` (`DI_VIP_SHIFTR`) OR-fused with debounced VIP `0x00C0[3]`.

- **Implementation:** `HecIlluminationStatus::decode()` in [`vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs).

### 2.3 `0x011A` — Transmission Gear & Engine Load (`MSG_TRANS_GEAR_ENGINE_INFO`, Verified on car)

- **Observed:** 114 live vehicle frames (`len = 5` with `mask = 0x01`; `len = 9` with `mask = 0x02`).
- **Wire layout (`PidMask1B`):**
  - `bit 0` (`0x01`, 4 bytes): `[engine_load, fault_status, neutral_switch, clutch_switch]`
  - `bit 1` (`0x02`, 8 bytes): `[od_hold_sport, od_flash, telltale_flash, quick_manual, gear_pos_trg, gear_display_mode, desired_gear, change_lever_pos]`
    - `gear_pos_trg`: `1..=6` forward gears, `0x0E` = Reverse, `0x0F` = Park/Neutral/idle.
    - `change_lever_pos`: `1 = Park`, `2 = Reverse`, `3 = Neutral`, `4 = Drive`, `5 | 6 = Low/Manual`, `0 = between detents (Unknown)`.
- **Example wire payloads:**
  - Park: `02 00 00 01 00 00 00 00 01`
  - Reverse: `02 00 00 01 00 0e 00 01 02`
  - Neutral: `02 00 00 01 00 00 00 00 03`
  - Drive (1st / 2nd / 3rd): `02 00 00 01 00 01 00 01 04`, `... 02 00 01 04`, `... 03 00 02 04`
- **Trim note:** Manual-transmission trims populate `bit 0` (`neutral_switch`, `clutch_switch`) and may not emit `change_lever_pos`; never gate critical safety interlocks on `gear`.
- **Implementation:** `TransGearFrame::decode()` in [`vip.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs).

### 2.4 Additional Verified Live Vehicle Telemetry Frames

| MsgID | Framing | Provenance | Live-Verified Fields |
|---|---|---|---|
| `0x0080` / `0x0081` | `Raw` | Verified on car | TX `[0x03]` polls 12 V battery ADC; RX `u16 LE` scales via `18.367 mV/LSB + 186 mV`. |
| `0x0094` / `0x00A7` / `0x00A9` | `Raw` | Verified on car | Center-console hardkeys proven against Stock `74.00.324A` (`TUIMAPPER_CheckCMU3Buttons` 3-button diagnostic chord): `0x0094` = Volume-Knob Mute push (`SW1Button10` -> L1 `SwcMute`), `0x00A7` = Music `♪` (`SW3Button3`), `0x00A9` = Favorites `★` (`SW3Button5`; `0x00B6` kept as compat alias). |
| `0x00C0` | `Raw` | Verified on car | 8 B discrete GPIO snapshot: `byte[1] = cam_pg`, `byte[3] = debounced reverse`. |
| `0x00E0` | `Raw` | Verified on car | 1 B authoritative day/night illumination bit. |
| `0x00E2` | `Raw` | Verified on car | 1 B CAN ignition state (`0=Off, 1=Acc, 2=Run, 3=Start`); separate from ACC rail (`0x0041`). |
| `0x0107` | `PidMask1B` | Verified on car | 5 B (`mask=0x0F`, `PowerTrainDataFrame`): coolant `= b1 - 40 °C`, rolling odo `b2`, fuel pulse `b3`, barometric `= b4 * 2 kPa`. Wired to `EvtPowertrain`. |
| `0x0119` | `PidMask1B` | Verified on car (`mask=0x7E`) / static (`bit 0`) | `EpasControlFrame`: `bit 0` (`0xD904` 16-bit `SteWhlComp_An_Est`, `(raw - 16000) * 0.1°`, fault `>= 0x7FFE`, wired to `state.shm.steering_deg_x10` when present), `bit 1` (`0xD90C`, EPAS assist power `0..=36`), `bit 2` (`0xD90D`, signed torque `b2 - 128`, verified polarity vs `0x0100` turns), `bit 3` (`0xD90F`), `bit 4` (`0xDA13` 3 B status). **Silicon catch:** across `1,714 / 1,715` live car frames (`mask=0x7E`, `bit 0=0`, `len=10`), `payload[7..10]` retains stale `0x0116[7..10]` brake-pressure buffer bleed and is intentionally ignored! |
| `0x011B` | `PidMask1B` | Verified on car | 2 B strictly when `mask == 0x04` (`FuelLevelFrame`, PID `0xD912`): `b1` = indicated fuel gauge level (`mask == 0x01` 4 B frames rejected). Wired to `EvtPowertrain`. |
| `0x0123` | `ModeData` (`u16 LE`) | Verified on car | Multiplexed GCC telemetry (`GccTelemetryFrame`, `payload[0..2]` is **little-endian `u16`**, 19 sub-opcodes): `0xC000` (`[0x00, 0xC0]`, `len=8`: `u32@2` `globalRealTime` in **deciseconds `0.1 s/LSB`**, `0xFFFFFFFF` SNA, `b6` power mode, `b7 * 250 mV` CAN supply rail), `0xC001` (`[0x01, 0xC0]`, `len=7`: `u32@2` odometer km, `b6 - 40 °C` ambient temp), `0xC100..0xC102` (ASCII VIN chunks, e.g. synthetic `JM1XX000000000000`), `0xC103` (trim & `EngineFuelCap` at `p[5]`), `0xBF00..0xBF11` (as-built flags, incl. `0xBF10` `REGEN_Types`/`AMP_Types`/`BISG_Types`). Wired to `EvtPowertrain` & `EvtEnergyEconomy`. |
| `0x0153` | `PidMaskCont` | Verified on car | 13 B (`2 B` cont mask `[0xFF, 0x0F]`, `DcdcControlFrame`, CAN `0x20A`): `b0` `DcdcForcedTermination_B_Rq`, `b1` `DcdcCtlStrt_B_Rq`, `b2` `DirCnnctRlyCtl_B_Rq` (direct-connect bypass relay), `b3` `RstrtSwtchCtl_B_Rq`, `b4` `DcdcOut_U_Rq` (`100..=180` observed), `b5` `CapaDchrg_B_RqSoc`, `b10` `DcdcSocChrgOver_U_Rq` (`17`=12 V recovery cap / `31`=full 25 V regen). Wired to `EvtEnergyEconomy` & passive i-ELOOP auto-detect. |
| `0x015B` | `PidMask1B` | Verified on car | 12 B (`mask=0x2F`, `EngineVehicleThrottleFrame`): `u16@1 * 0.01 km/h` PCM speed, `u16@3 * 2` RPM, `u16@5` accel pedal, `b7` pedal QF, `b11` speed QF. Wired to `EvtPowertrain`. |
| `0x019B` / `0x019C` | `PidMaskCont` | Verified on car | Bose/TAU amplifier volume (`0..=63`), active stream latch, SW mute, trim bit (`0x019C` bit 2 = Bose), and EQ echoes. |
| `0x01AA` / `0x0242` | `Raw` | Verified on car | Entertainment mute (`0x01=unmuted, 0x02=muted`) and VIP audio last-mode source snapshot. |

---

## 3. Observed on Car — Unknown MsgIDs

Two MsgIDs were empirically observed across live vehicle captures but do not map to any entry in
the known Public/Private CAN dispatch tables. Per Principle #6, they are tracked explicitly as
**Observed on car — unknown** until captured unthrottled and isolated against vehicle events:

| MsgID | Domain | Observed Len | Car Samples | Current Status |
|---|---|---:|---:|---|
| `0x0039` | VIP System | `4 B` | 701 | **Observed on car — unknown.** Periodic 4-byte system/diagnostic tick from VIP MCU. |
| `0x01AF` | Private CAN | `6 B` | 27 | **Observed on car — unknown.** Boot-time 6-byte Private CAN frame (likely TAU/CD/XM sub-module status). |

---

## 4. Prioritized Signal-Promotion Roadmap

### Tier 1 — High-Value Read-Only Telemetry (Promoted in `mzd-hal-mazda-gen1` & `EvtPowertrain` `0x0016`)

1. **Engine & Fuel (`0x015B`, `0x0107`, `0x011B` — PROMOTED & VERIFIED ON CAR):** RPM (`u16@3 * 2`), secondary PCM speed (`u16@1 * 0.01 km/h`), accelerator pedal, coolant temperature (`b1 - 40 °C`), barometric pressure (`b4 * 2 kPa`), and indicated fuel level (`mask=0x04`) are decoded into `EvtPowertrain` (`0x0016`).
2. **Odometer, Ambient Temperature & CAN Supply Voltage (`0x0123` — PROMOTED & VERIFIED ON CAR):** Little-endian `0xC001` total odometer km + outside air temperature (`b6 - 40 °C`) and `0xC000` coarse 250 mV CAN supply rail are decoded into `EvtPowertrain` (`0x0016`, keeping the calibrated 18 mV ATOD ADC rail in `EvtPower`/`state.shm` intact).
3. **EPAS Steering Control (`0x0119` — PROMOTED):** `bit 0` (`0xD904` `SteWhlComp_An_Est`, `(raw - 16000) * 0.1°`, fault `>= 0x7FFE`) populates `state.shm.steering_deg_x10` + `EvtVehicle`; `bit 1` assist power and `bit 2` signed column torque (`b2 - 128`) are live-verified on car and populate `EvtPowertrain` while trailing `0x0116[7..10]` buffer bleed on `mask=0x7E` frames is ignored. Awaiting a `bit 0 = 1` trim capture to promote steering wheel angle to `VerifiedOnCar`.
4. **FM/AM Tuner & RDS Status (`0x0195`, `0x0196`, `0x0197`, `0x0198`, TX `0x01BB` -> RX `0x01BC` — Pending Live TAU Verification):** Tuned band/frequency, stereo/lock state, PTY, 16-bit PI code, 8-byte Program Service Name (`PS`), and polled 64-byte RadioText (`RT`). Note the transport split: VIP Private CAN carries TAU tuner control/status + PS/PTY/PI/polled RT, whereas UART5 RS-485 (`/dev/ttymxc4`, `GPIO102`) carries raw streaming RDS-TMC/HD/VICS decoder traffic (`docs/UART5_SDLP_RDS.md`).

### Tier 2 — Trim-Dependent Telemetry & Write-Side Controls (Require Explicit In-Car Validation)

1. **Vehicle Dynamics & Safety Status (`0x0116`, `0x0169`, `0x0101`, `0x010D`, `0x0110`, `0x0114`, `0x0120`):** Yaw rate, longitudinal/lateral acceleration, brake pressure, lights/wipers/turns, seatbelts, BSM warnings, parking sensors, TPMS.
2. **Active Driving Display (HUD) Turn-by-Turn TX (`0x0145` `0xDE5E`/`0xDE5F`, `0x0156` `0xFE62`, `0x0132` `0xDD57`/`0xDD58`):** Turn icons, distance, lane guidance, and compass heading on HUD-equipped trims.
3. **Vehicle Settings Customization TX (`0x0125`, `0x0127`, `0x0129`, `0x012B`, `0x012D`, `0x012F`, `0x0135`, `0x013C`, `0x0171`):** Door locks, lighting timers, wipers, BSM/FSC/SSU/HEC settings (read-back snapshots on `0x0137`..`0x0142`).
4. **Onboard GNSS Module Power Control (`0x005A`):** 3-byte `[0xA0, 0xF0, state]` control for the onboard u-blox GNSS power rail (`Static analysis — unverified on car`).

---

## 5. Key / Driver Identity Findings (Issue `#7`)

| Signal / Command | Dir | Framing | Status | Notes |
|---|---|---|---|---|
| `0x0123` (`0xBF11`) | RX | `ModeData` | Static / absent on test trim | As-built configuration flag indicating driver-ID / keyless-memory feature availability. |
| `0x0176` (`SmartKeylessKeyId`) | RX | `PidMask1B` | Static analysis (unverified) | 2 B `[mask, eng_start_key_u8]` (PID `0xFE8E`). **0 frames** appeared in 31 throttled drive captures — likely single-shot at ignition start or trim-gated. |
| `0x0131` (`0xDD49`) | TX | `ModeData` | Static analysis (unverified) | 6 B `[0xDD, 0x49, driver_num (0..=5), 0xFF, 0xFF, 0xFF]` HMI driver-profile selection write. |
| `0x0131` (`0xDD59`) | TX | `ModeData` | Static analysis (unverified) | 3 B `[0xDD, 0x59, val]` secondary CMU driver-number control write (Ack returned on RX `0x0131`). |

**Next verification step:** Run one short two-fob ignition-start capture with `--vip-capture-unthrottled 0x0176,0x0131,0x0123,0x0105` (Section 7) — unlock and start with Fob A, shut down, then repeat with Fob B — to confirm whether `0x0176` fires on this vehicle trim.

---

## 6. Maintenance, Dash Wrench Reset & i-ELOOP Findings (Issue `#25`)

### 6.1 Maintenance & Dash Wrench Write Commands (`Static analysis — UNVERIFIED on car`)

> **Warning:** Every write command below is derived from static protocol analysis and has **not**
> been verified in-car. Do **not** transmit automatically; expose only behind explicit user action
> after in-car verification on a live vehicle.

| MsgID | Sub-opcode | Len | Payload Format | Function |
|---|---|---:|---|---|
| `0x0131` | `0xDD4A` | `3 B` | `[0xDD, 0x4A, val]` | Flexible oil-deterioration reset request |
| `0x0131` | `0xDD52` | `3 B` | `[0xDD, 0x52, 0/1]` | Scheduled regular maintenance wrench indicator reset |
| `0x0131` | `0xDD53` | `3 B` | `[0xDD, 0x53, 0/1]` | Tire rotation maintenance wrench indicator reset |
| `0x0131` | `0xDD54` | `3 B` | `[0xDD, 0x54, 0/1]` | Fixed oil-change maintenance wrench indicator reset |
| `0x0131` | `0xDD4F` | `3 B` | `[0xDD, 0x4F, 0/1]` | Average fuel-economy trip meter reset |
| `0x0145` | `0xD930` | `6 B` | `[0xD9, 0x30, dist_u32_le]` | Synchronize HEC instrument-cluster maintenance distance |
| `0x0145` | `0xD931` | `3 B` | `[0xD9, 0x31, period_u8]` | Synchronize HEC instrument-cluster maintenance period |
| `0x017E` | — | `12 B` | `[bitmap[0..12]]` | Vehicle warning-bitmap synchronization |

### 6.2 Maintenance & i-ELOOP Telemetry RX Frames

| MsgID | Domain | Car Samples | Status | Signals |
|---|---|---:|---|---|
| `0x011E` | Public CAN | 4,043 | Observed (unverified range) | Bit 1 (`0xD920`): flexible oil deterioration level, oil-level sensor warning, oil-level monitor status. |
| `0x0106` / `0x0157` / `0x0158` | Public CAN | 1,377 / 73 / 3,695 | Observed (unverified range) | PCM oil-pressure, oil-service, and engine warning flags. |
| `0x0102` / `0x0143` | Public CAN | 27 / 42 | Observed (unverified range) | Maintenance switch state (`MntSwtch`) alongside parking-assistance flags. |
| `0x0123` (`0xC001`) | Public CAN | 2,959 | Verified on car | Total vehicle odometer (`u32 LE` km) for maintenance interval tracking. |
| `0x0112` | Public CAN | 1,088 | Observed (unverified range) | **i-ELOOP:** regenerative braking state, capacitor SoC %, and regen power (W). |
| `0x0147` | Public CAN | 468 | Observed (unverified range) | **i-ELOOP:** regen power level, capacitor charge bar level, cap-to-electrical flag. |
| `0x0149` | Public CAN | 3,686 | Observed (unverified range) | **i-ELOOP:** 4x `u16` saved fuel rate, cumulative saved fuel, regen generation, electrical load. |
| `0x0179` | Public CAN | 27 | Observed (unverified range) | **i-ELOOP:** energy flow state and capacitor SoC display level. |
| `0x0134` | Public CAN | 27 | Observed (unverified range) | **i-ELOOP / HEC:** cluster display-control and maintenance indicator configuration. |

---

## 7. Bounded Unthrottled & Targeted VIP Capture (`mzdd`)

To capture single-shot ignition-start events (`0x0176`), maintenance wrench ACKs (`0x0131`), or
unknown high-rate frames (`0x0039`, `0x01AF`) without risking `tmpfs`/USB exhaustion,
`mzdd` provides an opt-in, zero-`serde`, bounded JSONL VIP capture mode (completely disabled by
default with zero file I/O and zero overhead):

| CLI Flag | Environment Variable | Default | Description |
|---|---|---|---|
| `--vip-capture <PATH>` | `MZD_VIP_CAPTURE` | *(disabled)* | Output JSONL path (opened with `O_NOFOLLOW \| O_CLOEXEC`; symlinks rejected). |
| `--vip-capture-unthrottled <SPEC>` | `MZD_VIP_CAPTURE_UNTHROTTLED` | *(none)* | `"all"` / `"*"` or comma-separated MsgIDs (e.g. `"0x0176,0x0131,0x0123"`) bypassing the 1 Hz throttle. |
| `--vip-capture-max-bytes <N>` | `MZD_VIP_CAPTURE_MAX_BYTES` | `4194304` (4 MiB) | Hard file-size ceiling (capped at `64 MiB`); honors pre-existing file size across restarts and stops cleanly once reached. |
| `--vip-capture-throttle-ms <MS>` | `MZD_VIP_CAPTURE_THROTTLE_MS` | `1000` | Per-`(dir, msg_id)` rate-limit window in milliseconds (`0` = unthrottled all). |

### JSONL Record Format

```json
{"ts_ms":1100,"dir":"RX","msg_id":"0x0100","len":9,"hex":"0f1027102710271027","suppressed":2}
{"ts_ms":1125,"dir":"RX","msg_id":"0x0176","len":2,"hex":"0102"}
```

- `ts_ms`: monotonic milliseconds since `mzd-vip` worker startup (`CLOCK_MONOTONIC`, never wall-clock).
- `dir`: `"RX"` (VIP -> host) or `"TX"` (host -> VIP).
- `suppressed`: omitted when `0`; reports dropped frames for that `(dir, msg_id)` since the previous emitted row.

### Example In-Car Capture Commands

```sh
# 1. Targeted two-fob key-ID capture (#7): full-rate 0x0176/0x0131/0x0123/0x0105, 1 Hz background, 4 MiB cap
mzdd --vip-capture /tmp/vip-keyid.jsonl \
     --vip-capture-unthrottled 0x0176,0x0131,0x0123,0x0105 \
     --vip-capture-max-bytes 4194304

# 2. Targeted unknown-ID profiling (0x0039, 0x01AF) alongside speed/gear context
mzdd --vip-capture /tmp/vip-unknowns.jsonl \
     --vip-capture-unthrottled 0x0039,0x01af,0x0100,0x011a \
     --vip-capture-max-bytes 4194304

# 3. Short full-rate unthrottled burst (all RX + TX frames, hard-capped at 8 MiB)
mzdd --vip-capture /tmp/vip-full-burst.jsonl \
     --vip-capture-unthrottled all \
     --vip-capture-max-bytes 8388608
```

---

## 8. Bus Domain Summary (Full 268-Entry Catalog)

The complete sorted 268-entry RX/TX/BiDi catalog (`0x0002..=0x0245`) is maintained as a single
source of truth in [`mzdd/crates/mzd-hal-mazda-gen1/src/vip_catalog.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/vip_catalog.rs)
and enforced by unit tests (strict ascending order, 10-bit bounds, coverage of all core `vip.rs`
constants, and explicit `ObservedUnknown` marking for `0x0039`, `0x01AF`):

| MsgID Range | Domain | Summary |
|---|---|---|
| `0x0002..=0x005A` | VIP System & Power | Handshake (`0x0002`), watchdog (`0x0030`/`0x0031`), ACC/power-hold (`0x0041`/`0x0043`/`0x0044`), mic/camera rails (`0x004A`/`0x004B`), GNSS power (`0x005A`), unknown `0x0039` |
| `0x0080..=0x00E2` | ADC, HMI Input & Discrete GPIO | 12 V battery ADC (`0x0080`/`0x0081`), volume/Commander rotaries & hardkeys (`0x0084..=0x00B6`), debounced GPIO/reverse (`0x00C0`), illumination (`0x00E0`), safe shutdown (`0x00E1`), ignition (`0x00E2`) |
| `0x0100..=0x017F` | Public CAN (Vehicle) | Wheel speed (`0x0100`), powertrain/RPM/fuel (`0x0107`/`0x011B`/`0x015B`), HEC cluster/parking brake (`0x0118`), AT gear (`0x011A`), EPAS steering (`0x0119`), GCC odometer/temp/config (`0x0123`), i-ELOOP & DC-DC (`0x0112`/`0x0147`/`0x0149`/`0x0153`/`0x0179`/`0x0134`), customization (`0x0125..=0x0142`, `0x0170..=0x0171`), maintenance & driver ID (`0x0131`, `0x0145`, `0x0176`), HUD (`0x0132`/`0x0145`/`0x0156`), VBS/SPI ready (`0x0144`/`0x0160`) |
| `0x0180..=0x01E5` | Private CAN (Infotainment & Audio) | TAU/Radio tune & seek (`0x0182..=0x0185`, `0x0192`, `0x0195..=0x0198`, `0x01A1`, `0x01B5`, `0x01BB`/`0x01BC`), Bose AMP volume/mute/EQ/source (`0x0187`, `0x0189`, `0x019B..=0x019D`, `0x01AA`, `0x01B3`/`0x01B4`), HD/XM/DAB/CD/DVD/DTV/TMC (`0x0180..=0x01E5`), generic snapshot poll (`0x01D5`), unknown `0x01AF` |
| `0x0201..=0x0234` | Diagnostics | DTC read/clear, routine control, test-screen & system-failure notifications (`0x0210`) |
| `0x0240..=0x0245` | VIP Audio State | Last-mode audio source persistence (`0x0240`/`0x0241`/`0x0242`) and prompt volumes (`0x0243`/`0x0244`/`0x0245`) |
