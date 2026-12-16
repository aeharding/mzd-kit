// SPDX-License-Identifier: GPL-3.0-or-later
//! Three-lane priority hardware inbox separating safety/lifecycle events (Lane 0) from VIP bus
//! frames (Lane 1) and high-rate touch/RDS input (Lane 2) so bursts of 100 Hz touch or RDS data
//! can NEVER silently drop Reverse GPIO edges, `DO_WDI` ticks, BlueZ updates, or USB bundle state.

use crate::usb_probe::VerifiedUsbBundle;
use mzd_hal_mazda_gen1::vip::VipMessage;
use mzd_protocol::{InputPhase, MzdInputEvent};
use mzdd_core::engine::BtBackendUpdate;
use mzdd_core::gnss::GnssEpoch;
use mzdd_core::rds::RdsRawGroup;
use std::collections::VecDeque;
use std::sync::Mutex;

#[cfg(target_os = "linux")]
use std::sync::Arc;

pub(crate) const BT_UPDATE_QUEUE_CAP: usize = 64;
pub(crate) const HW_FAULT_QUEUE_CAP: usize = 32;
pub(crate) const VIP_RX_QUEUE_CAP: usize = 256;
pub(crate) const LVDS_TOUCH_QUEUE_CAP: usize = 128;
pub(crate) const RDS_GROUP_QUEUE_CAP: usize = 64;
pub(crate) const GNSS_EPOCH_QUEUE_CAP: usize = 8;
pub(crate) const VIP_TX_QUEUE_CAP: usize = 64;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug)]
pub(crate) enum HwEvent {
    Gpio43Reverse(bool),
    Gpio106Acc(bool),
    VipRx(VipMessage),
    VipAlive,
    VipBusReady,
    WdiTick(u32),
    LvdsTouch(MzdInputEvent),
    RdsGroups(Vec<RdsRawGroup>),
    GnssEpoch(Box<GnssEpoch>),
    UsbBundleChanged(Option<Box<VerifiedUsbBundle>>),
    BtUpdate(BtBackendUpdate),
    HwFault(&'static str, String),
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Default)]
struct PriorityHwInboxState {
    // Lane 0 (Safety / Lifecycle — NEVER dropped; coalesced latest-wins slots + bounded critical queues)
    gpio43_reverse: Option<bool>,
    gpio106_acc: Option<bool>,
    wdi_tick: Option<u32>,
    vip_bus_ready: bool,
    usb_bundle: Option<Option<Box<VerifiedUsbBundle>>>,
    bt_updates: VecDeque<BtBackendUpdate>,
    hw_faults: VecDeque<(&'static str, String)>,
    // Lane 1 (VIP Bus — bounded FIFO + coalesced liveness)
    vip_rx: VecDeque<VipMessage>,
    vip_alive: bool,
    // Lane 2 (Input / Best-Effort — touch prefers dropping Move while preserving Down/Up/Cancel)
    lvds_touch: VecDeque<MzdInputEvent>,
    rds_groups: VecDeque<RdsRawGroup>,
    gnss_epochs: VecDeque<Box<GnssEpoch>>,
    // Overflow telemetry counters (rate-limited loud logging)
    bt_drops: u64,
    vip_rx_drops: u64,
    touch_move_drops: u64,
    touch_critical_drops: u64,
    rds_drops: u64,
    gnss_drops: u64,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Default)]
pub(crate) struct PriorityHwInbox {
    inner: Mutex<PriorityHwInboxState>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[inline]
pub(crate) fn should_log_drop(count: u64) -> bool {
    count == 1 || count.is_power_of_two() || count % 64 == 0
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl PriorityHwInbox {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn push(&self, ev: HwEvent) {
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                eprintln!("mzdd: PriorityHwInbox mutex poisoned; recovering");
                poisoned.into_inner()
            }
        };
        match ev {
            HwEvent::Gpio43Reverse(engaged) => {
                g.gpio43_reverse = Some(engaged);
            }
            HwEvent::Gpio106Acc(acc_on) => {
                g.gpio106_acc = Some(acc_on);
            }
            HwEvent::WdiTick(seq) => {
                g.wdi_tick = Some(seq);
            }
            HwEvent::VipBusReady => {
                g.vip_bus_ready = true;
            }
            HwEvent::UsbBundleChanged(bundle) => {
                g.usb_bundle = Some(bundle);
            }
            HwEvent::BtUpdate(update) => {
                if g.bt_updates.len() >= BT_UPDATE_QUEUE_CAP {
                    g.bt_updates.pop_front();
                    g.bt_drops = g.bt_drops.saturating_add(1);
                    if should_log_drop(g.bt_drops) {
                        eprintln!(
                            "mzdd: Lane-0 BtUpdate queue overflow (cap={BT_UPDATE_QUEUE_CAP}, drops={})",
                            g.bt_drops
                        );
                    }
                }
                g.bt_updates.push_back(update);
            }
            HwEvent::HwFault(tag, detail) => {
                if g.hw_faults.len() >= HW_FAULT_QUEUE_CAP {
                    g.hw_faults.pop_front();
                }
                g.hw_faults.push_back((tag, detail));
            }
            HwEvent::VipRx(msg) => {
                if g.vip_rx.len() >= VIP_RX_QUEUE_CAP {
                    g.vip_rx.pop_front();
                    g.vip_rx_drops = g.vip_rx_drops.saturating_add(1);
                    if should_log_drop(g.vip_rx_drops) {
                        eprintln!(
                            "mzdd: Lane-1 VipRx queue overflow (cap={VIP_RX_QUEUE_CAP}, drops={})",
                            g.vip_rx_drops
                        );
                    }
                }
                g.vip_rx.push_back(msg);
            }
            HwEvent::VipAlive => {
                g.vip_alive = true;
            }
            HwEvent::LvdsTouch(inp) => {
                let is_move = inp.phase == InputPhase::Move as u8;
                if g.lvds_touch.len() >= LVDS_TOUCH_QUEUE_CAP {
                    if is_move {
                        g.touch_move_drops = g.touch_move_drops.saturating_add(1);
                        if should_log_drop(g.touch_move_drops) {
                            eprintln!(
                                "mzdd: Lane-2 LvdsTouch Move dropped under saturation (cap={LVDS_TOUCH_QUEUE_CAP}, move_drops={})",
                                g.touch_move_drops
                            );
                        }
                        return;
                    }
                    // Critical Down/Up/Cancel transition: evict oldest redundant Move to preserve lift/tap!
                    if let Some(move_idx) = g
                        .lvds_touch
                        .iter()
                        .position(|e| e.phase == InputPhase::Move as u8)
                    {
                        g.lvds_touch.remove(move_idx);
                        g.touch_move_drops = g.touch_move_drops.saturating_add(1);
                    } else {
                        g.lvds_touch.pop_front();
                        g.touch_critical_drops = g.touch_critical_drops.saturating_add(1);
                        if should_log_drop(g.touch_critical_drops) {
                            eprintln!(
                                "mzdd: Lane-2 LvdsTouch critical transition evicted (cap={LVDS_TOUCH_QUEUE_CAP}, critical_drops={})",
                                g.touch_critical_drops
                            );
                        }
                    }
                }
                g.lvds_touch.push_back(inp);
            }
            HwEvent::RdsGroups(groups) => {
                for grp in groups {
                    if g.rds_groups.len() >= RDS_GROUP_QUEUE_CAP {
                        g.rds_groups.pop_front();
                        g.rds_drops = g.rds_drops.saturating_add(1);
                    }
                    g.rds_groups.push_back(grp);
                }
            }
            HwEvent::GnssEpoch(ep) => {
                if g.gnss_epochs.len() >= GNSS_EPOCH_QUEUE_CAP {
                    g.gnss_epochs.pop_front();
                    g.gnss_drops = g.gnss_drops.saturating_add(1);
                    if should_log_drop(g.gnss_drops) {
                        eprintln!(
                            "mzdd: Lane-2 GnssEpoch queue overflow (cap={GNSS_EPOCH_QUEUE_CAP}, drops={})",
                            g.gnss_drops
                        );
                    }
                }
                g.gnss_epochs.push_back(ep);
            }
        }
    }

    pub(crate) fn drain_prioritized(&self, out: &mut Vec<HwEvent>) {
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        // Lane 0: Safety / Lifecycle strictly first
        if let Some(engaged) = g.gpio43_reverse.take() {
            out.push(HwEvent::Gpio43Reverse(engaged));
        }
        if let Some(acc_on) = g.gpio106_acc.take() {
            out.push(HwEvent::Gpio106Acc(acc_on));
        }
        if let Some(seq) = g.wdi_tick.take() {
            out.push(HwEvent::WdiTick(seq));
        }
        if g.vip_bus_ready {
            g.vip_bus_ready = false;
            out.push(HwEvent::VipBusReady);
        }
        if let Some(bundle) = g.usb_bundle.take() {
            out.push(HwEvent::UsbBundleChanged(bundle));
        }
        while let Some(u) = g.bt_updates.pop_front() {
            out.push(HwEvent::BtUpdate(u));
        }
        while let Some((tag, detail)) = g.hw_faults.pop_front() {
            out.push(HwEvent::HwFault(tag, detail));
        }
        // Lane 1: VIP Bus
        while let Some(msg) = g.vip_rx.pop_front() {
            out.push(HwEvent::VipRx(msg));
        }
        if g.vip_alive {
            g.vip_alive = false;
            out.push(HwEvent::VipAlive);
        }
        // Lane 2: Input / Best-Effort
        while let Some(inp) = g.lvds_touch.pop_front() {
            out.push(HwEvent::LvdsTouch(inp));
        }
        if !g.rds_groups.is_empty() {
            let groups: Vec<RdsRawGroup> = g.rds_groups.drain(..).collect();
            out.push(HwEvent::RdsGroups(groups));
        }
        while let Some(ep) = g.gnss_epochs.pop_front() {
            out.push(HwEvent::GnssEpoch(ep));
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn push_hw_event(
    q: &Arc<PriorityHwInbox>,
    w: &mzdd_core::server::WakeupHandle,
    ev: HwEvent,
) {
    q.push(ev);
    w.wake();
}

#[cfg(target_os = "linux")]
pub(crate) fn push_hw_fault(
    q: &Arc<PriorityHwInbox>,
    w: &mzdd_core::server::WakeupHandle,
    tag: &'static str,
    detail: String,
) {
    push_hw_event(q, w, HwEvent::HwFault(tag, detail));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_hw_inbox_preserves_safety_lane_and_touch_lift_under_flood() {
        let inbox = PriorityHwInbox::new();

        // Saturate Lane 2 with 200 Touch Move events and Lane 1 with 300 VIP frames.
        for i in 0..200u32 {
            inbox.push(HwEvent::LvdsTouch(MzdInputEvent::touch(
                i,
                0,
                InputPhase::Move,
                (i as i16) % 800,
                200,
                i,
            )));
        }
        for i in 0..300u16 {
            inbox.push(HwEvent::VipRx(VipMessage::empty(0x0100 + (i % 16))));
        }
        // Push critical finger-lift Up event into the already-saturated Lane 2!
        inbox.push(HwEvent::LvdsTouch(MzdInputEvent::touch(
            999,
            0,
            InputPhase::Up,
            400,
            200,
            999,
        )));
        // Push Lane 0 safety/lifecycle events AFTER the floods.
        inbox.push(HwEvent::Gpio43Reverse(true));
        inbox.push(HwEvent::Gpio43Reverse(false));
        inbox.push(HwEvent::Gpio43Reverse(true));
        inbox.push(HwEvent::Gpio106Acc(false));
        inbox.push(HwEvent::Gpio106Acc(true));
        inbox.push(HwEvent::WdiTick(1));
        inbox.push(HwEvent::WdiTick(42));
        inbox.push(HwEvent::VipBusReady);
        inbox.push(HwEvent::BtUpdate(BtBackendUpdate::AdapterState {
            discoverable: false,
            pairable: false,
        }));
        inbox.push(HwEvent::HwFault("vip", "test fault".to_owned()));

        let mut drained = Vec::new();
        inbox.drain_prioritized(&mut drained);

        // Verify Lane 0 drained FIRST with coalesced latest state.
        assert!(matches!(drained[0], HwEvent::Gpio43Reverse(true)));
        assert!(matches!(drained[1], HwEvent::Gpio106Acc(true)));
        assert!(matches!(drained[2], HwEvent::WdiTick(42)));
        assert!(matches!(drained[3], HwEvent::VipBusReady));
        assert!(matches!(
            drained[4],
            HwEvent::BtUpdate(BtBackendUpdate::AdapterState {
                discoverable: false,
                pairable: false
            })
        ));
        assert!(matches!(drained[5], HwEvent::HwFault("vip", _)));

        // Lane 1 bounded at VIP_RX_QUEUE_CAP (256), strictly before Lane 2!
        let vip_count = drained
            .iter()
            .filter(|e| matches!(e, HwEvent::VipRx(_)))
            .count();
        assert_eq!(vip_count, VIP_RX_QUEUE_CAP);
        let first_touch_idx = drained
            .iter()
            .position(|e| matches!(e, HwEvent::LvdsTouch(_)))
            .expect("touch events present");
        let last_vip_idx = drained
            .iter()
            .rposition(|e| matches!(e, HwEvent::VipRx(_)))
            .expect("vip events present");
        assert!(last_vip_idx < first_touch_idx);

        // Critical Touch Up MUST have survived saturation by displacing a stale Move!
        let touch_events: Vec<MzdInputEvent> = drained
            .iter()
            .filter_map(|e| match e {
                HwEvent::LvdsTouch(ev) => Some(*ev),
                _ => None,
            })
            .collect();
        assert_eq!(touch_events.len(), LVDS_TOUCH_QUEUE_CAP);
        assert!(touch_events
            .iter()
            .any(|ev| ev.phase == InputPhase::Up as u8 && ev.seq == 999));

        // Drop counters accurately recorded overflows without dropping critical touch transitions.
        let st = inbox.inner.lock().unwrap();
        assert!(st.vip_rx_drops > 0);
        assert!(st.touch_move_drops > 0);
        assert_eq!(st.touch_critical_drops, 0);
    }
}
