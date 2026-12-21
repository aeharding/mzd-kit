// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic FM/AM Tuner State, RDS Metadata Application, and Fail-Closed OEM HUD/BCM Policy.

use crate::bus::HwBusCommand;
use crate::rds::{RdsGroupDecoder, RdsMetadataUpdate, RdsRawGroup};
use mzd_protocol::{
    AckStatus, CapabilitySupport, HalEvent, HudGuidanceSource, RadioBand, VehicleRegion,
    VehicleSettingDescriptor, VehicleSettingKey, VehicleSettingValue, AM_NA_MAX_KHZ, AM_NA_MIN_KHZ,
    AM_NA_STEP_KHZ, FM_NA_MAX_KHZ, FM_NA_MIN_KHZ, FM_NA_STEP_KHZ,
};
use std::collections::BTreeMap;

pub const FM_MIN_KHZ: u32 = FM_NA_MIN_KHZ;
pub const FM_MAX_KHZ: u32 = FM_NA_MAX_KHZ;
pub const FM_STEP_KHZ: u32 = FM_NA_STEP_KHZ;
pub const AM_MIN_KHZ: u32 = AM_NA_MIN_KHZ;
pub const AM_MAX_KHZ: u32 = AM_NA_MAX_KHZ;
pub const AM_STEP_KHZ: u32 = AM_NA_STEP_KHZ;

pub const fn is_valid_frequency(band: RadioBand, freq_khz: u32) -> bool {
    band.is_valid_frequency(VehicleRegion::NorthAmerica, freq_khz)
}

#[derive(Debug, Clone)]
pub struct TunerController {
    pub region: VehicleRegion,
    pub band: RadioBand,
    pub freq_khz: u32,
    pub station: Option<String>,
    pub radio_text: Option<String>,
    pub pty: Option<String>,
    pub stereo: bool,
    pub signal: u8,
    pub hd_subchannel: Option<u8>,
    pub bus_tx_enabled: bool,
    rds_decoder: RdsGroupDecoder,
}

impl Default for TunerController {
    fn default() -> Self {
        Self::with_region(VehicleRegion::NorthAmerica)
    }
}

impl TunerController {
    pub fn with_region(region: VehicleRegion) -> Self {
        let freq_khz = match region {
            VehicleRegion::Japan => 80_000,
            _ => 89_900,
        };
        Self {
            region,
            band: RadioBand::Fm,
            freq_khz,
            station: None,
            radio_text: None,
            pty: None,
            stereo: true,
            signal: 75,
            hd_subchannel: None,
            bus_tx_enabled: false,
            rds_decoder: RdsGroupDecoder::new(region),
        }
    }

    pub fn tune(
        &mut self,
        band: RadioBand,
        freq_khz: u32,
    ) -> Result<Option<HwBusCommand>, AckStatus> {
        if !band.is_valid_frequency(self.region, freq_khz) {
            return Err(AckStatus::InvalidValue);
        }
        self.band = band;
        self.freq_khz = freq_khz;
        self.station = None;
        self.radio_text = None;
        self.pty = None;
        self.hd_subchannel = None;
        self.rds_decoder.reset();
        Ok(self
            .bus_tx_enabled
            .then_some(HwBusCommand::RadioDirectTune { band, freq_khz }))
    }

    pub fn seek(&mut self, up: bool) -> Option<HwBusCommand> {
        self.freq_khz = self.band.step_frequency(self.region, self.freq_khz, up);
        self.station = None;
        self.radio_text = None;
        self.pty = None;
        self.hd_subchannel = None;
        self.rds_decoder.reset();
        self.bus_tx_enabled
            .then_some(HwBusCommand::RadioSeek { up })
    }

    /// Feed a raw IEC 62106 / NRSC-4-B 4-block RDS/RBDS group (e.g. from UART5 SDLP `0x01`)
    /// through the stateful region-aware group accumulator and apply any resulting delta.
    pub fn push_rds_group(&mut self, group: RdsRawGroup) -> bool {
        let Some(update) = self.rds_decoder.push_group(group) else {
            return false;
        };
        self.apply_rds_update(&update)
    }

    /// Apply a normalized RDS/HD station metadata delta (from UART5 SDLP or VIP `VBS_RADIO`),
    /// returning `true` only when at least one published `EvtTuner` field actually changed.
    pub fn apply_rds_update(&mut self, update: &RdsMetadataUpdate) -> bool {
        let mut changed = false;
        if update.pi_changed {
            let cleared_any = self.station.take().is_some()
                | self.radio_text.take().is_some()
                | self.pty.take().is_some()
                | self.hd_subchannel.take().is_some();
            if cleared_any {
                changed = true;
            }
        }
        if let Some(ref ps) = update.station {
            let trimmed = ps.trim();
            if !trimmed.is_empty()
                && trimmed.len() <= 128
                && self.station.as_deref() != Some(trimmed)
            {
                self.station = Some(trimmed.to_string());
                changed = true;
            }
        }
        if let Some(ref rt) = update.radio_text {
            let trimmed = rt.trim();
            if !trimmed.is_empty()
                && trimmed.len() <= 128
                && self.radio_text.as_deref() != Some(trimmed)
            {
                self.radio_text = Some(trimmed.to_string());
                changed = true;
            }
        }
        if let Some(ref pty) = update.pty {
            let trimmed = pty.trim();
            if !trimmed.is_empty() && trimmed.len() <= 128 && self.pty.as_deref() != Some(trimmed) {
                self.pty = Some(trimmed.to_string());
                changed = true;
            }
        }
        if let Some(hd) = update.hd_subchannel {
            if self.hd_subchannel != Some(hd) {
                self.hd_subchannel = Some(hd);
                changed = true;
            }
        }
        changed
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

    pub const fn hud_owner(&self) -> Option<HudGuidanceSource> {
        self.hud_owner
    }

    /// Unconditionally release the active HUD guidance owner (used on safety auto-clears:
    /// Reverse engaged, ACC-OFF / Stealth-Dark / shutdown quiesce, Guest disconnect, or
    /// non-HUD equipment demotion).
    pub fn release_hud_owner(&mut self) {
        self.hud_owner = None;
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

    #[test]
    fn tuner_rds_groups_update_state_and_reset_on_tune_seek_or_pi_change() {
        let mut t = TunerController::with_region(VehicleRegion::NorthAmerica);
        let mk_ps = |pi: u16, pty: u8, seg: u8, c0: u8, c1: u8| RdsRawGroup {
            block_a: pi,
            block_b: ((pty as u16 & 0x1F) << 5) | (seg as u16 & 0x03),
            block_c: 0,
            block_d: u16::from_be_bytes([c0, c1]),
        };

        // First segment emits PTY ("Rock"); 4th segment completes PS ("KEXP FM").
        assert!(t.push_rds_group(mk_ps(0x54A1, 5, 0, b'K', b'E')));
        assert_eq!(t.pty.as_deref(), Some("Rock"));
        assert_eq!(t.station, None);
        assert!(!t.push_rds_group(mk_ps(0x54A1, 5, 1, b'X', b'P')));
        assert!(!t.push_rds_group(mk_ps(0x54A1, 5, 2, b' ', b'F')));
        assert!(t.push_rds_group(mk_ps(0x54A1, 5, 3, b'M', b' ')));
        assert_eq!(t.station.as_deref(), Some("KEXP FM"));

        // PI change without explicit tune/seek clears stale station name immediately.
        assert!(t.push_rds_group(mk_ps(0x6100, 14, 0, b'K', b'N')));
        assert_eq!(t.station, None);
        assert_eq!(t.pty.as_deref(), Some("Jazz"));

        // Direct tune resets in-flight PS segments so subsequent segments cannot splice old data.
        t.tune(RadioBand::Fm, 90_300).unwrap();
        assert_eq!(t.station, None);
        assert_eq!(t.pty, None);
        assert!(t.push_rds_group(mk_ps(0x6100, 14, 1, b'K', b'X')));
        assert!(!t.push_rds_group(mk_ps(0x6100, 14, 2, b' ', b'F')));
        assert!(!t.push_rds_group(mk_ps(0x6100, 14, 3, b'M', b' ')));
        assert_eq!(
            t.station, None,
            "segment 0 was cleared by tune() so PS must wait for fresh segment 0"
        );
    }
}
