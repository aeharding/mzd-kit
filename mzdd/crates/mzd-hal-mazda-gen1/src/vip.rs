// SPDX-License-Identifier: GPL-3.0-or-later
//! Renesas VIP MCU SPI Protocol (`/dev/spidev1.0`, 4 MHz Mode 3, 20-byte frames),
//! zero-alloc `pread` `GPIO42` IRQ, `DO_WDI` (`GPIO84`), ATOD battery (`0x0080`/`0x0081`),
//! and `HwBusCommand` <-> `VipMessage` translation for Mazda Connect Gen-1.

use mzd_protocol::{
    AudioEqParam, AudioStream, CarKey, IgnitionState, MzdInputEvent, RadioBand, RotaryId,
    VehicleGear, MAX_PLAUSIBLE_BATTERY_MV,
};
use mzdd_core::audio::AMP_MAX_VOLUME;
use mzdd_core::bus::{HwBusCommand, HwBusEvent};
use mzdd_core::tuner::{AM_MIN_KHZ, AM_STEP_KHZ, FM_MIN_KHZ, FM_STEP_KHZ};
use std::collections::VecDeque;

pub const VIP_SPI_DEV: &str = "/dev/spidev1.0";
pub const VIP_SPI_SPEED_HZ: u32 = 4_000_000;
pub const VIP_SPI_MODE: u8 = 3;
pub const VIP_IRQ_GPIO: u32 = 42;
pub const HW_WDI_GPIO: u32 = 84;
pub const HW_WDI_DISABLE_GPIO: u32 = 87;
pub const HW_REVERSE_GPIO: u32 = 43;
pub const HW_RS485_BUF_EN_GPIO: u32 = 102;
pub const HW_ACC_SENSE_GPIO: u32 = 106;
pub const VIP_FRAME_LEN: usize = 20;

pub const FRAME_IDLE: [u8; VIP_FRAME_LEN] = [0u8; VIP_FRAME_LEN];
pub const FRAME_ACK: [u8; VIP_FRAME_LEN] = [
    0xc1, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
pub const FRAME_NACK: [u8; VIP_FRAME_LEN] = [
    0xc2, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

// Core VIP MsgIDs
pub const MSG_SYS_HELLO: u16 = 0x0002;
pub const MSG_HB_RESP: u16 = 0x0030;
pub const MSG_HB_REQ: u16 = 0x0031;
pub const MSG_SYS_POWER_STATE: u16 = 0x0041;
pub const MSG_POWER_HOLD: u16 = 0x0043;
pub const MSG_POWER_MODE: u16 = 0x0044;
pub const MSG_MIC_PWR_EN: u16 = 0x004a;
pub const MSG_CAM_PWR_EN: u16 = 0x004b;
pub const MSG_MAP_NORMAL_MODE: u16 = 0x0050;
pub const MSG_MAP_POWERDOWN_READY: u16 = 0x0051;
pub const MSG_ATOD_REQUEST_1: u16 = 0x0080;
pub const MSG_ATOD_RESPONSE_1: u16 = 0x0081;
pub const MSG_VOLUME_ROTARY_CW: u16 = 0x0084;
pub const MSG_VOLUME_ROTARY_CCW: u16 = 0x0085;
pub const MSG_COMMANDER_ROTARY_CW: u16 = 0x0086;
pub const MSG_COMMANDER_ROTARY_CCW: u16 = 0x0087;
pub const MSG_ALL_BUTTONS_RELEASED: u16 = 0x008a;
pub const MSG_GPIO_STATUS: u16 = 0x00c0;
pub const MSG_CAN_DAY_MODE: u16 = 0x00e0;
pub const MSG_SAFE_SHUTDOWN: u16 = 0x00e1;
pub const MSG_CAN_IGNITION: u16 = 0x00e2;
pub const MSG_WHEEL_SPEED: u16 = 0x0100;
pub const MSG_REVERSE_LAMP: u16 = 0x0118;
pub const MSG_VBS_READY: u16 = 0x0144;
pub const MSG_SPI_COMM_READY: u16 = 0x0160;
pub const MSG_AM_VOLUME_MUTE: u16 = 0x0187;
pub const MSG_AM_AUDIO_SETTINGS: u16 = 0x0189;
pub const MSG_RADIO_TUNE_SEEK: u16 = 0x0192;
pub const MSG_AMP_STATUS_2: u16 = 0x019b;
pub const MSG_AMP_STATUS_1: u16 = 0x019c;
pub const MSG_RADIO_DIRECT_CONTROL: u16 = 0x01a1;
pub const MSG_ENTERTAINMENT_MUTE_STATUS: u16 = 0x01aa;
pub const MSG_AM_SOURCE_SELECT: u16 = 0x01b4;
pub const MSG_AM_SET_LAST_MODE: u16 = 0x0240;
pub const MSG_LAST_MODE_STATUS: u16 = 0x0242;

pub const VBS_CMD_PREFIX: u8 = 0xa0;
pub const ATOD_BATTERY_CHANNEL: u8 = 0x03;

/// Decoded 20-byte VIP SPI message (stack-allocated, zero heap allocations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VipMessage {
    pub msg_id: u16,
    pub len: u8,
    pub payload: [u8; 16],
}

impl VipMessage {
    pub const fn new(msg_id: u16, data: &[u8]) -> Self {
        let mut payload = [0u8; 16];
        let n = if data.len() > 16 { 16 } else { data.len() };
        let mut i = 0;
        while i < n {
            payload[i] = data[i];
            i += 1;
        }
        Self {
            msg_id,
            len: n as u8,
            payload,
        }
    }

    #[inline]
    pub fn payload_slice(&self) -> &[u8] {
        &self.payload[..usize::from(self.len).min(16)]
    }

    pub fn encode(&self) -> [u8; VIP_FRAME_LEN] {
        let mut frame = [0u8; VIP_FRAME_LEN];
        let id_bytes = self.msg_id.to_le_bytes();
        frame[0] = id_bytes[0];
        frame[1] = id_bytes[1];
        let n = usize::from(self.len).min(16);
        frame[2] = n as u8;
        frame[3..3 + n].copy_from_slice(&self.payload[..n]);
        let mut sum: u8 = 0;
        for &b in &frame[..19] {
            sum = sum.wrapping_add(b);
        }
        frame[19] = sum;
        frame
    }

    pub const fn empty(msg_id: u16) -> Self {
        Self::new(msg_id, &[])
    }

    pub const fn ascii_bool(msg_id: u16, enabled: bool) -> Self {
        Self::new(msg_id, &[if enabled { b'1' } else { b'0' }])
    }
}

/// Exact ordered Mazda Gen-1 VIP SPI cold-boot / hot-kexec startup handshake frames
/// (verified against stock `/jci/vim/vim_app` and live bench/vehicle captures):
/// 1. `MSG_HB_RESP` (`0x0030`, empty) — feeds the VIP watchdog first on hot-kexec
/// 2. `MSG_POWER_HOLD` (`0x0043`, `"1"`)
/// 3. `MSG_MAP_NORMAL_MODE` (`0x0050`, `"1"`)
/// 4. `MSG_MAP_POWERDOWN_READY` (`0x0051`, `"0"`)
/// 5. `MSG_SYS_HELLO` (`0x0002`, empty)
/// 6. `MSG_SPI_COMM_READY` (`0x0160`, empty)
pub const fn startup_handshake_messages() -> [VipMessage; 6] {
    [
        VipMessage::empty(MSG_HB_RESP),
        VipMessage::ascii_bool(MSG_POWER_HOLD, true),
        VipMessage::ascii_bool(MSG_MAP_NORMAL_MODE, true),
        VipMessage::ascii_bool(MSG_MAP_POWERDOWN_READY, false),
        VipMessage::empty(MSG_SYS_HELLO),
        VipMessage::empty(MSG_SPI_COMM_READY),
    ]
}

/// Translate a board-neutral [`HwBusCommand`] into its exact Mazda Gen-1 20-byte [`VipMessage`].
pub fn encode_hw_command(cmd: HwBusCommand) -> VipMessage {
    match cmd {
        HwBusCommand::PowerHold(en) => VipMessage::ascii_bool(MSG_POWER_HOLD, en),
        HwBusCommand::MicPower(en) => VipMessage::ascii_bool(MSG_MIC_PWR_EN, en),
        HwBusCommand::CameraPower(en) => VipMessage::ascii_bool(MSG_CAM_PWR_EN, en),
        HwBusCommand::NormalMode => VipMessage::ascii_bool(MSG_MAP_NORMAL_MODE, true),
        HwBusCommand::PowerdownReady => VipMessage::ascii_bool(MSG_MAP_POWERDOWN_READY, true),
        HwBusCommand::TauMute { muted, mute_type } => VipMessage::new(
            MSG_AM_VOLUME_MUTE,
            &[
                VBS_CMD_PREFIX,
                0x24,
                if muted { 0x02 } else { 0x01 },
                mute_type,
            ],
        ),
        HwBusCommand::TauVolume(level) => VipMessage::new(
            MSG_AM_VOLUME_MUTE,
            &[VBS_CMD_PREFIX, 0x25, level.min(AMP_MAX_VOLUME)],
        ),
        HwBusCommand::TauSourceSelect { new_src, old_src } => VipMessage::new(
            MSG_AM_SOURCE_SELECT,
            &[VBS_CMD_PREFIX, 0x68, new_src, old_src],
        ),
        HwBusCommand::TauNaviInterrupt(active) => VipMessage::new(
            MSG_AM_VOLUME_MUTE,
            &[VBS_CMD_PREFIX, 0x4d, if active { 0x03 } else { 0x01 }, 0x01],
        ),
        HwBusCommand::TauSetLastMode {
            active,
            prev,
            broadcast,
        } => VipMessage::new(MSG_AM_SET_LAST_MODE, &[active, prev, broadcast]),
        HwBusCommand::TauEq { param, value } => {
            let (pid, wire_val) = match param {
                AudioEqParam::Bass => (0x2c, (value + 6).clamp(0, 12) as u8),
                AudioEqParam::Treble => (0x2e, (value + 6).clamp(0, 12) as u8),
                AudioEqParam::Fade => (0x30, (value + 8).clamp(0, 16) as u8),
                AudioEqParam::Balance => (0x32, (value + 8).clamp(0, 16) as u8),
                AudioEqParam::SpeedVolume => (0x34, value.clamp(0, 7) as u8),
                AudioEqParam::Centerpoint => (0x83, u8::from(value != 0)),
                AudioEqParam::Audiopilot => (0x84, u8::from(value != 0)),
            };
            VipMessage::new(MSG_AM_AUDIO_SETTINGS, &[VBS_CMD_PREFIX, pid, wire_val])
        }
        HwBusCommand::RadioDirectTune { band, freq_khz } => {
            let (step, sub_band) = match band {
                RadioBand::Fm => (
                    ((freq_khz.saturating_sub(FM_MIN_KHZ)) / FM_STEP_KHZ) as u16,
                    0x01u8,
                ),
                RadioBand::Am => (
                    ((freq_khz.saturating_sub(AM_MIN_KHZ)) / AM_STEP_KHZ) as u16,
                    0x00u8,
                ),
            };
            let [slo, shi] = step.to_le_bytes();
            VipMessage::new(
                MSG_RADIO_DIRECT_CONTROL,
                &[VBS_CMD_PREFIX, 0x09, slo, shi, 0, 0, 0, sub_band],
            )
        }
        HwBusCommand::RadioSeek { up } => VipMessage::new(
            MSG_RADIO_TUNE_SEEK,
            &[VBS_CMD_PREFIX, 0x03, if up { 0x01 } else { 0x02 }],
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VipFrame {
    Idle,
    Ack,
    Nack,
    Data(VipMessage),
    InvalidChecksum,
}

impl VipFrame {
    pub fn decode(raw: &[u8; VIP_FRAME_LEN]) -> Self {
        if raw[0] == 0x00 && raw[1] == 0x00 && raw[2] == 0x00 {
            return Self::Idle;
        }
        if raw[0] == 0xc1 && raw[1] == 0x03 {
            return Self::Ack;
        }
        if raw[0] == 0xc2 && raw[1] == 0x03 {
            return Self::Nack;
        }
        let mut sum: u8 = 0;
        for &b in &raw[..19] {
            sum = sum.wrapping_add(b);
        }
        if sum != raw[19] {
            return Self::InvalidChecksum;
        }
        let msg_id = u16::from_le_bytes([raw[0], raw[1]]) & 0x03ff;
        let len = raw[2].min(16);
        let mut payload = [0u8; 16];
        payload[..usize::from(len)].copy_from_slice(&raw[3..3 + usize::from(len)]);
        Self::Data(VipMessage {
            msg_id,
            len,
            payload,
        })
    }
}

pub fn parse_continuation_pid_mask(data: &[u8]) -> Option<(u16, usize)> {
    let b0 = *data.first()?;
    if (b0 & 0x80) != 0 {
        let b1 = *data.get(1)?;
        Some((u16::from(b0 & 0x7f) | (u16::from(b1 & 0x7f) << 7), 2))
    } else {
        Some((u16::from(b0 & 0x7f), 1))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AmpStatus2 {
    pub sw_mute: Option<bool>,
    pub bthf_vol_active: Option<bool>,
    pub ringtone_vol_active: Option<bool>,
    pub navi_vol_active: Option<bool>,
    pub volume: Option<u8>,
}

impl AmpStatus2 {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        let mut out = Self::default();
        for bit in 0u16..12 {
            if (mask & (1u16 << bit)) != 0 {
                let val = *payload.get(idx)?;
                idx += 1;
                match bit {
                    1 => out.sw_mute = Some(val != 0),
                    5 => out.bthf_vol_active = Some(val != 0),
                    6 => out.ringtone_vol_active = Some(val != 0),
                    7 => out.navi_vol_active = Some(val != 0),
                    11 => out.volume = Some(val.min(AMP_MAX_VOLUME)),
                    _ => {}
                }
            }
        }
        Some(out)
    }

    pub const fn resolve_stream(&self) -> AudioStream {
        if matches!(self.navi_vol_active, Some(true)) {
            AudioStream::Nav
        } else if matches!(self.bthf_vol_active, Some(true)) {
            AudioStream::Call
        } else if matches!(self.ringtone_vol_active, Some(true)) {
            AudioStream::Voice
        } else {
            AudioStream::Media
        }
    }
}

pub fn decode_amp_status_1_bose(payload: &[u8]) -> Option<bool> {
    let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
    for bit in 0u16..8 {
        if (mask & (1u16 << bit)) != 0 {
            let val = *payload.get(idx)?;
            idx += 1;
            if bit == 2 {
                return Some(val == 1);
            }
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtodCalibration {
    pub msg_id: u16,
    pub byte_offset: u8,
    pub scale_num: u32,
    pub scale_den: u32,
    pub offset_mv: i32,
}

impl Default for AtodCalibration {
    fn default() -> Self {
        // Two-point DPS-150 bench-verified Mazda Gen-1 CMU calibration
        // (matching `bsp/mazda-gen1/atod-calibration.json`: 18.367 mV/LSB + 186 mV).
        Self {
            msg_id: MSG_ATOD_RESPONSE_1,
            byte_offset: 0,
            scale_num: 18_367,
            scale_den: 1_000,
            offset_mv: 186,
        }
    }
}

impl AtodCalibration {
    pub fn decode_mv(&self, msg: &VipMessage) -> Option<u16> {
        if msg.msg_id != self.msg_id || self.scale_den == 0 {
            return None;
        }
        let p = msg.payload_slice();
        let off = usize::from(self.byte_offset);
        let lo = *p.get(off)?;
        let hi = *p.get(off + 1)?;
        let raw = u16::from_le_bytes([lo, hi]);
        if raw == 0 || raw == 0xffff {
            return None;
        }
        let den = u64::from(self.scale_den);
        let scaled = ((u64::from(raw) * u64::from(self.scale_num) + den / 2) / den) as i64
            + i64::from(self.offset_mv);
        if scaled < 5_000 || scaled > i64::from(MAX_PLAUSIBLE_BATTERY_MV) {
            return None;
        }
        Some(scaled as u16)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DoorUnlockRule {
    pub msg_id: u16,
    pub byte_offset: u8,
    pub mask: u8,
}

impl DoorUnlockRule {
    pub fn matches(&self, msg: &VipMessage) -> bool {
        if msg.msg_id != self.msg_id || self.mask == 0 {
            return false;
        }
        msg.payload_slice()
            .get(usize::from(self.byte_offset))
            .is_some_and(|&b| (b & self.mask) != 0)
    }
}

/// Per-IRQ Renesas VIP SPI wire framer replicating `IUC_SPI_ReTransmission`:
/// - Exactly one 20-byte full-duplex transfer per `GPIO42` falling-edge IRQ
/// - Sends `FRAME_ACK` / `FRAME_NACK` on the NEXT IRQ after RX `Data` / `InvalidChecksum`
/// - Retries unacknowledged TX data once before advancing `in_flight`
/// - Tracks `vip_link_ready` once VIP returns `Ack` or `Data`.
#[derive(Debug, Default)]
pub struct VipSpiFramer {
    tx_ctrl_kind: u8, // 0=normal, 1=ACK, 2=NACK
    awaiting_ack: bool,
    in_flight: Option<VipMessage>,
    send_count: u8,
    tx_queue: VecDeque<VipMessage>,
    vip_link_ready: bool,
}

impl VipSpiFramer {
    pub fn new() -> Self {
        Self {
            tx_queue: VecDeque::with_capacity(64),
            ..Self::default()
        }
    }

    pub fn enqueue(&mut self, msg: VipMessage) {
        if self.tx_queue.len() < 64 {
            self.tx_queue.push_back(msg);
        }
    }

    pub fn enqueue_startup_handshake(&mut self) {
        for msg in startup_handshake_messages() {
            self.enqueue(msg);
        }
    }

    pub fn tx_queue_len(&self) -> usize {
        self.tx_queue.len() + usize::from(self.in_flight.is_some())
    }

    pub const fn is_link_ready(&self) -> bool {
        self.vip_link_ready
    }

    /// Build the 20-byte TX buffer for the next VIP `GPIO42` IRQ transfer.
    pub fn next_tx_frame(&mut self) -> ([u8; VIP_FRAME_LEN], bool) {
        if self.tx_ctrl_kind == 1 {
            return (FRAME_ACK, false);
        }
        if self.tx_ctrl_kind == 2 {
            return (FRAME_NACK, false);
        }
        if !self.awaiting_ack {
            if self.in_flight.is_none() {
                if let Some(msg) = self.tx_queue.pop_front() {
                    self.in_flight = Some(msg);
                    self.send_count = 0;
                }
            }
            if let Some(ref msg) = self.in_flight {
                return (msg.encode(), true);
            }
        }
        (FRAME_IDLE, false)
    }

    /// Decode the 20-byte RX buffer from `SPI_IOC_MESSAGE(1)` and advance ACK/retry state.
    pub fn on_rx_frame(&mut self, raw: &[u8; VIP_FRAME_LEN], sent_data: bool) -> VipFrame {
        let decoded = VipFrame::decode(raw);
        let pop_in_flight = self.awaiting_ack
            && self.in_flight.is_some()
            && (matches!(decoded, VipFrame::Ack) || self.send_count > 1);

        match decoded {
            VipFrame::Idle | VipFrame::Nack => {
                self.tx_ctrl_kind = 0;
            }
            VipFrame::Ack => {
                self.vip_link_ready = true;
                self.tx_ctrl_kind = 0;
            }
            VipFrame::InvalidChecksum => {
                self.tx_ctrl_kind = 2; // send NACK next IRQ
            }
            VipFrame::Data(_) => {
                self.vip_link_ready = true;
                self.tx_ctrl_kind = 1; // send ACK next IRQ
            }
        }

        if sent_data {
            self.awaiting_ack = true;
            self.send_count = self.send_count.saturating_add(1);
        } else {
            self.awaiting_ack = false;
        }

        if pop_in_flight {
            self.in_flight = None;
            self.send_count = 0;
        }

        decoded
    }
}

/// Stateful Renesas VIP SPI protocol decoder producing board-neutral [`HwBusEvent`]s.
#[derive(Debug)]
pub struct VipLinkState {
    pub tx_queue: VecDeque<VipMessage>,
    pressed_buttons: Vec<CarKey>,
    atod_cal: AtodCalibration,
    door_rule: Option<DoorUnlockRule>,
    input_seq: u32,
}

impl Default for VipLinkState {
    fn default() -> Self {
        Self::new()
    }
}

impl VipLinkState {
    pub fn new() -> Self {
        Self {
            tx_queue: VecDeque::with_capacity(32),
            pressed_buttons: Vec::with_capacity(8),
            atod_cal: AtodCalibration::default(),
            door_rule: None,
            input_seq: 0,
        }
    }

    pub fn enqueue(&mut self, msg: VipMessage) {
        if self.tx_queue.len() >= 64 {
            let _ = self.tx_queue.pop_front();
        }
        self.tx_queue.push_back(msg);
    }

    pub fn enqueue_startup_handshake(&mut self) {
        for msg in startup_handshake_messages() {
            self.enqueue(msg);
        }
    }

    pub fn next_tx_frame(&mut self) -> Option<VipMessage> {
        self.tx_queue.pop_front()
    }

    fn next_seq(&mut self) -> u32 {
        self.input_seq = self.input_seq.wrapping_add(1);
        self.input_seq
    }

    pub fn handle_rx(&mut self, msg: VipMessage, now_ms: u64) -> Vec<HwBusEvent> {
        let mut out = Vec::new();
        if let Some(rule) = self.door_rule {
            if rule.matches(&msg) {
                out.push(HwBusEvent::DoorUnlockWake);
            }
        }
        if let Some(mv) = self.atod_cal.decode_mv(&msg) {
            out.push(HwBusEvent::BatteryMv(mv));
        }

        let p = msg.payload_slice();
        match msg.msg_id {
            MSG_SYS_HELLO => {
                // Mirror vim_app / GpioChip.ko: reply with SPI Comm Ready (0x0160) + Mic enable;
                // never echo MSG_SYS_HELLO back or disturb active CameraPowerPolicy.
                self.enqueue(VipMessage::empty(MSG_SPI_COMM_READY));
                self.enqueue(VipMessage::ascii_bool(MSG_MIC_PWR_EN, true));
                out.push(HwBusEvent::BusHello);
            }
            MSG_HB_REQ => {
                self.enqueue(VipMessage::new(MSG_HB_RESP, &[]));
                out.push(HwBusEvent::HeartbeatRequest);
            }
            MSG_VBS_READY => out.push(HwBusEvent::VbsReady),
            MSG_SYS_POWER_STATE | MSG_POWER_MODE => {
                if p.first().copied() == Some(0x02) {
                    out.push(HwBusEvent::AccChanged(false));
                } else if p.first().copied() == Some(0x01) {
                    out.push(HwBusEvent::AccChanged(true));
                }
            }
            MSG_SAFE_SHUTDOWN => out.push(HwBusEvent::SafeShutdown),
            MSG_CAN_IGNITION => {
                if let Some(&b0) = p.first() {
                    let ign = match b0 & 0x03 {
                        0 => IgnitionState::Off,
                        1 => IgnitionState::Acc,
                        2 => IgnitionState::Run,
                        _ => IgnitionState::Start,
                    };
                    // Emit IgnitionChanged ONLY — never synthesize AccChanged(false) from
                    // 0x00e2 = [0x00] (ACC-only mode / bench CMU without CAN keeps ACC ON).
                    out.push(HwBusEvent::IgnitionChanged(ign));
                }
            }
            MSG_CAN_DAY_MODE => {
                if let Some(&b0) = p.first() {
                    out.push(HwBusEvent::Illumination {
                        night_mode: (b0 & 0x01) != 0,
                        dimmer_level: p.get(1).copied().unwrap_or(0),
                    });
                }
            }
            MSG_REVERSE_LAMP => {
                if let Some(&b1) = p.get(1).or_else(|| p.first()) {
                    out.push(HwBusEvent::ReverseRaw((b1 & 0x01) != 0));
                }
            }
            MSG_GPIO_STATUS => {
                // Verified live Mazda Gen-1 `0x00c0` layout: byte[1]=cam_pg, byte[3]=reverse.
                if let Some(&rev) = p.get(3) {
                    out.push(HwBusEvent::ReverseRaw(rev == 1));
                }
            }
            MSG_WHEEL_SPEED => {
                if p.len() >= 2 {
                    let speed_kph_x10 = u16::from_le_bytes([p[0], p[1]]);
                    let gear = match p.get(2).copied().unwrap_or(0) {
                        1 => VehicleGear::Park,
                        2 => VehicleGear::Reverse,
                        3 => VehicleGear::Neutral,
                        4 => VehicleGear::Drive,
                        5 => VehicleGear::Low,
                        _ => VehicleGear::Unknown,
                    };
                    out.push(HwBusEvent::WheelSpeed {
                        speed_kph_x10,
                        gear,
                    });
                }
            }
            MSG_AMP_STATUS_2 => {
                if let Some(st) = AmpStatus2::decode(p) {
                    out.push(HwBusEvent::AmpVolumeStatus {
                        stream: st.resolve_stream(),
                        volume: st.volume,
                        sw_mute: st.sw_mute,
                    });
                }
            }
            MSG_AMP_STATUS_1 => {
                if let Some(bose_amp) = decode_amp_status_1_bose(p) {
                    out.push(HwBusEvent::AmpTrim { bose_amp });
                }
            }
            MSG_ENTERTAINMENT_MUTE_STATUS => {
                if let Some(&b0) = p.first() {
                    if b0 == 0x01 || b0 == 0x02 {
                        out.push(HwBusEvent::EntertainmentMute(b0 == 0x02));
                    }
                }
            }
            MSG_LAST_MODE_STATUS => {
                if p.len() >= 5 {
                    out.push(HwBusEvent::LastMode {
                        ent_muted: p[0] == 0x02,
                        active_src: p[1],
                        prev_src: p[2],
                        broadcast_src: p[3],
                        current_src: p[4],
                    });
                }
            }
            MSG_VOLUME_ROTARY_CW
            | MSG_VOLUME_ROTARY_CCW
            | MSG_COMMANDER_ROTARY_CW
            | MSG_COMMANDER_ROTARY_CCW => {
                let steps = i16::from(p.first().copied().unwrap_or(1).clamp(1, 16));
                let (id, delta) = match msg.msg_id {
                    MSG_VOLUME_ROTARY_CW => (RotaryId::Volume, steps),
                    MSG_VOLUME_ROTARY_CCW => (RotaryId::Volume, -steps),
                    MSG_COMMANDER_ROTARY_CW => (RotaryId::Commander, steps),
                    _ => (RotaryId::Commander, -steps),
                };
                let seq = self.next_seq();
                out.push(HwBusEvent::Input(MzdInputEvent::rotary(
                    now_ms as u32,
                    id,
                    delta,
                    seq,
                )));
            }
            MSG_ALL_BUTTONS_RELEASED => {
                let released = std::mem::take(&mut self.pressed_buttons);
                for key in released {
                    let seq = self.next_seq();
                    out.push(HwBusEvent::Input(MzdInputEvent::button(
                        now_ms as u32,
                        key,
                        false,
                        seq,
                    )));
                }
            }
            0x008b..=0x00bb => {
                if let Some(key) = map_vip_switch_msgid(msg.msg_id) {
                    let pressed = p.first().copied().unwrap_or(1) != 0;
                    if pressed {
                        if !self.pressed_buttons.contains(&key) && self.pressed_buttons.len() < 24 {
                            self.pressed_buttons.push(key);
                            let seq = self.next_seq();
                            out.push(HwBusEvent::Input(MzdInputEvent::button(
                                now_ms as u32,
                                key,
                                true,
                                seq,
                            )));
                        }
                    } else if let Some(pos) = self.pressed_buttons.iter().position(|&k| k == key) {
                        self.pressed_buttons.remove(pos);
                        let seq = self.next_seq();
                        out.push(HwBusEvent::Input(MzdInputEvent::button(
                            now_ms as u32,
                            key,
                            false,
                            seq,
                        )));
                    }
                }
            }
            _ => {}
        }
        out
    }
}

/// Live-verified Mazda Gen-1 SW1..SW4 resistor-ladder MsgID map (fault IDs stay `None`).
pub const fn map_vip_switch_msgid(msg_id: u16) -> Option<CarKey> {
    match msg_id {
        0x008b => Some(CarKey::SwcVolDown),
        0x008c => Some(CarKey::SwcVolUp),
        0x008d => Some(CarKey::SwcTrackNext),
        0x008e => Some(CarKey::SwcTrackPrev),
        0x008f => Some(CarKey::Music),
        0x0090 => Some(CarKey::SwcMute),
        0x0098 => Some(CarKey::SwcVoice),
        0x0099 => Some(CarKey::SwcCallAnswer),
        0x009a => Some(CarKey::SwcCallHangup),
        0x009b => Some(CarKey::Back),
        0x009d => Some(CarKey::CommanderUp),
        0x009e => Some(CarKey::CommanderPush),
        0x009f => Some(CarKey::CommanderDown),
        0x00a0 => Some(CarKey::CommanderLeft),
        0x00a1 => Some(CarKey::CommanderRight),
        0x00a7 => Some(CarKey::Music),
        0x00a8 => Some(CarKey::Nav),
        0x00aa => Some(CarKey::CommanderUp),
        0x00ab => Some(CarKey::CommanderPush),
        0x00ac => Some(CarKey::CommanderDown),
        0x00ad => Some(CarKey::CommanderLeft),
        0x00ae => Some(CarKey::CommanderRight),
        0x00b2 => Some(CarKey::Home),
        0x00b3 => Some(CarKey::Back),
        0x00b4 => Some(CarKey::Nav),
        0x00b5 => Some(CarKey::Music),
        0x00b6 => Some(CarKey::Favorites),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;
    use mzdd_core::HalError;
    use std::fs::{self, File, OpenOptions};
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::path::PathBuf;
    use std::thread;
    use std::time::{Duration, Instant};

    const SPI_IOC_WR_MODE: libc::c_ulong = 0x4001_6b01;
    const SPI_IOC_WR_BITS_PER_WORD: libc::c_ulong = 0x4001_6b03;
    const SPI_IOC_WR_MAX_SPEED_HZ: libc::c_ulong = 0x4004_6b04;
    const SPI_IOC_MESSAGE_1: libc::c_ulong = 0x4020_6b00;

    #[repr(C)]
    #[derive(Default)]
    struct SpiIocTransfer {
        tx_buf: u64,
        rx_buf: u64,
        len: u32,
        speed_hz: u32,
        delay_usecs: u16,
        bits_per_word: u8,
        cs_change: u8,
        tx_nbits: u8,
        rx_nbits: u8,
        word_delay_usecs: u8,
        pad: u8,
    }

    /// Zero-allocation 1-syscall sysfs GPIO read via `pread(fd, buf, 2, 0)`.
    #[inline]
    pub fn pread_gpio_bool(fd: RawFd) -> Option<bool> {
        let mut buf = [0u8; 2];
        let n = unsafe { libc::pread(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
        if n <= 0 {
            return None;
        }
        match buf[0] {
            b'1' => Some(true),
            b'0' => Some(false),
            _ => None,
        }
    }

    pub fn open_gpio_input_file(gpio: u32) -> Option<File> {
        let dir = PathBuf::from(format!("/sys/class/gpio/gpio{gpio}"));
        if !dir.exists() {
            let _ = fs::write("/sys/class/gpio/export", format!("{gpio}\n"));
        }
        let _ = fs::write(dir.join("direction"), "in\n");
        File::open(dir.join("value")).ok()
    }

    pub fn open_gpio_falling_irq(gpio: u32) -> Option<File> {
        let dir = PathBuf::from(format!("/sys/class/gpio/gpio{gpio}"));
        if !dir.exists() {
            let _ = fs::write("/sys/class/gpio/export", format!("{gpio}\n"));
        }
        fs::write(dir.join("direction"), "in\n").ok()?;
        let _ = fs::write(dir.join("active_low"), "0\n");
        fs::write(dir.join("edge"), "falling\n").ok()?;
        let file = File::open(dir.join("value")).ok()?;
        let _ = pread_gpio_bool(file.as_raw_fd()); // clear initial pending edge
        Some(file)
    }

    pub fn probe_acc_on() -> bool {
        match open_gpio_input_file(HW_ACC_SENSE_GPIO).and_then(|f| pread_gpio_bool(f.as_raw_fd())) {
            Some(raw_high) => !raw_high,
            None => true,
        }
    }

    pub fn probe_reverse_gpio() -> bool {
        open_gpio_input_file(HW_REVERSE_GPIO)
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
            .unwrap_or(false)
    }

    /// Hardware `DO_WDI` (`GPIO84`) watchdog kicker (`300 us` high pulse every `400 ms`).
    pub struct WdiKicker {
        value_path: PathBuf,
        last_kick: Option<Instant>,
        seq: u32,
    }

    impl WdiKicker {
        pub fn open() -> Self {
            let dir = PathBuf::from(format!("/sys/class/gpio/gpio{HW_WDI_GPIO}"));
            if !dir.exists() {
                let _ = fs::write("/sys/class/gpio/export", format!("{HW_WDI_GPIO}\n"));
            }
            let _ = fs::write(dir.join("direction"), "out\n");
            let value_path = dir.join("value");
            let mut k = Self {
                value_path,
                last_kick: None,
                seq: 0,
            };
            let _ = k.kick_if_due();
            k
        }

        pub fn kick_if_due(&mut self) -> Option<u32> {
            let due = self.last_kick.map_or(true, |t| {
                t.elapsed() >= Duration::from_millis(u64::from(mzd_protocol::WDI_PERIOD_MS))
            });
            if !due {
                return None;
            }
            let _ = fs::write(&self.value_path, "1\n");
            thread::sleep(Duration::from_micros(300));
            let _ = fs::write(&self.value_path, "0\n");
            self.last_kick = Some(Instant::now());
            self.seq = self.seq.wrapping_add(1);
            Some(self.seq)
        }
    }

    /// Full-duplex 20-byte Linux `/dev/spidev1.0` VIP SPI bus with interrupt-driven `GPIO42`
    /// falling-edge `poll(POLLPRI)` + zero-alloc `pread` fallback (`cs_change = 0`).
    pub struct VipSpiBus {
        file: File,
        irq_file: Option<File>,
        has_edge_irq: bool,
    }

    impl VipSpiBus {
        pub fn open(dev: &str, irq_gpio: u32) -> Result<Self, HalError> {
            let file = OpenOptions::new().read(true).write(true).open(dev)?;
            let fd = file.as_raw_fd();
            let mode = VIP_SPI_MODE;
            let bpw: u8 = 8;
            let speed = VIP_SPI_SPEED_HZ;
            unsafe {
                if libc::ioctl(fd, SPI_IOC_WR_MODE as _, &mode) < 0 {
                    return Err(HalError::Io(std::io::Error::last_os_error()));
                }
                if libc::ioctl(fd, SPI_IOC_WR_BITS_PER_WORD as _, &bpw) < 0 {
                    return Err(HalError::Io(std::io::Error::last_os_error()));
                }
                if libc::ioctl(fd, SPI_IOC_WR_MAX_SPEED_HZ as _, &speed) < 0 {
                    return Err(HalError::Io(std::io::Error::last_os_error()));
                }
            }
            let (irq_file, has_edge_irq) = match open_gpio_falling_irq(irq_gpio) {
                Some(f) => (Some(f), true),
                None => (open_gpio_input_file(irq_gpio), false),
            };
            Ok(Self {
                file,
                irq_file,
                has_edge_irq,
            })
        }

        #[inline]
        pub fn is_irq_low(&self) -> bool {
            self.irq_file
                .as_ref()
                .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
                .map(|high| !high)
                .unwrap_or(false)
        }

        /// Wait for VIP falling-edge IRQ on `GPIO42` (`poll(POLLPRI | POLLERR)` up to `timeout_ms`).
        ///
        /// Falls back to bounded 4 ms `is_irq_low()` polling if sysfs edge interrupts are
        /// unavailable (`!has_edge_irq`), and requires `POLLPRI` when `poll()` returns `> 0` so
        /// `POLLERR`/`POLLNVAL` without `POLLPRI` can never spin at 100% CPU.
        pub fn wait_irq(&self, timeout_ms: i32) -> bool {
            let Some(ref f) = self.irq_file else {
                thread::sleep(Duration::from_millis(timeout_ms.max(1) as u64));
                return false;
            };
            if !self.has_edge_irq {
                let wait_ms = (timeout_ms.max(1) as u64).min(4);
                thread::sleep(Duration::from_millis(wait_ms));
                return self.is_irq_low();
            }
            let mut pfd = libc::pollfd {
                fd: f.as_raw_fd(),
                events: libc::POLLPRI | libc::POLLERR,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc > 0 {
                let _ = pread_gpio_bool(f.as_raw_fd());
                if (pfd.revents & libc::POLLPRI) != 0 {
                    return true;
                }
                // Unexpected POLLERR/POLLNVAL without POLLPRI: avoid 100% CPU busy-spin.
                thread::sleep(Duration::from_millis(4));
                return self.is_irq_low();
            }
            if rc == 0 {
                return self.is_irq_low();
            }
            thread::sleep(Duration::from_millis(1));
            false
        }

        pub fn transfer(
            &mut self,
            tx: &[u8; VIP_FRAME_LEN],
        ) -> Result<[u8; VIP_FRAME_LEN], HalError> {
            let mut rx = [0u8; VIP_FRAME_LEN];
            let xfer = SpiIocTransfer {
                tx_buf: tx.as_ptr() as usize as u64,
                rx_buf: rx.as_mut_ptr() as usize as u64,
                len: VIP_FRAME_LEN as u32,
                speed_hz: VIP_SPI_SPEED_HZ,
                bits_per_word: 8,
                // Mainline Linux spidev: cs_change=0 deasserts CS cleanly after each 20-byte frame!
                cs_change: 0,
                ..Default::default()
            };
            let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), SPI_IOC_MESSAGE_1 as _, &xfer) };
            if rc < 0 {
                return Err(HalError::Io(std::io::Error::last_os_error()));
            }
            Ok(rx)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vip_frame_codec_command_encoder_and_switch_map() {
        let msg = encode_hw_command(HwBusCommand::CameraPower(true));
        assert_eq!(msg.msg_id, MSG_CAM_PWR_EN);
        assert_eq!(msg.payload_slice(), b"1");
        let wire = msg.encode();
        assert_eq!(VipFrame::decode(&wire), VipFrame::Data(msg));
        let mut bad = wire;
        bad[19] ^= 0x01;
        assert_eq!(VipFrame::decode(&bad), VipFrame::InvalidChecksum);

        let eq = encode_hw_command(HwBusCommand::TauEq {
            param: AudioEqParam::Bass,
            value: 2,
        });
        assert_eq!(eq.msg_id, MSG_AM_AUDIO_SETTINGS);
        assert_eq!(eq.payload_slice(), &[0xa0, 0x2c, 8]);

        assert_eq!(map_vip_switch_msgid(0x00b3), Some(CarKey::Back));
        assert_eq!(map_vip_switch_msgid(0x00a8), Some(CarKey::Nav));
        assert_eq!(map_vip_switch_msgid(0x0095), None);
    }

    #[test]
    fn vip_startup_handshake_atod_channel3_poll_and_framer_ack_cycle() {
        let mut framer = VipSpiFramer::new();
        framer.enqueue_startup_handshake();
        assert_eq!(framer.tx_queue_len(), 6);
        assert!(!framer.is_link_ready());

        // Exact cold-boot handshake order: HB_RESP, POWER_HOLD("1"), NORMAL_MODE("1"),
        // POWERDOWN_READY("0"), SYS_HELLO, SPI_COMM_READY.
        let expected: [(u16, &[u8]); 6] = [
            (MSG_HB_RESP, &[]),
            (MSG_POWER_HOLD, b"1"),
            (MSG_MAP_NORMAL_MODE, b"1"),
            (MSG_MAP_POWERDOWN_READY, b"0"),
            (MSG_SYS_HELLO, &[]),
            (MSG_SPI_COMM_READY, &[]),
        ];
        for (exp_id, exp_payload) in expected {
            let (tx, sent_data) = framer.next_tx_frame();
            assert!(sent_data);
            assert_eq!(
                VipFrame::decode(&tx),
                VipFrame::Data(VipMessage::new(exp_id, exp_payload))
            );
            assert_eq!(framer.on_rx_frame(&FRAME_IDLE, sent_data), VipFrame::Idle);

            let (tx2, sent2) = framer.next_tx_frame();
            assert!(!sent2);
            assert_eq!(tx2, FRAME_IDLE);
            assert_eq!(framer.on_rx_frame(&FRAME_ACK, sent2), VipFrame::Ack);
            assert!(framer.is_link_ready());
        }
        assert_eq!(framer.tx_queue_len(), 0);

        // Bench-verified 12 V battery ADC channel poll: MSG_ATOD_REQUEST_1 (0x0080) with [0x03]
        // -> VIP responds with 0x0081 raw ADC count -> ~13.80 V
        let atod_req = VipMessage::new(MSG_ATOD_REQUEST_1, &[ATOD_BATTERY_CHANNEL]);
        assert_eq!(atod_req.payload_slice(), &[ATOD_BATTERY_CHANNEL]);
        framer.enqueue(atod_req);
        let (tx_atod, sent_atod) = framer.next_tx_frame();
        assert!(sent_atod);
        assert_eq!(VipFrame::decode(&tx_atod), VipFrame::Data(atod_req));

        // VIP sends 0x0081 with raw LE u16 = 741 (741 * 18367 / 1000 + 186 = 13796 mV)
        let rx_atod_msg = VipMessage::new(MSG_ATOD_RESPONSE_1, &741u16.to_le_bytes());
        let decoded = framer.on_rx_frame(&rx_atod_msg.encode(), sent_atod);
        assert_eq!(decoded, VipFrame::Data(rx_atod_msg));
        // Next IRQ must transmit FRAME_ACK!
        let (ack_wire, ack_sent_data) = framer.next_tx_frame();
        assert!(!ack_sent_data);
        assert_eq!(ack_wire, FRAME_ACK);

        let mut link = VipLinkState::new();
        let evs = link.handle_rx(rx_atod_msg, 5_000);
        assert_eq!(evs, vec![HwBusEvent::BatteryMv(13_796)]);

        // VIP 0x00e2 = [0x00] (ACC-only / bench no-CAN) must emit IgnitionChanged(Off) ONLY,
        // never a synthetic AccChanged(false)!
        let ign_off = VipMessage::new(MSG_CAN_IGNITION, &[0x00]);
        assert_eq!(
            link.handle_rx(ign_off, 5_100),
            vec![HwBusEvent::IgnitionChanged(IgnitionState::Off)]
        );
    }
}
