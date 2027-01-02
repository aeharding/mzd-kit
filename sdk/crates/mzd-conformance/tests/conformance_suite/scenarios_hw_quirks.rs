// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware-specific trace proof: Mazda3 quirks are absorbed strictly below `/run/mzd/*`.

use super::backend_mzdd::{RealMzddBackend, TraceHwStim};
use super::client_helpers::{connect_hal, recv_event_matching, send_cmd_expect};
use super::ConformanceBackend;
use mzd_hal_mazda_gen1::vip::{
    VipMessage, MSG_ENTERTAINMENT_MUTE_STATUS, MSG_POWER_MODE, MSG_SYS_POWER_STATE,
};
use mzd_protocol::{
    endpoint_path, AckStatus, GnssFixQuality, HalClient, HalCommand, HalEvent, HalFrame, MzdFlags,
    ReverseSource, SimInject, StateShmReader, TimeSource, VolumeEventOrigin, STATE_SHM_FILE,
};
use mzdd_core::gnss::GnssNmeaParser;
use mzdd_core::power::ACC_OFF_DEBOUNCE_MS;
use mzdd_core::time::{civil_to_utc_ms, NmeaTimeParser};
use std::time::Duration;

fn verify_gnss_rollover_and_epoch_filtering(b: &mut RealMzddBackend, hal: &mut HalClient) {
    // 5. GNSS NMEA-0183 1024-week GPS rollover (2006 -> unfolded to 2026) absorbed below API
    //    for BOTH EvtTimeObservation(Gnss) AND EvtGnssFix (0x0017) with unfolded $GPRMC TLV!
    let mut nmea = NmeaTimeParser::default();
    let body = "GPRMC,153045.250,A,4304.38,N,08924.07,W,0.0,0.0,250806,,,A";
    let csum = body.bytes().fold(0u8, |acc, c| acc ^ c);
    let sentence = format!("${body}*{csum:02X}\r\n");
    let parsed = nmea.push_bytes(sentence.as_bytes(), 9_000);
    assert_eq!(parsed.len(), 1);
    b.push_stim(TraceHwStim::TimeObs(parsed[0]));
    let got_gnss = recv_event_matching(hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::TimeObservation(o) if o.source == TimeSource::Gnss => Some(*o),
        _ => None,
    });
    assert!(got_gnss.valid);
    assert_eq!(
        got_gnss.utc_ms,
        civil_to_utc_ms(2026, 4, 10, 15, 30, 45, 250)
    );

    // 6. Full STA8088 NMEA epoch ($GPRMC+$GPGGA+$GPVTG+$PSTM*) emits both unfolded EvtGnssFix
    //    and EvtTimeObservation(Gnss) while silently ignoring proprietary $PSTM* frames.
    let mut gnss_parser = GnssNmeaParser::default();
    let frame = |body: &str| {
        let c = body.bytes().fold(0u8, |acc, b| acc ^ b);
        format!("${body}*{c:02X}\r\n")
    };
    let stream = format!(
        "{}{}{}{}",
        frame("GPRMC,153046.000,A,4304.3800,N,08924.0700,W,12.5,180.5,250806,,,A"),
        frame("GPGGA,153046.000,4304.3800,N,08924.0700,W,1,08,0.9,265.4,M,-34.2,M,,"),
        frame("GPVTG,180.5,T,,M,12.5,N,23.15,K,A"),
        frame("PSTMCPU,12.3,-1,98"),
    );
    let mut epochs = gnss_parser.push_bytes(stream.as_bytes(), 10_000);
    gnss_parser.flush_pending(&mut epochs);
    assert_eq!(epochs.len(), 1);
    let ep = epochs.pop().unwrap();
    b.push_stim(TraceHwStim::GnssEpoch(ep.fix, ep.time_obs));
    let got_fix = recv_event_matching(hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::GnssFix(fix) if fix.fix_quality == GnssFixQuality::Gps => Some(fix.clone()),
        _ => None,
    });
    assert_eq!(got_fix.satellites, 8);
    assert_eq!(got_fix.utc_ms, civil_to_utc_ms(2026, 4, 10, 15, 30, 46, 0));
    assert_eq!(got_fix.nmea_sentences.len(), 3);
    assert!(
        got_fix
            .nmea_sentences
            .iter()
            .any(|s| s.starts_with("$GPRMC,") && s.contains(",100426,")),
        "rolled-over $GPRMC date must be unfolded in TLV: {:?}",
        got_fix.nmea_sentences
    );
    assert!(
        !got_fix
            .nmea_sentences
            .iter()
            .any(|s| s.starts_with("$PSTM")),
        "proprietary $PSTM* must never leak into TLV_NMEA_SENTENCE"
    );
}

pub fn run_mzdd_absorbs_mazda_hardware_quirks_below_api() {
    let mut b = RealMzddBackend::start();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    // 1. Hardware `mzdd` ALWAYS rejects `0x0F00 CmdSimInject` fail-closed with `Unsupported`.
    send_cmd_expect(
        &mut hal,
        1,
        HalCommand::SimInject(SimInject::Reverse {
            engaged: true,
            source: ReverseSource::Sim,
        }),
        AckStatus::Unsupported,
        "mzdd-quirks",
    );
    assert!(!shm.read().is_reverse());

    // 2. Real Mazda3 Bose 0x019b double boot burst (< 500 ms) updates state silently
    //    (`EvtVolumeUi.user_initiated == false` — zero unsolicited popup!).
    b.inject_vip_hex("9b0104821000090000000000000000000000003b");
    let u1 = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::VolumeUi(u) => Some(*u),
        _ => None,
    });
    assert!(!u1.user_initiated);
    assert_eq!(u1.event_origin, VolumeEventOrigin::HardwareSync);
    assert_eq!(u1.level, 9);

    b.advance_ms(48);
    // Transient `0x019b` `sw_mute=1` (e.g. boot burst / engine cranking) MUST NOT drive UI mute (#52).
    b.inject_vip_hex("9b0104821001090000000000000000000000003c");
    let u2 = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::VolumeUi(u) => Some(*u),
        _ => None,
    });
    assert!(!u2.user_initiated);
    assert!(!u2.music_muted);

    // Authoritative `0x01aa` (`EntertainmentMuteStatus = 0x02`) sets `music_muted` cleanly.
    b.push_stim(TraceHwStim::VipWire(
        VipMessage::new(MSG_ENTERTAINMENT_MUTE_STATUS, &[0x02]).encode(),
    ));
    let u3 = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::VolumeUi(u) if u.music_muted => Some(*u),
        _ => None,
    });
    assert!(u3.music_muted);

    // 3. Transient VIP Reverse glitch (120 ms < 180 ms entry debounce) NEVER leaks to state.shm!
    b.inject_vip_hex("c0000801000100010001000000000000000000cc"); // byte[3]=1
    b.advance_ms(120);
    assert!(!shm.read().is_reverse());
    b.push_stim(TraceHwStim::VipWire(
        VipMessage::new(0x00c0, &[0, 1, 0, 0]).encode(),
    ));
    b.advance_ms(100);
    assert!(!shm.read().is_reverse());

    // 4. Public/Private CAN status (`0x0041 [0x02]` / `0x0044 [0x02]`) MUST NEVER drop `acc_on`
    //    or trigger shutdown; brief hardware `GPIO106` ACC dropout (< ACC_OFF_DEBOUNCE_MS = 3 s)
    //    NEVER emits EvtShutdownRequested!
    b.push_stim(TraceHwStim::VipWire(
        VipMessage::new(MSG_SYS_POWER_STATE, &[0x02]).encode(),
    ));
    b.push_stim(TraceHwStim::VipWire(
        VipMessage::new(MSG_POWER_MODE, &[0x02]).encode(),
    ));
    assert!(
        shm.read().is_acc_on(),
        "0x0041/0x0044 CAN bus status frames must NEVER drop acc_on"
    );
    b.push_stim(TraceHwStim::GpioAcc(false));
    b.advance_ms(ACC_OFF_DEBOUNCE_MS.saturating_sub(100));
    assert!(!shm.read().has_flag(MzdFlags::QUIESCING));
    b.push_stim(TraceHwStim::GpioAcc(true));
    assert!(shm.read().is_acc_on());
    while let Ok(Some(frame)) = hal.try_recv() {
        assert!(
            !matches!(frame, HalFrame::Event(HalEvent::ShutdownRequested { .. })),
            "brief ACC dropout (< ACC_OFF_DEBOUNCE_MS) must NEVER emit EvtShutdownRequested"
        );
    }

    verify_gnss_rollover_and_epoch_filtering(&mut b, &mut hal);
}
