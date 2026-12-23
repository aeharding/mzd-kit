// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-allocation Linux hardware workers for Mazda Connect Gen-1:
//! - [`LinuxReverseGpio`]: pre-opened `GPIO43` (`DI_VIP_SHIFTR`) `pread` poller (0 heap allocs/tick)
//! - [`LinuxAccGpio`]: pre-opened `GPIO106` (`DI_ACC_SENSE`, active-low) `pread` edge poller
//! - [`AsyncAlsaWorker`]: non-blocking coalescing TI TLV320AIC310x card 0 ALSA worker
//! - [`Rs485RdsPort`]: receive-only UART5 (`/dev/ttymxc4`, 500 kbps 8N1) + `GPIO102` RS-485 RDS port
//! - [`GnssUartPort`]: receive-only UART3 (`/dev/ttymxc2`, 115200 8N1) ST Teseo II `STA8088` GNSS port

use crate::sdlp::{decode_sdlp_payload, SdlpDecoder, SdlpMessage, SdlpStats};
use crate::vip::{
    linux::{open_gpio_input_file, pread_gpio_bool},
    HW_ACC_SENSE_GPIO, HW_REVERSE_GPIO, HW_RS485_BUF_EN_GPIO,
};
use mzd_protocol::{TimeObservation, TimeSource};
use mzdd_core::audio::{volume_to_tlv320_pcm, AudioHwTarget};
use mzdd_core::gnss::{GnssEpoch, GnssNmeaParser};
use mzdd_core::power::AccGpioDebouncer;
use mzdd_core::rds::RdsRawGroup;
use mzdd_core::reverse::GpioFaultFilter;
use mzdd_core::time::civil_to_utc_ms;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

pub const ALSA_CONTROL_DEV: &str = "/dev/snd/controlC0";
pub const ALSA_CTL_LINE_PLAYBACK_SWITCH: &str = "Line Playback Switch";
pub const ALSA_CTL_PCM_PLAYBACK_VOLUME: &str = "PCM Playback Volume";
pub const UART3_GNSS_DEV: &str = "/dev/ttymxc2";
pub const UART5_RDS_DEV: &str = "/dev/ttymxc4";
/// Primary Mazda Connect Gen-1 TI WL1285Q SoftGemini BT/Wi-Fi coex sysfs control node.
pub const WL12XX_BT_COEX_DEFAULT_PATH: &str =
    "/sys/bus/platform/devices/wl12xx.0.auto/bt_coex_state";
/// Isolated CarPlay AP interface & `hostapd` UNIX `SOCK_DGRAM` control socket.
pub const WIFI_AP_IFACE: &str = "wlan0";
pub const HOSTAPD_WLAN0_CTRL_SOCK: &str = "/var/run/hostapd/wlan0";
/// Idle STA eviction policy: when >= 2 STAs are associated on `wlan0` while an active phone is
/// streaming (`inactive_ms <= ACTIVE_STA_CEILING_MS`), evict any displaced peer that has been
/// silent for >= `IDLE_STA_EVICT_THRESHOLD_MS` so `wl1285q` exits dual-STA PS arbitration (`0x0c`).
pub const IDLE_STA_EVICT_THRESHOLD_MS: u64 = 5_000;
pub const ACTIVE_STA_CEILING_MS: u64 = 2_000;

/// Linux Bluetooth Management (MGMT) UAPI constants (`include/net/bluetooth/{mgmt.h,hci_sock.h}`).
pub const BT_AF_BLUETOOTH: libc::c_int = 31;
pub const BT_PROTO_HCI: libc::c_int = 1;
pub const BT_HCI_DEV_NONE: u16 = 0xffff;
pub const BT_HCI_CHANNEL_CONTROL: u16 = 3;
pub const BT_MGMT_HDR_SIZE: usize = 6;
pub const BT_MGMT_OP_ADD_UUID: u16 = 0x0010;
pub const BT_MGMT_OP_REMOVE_UUID: u16 = 0x0011;
pub const BT_MGMT_EV_CMD_COMPLETE: u16 = 0x0001;
pub const BT_MGMT_EV_CMD_STATUS: u16 = 0x0002;
pub const BT_MGMT_STATUS_SUCCESS: u8 = 0x00;
pub const BT_MGMT_STATUS_INVALID_PARAMS: u8 = 0x0d;
/// Bluetooth SIG PnP Information UUID (`00001200-0000-1000-8000-00805f9b34fb`) in 16-byte
/// little-endian MGMT wire order (matching BlueZ `htob128` & Linux `net/bluetooth/mgmt.c`).
pub const BT_UUID_PNP_INFO_LE: [u8; 16] = [
    0xfb, 0x34, 0x9b, 0x5f, 0x80, 0x00, 0x00, 0x80, 0x00, 0x10, 0x00, 0x00, 0x00, 0x12, 0x00, 0x00,
];
/// Service Class hint bit for Audio (`0x20` -> bit 21 / `0x200000` in 24-bit Class of Device).
pub const BT_COD_SVC_HINT_AUDIO: u8 = 0x20;

static WL12XX_BT_COEX_CACHE: Mutex<Option<PathBuf>> = Mutex::new(None);
static HOSTAPD_CTRL_SEQ: AtomicU64 = AtomicU64::new(0);

/// Write WL1285Q `bt_coex_state` to a specific sysfs/debugfs path (`O_NOFOLLOW | O_CLOEXEC`):
/// - `wifi_priority == true`  -> `"0\n"` (silence BT coex arbitration for uncontested 2.4 GHz Wi-Fi)
/// - `wifi_priority == false` -> `"1\n"` (enable BT/Wi-Fi coex — default & mandatory during BT pairing)
pub fn write_bt_coex_to_path(path: &Path, wifi_priority: bool) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let val: &[u8] = if wifi_priority { b"0\n" } else { b"1\n" };
    f.write_all(val)
}

/// Cached `wl12xx/bt_coex_state` writer with automatic stale-path invalidation & re-discovery.
#[must_use = "check whether bt_coex_state write succeeded and retry/log on failure"]
pub fn write_wl12xx_bt_coex_cached(
    cache: &Mutex<Option<PathBuf>>,
    default_path: &Path,
    platform_dir: &Path,
    debugfs_dir: &Path,
    wifi_priority: bool,
) -> bool {
    let cached = cache.lock().ok().and_then(|g| g.clone());
    if let Some(path) = cached {
        if write_bt_coex_to_path(&path, wifi_priority).is_ok() {
            return true;
        }
        if let Ok(mut g) = cache.lock() {
            if g.as_ref() == Some(&path) {
                *g = None;
            }
        }
    }

    let store_hit = |found: PathBuf| -> bool {
        if let Ok(mut g) = cache.lock() {
            *g = Some(found);
        }
        true
    };

    if write_bt_coex_to_path(default_path, wifi_priority).is_ok() {
        return store_hit(default_path.to_path_buf());
    }
    if let Ok(entries) = fs::read_dir(platform_dir) {
        for ent in entries.flatten() {
            let name = ent.file_name();
            if name.to_string_lossy().starts_with("wl12xx") {
                let candidate = ent.path().join("bt_coex_state");
                if write_bt_coex_to_path(&candidate, wifi_priority).is_ok() {
                    return store_hit(candidate);
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(debugfs_dir) {
        for ent in entries.flatten() {
            let candidate = ent.path().join("wlcore/bt_coex_state");
            if write_bt_coex_to_path(&candidate, wifi_priority).is_ok() {
                return store_hit(candidate);
            }
        }
    }
    false
}

/// Single-writer Layer-1 `wl12xx/bt_coex_state` updater (Fork B).
/// Caches the discovered `/sys/bus/platform/devices/wl12xx*.auto/bt_coex_state` node across
/// toggles (zero repeated `read_dir` scans!) and re-probes transparently if the node rebinds.
#[must_use = "check whether bt_coex_state write succeeded and retry/log on failure"]
pub fn write_wl12xx_bt_coex(wifi_priority: bool) -> bool {
    write_wl12xx_bt_coex_cached(
        &WL12XX_BT_COEX_CACHE,
        Path::new(WL12XX_BT_COEX_DEFAULT_PATH),
        Path::new("/sys/bus/platform/devices"),
        Path::new("/sys/kernel/debug/ieee80211"),
        wifi_priority,
    )
}

/// Strict lowercase/uppercase unicast Wi-Fi MAC validator (`xx:xx:xx:xx:xx:xx`).
pub fn is_valid_wifi_sta_mac(mac: &str) -> bool {
    let b = mac.as_bytes();
    if b.len() != 17 {
        return false;
    }
    for (idx, &ch) in b.iter().enumerate() {
        if idx % 3 == 2 {
            if ch != b':' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    !mac.eq_ignore_ascii_case("00:00:00:00:00:00") && !mac.eq_ignore_ascii_case("ff:ff:ff:ff:ff:ff")
}

/// Parsed per-station snapshot from `/usr/bin/iw dev <iface> station dump`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiStationInfo {
    pub mac: String,
    pub inactive_ms: Option<u64>,
    pub rx_packets: u64,
    pub tx_packets: u64,
}

/// Pure parser for `/usr/bin/iw dev <iface> station dump` output.
pub fn parse_iw_station_dump(output: &str) -> Vec<WifiStationInfo> {
    let mut stations = Vec::new();
    let mut current: Option<WifiStationInfo> = None;

    for raw_line in output.lines() {
        if let Some(rest) = raw_line.strip_prefix("Station ") {
            if let Some(prev) = current.take() {
                stations.push(prev);
            }
            if let Some(mac_tok) = rest.split_whitespace().next() {
                if is_valid_wifi_sta_mac(mac_tok) {
                    current = Some(WifiStationInfo {
                        mac: mac_tok.to_ascii_lowercase(),
                        inactive_ms: None,
                        rx_packets: 0,
                        tx_packets: 0,
                    });
                }
            }
            continue;
        }
        let Some(sta) = current.as_mut() else {
            continue;
        };
        let trimmed = raw_line.trim();
        if let Some(val) = trimmed.strip_prefix("inactive time:") {
            if let Some(num) = val.split_whitespace().next() {
                if let Ok(ms) = num.parse::<u64>() {
                    sta.inactive_ms = Some(ms);
                }
            }
        } else if let Some(val) = trimmed.strip_prefix("rx packets:") {
            if let Some(num) = val.split_whitespace().next() {
                if let Ok(pkts) = num.parse::<u64>() {
                    sta.rx_packets = pkts;
                }
            }
        } else if let Some(val) = trimmed.strip_prefix("tx packets:") {
            if let Some(num) = val.split_whitespace().next() {
                if let Ok(pkts) = num.parse::<u64>() {
                    sta.tx_packets = pkts;
                }
            }
        }
    }
    if let Some(prev) = current.take() {
        stations.push(prev);
    }
    stations
}

/// Select displaced idle Wi-Fi STAs to evict from an isolated local AP (`wlan0`).
///
/// Safety invariants:
/// - Never evicts when `< 2` STAs are associated (solo phone is strictly untouched).
/// - Never evicts unless at least one STA is actively streaming (`inactive_ms <= active_ceiling_ms`).
/// - Evicts only OTHER STAs whose explicitly reported `inactive_ms >= idle_threshold_ms`.
pub fn select_idle_wifi_stas_to_evict(
    stations: &[WifiStationInfo],
    idle_threshold_ms: u64,
    active_ceiling_ms: u64,
) -> Vec<String> {
    if stations.len() < 2 {
        return Vec::new();
    }
    let Some((active_idx, active_sta)) = stations
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.inactive_ms.map(|ms| (i, s, ms)))
        .min_by(|(_, a, ams), (_, b, bms)| {
            ams.cmp(bms).then_with(|| {
                b.tx_packets
                    .saturating_add(b.rx_packets)
                    .cmp(&a.tx_packets.saturating_add(a.rx_packets))
            })
        })
        .map(|(i, s, _)| (i, s))
    else {
        return Vec::new();
    };
    if active_sta.inactive_ms.unwrap_or(u64::MAX) > active_ceiling_ms {
        return Vec::new();
    }
    stations
        .iter()
        .enumerate()
        .filter(|(i, s)| {
            *i != active_idx && s.inactive_ms.is_some_and(|ms| ms >= idle_threshold_ms)
        })
        .map(|(_, s)| s.mac.clone())
        .collect()
}

struct EphemeralSockCleanup(PathBuf);
impl Drop for EphemeralSockCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Evict a single MAC via `hostapd`'s UNIX `SOCK_DGRAM` control socket (`DEAUTHENTICATE <mac> reason=4`).
/// Sends an IEEE 802.11 Deauthentication frame (reason 4: inactivity) and clears both `hostapd`
/// and kernel `nl80211` STA state without spawning any external CLI.
pub fn hostapd_deauth_sta(ctrl_sock: &Path, mac: &str) -> io::Result<()> {
    if !is_valid_wifi_sta_mac(mac) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid Wi-Fi STA MAC address",
        ));
    }
    let meta = fs::symlink_metadata(ctrl_sock)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "hostapd control path is not a regular UNIX socket",
        ));
    }
    let seq = HOSTAPD_CTRL_SEQ.fetch_add(1, Ordering::Relaxed);
    let client_dir = if fs::symlink_metadata("/run/mzd")
        .is_ok_and(|m| m.file_type().is_dir() && !m.file_type().is_symlink())
    {
        PathBuf::from("/run/mzd")
    } else {
        std::env::temp_dir()
    };
    let client_path = client_dir.join(format!(
        "mzd-hostapd-ctrl-{}-{seq}.sock",
        std::process::id()
    ));
    let _ = fs::remove_file(&client_path);
    let sock = UnixDatagram::bind(&client_path)?;
    let _cleanup = EphemeralSockCleanup(client_path);
    sock.set_read_timeout(Some(Duration::from_millis(500)))?;
    sock.set_write_timeout(Some(Duration::from_millis(500)))?;
    sock.connect(ctrl_sock)?;
    let cmd = format!("DEAUTHENTICATE {} reason=4", mac.to_ascii_lowercase());
    sock.send(cmd.as_bytes())?;
    let mut reply = [0u8; 64];
    let n = sock.recv(&mut reply)?;
    if reply[..n].starts_with(b"OK") {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "hostapd ctrl reply: {}",
            String::from_utf8_lossy(&reply[..n]).trim()
        )))
    }
}

fn iw_del_wifi_sta(iface: &str, mac: &str) -> bool {
    if !is_valid_wifi_sta_mac(mac) {
        return false;
    }
    Command::new("/usr/bin/iw")
        .args(["dev", iface, "station", "del", &mac.to_ascii_lowercase()])
        .status()
        .is_ok_and(|st| st.success())
}

/// Inspect `wlan0` STAs and evict any displaced idle peer(s) while an active peer is streaming.
/// Uses `hostapd` `DEAUTHENTICATE <mac> reason=4` first, falling back to `iw dev <iface> station del`.
pub fn evict_idle_wifi_stas(iface: &str, ctrl_sock: &Path) -> Vec<String> {
    let Ok(out) = Command::new("/usr/bin/iw")
        .args(["dev", iface, "station", "dump"])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let dump = String::from_utf8_lossy(&out.stdout);
    let stations = parse_iw_station_dump(&dump);
    let targets = select_idle_wifi_stas_to_evict(
        &stations,
        IDLE_STA_EVICT_THRESHOLD_MS,
        ACTIVE_STA_CEILING_MS,
    );
    let mut evicted = Vec::new();
    for mac in targets {
        if hostapd_deauth_sta(ctrl_sock, &mac).is_ok() || iw_del_wifi_sta(iface, &mac) {
            evicted.push(mac);
        }
    }
    evicted
}

#[derive(Default)]
struct WifiStaCleanerState {
    sweep_requested: bool,
    stop: bool,
    evicted: Vec<String>,
}

/// Non-blocking single-thread background sweeper that evicts displaced idle STAs on `wlan0`
/// without ever stalling `mzdd`'s 200 Hz VIP/GPIO/input reactor.
pub struct AsyncWifiStaCleaner {
    shared: Arc<(Mutex<WifiStaCleanerState>, Condvar)>,
}

impl AsyncWifiStaCleaner {
    pub fn spawn_default() -> Self {
        Self::spawn(
            WIFI_AP_IFACE.to_string(),
            PathBuf::from(HOSTAPD_WLAN0_CTRL_SOCK),
        )
    }

    pub fn spawn(iface: String, ctrl_sock: PathBuf) -> Self {
        let shared = Arc::new((Mutex::new(WifiStaCleanerState::default()), Condvar::new()));
        let bg = Arc::clone(&shared);
        if let Err(e) = thread::Builder::new()
            .name("mzd-wifi-sta".into())
            .spawn(move || {
                let (lock, cvar) = &*bg;
                loop {
                    {
                        let Ok(mut g) = lock.lock() else { return };
                        while !g.sweep_requested && !g.stop {
                            let Ok(next) = cvar.wait(g) else { return };
                            g = next;
                        }
                        if g.stop {
                            return;
                        }
                        g.sweep_requested = false;
                    }
                    let evicted = evict_idle_wifi_stas(&iface, &ctrl_sock);
                    if !evicted.is_empty() {
                        for mac in &evicted {
                            eprintln!(
                                "mzdd: evicted displaced idle Wi-Fi STA {mac} on {iface} (dual-STA PS guard)"
                            );
                        }
                        if let Ok(mut g) = lock.lock() {
                            const MAX_QUEUED: usize = 16;
                            for mac in evicted {
                                if g.evicted.len() < MAX_QUEUED {
                                    g.evicted.push(mac);
                                }
                            }
                        }
                    }
                }
            })
        {
            eprintln!("mzd-wifi-sta: failed to spawn Wi-Fi STA cleaner thread: {e}");
        }
        Self { shared }
    }

    /// Wake the background cleaner thread (O(1), non-blocking; coalesces back-to-back requests).
    pub fn request_sweep(&self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut g) = lock.lock() {
            g.sweep_requested = true;
            cvar.notify_one();
        }
    }

    /// Drain recently evicted MACs for `mzdd` flight-recorder logging (O(1) when empty).
    pub fn drain_evicted(&self) -> Vec<String> {
        let (lock, _) = &*self.shared;
        match lock.try_lock() {
            Ok(mut g) if !g.evicted.is_empty() => std::mem::take(&mut g.evicted),
            _ => Vec::new(),
        }
    }
}

impl Drop for AsyncWifiStaCleaner {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut g) = lock.lock() {
            g.stop = true;
            cvar.notify_one();
        }
    }
}

/// Encode a Linux Bluetooth MGMT command frame (`opcode: u16 LE, index: u16 LE, len: u16 LE, params`).
pub fn encode_bt_mgmt_cmd(opcode: u16, hci_index: u16, params: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(BT_MGMT_HDR_SIZE + params.len());
    pkt.extend_from_slice(&opcode.to_le_bytes());
    pkt.extend_from_slice(&hci_index.to_le_bytes());
    pkt.extend_from_slice(&(params.len() as u16).to_le_bytes());
    pkt.extend_from_slice(params);
    pkt
}

/// Encode `struct mgmt_cp_remove_uuid` (16-byte LE UUID) for `MGMT_OP_REMOVE_UUID (0x0011)`.
pub fn encode_mgmt_remove_uuid_params(uuid_le: &[u8; 16]) -> [u8; 16] {
    *uuid_le
}

/// Encode `struct mgmt_cp_add_uuid` (16-byte LE UUID + `svc_hint: u8`) for `MGMT_OP_ADD_UUID (0x0010)`.
pub fn encode_mgmt_add_uuid_params(uuid_le: &[u8; 16], svc_hint: u8) -> [u8; 17] {
    let mut out = [0u8; 17];
    out[..16].copy_from_slice(uuid_le);
    out[16] = svc_hint;
    out
}

/// Decoded Linux Bluetooth MGMT event frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtMgmtEventFrame {
    pub event: u16,
    pub index: u16,
    pub params: Vec<u8>,
}

/// Decode a raw Linux Bluetooth MGMT event frame.
pub fn decode_bt_mgmt_event(raw: &[u8]) -> Result<BtMgmtEventFrame, String> {
    if raw.len() < BT_MGMT_HDR_SIZE {
        return Err(format!("short MGMT frame ({} bytes)", raw.len()));
    }
    let event = u16::from_le_bytes([raw[0], raw[1]]);
    let index = u16::from_le_bytes([raw[2], raw[3]]);
    let len = u16::from_le_bytes([raw[4], raw[5]]) as usize;
    if raw.len() < BT_MGMT_HDR_SIZE + len {
        return Err(format!(
            "truncated MGMT event 0x{event:04x}: expected {len} param bytes, got {}",
            raw.len() - BT_MGMT_HDR_SIZE
        ));
    }
    Ok(BtMgmtEventFrame {
        event,
        index,
        params: raw[BT_MGMT_HDR_SIZE..BT_MGMT_HDR_SIZE + len].to_vec(),
    })
}

/// Testable transport boundary for Linux Bluetooth MGMT UUID / CoD updates.
pub trait BtMgmtTransport {
    fn send_cmd(&mut self, opcode: u16, hci_index: u16, params: &[u8]) -> Result<(), String>;
    fn recv_event(&mut self, timeout: Duration) -> Result<Option<BtMgmtEventFrame>, String>;
}

#[repr(C)]
struct SockAddrHci {
    hci_family: u16,
    hci_dev: u16,
    hci_channel: u16,
}

struct LinuxBtMgmtSocket {
    fd: libc::c_int,
}

impl LinuxBtMgmtSocket {
    fn open() -> Result<Self, String> {
        let fd = unsafe {
            libc::socket(
                BT_AF_BLUETOOTH,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                BT_PROTO_HCI,
            )
        };
        if fd < 0 {
            return Err(format!(
                "socket(AF_BLUETOOTH) failed: {}",
                io::Error::last_os_error()
            ));
        }
        let addr = SockAddrHci {
            hci_family: BT_AF_BLUETOOTH as u16,
            hci_dev: BT_HCI_DEV_NONE,
            hci_channel: BT_HCI_CHANNEL_CONTROL,
        };
        let rc = unsafe {
            libc::bind(
                fd,
                (&addr as *const SockAddrHci).cast::<libc::sockaddr>(),
                std::mem::size_of::<SockAddrHci>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(format!("bind(HCI_CHANNEL_CONTROL) failed: {err}"));
        }
        Ok(Self { fd })
    }
}

impl Drop for LinuxBtMgmtSocket {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe { libc::close(self.fd) };
        }
    }
}

impl BtMgmtTransport for LinuxBtMgmtSocket {
    fn send_cmd(&mut self, opcode: u16, hci_index: u16, params: &[u8]) -> Result<(), String> {
        let pkt = encode_bt_mgmt_cmd(opcode, hci_index, params);
        let written =
            unsafe { libc::write(self.fd, pkt.as_ptr().cast::<libc::c_void>(), pkt.len()) };
        if written < 0 {
            return Err(format!(
                "MGMT write(0x{opcode:04x}) failed: {}",
                io::Error::last_os_error()
            ));
        }
        // Linux `hci_mgmt_cmd()` returns either `pkt.len()` OR `0` when early-queueing CMD_STATUS.
        if written == 0 || (written as usize) == pkt.len() {
            Ok(())
        } else {
            Err(format!(
                "short MGMT write ({written} != {} bytes)",
                pkt.len()
            ))
        }
    }

    fn recv_event(&mut self, timeout: Duration) -> Result<Option<BtMgmtEventFrame>, String> {
        let mut pfd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        let pr = unsafe { libc::poll(&mut pfd, 1, ms) };
        if pr < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                return Ok(None);
            }
            return Err(format!("MGMT poll failed: {err}"));
        }
        if pr == 0 {
            return Ok(None);
        }
        let mut buf = [0u8; 512];
        let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EAGAIN) || err.raw_os_error() == Some(libc::EINTR) {
                return Ok(None);
            }
            return Err(format!("MGMT read failed: {err}"));
        }
        decode_bt_mgmt_event(&buf[..n as usize]).map(Some)
    }
}

fn wait_mgmt_cmd_reply<T: BtMgmtTransport>(
    transport: &mut T,
    expected_index: u16,
    expected_opcode: u16,
    timeout: Duration,
) -> Result<(u8, Vec<u8>), String> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(format!(
                "timeout waiting for MGMT opcode 0x{expected_opcode:04x} reply on hci{expected_index}"
            ));
        }
        let remain = deadline.saturating_duration_since(now);
        let Some(frame) = transport.recv_event(remain)? else {
            continue;
        };
        if frame.index != expected_index {
            continue;
        }
        if frame.event == BT_MGMT_EV_CMD_COMPLETE && frame.params.len() >= 3 {
            let op = u16::from_le_bytes([frame.params[0], frame.params[1]]);
            if op == expected_opcode {
                return Ok((frame.params[2], frame.params[3..].to_vec()));
            }
        } else if frame.event == BT_MGMT_EV_CMD_STATUS && frame.params.len() >= 3 {
            let op = u16::from_le_bytes([frame.params[0], frame.params[1]]);
            if op == expected_opcode {
                return Ok((frame.params[2], Vec::new()));
            }
        }
    }
}

/// Apply the Bluetooth Audio Service Class bit (`0x20` -> `0x00200408` Hands-Free Audio CoD)
/// via Linux MGMT `MGMT_OP_REMOVE_UUID (0x0011)` + `MGMT_OP_ADD_UUID (0x0010)` on the standard
/// BlueZ PnP Information UUID (`0x1200`), zero fake A2DP/HFP profiles and zero OS-specific UUIDs.
///
/// Linux `net/bluetooth/mgmt.c:update_class()` computes `dev_class[2]` solely by OR'ing
/// `uuid->svc_hint` across registered UUIDs (ignoring the top byte of `Class = 0x200408` in
/// `/etc/bluetooth/main.conf`). Re-registering `0x1200` with `svc_hint = 0x20` after `bluetoothd`
/// finishes adapter startup permanently sets bit 21 (Audio) -> `0x200408` for instant iOS BT
/// Settings discovery!
pub fn ensure_bt_audio_service_class_with<T: BtMgmtTransport>(
    transport: &mut T,
    hci_index: u16,
) -> Result<u32, String> {
    let timeout = Duration::from_millis(500);
    let rm_params = encode_mgmt_remove_uuid_params(&BT_UUID_PNP_INFO_LE);
    transport.send_cmd(BT_MGMT_OP_REMOVE_UUID, hci_index, &rm_params)?;
    let (rm_status, _) =
        wait_mgmt_cmd_reply(transport, hci_index, BT_MGMT_OP_REMOVE_UUID, timeout)?;
    if rm_status != BT_MGMT_STATUS_SUCCESS && rm_status != BT_MGMT_STATUS_INVALID_PARAMS {
        return Err(format!(
            "MGMT_OP_REMOVE_UUID(0x1200) unexpected status=0x{rm_status:02x}"
        ));
    }

    let add_params = encode_mgmt_add_uuid_params(&BT_UUID_PNP_INFO_LE, BT_COD_SVC_HINT_AUDIO);
    transport.send_cmd(BT_MGMT_OP_ADD_UUID, hci_index, &add_params)?;
    let (add_status, payload) =
        wait_mgmt_cmd_reply(transport, hci_index, BT_MGMT_OP_ADD_UUID, timeout)?;
    if add_status != BT_MGMT_STATUS_SUCCESS {
        return Err(format!(
            "MGMT_OP_ADD_UUID(0x1200, svc_hint=0x20) failed status=0x{add_status:02x}"
        ));
    }
    if payload.len() < 3 {
        return Err(format!(
            "MGMT_OP_ADD_UUID(0x1200) short dev_class payload ({} bytes)",
            payload.len()
        ));
    }
    let cod = ((payload[2] as u32) << 16) | ((payload[1] as u32) << 8) | (payload[0] as u32);
    if (payload[2] & BT_COD_SVC_HINT_AUDIO) == 0 {
        return Err(format!(
            "MGMT_OP_ADD_UUID(0x1200) returned CoD 0x{cod:06x} missing Audio service bit 0x200000"
        ));
    }
    Ok(cod)
}

/// Apply the Bluetooth Audio Service Class bit (`0x200408`) on `hci<hci_index>` using a real
/// Linux `AF_BLUETOOTH` `HCI_CHANNEL_CONTROL` socket.
pub fn ensure_bt_audio_service_class(hci_index: u16) -> Result<u32, String> {
    let mut sock = LinuxBtMgmtSocket::open()?;
    ensure_bt_audio_service_class_with(&mut sock, hci_index)
}

/// Extract numeric HCI adapter index from a BlueZ object path (e.g. `"/org/bluez/hci0"` -> `0`).
pub fn hci_index_from_adapter_path(adapter_path: &str) -> u16 {
    adapter_path
        .rsplit('/')
        .next()
        .and_then(|seg| seg.strip_prefix("hci"))
        .and_then(|num| num.parse::<u16>().ok())
        .unwrap_or(0)
}

/// Best-effort read of Mazda Gen-1 eMMC `boot1` capacity (`/sys/block/mmcblk0boot1/size` in 512 B sectors).
pub fn detect_boot1_bytes() -> u64 {
    let Ok(raw) = fs::read_to_string("/sys/block/mmcblk0boot1/size") else {
        return 0;
    };
    raw.trim()
        .parse::<u64>()
        .ok()
        .map_or(0, |sectors| sectors.saturating_mul(512))
}

/// Pre-opened FD `GPIO43` (`DI_VIP_SHIFTR`) poller using 1-syscall `pread` (0 heap allocs at 200 Hz).
pub struct LinuxReverseGpio {
    gpio: u32,
    file: Option<File>,
    filter: GpioFaultFilter,
}

impl LinuxReverseGpio {
    pub fn open_default() -> Self {
        Self::open(HW_REVERSE_GPIO)
    }

    pub fn open(gpio: u32) -> Self {
        let file = open_gpio_input_file(gpio);
        if file.is_none() {
            eprintln!("mzd-rev-gpio: failed to open /sys/class/gpio/gpio{gpio}/value (will retry)");
        }
        let initial = file
            .as_ref()
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
            .unwrap_or(false);
        Self {
            gpio,
            file,
            filter: GpioFaultFilter::new(initial),
        }
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }

    #[inline]
    pub fn poll(&mut self) -> bool {
        if self.file.is_none() {
            self.file = open_gpio_input_file(self.gpio);
            if self.file.is_some() {
                eprintln!(
                    "mzd-rev-gpio: recovered /sys/class/gpio/gpio{}/value",
                    self.gpio
                );
            }
        }
        let reading = self
            .file
            .as_ref()
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
            .ok_or(());
        if reading.is_err() && self.file.is_some() {
            eprintln!("mzd-rev-gpio: pread failed on gpio{}; reopening", self.gpio);
            self.file = None;
        }
        self.filter.sample(reading)
    }
}

/// Retry reopening an unavailable `GPIO106` sysfs node every `100` `5 ms` ticks (`500 ms`) so
/// non-Mazda / faulted hosts incur zero per-tick path allocations while still recovering loudly.
const ACC_GPIO_REOPEN_TICKS: u8 = 100;

/// Pre-opened FD `GPIO106` (`DI_ACC_SENSE`, active-low) edge poller using 1-syscall `pread`
/// (`0` heap allocs/tick in steady state; 3-sample / `15 ms` glitch debounce).
pub struct LinuxAccGpio {
    gpio: u32,
    file: Option<File>,
    reopen_countdown: u8,
    debouncer: AccGpioDebouncer,
}

impl LinuxAccGpio {
    /// Open Mazda Gen-1 `GPIO106` (`DI_ACC_SENSE`), seeding the debouncer with the synchronous
    /// boot-time `init_acc_on` reading so any `OFF -> ON` flip during worker startup is caught
    /// cleanly as an edge on the first `15 ms` of polling.
    pub fn open_default(init_acc_on: bool) -> Self {
        Self::open(HW_ACC_SENSE_GPIO, init_acc_on)
    }

    pub fn open(gpio: u32, init_acc_on: bool) -> Self {
        let file = open_gpio_input_file(gpio);
        if file.is_none() {
            eprintln!("mzd-rev-gpio: failed to open /sys/class/gpio/gpio{gpio}/value (will retry)");
        }
        Self {
            gpio,
            reopen_countdown: if file.is_some() {
                0
            } else {
                ACC_GPIO_REOPEN_TICKS
            },
            file,
            debouncer: AccGpioDebouncer::new(init_acc_on),
        }
    }

    #[cfg(test)]
    fn from_file(gpio: u32, file: File, init_acc_on: bool) -> Self {
        Self {
            gpio,
            file: Some(file),
            reopen_countdown: 0,
            debouncer: AccGpioDebouncer::new(init_acc_on),
        }
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }

    #[inline]
    pub fn confirmed_acc_on(&self) -> bool {
        self.debouncer.confirmed_acc_on()
    }

    /// Poll `GPIO106` via `pread` and return `Some(acc_on)` strictly on a debounced edge.
    #[inline]
    pub fn poll_edge(&mut self) -> Option<bool> {
        if self.file.is_none() {
            if self.reopen_countdown > 0 {
                self.reopen_countdown -= 1;
                return self.debouncer.sample_raw_high(Err(()));
            }
            self.file = open_gpio_input_file(self.gpio);
            if self.file.is_some() {
                eprintln!(
                    "mzd-rev-gpio: recovered /sys/class/gpio/gpio{}/value",
                    self.gpio
                );
            } else {
                self.reopen_countdown = ACC_GPIO_REOPEN_TICKS;
            }
        }
        let reading = self
            .file
            .as_ref()
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
            .ok_or(());
        if reading.is_err() && self.file.is_some() {
            eprintln!("mzd-rev-gpio: pread failed on gpio{}; reopening", self.gpio);
            self.file = None;
            self.reopen_countdown = ACC_GPIO_REOPEN_TICKS;
        }
        self.debouncer.sample_raw_high(reading)
    }
}

const SNDRV_CTL_ELEM_IFACE_MIXER: i32 = 2;
const SNDRV_CTL_ELEM_TYPE_BOOLEAN: i32 = 1;
const SNDRV_CTL_ELEM_TYPE_INTEGER: i32 = 2;
const SNDRV_CTL_ELEM_ID_NAME_MAXLEN: usize = 44;
const SNDRV_CTL_MAX_VALUES: usize = 128;

const fn linux_iowr_u32(ty: u8, nr: u8, size: usize) -> u32 {
    (3u32 << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32)
}

/// Linux UAPI `struct snd_ctl_elem_id` (`<sound/asound.h>`, 64 bytes on ARMv7/ARM64/x86_64).
#[repr(C)]
#[derive(Clone, Copy)]
struct SndCtlElemId {
    numid: u32,
    iface: i32,
    device: u32,
    subdevice: u32,
    name: [u8; SNDRV_CTL_ELEM_ID_NAME_MAXLEN],
    index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SndCtlElemInfoInteger {
    min: libc::c_long,
    max: libc::c_long,
    step: libc::c_long,
}

#[repr(C)]
#[derive(Clone, Copy)]
union SndCtlElemInfoValue {
    integer: SndCtlElemInfoInteger,
    integer64: [i64; 3],
    reserved: [u8; 128],
}

/// Linux UAPI `struct snd_ctl_elem_info` (`<sound/asound.h>`, 272 bytes on ARMv7/ARM64/x86_64).
#[repr(C)]
#[derive(Clone, Copy)]
struct SndCtlElemInfo {
    id: SndCtlElemId,
    elem_type: i32,
    access: u32,
    count: u32,
    owner: libc::pid_t,
    value: SndCtlElemInfoValue,
    reserved: [u8; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
union SndCtlElemValueData {
    integer: [libc::c_long; SNDRV_CTL_MAX_VALUES],
    integer64: [i64; 64],
    bytes: [u8; 512],
}

/// Linux UAPI `struct snd_ctl_elem_value` (`<sound/asound.h>`: 712 B on ARMv7 EABI, 1224 B on 64-bit).
#[repr(C)]
#[derive(Clone, Copy)]
struct SndCtlElemValue {
    id: SndCtlElemId,
    indirect: u32,
    value: SndCtlElemValueData,
    reserved: [u8; 128],
}

const SNDRV_CTL_IOCTL_ELEM_INFO_U32: u32 =
    linux_iowr_u32(b'U', 0x11, std::mem::size_of::<SndCtlElemInfo>());
const SNDRV_CTL_IOCTL_ELEM_WRITE_U32: u32 =
    linux_iowr_u32(b'U', 0x13, std::mem::size_of::<SndCtlElemValue>());

// Compile-time Linux UAPI `<sound/asound.h>` ABI verification (ARMv7 & 64-bit).
const _: () = {
    assert!(std::mem::size_of::<SndCtlElemId>() == 64);
    assert!(core::mem::offset_of!(SndCtlElemId, numid) == 0);
    assert!(core::mem::offset_of!(SndCtlElemId, iface) == 4);
    assert!(core::mem::offset_of!(SndCtlElemId, name) == 16);
    assert!(core::mem::offset_of!(SndCtlElemId, index) == 60);
    assert!(std::mem::size_of::<SndCtlElemInfo>() == 272);
    assert!(core::mem::offset_of!(SndCtlElemInfo, elem_type) == 64);
    assert!(core::mem::offset_of!(SndCtlElemInfo, count) == 72);
    assert!(core::mem::offset_of!(SndCtlElemInfo, value) == 80);
    assert!(SNDRV_CTL_IOCTL_ELEM_INFO_U32 == 0xc110_5511);
};

#[cfg(target_arch = "arm")]
const _: () = {
    assert!(std::mem::size_of::<SndCtlElemValue>() == 712);
    assert!(core::mem::offset_of!(SndCtlElemValue, value) == 72);
    assert!(SNDRV_CTL_IOCTL_ELEM_WRITE_U32 == 0xc2c8_5513);
};

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<SndCtlElemValue>() == 1224);
    assert!(core::mem::offset_of!(SndCtlElemValue, value) == 72);
    assert!(SNDRV_CTL_IOCTL_ELEM_WRITE_U32 == 0xc4c8_5513);
};

fn make_mixer_elem_id(name: &str) -> io::Result<SndCtlElemId> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() >= SNDRV_CTL_ELEM_ID_NAME_MAXLEN || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid ALSA mixer element name '{name}'"),
        ));
    }
    let mut id: SndCtlElemId = unsafe { std::mem::zeroed() };
    id.iface = SNDRV_CTL_ELEM_IFACE_MIXER;
    id.name[..bytes.len()].copy_from_slice(bytes);
    Ok(id)
}

#[derive(Clone, Copy)]
struct AlsaElemSpec {
    id: SndCtlElemId,
    elem_type: i32,
    count: usize,
    min: libc::c_long,
    max: libc::c_long,
}

/// Pure-`libc` direct `/dev/snd/controlC0` ALSA control client (`SNDRV_CTL_IOCTL_ELEM_{INFO,WRITE}`).
///
/// Eliminates per-volume-tick `fork+exec("amixer")` + `libasound` dynamic linker jitter while
/// keeping Layer 1 strictly `libc`-only (`0` new `DT_NEEDED` libraries).
pub struct AlsaControlDevice {
    file: File,
    line_switch: Option<AlsaElemSpec>,
    pcm_volume: Option<AlsaElemSpec>,
}

impl AlsaControlDevice {
    pub fn open_default() -> io::Result<Self> {
        Self::open(Path::new(ALSA_CONTROL_DEV))
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        Ok(Self {
            file,
            line_switch: None,
            pcm_volume: None,
        })
    }

    fn query_elem(&self, name: &str) -> io::Result<AlsaElemSpec> {
        let mut info: SndCtlElemInfo = unsafe { std::mem::zeroed() };
        info.id = make_mixer_elem_id(name)?;
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                libc::Ioctl::from(SNDRV_CTL_IOCTL_ELEM_INFO_U32),
                &mut info,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        let count = info.count as usize;
        if count == 0 || count > SNDRV_CTL_MAX_VALUES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("ALSA element '{name}' reported invalid value count {count}"),
            ));
        }
        let (min, max) = if info.elem_type == SNDRV_CTL_ELEM_TYPE_INTEGER {
            let int_info = unsafe { info.value.integer };
            (int_info.min, int_info.max)
        } else {
            (0, 1)
        };
        Ok(AlsaElemSpec {
            id: info.id,
            elem_type: info.elem_type,
            count,
            min,
            max,
        })
    }

    fn write_elem_all(&self, spec: &AlsaElemSpec, value: libc::c_long) -> io::Result<()> {
        let mut req: SndCtlElemValue = unsafe { std::mem::zeroed() };
        req.id = spec.id;
        unsafe {
            for slot in &mut req.value.integer[..spec.count] {
                *slot = value;
            }
        }
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                libc::Ioctl::from(SNDRV_CTL_IOCTL_ELEM_WRITE_U32),
                &mut req,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn set_line_mute(&mut self, muted: bool) -> io::Result<()> {
        let spec = match self.line_switch {
            Some(s) => s,
            None => {
                let s = self.query_elem(ALSA_CTL_LINE_PLAYBACK_SWITCH)?;
                if s.elem_type != SNDRV_CTL_ELEM_TYPE_BOOLEAN {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "ALSA '{ALSA_CTL_LINE_PLAYBACK_SWITCH}' expected BOOLEAN (1), got type {}",
                            s.elem_type
                        ),
                    ));
                }
                self.line_switch = Some(s);
                s
            }
        };
        self.write_elem_all(&spec, if muted { 0 } else { 1 })
    }

    pub fn set_pcm_volume(&mut self, level: u8) -> io::Result<()> {
        let spec = match self.pcm_volume {
            Some(s) => s,
            None => {
                let s = self.query_elem(ALSA_CTL_PCM_PLAYBACK_VOLUME)?;
                if s.elem_type != SNDRV_CTL_ELEM_TYPE_INTEGER {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "ALSA '{ALSA_CTL_PCM_PLAYBACK_VOLUME}' expected INTEGER (2), got type {}",
                            s.elem_type
                        ),
                    ));
                }
                self.pcm_volume = Some(s);
                s
            }
        };
        let clamped = clamp_alsa_integer(libc::c_long::from(level), spec.min, spec.max);
        self.write_elem_all(&spec, clamped)
    }
}

#[inline]
fn clamp_alsa_integer(val: libc::c_long, min: libc::c_long, max: libc::c_long) -> libc::c_long {
    if min <= max {
        val.clamp(min, max)
    } else {
        val
    }
}

#[derive(Default)]
struct AlsaQueueState {
    pending: Option<AudioHwTarget>,
    stop: bool,
}

/// Non-blocking coalescing ALSA worker for TI TLV320AIC310x card 0 (never stalls VIP/reactor).
///
/// Drives `/dev/snd/controlC0` directly via Linux UAPI `SNDRV_CTL_IOCTL_ELEM_{INFO,WRITE}`
/// (zero `fork+exec("amixer")`, zero `libasound`).
pub struct AsyncAlsaWorker {
    shared: Arc<(Mutex<AlsaQueueState>, Condvar)>,
}

/// Pure ALSA control-delta calculation for TI TLV320AIC310x card 0.
///
/// - On Bose-amplified vehicles (`bose_amp == true`), `PCM Playback Volume` stays at unity
///   (`127`) and is only written when transitioning dynamically from non-Bose -> Bose.
/// - On standard (non-Bose) vehicles, `PCM Playback Volume` tracks `volume_to_tlv320_pcm`.
fn compute_alsa_ops(t: AudioHwTarget, prev: Option<AudioHwTarget>) -> (bool, bool, u8) {
    let pcm = if t.bose_amp {
        127
    } else {
        volume_to_tlv320_pcm(t.step, t.max_volume)
    };
    let mute_changed = prev.map_or(true, |p| p.muted != t.muted);
    let vol_changed = if t.bose_amp {
        prev.is_some_and(|p| !p.bose_amp)
    } else {
        prev.map_or(true, |p| {
            p.bose_amp || p.step != t.step || p.max_volume != t.max_volume
        })
    };
    (mute_changed, vol_changed, pcm)
}

impl AsyncAlsaWorker {
    pub fn spawn() -> Self {
        let shared = Arc::new((Mutex::new(AlsaQueueState::default()), Condvar::new()));
        let bg = Arc::clone(&shared);
        if let Err(e) = thread::Builder::new()
            .name("mzd-alsa".into())
            .spawn(move || {
                let mut ctl: Option<AlsaControlDevice> = None;
                let mut last: Option<AudioHwTarget> = None;
                let (lock, cvar) = &*bg;
                loop {
                    let target = {
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                        while guard.pending.is_none() && !guard.stop {
                            guard = match cvar.wait(guard) {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                        }
                        if guard.stop {
                            return;
                        }
                        guard.pending.take()
                    };
                    if let Some(t) = target {
                        if last == Some(t) {
                            continue;
                        }
                        if Self::apply_target(&mut ctl, t, last) {
                            last = Some(t);
                        }
                    }
                }
            })
        {
            eprintln!("mzd-alsa: failed to spawn ALSA worker thread: {e}");
        }
        Self { shared }
    }

    pub fn submit(&self, target: AudioHwTarget) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut g) = lock.lock() {
            g.pending = Some(target);
            cvar.notify_one();
        }
    }

    fn apply_target(
        ctl: &mut Option<AlsaControlDevice>,
        t: AudioHwTarget,
        prev: Option<AudioHwTarget>,
    ) -> bool {
        let (mute_changed, vol_changed, pcm) = compute_alsa_ops(t, prev);
        if !mute_changed && !vol_changed {
            return true;
        }
        if ctl.is_none() {
            match AlsaControlDevice::open_default() {
                Ok(dev) => *ctl = Some(dev),
                Err(e) => {
                    eprintln!("mzd-alsa: failed to open {ALSA_CONTROL_DEV}: {e}");
                    return false;
                }
            }
        }
        let Some(dev) = ctl.as_mut() else {
            return false;
        };
        let mut ok = true;
        if t.muted {
            if mute_changed {
                if let Err(e) = dev.set_line_mute(true) {
                    eprintln!("mzd-alsa: {ALSA_CTL_LINE_PLAYBACK_SWITCH} mute failed: {e}");
                    ok = false;
                }
            }
            if ok && vol_changed {
                if let Err(e) = dev.set_pcm_volume(pcm) {
                    eprintln!("mzd-alsa: {ALSA_CTL_PCM_PLAYBACK_VOLUME}={pcm} failed: {e}");
                    ok = false;
                }
            }
        } else {
            if vol_changed {
                if let Err(e) = dev.set_pcm_volume(pcm) {
                    eprintln!("mzd-alsa: {ALSA_CTL_PCM_PLAYBACK_VOLUME}={pcm} failed: {e}");
                    ok = false;
                }
            }
            if ok && mute_changed {
                if let Err(e) = dev.set_line_mute(false) {
                    eprintln!("mzd-alsa: {ALSA_CTL_LINE_PLAYBACK_SWITCH} unmute failed: {e}");
                    ok = false;
                }
            }
        }
        if !ok {
            // Drop cached FD & numids so a subsequent update reopens / re-queries cleanly.
            *ctl = None;
        }
        ok
    }
}

impl Drop for AsyncAlsaWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut g) = lock.lock() {
            g.stop = true;
            cvar.notify_one();
        }
    }
}

/// Receive-only UART5 (`/dev/ttymxc4`, 500 kbps 8N1) RS-485 `jciTds` SDLP reader with
/// `GPIO102` (`DO_RS485_BUF_EN`) driven LOW for RX enable.
pub struct Rs485RdsPort {
    file: File,
    decoder: SdlpDecoder,
    rx_buf: [u8; 512],
}

impl Rs485RdsPort {
    pub fn open_default() -> Option<Self> {
        Self::open_default_result().ok()
    }

    pub fn open_default_result() -> io::Result<Self> {
        let dir = PathBuf::from(format!("/sys/class/gpio/gpio{HW_RS485_BUF_EN_GPIO}"));
        if !dir.exists() {
            if let Err(e) = fs::write(
                "/sys/class/gpio/export",
                format!("{HW_RS485_BUF_EN_GPIO}\n"),
            ) {
                eprintln!("mzd-rds: WARNING: GPIO{HW_RS485_BUF_EN_GPIO} export failed: {e}");
            }
        }
        if let Err(e) = fs::write(dir.join("direction"), "out\n") {
            eprintln!("mzd-rds: WARNING: GPIO{HW_RS485_BUF_EN_GPIO} direction=out failed: {e}");
        }
        if let Err(e) = fs::write(dir.join("value"), "0\n") {
            eprintln!(
                "mzd-rds: WARNING: GPIO{HW_RS485_BUF_EN_GPIO} value=0 (RX enable) failed: {e}"
            );
        }

        // Strictly receive-only (`O_RDONLY | O_NOCTTY | O_NOFOLLOW | O_CLOEXEC`), matching Stock
        // `svcjcitds.so` `openDevice()` plus symlink/exec safety.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(UART5_RDS_DEV)?;
        let fd = file.as_raw_fd();
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut tio) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::cfmakeraw(&mut tio);
            tio.c_cflag |= libc::CS8 | libc::CLOCAL | libc::CREAD;
            tio.c_cflag &= !(libc::PARENB | libc::CSTOPB | libc::CRTSCTS);
            if libc::cfsetispeed(&mut tio, libc::B500000) != 0
                || libc::cfsetospeed(&mut tio, libc::B500000) != 0
            {
                return Err(io::Error::last_os_error());
            }
            tio.c_cc[libc::VMIN] = 0;
            tio.c_cc[libc::VTIME] = 1; // 100 ms read timeout for clean thread exit on shutdown
            if libc::tcsetattr(fd, libc::TCSAFLUSH, &tio) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self::from_file(file))
    }

    /// Wrap an already-opened readable file/pipe/PTY for deterministic SDLP decode testing.
    pub fn from_file(file: File) -> Self {
        Self {
            file,
            decoder: SdlpDecoder::new(),
            rx_buf: [0u8; 512],
        }
    }

    #[inline]
    pub const fn stats(&self) -> SdlpStats {
        self.decoder.stats()
    }

    /// Read available UART5 bytes, run the zero-alloc SDLP framing/CRC state machine, and append
    /// any decoded 4-block RDS/RBDS groups (from `msg_id = 0x01`) into `out`.
    ///
    /// Returns the number of raw wire bytes read (0 on 100 ms idle timeout or transient error).
    pub fn poll_rds_groups_into(&mut self, out: &mut Vec<RdsRawGroup>) -> usize {
        out.clear();
        let n = match self.file.read(&mut self.rx_buf) {
            Ok(n) if n > 0 => n,
            _ => return 0,
        };
        let chunk = &self.rx_buf[..n];
        self.decoder.feed_bytes_ref(chunk, |res| {
            if let Ok(frame) = res {
                if let Ok(SdlpMessage::RdsTmc(tmc)) = decode_sdlp_payload(frame) {
                    out.extend(tmc.groups());
                }
            }
        });
        n
    }
}

/// Strictly receive-only UART3 (`/dev/ttymxc2`, 115200 8N1 raw) ST Teseo II `STA8088` GNSS reader.
///
/// Opens the serial port strictly with `O_RDONLY | O_NOCTTY | O_NOFOLLOW | O_CLOEXEC` (zero writes
/// possible to receiver flash/config) and feeds checksum-verified 1 Hz NMEA-0183 epochs through
/// [`GnssNmeaParser`] (producing both `EvtTimeObservation` and `EvtGnssFix`).
pub struct GnssUartPort {
    file: File,
    parser: GnssNmeaParser,
    rx_buf: [u8; 512],
}

impl GnssUartPort {
    pub fn open_default() -> io::Result<Self> {
        Self::open(Path::new(UART3_GNSS_DEV))
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        // Strictly receive-only (`O_RDONLY | O_NOCTTY | O_NOFOLLOW | O_CLOEXEC`) — kernel rejects
        // any write syscall with EBADF so receiver flash/NVRAM can never be mutated.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let fd = file.as_raw_fd();
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut tio) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::cfmakeraw(&mut tio);
            tio.c_cflag |= libc::CS8 | libc::CLOCAL | libc::CREAD;
            tio.c_cflag &= !(libc::PARENB | libc::CSTOPB | libc::CRTSCTS);
            if libc::cfsetispeed(&mut tio, libc::B115200) != 0
                || libc::cfsetospeed(&mut tio, libc::B115200) != 0
            {
                return Err(io::Error::last_os_error());
            }
            tio.c_cc[libc::VMIN] = 0;
            tio.c_cc[libc::VTIME] = 1; // 100 ms idle timeout for clean epoch flush & shutdown
            if libc::tcsetattr(fd, libc::TCSAFLUSH, &tio) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self::from_file(file))
    }

    /// Wrap an already-opened readable file/pipe/PTY for deterministic GNSS decode testing.
    pub fn from_file(file: File) -> Self {
        Self {
            file,
            parser: GnssNmeaParser::default(),
            rx_buf: [0u8; 512],
        }
    }

    #[cfg(test)]
    fn raw_fd(&self) -> std::os::unix::io::RawFd {
        self.file.as_raw_fd()
    }

    /// Read available UART3 bytes, run [`GnssNmeaParser`], and append completed epochs into `out`.
    /// On a 100 ms idle timeout (`read == 0`), flushes any pending epoch that has been quiet for
    /// `>= 150 ms` (handling receivers that omit `$xxVTG`).
    pub fn poll_epochs_into(&mut self, now_mono_ms: u64, out: &mut Vec<GnssEpoch>) -> usize {
        out.clear();
        let n = match self.file.read(&mut self.rx_buf) {
            Ok(n) if n > 0 => n,
            _ => {
                self.parser.flush_if_idle(now_mono_ms, 150, out);
                return 0;
            }
        };
        self.parser
            .push_bytes_into(&self.rx_buf[..n], now_mono_ms, out);
        n
    }
}

/// Linux UAPI `struct rtc_time` (`<linux/rtc.h>`, 36 bytes on ARMv7/ARM64/x86_64).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LinuxRtcTime {
    tm_sec: libc::c_int,
    tm_min: libc::c_int,
    tm_hour: libc::c_int,
    tm_mday: libc::c_int,
    tm_mon: libc::c_int,
    tm_year: libc::c_int,
    tm_wday: libc::c_int,
    tm_yday: libc::c_int,
    tm_isdst: libc::c_int,
}

/// `_IOR('p', 0x09, struct rtc_time)` (`0x80247009` on ARM/ARM64/x86_64 Linux).
const RTC_RD_TIME: libc::Ioctl = 0x8024_7009u32 as libc::Ioctl;
pub const RTC0_DEV_PATH: &str = "/dev/rtc0";

/// Strictly read-only probe of Linux hardware RTC (`/dev/rtc0`, i.MX6Q SNVS RTC) via `RTC_RD_TIME`.
///
/// Reports the raw hardware observation honestly with zero opinionated date filtering (even `1970-01-01`
/// is reported as-is so Guests decide policy). Returns `None` when the device node is absent.
/// Layer 1 NEVER calls `RTC_SET_TIME` or `clock_settime()`.
pub fn read_rtc_observation(path: &Path, observed_mono_ms: u64) -> Option<TimeObservation> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!(
                "mzdd: RTC probe failed opening {}: {e} (reporting invalid RTC observation)",
                path.display()
            );
            return Some(TimeObservation::invalid(TimeSource::Rtc, observed_mono_ms));
        }
    };
    let mut rt = LinuxRtcTime::default();
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), RTC_RD_TIME, &mut rt) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        eprintln!(
            "mzdd: RTC_RD_TIME ioctl failed on {}: {err} (reporting invalid RTC observation)",
            path.display()
        );
        return Some(TimeObservation::invalid(TimeSource::Rtc, observed_mono_ms));
    }
    let year = 1900i32.checked_add(rt.tm_year);
    let month = rt.tm_mon.checked_add(1).and_then(|m| u32::try_from(m).ok());
    let day = u32::try_from(rt.tm_mday).ok();
    let hour = u32::try_from(rt.tm_hour).ok();
    let min = u32::try_from(rt.tm_min).ok();
    let sec = u32::try_from(rt.tm_sec).ok();
    let utc_ms = match (year, month, day, hour, min, sec) {
        (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(s)) => {
            civil_to_utc_ms(y, mo, d, h, mi, s, 0)
        }
        _ => None,
    };
    match utc_ms {
        Some(ms) => Some(TimeObservation {
            source: TimeSource::Rtc,
            valid: true,
            observed_mono_ms,
            utc_ms: Some(ms),
            utc_offset_min: None,
            dst_offset_min: None,
            uncertainty_ms: Some(1_000),
        }),
        None => {
            eprintln!(
                "mzdd: RTC_RD_TIME on {} returned unrepresentable calendar date (tm_year={} tm_mon={} tm_mday={} {:02}:{:02}:{:02}); reporting invalid RTC observation",
                path.display(),
                rt.tm_year,
                rt.tm_mon,
                rt.tm_mday,
                rt.tm_hour,
                rt.tm_min,
                rt.tm_sec
            );
            Some(TimeObservation::invalid(TimeSource::Rtc, observed_mono_ms))
        }
    }
}

/// Read-only boot observation from `/dev/rtc0` (returns `None` when `/dev/rtc0` is absent).
pub fn read_rtc0_observation(observed_mono_ms: u64) -> Option<TimeObservation> {
    read_rtc_observation(Path::new(RTC0_DEV_PATH), observed_mono_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn gnss_uart_port_real_pty_115200_readonly_sta8088_decode_and_checksum_gate() {
        use mzd_protocol::{is_valid_gnss_nmea_sentence, GnssFixQuality};
        use std::ffi::CStr;
        use std::os::unix::io::FromRawFd;

        // Allocate a real POSIX PTY pair (`posix_openpt` + `grantpt` + `unlockpt` + `ptsname`).
        let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(master_fd >= 0, "posix_openpt failed");
        let mut master = unsafe { File::from_raw_fd(master_fd) };
        assert_eq!(unsafe { libc::grantpt(master_fd) }, 0, "grantpt failed");
        assert_eq!(unsafe { libc::unlockpt(master_fd) }, 0, "unlockpt failed");
        let slave_ptr = unsafe { libc::ptsname(master_fd) };
        assert!(!slave_ptr.is_null(), "ptsname returned null");
        let slave_path = PathBuf::from(
            unsafe { CStr::from_ptr(slave_ptr) }
                .to_str()
                .expect("utf8 ptsname"),
        );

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

        // Verify kernel termios is 115200 8N1 with zero hardware flow control.
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(port.raw_fd(), &mut tio), 0);
            assert_eq!(libc::cfgetispeed(&tio), libc::B115200);
            assert_eq!(tio.c_cflag & libc::CSIZE, libc::CS8);
            assert_eq!(tio.c_cflag & libc::PARENB, 0);
            assert_eq!(tio.c_cflag & libc::CSTOPB, 0);
            assert_eq!(tio.c_cflag & libc::CRTSCTS, 0);
        }

        // Verify strictly read-only FD: any write MUST fail with EBADF (0 writes to STA8088!).
        let wr = unsafe { libc::write(port.raw_fd(), b"$PSTM\r\n".as_ptr().cast(), 7) };
        assert_eq!(wr, -1, "write to O_RDONLY GNSS serial FD must fail");
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));

        // Feed realistic STA8088 burst: proprietary $PSTM*, bad-checksum $GPRMC, then valid
        // 1024-week rolled-over $GPRMC (2006-08-25 -> 2026-04-10) + $GPGGA + $GPVTG.
        fn nmea(body: &str) -> String {
            let c = body.bytes().fold(0u8, |acc, b| acc ^ b);
            format!("${body}*{c:02X}\r\n")
        }
        let mut wire = String::new();
        wire.push_str("$PSTMCPU,100,-1,98*4E\r\n");
        wire.push_str(
            "$GPRMC,153045.250,A,3414.41764,N,07752.90102,W,12.50,180.25,250806,,,A*00\r\n",
        );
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
            select_idle_wifi_stas_to_evict(
                &stas,
                IDLE_STA_EVICT_THRESHOLD_MS,
                ACTIVE_STA_CEILING_MS
            ),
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
        let dir =
            std::env::temp_dir().join(format!("mzd-hostapd-ctrl-test-{}", std::process::id()));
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
            fn send_cmd(
                &mut self,
                opcode: u16,
                hci_index: u16,
                params: &[u8],
            ) -> Result<(), String> {
                self.sent.push((opcode, hci_index, params.to_vec()));
                Ok(())
            }
            fn recv_event(
                &mut self,
                _timeout: Duration,
            ) -> Result<Option<BtMgmtEventFrame>, String> {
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
    fn compute_alsa_ops_handles_bose_steady_and_dynamic_trim_transitions() {
        let bose_hot = AudioHwTarget {
            step: 24,
            max_volume: 63,
            muted: false,
            duck_db: 0,
            bose_amp: true,
        };
        // Initial Bose ACC-ON: sets Line Playback Switch unmute, leaves PCM unity untouched.
        assert_eq!(compute_alsa_ops(bose_hot, None), (true, false, 127));
        // Repeated identical Bose target: zero ioctls.
        assert_eq!(
            compute_alsa_ops(bose_hot, Some(bose_hot)),
            (false, false, 127)
        );
        // Dynamic Bose -> Standard trim change: writes scaled TLV320 PCM volume.
        let std_target = AudioHwTarget {
            step: 20,
            max_volume: 40,
            muted: false,
            duck_db: 0,
            bose_amp: false,
        };
        let (m_changed, v_changed, pcm) = compute_alsa_ops(std_target, Some(bose_hot));
        assert!(!m_changed);
        assert!(v_changed);
        assert_eq!(pcm, volume_to_tlv320_pcm(20, 40));
        // Dynamic Standard -> Bose trim change: restores PCM = 127 unity gain.
        assert_eq!(
            compute_alsa_ops(bose_hot, Some(std_target)),
            (false, true, 127)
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
}
