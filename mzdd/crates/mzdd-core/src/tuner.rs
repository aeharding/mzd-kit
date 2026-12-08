// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic FM/AM Tuner State, Provisional RDS Line Parser, and Fail-Closed OEM HUD/BCM Policy.

use crate::bus::HwBusCommand;
use mzd_protocol::{
    AckStatus, CapabilitySupport, HalEvent, HudGuidanceSource, RadioBand, VehicleSettingDescriptor,
    VehicleSettingKey, VehicleSettingValue,
};
use std::collections::BTreeMap;

pub const FM_MIN_KHZ: u32 = 87_700;
pub const FM_MAX_KHZ: u32 = 107_900;
pub const FM_STEP_KHZ: u32 = 200;
pub const AM_MIN_KHZ: u32 = 530;
pub const AM_MAX_KHZ: u32 = 1_710;
pub const AM_STEP_KHZ: u32 = 10;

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
    pub bus_tx_enabled: bool,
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
            bus_tx_enabled: false,
        }
    }
}

impl TunerController {
    pub fn tune(
        &mut self,
        band: RadioBand,
        freq_khz: u32,
    ) -> Result<Option<HwBusCommand>, AckStatus> {
        if !is_valid_frequency(band, freq_khz) {
            return Err(AckStatus::InvalidValue);
        }
        self.band = band;
        self.freq_khz = freq_khz;
        self.station = None;
        self.radio_text = None;
        self.pty = None;
        Ok(self
            .bus_tx_enabled
            .then_some(HwBusCommand::RadioDirectTune { band, freq_khz }))
    }

    pub fn seek(&mut self, up: bool) -> Option<HwBusCommand> {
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
        self.bus_tx_enabled
            .then_some(HwBusCommand::RadioSeek { up })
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

/// Decoded line-oriented RDS metadata parser (`PS=...`, `RT=...`, `PTY=...`).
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
        key_id: VehicleSettingKey,
        key: &str,
        value: VehicleSettingValue,
        reverse_active: bool,
    ) -> Result<(VehicleSettingKey, String), AckStatus> {
        if reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        let resolved_id = if key_id != VehicleSettingKey::Custom {
            key_id
        } else {
            VehicleSettingKey::from_key_str(key)
        };
        let lookup_key = if !key.is_empty() {
            key
        } else {
            resolved_id.as_str()
        };
        let Some(spec) = self.settings_specs.get(lookup_key).or_else(|| {
            if resolved_id != VehicleSettingKey::Custom {
                self.settings_specs
                    .values()
                    .find(|d| d.key_id == resolved_id)
            } else {
                None
            }
        }) else {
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
        let canonical_key = spec.key.clone();
        let canonical_id = spec.key_id;
        self.settings_values.insert(canonical_key.clone(), value);
        Ok((canonical_id, canonical_key))
    }

    pub fn setting_descriptors(&self) -> Vec<VehicleSettingDescriptor> {
        self.settings_specs.values().cloned().collect()
    }

    pub fn verified_bcm_mask(&self) -> u32 {
        let mut mask = 0u32;
        for spec in self.settings_specs.values() {
            if spec.support == CapabilitySupport::Verified {
                mask |= spec.key_id.mask_bit();
            }
        }
        mask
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
