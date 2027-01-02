// SPDX-License-Identifier: GPL-3.0-or-later
use super::alsa::{
    clamp_alsa_integer, compute_alsa_ops, make_mixer_elem_id, SNDRV_CTL_ELEM_ID_NAME_MAXLEN,
    SNDRV_CTL_ELEM_IFACE_MIXER, TLV320_PCM_UNITY,
};
use super::*;
use crate::vip::HW_ACC_SENSE_GPIO;
use mzd_protocol::{TimeObservation, TimeSource};
use mzdd_core::audio::AudioHwTarget;
use mzdd_core::rds::RdsRawGroup;
use mzdd_core::time::civil_to_utc_ms;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

#[test]
fn bt_coex_writer_writes_exact_polarity_and_rejects_symlinks() {
    let dir = std::env::temp_dir().join(format!("mzd-coex-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let node = dir.join("bt_coex_state");
    fs::write(&node, b"1\n").unwrap();

    write_bt_coex_to_path(&node, true).expect("wifi_priority=true");
    assert_eq!(fs::read_to_string(&node).unwrap(), "0\n");

    write_bt_coex_to_path(&node, false).expect("wifi_priority=false");
    assert_eq!(fs::read_to_string(&node).unwrap(), "1\n");

    let link = dir.join("bt_coex_symlink");
    std::os::unix::fs::symlink(&node, &link).unwrap();
    assert!(
        write_bt_coex_to_path(&link, true).is_err(),
        "O_NOFOLLOW must reject symlinked bt_coex_state node"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rs485_rds_port_decodes_sdlp_0x01_groups_from_stream() {
    use crate::sdlp::{encode_rds_tmc_payload, encode_sdlp_frame, SDLP_MSG_RDS_TMC};
    let dir = std::env::temp_dir().join(format!("mzd-sdlp-port-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("uart5_capture.bin");

    let groups = [
        RdsRawGroup {
            block_a: 0x54A1,
            block_b: 0x00A0,
            block_c: 0x0000,
            block_d: u16::from_be_bytes(*b"KE"),
        },
        RdsRawGroup {
            block_a: 0x54A1,
            block_b: 0x00A1,
            block_c: 0x0000,
            block_d: u16::from_be_bytes(*b"XP"),
        },
    ];
    let payload = encode_rds_tmc_payload([0; 5], &groups).unwrap();
    let wire = encode_sdlp_frame(SDLP_MSG_RDS_TMC, 0, 1, &payload).unwrap();
    fs::write(&path, &wire).unwrap();

    let file = File::open(&path).unwrap();
    let mut port = Rs485RdsPort::from_file(file);
    let mut out = Vec::new();
    let n = port.poll_rds_groups_into(&mut out);
    assert_eq!(n, wire.len());
    assert_eq!(out, groups);
    assert_eq!(port.stats().frames_ok, 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn alsa_control_uapi_elem_id_clamping_and_symlink_safety() {
    let line_id = make_mixer_elem_id(ALSA_CTL_LINE_PLAYBACK_SWITCH).expect("line id");
    assert_eq!(line_id.numid, 0);
    assert_eq!(line_id.iface, SNDRV_CTL_ELEM_IFACE_MIXER);
    assert_eq!(
        &line_id.name[..ALSA_CTL_LINE_PLAYBACK_SWITCH.len()],
        ALSA_CTL_LINE_PLAYBACK_SWITCH.as_bytes()
    );
    assert_eq!(line_id.name[ALSA_CTL_LINE_PLAYBACK_SWITCH.len()], 0);

    let pcm_id = make_mixer_elem_id(ALSA_CTL_PCM_PLAYBACK_VOLUME).expect("pcm id");
    assert_eq!(pcm_id.iface, SNDRV_CTL_ELEM_IFACE_MIXER);
    assert_eq!(
        &pcm_id.name[..ALSA_CTL_PCM_PLAYBACK_VOLUME.len()],
        ALSA_CTL_PCM_PLAYBACK_VOLUME.as_bytes()
    );
    assert_eq!(pcm_id.name[ALSA_CTL_PCM_PLAYBACK_VOLUME.len()], 0);

    // Reject empty, NUL-containing, or >= 44-byte control names.
    assert!(make_mixer_elem_id("").is_err());
    assert!(make_mixer_elem_id("PCM\0Volume").is_err());
    assert!(make_mixer_elem_id(&"A".repeat(SNDRV_CTL_ELEM_ID_NAME_MAXLEN)).is_err());

    // Range clamping bounds TLV320 PCM values safely.
    assert_eq!(clamp_alsa_integer(200, 0, 127), 127);
    assert_eq!(clamp_alsa_integer(-5, 0, 127), 0);
    assert_eq!(clamp_alsa_integer(84, 0, 127), 84);

    // `O_NOFOLLOW` rejects symlinked control nodes; regular file fails ioctl cleanly (ENOTTY).
    let dir = std::env::temp_dir().join(format!("mzd-alsa-ctl-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let regular = dir.join("not-a-control");
    fs::write(&regular, b"").unwrap();
    let link = dir.join("controlC0-link");
    std::os::unix::fs::symlink(&regular, &link).unwrap();
    assert!(AlsaControlDevice::open(&link).is_err());
    let mut dev = AlsaControlDevice::open(&regular).expect("open regular");
    assert!(dev.set_line_mute(true).is_err());
    assert!(dev.set_pcm_volume(100).is_err());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn linux_acc_gpio_pread_inverts_active_low_and_debounces_edges() {
    let dir = std::env::temp_dir().join(format!("mzd-acc-gpio-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let val_path = dir.join("value");
    // Start in Door-Open Pre-Wake: raw sysfs "1\n" => ACC OFF (false).
    fs::write(&val_path, b"1\n").unwrap();
    let f = File::open(&val_path).unwrap();
    let mut acc = LinuxAccGpio::from_file(HW_ACC_SENSE_GPIO, f, false);
    assert!(acc.is_open());
    assert!(!acc.confirmed_acc_on());

    // Steady raw "1\n" emits no edges.
    for _ in 0..5 {
        assert_eq!(acc.poll_edge(), None);
    }

    // Flip raw "0\n" (ACC ON): first 2 polls debounce, 3rd emits Some(true).
    fs::write(&val_path, b"0\n").unwrap();
    assert_eq!(acc.poll_edge(), None);
    assert_eq!(acc.poll_edge(), None);
    assert_eq!(acc.poll_edge(), Some(true));
    assert!(acc.confirmed_acc_on());
    // Steady raw "0\n" emits zero further edges (bench CMU / driving).
    for _ in 0..5 {
        assert_eq!(acc.poll_edge(), None);
    }

    let _ = fs::remove_dir_all(&dir);
}

fn open_gnss_pty_pair() -> (File, PathBuf) {
    use std::ffi::CStr;
    use std::os::unix::io::FromRawFd;

    let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    assert!(master_fd >= 0, "posix_openpt failed");
    let master = unsafe { File::from_raw_fd(master_fd) };
    assert_eq!(unsafe { libc::grantpt(master_fd) }, 0, "grantpt failed");
    assert_eq!(unsafe { libc::unlockpt(master_fd) }, 0, "unlockpt failed");
    let slave_ptr = unsafe { libc::ptsname(master_fd) };
    assert!(!slave_ptr.is_null(), "ptsname returned null");
    let slave_path = PathBuf::from(
        unsafe { CStr::from_ptr(slave_ptr) }
            .to_str()
            .expect("utf8 ptsname"),
    );
    (master, slave_path)
}

fn assert_gnss_port_115200_8n1_readonly(fd: std::os::unix::io::RawFd) {
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(fd, &mut tio), 0);
        assert_eq!(libc::cfgetispeed(&tio), libc::B115200);
        assert_eq!(tio.c_cflag & libc::CSIZE, libc::CS8);
        assert_eq!(tio.c_cflag & libc::PARENB, 0);
        assert_eq!(tio.c_cflag & libc::CSTOPB, 0);
        assert_eq!(tio.c_cflag & libc::CRTSCTS, 0);
    }
    let wr = unsafe { libc::write(fd, b"$PSTM\r\n".as_ptr().cast(), 7) };
    assert_eq!(wr, -1, "write to O_RDONLY GNSS serial FD must fail");
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
}

#[test]
fn gnss_uart_port_real_pty_115200_readonly_sta8088_decode_and_checksum_gate() {
    use mzd_protocol::{is_valid_gnss_nmea_sentence, GnssFixQuality};

    let (mut master, slave_path) = open_gnss_pty_pair();

    // Symlink to the PTY slave MUST be rejected fail-closed (`O_NOFOLLOW`).
    let dir = std::env::temp_dir().join(format!("mzd-gnss-pty-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let sym = dir.join("ttymxc2-link");
    std::os::unix::fs::symlink(&slave_path, &sym).unwrap();
    assert!(
        GnssUartPort::open(&sym).is_err(),
        "O_NOFOLLOW must reject symlinked GNSS TTY"
    );

    // Open real PTY slave via GnssUartPort (strictly O_RDONLY @ 115200 8N1 raw).
    let mut port = GnssUartPort::open(&slave_path).expect("open PTY slave");
    assert_gnss_port_115200_8n1_readonly(port.raw_fd());

    // Feed realistic STA8088 burst: proprietary $PSTM*, bad-checksum $GPRMC, then valid
    // 1024-week rolled-over $GPRMC (2006-08-25 -> 2026-04-10) + $GPGGA + $GPVTG.
    fn nmea(body: &str) -> String {
        let c = body.bytes().fold(0u8, |acc, b| acc ^ b);
        format!("${body}*{c:02X}\r\n")
    }
    let mut wire = String::new();
    wire.push_str("$PSTMCPU,100,-1,98*4E\r\n");
    wire.push_str("$GPRMC,153045.250,A,3414.41764,N,07752.90102,W,12.50,180.25,250806,,,A*00\r\n");
    wire.push_str(&nmea(
        "GPRMC,153045.250,A,3414.41764,N,07752.90102,W,12.50,180.25,250806,,,A",
    ));
    wire.push_str(&nmea(
        "GPGGA,153045.250,3414.41764,N,07752.90102,W,1,09,1.25,12.34,M,-33.80,M,,",
    ));
    wire.push_str(&nmea("GPVTG,180.25,T,,M,12.50,N,23.15,K,A"));
    master.write_all(wire.as_bytes()).unwrap();
    master.flush().unwrap();

    let mut epochs = Vec::new();
    for _ in 0..10 {
        let mut batch = Vec::new();
        port.poll_epochs_into(15_000, &mut batch);
        epochs.extend(batch);
        if !epochs.is_empty() {
            break;
        }
    }
    assert_eq!(epochs.len(), 1, "expected 1 completed STA8088 epoch");
    let ep = &epochs[0];
    assert!(ep.fix.has_valid_fix());
    assert_eq!(ep.fix.fix_quality, GnssFixQuality::Gps);
    assert_eq!(ep.fix.satellites, 9);
    assert_eq!(ep.fix.lat_e7, Some(342_402_940));
    assert_eq!(ep.fix.lon_e7, Some(-778_816_837));
    assert_eq!(ep.fix.alt_mm, Some(12_340));
    assert_eq!(ep.fix.speed_cm_s, Some(643));
    assert_eq!(ep.fix.heading_mdeg, Some(180_250));
    assert_eq!(ep.fix.hdop_e2, Some(125));
    assert_eq!(ep.fix.nmea_sentences.len(), 3);
    assert!(ep
        .fix
        .nmea_sentences
        .iter()
        .all(|s| is_valid_gnss_nmea_sentence(s)));
    let tobs = ep.time_obs.expect("EvtTimeObservation(Gnss) emitted");
    assert_eq!(tobs.source, TimeSource::Gnss);
    assert!(tobs.valid);
    assert_eq!(tobs.utc_ms, civil_to_utc_ms(2026, 4, 10, 15, 30, 45, 250));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wl12xx_bt_coex_cache_hits_and_reprobes_on_stale_path() {
    let dir = std::env::temp_dir().join(format!("mzd-coex-cache-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let plat = dir.join("platform");
    let empty_dir = dir.join("empty");
    let dbg = dir.join("debugfs");
    fs::create_dir_all(plat.join("wl12xx.1.auto")).unwrap();
    fs::create_dir_all(&empty_dir).unwrap();
    fs::create_dir_all(&dbg).unwrap();
    let node1 = plat.join("wl12xx.1.auto/bt_coex_state");
    fs::write(&node1, b"1\n").unwrap();
    let missing_default = dir.join("missing/bt_coex_state");
    let cache: Mutex<Option<PathBuf>> = Mutex::new(None);

    // First call discovers wl12xx.1.auto and populates cache.
    assert!(write_wl12xx_bt_coex_cached(
        &cache,
        &missing_default,
        &plat,
        &dbg,
        true
    ));
    assert_eq!(fs::read_to_string(&node1).unwrap(), "0\n");
    assert_eq!(cache.lock().unwrap().as_ref(), Some(&node1));

    // Second call uses cached path directly even when platform_dir is empty!
    assert!(write_wl12xx_bt_coex_cached(
        &cache,
        &missing_default,
        &empty_dir,
        &dbg,
        false
    ));
    assert_eq!(fs::read_to_string(&node1).unwrap(), "1\n");

    // Stale cache (node1 removed, wl12xx.2.auto bound) invalidates and re-discovers seamlessly.
    fs::remove_file(&node1).unwrap();
    fs::create_dir_all(plat.join("wl12xx.2.auto")).unwrap();
    let node2 = plat.join("wl12xx.2.auto/bt_coex_state");
    fs::write(&node2, b"1\n").unwrap();
    assert!(write_wl12xx_bt_coex_cached(
        &cache,
        &missing_default,
        &plat,
        &dbg,
        true
    ));
    assert_eq!(fs::read_to_string(&node2).unwrap(), "0\n");
    assert_eq!(cache.lock().unwrap().as_ref(), Some(&node2));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wifi_sta_dump_parser_and_idle_eviction_policy() {
    let sample = "\
Station de:a0:20:bc:52:4f (on wlan0)
\tinactive time:\t120 ms
\trx bytes:\t123456
\trx packets:\t1200
\ttx packets:\t4500
Station 58:E2:8F:45:90:A8 (on wlan0)
\tinactive time:\t718720 ms
\trx packets:\t410
\ttx packets:\t980
Station 00:00:00:00:00:00 (on wlan0)
\tinactive time:\t999999 ms
";
    let stas = parse_iw_station_dump(sample);
    assert_eq!(stas.len(), 2);
    assert_eq!(stas[0].mac, "de:a0:20:bc:52:4f");
    assert_eq!(stas[0].inactive_ms, Some(120));
    assert_eq!(stas[0].rx_packets, 1200);
    assert_eq!(stas[0].tx_packets, 4500);
    assert_eq!(stas[1].mac, "58:e2:8f:45:90:a8");
    assert_eq!(stas[1].inactive_ms, Some(718_720));

    // Dual STA with active iPhone 17 (120 ms) + idle Bench SE (718 s) -> evicts ONLY Bench SE!
    assert_eq!(
        select_idle_wifi_stas_to_evict(&stas, IDLE_STA_EVICT_THRESHOLD_MS, ACTIVE_STA_CEILING_MS),
        vec!["58:e2:8f:45:90:a8".to_string()]
    );

    // Solo STA is NEVER evicted even if idle for minutes.
    assert!(select_idle_wifi_stas_to_evict(
        &stas[1..2],
        IDLE_STA_EVICT_THRESHOLD_MS,
        ACTIVE_STA_CEILING_MS
    )
    .is_empty());

    // If BOTH STAs are idle (> active_ceiling_ms), neither is evicted.
    let both_idle = vec![
        WifiStationInfo {
            mac: "aa:bb:cc:dd:ee:01".into(),
            inactive_ms: Some(9_000),
            rx_packets: 10,
            tx_packets: 10,
        },
        WifiStationInfo {
            mac: "aa:bb:cc:dd:ee:02".into(),
            inactive_ms: Some(25_000),
            rx_packets: 10,
            tx_packets: 10,
        },
    ];
    assert!(select_idle_wifi_stas_to_evict(
        &both_idle,
        IDLE_STA_EVICT_THRESHOLD_MS,
        ACTIVE_STA_CEILING_MS
    )
    .is_empty());

    // Missing inactive_ms fails safe (never evicted).
    let missing_inactive = vec![
        stas[0].clone(),
        WifiStationInfo {
            mac: "aa:bb:cc:dd:ee:03".into(),
            inactive_ms: None,
            rx_packets: 0,
            tx_packets: 0,
        },
    ];
    assert!(select_idle_wifi_stas_to_evict(
        &missing_inactive,
        IDLE_STA_EVICT_THRESHOLD_MS,
        ACTIVE_STA_CEILING_MS
    )
    .is_empty());
}

#[test]
fn hostapd_deauth_sta_sends_reason4_over_unix_dgram_and_rejects_symlinks() {
    let dir = std::env::temp_dir().join(format!("mzd-hostapd-ctrl-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let srv_path = dir.join("wlan0");
    let srv = UnixDatagram::bind(&srv_path).unwrap();
    srv.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

    let srv_thread = thread::spawn(move || {
        let mut buf = [0u8; 128];
        let (n, peer) = srv.recv_from(&mut buf).expect("recv cmd");
        let cmd = String::from_utf8_lossy(&buf[..n]).to_string();
        let peer_path = peer.as_pathname().expect("peer bound path");
        srv.send_to(b"OK\n", peer_path).expect("send OK");
        cmd
    });

    hostapd_deauth_sta(&srv_path, "58:E2:8F:45:90:A8").expect("deauth OK");
    assert_eq!(
        srv_thread.join().unwrap(),
        "DEAUTHENTICATE 58:e2:8f:45:90:a8 reason=4"
    );

    // Symlinked control socket and invalid MACs MUST fail closed.
    let sym = dir.join("wlan0-sym");
    std::os::unix::fs::symlink(&srv_path, &sym).unwrap();
    assert!(hostapd_deauth_sta(&sym, "58:e2:8f:45:90:a8").is_err());
    assert!(hostapd_deauth_sta(&srv_path, "bad-mac").is_err());
    assert!(hostapd_deauth_sta(&srv_path, "ff:ff:ff:ff:ff:ff").is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bt_mgmt_audio_service_class_wire_layout_and_state_machine() {
    use std::collections::VecDeque;

    // Verify exact 16-byte LE wire layout for PnP UUID 00001200-0000-1000-8000-00805f9b34fb.
    assert_eq!(BT_UUID_PNP_INFO_LE[0], 0xfb);
    assert_eq!(BT_UUID_PNP_INFO_LE[12], 0x00);
    assert_eq!(BT_UUID_PNP_INFO_LE[13], 0x12);
    assert_eq!(BT_UUID_PNP_INFO_LE[15], 0x00);
    assert_eq!(hci_index_from_adapter_path("/org/bluez/hci0"), 0);
    assert_eq!(hci_index_from_adapter_path("/org/bluez/hci2"), 2);
    assert_eq!(hci_index_from_adapter_path("/org/bluez/invalid"), 0);

    let cmd = encode_bt_mgmt_cmd(
        BT_MGMT_OP_ADD_UUID,
        0,
        &encode_mgmt_add_uuid_params(&BT_UUID_PNP_INFO_LE, BT_COD_SVC_HINT_AUDIO),
    );
    assert_eq!(cmd.len(), BT_MGMT_HDR_SIZE + 17);
    assert_eq!(&cmd[0..2], &0x0010u16.to_le_bytes());
    assert_eq!(&cmd[2..4], &0x0000u16.to_le_bytes());
    assert_eq!(&cmd[4..6], &17u16.to_le_bytes());
    assert_eq!(&cmd[6..22], &BT_UUID_PNP_INFO_LE);
    assert_eq!(cmd[22], 0x20);

    struct MockMgmt {
        sent: Vec<(u16, u16, Vec<u8>)>,
        replies: VecDeque<BtMgmtEventFrame>,
    }
    impl BtMgmtTransport for MockMgmt {
        fn send_cmd(&mut self, opcode: u16, hci_index: u16, params: &[u8]) -> Result<(), String> {
            self.sent.push((opcode, hci_index, params.to_vec()));
            Ok(())
        }
        fn recv_event(&mut self, _timeout: Duration) -> Result<Option<BtMgmtEventFrame>, String> {
            Ok(self.replies.pop_front())
        }
    }

    // Case 1: Normal BlueZ boot (0x1200 already present) -> REMOVE returns 0x00, unrelated
    // async event skipped cleanly, ADD returns dev_class [0x08, 0x04, 0x20] => 0x200408!
    let mut mock = MockMgmt {
        sent: Vec::new(),
        replies: VecDeque::from([
            BtMgmtEventFrame {
                event: 0x0007, // unrelated MGMT_EV_CLASS_OF_DEV_CHANGED
                index: 0,
                params: vec![0x08, 0x04, 0x00],
            },
            BtMgmtEventFrame {
                event: BT_MGMT_EV_CMD_COMPLETE,
                index: 0,
                params: vec![0x11, 0x00, BT_MGMT_STATUS_SUCCESS, 0x08, 0x04, 0x00],
            },
            BtMgmtEventFrame {
                event: BT_MGMT_EV_CMD_COMPLETE,
                index: 0,
                params: vec![0x10, 0x00, BT_MGMT_STATUS_SUCCESS, 0x08, 0x04, 0x20],
            },
        ]),
    };
    let cod = ensure_bt_audio_service_class_with(&mut mock, 0).expect("CoD 0x200408");
    assert_eq!(cod, 0x0020_0408);
    assert_eq!(mock.sent.len(), 2);
    assert_eq!(mock.sent[0].0, BT_MGMT_OP_REMOVE_UUID);
    assert_eq!(mock.sent[0].2.as_slice(), &BT_UUID_PNP_INFO_LE);
    assert_eq!(mock.sent[1].0, BT_MGMT_OP_ADD_UUID);
    assert_eq!(mock.sent[1].2.len(), 17);
    assert_eq!(mock.sent[1].2[16], BT_COD_SVC_HINT_AUDIO);

    // Case 2: 0x1200 absent -> REMOVE returns INVALID_PARAMS (0x0d, tolerated), ADD succeeds!
    let mut mock2 = MockMgmt {
        sent: Vec::new(),
        replies: VecDeque::from([
            BtMgmtEventFrame {
                event: BT_MGMT_EV_CMD_STATUS,
                index: 1,
                params: vec![0x11, 0x00, BT_MGMT_STATUS_INVALID_PARAMS],
            },
            BtMgmtEventFrame {
                event: BT_MGMT_EV_CMD_COMPLETE,
                index: 1,
                params: vec![0x10, 0x00, BT_MGMT_STATUS_SUCCESS, 0x08, 0x04, 0x20],
            },
        ]),
    };
    assert_eq!(
        ensure_bt_audio_service_class_with(&mut mock2, 1).expect("CoD after absent remove"),
        0x0020_0408
    );

    // Case 3: Unexpected REMOVE failure or ADD failure MUST return loud Err!
    let mut mock_err = MockMgmt {
        sent: Vec::new(),
        replies: VecDeque::from([BtMgmtEventFrame {
            event: BT_MGMT_EV_CMD_STATUS,
            index: 0,
            params: vec![0x11, 0x00, 0x14], // Permission Denied
        }]),
    };
    assert!(ensure_bt_audio_service_class_with(&mut mock_err, 0).is_err());

    let mut mock_no_audio = MockMgmt {
        sent: Vec::new(),
        replies: VecDeque::from([
            BtMgmtEventFrame {
                event: BT_MGMT_EV_CMD_COMPLETE,
                index: 0,
                params: vec![0x11, 0x00, BT_MGMT_STATUS_SUCCESS, 0x08, 0x04, 0x00],
            },
            BtMgmtEventFrame {
                event: BT_MGMT_EV_CMD_COMPLETE,
                index: 0,
                params: vec![0x10, 0x00, BT_MGMT_STATUS_SUCCESS, 0x08, 0x04, 0x00],
            },
        ]),
    };
    assert!(ensure_bt_audio_service_class_with(&mut mock_no_audio, 0).is_err());
}

#[test]
fn compute_alsa_ops_keeps_tlv320_pcm_unity_across_bose_and_standard_trims() {
    let bose_hot = AudioHwTarget {
        step: 24,
        max_volume: 63,
        muted: false,
        bose_amp: true,
    };
    // Initial cold boot (Bose or Standard): configures Line Playback Switch AND pins TLV320 PCM = 127.
    assert_eq!(
        compute_alsa_ops(bose_hot, None),
        (true, true, TLV320_PCM_UNITY)
    );
    // Repeated identical target: zero ioctls.
    assert_eq!(
        compute_alsa_ops(bose_hot, Some(bose_hot)),
        (false, false, TLV320_PCM_UNITY)
    );
    // Dynamic Bose -> Standard trim change & volume step change: NEVER slashes TLV320 PCM (#52);
    // hardware attenuation lives strictly in the TAU while TLV320 PCM remains pinned at unity 127!
    let std_target = AudioHwTarget {
        step: 20,
        max_volume: 63,
        muted: false,
        bose_amp: false,
    };
    assert_eq!(
        compute_alsa_ops(std_target, Some(bose_hot)),
        (false, false, TLV320_PCM_UNITY)
    );
    // Cold boot directly on non-Bose Standard trim also pins PCM = 127 unity gain.
    assert_eq!(
        compute_alsa_ops(std_target, None),
        (true, true, TLV320_PCM_UNITY)
    );
    // Dynamic Standard -> Bose trim change: stays at PCM = 127 with zero redundant ioctls.
    assert_eq!(
        compute_alsa_ops(bose_hot, Some(std_target)),
        (false, false, TLV320_PCM_UNITY)
    );
}

#[test]
fn read_rtc_observation_handles_missing_node_and_non_rtc_ioctl_failure() {
    let dir = std::env::temp_dir().join(format!("mzd-rtc-probe-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    // Missing path -> None (no hardware RTC present).
    let missing = dir.join("missing-rtc0");
    assert_eq!(read_rtc_observation(&missing, 42), None);

    // Regular file exists -> ioctl(RTC_RD_TIME) returns ENOTTY -> fail-closed invalid observation.
    let fake = dir.join("fake-rtc0");
    fs::write(&fake, b"").unwrap();
    let obs = read_rtc_observation(&fake, 42).expect("existing non-RTC yields invalid obs");
    assert_eq!(obs, TimeObservation::invalid(TimeSource::Rtc, 42));

    let _ = fs::remove_dir_all(&dir);
}
