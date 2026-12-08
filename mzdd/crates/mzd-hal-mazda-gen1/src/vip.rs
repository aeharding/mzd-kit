// SPDX-License-Identifier: GPL-3.0-or-later
//! Renesas VIP MCU SPI Protocol (`/dev/spidev1.0`, 4 MHz Mode 3, 20-byte frames),
//! `DO_WDI` hardware watchdog (`GPIO84`), smart camera power (`0x004b`), ATOD 12 V battery
//! monitor (`0x0080`/`0x0081`), and `Back + Nav` `5.0 s` hardware escape hatch.

use mzd_protocol::{
    AudioStream, CarKey, IgnitionState, MzdInputEvent, RotaryId, VehicleGear, ESCAPE_HATCH_HOLD_MS,
    MAX_PLAUSIBLE_BATTERY_MV,
};
use std::collections::VecDeque;

pub const VIP_SPI_DEV: &str = "/dev/spidev1.0";
pub const VIP_SPI_SPEED_HZ: u32 = 4_000_000;
pub const VIP_SPI_MODE: u8 = 3; // CPOL=1 | CPHA=1
pub const VIP_IRQ_GPIO: u32 = 42; // GPIO2_IO10 (falling-edge)
pub const HW_WDI_GPIO: u32 = 84; // GPIO3_IO20 (DO_WDI: 300 us high pulse every 400 ms)
pub const HW_WDI_DISABLE_GPIO: u32 = 87; // GPIO3_IO23
pub const HW_REVERSE_GPIO: u32 = 43; // GPIO2_IO11 (DI_VIP_SHIFTR: active-HIGH on Linux 7)
pub const HW_RS485_BUF_EN_GPIO: u32 = 102; // GPIO4_IO06 (DO_RS485_BUF_EN: out lo = RX enable)
pub const HW_ACC_SENSE_GPIO: u32 = 106; // GPIO4_IO10 (DI_ACC_SENSE: active-LOW, 0=ACC ON, 1=ACC OFF)
pub const VIP_FRAME_LEN: usize = 20;

pub const FRAME_IDLE: [u8; VIP_FRAME_LEN] = [0u8; VIP_FRAME_LEN];
pub const FRAME_ACK: [u8; VIP_FRAME_LEN] = [
    0xc1, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
pub const FRAME_NACK: [u8; VIP_FRAME_LEN] = [
    0xc2, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

// Core VIP MsgIDs (verified from Stock 74.00.324A & live Mazda3 captures)
pub const MSG_SYS_HELLO: u16 = 0x0002;
pub const MSG_HB_RESP: u16 = 0x0030;
pub const MSG_HB_REQ: u16 = 0x0031;
pub const MSG_VIP_SELF_RESET: u16 = 0x0037;
pub const MSG_SYS_POWER_STATE: u16 = 0x0041;
pub const MSG_POWER_HOLD: u16 = 0x0043;
pub const MSG_POWER_MODE: u16 = 0x0044;
pub const MSG_MIC_PWR_EN: u16 = 0x004a;
pub const MSG_CAM_PWR_EN: u16 = 0x004b;
pub const MSG_MAP_NORMAL_MODE: u16 = 0x0050;
pub const MSG_MAP_POWERDOWN_READY: u16 = 0x0051;
pub const MSG_ATOD_REQUEST_1: u16 = 0x0080;
pub const MSG_ATOD_RESPONSE_1: u16 = 0x0081;
pub const MSG_ATOD_RESPONSE_2: u16 = 0x0083;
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
pub const MSG_AMP_STATUS_2: u16 = 0x019b;
pub const MSG_AMP_STATUS_1: u16 = 0x019c;
pub const MSG_ENTERTAINMENT_MUTE_STATUS: u16 = 0x01aa;
pub const MSG_LAST_MODE_STATUS: u16 = 0x0242;

/// Bench-verified Mazda Gen-1 12 V battery ADC channel payload for `0x0080`.
pub const ATOD_BATTERY_CHANNEL: u8 = 0x03;

/// Maximum external Mazda TAU/Bose amplifier volume step (`0..=63`).
pub const AMP_MAX_VOLUME: u8 = 63;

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

    /// Encode into an exact 20-byte VIP SPI data frame with byte-19 additive checksum.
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

    /// Encode a 1-byte ASCII `'0'`/`'1'` VIP GPIO/power control message (`0x0043`, `0x004a`, `0x004b`).
    pub const fn ascii_bool(msg_id: u16, enabled: bool) -> Self {
        Self::new(msg_id, &[if enabled { b'1' } else { b'0' }])
    }
}

/// Decoded VIP SPI wire frame.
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

/// Parse a 1- or 2-byte LSB-first 7-bit continuation PID bitmask (`libjcimod_can.so`).
pub fn parse_continuation_pid_mask(data: &[u8]) -> Option<(u16, usize)> {
    let b0 = *data.first()?;
    if (b0 & 0x80) != 0 {
        let b1 = *data.get(1)?;
        let mask = u16::from(b0 & 0x7f) | (u16::from(b1 & 0x7f) << 7);
        Some((mask, 2))
    } else {
        Some((u16::from(b0 & 0x7f), 1))
    }
}

/// Decoded `0x019b` (`AMP_Status_2`) TAU/Bose live amplifier volume, mute & active-group flags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AmpStatus2 {
    pub event_mute: Option<bool>,
    pub sw_mute: Option<bool>,
    pub system_mute: Option<bool>,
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
                    0 => out.event_mute = Some(val != 0),
                    1 => out.sw_mute = Some(val != 0),
                    2 => out.system_mute = Some(val != 0),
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

    pub const fn resolve_stream(
        navi_active: bool,
        bthf_active: bool,
        ringtone_active: bool,
    ) -> AudioStream {
        if navi_active {
            AudioStream::Nav
        } else if bthf_active {
            AudioStream::Call
        } else if ringtone_active {
            AudioStream::Voice
        } else {
            AudioStream::Media
        }
    }
}

/// Decoded `0x019c` (`AMP_Status_1`): Bose trim bit (`amp_type == 1`) & EQ readback.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AmpStatus1 {
    pub bose_amp: Option<bool>,
}

impl AmpStatus1 {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        let mut out = Self::default();
        for bit in 0u16..8 {
            if (mask & (1u16 << bit)) != 0 {
                let val = *payload.get(idx)?;
                idx += 1;
                if bit == 2 {
                    out.bose_amp = Some(val == 1);
                }
            }
        }
        Some(out)
    }
}

/// Decoded `0x0242` (`LastModeStatus`): VIP NVRAM audio routing state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastModeStatus {
    pub ent_muted: bool,
    pub active_src: u8,
    pub prev_src: u8,
    pub broadcast_src: u8,
    pub current_src: u8,
}

impl LastModeStatus {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 5 {
            return None;
        }
        Some(Self {
            ent_muted: payload[0] == 0x02,
            active_src: payload[1],
            prev_src: payload[2],
            broadcast_src: payload[3],
            current_src: payload[4],
        })
    }
}

/// Linear DPS-150 calibrated VIP ATOD 12 V battery monitor scaling (`mv = (raw * num / den) + offset`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtodCalibration {
    pub msg_id: u16,
    pub byte_offset: u8,
    pub scale_num: u32,
    pub scale_den: u32,
    pub offset_mv: i32,
}

impl Default for AtodCalibration {
    /// Bench-verified Mazda Gen-1 10-bit ADC calibration (~12.40 V @ raw 512, plausibility-clamped).
    fn default() -> Self {
        Self {
            msg_id: MSG_ATOD_RESPONSE_1,
            byte_offset: 0,
            scale_num: 24_220,
            scale_den: 1_000,
            offset_mv: 0,
        }
    }
}

impl AtodCalibration {
    /// Decode calibrated battery voltage in mV; returns `None` on pegged `0xFFFF` or implausible `> 20 V`.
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
        let scaled = ((u64::from(raw) * u64::from(self.scale_num)) / u64::from(self.scale_den))
            as i64
            + i64::from(self.offset_mv);
        if scaled <= 0 || scaled > i64::from(MAX_PLAUSIBLE_BATTERY_MV) {
            return None;
        }
        Some(scaled as u16)
    }
}

/// Configurable BCM key-fob door-unlock pre-wake matcher.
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

/// Normalized event decoded from an incoming Renesas VIP SPI message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VipDecodedEvent {
    Hello,
    VbsReady,
    HeartbeatRequest,
    Input(MzdInputEvent),
    ReverseRaw(bool),
    AccChanged(bool),
    IgnitionChanged(IgnitionState),
    SafeShutdown,
    Illumination {
        night_mode: bool,
        dimmer_level: u8,
    },
    WheelSpeed {
        speed_kph_x10: u16,
        gear: VehicleGear,
    },
    BatteryMv(u16),
    DoorUnlockWake,
    AmpStatus2(AmpStatus2),
    AmpStatus1(AmpStatus1),
    EntertainmentMute(bool),
    LastMode(LastModeStatus),
}

/// Stateful Renesas VIP SPI protocol decoder & outbound TX queue.
#[derive(Debug)]
pub struct VipLinkState {
    pub tx_queue: VecDeque<VipMessage>,
    pub acc_off_seen: bool,
    pub safe_shutdown_seen: bool,
    pub last_rx_ms: Option<u64>,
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
            acc_off_seen: false,
            safe_shutdown_seen: false,
            last_rx_ms: None,
            pressed_buttons: Vec::with_capacity(8),
            atod_cal: AtodCalibration::default(),
            door_rule: None,
            input_seq: 0,
        }
    }

    pub fn set_atod_calibration(&mut self, cal: AtodCalibration) {
        self.atod_cal = cal;
    }

    pub fn set_door_unlock_rule(&mut self, rule: Option<DoorUnlockRule>) {
        self.door_rule = rule;
    }

    pub fn enqueue(&mut self, msg: VipMessage) {
        if self.tx_queue.len() >= 64 {
            let _ = self.tx_queue.pop_front();
        }
        self.tx_queue.push_back(msg);
    }

    pub fn enqueue_startup_handshake(&mut self) {
        self.enqueue(VipMessage::new(MSG_SPI_COMM_READY, &[]));
        self.enqueue(VipMessage::ascii_bool(MSG_MIC_PWR_EN, false));
        self.enqueue(VipMessage::new(MSG_VBS_READY, &[0x01]));
    }

    pub fn next_tx_frame(&mut self) -> Option<VipMessage> {
        self.tx_queue.pop_front()
    }

    pub fn is_vip_alive(&self, now_ms: u64, max_age_ms: u64) -> bool {
        self.last_rx_ms
            .is_some_and(|t| now_ms.saturating_sub(t) <= max_age_ms)
    }

    pub fn held_keys(&self) -> &[CarKey] {
        &self.pressed_buttons
    }

    fn next_seq(&mut self) -> u32 {
        self.input_seq = self.input_seq.wrapping_add(1);
        self.input_seq
    }

    /// Decode one incoming VIP SPI data message into zero or more normalized events.
    pub fn handle_rx(&mut self, msg: VipMessage, now_ms: u64) -> Vec<VipDecodedEvent> {
        self.last_rx_ms = Some(now_ms);
        let mut out = Vec::new();

        if let Some(rule) = self.door_rule {
            if rule.matches(&msg) {
                out.push(VipDecodedEvent::DoorUnlockWake);
            }
        }
        if let Some(mv) = self.atod_cal.decode_mv(&msg) {
            out.push(VipDecodedEvent::BatteryMv(mv));
        }

        let p = msg.payload_slice();
        match msg.msg_id {
            MSG_SYS_HELLO => {
                out.push(VipDecodedEvent::Hello);
            }
            MSG_HB_REQ => {
                self.enqueue(VipMessage::new(MSG_HB_RESP, &[]));
                out.push(VipDecodedEvent::HeartbeatRequest);
            }
            MSG_VBS_READY => {
                out.push(VipDecodedEvent::VbsReady);
            }
            MSG_SYS_POWER_STATE | MSG_POWER_MODE => {
                if p.first().copied() == Some(0x02) {
                    self.acc_off_seen = true;
                    out.push(VipDecodedEvent::AccChanged(false));
                } else if p.first().copied() == Some(0x01) {
                    self.acc_off_seen = false;
                    out.push(VipDecodedEvent::AccChanged(true));
                }
            }
            MSG_SAFE_SHUTDOWN => {
                self.safe_shutdown_seen = true;
                out.push(VipDecodedEvent::SafeShutdown);
            }
            MSG_CAN_IGNITION => {
                if let Some(&b0) = p.first() {
                    let ign = match b0 & 0x03 {
                        0 => IgnitionState::Off,
                        1 => IgnitionState::Acc,
                        2 => IgnitionState::Run,
                        _ => IgnitionState::Start,
                    };
                    let acc = ign != IgnitionState::Off;
                    self.acc_off_seen = !acc;
                    out.push(VipDecodedEvent::IgnitionChanged(ign));
                    out.push(VipDecodedEvent::AccChanged(acc));
                }
            }
            MSG_CAN_DAY_MODE => {
                if let Some(&b0) = p.first() {
                    let night_mode = (b0 & 0x01) != 0;
                    let dimmer_level = p.get(1).copied().unwrap_or(0);
                    out.push(VipDecodedEvent::Illumination {
                        night_mode,
                        dimmer_level,
                    });
                }
            }
            MSG_REVERSE_LAMP => {
                if let Some(&b1) = p.get(1).or_else(|| p.first()) {
                    out.push(VipDecodedEvent::ReverseRaw((b1 & 0x01) != 0));
                }
            }
            MSG_GPIO_STATUS => {
                if let Some(&b0) = p.first() {
                    out.push(VipDecodedEvent::ReverseRaw((b0 & 0x01) != 0));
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
                    out.push(VipDecodedEvent::WheelSpeed {
                        speed_kph_x10,
                        gear,
                    });
                }
            }
            MSG_AMP_STATUS_2 => {
                if let Some(st) = AmpStatus2::decode(p) {
                    out.push(VipDecodedEvent::AmpStatus2(st));
                }
            }
            MSG_AMP_STATUS_1 => {
                if let Some(st) = AmpStatus1::decode(p) {
                    out.push(VipDecodedEvent::AmpStatus1(st));
                }
            }
            MSG_ENTERTAINMENT_MUTE_STATUS => {
                if let Some(&b0) = p.first() {
                    if b0 == 0x01 || b0 == 0x02 {
                        out.push(VipDecodedEvent::EntertainmentMute(b0 == 0x02));
                    }
                }
            }
            MSG_LAST_MODE_STATUS => {
                if let Some(lm) = LastModeStatus::decode(p) {
                    out.push(VipDecodedEvent::LastMode(lm));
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
                out.push(VipDecodedEvent::Input(MzdInputEvent::rotary(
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
                    out.push(VipDecodedEvent::Input(MzdInputEvent::button(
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
                            out.push(VipDecodedEvent::Input(MzdInputEvent::button(
                                now_ms as u32,
                                key,
                                true,
                                seq,
                            )));
                        }
                    } else if let Some(pos) = self.pressed_buttons.iter().position(|&k| k == key) {
                        self.pressed_buttons.remove(pos);
                        let seq = self.next_seq();
                        out.push(VipDecodedEvent::Input(MzdInputEvent::button(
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

/// Exact live-verified Mazda Gen-1 SW1..SW4 resistor-ladder MsgID map.
/// Fault MsgIDs (`0x0095..=0x0097`, `0x00a2..=0x00a4`, `0x00af..=0x00b1`) intentionally stay `None`.
pub const fn map_vip_switch_msgid(msg_id: u16) -> Option<CarKey> {
    match msg_id {
        // SW1: Steering wheel audio
        0x008b => Some(CarKey::SwcVolDown),
        0x008c => Some(CarKey::SwcVolUp),
        0x008d => Some(CarKey::SwcTrackNext),
        0x008e => Some(CarKey::SwcTrackPrev),
        0x008f => Some(CarKey::Music),
        0x0090 => Some(CarKey::SwcMute),
        // SW2: Steering wheel voice/phone + Volans cluster
        0x0098 => Some(CarKey::SwcVoice),
        0x0099 => Some(CarKey::SwcCallAnswer),
        0x009a => Some(CarKey::SwcCallHangup),
        0x009b => Some(CarKey::Back),
        0x009d => Some(CarKey::CommanderUp),
        0x009e => Some(CarKey::CommanderPush),
        0x009f => Some(CarKey::CommanderDown),
        0x00a0 => Some(CarKey::CommanderLeft),
        0x00a1 => Some(CarKey::CommanderRight),
        // SW3: Commander cluster A
        0x00a7 => Some(CarKey::Music),
        0x00a8 => Some(CarKey::Nav),
        0x00aa => Some(CarKey::CommanderUp),
        0x00ab => Some(CarKey::CommanderPush),
        0x00ac => Some(CarKey::CommanderDown),
        0x00ad => Some(CarKey::CommanderLeft),
        0x00ae => Some(CarKey::CommanderRight),
        // SW4: Commander cluster B
        0x00b2 => Some(CarKey::Home),
        0x00b3 => Some(CarKey::Back),
        0x00b4 => Some(CarKey::Nav),
        0x00b5 => Some(CarKey::Music),
        0x00b6 => Some(CarKey::Favorites),
        _ => None,
    }
}

/// Smart `0x004b` (`MSG_CAM_PWR_EN`) camera keep-warm policy.
///
/// - Reverse active -> ALWAYS ON immediately (`0 ms`).
/// - Powerdown / sleep -> OFF immediately.
/// - Boot / post-reverse 30 s cooldown -> keep ON while camera detected or during startup probe.
/// - Moving `>= 20 km/h` continuously for `>= 10 s` -> OFF to extend camera life; re-arms `< 15 km/h`.
#[derive(Debug, Default, Clone)]
pub struct CameraPowerPolicy {
    last_enabled: Option<bool>,
    high_speed_since_ms: Option<u64>,
    last_reverse_exit_ms: Option<u64>,
    was_reverse: bool,
}

impl CameraPowerPolicy {
    pub const COOLDOWN_MS: u64 = 30_000;
    pub const HIGH_SPEED_OFF_HOLD_MS: u64 = 10_000;
    pub const SPEED_OFF_THRESHOLD_X10: u16 = 200; // 20.0 km/h
    pub const SPEED_ON_THRESHOLD_X10: u16 = 150; // 15.0 km/h

    pub fn evaluate(
        &mut self,
        now_ms: u64,
        reverse_active: bool,
        powerdown_or_sleep: bool,
        camera_detected: bool,
        speed_kph_x10: u16,
    ) -> Option<bool> {
        if self.was_reverse && !reverse_active {
            self.last_reverse_exit_ms = Some(now_ms);
        }
        self.was_reverse = reverse_active;

        let desired = if reverse_active {
            self.high_speed_since_ms = None;
            true
        } else if powerdown_or_sleep {
            self.high_speed_since_ms = None;
            false
        } else {
            let in_boot_window = now_ms < Self::COOLDOWN_MS;
            let in_post_rev = self
                .last_reverse_exit_ms
                .is_some_and(|t| now_ms.saturating_sub(t) < Self::COOLDOWN_MS);
            if in_boot_window || in_post_rev {
                self.high_speed_since_ms = None;
                true
            } else if !camera_detected {
                false
            } else if speed_kph_x10 >= Self::SPEED_OFF_THRESHOLD_X10 {
                let start = *self.high_speed_since_ms.get_or_insert(now_ms);
                now_ms.saturating_sub(start) < Self::HIGH_SPEED_OFF_HOLD_MS
            } else if speed_kph_x10 <= Self::SPEED_ON_THRESHOLD_X10 {
                self.high_speed_since_ms = None;
                true
            } else {
                self.last_enabled.unwrap_or(true)
            }
        };

        if self.last_enabled != Some(desired) {
            self.last_enabled = Some(desired);
            Some(desired)
        } else {
            None
        }
    }
}

/// Always-resident hardware escape hatch (`Back` SW4 + `Nav` SW3 held simultaneously for `5.0 s`).
///
/// Fires 5 seconds before the Renesas VIP's 10-second PMIC hard reset, independent of Guest UI
/// liveness, and fails closed whenever Reverse is active, ACC is OFF, or vehicle speed > 0.
#[derive(Debug, Default, Clone)]
pub struct EscapeHatchDetector {
    back_held: bool,
    nav_held: bool,
    combo_since_ms: Option<u64>,
    triggered: bool,
}

impl EscapeHatchDetector {
    pub fn on_key(&mut self, key: CarKey, pressed: bool, now_ms: u64) {
        match key {
            CarKey::Back => self.back_held = pressed,
            CarKey::Nav => self.nav_held = pressed,
            _ => return,
        }
        if self.back_held && self.nav_held {
            self.combo_since_ms.get_or_insert(now_ms);
        } else {
            self.combo_since_ms = None;
            self.triggered = false;
        }
    }

    pub fn check_trigger(
        &mut self,
        now_ms: u64,
        reverse_active: bool,
        acc_on: bool,
        speed_kph_x10: u16,
    ) -> bool {
        if self.triggered || reverse_active || !acc_on || speed_kph_x10 > 0 {
            return false;
        }
        if let Some(start) = self.combo_since_ms {
            if now_ms.saturating_sub(start) >= u64::from(ESCAPE_HATCH_HOLD_MS) {
                self.triggered = true;
                return true;
            }
        }
        false
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;
    use crate::HalError;
    use std::fs::{self, File, OpenOptions};
    use std::os::unix::io::AsRawFd;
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

    /// Read a Linux sysfs GPIO level (`0` -> `false`, `1` -> `true`) with optional export.
    pub fn read_gpio_value(gpio: u32) -> Option<bool> {
        let dir = PathBuf::from(format!("/sys/class/gpio/gpio{gpio}"));
        if !dir.exists() {
            let _ = fs::write("/sys/class/gpio/export", format!("{gpio}\n"));
        }
        let _ = fs::write(dir.join("direction"), "in\n");
        let s = fs::read_to_string(dir.join("value")).ok()?;
        match s.trim() {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        }
    }

    /// Read hardware `DI_ACC_SENSE` (`GPIO106`, active-LOW: `0` = ACC ON, `1` = ACC OFF).
    /// Fails safe to `true` (ACC ON) on bench/VM setups lacking sysfs GPIO106.
    pub fn probe_acc_on() -> bool {
        match read_gpio_value(HW_ACC_SENSE_GPIO) {
            Some(raw_high) => !raw_high,
            None => true,
        }
    }

    /// Read hardware `DI_VIP_SHIFTR` (`GPIO43`, active-HIGH on mainline Linux 7).
    pub fn probe_reverse_gpio() -> bool {
        read_gpio_value(HW_REVERSE_GPIO).unwrap_or(false)
    }

    /// Hardware `DO_WDI` (`GPIO84`) watchdog pulse kicker (`300 us` high pulse every `400 ms`).
    pub struct WdiKicker {
        value_path: PathBuf,
        last_kick: Instant,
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
                last_kick: Instant::now() - Duration::from_secs(1),
                seq: 0,
            };
            let _ = k.kick_if_due();
            k
        }

        pub fn kick_if_due(&mut self) -> Option<u32> {
            if self.last_kick.elapsed()
                < Duration::from_millis(u64::from(mzd_protocol::WDI_PERIOD_MS))
            {
                return None;
            }
            let _ = fs::write(&self.value_path, "1\n");
            thread::sleep(Duration::from_micros(300));
            let _ = fs::write(&self.value_path, "0\n");
            self.last_kick = Instant::now();
            self.seq = self.seq.wrapping_add(1);
            Some(self.seq)
        }
    }

    /// Full-duplex 20-byte Linux `/dev/spidev1.0` VIP SPI bus transport.
    pub struct VipSpiBus {
        file: File,
        irq_value_path: PathBuf,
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
            let dir = PathBuf::from(format!("/sys/class/gpio/gpio{irq_gpio}"));
            if !dir.exists() {
                let _ = fs::write("/sys/class/gpio/export", format!("{irq_gpio}\n"));
            }
            let _ = fs::write(dir.join("direction"), "in\n");
            Ok(Self {
                file,
                irq_value_path: dir.join("value"),
            })
        }

        pub fn is_irq_low(&self) -> bool {
            fs::read_to_string(&self.irq_value_path)
                .map(|s| s.trim() == "0")
                .unwrap_or(false)
        }

        pub fn transfer(
            &mut self,
            tx: &[u8; VIP_FRAME_LEN],
        ) -> Result<[u8; VIP_FRAME_LEN], HalError> {
            let mut rx = [0u8; VIP_FRAME_LEN];
            let xfer = SpiIocTransfer {
                tx_buf: tx.as_ptr() as u64,
                rx_buf: rx.as_mut_ptr() as u64,
                len: VIP_FRAME_LEN as u32,
                speed_hz: VIP_SPI_SPEED_HZ,
                bits_per_word: 8,
                cs_change: 1,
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
    fn vip_frame_encode_decode_and_checksum_rejection() {
        let msg = VipMessage::ascii_bool(MSG_CAM_PWR_EN, true);
        let wire = msg.encode();
        assert_eq!(VipFrame::decode(&wire), VipFrame::Data(msg));
        assert_eq!(VipFrame::decode(&FRAME_IDLE), VipFrame::Idle);
        assert_eq!(VipFrame::decode(&FRAME_ACK), VipFrame::Ack);
        assert_eq!(VipFrame::decode(&FRAME_NACK), VipFrame::Nack);

        let mut bad = wire;
        bad[19] ^= 0x01;
        assert_eq!(VipFrame::decode(&bad), VipFrame::InvalidChecksum);
    }

    #[test]
    fn vip_switch_map_decodes_all_18_keys_and_skips_fault_ids() {
        assert_eq!(map_vip_switch_msgid(0x00b3), Some(CarKey::Back));
        assert_eq!(map_vip_switch_msgid(0x00a8), Some(CarKey::Nav));
        assert_eq!(map_vip_switch_msgid(0x00b2), Some(CarKey::Home));
        assert_eq!(map_vip_switch_msgid(0x0090), Some(CarKey::SwcMute));
        // Resistor-ladder fault MsgIDs must stay unmapped
        assert_eq!(map_vip_switch_msgid(0x0095), None);
        assert_eq!(map_vip_switch_msgid(0x00a2), None);
        assert_eq!(map_vip_switch_msgid(0x00af), None);
    }

    #[test]
    fn escape_hatch_back_plus_nav_5s_fails_closed_in_reverse_or_motion() {
        let mut esc = EscapeHatchDetector::default();
        esc.on_key(CarKey::Back, true, 1_000);
        esc.on_key(CarKey::Nav, true, 1_050);
        assert!(!esc.check_trigger(6_049, false, true, 0));
        // Blocked in Reverse or motion or ACC off
        assert!(!esc.check_trigger(6_500, true, true, 0));
        assert!(!esc.check_trigger(6_500, false, true, 10));
        assert!(!esc.check_trigger(6_500, false, false, 0));
        // Fires cleanly when parked + ACC ON + not Reverse
        assert!(esc.check_trigger(6_500, false, true, 0));
        // One-shot until released
        assert!(!esc.check_trigger(7_000, false, true, 0));
        esc.on_key(CarKey::Back, false, 7_100);
        esc.on_key(CarKey::Back, true, 7_200);
        assert!(esc.check_trigger(12_200, false, true, 0));
    }

    #[test]
    fn camera_power_policy_keep_warm_and_speed_shutoff() {
        let mut pol = CameraPowerPolicy::default();
        // Boot ACC-ON -> immediate ON
        assert_eq!(pol.evaluate(0, false, false, true, 0), Some(true));
        // Past 30 s cooldown, speed >= 20 km/h held 10 s -> OFF
        assert_eq!(pol.evaluate(35_000, false, false, true, 250), None);
        assert_eq!(pol.evaluate(45_000, false, false, true, 250), Some(false));
        // Slow below 15 km/h -> back ON
        assert_eq!(pol.evaluate(46_000, false, false, true, 100), Some(true));
        // Powerdown -> OFF immediately
        assert_eq!(pol.evaluate(47_000, false, true, true, 0), Some(false));
        // Reverse overrides even powerdown!
        assert_eq!(pol.evaluate(47_100, true, true, false, 0), Some(true));
    }
}
