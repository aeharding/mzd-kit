// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 FM/AM Tuner (`VBS_RADIO` `0x0192`/`0x01a1`), UART5 RS-485 `jciTds` RDS
//! (`/dev/ttymxc4`, 500 kbps, `GPIO102`), and Fail-Closed OEM ADD HUD / BCM Controls.

use crate::audio::VBS_CMD_PREFIX;
use crate::vip::VipMessage;
use mzd_protocol::{
    AckStatus, CapabilitySupport, HalEvent, HudGuidanceSource, RadioBand, VehicleSettingDescriptor,
    VehicleSettingValue,
};
use std::collections::BTreeMap;

pub const UART5_RDS_DEV: &str = "/dev/ttymxc4";
pub const MSG_RADIO_TUNE_SEEK: u16 = 0x0192;
pub const MSG_RADIO_DIRECT_CONTROL: u16 = 0x01a1;
pub const SUBCMD_SEEK: u8 = 0x03;
pub const SUBCMD_DIRECT_CONTROL: u8 = 0x09;
pub const SEEK_DIR_UP: u8 = 0x01;
pub const SEEK_DIR_DOWN: u8 = 0x02;

pub const FM_MIN_KHZ: u32 = 87_700;
pub const FM_MAX_KHZ: u32 = 107_900;
pub const FM_STEP_KHZ: u32 = 200;
pub const AM_MIN_KHZ: u32 = 530;
pub const AM_MAX_KHZ: u32 = 1_710;
pub const AM_STEP_KHZ: u32 = 10;

/// Validate North America FM (`87700..=107900`, 200 kHz odd) or AM (`530..=1710`, 10 kHz).
pub const fn is_valid_frequency(band: RadioBand, freq_khz: u32) -> bool {
    match band {
        RadioBand::Fm => {
            freq_khz >= FM_MIN_KHZ
                && freq_khz <= FM_MAX_KHZ
                && (freq_khz - FM_MIN_KHZ) % FM_STEP_KHZ == 0
        }
        RadioBand::Am => {
            freq_khz >= AM_MIN_KHZ
                && freq_khz <= AM_MAX_KHZ
                && (freq_khz - AM_MIN_KHZ) % AM_STEP_KHZ == 0
        }
    }
}

pub fn encode_direct_tune_cmd(band: RadioBand, freq_khz: u32) -> VipMessage {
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
        &[
            VBS_CMD_PREFIX,
            SUBCMD_DIRECT_CONTROL,
            slo,
            shi,
            0,
            0,
            0,
            sub_band,
        ],
    )
}

pub fn encode_seek_cmd(up: bool) -> VipMessage {
    VipMessage::new(
        MSG_RADIO_TUNE_SEEK,
        &[
            VBS_CMD_PREFIX,
            SUBCMD_SEEK,
            if up { SEEK_DIR_UP } else { SEEK_DIR_DOWN },
        ],
    )
}

/// Stateful FM/AM Tuner + RDS metadata tracker.
#[derive(Debug, Clone)]
pub struct TunerController {
    pub band: RadioBand,
    pub freq_khz: u32,
    pub station: Option<String>,
    pub radio_text: Option<String>,
    pub pty: Option<String>,
    pub stereo: bool,
    pub signal: u8,
    pub hd_subchannel: Option<u8>,
    pub vip_tx_enabled: bool,
}

impl Default for TunerController {
    fn default() -> Self {
        Self {
            band: RadioBand::Fm,
            freq_khz: 89_900,
            station: None,
            radio_text: None,
            pty: None,
            stereo: true,
            signal: 75,
            hd_subchannel: None,
            vip_tx_enabled: false,
        }
    }
}

impl TunerController {
    pub fn tune(
        &mut self,
        band: RadioBand,
        freq_khz: u32,
    ) -> Result<Option<VipMessage>, AckStatus> {
        if !is_valid_frequency(band, freq_khz) {
            return Err(AckStatus::InvalidValue);
        }
        self.band = band;
        self.freq_khz = freq_khz;
        self.station = None;
        self.radio_text = None;
        self.pty = None;
        Ok(self
            .vip_tx_enabled
            .then(|| encode_direct_tune_cmd(band, freq_khz)))
    }

    pub fn seek(&mut self, up: bool) -> Option<VipMessage> {
        let (min, max, step) = match self.band {
            RadioBand::Fm => (FM_MIN_KHZ, FM_MAX_KHZ, FM_STEP_KHZ),
            RadioBand::Am => (AM_MIN_KHZ, AM_MAX_KHZ, AM_STEP_KHZ),
        };
        self.freq_khz = if up {
            if self.freq_khz + step > max {
                min
            } else {
                self.freq_khz + step
            }
        } else if self.freq_khz < min + step {
            max
        } else {
            self.freq_khz - step
        };
        self.station = None;
        self.radio_text = None;
        self.vip_tx_enabled.then(|| encode_seek_cmd(up))
    }

    pub fn to_hal_event(&self) -> HalEvent {
        HalEvent::Tuner {
            band: self.band,
            freq_khz: self.freq_khz,
            station: self.station.clone(),
            radio_text: self.radio_text.clone(),
            pty: self.pty.clone(),
            stereo: self.stereo,
            signal: self.signal,
            hd_subchannel: self.hd_subchannel,
        }
    }
}

/// Decoded line-oriented provisional RS-485 `jciTds` RDS update (`PS=...`, `RT=...`, `PTY=...`).
#[derive(Debug, Default)]
pub struct RdsLineParser {
    buf: Vec<u8>,
}

impl RdsLineParser {
    pub fn push_bytes(&mut self, data: &[u8]) -> Vec<(String, String)> {
        let mut pairs = Vec::new();
        for &b in data {
            if b == b'\n' || b == b'\r' {
                if !self.buf.is_empty() {
                    if let Ok(line) = std::str::from_utf8(&self.buf) {
                        if let Some((k, v)) = line.split_once('=') {
                            let val = v.trim();
                            if !val.is_empty() && val.len() <= 128 {
                                pairs.push((k.trim().to_ascii_uppercase(), val.to_string()));
                            }
                        }
                    }
                    self.buf.clear();
                }
            } else if self.buf.len() < 256 {
                self.buf.push(b);
            } else {
                self.buf.clear();
            }
        }
        pairs
    }
}

/// Fail-closed OEM Bus TX policy (defaults strictly OFF until verified on trim).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OemBusTxPolicy {
    pub hud_support: CapabilitySupport,
    pub hud_live_tx: bool,
    pub bcm_live_tx: bool,
}

/// Fail-closed OEM Active Driving Display (HUD) & BCM vehicle settings controller.
#[derive(Debug, Clone, Default)]
pub struct OemControls {
    pub policy: OemBusTxPolicy,
    hud_owner: Option<HudGuidanceSource>,
    hud_brightness_pct: u8,
    settings_specs: BTreeMap<String, VehicleSettingDescriptor>,
    settings_values: BTreeMap<String, VehicleSettingValue>,
}

impl OemControls {
    pub fn new(policy: OemBusTxPolicy) -> Self {
        Self {
            policy,
            hud_owner: None,
            hud_brightness_pct: 80,
            settings_specs: BTreeMap::new(),
            settings_values: BTreeMap::new(),
        }
    }

    pub fn set_hud_nav(
        &mut self,
        source: HudGuidanceSource,
        reverse_active: bool,
    ) -> Result<(), AckStatus> {
        if reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        if self.policy.hud_support == CapabilitySupport::Unsupported {
            return Err(AckStatus::Unsupported);
        }
        if !self.policy.hud_live_tx {
            return Err(AckStatus::DisabledByPolicy);
        }
        if let Some(owner) = self.hud_owner {
            if owner != source {
                return Err(AckStatus::InhibitedByTbtOwner);
            }
        }
        self.hud_owner = Some(source);
        Ok(())
    }

    pub fn clear_hud(&mut self, source: HudGuidanceSource) -> Result<(), AckStatus> {
        if self.policy.hud_support == CapabilitySupport::Unsupported {
            return Err(AckStatus::Unsupported);
        }
        if self.hud_owner == Some(source) {
            self.hud_owner = None;
        }
        Ok(())
    }

    pub fn set_hud_brightness(
        &mut self,
        percent: u8,
        reverse_active: bool,
    ) -> Result<(), AckStatus> {
        if reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        if self.policy.hud_support == CapabilitySupport::Unsupported {
            return Err(AckStatus::Unsupported);
        }
        if !self.policy.hud_live_tx {
            return Err(AckStatus::DisabledByPolicy);
        }
        if percent > 100 {
            return Err(AckStatus::InvalidValue);
        }
        self.hud_brightness_pct = percent;
        Ok(())
    }

    pub fn set_vehicle_setting(
        &mut self,
        key: &str,
        value: VehicleSettingValue,
        reverse_active: bool,
    ) -> Result<(), AckStatus> {
        if reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        let Some(spec) = self.settings_specs.get(key) else {
            return Err(AckStatus::Unsupported);
        };
        if spec.support == CapabilitySupport::Unsupported {
            return Err(AckStatus::Unsupported);
        }
        if !spec.live_tx || !self.policy.bcm_live_tx {
            return Err(AckStatus::DisabledByPolicy);
        }
        let type_ok = matches!(
            (spec.value_kind, value),
            (0, VehicleSettingValue::Bool(_)) | (1, VehicleSettingValue::Int(_))
        );
        if !type_ok {
            return Err(AckStatus::InvalidValue);
        }
        self.settings_values.insert(key.to_string(), value);
        Ok(())
    }

    pub fn setting_descriptors(&self) -> Vec<VehicleSettingDescriptor> {
        self.settings_specs.values().cloned().collect()
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;
    use crate::vip::HW_RS485_BUF_EN_GPIO;
    use std::fs::{self, File, OpenOptions};
    use std::io::Read;
    use std::os::unix::io::AsRawFd;
    use std::path::PathBuf;

    /// Receive-only UART5 (`/dev/ttymxc4`, 500 kbps 8N1) RS-485 RDS port with `GPIO102` RX enable.
    pub struct Rs485RdsPort {
        file: File,
        parser: RdsLineParser,
    }

    impl Rs485RdsPort {
        pub fn open_default() -> Option<Self> {
            let dir = PathBuf::from(format!("/sys/class/gpio/gpio{HW_RS485_BUF_EN_GPIO}"));
            if !dir.exists() {
                let _ = fs::write(
                    "/sys/class/gpio/export",
                    format!("{HW_RS485_BUF_EN_GPIO}\n"),
                );
            }
            let _ = fs::write(dir.join("direction"), "out\n");
            let _ = fs::write(dir.join("value"), "0\n");

            let file = OpenOptions::new().read(true).open(UART5_RDS_DEV).ok()?;
            let fd = file.as_raw_fd();
            unsafe {
                let mut tio: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(fd, &mut tio) != 0 {
                    return None;
                }
                libc::cfmakeraw(&mut tio);
                tio.c_cflag |= libc::CS8 | libc::CLOCAL | libc::CREAD;
                tio.c_cflag &= !(libc::PARENB | libc::CSTOPB | libc::CRTSCTS);
                libc::cfsetispeed(&mut tio, libc::B500000);
                libc::cfsetospeed(&mut tio, libc::B500000);
                tio.c_cc[libc::VMIN] = 0;
                tio.c_cc[libc::VTIME] = 1;
                if libc::tcsetattr(fd, libc::TCSANOW, &tio) != 0 {
                    return None;
                }
            }
            Some(Self {
                file,
                parser: RdsLineParser::default(),
            })
        }

        pub fn poll_pairs(&mut self) -> Vec<(String, String)> {
            let mut buf = [0u8; 256];
            match self.file.read(&mut buf) {
                Ok(n) if n > 0 => self.parser.push_bytes(&buf[..n]),
                _ => Vec::new(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tuner_frequency_bounds_and_fail_closed_oem_controls() {
        let mut t = TunerController::default();
        assert!(t.tune(RadioBand::Fm, 89_900).is_ok());
        assert_eq!(t.tune(RadioBand::Fm, 89_800), Err(AckStatus::InvalidValue));
        assert!(t.tune(RadioBand::Am, 1_000).is_ok());
        assert_eq!(t.tune(RadioBand::Am, 1_005), Err(AckStatus::InvalidValue));

        let mut oem = OemControls::default();
        assert_eq!(
            oem.set_hud_nav(HudGuidanceSource::Guest, false),
            Err(AckStatus::Unsupported)
        );
        oem.policy = OemBusTxPolicy {
            hud_support: CapabilitySupport::Verified,
            hud_live_tx: true,
            bcm_live_tx: false,
        };
        assert_eq!(oem.set_hud_nav(HudGuidanceSource::Carplay, false), Ok(()));
        assert_eq!(
            oem.set_hud_nav(HudGuidanceSource::Guest, false),
            Err(AckStatus::InhibitedByTbtOwner)
        );
        assert_eq!(
            oem.set_hud_brightness(80, true),
            Err(AckStatus::InhibitedByReverse)
        );
    }
}
