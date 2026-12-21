# Mazda Connect Gen-1 UART5 RS-485 (`SDLP`) & FM RDS/RBDS Architecture

This document specifies the clean-room wire protocol for the Mazda Connect Gen-1 **UART5 RS-485 Tuner Data Services (`SDLP`)** link, its separation from **VIP SPI (`VBS_RADIO`)**, and the board-agnostic **IEC 62106 / NRSC-4-B** FM RDS/RBDS 4-block group decoder implemented in `mzd-kit` (`aeharding/mzd-kit#26`).

> **Verification Honesty (Design Principle #6):** Every wire format below is backed by static analysis and executable unit/round-trip tests (`mzd-hal-mazda-gen1::sdlp`, `mzdd-core::rds`). **No live in-car TAU capture has been recorded yet** (a standalone bench CMU has no Tuner & Amplifier Unit connected). Accordingly, `RadioTunerAndRdsStatus` remains **`Simulator only`** in [`docs/CAPABILITIES.md`](CAPABILITIES.md) until live-car TAU traces verify reception on silicon.

---

## 1. Dual-Bus Gen-1 Radio Architecture (Critical Hardware Reality)

A Mazda Connect Gen-1 CMU communicates with the external Tuner & Amplifier Unit (TAU) across **two distinct hardware links** with non-overlapping roles:

| Link | Hardware Node & Framing | What Actually Travels Over It |
| --- | --- | --- |
| **UART5 RS-485 (`SDLP`)** | `/dev/ttymxc4` (`&uart5`, IRQ 62), `500,000 bps` 8N1, **receive-only**, `DO_RS485_BUF_EN` (`GPIO102`) driven **LOW** | High-bandwidth TAU Tuner Data Services: raw 4-block **RDS / RDS-TMC** groups (`0x01`, including Group `8A` TMC and the **sole RDS Clock Time Group `4A` path on Gen-1**), **HD Radio** Main/Sub Tuner data (`0x02`/`0x03`: LOT station logos/album art, AAS, ServiceInfo, BasicSIS, TuneGetStatus), **Japan FM VICS** (`0x04`), and **HD DSQM** signal quality (`0x05`). |
| **VIP SPI (`VBS_RADIO`)** | `/dev/spidev1.0` (20-byte Renesas VIP MCU bridge, `GPIO42` IRQ; see [`docs/VIP_SPI_MAP.md` §11.2](VIP_SPI_MAP.md#112-tau-radio-rds-radiotext-hd-radio-siriusxm-dab--0x01af)) | Primary tuner control and **analog FM/AM RDS strings**: tune/seek (`0x0192`), direct tune (`0x01A1`), TAU regional/feature config (`0x0195`, **not** frequency/stereo), stereo & Antenna B (`0x0196`), active band/mode/1-based step & 8-char **PSN** (`0x0198`), 12-PID RDS status with **PTY**, **PI**, AF/TP/TA/REG, & `RDS_MESSAGE` trigger (`0x0197` + `0x01B6`), polled 10-chunk **64 B RadioText (`RT`)** (`0x01BB [0xA0, 0x45, val]` → `0x01BC`, `5 + 8×7 + 3 = 64 B`), plus HD Radio (`0x0199`/`0x019A`/`0x01A0`/`0x01BE`), legacy XM (`0x01B7`/`0x018A`/`0x01C1`), and EU/ADR DAB (`0x01D6..0x01E5`). |

**Transport Isolation:** Neither **SiriusXM-HB** (which uses USB CDC-ACM at `460,800 bps` 8N1 on `/dev/ttyACM0`) nor **DAB** (which uses VIP SPI Private CAN) ever touches UART5 RS-485. See [`docs/BOARD_BUS_MAP.md`](BOARD_BUS_MAP.md) for the complete physical bus layout.

**Footgun corrected:** Earlier provisional `mzd-kit` scaffolding assumed UART5 emitted ASCII `PS=...`/`RT=...`/`PTY=...` lines. In reality:
1. UART5 carries **binary SDLP frames** (never ASCII `key=value` lines).
2. Standard analog FM RDS `PS`, `RT`, `PTY`, and `PI` strings are delivered by the TAU over **VIP SPI `VBS_RADIO`**, whereas UART5 SDLP `0x01` carries raw 4-block IEC 62106 groups (primarily TMC Group 8A, plus any other RDS group types forwarded by regional TAU firmware).
3. Both transports converge into the board-agnostic [`mzdd-core::rds`](../mzdd/crates/mzdd-core/src/rds.rs) and [`TunerController`](../mzdd/crates/mzdd-core/src/tuner.rs) (`apply_rds_update` / `push_rds_group`), publishing normalized `EvtTuner` (`0x000B`) events on `/run/mzd/hal.sock` so Guest OSes remain completely insulated from Mazda's dual-bus split.

---

## 2. UART5 RS-485 Physical Layer

- **SoC peripheral:** i.MX6Q `UART5` (`0x021f4000`, IRQ `62`), Linux device `/dev/ttymxc4` (enabled in [`bsp/mazda-gen1/imx6q-mazda-cmu.dts`](../bsp/mazda-gen1/imx6q-mazda-cmu.dts)).
- **RS-485 transceiver direction:** `GPIO4_IO06` (`GPIO102`, `DO_RS485_BUF_EN`) driven **LOW (`0`)** to enable receive mode.
- **Open mode:** Strictly **receive-only** (`O_RDONLY | O_NOCTTY | O_NOFOLLOW | O_CLOEXEC`). The CMU never transmits on UART5.
- **Serial parameters:** Raw mode (`cfmakeraw`), **`500,000 bps` (`B500000`)**, **8N1** (`CS8 | CLOCAL | CREAD`, no parity, 1 stop bit, no hardware/software flow control), flushed on open (`TCSAFLUSH`).

---

## 3. SDLP Link-Layer Framing

Implemented in [`mzdd/crates/mzd-hal-mazda-gen1/src/sdlp.rs`](../mzdd/crates/mzd-hal-mazda-gen1/src/sdlp.rs) (`#![forbid(unsafe_code)]`, zero heap allocations in the streaming RX hot path).

### 3.1 Delimiters & Literal (Non-XOR!) Byte Stuffing

- **Frame separator (`<SEP>`):** `0x7E`.
  - Consecutive `0x7E` bytes (0-length run) are silently ignored as inter-frame idle flags.
- **Escape prefix (`<ESC>`):** `0x7D`.
  - **CRITICAL FOOTGUN vs. PPP/HDLC (RFC 1662):** SDLP uses **literal non-XOR escaping**, NOT XOR-`0x20`:
    - `0x7D 0x7D` → literal `0x7D`
    - `0x7D 0x7E` → literal `0x7E`
    - `0x7D <any other byte>` → **framing error**! The current frame is marked tainted and all bytes are discarded until the next unescaped `0x7E`. (In particular, PPP-style `0x7D 0x5E` is invalid and rejected.)
  - Byte stuffing applies to the **entire unescaped frame** between `<SEP>` delimiters (header, payload, and trailing CRC-16).

### 3.2 Unescaped Frame Layout (`7..=1024 B`)

| Byte Offset | Size | Field | Endianness / Semantics |
| --- | ---: | --- | --- |
| `0` | `1 B` | `msg_id` | Service dispatch ID (`0x01..=0x05`) |
| `1..3` | `2 B` | `total_len` | **`u16` big-endian** — total unescaped frame length including header (`5 B`), payload, and CRC (`2 B`); must equal `7 + payload.len()` and lie in `7..=1024`. |
| `3` | `1 B` | `reserved / flags` | Reserved/flags byte (`0x00` in standard frames; named `flags` in `sdlp.rs`). |
| `4` | `1 B` | `sub_info` | Sub-header / frame info byte (currently exposed as `seq` in `sdlp.rs` pending live-car UART5 TAU trace confirmation). |
| `5 .. total_len-2` | `0..=1017 B` | `payload` | Service-specific binary payload (`payload_len = total_len - 7`). |
| `total_len-2 .. total_len` | `2 B` | `crc16` | **`u16` big-endian** CRC-16/KERMIT computed over unescaped bytes `0 .. total_len-2`. |

### 3.3 Checksum Specification (CRC-16/KERMIT, Big-Endian on Wire)

- **Algorithm:** CRC-16/KERMIT (`poly = 0x1021`, reflected `0x8408`, `init = 0x0000`, `refin = true`, `refout = true`, `xorout = 0x0000`).
- **Standard check vector:** `sdlp_crc16(b"123456789") == 0x2189`.
- **Wire byte order:** **Big-endian** (`[crc >> 8, crc & 0xFF]`), covering unescaped `frame[0 .. total_len - 2]` (excluding `0x7E` delimiters and the 2 CRC bytes themselves).

### 3.4 Fail-Closed Validation & Documented Stock Quirks

1. **Frame length:** Frames shorter than `7 B`, longer than `1024 B`, or where header `total_len != actual_unescaped_len` are rejected and counted in `SdlpStats::length_errors` / `overflow_errors`.
2. **Stock `msg_id = 0x03, payload[0] = 0x04` early drop:** Stock's frame processor short-circuits and drops HD Sub-Tuner AAS (`0x04`) frames before checking frame length or CRC (which can read past short frames in C). `mzd-kit` always validates bounds and CRC-16 first and surfaces valid frames cleanly to typed decoders.
3. **Stock RDS-TMC length mismatch over-read:** Stock logs a warning if `payload.len() != 6 + group_count * 8` and still iterates `group_count` times. `mzd-kit` fails closed with `SdlpPayloadError::LengthMismatch` and never reads out of bounds.

---

## 4. SDLP Service Payloads (`msg_id` `0x01..=0x05`)

### 4.1 `0x01` — RDS-TMC Raw 4-Block Groups

| Payload Offset | Size | Field | Semantics |
| --- | ---: | --- | --- |
| `0..5` | `5 B` | `header` | 5-byte TAU sub-header preserved verbatim for live-car capture inspection. |
| `5` | `1 B` | `group_count` | Number of 8-byte RDS/RBDS groups `N` following (`payload.len() == 6 + N * 8`). |
| `6 + 8*i .. 14 + 8*i` | `8 B` × `N` | `group[i]` | Four `u16` **big-endian** IEC 62106 / NRSC-4-B blocks: `[Block A (PI), Block B, Block C, Block D]`. |

### 4.2 `0x02` (HD Main Tuner) & `0x03` (HD Sub-Tuner)

| Payload Offset | Size | Field | Semantics |
| --- | ---: | --- | --- |
| `0` | `1 B` | `hd_msg_id` | Sub-message ID: `2`=LOT Body, `3`=LOT Header, `4`=AAS Data, `6`=ServiceInfo, `8`=BasicSIS, `9`=TuneGetStatus (other values reserved/no-op). |
| `1` | `1 B` | `reserved` | Unused/reserved byte skipped during sub-header extraction. |
| `2` | `1 B` | `param_a` | Sub-message header parameter byte A. |
| `3` | `1 B` | `param_b` | Sub-message header parameter byte B. |
| `4..6` | `2 B` | `data_len` | **`u16` big-endian** byte length of `data` (`6 + data_len <= payload.len()`). |
| `6 .. 6+data_len` | `data_len B` | `data` | Sub-message body. |

Known sub-message layouts inside `data`:
- **`BasicSIS` (`hd_msg_id == 8`):** `param_count = data[9]`, followed at `data[10..]` by `param_count` TLVs of `[param_type: u8, status: u8, value_len: u8, value: [u8; value_len]]`.
  - `param_type == 0` (`value_len >= 4`): 32-bit big-endian HD Radio **Station ID** (`value[0..4]`).
- **`TuneGetStatus` (`hd_msg_id == 9`):** `mode = data[1]`; `mode == 0` exposes status byte at `data[19]`, `mode == 2` exposes status byte at `data[6]`.
- **`ServiceInfo` (`hd_msg_id == 6`):** `entry_count = data[1]`, entry stream at `data[2..]`.

### 4.3 `0x04` — Japan FM VICS

| Payload Offset | Size | Field | Semantics |
| --- | ---: | --- | --- |
| `0` | `1 B` | `header_b0` | VICS packet type / header byte 0. |
| `1` | `1 B` | `header_b1` | VICS flags / header byte 1. |
| `2..4` | `2 B` | `declared_len` | **`u16` big-endian** VICS body length field. |
| `4..` | variable | `body` | VICS frame payload. |

### 4.4 `0x05` — HD Radio DSQM

| Payload Offset | Size | Field | Semantics |
| --- | ---: | --- | --- |
| `0` | `1 B` | `status` | DSQM status / tuner byte. |
| `1` | `1 B` | `channel_flags` | Bits `[6:0]` (`& 0x7F`) = channel/program index; bit `[7]` (`>> 7`) = MSB flag. |
| `2..4` | `2 B` | `dsqm` | **`u16` big-endian** Digital Signal Quality Metric. |

---

## 5. Board-Agnostic IEC 62106 / NRSC-4-B RDS Decoder (`mzdd-core::rds`)

Implemented in [`mzdd/crates/mzdd-core/src/rds.rs`](../mzdd/crates/mzdd-core/src/rds.rs) (`#![forbid(unsafe_code)]`, zero external crates):
- **PI change & tune/seek isolation:** Switching `PI` (Block A) or invoking `CmdTuneRadio` / `CmdSeekRadio` immediately clears partial `PS`/`RT` buffers and stale `EvtTuner` strings so fragments from two stations can never splice together.
- **Regional PTY tables (`Block B [9:5]`):** Uses **NRSC-4-B (RBDS)** for `VehicleRegion::NorthAmerica` (and `Unknown` fallback, matching `RadioBand::region_grid`) and **IEC 62106 (RDS)** for `VehicleRegion::Europe` / `Japan`.
- **Group 0A/0B (`PS`):** Assembles 4 × 2-byte segments (`Block B [1:0]`, `Block D`) in any order, decodes using the **IEC 62106 Annex E Table E.1 (Basic G0)** character set, and emits `STATION_NAME` once all 4 segments are present.
- **Group 2A/2B (`RT`):** Assembles 64-byte (`2A`: 4 B/seg) or 32-byte (`2B`: 2 B/seg) RadioText, clears on A/B flag (`Block B [4]`) toggles, terminates cleanly on `0x0D` (CR) across received segments only, and emits `RADIO_TEXT`.
- **Group 4A (`CT`):** Pure helper `decode_rds_clock_time` converts 17-bit MJD + UTC hour/minute + signed half-hour local offset with zero opinionated year bounds (not auto-injected into `EvtTimeObservation` until live TAU verification).
- **Group 8A (`TMC`):** Extracts `PI` and `PTY` without touching or corrupting `PS`/`RT` state.

---

## 6. Verification Matrix & Next Live-Car Milestones

| Component | Current Status | Backing Receipt | Needed for `Verified on car` |
| --- | --- | --- | --- |
| SDLP framing, literal `0x7D` escaping, CRC-16/KERMIT, `0x01..0x05` codecs | **Simulator only** (unit + fuzz tested) | `mzdd/crates/mzd-hal-mazda-gen1/src/sdlp.rs` | Live `/dev/ttymxc4` capture on real car with TAU connected |
| IEC 62106 / NRSC-4-B 4-block group decoder (`PS`/`RT`/`PTY`/`CT`/`8A`) | **Simulator only** (unit tested) | `mzdd/crates/mzdd-core/src/rds.rs` | Replay real-car TAU group trace into `mzdd-core` |
| Analog FM RDS `PS`/`RT`/`PTY`/`PI` & HD `SIS`/`PSD` over VIP SPI `VBS_RADIO` | **Documented (not yet wired)** | [`docs/VIP_SPI_MAP.md` §11.2](VIP_SPI_MAP.md#112-tau-radio-rds-radiotext-hd-radio-siriusxm-dab--0x01af) (`#26` / `#8`) | Capture live car VIP SPI `0x0196`/`0x0197`/`0x0198` & `0x01BB`→`0x01BC` frames with TAU tuned to live FM/HD stations |
| Direct tune (`0x01A1`) & seek (`0x0192`) + RSSI/stereo readback | **Verified on bench** (TX encoding only) | `mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs` | Live-car FM/AM tune/seek + signal/stereo readback verification (`#26`) |
