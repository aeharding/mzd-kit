# Mazda Connect Gen-1 Physical Bus, Peripheral & GPIO Map

Clean-room hardware reference for every **non-VIP** bus and discrete GPIO on Mazda Connect Gen-1 head units (i.MX6Q Dual-fused Cortex-A9 + Vivante GC2000 + CODA960, `bsp/mazda-gen1/imx6q-mazda-cmu.dts`).

> **Companion wire & protocol references:**
> - [`docs/VIP_SPI_MAP.md`](VIP_SPI_MAP.md): Renesas VIP MCU SPI bus (`ECSPI2` `/dev/spidev1.0`, `0x0002..=0x0245`)
> - [`docs/UART5_SDLP_RDS.md`](UART5_SDLP_RDS.md): TAU RS-485 (`UART5` `/dev/ttymxc4`) binary SDLP framing & IEC 62106 RDS decoder
> - [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md): Soldered eMMC stewardship, `410 ms` ACC-OFF rail cut, thermal/RAM budgets, and footguns
> - [`docs/PROTOCOL_V1.md`](PROTOCOL_V1.md): Layer-1 (`mzdd`) to Layer-2 Guest binary IPC contract

---

## 1. Display MCU & LVDS Link (`UART1` `/dev/ttymxc0` + `IPU1_DI0` / `LDB`)

The 7-inch dashboard display uses a Maxim **`MAX9259`** GMSL serializer (on the CMU) paired with a **`MAX9264`** deserializer and an integrated Display/Touch MCU inside the center display housing. **Backlight, touch, and link diagnostics are NOT on i.MX6 I2C**: all control traffic travels over the MAX9259 GMSL single-wire half-duplex UART channel on `UART1`.

### 1.1 Serial Framing (`UART1`, `0x02020000`, `/dev/ttymxc0`)

- **Line discipline:** **`230,400 bps`, `8E1`** (8 data bits, even parity, 1 stop bit), single-wire half-duplex (`CREAD = 0` during TX so transmitted bytes are not echoed into RX), DMA disabled in DTS for deterministic PIO framing.
- **Display MCU TX frame (`11 B`):** `[0x79, 0x04, 0x00, 0x06, 0x01, 0x01, cmd, sub, d0, d1, csum]` where `csum = sum(b[0..10]) & 0xFF` (header sum `0x79 + 0x04 + 0x00 + 0x06 + 0x01 + 0x01 = 0x85`).
- **Display MCU RX framing:**
  - **6-byte header (`Status` / `Firmware Version`):** `[0x79, 0x02, 0x00, len, resp_grp, resp_sub, payload..., csum]`
    - Status / Mode / Brightness reply: **`17 B`** (`len = 0x0C`, `resp_grp = 0x02`).
    - Firmware version reply: **`31 B`** (`len = 0x1A`, `resp_grp = 0x05`).
  - **5-byte header (`Multi-Touch`, no `resp_sub`):** `[0x79, 0x02, 0x00, len, 0x03, touch_rec[0..N], csum]`
    - `resp_grp = 0x03`, `len = 1 + 7 * N` (`N <= 4` simultaneous fingers), 7-byte touch records start immediately at **`b[5..]`** with trailing 1-byte checksum at `b[4 + len]` (total `6 + 7 * N <= 34 B`).

### 1.2 Complete Display MCU Command Set (`cmd` `0x00..=0x05`; `0x06..=0xFF` Unused)

| `cmd` | `sub` | Exact `11 B` TX Frame | Reply (`len`) & Exact Decoding |
|---:|---:|---|---|
| **`0x00`** | `0x00` | `79 04 00 06 01 01 00 00 00 00 85` | **CheckStatus (`17 B`):** `b[6]` display mode (`0=Diag, 1=Sleep, 2=Normal, 3=Extended`); `b[8..=13]` 6 status bytes → 9-bit fault mask (below); **`b[14..=15]` `u16 LE` live PWM brightness readback** (allows brightness convergence verification after wake/Reverse). |
| `0x01` | `0x00` | `79 04 00 06 01 01 01 00 00 00 86` | Set **Diagnostic** mode (`17 B` ack). |
| `0x01` | `0x01` | `79 04 00 06 01 01 01 01 00 00 87` | Set **Sleep / Stealth-Dark** mode (`17 B` ack). |
| `0x01` | `0x02` | `79 04 00 06 01 01 01 02 00 00 88` | Set **Normal** active mode (`17 B` ack). |
| `0x01` | `0x03` | `79 04 00 06 01 01 01 03 00 00 89` | Set **Extended** mode (`17 B` ack). |
| **`0x02`** | `0x00` | `79 04 00 06 01 01 02 00 lo hi cs` | **SetBrightness (`17 B`):** `u16 LE` hardware PWM duty `0..=10,000` (`0.01%` steps; `0` = true LED-off; flicker-free floor `MIN_HW_DUTY = 10`). |
| **`0x03`** | `0x00` | `79 04 00 06 01 01 03 00 00 00 88` | **GetTouchEvents (`<= 34 B`):** 5-byte header (no `resp_sub`); `count = (rx_len - 6) / 7` (`<= 4` fingers, `7 B`/finger starting at `b[5..]`; `100 Hz` polling). |
| `0x04` | `0x00` | `79 04 00 06 01 01 04 00 00 00 89` | **Touch Panel FW Version (`31 B`):** `b[6..=29]` = 24-byte ASCII version string. |
| `0x05` | `0x00` | `79 04 00 06 01 01 05 00 00 00 8A` | **Display MCU FW Version (`31 B`):** `b[6..=29]` = 24-byte ASCII version string. |

**`CheckStatus` (`cmd = 0x00`) 9-Bit Fault Mask (`b[8..=13]`):**
- `b[8] == 1` → `0x001` (warning), `b[8] == 2` → `0x002` (**Display Status Error**).
- `b[9] == 1` → `0x004` (**Display Voltage Status Error**).
- `b[10] == 1` → `0x008` (warning), `b[10] == 2` → `0x010` (**Display Status Error**).
- `b[11] == 1` → `0x020` (**Display Voltage Status Error**).
- `b[12] == 1` → `0x040` (warning), `b[12] == 2` → `0x080` (**Display Status Error**).
- `b[13] == 1` → `0x100` (**Display Voltage Status Error**).

**Display Contrast Note:** Display contrast is **not** a Display MCU UART1 command. Legacy factory software used the i.MX6 framebuffer gamma ioctl (`MXCFB_SET_GAMMA`); on `mzd-kit`'s mainline `imx-drm` / GLES2 stack, contrast and color tuning belong in DRM gamma/CTM or Guest shaders.

### 1.3 Factory 11-Step Backlight PWM Curves (`0..=10,000`, Steps `-5..=+5`)

Implemented verbatim in [`mzdd/crates/mzdd-core/src/backlight.rs`](../mzdd/crates/mzdd-core/src/backlight.rs):

| Curve | Steps `-5 ..= +5` (`0.01%` PWM Duty) | Default / Floor |
|---|---|---|
| **Day** | `[100, 230, 500, 1140, 2430, 5000, 5890, 6670, 7440, 8450, 9800]` | Default `0` = `5000` (`50%`) |
| **Night** | `[10, 20, 30, 50, 90, 150, 250, 390, 620, 940, 1500]` | Default `0` = `150` (`1.5%`) |
| **Day Camera (Reverse)** | `[1500, 2200, 2900, 3600, 4300, 5000, 5890, 6670, 7440, 8450, 9800]` | Reverse Day floor `1500` |
| **Night Camera (Reverse)** | `[150, 167, 183, 200, 217, 233, 250, 390, 620, 940, 1500]` | Reverse Night floor `233` (`mzdd` clamps steps `-5..=-1` to `233`; pre-wake floor `2500`) |

### 1.4 Non-HDCP MAX9259 / MAX9264 GMSL UART-to-I2C Diagnostics

Raw GMSL register frames share `UART1` using `[0x79, i2c_addr_8bit, reg, count, data...]` (`0x80`/`0x81` = MAX9259 Serializer write/read, `0x90`/`0x91` = MAX9264 Deserializer write/read), replying with ACK byte `0xC3` followed by read data:

| TX Wire Bytes | Target & Register | Reply & Link-Diagnostic Meaning |
|---|---|---|
| `79 91 1E 02` | MAX9264 `0x1E..=0x1F` (read 2 B) | `[0xC3, dev_id, rev]`: expects `dev_id == 0x06` (MAX9264). |
| `79 81 08 01` | MAX9259 `0x08` (read 1 B) | `[0xC3, fault]`: 8-bit line-fault register: `0x01` `POS_SHT_BATT`, `0x02` `POS_SHT_GND`, `0x04` `POS_OPN`, `0x08` `NEG_SHT_BATT`, `0x10` `NEG_SHT_GND`, `0x20` `NEG_OPN`, `0x40` `SERIAL_ERROR`, `0x80` `LINES_SHORT`. |
| `79 91 0D 01` | MAX9264 `0x0D` (read 1 B) | `[0xC3, decerr]`: Deserializer decoding error (`DECERR`) counter. |
| `79 90 06 01 4F` | MAX9264 `0x06` (write `0x4F`) | `[0xC3]`: Enables DECERR auto-reset (active in `lvds_uart.rs`). |
| `79 80 05 01 <v>` | MAX9259 `0x05` (R/W) | `[0xC3]`: Serializer pre-emphasis (`0x70 \| (level & 0x0F)`). |
| `79 90 05 01 <v>` | MAX9264 `0x05` (R/W) | `[0xC3]`: Deserializer equalizer (`(eq & 0x0F) \| ((b4 & 1) << 4) \| ((b56 & 3) << 5)`). |
| `79 80/90 02 01 <v>` | Ser / Des `0x02` (R/W) | `[0xC3]`: Spread-spectrum clock tuning. |
| `79 91 0E 01` | MAX9264 `0x0E` (read 1 B) | `[0xC3, prbs_err]`: Built-in PRBS bit-error counter. |

### 1.5 LVDS Video Timings & Control Pins (`IPU1_DI0` / `LDB`)

- **Panel:** `800×480` (`154 mm × 86 mm`), 24-bit `SPWG` (`vesa-24`), pixel clock **`33.333 MHz`** (`PLL5_VIDEO_DIV = 933.324 MHz / 4 / 7`, `1058 × 525 × 60.011 Hz`: `hsync=64, hbp=134, hfp=60`, `vsync=3, vbp=32, vfp=10`, active-low H/V sync, active-high DE).
- **Serializer pins:** `PWDNB = gpio-148` (`GPIO5_IO20`, active-HIGH, held LOW until `drmModeSetCrtc()` locks clocks for zero restart static), `MS = gpio-160` (`GPIO6_IO00`, held LOW), `LineFault = gpio-164` (`GPIO6_IO04`, input), `INT = gpio-165` (`GPIO6_IO05`, input).

---

## 2. Onboard GNSS (`UART3` `/dev/ttymxc2`): ST Teseo II vs WCP u-blox `NEO-M8L`

Mazda Connect Gen-1 CMUs ship with **two mutually exclusive onboard GNSS receivers** wired to `UART3` (`0x021ec000`, GIC IRQ `60`, `/dev/ttymxc2`, `EIM_D24`/`EIM_D25` ALT2, **`115,200 bps` 8N1**, PIO mode).

### 2.1 Board-Revision Strap Detection & Critical `gpio-83` / `gpio-161` Swap

Two hardware strap inputs identify the PCB revision at boot:

| Strap Signal | i.MX6 Pin | Linux GPIO | Legacy HW (ST Teseo II `STA8088`) | WCP HW (u-blox `NEO-M8L` ADR 4.50) |
|---|---|---:|---|---|
| `DI_TP1056` | `GPIO4_IO19` | **`115`** | `0` | `1` (or `gpio-135 == 1`) |
| `DI_TP1029` | `GPIO5_IO07` | **`135`** | `0` | `1` (or `gpio-115 == 1`) |

**CRITICAL HARDWARE FOOTGUN: Swapped Power & Reset Pins Between Board Revisions:**

| Signal | i.MX6 Pad / Pin | Linux GPIO | Legacy HW (ST Teseo II `STA8088`) | WCP HW (u-blox `NEO-M8L`) |
|---|---|---:|---|---|
| `DO_GPS_WAKEUP` | `EIM_D19` / `GPIO3_IO19` | **`83`** | **POWER ENABLE** (`1 = ON`, `0 = OFF`) | **RESET** (`1 = ASSERT`, `0 = RUN`) |
| `DO_GPS_RESET` | `CSI0_DAT15` / `GPIO6_IO01` | **`161`** | **RESET** (`1 = ASSERT`, `0 = RUN`) | **POWER ENABLE** (`1 = ON`, `0 = OFF`) |
| `GPS Boot0` | `EIM_D25` / `GPIO3_IO25` | **`89`** | Serial bootloader strap (remuxes `EIM_D25` ALT2↔ALT5 during reflash only) | Unused |

> **Runtime Strap-Aware GNSS GPIO Init (`bsp/mazda-gen1/imx6q-mazda-cmu.dts` + `bsp/mazda-gen1/init/lib-boot-fast.sh`):** The Device Tree preserves ALT5 `pinctrl_hog` mux entries for `gpio-83` (`EIM_D19`) and `gpio-161` (`CSI0_DAT15`) **without** static `gpio-hog` nodes (which would claim both lines `-EBUSY` to sysfs and hold WCP `NEO-M8L` boards powered OFF and asserted in RESET), while IBC 1.68.21 leaves `DI_TP1056` (`gpio-115`, `DI0_PIN3` `0x15`/`0x3060`) and `DI_TP1029` (`gpio-135`, `DISP0_DAT13` `0x15`/`0x3060`) muxed as ALT5 GPIO inputs with 100 kΩ pull-downs. At `T=0`, `/init` (`init_cold_gpio_safety` → `init_gnss_board_gpio`) exports and forces `gpio-115` and `gpio-135` to `direction=in`, reads both straps strictly, and drives `gpio-161=low` + `gpio-83=high` on Legacy ST Teseo II (`0,0`) or `gpio-83=low` + `gpio-161=high` on WCP u-blox `NEO-M8L` (`tp1056=1 || tp1029=1`), failing safe without mutating `gpio-83`/`gpio-161` if either strap is absent or non-binary. *(Live WCP u-blox `NEO-M8L` silicon confirmation and sky-antenna fix await in-car validation; VIP `0x005B`/`0x005A` are intentionally not transmitted to avoid VIP EEPROM writes.)*

### 2.2 Variant A: Legacy ST Teseo II (`STA8088`)

- **Protocol:** Standard NMEA-0183 ASCII over `/dev/ttymxc2` at `115,200 8N1`.
- **Diagnostics:** `$PSTMGETPAR,1500` queries firmware version (`$PSTMSETPAR,1500,...`); `$PSTMADCSTART,3` + `$PSTMADCREAD,3,0` (antenna voltage ADC, valid `660..=734`) and `$PSTMADCREAD,3,4` (antenna current ADC, valid `157..=544`) detect antenna open/short faults.
- **Dead reckoning:** **Zero** wheel-speed or yaw-rate data is sent over UART3 to Teseo II (legacy navigation relied on host-side software DR fed via VIP CAN frames over local TCP `127.0.0.1:7035`).

### 2.3 Variant B: WCP u-blox `NEO-M8L` (ADR 4.50) Dual-Port Architecture

- **Port 1 (`UART1` → i.MX6 `/dev/ttymxc2`):** Configured via `UBX-CFG-PRT` at `115,200 8N1` (`9600` factory fallback), `in = UBX`, `out = UBX + NMEA`.
  - Solution rates: **`1 Hz`** `UBX-CFG-RATE` (`1000 ms`, UTC) + **`10 Hz`** `UBX-CFG-HNR` high-rate dead-reckoning fusion (`UBX-HNR-PVT`, `UBX-HNR-ATT`, `UBX-HNR-INS`), plus `UBX-NAV-DOP`, `UBX-NAV-SAT`, `UBX-MON-HW`, and `UBX-ESF-STATUS`.
  - Constellations (`UBX-CFG-GNSS`, 28 ch): GPS L1C/A + SBAS + QZSS L1C/A + GLONASS L1OF enabled; Galileo/BeiDou/IMES off by default. `UBX-CFG-NMEA` sets `nmeaVersion = 0x41` (`v4.10`), extended payload `version = 1` (`p[11]`), and `gsvTalkerId = 0` (GNSS-specific talker IDs); `UBX-CFG-ESFWT` configures `useWTspeed`, `wtFrequency = 10 Hz`, `wtLatency = 0 ms`.
- **Port 0 (`DDC I2C` → Renesas VIP MCU at 7-bit address `0x42`):** Configured via `UBX-CFG-PRT` (`mode = 0x0084`, `in = UBX + NMEA + RTCM`, `out = UBX`). **Not wired to any i.MX6 I2C bus!** VIP uses this direct I2C `0x42` link to inject CAN wheel-speed/reverse dead-reckoning and monitor antenna DTCs (`0x022A` `B119F-*`), coordinated with Linux via VIP `0x005B [0x02]` (board-type notify) and `0x005A` (power control; **note TX BE `[0xA0, 0xF0, state]` vs RX LE `[0xF0, 0xA0, state]`, and `state = 0` persists to VIP EEPROM!** See [`docs/VIP_SPI_MAP.md` §2](VIP_SPI_MAP.md#2-core-vip-system-power-watchdog-clock--gnss-control-0x00020x00e2-0x0144-0x01d5)).

---

## 3. TAU RS-485 Link (`UART5` `/dev/ttymxc4`) & Radio Transport Split

Full binary framing and payload layouts live in [`docs/UART5_SDLP_RDS.md`](UART5_SDLP_RDS.md). Physical bus summary:

- **Peripheral:** i.MX6Q `UART5` (`0x021f4000`, GIC IRQ `62`, `/dev/ttymxc4`, pads `KEY_COL1`/`KEY_ROW1`, PIO mode), **`500,000 bps` 8N1**, opened strictly **`O_RDONLY | O_NOCTTY`**.
- **RS-485 direction pin:** `GPIO4_IO06` (`gpio-102`, `DO_RS485_BUF_EN`, pad `KEY_COL0`) is held permanently **LOW** (receive-only; the CMU never transmits on UART5).
- **Framing:** `0x7E` delimiter, **literal `0x7D` escape** (`0x7D 0x7D -> 0x7D`, `0x7D 0x7E -> 0x7E`; NOT PPP XOR `0x20`), `5 B` header `[msg_id, total_len_be16, reserved/flags, sub_info]` (`total_len_be16 == raw_len` verified; `sdlp.rs` currently exposes bytes `3..=4` as `flags`/`seq` pending live TAU capture), trailing **big-endian CRC-16/KERMIT** (`0x8408`, init `0x0000`).
- **Strictly 5 SDLP `msg_id`s:** `0x01` FM RDS / RDS-TMC raw 4-block groups (`6 + N*8 B`, **sole RDS Clock Time Group `4A` path on Gen-1**), `0x02` / `0x03` HD Radio Main / Sub Tuner (`hd_sub_id` `2=LOT Body, 3=LOT Header, 4=AAS` [dropped on `msg_id == 3` in stock], `6=SI, 8=BasicSIS, 9=TuneGetStatus`), `0x04` Japan VICS, `0x05` HD Radio DSQM (`u16 BE`).
- **Radio transport isolation:**
  - **Analog FM/AM tuning, stereo, 8-char PSN, PTY, PI, & 64 B RadioText:** VIP SPI Private CAN (`0x0192`, `0x01A1`, `0x0195..=0x0198`, `0x01BB → 0x01BC`).
  - **SiriusXM-HB:** USB CDC-ACM (`/dev/ttyACM0`, **`460,800 bps` 8N1**); legacy XM uses VIP SPI Private CAN (`0x01B7`/`0x018A`/`0x01C1`). Neither uses UART5.
  - **DAB (EU/ADR):** VIP SPI Private CAN (`0x01D6..=0x01E5`). Never uses UART5.

---

## 4. Audio Subsystem (`SSI1`/`AUD4`, `SSI2`, Codecs, Clocks & LHD/RHD Routing)

| Path | i.MX6 Interface | External Chip | Clocking & Format | Physical Signal Role |
|---|---|---|---|---|
| **Main Stereo (`hw:0,0`)** | `SSI1` (AUDMUX port 0: `0x9cc00800`/`0x00006000`) ↔ `AUD4` (port 3: `0x00000800`/`0x0`) | **TI `TLV320AIC310x`** on `I2C1` (`/dev/i2c-0`) @ **`0x18`**, reset `gpio-134` (`GPIO5_IO06`, active-LOW) | **Codec is I2S BCLK + LRCLK master** (`SSI1` = `i2s-slave`). MCLK = **`CCM_CLKO2` (`GPIO_3`) = `12.000 MHz`** (`OSC 24 MHz / 2`). **Strictly 2-channel stereo `S16_LE`** (`48 kHz` / `16 kHz`): **NOT 4-channel TDM**. | Differential analog stereo line-out (`LLOUT`/`RLOUT` only, `OCM = 1.65 V`, `Reg 42 = 0x48`, bias/PLL/DAC/line-out kept hot across stream idle; `HPLOUT`/`HPROUT`/`HPLCOM`/`HPRCOM`/`MONO_LOUT` unwired/disabled) to TAU + analog cabin mic in (`LINE1L`/`LINE1R`, phantom bias via VIP `0x004A`). |
| **BT SCO (`hw:1,0`)** | `SSI2` ↔ AUDMUX | **TI `WL1285Q`** Bluetooth PCM | `12.288 MHz` SSI sysclk, PCM/DSP mode, **1-channel mono `S16_LE`** (`8 kHz` NB CVSD or `16 kHz` WB mSBC). | Hardware HFP SCO audio link. |

### Critical Audio & Clock Rules
1. **NEVER reparent `CKO` to `CKO2`:** `CCM_CLKO1` (`CKO -> CKO1 -> CKIL = 32.768 kHz`) drives the TI `WL1285Q` Wi-Fi/BT `SLOW_CLK` input, while `CCM_CLKO2` (`GPIO_3`) independently drives the `12.000 MHz` codec MCLK. Reparenting `CKO` away from `CKO1` hangs the `WL1285Q` BT ROM on cold reset.
2. **Split-channel prompts & RHD L↔R crossover:** Because hardware I2S is 2-channel stereo, driver-side prompts (Nav, VR, Alerts, CarPlay Tel/Siri) route onto Logical Channel 0 while entertainment routes onto Logical Channel 1. On RHD regions (JP/ADR, `0x0123 0xC103 p[8]`), main/telephony/Siri outputs physically swap Left ↔ Right before `hw:0,0` so driver-side prompts play from the right-hand driver speaker (while `16 kHz` CarPlay Alt and `48 kHz` Alt-tel crossovers stay straight-through).
3. **Pop-free source switches:** Non-Navi TAU source transitions (`0x01B4`) should be bracketed with `50 ms` `EventMute` (`0x0187 [0xA0, 0x24, 0x02, 0x02]`) settle delays before and after switching; Navi interrupts (`0x0187 [0xA0, 0x4D, mode, 0x01]`) bypass mute/delay for seamless ducking.

---

## 5. Complete I2C Bus Map

| Bus / Base Addr | Max Clock | 7-Bit Addr | Device | Notes |
|---|---:|---:|---|---|
| **`I2C1`** (`/dev/i2c-0`, `0x021a0000`) | `100 kHz` | **`0x18`** | **TI `TLV320AIC310x`** Stereo Audio Codec | Reset `gpio-134` active-LOW (`imx6q-mazda-cmu.dts`). |
| **`I2C2`** (`/dev/i2c-1`, `0x021a4000`) | `100 kHz` | **`0x20`** | **Analog Devices `ADV7182`** CVBS Decoder (`ident = 0x41`) | Differential CVBS input `0x0e` (`AIN1/AIN2`), `adi,force-bt656-4`, 8-bit parallel → `IPU2_CSI1`, IRQ `gpio-176` (`IRQ_TYPE_LEVEL_LOW`). |
| **`I2C3`** (`/dev/i2c-2`, `0x021a8000`) | **`<= 40 kHz`** | **`0x10`** | **Apple MFi 2.0C Auth Coprocessor** | Reset `gpio-16` (`GPIO1_IO16`). **Mandatory `<= 40 kHz` clock** so CP 2.0C wake-up / SCL clock-stretching never hits `i2c-imx` timeouts. |
| **VIP-side I2C** *(not on i.MX6)* | *(VIP)* | **`0x42`** | **u-blox `NEO-M8L`** DDC Port 0 (WCP HW only) | Connected directly to Renesas VIP MCU for CAN DR and GNSS antenna DTCs (`0x022A`). |

---

## 6. USB Topology & Wired CarPlay FlexConnect Role-Switch

### 6.1 Controllers & Power / Over-Current Pins

| Bus / Base Addr | VBUS Enable (`active-HIGH`) | Over-Current (`active-LOW`, `50 ms` debounce) | Connected Devices |
|---|---|---|---|
| **Bus 1: `USB OTG`** (`0x02184000`) | `gpio-111` (`GPIO4_IO15`, `DO_OTG_PWR`) | `gpio-110` (`GPIO4_IO14`) | Center-console USB hub (`0424:2514` legacy 4-port; **`0424:4501` / `0424:4504`** CarPlay FlexConnect hub + **`0424:2530`** FlexConnect bridge). Supports Host ↔ Device role switch for wired CarPlay. |
| **Bus 2: `USB Host 1`** (`0x02184200`) | `gpio-95` (`GPIO3_IO31`, `DO_HOST1_PWR`) | `gpio-94` (`GPIO3_IO30`) | Internal hub (`0424:2640` or alternate OEM `0508:b000..=b002` class `0x09`) → Navigation SD card reader (`0424:4040` or alternate OEM `0508:b000` class `0x00`) + auxiliary port / SiriusXM CDC-ACM (`ttyACM0`). |

*Note:* Switched-ACC power drops VBUS to external USB hubs and the SD slot roughly `130–486 ms` (typically `~410 ms`) after `ACC_OFF`. Never demand-page binaries from USB/SD during post-ACC power-hold.

### 6.2 Wired CarPlay FlexConnect Role-Switch Sequence (Bus 1 OTG Only)

When an iPhone attaches to a FlexConnect CarPlay hub (`0424:4501`/`4504` + `0424:2530`) on **Bus 1 (OTG)**:

1. **CarPlay capability probe (control IN to iPhone):** `bmRequestType = 0xC0`, `bRequest = 0x53`, `wValue = 0x0000`, `wIndex = 0x0000`, `wLength = 4` (`1000 ms` timeout). Bit 0 of returned `u16 LE` (`buf[0..2] & 1`) confirms CarPlay support.
2. **iPhone USB role switch (control OUT to iPhone):** `bmRequestType = 0x40`, `bRequest = 0x51`, `wValue = 0x0001`, `wIndex = 0x0000`, `wLength = 0` (commands iPhone to become USB Host).
3. **Microchip FlexConnect hub bridge swap (control OUT to `0424:2530`):** `bmRequestType = 0x41` (`HOST_TO_DEVICE | VENDOR | INTERFACE`), `bRequest = 0x08` (`FLEXCONNECT`), `wValue = 0x847C`, `wIndex = 0x0000`, `wLength = 0`. Disconnect errors (`LIBUSB_ERROR_NO_DEVICE -4`, `PIPE -9`, `OTHER -99`) are expected success as the hub reverses upstream/downstream ports.
4. **i.MX6 OTG Device mode:** Flip the ChipIdea OTG controller to Device mode (`g_iap_ncm` / `usb0` NCM network gadget) so the CMU enumerates as a USB peripheral to the iPhone.

---

## 7. Complete i.MX6Q Peripheral, SPI, SDIO & GPIO Reference

### 7.1 SoC Buses & Zero-Brick Permanently Disabled Controllers

| Peripheral | Base Addr | Status in `mzd-kit` | Connected Hardware / Policy |
|---|---|---|---|
| `UART1` | `0x02020000` | Enabled (`/dev/ttymxc0`, `230400 8E1`) | 7" Display MCU & MAX9259 GMSL control channel |
| `UART2` | `0x021e8000` | Enabled (`/dev/ttymxc1`, `115200 8N1`) | Serial debug console |
| `UART3` | `0x021ec000` | Enabled (`/dev/ttymxc2`, `115200 8N1`) | Onboard GNSS (ST Teseo II or WCP u-blox `NEO-M8L`) |
| `UART4` | `0x021f0000` | Enabled (`serdev`, `115200 -> 3 Mbps`, RTS/CTS) | TI `WL1285Q` Bluetooth HCI (`ti,wl1285-st`, `gpio-112` `BT_EN`) |
| `UART5` | `0x021f4000` | Enabled (`/dev/ttymxc4`, `500000 8N1`, RO) | TAU RS-485 SDLP link (`gpio-102` LOW) |
| **`ECSPI2`** | `0x0200c000` | Enabled (`/dev/spidev1.0`, `4 MHz`, Mode 3, PIO) | Renesas VIP MCU (20-byte framing, IRQ `gpio-42`) |
| **`USDHC2`** | `0x02194000` | Enabled (SDIO 4-bit, `25 MHz`) | TI `WL1285Q` Wi-Fi (`gpio-121` `WL_EN`, `gpio-122` IRQ, `26 MHz` TCXO; **2.4 GHz-only PCB RF front-end**) |
| **`ECSPI1`** | `0x02008000` | **PERMANENTLY DISABLED** | `mx25l6405d` 8 MiB SPI NOR factory bootloader (**zero-brick boundary**) |
| **`GPMI`** | - | **PERMANENTLY DISABLED** | Stock NAND controller (**zero-brick boundary**) |
| **`OCOTP`** | - | **PERMANENTLY DISABLED** | i.MX6 hardware security eFuses (**zero-brick boundary**) |
| **`USDHC3`** | `0x02198000` | Disabled in base DTS *(ro-protected via Kernel Patch `0010` when installed)* | Internal `MMC04G` 4 GiB eMMC (`p1`/`p2`/`p3` kernel-locked RO; `p4` installed OS + persist) |
| `GPU` / `VPU` | `0x00130000` / `0x02040000` | Enabled (`&pd_pu` always-on) | Vivante `GC2000` 3D + `GC320` 2D + `CODA960` H.264 VPU (`&gpu_vg` disabled) |

*CPU Core Note:* Mazda's Gen-1 i.MX6Q die is fused **dual-core** (`cpu0`, `cpu1` only; `cpu2`/`cpu3` deleted in DTS). On live silicon, pinning `mmc1` (`USDHC2` SDIO) IRQ onto `CPU0` co-located with `wl12xx` IRQ eliminates ~70–91% of cross-core IPI traffic during 60 fps Wireless CarPlay streaming.

*WL1285Q 2.4 GHz-Only RF Front-End Note:* Although `iw phy` advertises `Band 2` (5 GHz) silicon capability for the `WL128x` chip family, the Mazda Connect Gen-1 CMU PCB populates a **2.4 GHz-only RF front-end and antenna path** (`dual_mode_select = 0x00` in the board's `WL1285Q` NVS). Empirically confirmed on Gen-1 hardware, zero 5 GHz beacons can be transmitted or received; all SoftAP (`wlan0`), STA, and scan operations must stay on 2.4 GHz (`Band 1`).

### 7.2 Complete Physical GPIO Table

| Linux GPIO | i.MX6 Pin | Signal Label | Dir / Idle | Function & Polarity Notes |
|---:|---|---|---|---|
| **`16`** | `GPIO1_IO16` | `MFI_RESET` | `out lo` | Apple MFi 2.0C Auth Coprocessor reset (`I2C3 @ 0x10`). |
| `19` | `GPIO1_IO19` | `DI_TV_DET` | `in lo` | Optional Japan digital TV tuner presence detect. |
| `21` | `GPIO1_IO21` | `DI_CAMERA_SEL` | `in hi` | Backup camera presence / select strap. |
| **`42`** | `GPIO2_IO10` | `VIP_IRQ` | `in hi` | **Renesas VIP SPI IRQ** (falling-edge). |
| **`43`** | `GPIO2_IO11` | `DI_VIP_SHIFTR` | `in lo` | **Reverse gear hardware sense (physical `1 = Reverse`, `0 = not Reverse`)**: primary `0 ms` FMVSS 111 sensor. |
| `44` | `GPIO2_IO12` | `DI_MIC_SENSE` | `in hi` | Cabin microphone presence/fault sense. |
| `58, 62, 93` | `GPIO2_IO26/30`, `GPIO3_IO29` | `ECSPI_CS` | `out lo` | SPI chip-select lines (`ecspi1` / `ecspi2`). |
| **`83`** | `GPIO3_IO19` (`EIM_D19`) | `DO_GPS_WAKEUP` | *(rev-dep)* | **SWAPPED BY BOARD REV:** Legacy Teseo II = Power (`1=ON`); **WCP `NEO-M8L` = Reset (`1=ASSERT, 0=RUN`)!** |
| **`84`** | `GPIO3_IO20` | `DO_WDI` | `out lo` | **External hardware watchdog kick** (must toggle `<= 400 ms`). |
| `87` | `GPIO3_IO23` | `DO_WDI_DISABLE` | `out lo` | External hardware watchdog disable strap. |
| `89` | `GPIO3_IO25` (`EIM_D25`) | `GPS_BOOT0` | *(ALT2/5)* | ST Teseo II serial bootloader mode pin (reflash only; unused on `NEO-M8L`). |
| `90` | `GPIO3_IO26` | `DO_SW_RESET` | `out hi` | Board software reset output. |
| `94` | `GPIO3_IO30` | `USB_H1_OC` | `in hi` | USB Host 1 over-current sense (active-LOW, `50 ms` debounce). |
| `95` | `GPIO3_IO31` (`EIM_D31`) | `DO_HOST1_PWR` | `out hi` | USB Host 1 5 V VBUS enable (active-HIGH). |
| `101` | `GPIO4_IO05` | `DO_DEBUG_LED` | `out lo` | On-PCB diagnostic LED. |
| **`102`** | `GPIO4_IO06` (`KEY_COL0`) | `DO_RS485_BUF_EN` | `out lo` | **UART5 RS-485 direction** (held `LOW` = permanent RX from TAU). |
| **`103`** | `GPIO4_IO07` | `DO_VIP_RESET` | `out hi` | **Renesas VIP MCU hardware reset** (physical idle `HIGH`; pulse `LOW -> HIGH` for full cold board reset). |
| **`106`** | `GPIO4_IO10` | `DI_ACC_SENSE` | `in lo` *(ACC ON)* | **Accessory power sense (physical active-LOW: `0 = ACC ON`, `1 = ACC OFF`)**: sole Door-Open Pre-Wake detector. |
| `110` | `GPIO4_IO14` | `USB_OTG_OC` | `in hi` | USB OTG over-current sense (active-LOW, `50 ms` debounce). |
| `111` | `GPIO4_IO15` (`KEY_ROW4`) | `DO_OTG_PWR` | `out hi` | USB OTG 5 V VBUS enable (active-HIGH). |
| **`112`** | `GPIO4_IO16` | `DO_BT_EN` | `out hi` | TI `WL1285Q` Bluetooth enable (active-HIGH). |
| **`115`** | `GPIO4_IO19` | `DI_TP1056` | `in` | **Board revision strap #1** (`0,0` = Legacy Teseo II; `1,*` = WCP `NEO-M8L`). |
| **`121`** | `GPIO4_IO25` | `DO_WL_EN` | `out hi` | TI `WL1285Q` Wi-Fi enable (`70 ms` startup delay, active-HIGH). |
| **`122`** | `GPIO4_IO26` | `DI_WL_IRQ` | `in lo` | TI `WL1285Q` SDIO Wi-Fi IRQ (`IRQ_TYPE_LEVEL_HIGH`). |
| `123` / `191` | `GPIO4_IO27` / `GPIO6_IO31` | `PN512_IRQ` / `RST` | `in lo` / `out hi` | Optional NXP PN512 NFC IRQ and reset (unpopulated on most trims). |
| **`134`** | `GPIO5_IO06` (`DISP0_DAT12`) | `DO_CODEC_RESET` | `out hi` | TI `TLV320AIC310x` audio codec reset (active-LOW). |
| **`135`** | `GPIO5_IO07` | `DI_TP1029` | `in` | **Board revision strap #2** (`0,0` = Legacy Teseo II; `*,1` = WCP `NEO-M8L`). |
| **`148`** | `GPIO5_IO20` (`CSI0_DATA_EN`) | `DO_LVDS_PWRDWN` | *(reg)* | Maxim `MAX9259` LVDS serializer `PWDNB` (active-HIGH; `0` = pitch black). |
| **`160`** | `GPIO6_IO00` (`CSI0_DAT14`) | `DO_LVDS_MS` | `out lo` | Maxim `MAX9259` `MS` strap (held LOW). |
| **`161`** | `GPIO6_IO01` (`CSI0_DAT15`) | `DO_GPS_RESET` | *(rev-dep)* | **SWAPPED BY BOARD REV:** Legacy Teseo II = Reset (`1=ASSERT, 0=RUN`); **WCP `NEO-M8L` = Power (`1=ON`)!** |
| `164` | `GPIO6_IO04` | `LVDS_LINE_FAULT` | `in hi` | Maxim `MAX9259` LVDS cable line-fault input. |
| `165` | `GPIO6_IO05` | `DI_LVDS_INT` | `in hi` | Maxim `MAX9259` serializer interrupt input. |
| **`176`** | `GPIO6_IO16` | `ADV7182_IRQ` | `in hi` | Analog Devices `ADV7182` CVBS decoder IRQ (`IRQ_TYPE_LEVEL_LOW`). |
| `40, 47, 149, 181` | `GPIO2/5/6` | `DO_TP1053/54/27/57` | `out lo` | Board debug test points. |

*(Virtual VIP-bridged GPIOs (such as `0x00C0` power-good/Reverse/CAN-inhibit inputs and `0x0043`/`0x0048`/`0x004A`/`0x004B`/`0x0050`/`0x0051`/`0x020A` host outputs) travel over `ECSPI2` VIP SPI and are documented in [`docs/VIP_SPI_MAP.md` §2](VIP_SPI_MAP.md#2-core-vip-system-power-watchdog-clock--gnss-control-0x00020x00e2-0x0144-0x01d5).)*

---

## 8. Backup Camera Capture Pipeline (`ADV7182` + `IPU2_CSI1` + mem2mem VDIC)

`mzd-kit` uses **one** Reverse camera capture path (`mzd-init` + `mzd-cam` + Linux 7.3.7 patches `0029` and `0030`):

- **Hardware & V4L2 pipeline:** `ADV7182` (`I2C2 @ 0x20`, differential CVBS `AIN1/AIN2`, 8-bit BT.656-4 `NEWAVMODE=0` parallel) → `IPU2_CSI1` (`CSI_SENS_FRM_SIZE=720×486`, `CSI_ACT_FRM_SIZE=720×486`, `VSC=0`, `CSI_CCIR_CODE_1/2=0x010d07df/0x00040596`) → RAM (`720×486` `UYVY` `V4L2_FIELD_INTERLACED_TB` IDMAC interweave, zero-copy DMA-BUF export) → i.MX6 IPUv3 mem2mem VDIC (`ipu2_vdic_m2m`) cropping `486 → 480` (`top_offset = 2` lines) in 3-field temporal `MED_MOTION` mode (1:1 progressive frame rate, `~29.97p`) + IC viewfinder CSC/scaling → `800×480` progressive `RGB565` (`RG16`) zero-copy DMA-BUF on `/run/mzd/camera.sock` and crash-failover ping-pong frames on `/run/mzd/camera.shm`.
- **Why this single path:**
  - **Matches Stock Gen-1 architecture:** Factory firmware captures `CSI → RAM` at `720×486` (`VSC=0`, IDMAC interweave) and feeds the i.MX6 IPUv3 VDIC in memory-to-memory `MED_MOTION` 3-field temporal mode (`~29.97p`), never direct `CSI → VDIC` and never raw weave.
  - **Why direct `CSI → VDIC` was removed:** Mainline `imx-media-vdic.c` in direct `CSI → VDIC` mode is locked to `HIGH_MOTION` (single-field 4-tap vertical spatial filter that doubles frame rate to `~59.94p`, not 3-field temporal deinterlacing) and is never used by Stock.
  - **Why raw weave was removed:** Unprocessed `~29.97i` weave exhibits severe horizontal combing during motion and forces downstream deinterlacing.
- **Verification status:** Proven on live car hardware for NTSC (`720×486` `INTERLACED_TB` → `800×480` `RGB565` at steady `29.970 fps`, zero FIM resyncs, zero `NFB4EOF`, exact Stock `IPU2_CSI1` registers, 3/3 R↔Home toggles); PAL (`576i`) capture remains untested.
