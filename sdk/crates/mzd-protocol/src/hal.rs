// SPDX-License-Identifier: GPL-3.0-or-later
//! `/run/mzd/hal.sock` — Zero-dependency binary C-ABI + TLV control & metadata protocol (`v1`).
//!
//! Wire format (`sdk/include/mzd.h` `struct mzd_hal_hdr`):
//! - 16-byte fixed little-endian header: `[magic_ver: u16 = 0x4D01][op: u16][flags: u16][status: u16][id: u32][payload_len: u32]`
//! - Fixed little-endian C-ABI payload (multiple of 4 bytes, zero implicit padding)
//! - Optional 4-byte-aligned Netlink-style TLVs (`[tag: u16][len: u16][val][0..3 pad]`) for strings,
//!   descriptor lists, and additive v1 fields (unknown TLV tags are skipped cleanly).
//!
//! Transport: `AF_UNIX` `SOCK_SEQPACKET` on Linux (CMU + `mzd-vm`) and length-framed `AF_UNIX`
//! `SOCK_STREAM` on macOS dev/sim (`mzdd-sim`) carrying the exact same `[hdr(16) || payload]` bytes.
//! 100 Hz touch / rotary / buttons NEVER travel over `hal.sock` — use [`crate::input`] instead.

use crate::dmabuf::CameraSignalState;
use crate::input::MzdInputEvent;
use crate::tlv::{push_tlv, push_tlv_str, tlv_as_str, TlvError, TlvIter};
use crate::MAX_HAL_PAYLOAD_BYTES;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr;

/// Magic + protocol version word: `'M' (0x4D) << 8 | 0x01`.
pub const MZD_HAL_MAGIC_VER: u16 = 0x4D01;
/// Fixed header size in bytes (`struct mzd_hal_hdr`).
pub const MZD_HAL_HDR_SIZE: usize = 16;

/// Guest capability flag (`CmdGuestReady::caps`): Guest explicitly opts in to owning Reverse
/// camera rendering itself (true zero-interference opt-out — Layer 1 does NOT send
/// `EvtYieldDrmMaster(Reverse)`, does NOT evict the Guest, and does NOT claim DRM failover even if
/// the Guest crashes or disconnects, while still exposing `REVERSE_ACTIVE` + `EvtReverse` and
/// holding power/backlight floors). Fail-safe default is `0` (`mzdd` takes DRM master on Reverse
/// and returns it on exit).
pub const GUEST_CAP_REVERSE_RENDER: u32 = 1 << 0;

/// Guest capability flag (`CmdGuestReady::caps`): Guest explicitly opts in to owning the USB OS
/// bundle prompt / update UI itself (`EvtUsbBundleReady` `0x0015` is delivered with ZERO DRM
/// interference — Layer 1 never emits `EvtYieldDrmMaster(BootPrompt)` and never spawns the hosted
/// `mzd-boot usb-prompt` overlay). Fail-safe default is `0` (`mzdd` cooperatively prompts when
/// parked and non-Reverse, without ever killing an uncooperative Guest).
pub const GUEST_CAP_BOOT_UI: u32 = 1 << 1;

/// Guest capability flag (`CmdGuestReady::caps`): Guest explicitly opts in to receiving additive
/// extended telemetry events (`EvtVehicleCapabilities` `0x0018`, `EvtKeylessAndDriver` `0x0019`,
/// `EvtBodyLightingWipers` `0x001A`, `EvtSafetyAndAdas` `0x001B`, `EvtParkingSensors` `0x001C`,
/// `EvtVehicleDynamics` `0x001D`, `EvtEnergyEconomy` `0x001E`, `EvtHudStatus` `0x0020`,
/// `EvtMaintenance` `0x0021`, `EvtVehicleWarnings` `0x0022`, `EvtVehicleClock` `0x0025`).
///
/// Backward-compatibility invariant: `mzdd` and `mzd-vm` MUST NEVER deliver extended telemetry
/// opcodes (`0x0018..=0x001E`, `0x0020`, `0x0021`, `0x0022`, `0x0025`) to clients that have not
/// declared `GUEST_CAP_EXTENDED_TELEMETRY`, guaranteeing zero unknown opcodes on older Guests.
pub const GUEST_CAP_EXTENDED_TELEMETRY: u32 = 1 << 2;

/// Bitmask flags for [`MzdHalHdr::flags`].
pub struct HalFlags;

impl HalFlags {
    pub const CMD: u16 = 1 << 0;
    pub const EVENT: u16 = 1 << 1;
    pub const ACK: u16 = 1 << 2;
    pub const WANT_ACK: u16 = 1 << 3;
    pub const PERSISTED: u16 = 1 << 4;
}

/// Netlink-style 4-byte-aligned TLV tags used inside `/run/mzd/hal.sock` payloads.
pub mod tlv_tags {
    pub const DETAIL_TEXT: u16 = 0x0001;
    pub const BOARD_ID: u16 = 0x0002;
    pub const GUEST_STORAGE_PATH: u16 = 0x0003;
    pub const AUDIO_EQ_DESC: u16 = 0x0004;
    pub const VEH_SETTING_DESC: u16 = 0x0005;
    pub const LAST_WAKE: u16 = 0x0006;
    pub const STATION_NAME: u16 = 0x0007;
    pub const RADIO_TEXT: u16 = 0x0008;
    pub const PTY_TEXT: u16 = 0x0009;
    pub const BT_ADAPTER_NAME: u16 = 0x000A;
    pub const BT_DEVICE: u16 = 0x000B;
    pub const BT_FAULT: u16 = 0x000C;
    pub const BT_ADDRESS: u16 = 0x000D;
    pub const BT_NAME: u16 = 0x000E;
    pub const SETTING_KEY: u16 = 0x000F;
    pub const HUD_MANEUVER: u16 = 0x0010;
    pub const HUD_ROAD: u16 = 0x0011;
    pub const EQ_ENTRY: u16 = 0x0012;
    pub const FLIGHT_LOG: u16 = 0x0013;
    pub const BUNDLE_NAME: u16 = 0x0014;
    pub const BUNDLE_BOARD: u16 = 0x0015;
    pub const BUNDLE_SHA256: u16 = 0x0016;
    pub const BUNDLE_PATH: u16 = 0x0017;
    pub const BUNDLE_VERSION: u16 = 0x0018;
    pub const NMEA_SENTENCE: u16 = 0x0019;
}

/// Exact 16-byte binary frame header (`struct mzd_hal_hdr` in `sdk/include/mzd.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MzdHalHdr {
    pub magic_ver: u16,
    pub op: u16,
    pub flags: u16,
    pub status: u16,
    pub id: u32,
    pub payload_len: u32,
}

const _: () = {
    assert!(size_of::<MzdHalHdr>() == MZD_HAL_HDR_SIZE);
    assert!(offset_of!(MzdHalHdr, magic_ver) == 0);
    assert!(offset_of!(MzdHalHdr, op) == 2);
    assert!(offset_of!(MzdHalHdr, flags) == 4);
    assert!(offset_of!(MzdHalHdr, status) == 6);
    assert!(offset_of!(MzdHalHdr, id) == 8);
    assert!(offset_of!(MzdHalHdr, payload_len) == 12);
};

impl MzdHalHdr {
    #[inline]
    pub const fn new(op: u16, flags: u16, status: u16, id: u32, payload_len: u32) -> Self {
        Self {
            magic_ver: MZD_HAL_MAGIC_VER,
            op,
            flags,
            status,
            id,
            payload_len,
        }
    }

    #[inline]
    pub fn to_le_bytes(self) -> [u8; MZD_HAL_HDR_SIZE] {
        let mut out = [0u8; MZD_HAL_HDR_SIZE];
        out[0..2].copy_from_slice(&self.magic_ver.to_le_bytes());
        out[2..4].copy_from_slice(&self.op.to_le_bytes());
        out[4..6].copy_from_slice(&self.flags.to_le_bytes());
        out[6..8].copy_from_slice(&self.status.to_le_bytes());
        out[8..12].copy_from_slice(&self.id.to_le_bytes());
        out[12..16].copy_from_slice(&self.payload_len.to_le_bytes());
        out
    }

    #[inline]
    pub fn from_le_bytes(raw: &[u8; MZD_HAL_HDR_SIZE]) -> Self {
        Self {
            magic_ver: u16::from_le_bytes([raw[0], raw[1]]),
            op: u16::from_le_bytes([raw[2], raw[3]]),
            flags: u16::from_le_bytes([raw[4], raw[5]]),
            status: u16::from_le_bytes([raw[6], raw[7]]),
            id: u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]),
            payload_len: u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]),
        }
    }
}

/// Wire opcodes for `/run/mzd/hal.sock` (`MZD_OP_*` in `sdk/include/mzd.h`).
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HalOpcode {
    // Events (`mzdd` -> Guest)
    EvtHello = 0x0001,
    EvtReverse = 0x0002,
    EvtCamera = 0x0003,
    EvtAudio = 0x0004,
    EvtDisplay = 0x0005,
    EvtPower = 0x0006,
    EvtDoorUnlockWake = 0x0007,
    EvtShutdownRequested = 0x0008,
    EvtWatchdogHeartbeat = 0x0009,
    EvtVehicle = 0x000A,
    EvtTuner = 0x000B,
    EvtBluetooth = 0x000C,
    EvtBtSspRequest = 0x000D,
    EvtBtSspCleared = 0x000E,
    EvtVehicleSetting = 0x000F,
    EvtLifecycle = 0x0010,
    EvtVolumeUi = 0x0011,
    EvtYieldDrmMaster = 0x0012,
    EvtFlightRecorder = 0x0013,
    EvtTimeObservation = 0x0014,
    EvtUsbBundleReady = 0x0015,
    EvtPowertrain = 0x0016,
    EvtGnssFix = 0x0017,
    EvtVehicleCapabilities = 0x0018,
    EvtKeylessAndDriver = 0x0019,
    EvtBodyLightingWipers = 0x001A,
    EvtSafetyAndAdas = 0x001B,
    EvtParkingSensors = 0x001C,
    EvtVehicleDynamics = 0x001D,
    EvtEnergyEconomy = 0x001E,
    EvtHudStatus = 0x0020,
    EvtMaintenance = 0x0021,
    EvtVehicleWarnings = 0x0022,
    EvtVehicleClock = 0x0025,
    Ack = 0x00FF,

    // Commands (Guest -> `mzdd`)
    CmdSetVolume = 0x0100,
    CmdAdjustVolume = 0x0101,
    CmdSetMute = 0x0102,
    CmdSetAudioFocus = 0x0103,
    CmdSetVolumeHudHold = 0x0104,
    CmdSetEq = 0x0105,
    CmdSetBrightness = 0x0110,
    CmdSetBrightnessStep = 0x0111,
    CmdSetNightMode = 0x0112,
    CmdSetScreenOff = 0x0113,
    CmdSetScreenOffTimeout = 0x0114,
    CmdClaimDrmMaster = 0x0115,
    CmdSetNightTrimStep = 0x0116,
    CmdDrmYielded = 0x0117,
    CmdSetBacklightScale = 0x0119,
    // 0x0118 reserved (retired CmdReversePresented in v0.4.0: CAP_REVERSE_RENDER=1 Guests are trusted)
    CmdTuneRadio = 0x0120,
    CmdSeekRadio = 0x0121,
    CmdSetHudNav = 0x0130,
    CmdSetHudBrightness = 0x0131,
    CmdClearHud = 0x0132,
    CmdSetVehicleSetting = 0x0140,
    CmdMaintenanceAction = 0x0142,
    CmdBtStartPairing = 0x0150,
    CmdBtCancelPairing = 0x0151,
    CmdBtRespondSsp = 0x0152,
    CmdBtConnect = 0x0153,
    CmdBtDisconnect = 0x0154,
    CmdBtForget = 0x0155,
    CmdBtClearAll = 0x0156,
    CmdSetRadioCoex = 0x0157,
    CmdPowerHold = 0x0160,
    CmdGuestReady = 0x0161,
    CmdPowerdownReady = 0x0162,
    CmdGuestHeartbeat = 0x0163,
    CmdSyncGuestStorage = 0x0164,
    CmdRebootStock = 0x0165,
    CmdUninstall = 0x0166,
    CmdUsbUpdate = 0x0167,
    CmdDumpFlightRecorder = 0x0168,
    CmdEnterBootMenu = 0x0169,
    CmdCameraTestPattern = 0x0170,

    // Simulator-only injection (real `mzdd` ALWAYS returns `AckStatus::Unsupported`)
    CmdSimInject = 0x0F00,
}

impl TryFrom<u16> for HalOpcode {
    type Error = u16;
    fn try_from(v: u16) -> Result<Self, u16> {
        match v {
            0x0001 => Ok(Self::EvtHello),
            0x0002 => Ok(Self::EvtReverse),
            0x0003 => Ok(Self::EvtCamera),
            0x0004 => Ok(Self::EvtAudio),
            0x0005 => Ok(Self::EvtDisplay),
            0x0006 => Ok(Self::EvtPower),
            0x0007 => Ok(Self::EvtDoorUnlockWake),
            0x0008 => Ok(Self::EvtShutdownRequested),
            0x0009 => Ok(Self::EvtWatchdogHeartbeat),
            0x000A => Ok(Self::EvtVehicle),
            0x000B => Ok(Self::EvtTuner),
            0x000C => Ok(Self::EvtBluetooth),
            0x000D => Ok(Self::EvtBtSspRequest),
            0x000E => Ok(Self::EvtBtSspCleared),
            0x000F => Ok(Self::EvtVehicleSetting),
            0x0010 => Ok(Self::EvtLifecycle),
            0x0011 => Ok(Self::EvtVolumeUi),
            0x0012 => Ok(Self::EvtYieldDrmMaster),
            0x0013 => Ok(Self::EvtFlightRecorder),
            0x0014 => Ok(Self::EvtTimeObservation),
            0x0015 => Ok(Self::EvtUsbBundleReady),
            0x0016 => Ok(Self::EvtPowertrain),
            0x0017 => Ok(Self::EvtGnssFix),
            0x0018 => Ok(Self::EvtVehicleCapabilities),
            0x0019 => Ok(Self::EvtKeylessAndDriver),
            0x001A => Ok(Self::EvtBodyLightingWipers),
            0x001B => Ok(Self::EvtSafetyAndAdas),
            0x001C => Ok(Self::EvtParkingSensors),
            0x001D => Ok(Self::EvtVehicleDynamics),
            0x001E => Ok(Self::EvtEnergyEconomy),
            0x0020 => Ok(Self::EvtHudStatus),
            0x0021 => Ok(Self::EvtMaintenance),
            0x0022 => Ok(Self::EvtVehicleWarnings),
            0x0025 => Ok(Self::EvtVehicleClock),
            0x00FF => Ok(Self::Ack),
            0x0100 => Ok(Self::CmdSetVolume),
            0x0101 => Ok(Self::CmdAdjustVolume),
            0x0102 => Ok(Self::CmdSetMute),
            0x0103 => Ok(Self::CmdSetAudioFocus),
            0x0104 => Ok(Self::CmdSetVolumeHudHold),
            0x0105 => Ok(Self::CmdSetEq),
            0x0110 => Ok(Self::CmdSetBrightness),
            0x0111 => Ok(Self::CmdSetBrightnessStep),
            0x0112 => Ok(Self::CmdSetNightMode),
            0x0113 => Ok(Self::CmdSetScreenOff),
            0x0114 => Ok(Self::CmdSetScreenOffTimeout),
            0x0115 => Ok(Self::CmdClaimDrmMaster),
            0x0116 => Ok(Self::CmdSetNightTrimStep),
            0x0117 => Ok(Self::CmdDrmYielded),
            0x0119 => Ok(Self::CmdSetBacklightScale),
            0x0120 => Ok(Self::CmdTuneRadio),
            0x0121 => Ok(Self::CmdSeekRadio),
            0x0130 => Ok(Self::CmdSetHudNav),
            0x0131 => Ok(Self::CmdSetHudBrightness),
            0x0132 => Ok(Self::CmdClearHud),
            0x0140 => Ok(Self::CmdSetVehicleSetting),
            0x0142 => Ok(Self::CmdMaintenanceAction),
            0x0150 => Ok(Self::CmdBtStartPairing),
            0x0151 => Ok(Self::CmdBtCancelPairing),
            0x0152 => Ok(Self::CmdBtRespondSsp),
            0x0153 => Ok(Self::CmdBtConnect),
            0x0154 => Ok(Self::CmdBtDisconnect),
            0x0155 => Ok(Self::CmdBtForget),
            0x0156 => Ok(Self::CmdBtClearAll),
            0x0157 => Ok(Self::CmdSetRadioCoex),
            0x0160 => Ok(Self::CmdPowerHold),
            0x0161 => Ok(Self::CmdGuestReady),
            0x0162 => Ok(Self::CmdPowerdownReady),
            0x0163 => Ok(Self::CmdGuestHeartbeat),
            0x0164 => Ok(Self::CmdSyncGuestStorage),
            0x0165 => Ok(Self::CmdRebootStock),
            0x0166 => Ok(Self::CmdUninstall),
            0x0167 => Ok(Self::CmdUsbUpdate),
            0x0168 => Ok(Self::CmdDumpFlightRecorder),
            0x0169 => Ok(Self::CmdEnterBootMenu),
            0x0170 => Ok(Self::CmdCameraTestPattern),
            0x0F00 => Ok(Self::CmdSimInject),
            other => Err(other),
        }
    }
}

/// Fail-closed protocol errors returned by the binary codec and socket transport.
#[derive(Debug)]
pub enum ProtocolError {
    Io(io::Error),
    Tlv(TlvError),
    BadMagic { expected: u16, actual: u16 },
    PayloadTooLarge { max: usize, actual: usize },
    Truncated,
    UnknownOpcode(u16),
    InvalidField(&'static str),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Tlv(e) => write!(f, "TLV error: {e}"),
            Self::BadMagic { expected, actual } => {
                write!(
                    f,
                    "invalid HAL magic/version 0x{actual:04X} (expected 0x{expected:04X})"
                )
            }
            Self::PayloadTooLarge { max, actual } => {
                write!(f, "HAL payload too large ({actual} > {max} bytes)")
            }
            Self::Truncated => f.write_str("truncated HAL binary frame"),
            Self::UnknownOpcode(op) => write!(f, "unknown HAL opcode 0x{op:04X}"),
            Self::InvalidField(field) => write!(f, "invalid HAL field value: {field}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

impl From<io::Error> for ProtocolError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<TlvError> for ProtocolError {
    fn from(e: TlvError) -> Self {
        Self::Tlv(e)
    }
}

/// Fail-closed capability readiness tier (`0 = Unsupported` by default).
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CapabilitySupport {
    #[default]
    Unsupported = 0,
    Verified = 1,
    OptInExperimental = 2,
}

impl TryFrom<u8> for CapabilitySupport {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Unsupported),
            1 => Ok(Self::Verified),
            2 => Ok(Self::OptInExperimental),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioStream {
    Media = 0,
    Nav = 1,
    Voice = 2,
    Call = 3,
    Chime = 4,
}

impl TryFrom<u8> for AudioStream {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Media),
            1 => Ok(Self::Nav),
            2 => Ok(Self::Voice),
            3 => Ok(Self::Call),
            4 => Ok(Self::Chime),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AudioEqParam {
    Bass = 0,
    Treble = 1,
    Fade = 2,
    Balance = 3,
    SpeedVolume = 4,
    Centerpoint = 5,
    Audiopilot = 6,
}

impl TryFrom<u8> for AudioEqParam {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Bass),
            1 => Ok(Self::Treble),
            2 => Ok(Self::Fade),
            3 => Ok(Self::Balance),
            4 => Ok(Self::SpeedVolume),
            5 => Ok(Self::Centerpoint),
            6 => Ok(Self::Audiopilot),
            other => Err(other),
        }
    }
}

impl AudioEqParam {
    /// All 7 canonical Mazda Connect Gen-1 EQ parameters in wire-ID order (`0..=6`).
    pub const ALL: [Self; 7] = [
        Self::Bass,
        Self::Treble,
        Self::Fade,
        Self::Balance,
        Self::SpeedVolume,
        Self::Centerpoint,
        Self::Audiopilot,
    ];

    #[inline]
    pub const fn mask_bit(self) -> u32 {
        1u32 << (self as u8)
    }

    /// Canonical `(min, max)` inclusive wire range for this EQ parameter (single source of truth).
    #[inline]
    pub const fn bounds(self) -> (i8, i8) {
        match self {
            Self::Bass | Self::Treble => (-6, 6),
            Self::Fade | Self::Balance => (-8, 8),
            Self::SpeedVolume => (0, 7),
            Self::Centerpoint | Self::Audiopilot => (0, 1),
        }
    }

    /// Canonical neutral/default value (`0` for all parameters).
    #[inline]
    pub const fn default_value(self) -> i8 {
        0
    }

    /// Returns `true` for Bose-only parameters (`Centerpoint`, `Audiopilot`).
    #[inline]
    pub const fn is_bose_only(self) -> bool {
        matches!(self, Self::Centerpoint | Self::Audiopilot)
    }

    /// Returns `true` for non-Bose (standard) only parameters (`SpeedVolume` / ALC `0x34`).
    /// Bose-equipped vehicles replace ALC with `Audiopilot` (`0x84`).
    #[inline]
    pub const fn is_non_bose_only(self) -> bool {
        matches!(self, Self::SpeedVolume)
    }

    /// Returns `true` if this EQ parameter is supported on the given amp trim.
    #[inline]
    pub const fn is_supported_on(self, bose_amp: bool) -> bool {
        if bose_amp {
            !self.is_non_bose_only()
        } else {
            !self.is_bose_only()
        }
    }

    /// Returns `true` if `value` lies within [`Self::bounds()`].
    #[inline]
    pub const fn is_valid(self, value: i8) -> bool {
        let (min, max) = self.bounds();
        value >= min && value <= max
    }

    /// Clamp `value` into [`Self::bounds()`].
    #[inline]
    pub const fn clamp(self, value: i8) -> i8 {
        let (min, max) = self.bounds();
        if value < min {
            min
        } else if value > max {
            max
        } else {
            value
        }
    }

    /// Canonical [`AudioEqDescriptor`] list advertised in `EvtHello` for the given amp trim.
    pub fn canonical_descriptors(bose_amp: bool, live_tx: bool) -> Vec<AudioEqDescriptor> {
        let mut out = Vec::with_capacity(Self::ALL.len());
        for param in Self::ALL {
            let (min, max) = param.bounds();
            let support = if param.is_supported_on(bose_amp) {
                CapabilitySupport::Verified
            } else {
                CapabilitySupport::Unsupported
            };
            out.push(AudioEqDescriptor {
                param,
                support,
                min,
                max,
                default: param.default_value(),
                live_tx: live_tx && support == CapabilitySupport::Verified,
            });
        }
        out
    }

    /// Canonical `EvtHello::verified_eq_mask` bitmask for the given amp trim.
    ///
    /// - Bose (`bose_amp == true`): `0x6F` (Bass, Treble, Fade, Balance, Centerpoint, Audiopilot;
    ///   `SpeedVolume` / Non-Bose ALC bit 4 is clear because Bose uses AudioPilot).
    /// - Standard (`bose_amp == false`): `0x1F` (Bass, Treble, Fade, Balance, SpeedVolume).
    #[inline]
    pub const fn verified_mask(bose_amp: bool) -> u32 {
        let base = Self::Bass.mask_bit()
            | Self::Treble.mask_bit()
            | Self::Fade.mask_bit()
            | Self::Balance.mask_bit();
        if bose_amp {
            base | Self::Centerpoint.mask_bit() | Self::Audiopilot.mask_bit()
        } else {
            base | Self::SpeedVolume.mask_bit()
        }
    }
}

/// Multi-Mazda vehicle market region (`MZD_REGION_*` in `sdk/include/mzd.h`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum VehicleRegion {
    #[default]
    Unknown = 0,
    NorthAmerica = 1,
    Europe = 2,
    Japan = 3,
}

impl TryFrom<u8> for VehicleRegion {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::NorthAmerica),
            2 => Ok(Self::Europe),
            3 => Ok(Self::Japan),
            other => Err(other),
        }
    }
}

/// Typed `u16` vehicle/BCM setting key IDs (`MZD_VEH_SETTING_*` in `sdk/include/mzd.h`).
#[repr(u16)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum VehicleSettingKey {
    #[default]
    Custom = 0,
    WalkAwayLock = 1,
    ThreeBlinkTurnSignal = 2,
    AutoHeadlightSensitivity = 3,
    HudHeight = 4,
    InteriorLightTimeoutSec = 5,
    AutoRelockTimeSec = 6,
    RainSensingWipers = 7,
    DoorLockMode = 8,
    HudBrightness = 9,
    HudTilt = 10,
    InteriorLightDoorOpenMin = 11,
    HeadlightOffTimerSec = 12,
    KeylessUnlockMode = 13,
    KeylessBeepVolume = 14,
    TurnSignalVolume = 15,
    HeadlightOnWarningVol = 16,
    BsmVolume = 17,
    BsmEnabled = 18,
    FuelTripASync = 19,
    HighBeamControl = 20,
    LdwsAlertSound = 21,
    LdwsVolume = 22,
    HudActive = 23,
    HudAutoBrightness = 24,
    HudCalibration = 25,
    DistanceUnitMiles = 26,
    TempUnitFahrenheit = 27,
    DrlEnabled = 28,
    ComingHomeLightSec = 29,
    LeavingHomeLight = 30,
    AfsEnabled = 31,
}

impl VehicleSettingKey {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Custom => "",
            Self::WalkAwayLock => "walk_away_lock",
            Self::ThreeBlinkTurnSignal => "three_blink_turn_signal",
            Self::AutoHeadlightSensitivity => "auto_headlight_sensitivity",
            Self::HudHeight => "hud_height",
            Self::InteriorLightTimeoutSec => "interior_light_timeout_sec",
            Self::AutoRelockTimeSec => "auto_relock_time_sec",
            Self::RainSensingWipers => "rain_sensing_wipers",
            Self::DoorLockMode => "door_lock_mode",
            Self::HudBrightness => "hud_brightness",
            Self::HudTilt => "hud_tilt",
            Self::InteriorLightDoorOpenMin => "interior_light_door_open_min",
            Self::HeadlightOffTimerSec => "headlight_off_timer_sec",
            Self::KeylessUnlockMode => "keyless_unlock_mode",
            Self::KeylessBeepVolume => "keyless_beep_volume",
            Self::TurnSignalVolume => "turn_signal_volume",
            Self::HeadlightOnWarningVol => "headlight_on_warning_vol",
            Self::BsmVolume => "bsm_volume",
            Self::BsmEnabled => "bsm_enabled",
            Self::FuelTripASync => "fuel_trip_a_sync",
            Self::HighBeamControl => "high_beam_control",
            Self::LdwsAlertSound => "ldws_alert_sound",
            Self::LdwsVolume => "ldws_volume",
            Self::HudActive => "hud_active",
            Self::HudAutoBrightness => "hud_auto_brightness",
            Self::HudCalibration => "hud_calibration",
            Self::DistanceUnitMiles => "distance_unit_miles",
            Self::TempUnitFahrenheit => "temp_unit_fahrenheit",
            Self::DrlEnabled => "drl_enabled",
            Self::ComingHomeLightSec => "coming_home_light_sec",
            Self::LeavingHomeLight => "leaving_home_light",
            Self::AfsEnabled => "afs_enabled",
        }
    }

    pub fn from_key_str(s: &str) -> Self {
        match s {
            "walk_away_lock" => Self::WalkAwayLock,
            "three_blink_turn_signal" => Self::ThreeBlinkTurnSignal,
            "auto_headlight_sensitivity" => Self::AutoHeadlightSensitivity,
            "hud_height" => Self::HudHeight,
            "interior_light_timeout_sec" => Self::InteriorLightTimeoutSec,
            "auto_relock_time_sec" | "auto_relock_s" => Self::AutoRelockTimeSec,
            "rain_sensing_wipers" => Self::RainSensingWipers,
            "door_lock_mode" => Self::DoorLockMode,
            "hud_brightness" => Self::HudBrightness,
            "hud_tilt" => Self::HudTilt,
            "interior_light_door_open_min" => Self::InteriorLightDoorOpenMin,
            "headlight_off_timer_sec" => Self::HeadlightOffTimerSec,
            "keyless_unlock_mode" => Self::KeylessUnlockMode,
            "keyless_beep_volume" => Self::KeylessBeepVolume,
            "turn_signal_volume" => Self::TurnSignalVolume,
            "headlight_on_warning_vol" => Self::HeadlightOnWarningVol,
            "bsm_volume" => Self::BsmVolume,
            "bsm_enabled" => Self::BsmEnabled,
            "fuel_trip_a_sync" => Self::FuelTripASync,
            "high_beam_control" => Self::HighBeamControl,
            "ldws_alert_sound" => Self::LdwsAlertSound,
            "ldws_volume" => Self::LdwsVolume,
            "hud_active" => Self::HudActive,
            "hud_auto_brightness" => Self::HudAutoBrightness,
            "hud_calibration" => Self::HudCalibration,
            "distance_unit_miles" => Self::DistanceUnitMiles,
            "temp_unit_fahrenheit" => Self::TempUnitFahrenheit,
            "drl_enabled" => Self::DrlEnabled,
            "coming_home_light_sec" => Self::ComingHomeLightSec,
            "leaving_home_light" => Self::LeavingHomeLight,
            "afs_enabled" => Self::AfsEnabled,
            _ => Self::Custom,
        }
    }

    /// True when this typed key carries a [`VehicleSettingValue::Bool`] payload.
    #[inline]
    pub const fn is_bool(self) -> bool {
        matches!(
            self,
            Self::WalkAwayLock
                | Self::ThreeBlinkTurnSignal
                | Self::RainSensingWipers
                | Self::BsmEnabled
                | Self::FuelTripASync
                | Self::HighBeamControl
                | Self::HudActive
                | Self::HudAutoBrightness
                | Self::DistanceUnitMiles
                | Self::TempUnitFahrenheit
                | Self::DrlEnabled
                | Self::LeavingHomeLight
                | Self::AfsEnabled
        )
    }

    /// True when this key belongs to Mazda Active Driving Display (ADD HUD, VIP `0x0133`).
    #[inline]
    pub const fn is_hud(self) -> bool {
        matches!(
            self,
            Self::HudHeight
                | Self::HudBrightness
                | Self::HudTilt
                | Self::HudActive
                | Self::HudAutoBrightness
                | Self::HudCalibration
        )
    }

    /// True when this key belongs to cluster display units (VIP `0x0131`).
    #[inline]
    pub const fn is_unit(self) -> bool {
        matches!(self, Self::DistanceUnitMiles | Self::TempUnitFahrenheit)
    }

    /// True when writing this key requires the vehicle to be parked (`speed == 0`, not `D`/`L`/`R`).
    ///
    /// Chassis / door / lighting / turn / safety writes (`0x0129`, `0x0135`, `0x012F`, `0x0127`)
    /// require a parked vehicle, whereas HUD (`0x0133`) and cluster Units (`0x0131`) are allowed
    /// whenever ignition is on and Reverse is inactive.
    #[inline]
    pub const fn requires_parked(self) -> bool {
        !(self.is_hud() || self.is_unit())
    }

    /// Canonical `(min_val, max_val)` descriptor bounds for this key (`(0, 1)` for booleans).
    pub const fn default_bounds(self) -> (i32, i32) {
        match self {
            Self::Custom => (i32::MIN, i32::MAX),
            Self::WalkAwayLock
            | Self::ThreeBlinkTurnSignal
            | Self::RainSensingWipers
            | Self::BsmEnabled
            | Self::FuelTripASync
            | Self::HighBeamControl
            | Self::HudActive
            | Self::HudAutoBrightness
            | Self::DistanceUnitMiles
            | Self::TempUnitFahrenheit
            | Self::DrlEnabled
            | Self::LeavingHomeLight
            | Self::AfsEnabled => (0, 1),
            Self::AutoHeadlightSensitivity => (1, 5),
            Self::HudHeight => (-13, 13),
            Self::InteriorLightTimeoutSec => (7, 60),
            Self::AutoRelockTimeSec => (30, 90),
            Self::DoorLockMode => (0, 5),
            Self::HudBrightness => (-20, 20),
            Self::HudTilt => (-3, 3),
            Self::InteriorLightDoorOpenMin => (10, 60),
            Self::HeadlightOffTimerSec | Self::ComingHomeLightSec => (0, 120),
            Self::KeylessUnlockMode | Self::TurnSignalVolume => (0, 1),
            Self::KeylessBeepVolume => (0, 3),
            Self::HeadlightOnWarningVol
            | Self::BsmVolume
            | Self::LdwsAlertSound
            | Self::LdwsVolume => (0, 2),
            Self::HudCalibration => (-2, 2),
        }
    }

    /// Discrete allowed integer values for non-contiguous settings, or `None` for booleans and
    /// contiguous integer ranges (which use [`Self::default_bounds`]).
    pub const fn discrete_values(self) -> Option<&'static [i32]> {
        match self {
            Self::InteriorLightTimeoutSec => Some(&[7, 15, 30, 60]),
            Self::AutoRelockTimeSec => Some(&[30, 60, 90]),
            Self::InteriorLightDoorOpenMin => Some(&[10, 30, 60]),
            Self::HeadlightOffTimerSec | Self::ComingHomeLightSec => Some(&[0, 30, 60, 90, 120]),
            _ => None,
        }
    }

    /// Step `current` by `delta` steps (clamped at endpoints), always returning a value that
    /// satisfies [`Self::validate_value`] for typed keys (`1..=31`).
    ///
    /// - For boolean keys (`is_bool()`): toggles whenever `delta != 0`.
    /// - For discrete integer keys ([`Self::discrete_values`]): snaps to the nearest valid entry
    ///   if `current` is off-grid, then shifts the index by `delta` clamped to `0..len`.
    /// - For contiguous integer keys: steps by `delta` clamped to [`Self::default_bounds`]
    ///   (honoring `door_lock_max` clamped to `0..=5` for [`Self::DoorLockMode`]).
    /// - For [`Self::Custom`]: toggles `Bool` on `delta != 0` or saturating-adds `delta` to `Int`.
    pub fn step_value(
        self,
        current: VehicleSettingValue,
        delta: i32,
        door_lock_max: Option<i32>,
    ) -> VehicleSettingValue {
        if self == Self::Custom {
            return match current {
                VehicleSettingValue::Bool(b) => {
                    VehicleSettingValue::Bool(if delta != 0 { !b } else { b })
                }
                VehicleSettingValue::Int(v) => VehicleSettingValue::Int(v.saturating_add(delta)),
            };
        }
        if self.is_bool() {
            let cur = match current {
                VehicleSettingValue::Bool(b) => b,
                VehicleSettingValue::Int(v) => v != 0,
            };
            return VehicleSettingValue::Bool(if delta != 0 { !cur } else { cur });
        }
        let cur_i = match current {
            VehicleSettingValue::Int(v) => v,
            VehicleSettingValue::Bool(b) => i32::from(b),
        };
        if let Some(vals) = self.discrete_values() {
            let mut idx = 0usize;
            let mut best_dist = cur_i.abs_diff(vals[0]);
            for (i, &val) in vals.iter().enumerate().skip(1) {
                let d = cur_i.abs_diff(val);
                if d < best_dist {
                    best_dist = d;
                    idx = i;
                }
            }
            let next_idx = if delta >= 0 {
                idx.saturating_add(delta as usize).min(vals.len() - 1)
            } else {
                idx.saturating_sub(delta.unsigned_abs() as usize)
            };
            return VehicleSettingValue::Int(vals[next_idx]);
        }
        let (min_v, mut max_v) = self.default_bounds();
        if self == Self::DoorLockMode {
            max_v = door_lock_max.unwrap_or(5).clamp(0, 5);
        }
        let clamped_cur = cur_i.clamp(min_v, max_v);
        let next = clamped_cur.saturating_add(delta).clamp(min_v, max_v);
        VehicleSettingValue::Int(next)
    }

    /// Validate a [`VehicleSettingValue`] against this key's canonical kind, bounds, and discrete
    /// allowed set (including dynamic `DoorLockMode` variant ceiling `door_lock_max`).
    pub fn validate_value(
        self,
        value: VehicleSettingValue,
        door_lock_max: Option<i32>,
    ) -> Result<(), &'static str> {
        if self == Self::Custom {
            return Err("custom setting key requires descriptor validation");
        }
        if self.is_bool() {
            return match value {
                VehicleSettingValue::Bool(_) => Ok(()),
                VehicleSettingValue::Int(_) => Err("vehicle setting expects boolean value"),
            };
        }
        let VehicleSettingValue::Int(v) = value else {
            return Err("vehicle setting expects integer value");
        };
        let valid = match self {
            Self::AutoHeadlightSensitivity => (1..=5).contains(&v),
            Self::HudHeight => (-13..=13).contains(&v),
            Self::InteriorLightTimeoutSec => matches!(v, 7 | 15 | 30 | 60),
            Self::AutoRelockTimeSec => matches!(v, 30 | 60 | 90),
            Self::DoorLockMode => {
                let max = door_lock_max.unwrap_or(5).clamp(0, 5);
                (0..=max).contains(&v)
            }
            Self::HudBrightness => (-20..=20).contains(&v),
            Self::HudTilt => (-3..=3).contains(&v),
            Self::InteriorLightDoorOpenMin => matches!(v, 10 | 30 | 60),
            Self::HeadlightOffTimerSec | Self::ComingHomeLightSec => {
                matches!(v, 0 | 30 | 60 | 90 | 120)
            }
            Self::KeylessUnlockMode | Self::TurnSignalVolume => matches!(v, 0 | 1),
            Self::KeylessBeepVolume => (0..=3).contains(&v),
            Self::HeadlightOnWarningVol
            | Self::BsmVolume
            | Self::LdwsAlertSound
            | Self::LdwsVolume => (0..=2).contains(&v),
            Self::HudCalibration => (-2..=2).contains(&v),
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err("vehicle setting value out of allowed range")
        }
    }

    /// Build a verified [`VehicleSettingDescriptor`] for a typed key (`1..=31`).
    pub fn verified_descriptor(self, live_tx: bool) -> VehicleSettingDescriptor {
        VehicleSettingDescriptor {
            key_id: self,
            key: self.as_str().to_owned(),
            support: CapabilitySupport::Verified,
            value_kind: if self.is_bool() { 0 } else { 1 },
            live_tx,
        }
    }

    #[inline]
    pub const fn mask_bit(self) -> u32 {
        let id = self as u16;
        if id == 0 || id >= 32 {
            0
        } else {
            1u32 << id
        }
    }
}

impl TryFrom<u16> for VehicleSettingKey {
    type Error = u16;
    fn try_from(v: u16) -> Result<Self, u16> {
        match v {
            0 => Ok(Self::Custom),
            1 => Ok(Self::WalkAwayLock),
            2 => Ok(Self::ThreeBlinkTurnSignal),
            3 => Ok(Self::AutoHeadlightSensitivity),
            4 => Ok(Self::HudHeight),
            5 => Ok(Self::InteriorLightTimeoutSec),
            6 => Ok(Self::AutoRelockTimeSec),
            7 => Ok(Self::RainSensingWipers),
            8 => Ok(Self::DoorLockMode),
            9 => Ok(Self::HudBrightness),
            10 => Ok(Self::HudTilt),
            11 => Ok(Self::InteriorLightDoorOpenMin),
            12 => Ok(Self::HeadlightOffTimerSec),
            13 => Ok(Self::KeylessUnlockMode),
            14 => Ok(Self::KeylessBeepVolume),
            15 => Ok(Self::TurnSignalVolume),
            16 => Ok(Self::HeadlightOnWarningVol),
            17 => Ok(Self::BsmVolume),
            18 => Ok(Self::BsmEnabled),
            19 => Ok(Self::FuelTripASync),
            20 => Ok(Self::HighBeamControl),
            21 => Ok(Self::LdwsAlertSound),
            22 => Ok(Self::LdwsVolume),
            23 => Ok(Self::HudActive),
            24 => Ok(Self::HudAutoBrightness),
            25 => Ok(Self::HudCalibration),
            26 => Ok(Self::DistanceUnitMiles),
            27 => Ok(Self::TempUnitFahrenheit),
            28 => Ok(Self::DrlEnabled),
            29 => Ok(Self::ComingHomeLightSec),
            30 => Ok(Self::LeavingHomeLight),
            31 => Ok(Self::AfsEnabled),
            other => Err(other),
        }
    }
}

/// Reason `mzdd` requests the active Guest to release DRM Master (`EvtYieldDrmMaster`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DrmYieldReason {
    Reverse = 1,
    Recovery = 2,
    BootPrompt = 3,
}

impl TryFrom<u8> for DrmYieldReason {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            1 => Ok(Self::Reverse),
            2 => Ok(Self::Recovery),
            3 => Ok(Self::BootPrompt),
            other => Err(other),
        }
    }
}

/// Origin of a [`VolumeUiEvent`] (`MZD_VOL_ORIGIN_*` in `sdk/include/mzd.h`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VolumeEventOrigin {
    UserKnob = 0,
    UserSwc = 1,
    UserMute = 2,
    HardwareSync = 3,
}

impl TryFrom<u8> for VolumeEventOrigin {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::UserKnob),
            1 => Ok(Self::UserSwc),
            2 => Ok(Self::UserMute),
            3 => Ok(Self::HardwareSync),
            other => Err(other),
        }
    }
}

/// Normalized volume-change notification emitted by Layer 1 (`EvtVolumeUi`, `0x0011`).
///
/// `user_initiated == true` indicates a genuine driver-initiated volume/mute change (after Layer 1
/// filters Mazda's 500 ms TAU `0x019b` boot bursts, stream-switch echoes, and unchanged resyncs);
/// `user_initiated == false` indicates a silent hardware/amp state sync. Guests decide how to
/// present volume feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeUiEvent {
    pub display_stream: AudioStream,
    pub latched_stream: AudioStream,
    pub level: u8,
    pub max_level: u8,
    pub music_muted: bool,
    pub user_initiated: bool,
    pub event_origin: VolumeEventOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioEqDescriptor {
    pub param: AudioEqParam,
    pub support: CapabilitySupport,
    pub min: i8,
    pub max: i8,
    pub default: i8,
    pub live_tx: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VehicleSettingDescriptor {
    pub key_id: VehicleSettingKey,
    pub key: String,
    pub support: CapabilitySupport,
    /// `0` = boolean (`VehicleSettingValue::Bool`), `1` = signed 32-bit int (`VehicleSettingValue::Int`).
    pub value_kind: u8,
    pub live_tx: bool,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GuestStorageBacking {
    Memory = 0,
    Boot1 = 1,
    Removable = 2,
}

impl TryFrom<u8> for GuestStorageBacking {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Memory),
            1 => Ok(Self::Boot1),
            2 => Ok(Self::Removable),
            other => Err(other),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestStorageInfo {
    pub path: String,
    pub backing: GuestStorageBacking,
    pub quota_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HalHello {
    pub board_id: String,
    pub display: [u16; 2],
    pub has_backup_camera: bool,
    pub has_carplay: bool,
    pub has_tuner: bool,
    pub has_hud: bool,
    pub hud_support: CapabilitySupport,
    pub hud_live_tx_enabled: bool,
    pub bose_amp: bool,
    pub max_volume: u8,
    pub region: VehicleRegion,
    pub boot1_bytes: u64,
    pub verified_eq_mask: u32,
    pub verified_bcm_mask: u32,
    pub audio_eq: Vec<AudioEqDescriptor>,
    pub vehicle_settings: Vec<VehicleSettingDescriptor>,
    pub guest_storage: GuestStorageInfo,
}

impl HalHello {
    #[inline]
    pub const fn has_bose(&self) -> bool {
        self.bose_amp
    }

    #[inline]
    pub const fn has_camera(&self) -> bool {
        self.has_backup_camera
    }

    /// Look up the [`AudioEqDescriptor`] advertised for `param`, if present.
    #[inline]
    pub fn eq_descriptor(&self, param: AudioEqParam) -> Option<&AudioEqDescriptor> {
        self.audio_eq.iter().find(|d| d.param == param)
    }

    /// Returns `true` if `param` is verified and accepts live TX writes on this vehicle.
    ///
    /// When `audio_eq` descriptors are present, requires `support == Verified && live_tx`.
    /// When `audio_eq` is empty, falls back to `verified_eq_mask`.
    #[inline]
    pub fn is_eq_live(&self, param: AudioEqParam) -> bool {
        if let Some(d) = self.eq_descriptor(param) {
            d.support == CapabilitySupport::Verified && d.live_tx
        } else if self.audio_eq.is_empty() {
            (self.verified_eq_mask & param.mask_bit()) != 0
        } else {
            false
        }
    }

    /// Look up the [`VehicleSettingDescriptor`] advertised for a typed [`VehicleSettingKey`]
    /// (`1..=31`). Always returns `None` for [`VehicleSettingKey::Custom`].
    #[inline]
    pub fn setting_descriptor(&self, key: VehicleSettingKey) -> Option<&VehicleSettingDescriptor> {
        if key == VehicleSettingKey::Custom {
            return None;
        }
        self.vehicle_settings.iter().find(|d| d.key_id == key)
    }

    /// Returns `true` if a typed [`VehicleSettingKey`] (`1..=31`) is verified and accepts live TX
    /// writes on this vehicle.
    ///
    /// Always returns `false` for [`VehicleSettingKey::Custom`]. When `vehicle_settings`
    /// descriptors are present, requires `support == Verified && live_tx`. When `vehicle_settings`
    /// is empty, falls back to `verified_bcm_mask`.
    #[inline]
    pub fn is_setting_live(&self, key: VehicleSettingKey) -> bool {
        if key == VehicleSettingKey::Custom {
            return false;
        }
        if let Some(d) = self.setting_descriptor(key) {
            d.support == CapabilitySupport::Verified && d.live_tx
        } else if self.vehicle_settings.is_empty() {
            (self.verified_bcm_mask & key.mask_bit()) != 0
        } else {
            false
        }
    }
}

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AckStatus {
    Ok = 0,
    Unsupported = 1,
    DisabledByPolicy = 2,
    InhibitedByReverse = 3,
    InhibitedByTbtOwner = 4,
    BlockedByInterlock = 5,
    InvalidValue = 6,
    BadRequest = 7,
    UnknownOpcode = 8,
}

impl TryFrom<u16> for AckStatus {
    type Error = u16;
    fn try_from(v: u16) -> Result<Self, u16> {
        match v {
            0 => Ok(Self::Ok),
            1 => Ok(Self::Unsupported),
            2 => Ok(Self::DisabledByPolicy),
            3 => Ok(Self::InhibitedByReverse),
            4 => Ok(Self::InhibitedByTbtOwner),
            5 => Ok(Self::BlockedByInterlock),
            6 => Ok(Self::InvalidValue),
            7 => Ok(Self::BadRequest),
            8 => Ok(Self::UnknownOpcode),
            other => Err(other),
        }
    }
}

#[must_use = "inspect HalAck::status instead of ignoring command failure"]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HalAck {
    pub status: AckStatus,
    pub detail: String,
    pub persisted: bool,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReverseSource {
    Gpio = 0,
    Vip = 1,
    Sim = 2,
}

impl TryFrom<u8> for ReverseSource {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Gpio),
            1 => Ok(Self::Vip),
            2 => Ok(Self::Sim),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum VideoStandard {
    #[default]
    Unknown = 0,
    Ntsc = 1,
    Pal = 2,
}

impl TryFrom<u8> for VideoStandard {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Ntsc),
            2 => Ok(Self::Pal),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IgnitionState {
    Off = 0,
    Acc = 1,
    Run = 2,
    Start = 3,
}

impl TryFrom<u8> for IgnitionState {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Off),
            1 => Ok(Self::Acc),
            2 => Ok(Self::Run),
            3 => Ok(Self::Start),
            other => Err(other),
        }
    }
}

/// Normalized Layer-1 vehicle power-management phase (`MZD_POWER_PHASE_*` in `sdk/include/mzd.h`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PowerPhase {
    #[default]
    Running = 0,
    PreWake = 1,
    AccOffDebounce = 2,
    PowerHold = 3,
    Quiescing = 4,
    PoweringDown = 5,
}

impl TryFrom<u8> for PowerPhase {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Running),
            1 => Ok(Self::PreWake),
            2 => Ok(Self::AccOffDebounce),
            3 => Ok(Self::PowerHold),
            4 => Ok(Self::Quiescing),
            5 => Ok(Self::PoweringDown),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShutdownReason {
    AccOff = 0,
    LowVoltage = 1,
    Thermal = 2,
    User = 3,
}

impl TryFrom<u8> for ShutdownReason {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::AccOff),
            1 => Ok(Self::LowVoltage),
            2 => Ok(Self::Thermal),
            3 => Ok(Self::User),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum VehicleGear {
    #[default]
    Unknown = 0,
    Park = 1,
    Reverse = 2,
    Neutral = 3,
    Drive = 4,
    Low = 5,
}

impl TryFrom<u8> for VehicleGear {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Park),
            2 => Ok(Self::Reverse),
            3 => Ok(Self::Neutral),
            4 => Ok(Self::Drive),
            5 => Ok(Self::Low),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RadioBand {
    Fm = 0,
    Am = 1,
}

impl TryFrom<u8> for RadioBand {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Fm),
            1 => Ok(Self::Am),
            other => Err(other),
        }
    }
}

impl RadioBand {
    /// Canonical `(min_khz, max_khz, step_khz)` grid for this band and market region
    /// (`VehicleRegion::Unknown` falls back to `NorthAmerica`).
    #[inline]
    pub const fn region_grid(self, region: VehicleRegion) -> (u32, u32, u32) {
        match (self, region) {
            (Self::Fm, VehicleRegion::NorthAmerica | VehicleRegion::Unknown) => (
                crate::FM_NA_MIN_KHZ,
                crate::FM_NA_MAX_KHZ,
                crate::FM_NA_STEP_KHZ,
            ),
            (Self::Am, VehicleRegion::NorthAmerica | VehicleRegion::Unknown) => (
                crate::AM_NA_MIN_KHZ,
                crate::AM_NA_MAX_KHZ,
                crate::AM_NA_STEP_KHZ,
            ),
            (Self::Fm, VehicleRegion::Europe) => (
                crate::FM_EU_MIN_KHZ,
                crate::FM_EU_MAX_KHZ,
                crate::FM_EU_STEP_KHZ,
            ),
            (Self::Am, VehicleRegion::Europe) => (
                crate::AM_EU_MIN_KHZ,
                crate::AM_EU_MAX_KHZ,
                crate::AM_EU_STEP_KHZ,
            ),
            (Self::Fm, VehicleRegion::Japan) => (
                crate::FM_JP_MIN_KHZ,
                crate::FM_JP_MAX_KHZ,
                crate::FM_JP_STEP_KHZ,
            ),
            (Self::Am, VehicleRegion::Japan) => (
                crate::AM_JP_MIN_KHZ,
                crate::AM_JP_MAX_KHZ,
                crate::AM_JP_STEP_KHZ,
            ),
        }
    }

    /// Returns `true` if `freq_khz` is within range and aligned to the regional step grid.
    #[inline]
    pub const fn is_valid_frequency(self, region: VehicleRegion, freq_khz: u32) -> bool {
        let (min, max, step) = self.region_grid(region);
        freq_khz >= min && freq_khz <= max && (freq_khz - min) % step == 0
    }

    /// Step one channel up or down within the regional band grid (wrapping cleanly at bounds).
    #[inline]
    pub const fn step_frequency(self, region: VehicleRegion, freq_khz: u32, up: bool) -> u32 {
        let (min, max, step) = self.region_grid(region);
        if up {
            if freq_khz < min || freq_khz + step > max {
                min
            } else {
                freq_khz + step
            }
        } else if freq_khz > max || freq_khz < min + step {
            max
        } else {
            freq_khz - step
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NightModePolicy {
    Auto = 0,
    Day = 1,
    Night = 2,
}

impl TryFrom<u8> for NightModePolicy {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Auto),
            1 => Ok(Self::Day),
            2 => Ok(Self::Night),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HudGuidanceSource {
    Carplay = 0,
    NativeMaps = 1,
    Guest = 2,
}

impl TryFrom<u8> for HudGuidanceSource {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Carplay),
            1 => Ok(Self::NativeMaps),
            2 => Ok(Self::Guest),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum InterlockBlock {
    #[default]
    None = 0,
    Reverse = 1,
    NotParked = 2,
    AccOff = 3,
    LowBattery = 4,
    StaleVip = 5,
    UnverifiedBackup = 6,
}

impl TryFrom<u8> for InterlockBlock {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::None),
            1 => Ok(Self::Reverse),
            2 => Ok(Self::NotParked),
            3 => Ok(Self::AccOff),
            4 => Ok(Self::LowBattery),
            5 => Ok(Self::StaleVip),
            6 => Ok(Self::UnverifiedBackup),
            other => Err(other),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VehicleSettingValue {
    Bool(bool),
    Int(i32),
}

/// Maximum transient backlight PWM ramp duration (`MZD_BACKLIGHT_SCALE_MAX_RAMP_MS` in `sdk/include/mzd.h`).
pub const BACKLIGHT_SCALE_MAX_RAMP_MS: u16 = 3_000;

/// Flag bits for [`HalEvent::Bluetooth`] (`MZD_BT_FLAG_*` in `sdk/include/mzd.h`).
pub const BT_FLAG_DISCOVERABLE: u8 = 1 << 0;
pub const BT_FLAG_PAIRABLE: u8 = 1 << 1;
/// Set once `bluetoothd` is online, initial `GetManagedObjects` bootstrap succeeded, and no fault is active.
pub const BT_FLAG_READY: u8 = 1 << 2;

/// Flag bits for [`TimeObservation`] (`MZD_TIME_FLAG_*` in `sdk/include/mzd.h`).
pub const TIME_FLAG_VALID: u8 = 1 << 0;
pub const TIME_FLAG_HAS_UTC_OFFSET: u8 = 1 << 1;
pub const TIME_FLAG_HAS_DST_OFFSET: u8 = 1 << 2;
pub const TIME_FLAG_HAS_UNCERTAINTY: u8 = 1 << 3;

/// Independent hardware/car time source (`MZD_TIME_SRC_*` in `sdk/include/mzd.h`).
///
/// Layer 1 exposes each source independently (never picking a winner); phone/CarPlay time
/// originates in `cprxd` (`/run/cprxd/control.sock` `time_observation`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TimeSource {
    #[default]
    Unknown = 0,
    Gnss = 1,
    Rtc = 2,
    VehicleBus = 3,
    Sim = 4,
}

impl TryFrom<u8> for TimeSource {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Gnss),
            2 => Ok(Self::Rtc),
            3 => Ok(Self::VehicleBus),
            4 => Ok(Self::Sim),
            other => Err(other),
        }
    }
}

/// Normalized time observation (`EvtTimeObservation`, `0x0014`, 32 B C-ABI).
///
/// Carries no opinionated year bounds (any representable `i64` Unix ms including pre-1970 or 1975
/// is valid). `observed_mono_ms` uses `CLOCK_MONOTONIC` so freshness and forward projection stay
/// immune to `CLOCK_REALTIME` steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeObservation {
    pub source: TimeSource,
    pub valid: bool,
    pub observed_mono_ms: u64,
    pub utc_ms: Option<i64>,
    pub utc_offset_min: Option<i16>,
    pub dst_offset_min: Option<i16>,
    pub uncertainty_ms: Option<u32>,
}

impl TimeObservation {
    /// Construct an explicit invalidation observation (e.g. GNSS fix lost or RTC absent).
    #[inline]
    pub const fn invalid(source: TimeSource, observed_mono_ms: u64) -> Self {
        Self {
            source,
            valid: false,
            observed_mono_ms,
            utc_ms: None,
            utc_offset_min: None,
            dst_offset_min: None,
            uncertainty_ms: None,
        }
    }

    /// Monotonic age in milliseconds relative to `now_mono_ms`.
    #[inline]
    pub const fn age_ms(&self, now_mono_ms: u64) -> u64 {
        now_mono_ms.saturating_sub(self.observed_mono_ms)
    }

    /// Project `utc_ms` forward to `now_mono_ms` via monotonic elapsed time (`None` if invalid).
    #[inline]
    pub fn projected_utc_ms(&self, now_mono_ms: u64) -> Option<i64> {
        if !self.valid {
            return None;
        }
        let base = self.utc_ms?;
        let dt = i64::try_from(self.age_ms(now_mono_ms)).ok()?;
        base.checked_add(dt)
    }
}

/// Flag bits for [`UsbBundleInfo`] (`MZD_USB_BUNDLE_FLAG_*` in `sdk/include/mzd.h`).
pub const USB_BUNDLE_FLAG_PRESENT: u8 = 1 << 0;
pub const USB_BUNDLE_FLAG_CAN_INSTALL: u8 = 1 << 1;
pub const USB_BUNDLE_FLAG_HAS_INITRAMFS: u8 = 1 << 2;

/// Verified removable USB OS bundle descriptor (`EvtUsbBundleReady`, `0x0015`, 16 B C-ABI + TLVs).
///
/// Emitted whenever Layer 1 detects and cryptographically verifies a `cmu-boot.toml` OS bundle on
/// a removable USB drive (`present == true`), and again with `present == false` when unplugged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsbBundleInfo {
    pub present: bool,
    pub can_install: bool,
    pub has_initramfs: bool,
    pub schema: u8,
    pub kernel_bytes: u32,
    pub initramfs_bytes: u32,
    pub total_bytes: u32,
    pub name: String,
    pub version: String,
    pub board: String,
    pub sha256: String,
    pub bundle_dir: String,
}

impl UsbBundleInfo {
    /// Construct an absent/unplugged USB OS bundle notification (`present == false`).
    #[inline]
    pub const fn absent() -> Self {
        Self {
            present: false,
            can_install: false,
            has_initramfs: false,
            schema: 0,
            kernel_bytes: 0,
            initramfs_bytes: 0,
            total_bytes: 0,
            name: String::new(),
            version: String::new(),
            board: String::new(),
            sha256: String::new(),
            bundle_dir: String::new(),
        }
    }

    /// Human-readable display label (`"<name> <version>"`, `"<name>"`, or `"<unnamed>"`).
    pub fn display_label(&self) -> String {
        let base = if self.name.is_empty() {
            "<unnamed>"
        } else {
            self.name.as_str()
        };
        if self.version.is_empty() || base.contains(self.version.as_str()) {
            base.to_owned()
        } else {
            format!("{base} {}", self.version)
        }
    }
}

/// Execution mode for `CmdUsbUpdate` (`0x0167`, `MZD_USB_UPDATE_*` in `sdk/include/mzd.h`).
///
/// An empty `0 B` wire payload defaults to [`UsbUpdateMode::Install`] for v1 backwards compatibility.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum UsbUpdateMode {
    #[default]
    Install = 0,
    Try = 1,
}

impl TryFrom<u8> for UsbUpdateMode {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Install),
            1 => Ok(Self::Try),
            other => Err(other),
        }
    }
}

/// Presence bitmask bits for [`PowertrainTelemetry`] (`MZD_PT_VALID_*` in `sdk/include/mzd.h`).
pub const PT_VALID_RPM: u32 = 1 << 0;
pub const PT_VALID_PCM_SPEED: u32 = 1 << 1;
pub const PT_VALID_ACCEL_PEDAL: u32 = 1 << 2;
pub const PT_VALID_COOLANT_TEMP: u32 = 1 << 3;
pub const PT_VALID_BARO_KPA: u32 = 1 << 4;
pub const PT_VALID_ODOMETER_KM: u32 = 1 << 5;
pub const PT_VALID_AMBIENT_TEMP: u32 = 1 << 6;
pub const PT_VALID_CAN_BATTERY_MV: u32 = 1 << 7;
pub const PT_VALID_FUEL_LEVEL: u32 = 1 << 8;
pub const PT_VALID_STEERING_TORQUE: u32 = 1 << 9;
pub const PT_VALID_EPAS_POWER: u32 = 1 << 10;

/// Normalized vehicle powertrain, environmental, fuel, odometer, and EPAS telemetry snapshot
/// (`EvtPowertrain`, `0x0016`, fixed 32 B C-ABI `struct mzd_evt_powertrain`).
///
/// Each field is explicitly optional via the wire `valid_mask` bitmask so partial updates from
/// independent CAN/VIP frames (`0x015B`, `0x0107`, `0x0123`, `0x011B`, `0x0119`) never conflate
/// unobserved fields with zero readings (such as `0 RPM` or `0 °C`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PowertrainTelemetry {
    /// Engine speed in RPM (`0x015B` `u16@3 * 2`).
    pub engine_rpm: Option<u16>,
    /// PCM vehicle speed in `0.01 km/h` (`0x015B` `u16@1`).
    pub pcm_speed_kph_x100: Option<u16>,
    /// Raw accelerator pedal position (`0x015B` `u16@5`).
    pub accel_pedal_raw: Option<u16>,
    /// Engine coolant temperature in °C (`0x0107` `b1 - 40`).
    pub coolant_temp_c: Option<i16>,
    /// Barometric pressure in kPa (`0x0107` `b4 * 2`).
    pub baro_kpa: Option<u16>,
    /// Total vehicle odometer in km (`0x0123` sub-opcode `0xC001` `u32@2`).
    pub odometer_km: Option<u32>,
    /// Outside ambient temperature in °C (`0x0123` sub-opcode `0xC001` `b6 - 40`).
    pub ambient_temp_c: Option<i16>,
    /// CAN GCC supply rail in mV (`0x0123` sub-opcode `0xC000` `b7 * 250`; coarse 250 mV steps,
    /// distinct from the calibrated 18 mV ATOD ADC rail in `EvtPower`/`state.shm`).
    pub can_battery_mv: Option<u16>,
    /// Indicated fuel tank gauge level units (`0x011B` `mask=0x04` `b1`).
    pub fuel_level_raw: Option<u8>,
    /// Signed EPAS steering column torque (`0x0119` `b2 - 128`, `0` = centered).
    pub steering_torque: Option<i8>,
    /// EPAS assist power level (`0x0119` `b1`).
    pub epas_assist_power: Option<u8>,
}

impl PowertrainTelemetry {
    /// Compute the wire `valid_mask` (`MZD_PT_VALID_*`) for all present fields.
    #[inline]
    pub const fn valid_mask(&self) -> u32 {
        let mut m = 0u32;
        if self.engine_rpm.is_some() {
            m |= PT_VALID_RPM;
        }
        if self.pcm_speed_kph_x100.is_some() {
            m |= PT_VALID_PCM_SPEED;
        }
        if self.accel_pedal_raw.is_some() {
            m |= PT_VALID_ACCEL_PEDAL;
        }
        if self.coolant_temp_c.is_some() {
            m |= PT_VALID_COOLANT_TEMP;
        }
        if self.baro_kpa.is_some() {
            m |= PT_VALID_BARO_KPA;
        }
        if self.odometer_km.is_some() {
            m |= PT_VALID_ODOMETER_KM;
        }
        if self.ambient_temp_c.is_some() {
            m |= PT_VALID_AMBIENT_TEMP;
        }
        if self.can_battery_mv.is_some() {
            m |= PT_VALID_CAN_BATTERY_MV;
        }
        if self.fuel_level_raw.is_some() {
            m |= PT_VALID_FUEL_LEVEL;
        }
        if self.steering_torque.is_some() {
            m |= PT_VALID_STEERING_TORQUE;
        }
        if self.epas_assist_power.is_some() {
            m |= PT_VALID_EPAS_POWER;
        }
        m
    }

    /// Returns `true` when no telemetry field has been observed yet.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.valid_mask() == 0
    }

    /// Merge all present (`Some`) fields from `delta` into `self`.
    /// Returns `true` if any field changed value or transitioned from `None` to `Some`.
    pub fn merge_from(&mut self, delta: &Self) -> bool {
        let mut changed = false;
        macro_rules! merge_opt {
            ($field:ident) => {
                if let Some(v) = delta.$field {
                    if self.$field != Some(v) {
                        self.$field = Some(v);
                        changed = true;
                    }
                }
            };
        }
        merge_opt!(engine_rpm);
        merge_opt!(pcm_speed_kph_x100);
        merge_opt!(accel_pedal_raw);
        merge_opt!(coolant_temp_c);
        merge_opt!(baro_kpa);
        merge_opt!(odometer_km);
        merge_opt!(ambient_temp_c);
        merge_opt!(can_battery_mv);
        merge_opt!(fuel_level_raw);
        merge_opt!(steering_torque);
        merge_opt!(epas_assist_power);
        changed
    }
}

/// Presence bitmask bits for [`GnssFixObservation`] (`MZD_GNSS_VALID_*` in `sdk/include/mzd.h`).
pub const GNSS_VALID_POS: u32 = 1 << 0;
pub const GNSS_VALID_ALT: u32 = 1 << 1;
pub const GNSS_VALID_GEOID: u32 = 1 << 2;
pub const GNSS_VALID_SPEED: u32 = 1 << 3;
pub const GNSS_VALID_HEADING: u32 = 1 << 4;
pub const GNSS_VALID_HDOP: u32 = 1 << 5;
pub const GNSS_VALID_UTC: u32 = 1 << 6;

/// Maximum number of `MZD_TLV_NMEA_SENTENCE` (`0x0019`) TLVs attached to one `EvtGnssFix`.
pub const MAX_GNSS_NMEA_SENTENCES: usize = 4;
/// Maximum ASCII byte length of a single validated `MZD_TLV_NMEA_SENTENCE` (`0x0019`).
pub const MAX_GNSS_NMEA_SENTENCE_BYTES: usize = 120;

/// Normalized GNSS fix quality (`MZD_GNSS_FIX_*` in `sdk/include/mzd.h`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GnssFixQuality {
    #[default]
    Invalid = 0,
    Gps = 1,
    Dgps = 2,
    DeadReckoning = 3,
}

impl TryFrom<u8> for GnssFixQuality {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Invalid),
            1 => Ok(Self::Gps),
            2 => Ok(Self::Dgps),
            3 => Ok(Self::DeadReckoning),
            other => Err(other),
        }
    }
}

/// Validate a single bounded, checksum-verified NMEA-0183 sentence (`$xxGGA`/`$xxRMC`/`$xxVTG`/`$xxHDT`).
///
/// Rejects control characters (including `\r`, `\n`, `\0`), oversized lines (`> 120 B`),
/// non-ASCII bytes, unsupported proprietary formatters (e.g. `$PSTM*`), and bad `*XX` XOR checksums.
pub fn is_valid_gnss_nmea_sentence(s: &str) -> bool {
    if s.len() < 10 || s.len() > MAX_GNSS_NMEA_SENTENCE_BYTES {
        return false;
    }
    if !s.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
        return false;
    }
    let Some(rest) = s.strip_prefix('$') else {
        return false;
    };
    let Some((body, hex)) = rest.split_once('*') else {
        return false;
    };
    if hex.len() != 2 || body.contains('$') || body.contains('*') {
        return false;
    }
    let Some((tag, _)) = body.split_once(',') else {
        return false;
    };
    if tag.len() != 5 || !tag.bytes().all(|b| b.is_ascii_uppercase()) {
        return false;
    }
    if !matches!(&tag[2..5], "GGA" | "RMC" | "VTG" | "HDT") {
        return false;
    }
    let Ok(expected) = u8::from_str_radix(hex, 16) else {
        return false;
    };
    let actual = body.bytes().fold(0u8, |acc, b| acc ^ b);
    actual == expected
}

/// Normalized onboard vehicle GNSS fix observation (`EvtGnssFix`, `0x0017`,
/// fixed 48 B C-ABI `struct mzd_evt_gnss_fix` + optional `0..=4` `TLV_NMEA_SENTENCE` TLVs).
///
/// Layer 1 absorbs hardware UART framing, `*XX` checksum validation, and 1024-week GPS rollover
/// unfolding below the API while staying 100% OS- and CarPlay-agnostic.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GnssFixObservation {
    /// `CLOCK_MONOTONIC` milliseconds when this epoch completed on the host.
    pub observed_mono_ms: u64,
    /// Signed Unix epoch milliseconds (`1970-01-01T00:00:00Z`, 1024-week GPS rollover normalized).
    pub utc_ms: Option<i64>,
    /// Fix quality (`Invalid`, `Gps`, `Dgps`, `DeadReckoning`).
    pub fix_quality: GnssFixQuality,
    /// Number of satellites used in the fix (`0..=255`).
    pub satellites: u8,
    /// Latitude in `1e-7` degrees (`-900_000_000..=900_000_000`; North positive, South negative).
    pub lat_e7: Option<i32>,
    /// Longitude in `1e-7` degrees (`-1_800_000_000..=1_800_000_000`; East positive, West negative).
    pub lon_e7: Option<i32>,
    /// Altitude above mean sea level in millimeters.
    pub alt_mm: Option<i32>,
    /// Geoid separation in millimeters.
    pub geoid_sep_mm: Option<i32>,
    /// Ground speed in centimeters per second (`0.01 m/s`).
    pub speed_cm_s: Option<u32>,
    /// True course / heading over ground in millidegrees (`0..=360_000`).
    pub heading_mdeg: Option<u32>,
    /// Horizontal dilution of precision × 100 (e.g. `125` = `1.25`).
    pub hdop_e2: Option<u16>,
    /// Optional bounded (`<= 4`), checksum-verified ASCII NMEA-0183 sentences for this epoch
    /// (`$GPGGA`, `$GPRMC`, `$GPVTG`, `$GPHDT` without trailing `\r\n`).
    pub nmea_sentences: Vec<String>,
}

impl GnssFixObservation {
    /// Compute the wire `valid_mask` (`MZD_GNSS_VALID_*`) for all present fields.
    #[inline]
    pub const fn valid_mask(&self) -> u32 {
        let mut m = 0u32;
        if self.lat_e7.is_some() && self.lon_e7.is_some() {
            m |= GNSS_VALID_POS;
        }
        if self.alt_mm.is_some() {
            m |= GNSS_VALID_ALT;
        }
        if self.geoid_sep_mm.is_some() {
            m |= GNSS_VALID_GEOID;
        }
        if self.speed_cm_s.is_some() {
            m |= GNSS_VALID_SPEED;
        }
        if self.heading_mdeg.is_some() {
            m |= GNSS_VALID_HEADING;
        }
        if self.hdop_e2.is_some() {
            m |= GNSS_VALID_HDOP;
        }
        if self.utc_ms.is_some() {
            m |= GNSS_VALID_UTC;
        }
        m
    }

    /// Returns `true` when this observation represents a usable position fix.
    #[inline]
    pub const fn has_valid_fix(&self) -> bool {
        !matches!(self.fix_quality, GnssFixQuality::Invalid)
            && self.lat_e7.is_some()
            && self.lon_e7.is_some()
    }
}

/// Presence bitmask bits for [`EnergyEconomyEvent`] (`MZD_EEM_VALID_*` in `sdk/include/mzd.h`).
pub const EEM_VALID_PULSES: u32 = 1 << 0;
pub const EEM_VALID_CLUSTER_AVG: u32 = 1 << 1;
pub const EEM_VALID_UNITS: u32 = 1 << 2;
pub const EEM_VALID_IELOOP_BARS: u32 = 1 << 3;
pub const EEM_VALID_IELOOP_TOTALS: u32 = 1 << 4;
pub const EEM_VALID_IELOOP_FLOW: u32 = 1 << 5;
pub const EEM_VALID_IELOOP_WARN: u32 = 1 << 6;
pub const EEM_VALID_ISTOP_STATE: u32 = 1 << 7;
pub const EEM_VALID_ISTOP_READINESS: u32 = 1 << 8;
pub const EEM_VALID_CYL_DEACT: u32 = 1 << 9;
pub const EEM_VALID_EQUIP_FLAGS: u32 = 1 << 10;
pub const EEM_VALID_OIL_DETERIOR: u32 = 1 << 11;
pub const EEM_VALID_DCDC: u32 = 1 << 12;
pub const EEM_VALID_REGEN_EQUIP: u32 = 1 << 13;
pub const EEM_VALID_FUEL_EQUIP: u32 = 1 << 14;

/// Bitmask flags for [`EnergyEconomyEvent::dcdc_flags`] (`MZD_DCDC_FLAG_*` in `sdk/include/mzd.h`,
/// decoded from Public CAN `0x0153` / `CAN 0x20A`).
pub const DCDC_FLAG_FORCED_TERM: u8 = 1 << 0;
pub const DCDC_FLAG_CTL_START: u8 = 1 << 1;
pub const DCDC_FLAG_DIR_CNNCT_RLY: u8 = 1 << 2;
pub const DCDC_FLAG_RSTRT_SWTCH: u8 = 1 << 3;
pub const DCDC_FLAG_CAPA_DCHRG: u8 = 1 << 4;

/// Bitmask flags for [`EnergyEconomyEvent::istop_flags`] (`MZD_ISTOP_FLAG_*` in `sdk/include/mzd.h`).
pub const ISTOP_FLAG_READY: u16 = 1 << 0;
pub const ISTOP_FLAG_PT_READY: u16 = 1 << 1;
pub const ISTOP_FLAG_DENY_BATT: u16 = 1 << 2;
pub const ISTOP_FLAG_DENY_AC: u16 = 1 << 3;
pub const ISTOP_FLAG_DENY_KEY_CABIN: u16 = 1 << 4;
pub const ISTOP_FLAG_DENY_STEER: u16 = 1 << 5;
pub const ISTOP_FLAG_DENY_BRAKE: u16 = 1 << 6;
pub const ISTOP_FLAG_DENY_DPF: u16 = 1 << 7;
pub const ISTOP_FLAG_DENY_NRANGE: u16 = 1 << 8;
pub const ISTOP_FLAG_LAMP_GREEN: u16 = 1 << 9;
pub const ISTOP_FLAG_LAMP_AMBER: u16 = 1 << 10;
pub const ISTOP_FLAG_HEC_AVG_RESET: u16 = 1 << 11;

/// Display fuel economy unit derived from cluster distance & fuel-unit configuration.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FuelEconomyUnit {
    MpgUs = 0,
    LPer100Km = 1,
    KmPerL = 2,
}

/// Normalized i-ELOOP, fuel economy, i-stop (SISS), and cylinder deactivation telemetry snapshot
/// (`EvtEnergyEconomy`, `0x001E`, fixed 48 B C-ABI `struct mzd_evt_energy_economy`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EnergyEconomyEvent {
    pub valid_mask: u32,
    pub odo_pulse_total: u32,
    pub fuel_pulse_total: u32,
    pub cluster_avg_fuel_raw: u16,
    pub svd_fuel_rate_raw: u16,
    pub svd_fuel_ieloop_raw: u16,
    pub regen_power_iel_raw: u16,
    pub elec_load_iel_raw: u16,
    pub istop_flags: u16,
    pub regen_bar_lvl: u8,
    pub cap_charge_bar_lvl: u8,
    pub cap_to_elec_active: u8,
    pub energy_flow_state: u8,
    pub cap_soc_level: u8,
    pub cap_soc_pct_warn: u8,
    pub siss_status: u8,
    pub siss_engine_state: u8,
    pub cyl_state: u8,
    pub dist_unit_cfg: u8,
    pub fuel_unit_cfg: u8,
    pub regen_type: u8,
    pub bisg_type: u8,
    pub fuel_type: u8,
    pub oil_deteriorate_lvl: u8,
    pub trip_reset_sync_mode: u8,
    /// `0x0153` (`CAN 0x20A`) DC-DC converter & bypass relay flags (`DCDC_FLAG_*`, valid when
    /// [`EEM_VALID_DCDC`] is set).
    pub dcdc_flags: u8,
    /// `0x0153` bit 4 `p[6]` `DcdcOut_U_Rq` (`100..=180` observed on live car; `0xFF` = SNA;
    /// `0` when [`EEM_VALID_DCDC`] is clear).
    pub dcdc_out_u_rq: u8,
    /// `0x0153` bit 10 `p[12]` `DcdcSocChrgOver_U_Rq` (`17` = 12 V battery recovery cap,
    /// `31` = full 25 V EDLC regen unlocked).
    pub dcdc_soc_chrg_over_u_rq: u8,
    /// `0x0112 (mask=0x02)` `p[1]` `RegenCtlStat_D_Actl` (`0` = off/unknown, `1` = standby,
    /// `2` = active deceleration regen; valid under [`EEM_VALID_IELOOP_WARN`]).
    pub regen_ctl_stat: u8,
}

impl EnergyEconomyEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.valid_mask == 0
    }

    /// `true` once a real `0x0153` (`CAN 0x20A`) DC-DC converter status frame has been decoded.
    #[inline]
    pub const fn dcdc_valid(&self) -> bool {
        (self.valid_mask & EEM_VALID_DCDC) != 0
    }

    /// `0x0153` `DcdcCtlStrt_B_Rq`: `Some(false)` = DC-DC standby/off, `Some(true)` = active,
    /// `None` if `0x0153` has not been received.
    #[inline]
    pub const fn dcdc_ctl_start(&self) -> Option<bool> {
        if self.dcdc_valid() {
            Some((self.dcdc_flags & DCDC_FLAG_CTL_START) != 0)
        } else {
            None
        }
    }

    /// `0x0153` `DirCnnctRlyCtl_B_Rq`: `Some(true)` = Direct-Connect Bypass Relay closed
    /// (alternator direct to 12 V bus), `Some(false)` = open (EDLC/DC-DC active).
    #[inline]
    pub const fn dcdc_direct_connect_relay(&self) -> Option<bool> {
        if self.dcdc_valid() {
            Some((self.dcdc_flags & DCDC_FLAG_DIR_CNNCT_RLY) != 0)
        } else {
            None
        }
    }

    /// `0x0153` `DcdcForcedTermination_B_Rq`: `Some(true)` if forced termination is requested.
    #[inline]
    pub const fn dcdc_forced_termination(&self) -> Option<bool> {
        if self.dcdc_valid() {
            Some((self.dcdc_flags & DCDC_FLAG_FORCED_TERM) != 0)
        } else {
            None
        }
    }

    /// `true` when `0x0153` reports `DcdcSocChrgOver_U_Rq == 17` (12 V battery recovery cap mode,
    /// as opposed to `31` = full 25 V EDLC regen unlocked).
    #[inline]
    pub const fn dcdc_charging_12v_recovery(&self) -> bool {
        self.dcdc_valid() && self.dcdc_soc_chrg_over_u_rq == 17
    }

    /// Whether the vehicle is equipped with Mazda i-ELOOP (`REGEN_Types == 2`, matching Stock
    /// `svcjcieem.so :: EEM_sendEquippedData @ 0x3d78`), strictly gated on [`EEM_VALID_REGEN_EQUIP`].
    #[inline]
    pub const fn ieloop_equipped(&self) -> Option<bool> {
        if (self.valid_mask & EEM_VALID_REGEN_EQUIP) != 0 {
            Some(self.regen_type == 2)
        } else {
            None
        }
    }

    /// Whether the vehicle is equipped with Mazda i-stop (`FuelType ∈ {10, 11}`, matching Stock
    /// `svcjcieem.so :: EEM_sendEquippedData @ 0x3d88..0x3df8`), strictly gated on
    /// [`EEM_VALID_FUEL_EQUIP`] so all-zero `0x0108`/`0x0159` frames on non-i-stop trims never
    /// produce false positives.
    #[inline]
    pub const fn istop_equipped(&self) -> Option<bool> {
        if (self.valid_mask & EEM_VALID_FUEL_EQUIP) != 0 {
            Some(self.fuel_type == 10 || self.fuel_type == 11)
        } else {
            None
        }
    }

    /// Resolve the active display [`FuelEconomyUnit`] from cluster unit configuration.
    ///
    /// Imperial distance (`dist_unit_cfg == 2` or `imperial_distance_override == Some(true)`)
    /// selects [`FuelEconomyUnit::MpgUs`]; metric distance selects [`FuelEconomyUnit::KmPerL`]
    /// when `fuel_unit_cfg == 2` under [`EEM_VALID_UNITS`], otherwise [`FuelEconomyUnit::LPer100Km`].
    #[inline]
    pub const fn fuel_unit(&self, imperial_distance_override: Option<bool>) -> FuelEconomyUnit {
        let imperial = match imperial_distance_override {
            Some(v) => v,
            None => (self.valid_mask & EEM_VALID_UNITS) != 0 && self.dist_unit_cfg == 2,
        };
        if imperial {
            FuelEconomyUnit::MpgUs
        } else if (self.valid_mask & EEM_VALID_UNITS) != 0 && self.fuel_unit_cfg == 2 {
            FuelEconomyUnit::KmPerL
        } else {
            FuelEconomyUnit::LPer100Km
        }
    }

    /// Validated cluster cumulative average fuel consumption in `0.01 L/100km` units (`0..=16_100`).
    ///
    /// Returns `None` if [`EEM_VALID_CLUSTER_AVG`] is clear or the raw value is over-range
    /// (`0xFFFD`) / SNA (`0xFFFF`).
    #[inline]
    pub const fn cluster_avg_fuel_l_per_100km_x100(&self) -> Option<u16> {
        if (self.valid_mask & EEM_VALID_CLUSTER_AVG) != 0 && self.cluster_avg_fuel_raw <= 16_100 {
            Some(self.cluster_avg_fuel_raw)
        } else {
            None
        }
    }

    /// Validated cluster cumulative average fuel economy in **`0.1 US MPG`** (tenths of US MPG).
    ///
    /// Applies Mazda Gen-1's exact integer rounding formula with div-by-zero protection and a
    /// `99.9 US MPG` (`999`) clamp whenever `cluster_avg_fuel_raw <= 235` (`<= 2.35 L/100km`).
    #[inline]
    pub const fn cluster_avg_fuel_us_mpg_x10(&self) -> Option<u16> {
        match self.cluster_avg_fuel_l_per_100km_x100() {
            Some(x) if x <= 235 => Some(999),
            Some(x) => Some(((2_351_808u32 / (x as u32) + 5) / 10) as u16),
            None => None,
        }
    }

    /// Validated cluster cumulative average fuel economy in **`0.1 km/L`** (tenths of km/L).
    ///
    /// Applies Mazda Gen-1's exact integer rounding formula (`(1_000_000 / x + 5) / 10`) with
    /// div-by-zero protection and Mazda's factory `60.0 km/L` (`600`) ceiling whenever
    /// `cluster_avg_fuel_raw <= 166` (`<= 1.66 L/100km`).
    #[inline]
    pub const fn cluster_avg_fuel_km_per_l_x10(&self) -> Option<u16> {
        match self.cluster_avg_fuel_l_per_100km_x100() {
            Some(x) if x <= 166 => Some(600),
            Some(x) => Some(((1_000_000u32 / (x as u32) + 5) / 10) as u16),
            None => None,
        }
    }

    /// Merge all fields covered by `delta.valid_mask` into `self` without wiping unrelated
    /// already-populated fields.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask;
        if m == 0 {
            return;
        }
        if (m & EEM_VALID_PULSES) != 0 {
            self.odo_pulse_total = delta.odo_pulse_total;
            self.fuel_pulse_total = delta.fuel_pulse_total;
        }
        if (m & EEM_VALID_CLUSTER_AVG) != 0 {
            self.cluster_avg_fuel_raw = delta.cluster_avg_fuel_raw;
            if (delta.istop_flags & ISTOP_FLAG_HEC_AVG_RESET) != 0 {
                self.istop_flags |= ISTOP_FLAG_HEC_AVG_RESET;
            } else {
                self.istop_flags &= !ISTOP_FLAG_HEC_AVG_RESET;
            }
        }
        if (m & EEM_VALID_UNITS) != 0 {
            if delta.dist_unit_cfg != 0 || (self.valid_mask & EEM_VALID_UNITS) == 0 {
                self.dist_unit_cfg = delta.dist_unit_cfg;
            }
            if delta.fuel_unit_cfg != 0 || (self.valid_mask & EEM_VALID_UNITS) == 0 {
                self.fuel_unit_cfg = delta.fuel_unit_cfg;
            }
        }
        if (m & EEM_VALID_IELOOP_BARS) != 0 {
            let had = (self.valid_mask & EEM_VALID_IELOOP_BARS) != 0;
            if delta.regen_bar_lvl != 0xFF {
                self.regen_bar_lvl = delta.regen_bar_lvl;
            } else if !had {
                self.regen_bar_lvl = 0;
            }
            if delta.cap_charge_bar_lvl != 0xFF {
                self.cap_charge_bar_lvl = delta.cap_charge_bar_lvl;
            } else if !had {
                self.cap_charge_bar_lvl = 0;
            }
            if delta.cap_to_elec_active != 0xFF {
                self.cap_to_elec_active = delta.cap_to_elec_active;
            } else if !had {
                self.cap_to_elec_active = 0;
            }
        }
        if (m & EEM_VALID_IELOOP_TOTALS) != 0 {
            let had = (self.valid_mask & EEM_VALID_IELOOP_TOTALS) != 0;
            if delta.svd_fuel_rate_raw != 0xFFFF || !had {
                self.svd_fuel_rate_raw = delta.svd_fuel_rate_raw;
            }
            if delta.svd_fuel_ieloop_raw != 0xFFFF || !had {
                self.svd_fuel_ieloop_raw = delta.svd_fuel_ieloop_raw;
            }
            if delta.regen_power_iel_raw != 0xFFFF || !had {
                self.regen_power_iel_raw = delta.regen_power_iel_raw;
            }
            if delta.elec_load_iel_raw != 0xFFFF || !had {
                self.elec_load_iel_raw = delta.elec_load_iel_raw;
            }
        }
        if (m & EEM_VALID_IELOOP_FLOW) != 0 {
            let had = (self.valid_mask & EEM_VALID_IELOOP_FLOW) != 0;
            if delta.energy_flow_state != 0xFF {
                self.energy_flow_state = delta.energy_flow_state;
            } else if !had {
                self.energy_flow_state = 0;
            }
            if delta.cap_soc_level != 8 && delta.cap_soc_level != 0xFF {
                self.cap_soc_level = delta.cap_soc_level;
            } else if !had {
                self.cap_soc_level = if delta.cap_soc_level == 0xFF {
                    0
                } else {
                    delta.cap_soc_level
                };
            }
        }
        if (m & EEM_VALID_IELOOP_WARN) != 0 {
            let had = (self.valid_mask & EEM_VALID_IELOOP_WARN) != 0;
            if delta.cap_soc_pct_warn <= 100 || !had {
                self.cap_soc_pct_warn = delta.cap_soc_pct_warn;
            }
            if delta.regen_ctl_stat != 0xFF {
                self.regen_ctl_stat = delta.regen_ctl_stat;
            } else if !had {
                self.regen_ctl_stat = 0;
            }
        }
        if (m & EEM_VALID_ISTOP_STATE) != 0 {
            self.siss_status = delta.siss_status;
            self.siss_engine_state = delta.siss_engine_state;
            let lamp_mask = ISTOP_FLAG_LAMP_GREEN | ISTOP_FLAG_LAMP_AMBER;
            self.istop_flags = (self.istop_flags & !lamp_mask) | (delta.istop_flags & lamp_mask);
        }
        if (m & EEM_VALID_ISTOP_READINESS) != 0 {
            let rdy_mask = ISTOP_FLAG_READY
                | ISTOP_FLAG_PT_READY
                | ISTOP_FLAG_DENY_BATT
                | ISTOP_FLAG_DENY_AC
                | ISTOP_FLAG_DENY_KEY_CABIN
                | ISTOP_FLAG_DENY_STEER
                | ISTOP_FLAG_DENY_BRAKE
                | ISTOP_FLAG_DENY_DPF
                | ISTOP_FLAG_DENY_NRANGE;
            self.istop_flags = (self.istop_flags & !rdy_mask) | (delta.istop_flags & rdy_mask);
        }
        if (m & EEM_VALID_CYL_DEACT) != 0 {
            self.cyl_state = delta.cyl_state;
        }
        if (m & EEM_VALID_REGEN_EQUIP) != 0 {
            self.regen_type = delta.regen_type;
            self.valid_mask |= EEM_VALID_EQUIP_FLAGS;
        }
        if (m & EEM_VALID_FUEL_EQUIP) != 0 {
            self.fuel_type = delta.fuel_type;
            self.valid_mask |= EEM_VALID_EQUIP_FLAGS;
        }
        if (m & EEM_VALID_EQUIP_FLAGS) != 0 && delta.bisg_type != 0 {
            self.bisg_type = delta.bisg_type;
        }
        if (m & EEM_VALID_OIL_DETERIOR) != 0 {
            self.oil_deteriorate_lvl = delta.oil_deteriorate_lvl;
        }
        if (m & EEM_VALID_DCDC) != 0 {
            let had = (self.valid_mask & EEM_VALID_DCDC) != 0;
            if delta.dcdc_flags != 0xFF {
                self.dcdc_flags = delta.dcdc_flags;
            } else if !had {
                self.dcdc_flags = 0;
            }
            if delta.dcdc_out_u_rq != 0 || !had {
                self.dcdc_out_u_rq = delta.dcdc_out_u_rq;
            }
            if delta.dcdc_soc_chrg_over_u_rq != 0 || !had {
                self.dcdc_soc_chrg_over_u_rq = delta.dcdc_soc_chrg_over_u_rq;
            }
        }
        if delta.trip_reset_sync_mode != 0 {
            self.trip_reset_sync_mode = delta.trip_reset_sync_mode;
        }
        self.valid_mask |= m;
    }

    /// Capacitor charge bar count (`0..=6`), preferring authoritative `0x0147` (`EEM_VALID_IELOOP_BARS`,
    /// `cap_charge_bar_lvl <= 6`) and falling back to `0x0179` (`EEM_VALID_IELOOP_FLOW`,
    /// `cap_soc_level in 1..=6`, rejecting `0` not-applicable, `7` reserved, and `8` keep-prior).
    #[inline]
    pub const fn cap_charge_bars(&self) -> Option<u8> {
        if (self.valid_mask & EEM_VALID_IELOOP_BARS) != 0 && self.cap_charge_bar_lvl <= 6 {
            Some(self.cap_charge_bar_lvl)
        } else if (self.valid_mask & EEM_VALID_IELOOP_FLOW) != 0
            && self.cap_soc_level >= 1
            && self.cap_soc_level <= 6
        {
            Some(self.cap_soc_level)
        } else {
            None
        }
    }

    /// Validated raw capacitor state-of-charge percentage (`0..=100%`) from `0x0112`, rejecting
    /// `0xFF` SNA values.
    #[inline]
    pub const fn cap_soc_pct(&self) -> Option<u8> {
        if (self.valid_mask & EEM_VALID_IELOOP_WARN) != 0 && self.cap_soc_pct_warn <= 100 {
            Some(self.cap_soc_pct_warn)
        } else {
            None
        }
    }

    /// Live i-ELOOP regenerative generation power in Watts (`1 W/LSB`), rejecting `0xFFFF` SNA.
    #[inline]
    pub const fn regen_watts(&self) -> Option<u16> {
        if (self.valid_mask & EEM_VALID_IELOOP_TOTALS) != 0 && self.regen_power_iel_raw != 0xFFFF {
            Some(self.regen_power_iel_raw)
        } else {
            None
        }
    }

    /// Live i-ELOOP electrical load power in Watts (`1 W/LSB`), rejecting `0xFFFF` SNA.
    #[inline]
    pub const fn elec_load_watts(&self) -> Option<u16> {
        if (self.valid_mask & EEM_VALID_IELOOP_TOTALS) != 0 && self.elec_load_iel_raw != 0xFFFF {
            Some(self.elec_load_iel_raw)
        } else {
            None
        }
    }

    /// Whether deceleration regeneration is currently active.
    ///
    /// Live `0x0149` Watts (`EEM_VALID_IELOOP_TOTALS`, `!= 0xFFFF`) takes strict precedence over
    /// `0x0147` regen bars (preventing stale latched bar levels from faking active regen after
    /// generation drops to `0 W`). When `0x0149` is absent or `0xFFFF` SNA, falls back to
    /// `0x0147` (`regen_bar_lvl in 1..=10`) or `0x0112` (`regen_ctl_stat == 2`).
    #[inline]
    pub const fn is_regen_active(&self) -> bool {
        if (self.valid_mask & EEM_VALID_IELOOP_TOTALS) != 0 && self.regen_power_iel_raw != 0xFFFF {
            self.regen_power_iel_raw > 0
        } else {
            let has_bars = (self.valid_mask & EEM_VALID_IELOOP_BARS) != 0
                && self.regen_bar_lvl >= 1
                && self.regen_bar_lvl <= 10;
            let has_ctl =
                (self.valid_mask & EEM_VALID_IELOOP_WARN) != 0 && self.regen_ctl_stat == 2;
            has_bars || has_ctl
        }
    }
}

/// Presence bitmask bits for [`KeylessDriverEvent`] (`MZD_KEYLESS_VALID_*` in `sdk/include/mzd.h`).
pub const KEYLESS_VALID_STATUS: u32 = 1 << 0;
pub const KEYLESS_VALID_START_KEY: u32 = 1 << 1;
pub const KEYLESS_VALID_DSM_MEMORY: u32 = 1 << 2;

/// Keyless status flag bits for [`KeylessDriverEvent::key_flags`] (`MZD_KEY_FLAG_*`).
pub const KEY_FLAG_GREEN: u8 = 1 << 0;
pub const KEY_FLAG_BATTERY_LOW: u8 = 1 << 1;
pub const KEY_FLAG_NOT_FOUND: u8 = 1 << 2;
pub const KEY_FLAG_POWER_NOT_OFF: u8 = 1 << 3;
pub const KEY_FLAG_BUZZER: u8 = 1 << 4;
pub const KEY_FLAG_SYSTEM_CHECK: u8 = 1 << 5;

/// Sentinel for [`KeylessDriverEvent::engine_start_key`] before any `0x0176` frame is received.
pub const KEYLESS_START_KEY_UNSEEN: u16 = 0xFFFF;

/// Normalized SmartKey / keyless entry and driver start-key identity snapshot
/// (`EvtKeylessAndDriver`, `0x0019`, fixed 20 B C-ABI `struct mzd_evt_keyless_driver`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// - `KEYLESS_VALID_STATUS`: decoded from car-observed VIP `0x0105` (`KeyLessControl_Status`).
///   Note that `transmitter_no` (`0x0105 p[11]`) is a distinct CAN `0x274` bitfield from `0x0176`
///   `Eng_StartKey` and is unused by Stock JCI DriverID.
/// - `KEYLESS_VALID_START_KEY`: decoded from statically analyzed VIP `0x0176` (`Eng_StartKey`,
///   `0 = Unknown`, `1..=5 = Driver 1..=5`, values `> 5` clamped to `0`; `0xFFFF` = unseen).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeylessDriverEvent {
    pub valid_mask: u32,
    pub engine_start_key: u16,
    pub transmitter_no: u8,
    pub door_lock_state: u8,
    pub key_flags: u8,
    pub lamp_key_red: u8,
    pub escl_display: u8,
}

impl Default for KeylessDriverEvent {
    fn default() -> Self {
        Self {
            valid_mask: 0,
            engine_start_key: KEYLESS_START_KEY_UNSEEN,
            transmitter_no: 0,
            door_lock_state: 0,
            key_flags: 0,
            lamp_key_red: 0,
            escl_display: 0,
        }
    }
}

impl KeylessDriverEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.valid_mask == 0
    }

    /// Validated driver slot (`1..=5`) from `0x0176` (`Eng_StartKey`), returning `None` when
    /// unseen (`KEYLESS_VALID_START_KEY` clear or `0xFFFF`), `0` (`Unknown`), or out of range.
    #[inline]
    pub const fn driver_id(&self) -> Option<u8> {
        if (self.valid_mask & KEYLESS_VALID_START_KEY) != 0
            && self.engine_start_key >= 1
            && self.engine_start_key <= 5
        {
            Some(self.engine_start_key as u8)
        } else {
            None
        }
    }

    /// True when `0x0105` (`Key_Green_Cntrl`) indicates the SmartKey is ready to start.
    #[inline]
    pub const fn is_key_green(&self) -> bool {
        (self.valid_mask & KEYLESS_VALID_STATUS) != 0 && (self.key_flags & KEY_FLAG_GREEN) != 0
    }

    /// True when `0x0105` (`Key_Battery_Low`) indicates low key-fob battery.
    #[inline]
    pub const fn is_key_battery_low(&self) -> bool {
        (self.valid_mask & KEYLESS_VALID_STATUS) != 0
            && (self.key_flags & KEY_FLAG_BATTERY_LOW) != 0
    }

    /// True when `0x0105` (`Key_Not_Found`) indicates the SmartKey fob is absent from the cabin.
    #[inline]
    pub const fn is_key_not_found(&self) -> bool {
        (self.valid_mask & KEYLESS_VALID_STATUS) != 0 && (self.key_flags & KEY_FLAG_NOT_FOUND) != 0
    }

    /// Merge all fields covered by `delta.valid_mask` into `self` without wiping unrelated fields.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask;
        if m == 0 {
            return;
        }
        if (m & KEYLESS_VALID_STATUS) != 0 {
            self.transmitter_no = delta.transmitter_no;
            self.door_lock_state = delta.door_lock_state;
            self.key_flags = delta.key_flags;
            self.lamp_key_red = delta.lamp_key_red;
            self.escl_display = delta.escl_display;
        }
        if (m & KEYLESS_VALID_START_KEY) != 0 {
            self.engine_start_key = if delta.engine_start_key <= 5 {
                delta.engine_start_key
            } else {
                0
            };
        }
        self.valid_mask |= m;
    }
}

/// Presence bitmask bits for [`BodyLightingWipersEvent`] (`MZD_BODY_VALID_*` in `sdk/include/mzd.h`).
pub const BODY_VALID_DOORS: u32 = 1 << 0;
pub const BODY_VALID_LIGHTS_WIPERS: u32 = 1 << 1;
pub const BODY_VALID_STOP_HAZARD: u32 = 1 << 2;
pub const BODY_VALID_FBCM: u32 = 1 << 3;

/// Four cabin door ajar bits for [`BodyLightingWipersEvent::doors_ajar_mask`] (`MZD_DOOR_AJAR_*`).
///
/// Gen-1 Mazda VIP (`0x0122`) reports only the 4 cabin doors (driver, passenger, rear-left,
/// rear-right); trunk/liftgate and hood ajar are not exposed on Gen-1 VIP.
pub const DOOR_AJAR_DRIVER: u8 = 1 << 0;
pub const DOOR_AJAR_PASSENGER: u8 = 1 << 1;
pub const DOOR_AJAR_REAR_LEFT: u8 = 1 << 2;
pub const DOOR_AJAR_REAR_RIGHT: u8 = 1 << 3;

/// Turn signal, hazard, and ESS bits for [`BodyLightingWipersEvent::turn_hazard_mask`].
pub const TURN_HAZARD_LEFT: u8 = 1 << 0;
pub const TURN_HAZARD_RIGHT: u8 = 1 << 1;
pub const TURN_HAZARD_HAZARD: u8 = 1 << 2;
pub const TURN_HAZARD_ESS: u8 = 1 << 3;

/// Exterior lamp bits for [`BodyLightingWipersEvent::exterior_lamp_mask`].
pub const EXT_LAMP_PARK: u8 = 1 << 0;
pub const EXT_LAMP_HIGH_BEAM: u8 = 1 << 1;
pub const EXT_LAMP_FRONT_FOG: u8 = 1 << 2;
pub const EXT_LAMP_REAR_FOG: u8 = 1 << 3;
pub const EXT_LAMP_STOP: u8 = 1 << 4;
pub const EXT_LAMP_HEADLIGHT_FAULT: u8 = 1 << 5;

/// Normalized cabin doors, exterior lighting, wipers, fluids, and oil-pressure snapshot
/// (`EvtBodyLightingWipers`, `0x001A`, fixed 24 B C-ABI `struct mzd_evt_body_lighting_wipers`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// Decoded from car-observed VIP `0x0122` (4 cabin doors + rear fog; no trunk/hood ajar on Gen-1),
/// `0x0101` (turn indicators, ESS, high beam, headlights, fogs, park lamps, front wiper, RLS,
/// washer/brake fluid), `0x0120` (hazard + stop lamp), and `0x0162` (rear wiper, oil pressure
/// warning, headlight fault).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BodyLightingWipersEvent {
    pub valid_mask: u32,
    pub doors_ajar_mask: u8,
    pub turn_hazard_mask: u8,
    pub exterior_lamp_mask: u8,
    pub headlight_mode: u8,
    pub rls_headlight_req: u8,
    pub front_wiper_state: u8,
    pub rls_wiper_req: u8,
    pub rear_wiper_active: u8,
    pub washer_fluid_level: u8,
    pub brake_fluid_level: u8,
    pub oil_pressure_warn: u8,
}

impl BodyLightingWipersEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.valid_mask == 0
    }

    #[inline]
    pub const fn any_door_ajar(&self) -> bool {
        (self.valid_mask & BODY_VALID_DOORS) != 0 && (self.doors_ajar_mask & 0x0F) != 0
    }

    #[inline]
    pub const fn driver_door_ajar(&self) -> bool {
        (self.valid_mask & BODY_VALID_DOORS) != 0 && (self.doors_ajar_mask & DOOR_AJAR_DRIVER) != 0
    }

    #[inline]
    pub const fn passenger_door_ajar(&self) -> bool {
        (self.valid_mask & BODY_VALID_DOORS) != 0
            && (self.doors_ajar_mask & DOOR_AJAR_PASSENGER) != 0
    }

    #[inline]
    pub const fn rear_left_door_ajar(&self) -> bool {
        (self.valid_mask & BODY_VALID_DOORS) != 0
            && (self.doors_ajar_mask & DOOR_AJAR_REAR_LEFT) != 0
    }

    #[inline]
    pub const fn rear_right_door_ajar(&self) -> bool {
        (self.valid_mask & BODY_VALID_DOORS) != 0
            && (self.doors_ajar_mask & DOOR_AJAR_REAR_RIGHT) != 0
    }

    #[inline]
    pub const fn is_high_beam(&self) -> bool {
        (self.valid_mask & BODY_VALID_LIGHTS_WIPERS) != 0
            && (self.exterior_lamp_mask & EXT_LAMP_HIGH_BEAM) != 0
    }

    #[inline]
    pub const fn is_hazard_active(&self) -> bool {
        (self.valid_mask & BODY_VALID_STOP_HAZARD) != 0
            && (self.turn_hazard_mask & TURN_HAZARD_HAZARD) != 0
    }

    #[inline]
    pub const fn is_brake_lamp_on(&self) -> bool {
        (self.valid_mask & BODY_VALID_STOP_HAZARD) != 0
            && (self.exterior_lamp_mask & EXT_LAMP_STOP) != 0
    }

    #[inline]
    pub const fn is_front_wiper_active(&self) -> bool {
        (self.valid_mask & BODY_VALID_LIGHTS_WIPERS) != 0 && self.front_wiper_state != 0
    }

    /// Merge all fields covered by `delta.valid_mask` into `self` without clobbering unrelated
    /// source groups (e.g., `0x0120` hazard/stop lamp never wipes `0x0101` turn/fog lamps).
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask;
        if m == 0 {
            return;
        }
        if (m & BODY_VALID_DOORS) != 0 {
            self.doors_ajar_mask = delta.doors_ajar_mask & 0x0F;
            if (m & BODY_VALID_LIGHTS_WIPERS) == 0
                && (self.valid_mask & BODY_VALID_LIGHTS_WIPERS) == 0
            {
                self.exterior_lamp_mask = (self.exterior_lamp_mask & !EXT_LAMP_REAR_FOG)
                    | (delta.exterior_lamp_mask & EXT_LAMP_REAR_FOG);
            }
        }
        if (m & BODY_VALID_LIGHTS_WIPERS) != 0 {
            let th_bits = TURN_HAZARD_LEFT | TURN_HAZARD_RIGHT | TURN_HAZARD_ESS;
            self.turn_hazard_mask =
                (self.turn_hazard_mask & !th_bits) | (delta.turn_hazard_mask & th_bits);
            let lamp_bits =
                EXT_LAMP_PARK | EXT_LAMP_HIGH_BEAM | EXT_LAMP_FRONT_FOG | EXT_LAMP_REAR_FOG;
            self.exterior_lamp_mask =
                (self.exterior_lamp_mask & !lamp_bits) | (delta.exterior_lamp_mask & lamp_bits);
            self.headlight_mode = delta.headlight_mode;
            self.rls_headlight_req = delta.rls_headlight_req;
            self.front_wiper_state = delta.front_wiper_state;
            self.rls_wiper_req = delta.rls_wiper_req;
            self.washer_fluid_level = delta.washer_fluid_level;
            self.brake_fluid_level = delta.brake_fluid_level;
        }
        if (m & BODY_VALID_STOP_HAZARD) != 0 {
            self.turn_hazard_mask = (self.turn_hazard_mask & !TURN_HAZARD_HAZARD)
                | (delta.turn_hazard_mask & TURN_HAZARD_HAZARD);
            self.exterior_lamp_mask = (self.exterior_lamp_mask & !EXT_LAMP_STOP)
                | (delta.exterior_lamp_mask & EXT_LAMP_STOP);
        }
        if (m & BODY_VALID_FBCM) != 0 {
            self.exterior_lamp_mask = (self.exterior_lamp_mask & !EXT_LAMP_HEADLIGHT_FAULT)
                | (delta.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT);
            self.rear_wiper_active = delta.rear_wiper_active;
            self.oil_pressure_warn = delta.oil_pressure_warn;
        }
        self.valid_mask |= m;
    }
}

/// Presence flag bits for [`VehicleClockEvent::flags`] (`MZD_VEHICLE_CLOCK_FLAG_*` in `sdk/include/mzd.h`).
pub const VEHICLE_CLOCK_FLAG_HAS_GRT: u8 = 1 << 0;
pub const VEHICLE_CLOCK_FLAG_HAS_IG_TIMER: u8 = 1 << 1;
pub const VEHICLE_CLOCK_FLAG_HAS_POWER_MODE: u8 = 1 << 2;

/// Signal-Not-Available (SNA) wire sentinels for [`VehicleClockEvent`] fields.
pub const VEHICLE_CLOCK_GRT_SNA: u32 = u32::MAX;
pub const VEHICLE_CLOCK_IG_TIMER_SNA: u16 = u16::MAX;
pub const VEHICLE_CLOCK_POWER_MODE_SNA: u8 = u8::MAX;

const VEHICLE_CLOCK_KNOWN_FLAGS: u8 = VEHICLE_CLOCK_FLAG_HAS_GRT
    | VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
    | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE;

/// Normalized Mazda BCM continuous clock and ignition-on runtime snapshot (`EvtVehicleClock`,
/// `0x0025`, fixed 16 B C-ABI `struct mzd_evt_vehicle_clock`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// Signals, not decisions: Layer 1 (`mzdd`) publishes raw BCM monotonic counters (`0x0123 0xC000`
/// `GlobalRealTime` in `0.1 s` deciseconds + `pwMdeExtern_D_Actl`, and `0x0123 0xBF00` `ig_OnTimer`
/// in `1 s` ticks) rate-limited during steady monotonic ticking while emitting immediately on first
/// observation, power-mode transitions, or counter discontinuities. Guests may pair
/// `global_real_time_ds` with [`crate::time_helper::GlobalRealTimeAnchor`] to reconstruct `~0.1 s`
/// UTC offline on cold boot before GNSS or CarPlay connects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VehicleClockEvent {
    /// Monotonic milliseconds (`mzdd` / `state.shm.monotonic_ms` clock domain) when the anchored
    /// `0x0123 0xC000` `GlobalRealTime` (or initial `0xBF00` before `0xC000` arrives) was observed.
    pub observed_mono_ms: u64,
    /// `0x0123 0xC000` BCM `GlobalRealTime` counter in `0.1 s` deciseconds (`u32`, ~13.619-year
    /// period). Valid strictly when `flags & VEHICLE_CLOCK_FLAG_HAS_GRT != 0` and `!= u32::MAX`.
    pub global_real_time_ds: u32,
    /// `0x0123 0xBF00` ignition-on runtime timer in `1 s` ticks (`u16`). Valid strictly when
    /// `flags & VEHICLE_CLOCK_FLAG_HAS_IG_TIMER != 0` and `!= u16::MAX`.
    pub ig_on_timer_s: u16,
    /// Presence bitmask (`VEHICLE_CLOCK_FLAG_*`).
    pub flags: u8,
    /// `0x0123 0xC000 p[6]` `pwMdeExtern_D_Actl` raw BCM power mode (e.g. `6` = IG-ON/engine off,
    /// `7` = engine running). Valid strictly when `flags & VEHICLE_CLOCK_FLAG_HAS_POWER_MODE != 0`
    /// and `!= 0xFF`.
    pub power_mode_raw: u8,
}

impl VehicleClockEvent {
    /// Returns `true` when no known presence flags are set.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        (self.flags & VEHICLE_CLOCK_KNOWN_FLAGS) == 0
    }

    /// Validated `0x0123 0xC000` `GlobalRealTime` in `0.1 s` deciseconds (rejects `u32::MAX` SNA).
    #[inline]
    pub const fn global_real_time_ds(&self) -> Option<u32> {
        if (self.flags & VEHICLE_CLOCK_FLAG_HAS_GRT) != 0
            && self.global_real_time_ds != VEHICLE_CLOCK_GRT_SNA
        {
            Some(self.global_real_time_ds)
        } else {
            None
        }
    }

    /// Validated `0x0123 0xBF00` ignition-on timer in whole seconds (rejects `u16::MAX` SNA).
    #[inline]
    pub const fn ig_on_timer_s(&self) -> Option<u16> {
        if (self.flags & VEHICLE_CLOCK_FLAG_HAS_IG_TIMER) != 0
            && self.ig_on_timer_s != VEHICLE_CLOCK_IG_TIMER_SNA
        {
            Some(self.ig_on_timer_s)
        } else {
            None
        }
    }

    /// Validated `0x0123 0xC000 p[6]` `pwMdeExtern_D_Actl` power-mode byte (rejects `0xFF` SNA).
    #[inline]
    pub const fn power_mode_raw(&self) -> Option<u8> {
        if (self.flags & VEHICLE_CLOCK_FLAG_HAS_POWER_MODE) != 0
            && self.power_mode_raw != VEHICLE_CLOCK_POWER_MODE_SNA
        {
            Some(self.power_mode_raw)
        } else {
            None
        }
    }

    /// Merge a partial vehicle-clock delta (`0xC000` or `0xBF00`), rejecting SNA sentinels.
    ///
    /// Preserves `observed_mono_ms` anchored to the latest valid `global_real_time_ds` once `GRT`
    /// has been observed, so interleaved `0xBF00` (`ig_on_timer_s`) frames never introduce phase
    /// skew into `GlobalRealTimeAnchor` UTC projection.
    pub fn merge_from(&mut self, delta: &Self) {
        let mut updated_grt = false;
        let mut updated_other = false;
        if let Some(grt) = delta.global_real_time_ds() {
            self.global_real_time_ds = grt;
            self.flags |= VEHICLE_CLOCK_FLAG_HAS_GRT;
            updated_grt = true;
        }
        if let Some(ig_s) = delta.ig_on_timer_s() {
            self.ig_on_timer_s = ig_s;
            self.flags |= VEHICLE_CLOCK_FLAG_HAS_IG_TIMER;
            updated_other = true;
        }
        if let Some(pm) = delta.power_mode_raw() {
            self.power_mode_raw = pm;
            self.flags |= VEHICLE_CLOCK_FLAG_HAS_POWER_MODE;
            updated_other = true;
        }
        if updated_grt || (updated_other && (self.flags & VEHICLE_CLOCK_FLAG_HAS_GRT) == 0) {
            self.observed_mono_ms = delta.observed_mono_ms;
        }
    }
}

/// Presence bitmask bits for [`SafetyAdasEvent`] (`MZD_SAFETY_VALID_*` in `sdk/include/mzd.h`).
pub const SAFETY_VALID_RCM: u32 = 1 << 0;
pub const SAFETY_VALID_BSM: u32 = 1 << 1;
pub const SAFETY_VALID_TPMS: u32 = 1 << 2;
pub const SAFETY_VALID_DSC: u32 = 1 << 3;
pub const SAFETY_VALID_SCBS: u32 = 1 << 4;
pub const SAFETY_VALID_SMARTBRAKE: u32 = 1 << 5;
pub const SAFETY_VALID_CCM: u32 = 1 << 6;

/// Occupant/restraint flag bits for [`SafetyAdasEvent::occupant_flags`] (`MZD_OCCUPANT_*`).
///
/// `OCCUPANT_BUCKLE_DRIVER` and `OCCUPANT_BUCKLE_PASSENGER` follow `0x010D p[9..=10]` (`0` =
/// unbuckled, `1` = buckled, matching Mazda's 1-bit D-Bus boolean `FirstRowBuckleDriver` /
/// `FirstRowBucklePsngr`). `OCCUPANT_CRASH_FUEL_CUTOFF` is set strictly when `0x010D p[1] == 0x0A`.
pub const OCCUPANT_BUCKLE_DRIVER: u8 = 1 << 0;
pub const OCCUPANT_BUCKLE_PASSENGER: u8 = 1 << 1;
pub const OCCUPANT_AIRBAG_WARN: u8 = 1 << 2;
pub const OCCUPANT_CRASH_FUEL_CUTOFF: u8 = 1 << 3;
pub const OCCUPANT_DEPLOY_FRONT: u8 = 1 << 4;
pub const OCCUPANT_DEPLOY_REAR: u8 = 1 << 5;

/// BSM / RCTA flag bits for [`SafetyAdasEvent::bsm_rcta_flags`] (`MZD_BSM_RCTA_*`).
pub const BSM_RCTA_BSM_BUZZER: u8 = 1 << 0;
pub const BSM_RCTA_BSM_OFF: u8 = 1 << 1;
pub const BSM_RCTA_LEFT: u8 = 1 << 2;
pub const BSM_RCTA_RIGHT: u8 = 1 << 3;
pub const BSM_RCTA_BUZZER: u8 = 1 << 4;
pub const BSM_RCTA_OFF: u8 = 1 << 5;

/// ABS / DSC / TCS intervention bits for [`SafetyAdasEvent::dsc_active_flags`] (`MZD_DSC_ACTIVE_*`).
pub const DSC_ACTIVE_ABS: u8 = 1 << 0;
pub const DSC_ACTIVE_BRAKE_ASSIST: u8 = 1 << 1;
pub const DSC_ACTIVE_DSC: u8 = 1 << 2;
pub const DSC_ACTIVE_TCS: u8 = 1 << 3;
pub const DSC_ACTIVE_BRAKE_LAMP_REQ: u8 = 1 << 4;

/// ADAS fault/blockage bits for [`SafetyAdasEvent::adas_fault_flags`] (`MZD_ADAS_FAULT_*`).
pub const ADAS_FAULT_SCBS_UNAVAIL: u8 = 1 << 0;
pub const ADAS_FAULT_SCBS_BLOCKED: u8 = 1 << 1;
pub const ADAS_FAULT_CAM_OVERTEMP: u8 = 1 << 2;
pub const ADAS_FAULT_RADAR_BLOCKED: u8 = 1 << 3;
pub const ADAS_FAULT_DRSS_FAIL: u8 = 1 << 4;
pub const ADAS_FAULT_ACC_FAIL: u8 = 1 << 5;
pub const ADAS_FAULT_PCS_FAIL: u8 = 1 << 6;

/// Normalized restraint, BSM/RCTA, indirect ABS TPMS, DSC/ABS, and ADAS status snapshot
/// (`EvtSafetyAndAdas`, `0x001B`, fixed 32 B C-ABI `struct mzd_evt_safety_adas`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// Gen-1 Mazda3 uses indirect ABS wheel-speed TPMS (`0x0120`): only warning lamp, display, and
/// buzzer states exist (no per-wheel PSI sensors).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SafetyAdasEvent {
    pub valid_mask: u32,
    pub occupant_flags: u8,
    pub rcm_ril_req: u8,
    pub ocs_status: u8,
    pub pad_ind: u8,
    pub bsm_warn_left: u8,
    pub bsm_warn_right: u8,
    pub bsm_status: u8,
    pub rcta_status: u8,
    pub bsm_rcta_flags: u8,
    pub tpms_lamp: u8,
    pub tpms_display: u8,
    pub tpms_buzzer: u8,
    pub dsc_active_flags: u8,
    pub abs_lamp: u8,
    pub slip_lamp: u8,
    pub scbs_status: u8,
    pub adas_lamps_acc_ldw_hbc: [u8; 3],
    pub adas_fault_flags: u8,
}

impl SafetyAdasEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.valid_mask == 0
    }

    /// True when indirect ABS TPMS (`0x0120`) reports an active lamp, display warning, or buzzer.
    #[inline]
    pub const fn is_tpms_warning(&self) -> bool {
        (self.valid_mask & SAFETY_VALID_TPMS) != 0
            && (self.tpms_lamp != 0 || self.tpms_display != 0 || self.tpms_buzzer != 0)
    }

    #[inline]
    pub const fn is_bsm_left_alert(&self) -> bool {
        (self.valid_mask & SAFETY_VALID_BSM) != 0 && self.bsm_warn_left != 0
    }

    #[inline]
    pub const fn is_bsm_right_alert(&self) -> bool {
        (self.valid_mask & SAFETY_VALID_BSM) != 0 && self.bsm_warn_right != 0
    }

    #[inline]
    pub const fn is_airbag_warning(&self) -> bool {
        (self.valid_mask & SAFETY_VALID_RCM) != 0
            && ((self.occupant_flags
                & (OCCUPANT_AIRBAG_WARN | OCCUPANT_DEPLOY_FRONT | OCCUPANT_DEPLOY_REAR))
                != 0
                || self.rcm_ril_req != 0)
    }

    /// Driver seatbelt buckle state (`Some(true)` = buckled, `Some(false)` = unbuckled, `None` =
    /// `0x010D` not yet observed).
    #[inline]
    pub const fn driver_seatbelt_buckled(&self) -> Option<bool> {
        if (self.valid_mask & SAFETY_VALID_RCM) != 0 {
            Some((self.occupant_flags & OCCUPANT_BUCKLE_DRIVER) != 0)
        } else {
            None
        }
    }

    /// Front passenger seatbelt buckle state (`Some(true)` = buckled, `Some(false)` = unbuckled,
    /// `None` = `0x010D` not yet observed).
    #[inline]
    pub const fn passenger_seatbelt_buckled(&self) -> Option<bool> {
        if (self.valid_mask & SAFETY_VALID_RCM) != 0 {
            Some((self.occupant_flags & OCCUPANT_BUCKLE_PASSENGER) != 0)
        } else {
            None
        }
    }

    /// Merge all fields covered by `delta.valid_mask` into `self` without clobbering unrelated
    /// source groups (e.g., `0x010C` SCBS faults never overwrite `0x010E` or `0x0151` fault bits).
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask;
        if m == 0 {
            return;
        }
        if (m & SAFETY_VALID_RCM) != 0 {
            self.occupant_flags = delta.occupant_flags;
            self.rcm_ril_req = delta.rcm_ril_req;
            self.ocs_status = delta.ocs_status;
            self.pad_ind = delta.pad_ind;
        }
        if (m & SAFETY_VALID_BSM) != 0 {
            self.bsm_warn_left = delta.bsm_warn_left;
            self.bsm_warn_right = delta.bsm_warn_right;
            self.bsm_status = delta.bsm_status;
            self.rcta_status = delta.rcta_status;
            self.bsm_rcta_flags = delta.bsm_rcta_flags;
        }
        if (m & SAFETY_VALID_TPMS) != 0 {
            self.tpms_lamp = delta.tpms_lamp;
            self.tpms_display = delta.tpms_display;
            self.tpms_buzzer = delta.tpms_buzzer;
        }
        if (m & SAFETY_VALID_DSC) != 0 {
            self.dsc_active_flags = delta.dsc_active_flags;
            self.abs_lamp = delta.abs_lamp;
            self.slip_lamp = delta.slip_lamp;
        }
        if (m & SAFETY_VALID_SCBS) != 0 {
            self.scbs_status = delta.scbs_status;
            let scbs_bits =
                ADAS_FAULT_SCBS_UNAVAIL | ADAS_FAULT_SCBS_BLOCKED | ADAS_FAULT_CAM_OVERTEMP;
            self.adas_fault_flags =
                (self.adas_fault_flags & !scbs_bits) | (delta.adas_fault_flags & scbs_bits);
        }
        if (m & SAFETY_VALID_SMARTBRAKE) != 0 {
            self.adas_lamps_acc_ldw_hbc = delta.adas_lamps_acc_ldw_hbc;
            let sb_bits = ADAS_FAULT_ACC_FAIL | ADAS_FAULT_PCS_FAIL;
            self.adas_fault_flags =
                (self.adas_fault_flags & !sb_bits) | (delta.adas_fault_flags & sb_bits);
        }
        if (m & SAFETY_VALID_CCM) != 0 {
            let ccm_bits = ADAS_FAULT_RADAR_BLOCKED | ADAS_FAULT_DRSS_FAIL;
            self.adas_fault_flags =
                (self.adas_fault_flags & !ccm_bits) | (delta.adas_fault_flags & ccm_bits);
        }
        self.valid_mask |= m;
    }
}

/// Observed GCC/HEC block presence bits for [`VehicleCapabilitiesEvent::observed_blocks_mask`]
/// (`MZD_VEH_CAP_BLK_*` in `sdk/include/mzd.h`).
pub const VEH_CAP_BLK_BF01: u32 = 1 << 0;
pub const VEH_CAP_BLK_BF02: u32 = 1 << 1;
pub const VEH_CAP_BLK_BF03: u32 = 1 << 2;
pub const VEH_CAP_BLK_BF04: u32 = 1 << 3;
pub const VEH_CAP_BLK_BF05: u32 = 1 << 4;
pub const VEH_CAP_BLK_BF06: u32 = 1 << 5;
pub const VEH_CAP_BLK_BF07: u32 = 1 << 6;
pub const VEH_CAP_BLK_BF08: u32 = 1 << 7;
pub const VEH_CAP_BLK_BF09: u32 = 1 << 8;
pub const VEH_CAP_BLK_BF10: u32 = 1 << 9;
pub const VEH_CAP_BLK_BF11_P1: u32 = 1 << 10;
pub const VEH_CAP_BLK_BF11_P2: u32 = 1 << 11;
pub const VEH_CAP_BLK_C103: u32 = 1 << 12;
pub const VEH_CAP_BLK_C104: u32 = 1 << 13;
pub const VEH_CAP_BLK_HEC_0134: u32 = 1 << 14;
pub const VEH_CAP_BLK_WIPER_0101: u32 = 1 << 15;

const VEH_CAP_BLK_KNOWN: u32 = VEH_CAP_BLK_BF01
    | VEH_CAP_BLK_BF02
    | VEH_CAP_BLK_BF03
    | VEH_CAP_BLK_BF04
    | VEH_CAP_BLK_BF05
    | VEH_CAP_BLK_BF06
    | VEH_CAP_BLK_BF07
    | VEH_CAP_BLK_BF08
    | VEH_CAP_BLK_BF09
    | VEH_CAP_BLK_BF10
    | VEH_CAP_BLK_BF11_P1
    | VEH_CAP_BLK_BF11_P2
    | VEH_CAP_BLK_C103
    | VEH_CAP_BLK_C104
    | VEH_CAP_BLK_HEC_0134
    | VEH_CAP_BLK_WIPER_0101;

/// As-built feature capability bits for [`VehicleCapabilitiesEvent::feature_flags`]
/// (`MZD_VEH_CAP_FEAT_*` in `sdk/include/mzd.h`).
pub const VEH_CAP_FEAT_BOSE: u32 = 1 << 0;
pub const VEH_CAP_FEAT_BSM: u32 = 1 << 1;
pub const VEH_CAP_FEAT_IELOOP: u32 = 1 << 2;
pub const VEH_CAP_FEAT_BISG: u32 = 1 << 3;
pub const VEH_CAP_FEAT_HUD_ACTIVE: u32 = 1 << 4;
pub const VEH_CAP_FEAT_DRIVER_ID_UI: u32 = 1 << 5;
pub const VEH_CAP_FEAT_PSM: u32 = 1 << 6;
pub const VEH_CAP_FEAT_MRCC_PCS: u32 = 1 << 7;
pub const VEH_CAP_FEAT_FSC_LKA: u32 = 1 << 8;
pub const VEH_CAP_FEAT_AUTO_LIGHT_OFF: u32 = 1 << 9;
pub const VEH_CAP_FEAT_CARPLAY_OEM: u32 = 1 << 10;
pub const VEH_CAP_FEAT_AA_OEM: u32 = 1 << 11;
pub const VEH_CAP_FEAT_TOP_VIEW: u32 = 1 << 12;
pub const VEH_CAP_FEAT_REAR_WIDE_VIEW: u32 = 1 << 13;
pub const VEH_CAP_FEAT_LHD: u32 = 1 << 14;

/// Normalized Mazda Gen-1 as-built and trim capability snapshot
/// (`EvtVehicleCapabilities`, `0x0018`, fixed 32 B C-ABI `struct mzd_evt_vehicle_capabilities`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// Every bit in [`Self::observed_blocks_mask`] (`VEH_CAP_BLK_*`) records which GCC (`0x0123`),
/// HEC (`0x0134`), or wiper (`0x0101`) capability blocks have actually been observed on the bus,
/// so Guests can cleanly distinguish an unobserved option from an explicitly unequipped option.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VehicleCapabilitiesEvent {
    pub observed_blocks_mask: u32,
    pub feature_flags: u32,
    pub vehicle_type: u16,
    pub tire_circumference_mm: u16,
    pub brand: u8,
    pub body_style: u8,
    pub fuel_capability: u8,
    pub gearbox_type: u8,
    pub amp_type: u8,
    pub bsm_type: u8,
    pub regen_type: u8,
    pub pcs_mrcc_type: u8,
    pub psm_type: u8,
    pub hud_type: u8,
    pub destination_region: u8,
    pub drive_type: u8,
}

impl VehicleCapabilitiesEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        (self.observed_blocks_mask & VEH_CAP_BLK_KNOWN) == 0
    }

    #[inline]
    pub const fn has_block(&self, block_bit: u32) -> bool {
        (self.observed_blocks_mask & block_bit) != 0
    }

    #[inline]
    pub const fn has_feature(&self, feat_bit: u32) -> bool {
        (self.feature_flags & feat_bit) != 0
    }

    /// Bose external amplifier presence (`0x0123 BF10 p[7] == 2`), `None` if `BF10` unobserved.
    #[inline]
    pub const fn has_bose_amp(&self) -> Option<bool> {
        if self.has_block(VEH_CAP_BLK_BF10) {
            Some(self.has_feature(VEH_CAP_FEAT_BOSE))
        } else {
            None
        }
    }

    /// Blind-Spot Monitoring presence (`0x0123 BF07 p[6]`), `None` if `BF07` unobserved.
    #[inline]
    pub const fn has_bsm(&self) -> Option<bool> {
        if self.has_block(VEH_CAP_BLK_BF07) {
            Some(self.has_feature(VEH_CAP_FEAT_BSM))
        } else {
            None
        }
    }

    /// i-ELOOP capacitor regen presence (`0x0123 BF10 p[2] == 2`), `None` if `BF10` unobserved.
    #[inline]
    pub const fn has_ieloop(&self) -> Option<bool> {
        if self.has_block(VEH_CAP_BLK_BF10) {
            Some(self.has_feature(VEH_CAP_FEAT_IELOOP))
        } else {
            None
        }
    }

    /// Active Driving Display (HUD) active state (`0x0134 p[10]`), `None` if `0x0134` unobserved.
    #[inline]
    pub const fn has_hud_active(&self) -> Option<bool> {
        if self.has_block(VEH_CAP_BLK_HEC_0134) {
            Some(self.has_feature(VEH_CAP_FEAT_HUD_ACTIVE))
        } else {
            None
        }
    }

    /// Parking Sensor Module (PSM) presence (`0x0123 BF04 p[7]`), `None` if `BF04` unobserved.
    #[inline]
    pub const fn has_psm(&self) -> Option<bool> {
        if self.has_block(VEH_CAP_BLK_BF04) {
            Some(self.has_feature(VEH_CAP_FEAT_PSM))
        } else {
            None
        }
    }

    /// Left-hand-drive steering location (`0x0123 C103 p[8] == 0x01`), `None` if `C103` unobserved.
    #[inline]
    pub const fn is_lhd(&self) -> Option<bool> {
        if self.has_block(VEH_CAP_BLK_C103) {
            Some(self.has_feature(VEH_CAP_FEAT_LHD))
        } else {
            None
        }
    }

    /// Factory tire circumference in millimeters (`0x0123 C104`, rejecting `0` and `0xFFFF` SNA).
    #[inline]
    pub const fn tire_circumference_mm(&self) -> Option<u16> {
        if self.has_block(VEH_CAP_BLK_C104)
            && self.tire_circumference_mm != 0
            && self.tire_circumference_mm != u16::MAX
        {
            Some(self.tire_circumference_mm)
        } else {
            None
        }
    }

    /// Merge all fields and feature bits owned by blocks present in `delta.observed_blocks_mask`
    /// into `self` without clobbering unrelated blocks or feature bits.
    ///
    /// Unknown upper bits outside `VEH_CAP_BLK_BF01..=VEH_CAP_BLK_WIPER_0101` are ignored, and
    /// `0xBF01` always takes precedence over `0xBF11` Page 1 for `destination_region`.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.observed_blocks_mask & VEH_CAP_BLK_KNOWN;
        if m == 0 {
            return;
        }
        let mut accepted = 0u32;

        if (m & VEH_CAP_BLK_BF01) != 0 {
            self.destination_region = delta.destination_region;
            self.drive_type = delta.drive_type;
            accepted |= VEH_CAP_BLK_BF01;
        }
        if (m & VEH_CAP_BLK_BF02) != 0 {
            accepted |= VEH_CAP_BLK_BF02;
        }
        if (m & VEH_CAP_BLK_BF03) != 0 {
            accepted |= VEH_CAP_BLK_BF03;
        }
        if (m & VEH_CAP_BLK_BF04) != 0 {
            self.psm_type = delta.psm_type;
            let bits = VEH_CAP_FEAT_PSM;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_BF04;
        }
        if (m & VEH_CAP_BLK_BF05) != 0 {
            self.pcs_mrcc_type = delta.pcs_mrcc_type;
            let bits = VEH_CAP_FEAT_MRCC_PCS;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_BF05;
        }
        if (m & VEH_CAP_BLK_BF06) != 0 {
            let bits = VEH_CAP_FEAT_FSC_LKA;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_BF06;
        }
        if (m & VEH_CAP_BLK_BF07) != 0 {
            self.bsm_type = delta.bsm_type;
            let bits = VEH_CAP_FEAT_BSM;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_BF07;
        }
        if (m & VEH_CAP_BLK_BF08) != 0 {
            accepted |= VEH_CAP_BLK_BF08;
        }
        if (m & VEH_CAP_BLK_BF09) != 0 {
            accepted |= VEH_CAP_BLK_BF09;
        }
        if (m & VEH_CAP_BLK_BF10) != 0 {
            self.amp_type = delta.amp_type;
            self.regen_type = delta.regen_type;
            let bits = VEH_CAP_FEAT_BOSE | VEH_CAP_FEAT_IELOOP | VEH_CAP_FEAT_BISG;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_BF10;
        }
        if (m & VEH_CAP_BLK_BF11_P1) != 0 {
            let bits = VEH_CAP_FEAT_DRIVER_ID_UI
                | VEH_CAP_FEAT_CARPLAY_OEM
                | VEH_CAP_FEAT_TOP_VIEW
                | VEH_CAP_FEAT_REAR_WIDE_VIEW;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            if (self.observed_blocks_mask & VEH_CAP_BLK_BF01) == 0 && (m & VEH_CAP_BLK_BF01) == 0 {
                self.destination_region = delta.destination_region;
            }
            accepted |= VEH_CAP_BLK_BF11_P1;
        }
        if (m & VEH_CAP_BLK_BF11_P2) != 0 {
            let bits = VEH_CAP_FEAT_AA_OEM;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_BF11_P2;
        }
        if (m & VEH_CAP_BLK_C103) != 0 {
            self.brand = delta.brand;
            self.vehicle_type = delta.vehicle_type;
            self.fuel_capability = delta.fuel_capability;
            self.body_style = delta.body_style;
            self.gearbox_type = delta.gearbox_type;
            let bits = VEH_CAP_FEAT_LHD;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_C103;
        }
        if (m & VEH_CAP_BLK_C104) != 0
            && delta.tire_circumference_mm != 0
            && delta.tire_circumference_mm != u16::MAX
        {
            self.tire_circumference_mm = delta.tire_circumference_mm;
            accepted |= VEH_CAP_BLK_C104;
        }
        if (m & VEH_CAP_BLK_HEC_0134) != 0 {
            self.hud_type = delta.hud_type;
            let bits = VEH_CAP_FEAT_HUD_ACTIVE;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_HEC_0134;
        }
        if (m & VEH_CAP_BLK_WIPER_0101) != 0 {
            let bits = VEH_CAP_FEAT_AUTO_LIGHT_OFF;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_WIPER_0101;
        }

        self.observed_blocks_mask |= accepted;
    }
}

/// Source presence bits for [`ParkingSensorsEvent::valid_mask`] (`MZD_PARKING_VALID_*`).
pub const PARKING_VALID_SONAR_0114: u8 = 1 << 0;
pub const PARKING_VALID_VIEW_0102: u8 = 1 << 1;
const PARKING_VALID_KNOWN: u8 = PARKING_VALID_SONAR_0114 | PARKING_VALID_VIEW_0102;

/// Status flag bits for [`ParkingSensorsEvent::status_flags`] (`MZD_PARKING_STATUS_*`).
pub const PARKING_STATUS_ACTIVE: u8 = 1 << 0;
pub const PARKING_STATUS_ERROR: u8 = 1 << 1;
pub const PARKING_STATUS_DISP_REQ: u8 = 1 << 2;

/// Normalized 6-zone ultrasonic parking sensor & camera-view status snapshot
/// (`EvtParkingSensors`, `0x001C`, fixed 16 B C-ABI `struct mzd_evt_parking_sensors`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// `zones` is normalized to `[front_l, front_c, front_r, rear_l, rear_c, rear_r]` (`0..=7`),
/// translating Mazda's `0x0114` wire byte order (`p[5], p[3], p[4], p[8], p[6], p[7]`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParkingSensorsEvent {
    pub valid_mask: u8,
    pub status_flags: u8,
    pub sys_variation: u8,
    pub zones: [u8; 6],
    pub camera_view_status: u8,
    pub view_system_status: u8,
}

impl ParkingSensorsEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        (self.valid_mask & PARKING_VALID_KNOWN) == 0
    }

    #[inline]
    pub const fn has_sonar(&self) -> bool {
        (self.valid_mask & PARKING_VALID_SONAR_0114) != 0
    }

    #[inline]
    pub const fn has_view(&self) -> bool {
        (self.valid_mask & PARKING_VALID_VIEW_0102) != 0
    }

    #[inline]
    pub const fn is_active(&self) -> bool {
        self.has_sonar() && (self.status_flags & PARKING_STATUS_ACTIVE) != 0
    }

    #[inline]
    pub const fn is_error(&self) -> bool {
        self.has_sonar() && (self.status_flags & PARKING_STATUS_ERROR) != 0
    }

    #[inline]
    pub const fn is_display_requested(&self) -> bool {
        self.has_sonar() && (self.status_flags & PARKING_STATUS_DISP_REQ) != 0
    }

    /// Front three sonar zones `[front_l, front_c, front_r]` (`0..=7`), `None` if `0x0114` unseen.
    #[inline]
    pub const fn front_zones(&self) -> Option<[u8; 3]> {
        if self.has_sonar() {
            Some([self.zones[0], self.zones[1], self.zones[2]])
        } else {
            None
        }
    }

    /// Rear three sonar zones `[rear_l, rear_c, rear_r]` (`0..=7`), `None` if `0x0114` unseen.
    #[inline]
    pub const fn rear_zones(&self) -> Option<[u8; 3]> {
        if self.has_sonar() {
            Some([self.zones[3], self.zones[4], self.zones[5]])
        } else {
            None
        }
    }

    /// True when `0x0114` is valid and at least one sonar zone reports a non-zero proximity level.
    #[inline]
    pub const fn any_zone_active(&self) -> bool {
        self.has_sonar()
            && (self.zones[0] != 0
                || self.zones[1] != 0
                || self.zones[2] != 0
                || self.zones[3] != 0
                || self.zones[4] != 0
                || self.zones[5] != 0)
    }

    /// Merge all source groups covered by `delta.valid_mask` into `self` without clobbering the
    /// sibling source (`0x0114` sonar vs `0x0102` camera view).
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask & PARKING_VALID_KNOWN;
        if m == 0 {
            return;
        }
        if (m & PARKING_VALID_SONAR_0114) != 0 {
            self.status_flags = delta.status_flags;
            self.sys_variation = delta.sys_variation;
            self.zones = delta.zones;
        }
        if (m & PARKING_VALID_VIEW_0102) != 0 {
            self.camera_view_status = delta.camera_view_status;
            self.view_system_status = delta.view_system_status;
        }
        self.valid_mask |= m;
    }
}

/// Sensor presence bits for [`VehicleDynamicsEvent::valid_mask`] (`MZD_DYNAMICS_VALID_*`).
pub const DYNAMICS_VALID_YAW: u32 = 1 << 0;
pub const DYNAMICS_VALID_LONG_ACCEL: u32 = 1 << 1;
pub const DYNAMICS_VALID_BRAKE_PRESSURE: u32 = 1 << 2;
pub const DYNAMICS_VALID_LAT_ACCEL: u32 = 1 << 3;
const DYNAMICS_VALID_KNOWN: u32 = DYNAMICS_VALID_YAW
    | DYNAMICS_VALID_LONG_ACCEL
    | DYNAMICS_VALID_BRAKE_PRESSURE
    | DYNAMICS_VALID_LAT_ACCEL;

/// Sentinel value (`i16::MIN == -32768`) used in calibrated [`VehicleDynamicsEvent`] fields
/// whenever the corresponding sensor is unobserved or SNA (`MZD_DYNAMICS_INVALID_I16`).
pub const DYNAMICS_INVALID_I16: i16 = i16::MIN;

/// Pure-integer round-half-away-from-zero division (`den > 0`), matching `f64::round()` verbatim.
#[inline]
const fn round_div_i64_half_away(num: i64, den: i64) -> i64 {
    if num >= 0 {
        (num + den / 2) / den
    } else {
        (num - den / 2) / den
    }
}

/// Factory-calibrated yaw rate in `0.1 deg/s` (`+CCW / Left`) from `0x0116`:
/// `round((sum / cnt - 2047.0) * 10.0 / 26.5)`.
///
/// Rejects `sample_count == 0` and SNA average `>= 4094` (`sum >= 4094 * cnt`).
#[inline]
pub const fn calibrate_yaw_rate_deg_s_x10(sum_raw: u16, sample_count: u8) -> Option<i16> {
    if sample_count == 0 {
        return None;
    }
    let cnt = sample_count as u32;
    if (sum_raw as u32) >= 4094 * cnt {
        return None;
    }
    let cnt_i = sample_count as i64;
    let num = (sum_raw as i64 - 2047 * cnt_i) * 20;
    let den = 53 * cnt_i;
    Some(round_div_i64_half_away(num, den) as i16)
}

/// Factory-calibrated longitudinal or lateral acceleration in `0.01 m/s^2` (`cm/s^2`) from
/// `0x0116` (`+Forward`) or `0x0169 0xD902` (`+Left`): `(raw as i32 - 4000)`.
///
/// Requires `qf == 3` and 13-bit range `raw <= 8191`.
#[inline]
pub const fn calibrate_accel_cm_s2(raw: u16, qf: u8) -> Option<i16> {
    if qf != 3 || raw > 8191 {
        return None;
    }
    Some((raw as i32 - 4000) as i16)
}

/// Factory-calibrated hydraulic brake line pressure in `kPa` from `0x0116`:
/// `round(raw * 32.768 - 5000.0)` (`0.032768 MPa/LSB - 5.0 MPa`, resting baseline `152 ≈ -19 kPa`).
///
/// Requires `qf == 3` and valid sensor range `raw <= 762`.
#[inline]
pub const fn calibrate_brake_pressure_kpa(raw: u16, qf: u8) -> Option<i16> {
    if qf != 3 || raw > 762 {
        return None;
    }
    let num = (raw as i64) * 32_768 - 5_000_000;
    Some(round_div_i64_half_away(num, 1_000) as i16)
}

/// Normalized factory-calibrated vehicle IMU & hydraulic brake pressure snapshot
/// (`EvtVehicleDynamics`, `0x001D`, fixed 24 B C-ABI `struct mzd_evt_vehicle_dynamics`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set, rate-limited to `<= 20 Hz` (`>= 50 ms` cadence) in
/// `mzdd-core`.
///
/// Exposes BOTH raw CAN counts/QF AND factory-calibrated fixed-point derived values (`i16::MIN`
/// when unobserved or SNA).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VehicleDynamicsEvent {
    pub valid_mask: u32,
    pub yaw_rate_sum_raw: u16,
    pub long_accel_raw: u16,
    pub brake_pressure_raw: u16,
    pub lat_accel_raw: u16,
    pub yaw_rate_deg_s_x10: i16,
    pub lat_accel_cm_s2: i16,
    pub long_accel_cm_s2: i16,
    pub brake_pressure_kpa: i16,
    pub yaw_sample_count: u8,
    pub long_accel_qf: u8,
    pub brake_pressure_qf: u8,
    pub lat_accel_qf: u8,
}

impl Default for VehicleDynamicsEvent {
    fn default() -> Self {
        Self {
            valid_mask: 0,
            yaw_rate_sum_raw: 0,
            long_accel_raw: 0,
            brake_pressure_raw: 0,
            lat_accel_raw: 0,
            yaw_rate_deg_s_x10: DYNAMICS_INVALID_I16,
            lat_accel_cm_s2: DYNAMICS_INVALID_I16,
            long_accel_cm_s2: DYNAMICS_INVALID_I16,
            brake_pressure_kpa: DYNAMICS_INVALID_I16,
            yaw_sample_count: 0,
            long_accel_qf: 0,
            brake_pressure_qf: 0,
            lat_accel_qf: 0,
        }
    }
}

impl VehicleDynamicsEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        (self.valid_mask & DYNAMICS_VALID_KNOWN) == 0
    }

    #[inline]
    pub const fn yaw_rate_deg_s_x10(&self) -> Option<i16> {
        if (self.valid_mask & DYNAMICS_VALID_YAW) != 0
            && self.yaw_rate_deg_s_x10 != DYNAMICS_INVALID_I16
        {
            Some(self.yaw_rate_deg_s_x10)
        } else {
            None
        }
    }

    #[inline]
    pub const fn lat_accel_cm_s2(&self) -> Option<i16> {
        if (self.valid_mask & DYNAMICS_VALID_LAT_ACCEL) != 0
            && self.lat_accel_cm_s2 != DYNAMICS_INVALID_I16
        {
            Some(self.lat_accel_cm_s2)
        } else {
            None
        }
    }

    #[inline]
    pub const fn long_accel_cm_s2(&self) -> Option<i16> {
        if (self.valid_mask & DYNAMICS_VALID_LONG_ACCEL) != 0
            && self.long_accel_cm_s2 != DYNAMICS_INVALID_I16
        {
            Some(self.long_accel_cm_s2)
        } else {
            None
        }
    }

    #[inline]
    pub const fn brake_pressure_kpa(&self) -> Option<i16> {
        if (self.valid_mask & DYNAMICS_VALID_BRAKE_PRESSURE) != 0
            && self.brake_pressure_kpa != DYNAMICS_INVALID_I16
        {
            Some(self.brake_pressure_kpa)
        } else {
            None
        }
    }

    /// True if at least one valid calibrated sensor field is populated.
    #[inline]
    pub const fn has_any_valid_sensor(&self) -> bool {
        self.yaw_rate_deg_s_x10().is_some()
            || self.lat_accel_cm_s2().is_some()
            || self.long_accel_cm_s2().is_some()
            || self.brake_pressure_kpa().is_some()
    }

    /// Merge all valid sensors present in `delta.valid_mask` into `self` without clobbering
    /// unrelated sensors. Sensors carrying [`DYNAMICS_INVALID_I16`] are rejected fail-closed.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask & DYNAMICS_VALID_KNOWN;
        if m == 0 {
            return;
        }
        if (m & DYNAMICS_VALID_YAW) != 0 && delta.yaw_rate_deg_s_x10 != DYNAMICS_INVALID_I16 {
            self.yaw_rate_sum_raw = delta.yaw_rate_sum_raw;
            self.yaw_sample_count = delta.yaw_sample_count;
            self.yaw_rate_deg_s_x10 = delta.yaw_rate_deg_s_x10;
            self.valid_mask |= DYNAMICS_VALID_YAW;
        }
        if (m & DYNAMICS_VALID_LONG_ACCEL) != 0 && delta.long_accel_cm_s2 != DYNAMICS_INVALID_I16 {
            self.long_accel_raw = delta.long_accel_raw;
            self.long_accel_qf = delta.long_accel_qf;
            self.long_accel_cm_s2 = delta.long_accel_cm_s2;
            self.valid_mask |= DYNAMICS_VALID_LONG_ACCEL;
        }
        if (m & DYNAMICS_VALID_BRAKE_PRESSURE) != 0
            && delta.brake_pressure_kpa != DYNAMICS_INVALID_I16
        {
            self.brake_pressure_raw = delta.brake_pressure_raw;
            self.brake_pressure_qf = delta.brake_pressure_qf;
            self.brake_pressure_kpa = delta.brake_pressure_kpa;
            self.valid_mask |= DYNAMICS_VALID_BRAKE_PRESSURE;
        }
        if (m & DYNAMICS_VALID_LAT_ACCEL) != 0 && delta.lat_accel_cm_s2 != DYNAMICS_INVALID_I16 {
            self.lat_accel_raw = delta.lat_accel_raw;
            self.lat_accel_qf = delta.lat_accel_qf;
            self.lat_accel_cm_s2 = delta.lat_accel_cm_s2;
            self.valid_mask |= DYNAMICS_VALID_LAT_ACCEL;
        }
    }

    /// Apply a live hardware frame update for all sensors owned by `source_mask` (`0x0116` owns
    /// yaw + long_accel + brake_pressure; `0x0169` owns lat_accel).
    ///
    /// Unlike [`Self::merge_from`], if a sensor inside `source_mask` drops to SNA (`qf != 3` or
    /// invalid range), its `valid_mask` bit is cleared and its calibrated field resets to
    /// [`DYNAMICS_INVALID_I16`] while keeping sensors from other source frames intact.
    pub fn apply_source_group(&mut self, delta: &Self, source_mask: u32) {
        let sm = source_mask & DYNAMICS_VALID_KNOWN;
        if sm == 0 {
            return;
        }
        if (sm & DYNAMICS_VALID_YAW) != 0 {
            self.yaw_rate_sum_raw = delta.yaw_rate_sum_raw;
            self.yaw_sample_count = delta.yaw_sample_count;
            if (delta.valid_mask & DYNAMICS_VALID_YAW) != 0
                && delta.yaw_rate_deg_s_x10 != DYNAMICS_INVALID_I16
            {
                self.yaw_rate_deg_s_x10 = delta.yaw_rate_deg_s_x10;
                self.valid_mask |= DYNAMICS_VALID_YAW;
            } else {
                self.yaw_rate_deg_s_x10 = DYNAMICS_INVALID_I16;
                self.valid_mask &= !DYNAMICS_VALID_YAW;
            }
        }
        if (sm & DYNAMICS_VALID_LONG_ACCEL) != 0 {
            self.long_accel_raw = delta.long_accel_raw;
            self.long_accel_qf = delta.long_accel_qf;
            if (delta.valid_mask & DYNAMICS_VALID_LONG_ACCEL) != 0
                && delta.long_accel_cm_s2 != DYNAMICS_INVALID_I16
            {
                self.long_accel_cm_s2 = delta.long_accel_cm_s2;
                self.valid_mask |= DYNAMICS_VALID_LONG_ACCEL;
            } else {
                self.long_accel_cm_s2 = DYNAMICS_INVALID_I16;
                self.valid_mask &= !DYNAMICS_VALID_LONG_ACCEL;
            }
        }
        if (sm & DYNAMICS_VALID_BRAKE_PRESSURE) != 0 {
            self.brake_pressure_raw = delta.brake_pressure_raw;
            self.brake_pressure_qf = delta.brake_pressure_qf;
            if (delta.valid_mask & DYNAMICS_VALID_BRAKE_PRESSURE) != 0
                && delta.brake_pressure_kpa != DYNAMICS_INVALID_I16
            {
                self.brake_pressure_kpa = delta.brake_pressure_kpa;
                self.valid_mask |= DYNAMICS_VALID_BRAKE_PRESSURE;
            } else {
                self.brake_pressure_kpa = DYNAMICS_INVALID_I16;
                self.valid_mask &= !DYNAMICS_VALID_BRAKE_PRESSURE;
            }
        }
        if (sm & DYNAMICS_VALID_LAT_ACCEL) != 0 {
            self.lat_accel_raw = delta.lat_accel_raw;
            self.lat_accel_qf = delta.lat_accel_qf;
            if (delta.valid_mask & DYNAMICS_VALID_LAT_ACCEL) != 0
                && delta.lat_accel_cm_s2 != DYNAMICS_INVALID_I16
            {
                self.lat_accel_cm_s2 = delta.lat_accel_cm_s2;
                self.valid_mask |= DYNAMICS_VALID_LAT_ACCEL;
            } else {
                self.lat_accel_cm_s2 = DYNAMICS_INVALID_I16;
                self.valid_mask &= !DYNAMICS_VALID_LAT_ACCEL;
            }
        }
    }
}

/// Presence bitmask bits for [`HudStatusEvent::valid_mask`] (`MZD_HUD_VALID_*` in `sdk/include/mzd.h`).
pub const HUD_VALID_EQUIPPED: u32 = 1 << 0;
pub const HUD_VALID_ACTIVE: u32 = 1 << 1;
pub const HUD_VALID_TYPE: u32 = 1 << 2;
pub const HUD_VALID_TSR: u32 = 1 << 3;
pub const HUD_VALID_OWNER: u32 = 1 << 4;

const HUD_VALID_KNOWN: u32 =
    HUD_VALID_EQUIPPED | HUD_VALID_ACTIVE | HUD_VALID_TYPE | HUD_VALID_TSR | HUD_VALID_OWNER;

/// Normalized Active Driving Display (HUD) hardware type values for [`HudStatusEvent::hud_type`]
/// (`MZD_HUD_TYPE_*` in `sdk/include/mzd.h`).
pub const HUD_TYPE_NONE: u8 = 0;
pub const HUD_TYPE_MONO_COMBINER: u8 = 1;
pub const HUD_TYPE_COLOR_COMBINER: u8 = 2;
pub const HUD_TYPE_J78_WINDSHIELD: u8 = 3;

/// Sentinel value for [`HudStatusEvent::owner`] when no guidance source holds HUD ownership.
pub const HUD_OWNER_NONE: u8 = 0xFF;

/// Normalized Active Driving Display (ADD HUD) equipment, hardware type, Traffic Sign Recognition
/// (TSR), and Layer-1 guidance owner snapshot (`EvtHudStatus`, `0x0020`, fixed 12 B C-ABI
/// `struct mzd_evt_hud_status`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// - `HUD_VALID_EQUIPPED`: `0x0124 p[9]` (`HUD_Equip_B_Status`, `0`/`1`).
/// - `HUD_VALID_ACTIVE`: `0x0134 p[10]` (`HUD_ACTIVE_B`, `0`/`1`).
/// - `HUD_VALID_TYPE`: mapped cleanly from `0x0134 p[11]` (`MULTIDISPLD_HUD_TYPE`: `0` ->
///   [`HUD_TYPE_MONO_COMBINER`], `1` -> [`HUD_TYPE_COLOR_COMBINER`], `2` ->
///   [`HUD_TYPE_J78_WINDSHIELD`]) or [`HUD_TYPE_NONE`] when unequipped.
/// - `HUD_VALID_TSR`: `0x014F p[1]` (`TSR_Feature_Mode`) & `p[2]` (`TSR_Feature_Status`).
/// - `HUD_VALID_OWNER`: current Layer-1 guidance owner ([`HudGuidanceSource`] `0..=2` or
///   [`HUD_OWNER_NONE`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudStatusEvent {
    pub valid_mask: u32,
    pub equipped: u8,
    pub active: u8,
    pub hud_type: u8,
    pub owner: u8,
    pub tsr_status: u8,
    pub tsr_mode: u8,
}

impl Default for HudStatusEvent {
    fn default() -> Self {
        Self {
            valid_mask: 0,
            equipped: 0,
            active: 0,
            hud_type: HUD_TYPE_NONE,
            owner: HUD_OWNER_NONE,
            tsr_status: 0,
            tsr_mode: 0,
        }
    }
}

impl HudStatusEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        (self.valid_mask & HUD_VALID_KNOWN) == 0
    }

    #[inline]
    pub const fn has_valid(&self, bit: u32) -> bool {
        (self.valid_mask & bit) != 0
    }

    /// Map a raw `0x0134 p[11]` `MULTIDISPLD_HUD_TYPE` wire byte (`0..=2`) to [`HUD_TYPE_MONO_COMBINER`]..=[`HUD_TYPE_J78_WINDSHIELD`], failing closed on SNA or unknown values.
    #[inline]
    pub const fn map_wire_hud_type(raw: u8) -> Option<u8> {
        match raw {
            0 => Some(HUD_TYPE_MONO_COMBINER),
            1 => Some(HUD_TYPE_COLOR_COMBINER),
            2 => Some(HUD_TYPE_J78_WINDSHIELD),
            _ => None,
        }
    }

    #[inline]
    pub const fn is_equipped(&self) -> Option<bool> {
        if self.has_valid(HUD_VALID_EQUIPPED) {
            Some(self.equipped != 0)
        } else {
            None
        }
    }

    #[inline]
    pub const fn is_active(&self) -> Option<bool> {
        if self.has_valid(HUD_VALID_ACTIVE) {
            Some(self.active != 0)
        } else {
            None
        }
    }

    /// Validated normalized HUD hardware type (`HUD_TYPE_NONE..=HUD_TYPE_J78_WINDSHIELD`).
    #[inline]
    pub const fn hud_type(&self) -> Option<u8> {
        if self.has_valid(HUD_VALID_TYPE) && self.hud_type <= HUD_TYPE_J78_WINDSHIELD {
            Some(self.hud_type)
        } else {
            None
        }
    }

    /// Current Layer-1 arbitrated guidance owner (`None` when unowned or unobserved).
    #[inline]
    pub fn guidance_owner(&self) -> Option<HudGuidanceSource> {
        if self.has_valid(HUD_VALID_OWNER) {
            HudGuidanceSource::try_from(self.owner).ok()
        } else {
            None
        }
    }

    /// Validated Traffic Sign Recognition `(tsr_mode, tsr_status)` pair from `0x014F`, rejecting `0xFF` SNA.
    #[inline]
    pub const fn tsr(&self) -> Option<(u8, u8)> {
        if self.has_valid(HUD_VALID_TSR) && self.tsr_mode != 0xFF && self.tsr_status != 0xFF {
            Some((self.tsr_mode, self.tsr_status))
        } else {
            None
        }
    }

    /// Merge all fields covered by `delta.valid_mask` into `self` without clobbering unrelated
    /// fields, rejecting unknown upper mask bits and out-of-range/SNA field values fail-closed.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask & HUD_VALID_KNOWN;
        if m == 0 {
            return;
        }
        let mut accepted = 0u32;
        if (m & HUD_VALID_EQUIPPED) != 0 {
            self.equipped = u8::from(delta.equipped != 0);
            accepted |= HUD_VALID_EQUIPPED;
        }
        if (m & HUD_VALID_ACTIVE) != 0 {
            self.active = u8::from(delta.active != 0);
            accepted |= HUD_VALID_ACTIVE;
        }
        if (m & HUD_VALID_TYPE) != 0 && delta.hud_type <= HUD_TYPE_J78_WINDSHIELD {
            self.hud_type = delta.hud_type;
            accepted |= HUD_VALID_TYPE;
        }
        if (m & HUD_VALID_TSR) != 0 && delta.tsr_mode != 0xFF && delta.tsr_status != 0xFF {
            self.tsr_mode = delta.tsr_mode;
            self.tsr_status = delta.tsr_status;
            accepted |= HUD_VALID_TSR;
        }
        if (m & HUD_VALID_OWNER) != 0
            && (delta.owner == HUD_OWNER_NONE || HudGuidanceSource::try_from(delta.owner).is_ok())
        {
            self.owner = delta.owner;
            accepted |= HUD_VALID_OWNER;
        }
        self.valid_mask |= accepted;
    }
}

/// Source frame freshness bits for [`VehicleWarningsEvent::valid_mask`] (`MZD_WARN_SRC_*`).
pub const WARN_SRC_0157: u32 = 1 << 0;
pub const WARN_SRC_0106: u32 = 1 << 1;
pub const WARN_SRC_0143: u32 = 1 << 2;
pub const WARN_SRC_0102: u32 = 1 << 3;
pub const WARN_SRC_0158: u32 = 1 << 4;

const WARN_SRC_KNOWN: u32 =
    WARN_SRC_0157 | WARN_SRC_0106 | WARN_SRC_0143 | WARN_SRC_0102 | WARN_SRC_0158;

/// Verified read-only telltale bits for [`VehicleWarningsEvent::warning_bits_lo`] (`MZD_WARN_*`).
pub const WARN_MIL: u64 = 1 << 0;
pub const WARN_GLOWPLUG: u64 = 1 << 1;
pub const WARN_BATTERY_CHARGING: u64 = 1 << 2;
pub const WARN_FUEL_CAP_OFF: u64 = 1 << 3;
pub const WARN_OIL_PRESSURE: u64 = 1 << 4;
pub const WARN_FUEL_FILTER: u64 = 1 << 5;
pub const WARN_OIL_DETERIORATE: u64 = 1 << 6;
pub const WARN_DPF: u64 = 1 << 7;
pub const WARN_SEDIMENT: u64 = 1 << 8;
pub const WARN_OIL_LEVEL: u64 = 1 << 9;
pub const WARN_ETC: u64 = 1 << 10;
pub const WARN_AFTER_RUN_COOL: u64 = 1 << 11;
pub const WARN_GLOBAL_CONFIG: u64 = 1 << 12;
pub const WARN_OIL_PSOL: u64 = 1 << 13;
pub const WARN_BRAKE_SW_FAIL: u64 = 1 << 14;
pub const WARN_BMS: u64 = 1 << 15;
pub const WARN_REGEN_BRK_FAIL: u64 = 1 << 16;
pub const WARN_COOLANT_TEMP_HIGH: u64 = 1 << 17;
pub const WARN_FREEZE_ICE: u64 = 1 << 18;
pub const WARN_LOW_FUEL: u64 = 1 << 19;
pub const WARN_TPMS: u64 = 1 << 20;
pub const WARN_AWD_4X4: u64 = 1 << 21;
pub const WARN_EPB_RED: u64 = 1 << 22;
pub const WARN_EPB_MALFUNCTION: u64 = 1 << 23;
pub const WARN_ACTIVE_BONNET: u64 = 1 << 24;
pub const WARN_EVP_MALFUNCTION: u64 = 1 << 25;
pub const WARN_RUNFLAT: u64 = 1 << 26;
pub const WARN_OIL_LEVEL_PT: u64 = 1 << 27;
pub const WARN_OVER_REV: u64 = 1 << 28;

/// Pairwise-disjoint warning bit masks owned by each VIP source frame (`WARN_SRC_*`).
pub const WARN_BITS_MASK_0157: u64 = WARN_MIL
    | WARN_GLOWPLUG
    | WARN_BATTERY_CHARGING
    | WARN_FUEL_CAP_OFF
    | WARN_OIL_PRESSURE
    | WARN_FUEL_FILTER
    | WARN_OIL_DETERIORATE
    | WARN_DPF
    | WARN_SEDIMENT
    | WARN_OIL_LEVEL
    | WARN_ETC
    | WARN_AFTER_RUN_COOL;
pub const WARN_BITS_MASK_0106: u64 =
    WARN_GLOBAL_CONFIG | WARN_OIL_PSOL | WARN_BRAKE_SW_FAIL | WARN_BMS | WARN_REGEN_BRK_FAIL;
pub const WARN_BITS_MASK_0143: u64 =
    WARN_COOLANT_TEMP_HIGH | WARN_FREEZE_ICE | WARN_LOW_FUEL | WARN_TPMS | WARN_AWD_4X4;
pub const WARN_BITS_MASK_0102: u64 =
    WARN_EPB_RED | WARN_EPB_MALFUNCTION | WARN_ACTIVE_BONNET | WARN_EVP_MALFUNCTION | WARN_RUNFLAT;
pub const WARN_BITS_MASK_0158: u64 = WARN_OIL_LEVEL_PT | WARN_OVER_REV;

const _: () = {
    assert!((WARN_BITS_MASK_0157 & WARN_BITS_MASK_0106) == 0);
    assert!((WARN_BITS_MASK_0157 & WARN_BITS_MASK_0143) == 0);
    assert!((WARN_BITS_MASK_0157 & WARN_BITS_MASK_0102) == 0);
    assert!((WARN_BITS_MASK_0157 & WARN_BITS_MASK_0158) == 0);
    assert!((WARN_BITS_MASK_0106 & WARN_BITS_MASK_0143) == 0);
    assert!((WARN_BITS_MASK_0106 & WARN_BITS_MASK_0102) == 0);
    assert!((WARN_BITS_MASK_0106 & WARN_BITS_MASK_0158) == 0);
    assert!((WARN_BITS_MASK_0143 & WARN_BITS_MASK_0102) == 0);
    assert!((WARN_BITS_MASK_0143 & WARN_BITS_MASK_0158) == 0);
    assert!((WARN_BITS_MASK_0102 & WARN_BITS_MASK_0158) == 0);
    assert!(
        (WARN_BITS_MASK_0157
            | WARN_BITS_MASK_0106
            | WARN_BITS_MASK_0143
            | WARN_BITS_MASK_0102
            | WARN_BITS_MASK_0158)
            == ((1u64 << 29) - 1)
    );
};

/// Normalized read-only vehicle telltale and warning aggregation snapshot
/// (`EvtVehicleWarnings`, `0x0022`, fixed 24 B C-ABI `struct mzd_evt_vehicle_warnings`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// Aggregates five live vehicle VIP RX sources (`0x0157`, `0x0106`, `0x0143`, `0x0102`, `0x0158`),
/// each owning a strictly disjoint bitmask in [`Self::warning_bits_lo`] tracked by
/// [`Self::valid_mask`] (`WARN_SRC_*`). Updating one source cleanly sets or clears its owned
/// warnings without clobbering sibling sources.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VehicleWarningsEvent {
    pub warning_bits_lo: u64,
    pub valid_mask: u32,
    pub tpms_state_raw: u8,
    pub coolant_warn_raw: u8,
    pub epb_disp_raw: u8,
}

impl VehicleWarningsEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        (self.valid_mask & WARN_SRC_KNOWN) == 0
    }

    #[inline]
    pub const fn has_source(&self, src_bit: u32) -> bool {
        (self.valid_mask & src_bit) != 0
    }

    /// Mask of currently active warning bits gated strictly to observed sources in `valid_mask`.
    #[inline]
    pub const fn active_warning_bits(&self) -> u64 {
        let mut allowed = 0u64;
        if (self.valid_mask & WARN_SRC_0157) != 0 {
            allowed |= WARN_BITS_MASK_0157;
        }
        if (self.valid_mask & WARN_SRC_0106) != 0 {
            allowed |= WARN_BITS_MASK_0106;
        }
        if (self.valid_mask & WARN_SRC_0143) != 0 {
            allowed |= WARN_BITS_MASK_0143;
        }
        if (self.valid_mask & WARN_SRC_0102) != 0 {
            allowed |= WARN_BITS_MASK_0102;
        }
        if (self.valid_mask & WARN_SRC_0158) != 0 {
            allowed |= WARN_BITS_MASK_0158;
        }
        self.warning_bits_lo & allowed
    }

    /// True when every bit in `warn_bits` (non-zero) is active and its owning VIP source is valid.
    #[inline]
    pub const fn has_warning(&self, warn_bits: u64) -> bool {
        warn_bits != 0 && (self.active_warning_bits() & warn_bits) == warn_bits
    }

    /// True when at least one validated warning telltale is currently active.
    #[inline]
    pub const fn any_warning_active(&self) -> bool {
        self.active_warning_bits() != 0
    }

    /// Count of currently active validated warning telltales.
    #[inline]
    pub const fn active_warning_count(&self) -> u32 {
        self.active_warning_bits().count_ones()
    }

    /// True when `0x0143 p[4]` (`EngCInt_Wrn_D_Rq`) reports the blue cold-coolant indicator (`3`).
    #[inline]
    pub const fn is_coolant_cold(&self) -> bool {
        self.has_source(WARN_SRC_0143) && self.coolant_warn_raw == 3
    }

    /// True when `0x0143 p[4]` reports red solid (`1`) or red flashing (`2`) coolant overheat.
    #[inline]
    pub const fn is_coolant_overheat(&self) -> bool {
        self.has_warning(WARN_COOLANT_TEMP_HIGH)
    }

    /// Merge all source groups covered by `delta.valid_mask` into `self` without clobbering
    /// unrelated source groups, while cleanly clearing warnings that transitioned off inside an
    /// updated source group.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask & WARN_SRC_KNOWN;
        if m == 0 {
            return;
        }
        if (m & WARN_SRC_0157) != 0 {
            self.warning_bits_lo = (self.warning_bits_lo & !WARN_BITS_MASK_0157)
                | (delta.warning_bits_lo & WARN_BITS_MASK_0157);
        }
        if (m & WARN_SRC_0106) != 0 {
            self.warning_bits_lo = (self.warning_bits_lo & !WARN_BITS_MASK_0106)
                | (delta.warning_bits_lo & WARN_BITS_MASK_0106);
        }
        if (m & WARN_SRC_0143) != 0 {
            self.warning_bits_lo = (self.warning_bits_lo & !WARN_BITS_MASK_0143)
                | (delta.warning_bits_lo & WARN_BITS_MASK_0143);
            self.tpms_state_raw = delta.tpms_state_raw;
            self.coolant_warn_raw = delta.coolant_warn_raw;
        }
        if (m & WARN_SRC_0102) != 0 {
            self.warning_bits_lo = (self.warning_bits_lo & !WARN_BITS_MASK_0102)
                | (delta.warning_bits_lo & WARN_BITS_MASK_0102);
            self.epb_disp_raw = delta.epb_disp_raw;
        }
        if (m & WARN_SRC_0158) != 0 {
            self.warning_bits_lo = (self.warning_bits_lo & !WARN_BITS_MASK_0158)
                | (delta.warning_bits_lo & WARN_BITS_MASK_0158);
        }
        self.valid_mask |= m;
    }
}

/// Presence bitmask bits for [`MaintenanceEvent`] (`MZD_MAINT_VALID_*` in `sdk/include/mzd.h`).
pub const MAINT_VALID_OIL_DTR_PCT: u32 = 1 << 0;
pub const MAINT_VALID_OIL_DTR_WARN: u32 = 1 << 1;
pub const MAINT_VALID_OIL_DTR_ACTIVE: u32 = 1 << 2;
pub const MAINT_VALID_OIL_DTR_RESET_ECHO: u32 = 1 << 3;
pub const MAINT_VALID_OIL_LEVEL_MONITOR: u32 = 1 << 4;
pub const MAINT_VALID_OIL_LEVEL_SENS_WARN: u32 = 1 << 5;
pub const MAINT_VALID_MAINT_WRENCH: u32 = 1 << 6;
pub const MAINT_VALID_FUEL_TYPE: u32 = 1 << 7;
pub const MAINT_VALID_OLS_VARIANT: u32 = 1 << 8;

/// Normalized vehicle oil-life, oil-level monitor, and maintenance wrench snapshot
/// (`EvtMaintenance`, `0x0021`, fixed 24 B C-ABI `struct mzd_evt_maintenance`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// **Important semantics:** `oil_deterioration_pct` reports **oil life remaining** (`100` = fresh
/// oil right after reset, `0` = oil change due, `0xFF` = SNA). Prefer [`Self::oil_life_pct`],
/// [`Self::is_oil_warning_active`], and [`Self::is_wrench_active`] instead of inspecting raw
/// `valid_mask` bits directly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaintenanceEvent {
    pub valid_mask: u32,
    /// Oil life remaining percentage (`100` = fresh oil, `0` = oil change due, `0xFF` = SNA).
    pub oil_deterioration_pct: u8,
    pub oil_deterioration_warn: u8,
    pub oil_deterioration_active: u8,
    pub oil_deterioration_reset_echo: u8,
    pub oil_level_monitor: u8,
    pub oil_level_sens_warn: u8,
    pub maint_wrench_active: u8,
    pub fuel_type: u8,
    pub ols_variant: u8,
}

impl MaintenanceEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.valid_mask == 0
    }

    /// Validated oil life remaining percentage (`0..=100`, where `100` is fresh oil and `0` is
    /// oil change due), gated on [`MAINT_VALID_OIL_DTR_PCT`] and rejecting `0xFF` / `> 100` SNA.
    #[inline]
    pub const fn oil_life_pct(&self) -> Option<u8> {
        if (self.valid_mask & MAINT_VALID_OIL_DTR_PCT) != 0 && self.oil_deterioration_pct <= 100 {
            Some(self.oil_deterioration_pct)
        } else {
            None
        }
    }

    /// True when the flexible oil-life warning (`MAINT_VALID_OIL_DTR_WARN`) is valid and active.
    #[inline]
    pub const fn is_oil_warning_active(&self) -> bool {
        (self.valid_mask & MAINT_VALID_OIL_DTR_WARN) != 0 && self.oil_deterioration_warn != 0
    }

    /// True when the cluster maintenance wrench indicator (`MAINT_VALID_MAINT_WRENCH`) is valid and active.
    #[inline]
    pub const fn is_wrench_active(&self) -> bool {
        (self.valid_mask & MAINT_VALID_MAINT_WRENCH) != 0 && self.maint_wrench_active != 0
    }

    /// Merge all fields covered by `delta.valid_mask` into `self` without wiping unrelated fields.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask;
        if m == 0 {
            return;
        }
        if (m & MAINT_VALID_OIL_DTR_PCT) != 0 {
            self.oil_deterioration_pct = delta.oil_deterioration_pct;
        }
        if (m & MAINT_VALID_OIL_DTR_WARN) != 0 {
            self.oil_deterioration_warn = delta.oil_deterioration_warn;
        }
        if (m & MAINT_VALID_OIL_DTR_ACTIVE) != 0 {
            self.oil_deterioration_active = delta.oil_deterioration_active;
        }
        if (m & MAINT_VALID_OIL_DTR_RESET_ECHO) != 0 {
            self.oil_deterioration_reset_echo = delta.oil_deterioration_reset_echo;
        }
        if (m & MAINT_VALID_OIL_LEVEL_MONITOR) != 0 {
            self.oil_level_monitor = delta.oil_level_monitor;
        }
        if (m & MAINT_VALID_OIL_LEVEL_SENS_WARN) != 0 {
            self.oil_level_sens_warn = delta.oil_level_sens_warn;
        }
        if (m & MAINT_VALID_MAINT_WRENCH) != 0 {
            self.maint_wrench_active = delta.maint_wrench_active;
        }
        if (m & MAINT_VALID_FUEL_TYPE) != 0 {
            self.fuel_type = delta.fuel_type;
        }
        if (m & MAINT_VALID_OLS_VARIANT) != 0 {
            self.ols_variant = delta.ols_variant;
        }
        self.valid_mask |= m;
    }
}

/// Action codes for [`MaintenanceAction`] (`MZD_MAINT_ACTION_*` in `sdk/include/mzd.h`).
pub const MAINT_ACTION_POLL_ENGINE_CONF: u8 = 0;
pub const MAINT_ACTION_RESET_OIL_DETERIORATION: u8 = 1;
pub const MAINT_ACTION_SET_SCHEDULED_DIST: u8 = 2;
pub const MAINT_ACTION_SET_SCHEDULED_PERIOD: u8 = 3;
pub const MAINT_ACTION_RESET_SCHEDULED_MAINT: u8 = 4;
pub const MAINT_ACTION_RESET_TIRE_ROTATION: u8 = 5;
pub const MAINT_ACTION_RESET_OIL_CHANGE: u8 = 6;
pub const MAINT_ACTION_RESET_AVG_FUEL: u8 = 7;
pub const MAINT_ACTION_SET_OIL_MONITOR_MODE: u8 = 8;

/// Maximum valid 17-bit scheduled maintenance distance / inactive sentinel for
/// `MAINT_ACTION_SET_SCHEDULED_DIST` (`0x0145 [D9 30 u32 LE]`).
pub const MAINT_SCHED_DIST_MAX: u32 = 0x0001_FFFF;

/// Inactive sentinel for `MAINT_ACTION_SET_SCHEDULED_PERIOD` (`0x0145 [D9 31 u8]`).
pub const MAINT_SCHED_PERIOD_INACTIVE: u8 = 67;

/// Typed maintenance action enum (`0..=8`) matching `MZD_MAINT_ACTION_*` in `sdk/include/mzd.h`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MaintenanceActionKind {
    PollEngineConf = 0,
    ResetOilDeterioration = 1,
    SetScheduledDist = 2,
    SetScheduledPeriod = 3,
    ResetScheduledMaint = 4,
    ResetTireRotation = 5,
    ResetOilChange = 6,
    ResetAvgFuel = 7,
    SetOilMonitorMode = 8,
}

impl TryFrom<u8> for MaintenanceActionKind {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::PollEngineConf),
            1 => Ok(Self::ResetOilDeterioration),
            2 => Ok(Self::SetScheduledDist),
            3 => Ok(Self::SetScheduledPeriod),
            4 => Ok(Self::ResetScheduledMaint),
            5 => Ok(Self::ResetTireRotation),
            6 => Ok(Self::ResetOilChange),
            7 => Ok(Self::ResetAvgFuel),
            8 => Ok(Self::SetOilMonitorMode),
            other => Err(other),
        }
    }
}

/// Maintenance / fuel-reset command payload (`CmdMaintenanceAction`, `0x0142`, fixed 8 B C-ABI
/// `struct mzd_cmd_maintenance_action`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaintenanceAction {
    pub action: u8,
    pub value_u8: u8,
    pub distance_u32: u32,
}

impl MaintenanceAction {
    #[inline]
    pub fn kind(&self) -> Result<MaintenanceActionKind, u8> {
        MaintenanceActionKind::try_from(self.action)
    }

    /// Validate `action` discriminant and wire parameter bounds against Stock `vip.bin` /
    /// `svcjcivwm.so` / `libjcimod_eem.so` invariants (single source of truth for `mzdd` & `mzd-vm`).
    pub fn validate(&self) -> Result<MaintenanceActionKind, &'static str> {
        let kind = self.kind().map_err(|_| "unknown maintenance action")?;
        match kind {
            MaintenanceActionKind::PollEngineConf
            | MaintenanceActionKind::ResetOilDeterioration => Ok(kind),
            MaintenanceActionKind::SetScheduledDist => {
                if self.distance_u32 > MAINT_SCHED_DIST_MAX {
                    Err("scheduled distance must be <= 0x0001_FFFF")
                } else {
                    Ok(kind)
                }
            }
            MaintenanceActionKind::SetScheduledPeriod => {
                if self.value_u8 > MAINT_SCHED_PERIOD_INACTIVE || self.value_u8 == 31 {
                    Err("scheduled period must be <= 67 and != 31")
                } else {
                    Ok(kind)
                }
            }
            MaintenanceActionKind::ResetScheduledMaint
            | MaintenanceActionKind::ResetTireRotation
            | MaintenanceActionKind::ResetOilChange
            | MaintenanceActionKind::ResetAvgFuel => {
                if self.value_u8 > 1 {
                    Err("maintenance reset value must be 0 or 1")
                } else {
                    Ok(kind)
                }
            }
            MaintenanceActionKind::SetOilMonitorMode => {
                if self.value_u8 != 1 && self.value_u8 != 2 {
                    Err("oil monitor mode must be 1 (Fixed) or 2 (Flexible)")
                } else {
                    Ok(kind)
                }
            }
        }
    }

    pub const fn poll_engine_conf() -> Self {
        Self {
            action: MAINT_ACTION_POLL_ENGINE_CONF,
            value_u8: 0,
            distance_u32: 0,
        }
    }

    pub const fn reset_oil_deterioration() -> Self {
        Self {
            action: MAINT_ACTION_RESET_OIL_DETERIORATION,
            value_u8: 0,
            distance_u32: 0,
        }
    }

    pub const fn set_scheduled_dist(distance_u32: u32) -> Self {
        Self {
            action: MAINT_ACTION_SET_SCHEDULED_DIST,
            value_u8: 0,
            distance_u32,
        }
    }

    pub const fn set_scheduled_period(period_u8: u8) -> Self {
        Self {
            action: MAINT_ACTION_SET_SCHEDULED_PERIOD,
            value_u8: period_u8,
            distance_u32: 0,
        }
    }

    /// Encode remaining days until scheduled maintenance into Mazda's `0x0145 [D9 31]` wire byte.
    ///
    /// - `None` or `> 1080` days -> [`MAINT_SCHED_PERIOD_INACTIVE`] (`67`)
    /// - `<= 0` days -> `0`
    /// - `1..=30` days -> literal `1..=30`
    /// - `31..=1080` days -> `ceil(days / 30)` clamped to `2..=36` months plus `30` (`32..=66`)
    ///
    /// Never emits the invalid wire value `31`.
    #[inline]
    pub const fn encode_scheduled_period_days(remaining_days: Option<i32>) -> u8 {
        match remaining_days {
            None => MAINT_SCHED_PERIOD_INACTIVE,
            Some(d) if d > 1_080 => MAINT_SCHED_PERIOD_INACTIVE,
            Some(d) if d <= 0 => 0,
            Some(d) if d <= 30 => d as u8,
            Some(d) => {
                let months = (d + 29) / 30;
                let clamped = if months < 2 {
                    2
                } else if months > 36 {
                    36
                } else {
                    months
                };
                (clamped + 30) as u8
            }
        }
    }

    /// Set scheduled maintenance period from remaining days (never emits invalid wire value `31`).
    #[inline]
    pub const fn set_scheduled_period_days(remaining_days: Option<i32>) -> Self {
        Self::set_scheduled_period(Self::encode_scheduled_period_days(remaining_days))
    }

    /// Clear / disable the cluster scheduled maintenance distance reminder (`MAINT_SCHED_DIST_MAX`).
    #[inline]
    pub const fn clear_scheduled_dist() -> Self {
        Self::set_scheduled_dist(MAINT_SCHED_DIST_MAX)
    }

    /// Clear / disable the cluster scheduled maintenance time reminder (`MAINT_SCHED_PERIOD_INACTIVE`).
    #[inline]
    pub const fn clear_scheduled_period() -> Self {
        Self::set_scheduled_period(MAINT_SCHED_PERIOD_INACTIVE)
    }

    /// Clear the cluster scheduled-maintenance due flag (`0x0131 [DD 52 00]`).
    #[inline]
    pub const fn clear_scheduled_maint() -> Self {
        Self {
            action: MAINT_ACTION_RESET_SCHEDULED_MAINT,
            value_u8: 0,
            distance_u32: 0,
        }
    }

    /// Mark the cluster scheduled-maintenance flag due (`0x0131 [DD 52 01]`).
    #[inline]
    pub const fn set_scheduled_maint_due() -> Self {
        Self {
            action: MAINT_ACTION_RESET_SCHEDULED_MAINT,
            value_u8: 1,
            distance_u32: 0,
        }
    }

    /// Clear the cluster tire-rotation due flag (`0x0131 [DD 53 00]`).
    #[inline]
    pub const fn clear_tire_rotation() -> Self {
        Self {
            action: MAINT_ACTION_RESET_TIRE_ROTATION,
            value_u8: 0,
            distance_u32: 0,
        }
    }

    /// Mark the cluster tire-rotation flag due (`0x0131 [DD 53 01]`).
    #[inline]
    pub const fn set_tire_rotation_due() -> Self {
        Self {
            action: MAINT_ACTION_RESET_TIRE_ROTATION,
            value_u8: 1,
            distance_u32: 0,
        }
    }

    /// Clear the cluster oil-change due flag (`0x0131 [DD 54 00]`).
    #[inline]
    pub const fn clear_oil_change() -> Self {
        Self {
            action: MAINT_ACTION_RESET_OIL_CHANGE,
            value_u8: 0,
            distance_u32: 0,
        }
    }

    /// Mark the cluster oil-change flag due (`0x0131 [DD 54 01]`).
    #[inline]
    pub const fn set_oil_change_due() -> Self {
        Self {
            action: MAINT_ACTION_RESET_OIL_CHANGE,
            value_u8: 1,
            distance_u32: 0,
        }
    }

    /// Reset cluster average fuel economy (`0x0131 [DD 4F 01]`).
    #[inline]
    pub const fn reset_avg_fuel() -> Self {
        Self {
            action: MAINT_ACTION_RESET_AVG_FUEL,
            value_u8: 1,
            distance_u32: 0,
        }
    }

    /// Set PCM oil monitor mode to Fixed (`0x0131 [DD 4A 01]` — disables Flexible oil life).
    #[inline]
    pub const fn set_oil_monitor_fixed() -> Self {
        Self::set_oil_monitor_mode(1)
    }

    /// Set PCM oil monitor mode to Flexible (`0x0131 [DD 4A 02]`).
    #[inline]
    pub const fn set_oil_monitor_flexible() -> Self {
        Self::set_oil_monitor_mode(2)
    }

    pub const fn set_oil_monitor_mode(mode: u8) -> Self {
        Self {
            action: MAINT_ACTION_SET_OIL_MONITOR_MODE,
            value_u8: mode,
            distance_u32: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluetoothDevice {
    pub address: String,
    pub name: String,
    pub connected: bool,
    pub connecting: bool,
}

/// Low-rate events emitted by `mzdd` on `/run/mzd/hal.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HalEvent {
    Reverse {
        engaged: bool,
        source: ReverseSource,
    },
    Camera {
        signal: CameraSignalState,
        standard: VideoStandard,
        power_good: bool,
    },
    Audio {
        active_stream: AudioStream,
        latched_stream: AudioStream,
        volume: u8,
        media_volume: u8,
        nav_volume: u8,
        call_volume: u8,
        max_volume: u8,
        muted: bool,
        ducked: bool,
        mic_enabled: bool,
        bose_amp: bool,
        eq: BTreeMap<AudioEqParam, i8>,
    },
    Display {
        backlight_pct: u8,
        scrim_alpha: u8,
        night_mode: bool,
        screen_off: bool,
        drm_failover: bool,
        reverse_override: bool,
        last_wake: Option<String>,
    },
    Power {
        acc_on: bool,
        ignition: IgnitionState,
        battery_mv: Option<u16>,
        prewake_active: bool,
        stealth_dark: bool,
        quiescing: bool,
        power_hold_active: bool,
        battery_fresh: bool,
        power_phase: PowerPhase,
    },
    DoorUnlockWake,
    ShutdownRequested {
        reason: ShutdownReason,
        deadline_ms: u32,
    },
    WatchdogHeartbeat {
        seq: u32,
        uptime_ms: u64,
    },
    Vehicle {
        speed_kph_x10: u16,
        gear: VehicleGear,
        parking_brake: bool,
        steering_deg_x10: i16,
        night_mode: bool,
        dimmer_level: u8,
    },
    Tuner {
        band: RadioBand,
        freq_khz: u32,
        station: Option<String>,
        radio_text: Option<String>,
        pty: Option<String>,
        stereo: bool,
        signal: u8,
        hd_subchannel: Option<u8>,
    },
    Bluetooth {
        adapter_name: String,
        discoverable: bool,
        remaining_s: u16,
        pairable: bool,
        /// `true` strictly once `bluetoothd` is online, initial `GetManagedObjects` succeeded,
        /// and `fault.is_none()`. Allows Layer-2 guests to reconcile persisted paired-phone lists
        /// deterministically without wall-clock grace heuristics.
        bt_ready: bool,
        devices: Vec<BluetoothDevice>,
        fault: Option<String>,
    },
    BtSspRequest {
        address: String,
        name: String,
        passkey: u32,
    },
    BtSspCleared,
    VehicleSetting {
        key_id: VehicleSettingKey,
        key: String,
        value: VehicleSettingValue,
    },
    Lifecycle {
        storage: GuestStorageBacking,
        can_reboot_stock: bool,
        can_uninstall: bool,
        usb_update_ready: bool,
        first_boot_notice: bool,
        interlock_block: InterlockBlock,
    },
    VolumeUi(VolumeUiEvent),
    YieldDrmMaster {
        reason: DrmYieldReason,
        deadline_ms: u16,
    },
    FlightRecorder {
        chunk_index: u16,
        total_chunks: u16,
        total_entries: u32,
        dropped_entries: u32,
        text: String,
    },
    TimeObservation(TimeObservation),
    UsbBundleReady(UsbBundleInfo),
    Powertrain(PowertrainTelemetry),
    GnssFix(GnssFixObservation),
    VehicleCapabilities(VehicleCapabilitiesEvent),
    KeylessAndDriver(KeylessDriverEvent),
    BodyLightingWipers(BodyLightingWipersEvent),
    SafetyAndAdas(SafetyAdasEvent),
    ParkingSensors(ParkingSensorsEvent),
    VehicleDynamics(VehicleDynamicsEvent),
    EnergyEconomy(EnergyEconomyEvent),
    HudStatus(HudStatusEvent),
    Maintenance(MaintenanceEvent),
    VehicleWarnings(VehicleWarningsEvent),
    VehicleClock(VehicleClockEvent),
}

impl HalEvent {
    /// Returns `true` for additive extended telemetry events (`EvtVehicleCapabilities` `0x0018`,
    /// `EvtKeylessAndDriver` `0x0019`, `EvtBodyLightingWipers` `0x001A`, `EvtSafetyAndAdas`
    /// `0x001B`, `EvtParkingSensors` `0x001C`, `EvtVehicleDynamics` `0x001D`, `EvtEnergyEconomy`
    /// `0x001E`, `EvtHudStatus` `0x0020`, `EvtMaintenance` `0x0021`, `EvtVehicleWarnings`
    /// `0x0022`, `EvtVehicleClock` `0x0025`) that MUST ONLY be delivered to clients that opted in
    /// via `CmdGuestReady { caps }` with [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
    #[inline]
    pub const fn requires_extended_telemetry(&self) -> bool {
        matches!(
            self,
            Self::VehicleCapabilities(_)
                | Self::KeylessAndDriver(_)
                | Self::BodyLightingWipers(_)
                | Self::SafetyAndAdas(_)
                | Self::ParkingSensors(_)
                | Self::VehicleDynamics(_)
                | Self::EnergyEconomy(_)
                | Self::HudStatus(_)
                | Self::Maintenance(_)
                | Self::VehicleWarnings(_)
                | Self::VehicleClock(_)
        )
    }
}

/// Simulator-only hardware injection event (`0x0F00`, honored ONLY by `mzdd-sim`;
/// real in-car `mzdd` ALWAYS fails closed with [`AckStatus::Unsupported`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimInject {
    Reverse {
        engaged: bool,
        source: ReverseSource,
    },
    Acc {
        on: bool,
        ignition: IgnitionState,
    },
    DoorUnlockWake,
    BatteryMv {
        mv: u16,
    },
    Vehicle {
        speed_kph_x10: u16,
        steering_deg_x10: i16,
        gear: VehicleGear,
        parking_brake: bool,
    },
    Illumination {
        night_mode: bool,
        dimmer_level: u8,
    },
    Input(MzdInputEvent),
    Tuner {
        band: RadioBand,
        freq_khz: u32,
        signal: u8,
        stereo: bool,
        station: Option<String>,
        radio_text: Option<String>,
    },
    AmpProfile {
        bose_amp: bool,
    },
    CameraSignal {
        signal: CameraSignalState,
        standard: VideoStandard,
        power_good: bool,
    },
    TimeObservation(TimeObservation),
    UsbBundle(UsbBundleInfo),
    Powertrain(PowertrainTelemetry),
    GnssFix(GnssFixObservation),
    EnergyEconomy(EnergyEconomyEvent),
    Maintenance(MaintenanceEvent),
    BtSsp {
        address: String,
        name: String,
        passkey: u32,
        clear: bool,
    },
    BtDevices(Vec<BluetoothDevice>),
    KeylessAndDriver(KeylessDriverEvent),
    BodyLightingWipers(BodyLightingWipersEvent),
    SafetyAndAdas(SafetyAdasEvent),
    VehicleClock(VehicleClockEvent),
    VehicleCapabilities(VehicleCapabilitiesEvent),
    ParkingSensors(ParkingSensorsEvent),
    VehicleDynamics(VehicleDynamicsEvent),
    HudStatus(HudStatusEvent),
    VehicleWarnings(VehicleWarningsEvent),
}

/// Low-rate commands sent by Guest UI / `mzdctl` to `mzdd` on `/run/mzd/hal.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HalCommand {
    SetVolume {
        level: u8,
        /// `None` targets the active latched stream; `Some(s)` targets stream `s` directly.
        stream: Option<AudioStream>,
    },
    AdjustVolume {
        delta: i32,
    },
    SetMute {
        muted: bool,
    },
    SetAudioFocus {
        stream: AudioStream,
        active: bool,
    },
    SetVolumeHudHold {
        active: bool,
    },
    SetEq {
        param: AudioEqParam,
        value: i8,
    },
    SetBrightness {
        percent: u8,
    },
    SetBrightnessStep {
        step: i8,
    },
    SetNightMode {
        mode: NightModePolicy,
    },
    SetScreenOff {
        off: bool,
    },
    SetScreenOffTimeout {
        seconds: u16,
        wake_for_nav: Option<bool>,
    },
    ClaimDrmMaster,
    SetNightTrimStep {
        step: i8,
    },
    DrmYielded,
    /// Transient hardware LVDS backlight PWM multiplier (`0..=100%`) with optional `easeOutCubic`
    /// ramp (`0..=3000 ms`). Never mutates user Day/Night preferences or `HwPrefs`, and is
    /// unconditionally bypassed by FMVSS 111 Reverse (`0 ms`) and reset to `100%` on disconnect.
    SetBacklightScale {
        scale_pct: u8,
        ramp_ms: u16,
    },
    TuneRadio {
        band: RadioBand,
        freq_khz: u32,
    },
    SeekRadio {
        up: bool,
    },
    SetHudNav {
        source: HudGuidanceSource,
        maneuver: String,
        distance_m: u32,
        road: Option<String>,
        speed_limit_kph: Option<u16>,
    },
    SetHudBrightness {
        percent: u8,
    },
    ClearHud {
        source: HudGuidanceSource,
    },
    SetVehicleSetting {
        key_id: VehicleSettingKey,
        key: String,
        value: VehicleSettingValue,
    },
    MaintenanceAction(MaintenanceAction),
    BtStartPairing,
    BtCancelPairing,
    BtRespondSsp {
        address: String,
        accepted: bool,
    },
    BtConnect {
        address: String,
    },
    BtDisconnect {
        address: String,
    },
    BtForget {
        address: String,
    },
    BtClearAll,
    SetRadioCoex {
        wifi_priority: bool,
    },
    PowerHold {
        hold: bool,
    },
    GuestReady {
        caps: u32,
    },
    PowerdownReady,
    GuestHeartbeat {
        seq: u32,
    },
    SyncGuestStorage,
    RebootStock,
    Uninstall,
    UsbUpdate {
        mode: UsbUpdateMode,
    },
    DumpFlightRecorder,
    EnterBootMenu,
    CameraTestPattern {
        enabled: bool,
    },
    /// Simulator-only signal injection (`0x0F00`); real `mzdd` ALWAYS replies `Unsupported`.
    SimInject(SimInject),
}

/// Decoded binary frame exchanged over `/run/mzd/hal.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HalFrame {
    Hello(Box<HalHello>),
    Event(HalEvent),
    Command {
        id: u32,
        want_ack: bool,
        cmd: HalCommand,
    },
    Ack {
        id: u32,
        ack: HalAck,
    },
}

// ── Binary Codec (pure safe Rust, little-endian C-ABI + 4-byte-aligned TLVs) ─

fn read_u16_le(slice: &[u8], off: usize) -> Result<u16, ProtocolError> {
    let b = slice.get(off..off + 2).ok_or(ProtocolError::Truncated)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn read_i16_le(slice: &[u8], off: usize) -> Result<i16, ProtocolError> {
    let b = slice.get(off..off + 2).ok_or(ProtocolError::Truncated)?;
    Ok(i16::from_le_bytes([b[0], b[1]]))
}

fn read_u32_le(slice: &[u8], off: usize) -> Result<u32, ProtocolError> {
    let b = slice.get(off..off + 4).ok_or(ProtocolError::Truncated)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_i32_le(slice: &[u8], off: usize) -> Result<i32, ProtocolError> {
    let b = slice.get(off..off + 4).ok_or(ProtocolError::Truncated)?;
    Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_u64_le(slice: &[u8], off: usize) -> Result<u64, ProtocolError> {
    let b = slice.get(off..off + 8).ok_or(ProtocolError::Truncated)?;
    Ok(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

fn read_i64_le(slice: &[u8], off: usize) -> Result<i64, ProtocolError> {
    let b = slice.get(off..off + 8).ok_or(ProtocolError::Truncated)?;
    Ok(i64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

fn encode_time_observation(obs: &TimeObservation) -> [u8; 32] {
    let mut p = [0u8; 32];
    let mut flags = 0u8;
    let valid = obs.valid && obs.utc_ms.is_some();
    if valid {
        flags |= TIME_FLAG_VALID;
        p[0..8].copy_from_slice(&obs.utc_ms.unwrap_or(0).to_le_bytes());
        if let Some(u) = obs.uncertainty_ms {
            flags |= TIME_FLAG_HAS_UNCERTAINTY;
            p[16..20].copy_from_slice(&u.to_le_bytes());
        }
        if let Some(off) = obs.utc_offset_min {
            flags |= TIME_FLAG_HAS_UTC_OFFSET;
            p[20..22].copy_from_slice(&off.to_le_bytes());
        }
        if let Some(dst) = obs.dst_offset_min {
            flags |= TIME_FLAG_HAS_DST_OFFSET;
            p[22..24].copy_from_slice(&dst.to_le_bytes());
        }
    }
    p[8..16].copy_from_slice(&obs.observed_mono_ms.to_le_bytes());
    p[24] = obs.source as u8;
    p[25] = flags;
    p
}

fn decode_time_observation(payload: &[u8]) -> Result<TimeObservation, ProtocolError> {
    if payload.len() < 32 {
        return Err(ProtocolError::Truncated);
    }
    let source = TimeSource::try_from(payload[24])
        .map_err(|_| ProtocolError::InvalidField("time_observation.source"))?;
    let flags = payload[25];
    let observed_mono_ms = read_u64_le(payload, 8)?;
    let valid = (flags & TIME_FLAG_VALID) != 0;
    if !valid {
        return Ok(TimeObservation::invalid(source, observed_mono_ms));
    }
    let utc_ms = Some(read_i64_le(payload, 0)?);
    let uncertainty_ms = ((flags & TIME_FLAG_HAS_UNCERTAINTY) != 0)
        .then(|| read_u32_le(payload, 16))
        .transpose()?;
    let utc_offset_min = ((flags & TIME_FLAG_HAS_UTC_OFFSET) != 0)
        .then(|| read_i16_le(payload, 20))
        .transpose()?;
    let dst_offset_min = ((flags & TIME_FLAG_HAS_DST_OFFSET) != 0)
        .then(|| read_i16_le(payload, 22))
        .transpose()?;
    Ok(TimeObservation {
        source,
        valid: true,
        observed_mono_ms,
        utc_ms,
        utc_offset_min,
        dst_offset_min,
        uncertainty_ms,
    })
}

fn encode_usb_bundle_info(info: &UsbBundleInfo) -> Result<Vec<u8>, ProtocolError> {
    if !info.present {
        return Ok(vec![0u8; 16]);
    }
    let mut flags = USB_BUNDLE_FLAG_PRESENT;
    if info.can_install {
        flags |= USB_BUNDLE_FLAG_CAN_INSTALL;
    }
    if info.has_initramfs {
        flags |= USB_BUNDLE_FLAG_HAS_INITRAMFS;
    }
    let mut p = Vec::with_capacity(
        16 + info.name.len()
            + info.version.len()
            + info.board.len()
            + info.sha256.len()
            + info.bundle_dir.len()
            + 40,
    );
    p.push(flags);
    p.push(info.schema);
    p.extend_from_slice(&[0u8; 2]);
    p.extend_from_slice(&info.kernel_bytes.to_le_bytes());
    p.extend_from_slice(&info.initramfs_bytes.to_le_bytes());
    p.extend_from_slice(&info.total_bytes.to_le_bytes());
    if !info.name.is_empty() {
        push_tlv_str(&mut p, tlv_tags::BUNDLE_NAME, &info.name)?;
    }
    if !info.version.is_empty() {
        push_tlv_str(&mut p, tlv_tags::BUNDLE_VERSION, &info.version)?;
    }
    if !info.board.is_empty() {
        push_tlv_str(&mut p, tlv_tags::BUNDLE_BOARD, &info.board)?;
    }
    if !info.sha256.is_empty() {
        push_tlv_str(&mut p, tlv_tags::BUNDLE_SHA256, &info.sha256)?;
    }
    if !info.bundle_dir.is_empty() {
        push_tlv_str(&mut p, tlv_tags::BUNDLE_PATH, &info.bundle_dir)?;
    }
    Ok(p)
}

fn decode_usb_bundle_info(payload: &[u8]) -> Result<UsbBundleInfo, ProtocolError> {
    if payload.len() < 16 {
        return Err(ProtocolError::Truncated);
    }
    let flags = payload[0];
    let present = (flags & USB_BUNDLE_FLAG_PRESENT) != 0;
    if !present {
        return Ok(UsbBundleInfo::absent());
    }
    let schema = payload[1];
    let kernel_bytes = read_u32_le(payload, 4)?;
    let initramfs_bytes = read_u32_le(payload, 8)?;
    let total_bytes = read_u32_le(payload, 12)?;
    let mut name = String::new();
    let mut version = String::new();
    let mut board = String::new();
    let mut sha256 = String::new();
    let mut bundle_dir = String::new();
    for item in TlvIter::new(&payload[16..]) {
        let (tag, val) = item?;
        match tag {
            tlv_tags::BUNDLE_NAME => name = tlv_as_str(val)?.to_owned(),
            tlv_tags::BUNDLE_VERSION => version = tlv_as_str(val)?.to_owned(),
            tlv_tags::BUNDLE_BOARD => board = tlv_as_str(val)?.to_owned(),
            tlv_tags::BUNDLE_SHA256 => sha256 = tlv_as_str(val)?.to_owned(),
            tlv_tags::BUNDLE_PATH => bundle_dir = tlv_as_str(val)?.to_owned(),
            _ => {}
        }
    }
    Ok(UsbBundleInfo {
        present: true,
        can_install: (flags & USB_BUNDLE_FLAG_CAN_INSTALL) != 0,
        has_initramfs: (flags & USB_BUNDLE_FLAG_HAS_INITRAMFS) != 0,
        schema,
        kernel_bytes,
        initramfs_bytes,
        total_bytes,
        name,
        version,
        board,
        sha256,
        bundle_dir,
    })
}

fn encode_powertrain_telemetry(pt: &PowertrainTelemetry) -> [u8; 32] {
    let mut p = [0u8; 32];
    p[0..4].copy_from_slice(&pt.valid_mask().to_le_bytes());
    if let Some(v) = pt.odometer_km {
        p[4..8].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.engine_rpm {
        p[8..10].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.pcm_speed_kph_x100 {
        p[10..12].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.accel_pedal_raw {
        p[12..14].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.baro_kpa {
        p[14..16].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.can_battery_mv {
        p[16..18].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.coolant_temp_c {
        p[18..20].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.ambient_temp_c {
        p[20..22].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.fuel_level_raw {
        p[22] = v;
    }
    if let Some(v) = pt.steering_torque {
        p[23] = v as u8;
    }
    if let Some(v) = pt.epas_assist_power {
        p[24] = v;
    }
    p
}

fn decode_powertrain_telemetry(payload: &[u8]) -> Result<PowertrainTelemetry, ProtocolError> {
    if payload.len() < 32 {
        return Err(ProtocolError::Truncated);
    }
    let mask = read_u32_le(payload, 0)?;
    Ok(PowertrainTelemetry {
        engine_rpm: ((mask & PT_VALID_RPM) != 0)
            .then(|| read_u16_le(payload, 8))
            .transpose()?,
        pcm_speed_kph_x100: ((mask & PT_VALID_PCM_SPEED) != 0)
            .then(|| read_u16_le(payload, 10))
            .transpose()?,
        accel_pedal_raw: ((mask & PT_VALID_ACCEL_PEDAL) != 0)
            .then(|| read_u16_le(payload, 12))
            .transpose()?,
        coolant_temp_c: ((mask & PT_VALID_COOLANT_TEMP) != 0)
            .then(|| read_i16_le(payload, 18))
            .transpose()?,
        baro_kpa: ((mask & PT_VALID_BARO_KPA) != 0)
            .then(|| read_u16_le(payload, 14))
            .transpose()?,
        odometer_km: ((mask & PT_VALID_ODOMETER_KM) != 0)
            .then(|| read_u32_le(payload, 4))
            .transpose()?,
        ambient_temp_c: ((mask & PT_VALID_AMBIENT_TEMP) != 0)
            .then(|| read_i16_le(payload, 20))
            .transpose()?,
        can_battery_mv: ((mask & PT_VALID_CAN_BATTERY_MV) != 0)
            .then(|| read_u16_le(payload, 16))
            .transpose()?,
        fuel_level_raw: ((mask & PT_VALID_FUEL_LEVEL) != 0).then_some(payload[22]),
        steering_torque: ((mask & PT_VALID_STEERING_TORQUE) != 0).then_some(payload[23] as i8),
        epas_assist_power: ((mask & PT_VALID_EPAS_POWER) != 0).then_some(payload[24]),
    })
}

fn encode_energy_economy(eem: &EnergyEconomyEvent) -> [u8; 48] {
    let mut p = [0u8; 48];
    p[0..4].copy_from_slice(&eem.valid_mask.to_le_bytes());
    p[4..8].copy_from_slice(&eem.odo_pulse_total.to_le_bytes());
    p[8..12].copy_from_slice(&eem.fuel_pulse_total.to_le_bytes());
    p[12..14].copy_from_slice(&eem.cluster_avg_fuel_raw.to_le_bytes());
    p[14..16].copy_from_slice(&eem.svd_fuel_rate_raw.to_le_bytes());
    p[16..18].copy_from_slice(&eem.svd_fuel_ieloop_raw.to_le_bytes());
    p[18..20].copy_from_slice(&eem.regen_power_iel_raw.to_le_bytes());
    p[20..22].copy_from_slice(&eem.elec_load_iel_raw.to_le_bytes());
    p[22..24].copy_from_slice(&eem.istop_flags.to_le_bytes());
    p[24] = eem.regen_bar_lvl;
    p[25] = eem.cap_charge_bar_lvl;
    p[26] = eem.cap_to_elec_active;
    p[27] = eem.energy_flow_state;
    p[28] = eem.cap_soc_level;
    p[29] = eem.cap_soc_pct_warn;
    p[30] = eem.siss_status;
    p[31] = eem.siss_engine_state;
    p[32] = eem.cyl_state;
    p[33] = eem.dist_unit_cfg;
    p[34] = eem.fuel_unit_cfg;
    p[35] = eem.regen_type;
    p[36] = eem.bisg_type;
    p[37] = eem.fuel_type;
    p[38] = eem.oil_deteriorate_lvl;
    p[39] = eem.trip_reset_sync_mode;
    p[40] = eem.dcdc_flags;
    p[41] = eem.dcdc_out_u_rq;
    p[42] = eem.dcdc_soc_chrg_over_u_rq;
    p[43] = eem.regen_ctl_stat;
    p
}

fn decode_energy_economy(payload: &[u8]) -> Result<EnergyEconomyEvent, ProtocolError> {
    if payload.len() < 48 {
        return Err(ProtocolError::Truncated);
    }
    Ok(EnergyEconomyEvent {
        valid_mask: read_u32_le(payload, 0)?,
        odo_pulse_total: read_u32_le(payload, 4)?,
        fuel_pulse_total: read_u32_le(payload, 8)?,
        cluster_avg_fuel_raw: read_u16_le(payload, 12)?,
        svd_fuel_rate_raw: read_u16_le(payload, 14)?,
        svd_fuel_ieloop_raw: read_u16_le(payload, 16)?,
        regen_power_iel_raw: read_u16_le(payload, 18)?,
        elec_load_iel_raw: read_u16_le(payload, 20)?,
        istop_flags: read_u16_le(payload, 22)?,
        regen_bar_lvl: payload[24],
        cap_charge_bar_lvl: payload[25],
        cap_to_elec_active: payload[26],
        energy_flow_state: payload[27],
        cap_soc_level: payload[28],
        cap_soc_pct_warn: payload[29],
        siss_status: payload[30],
        siss_engine_state: payload[31],
        cyl_state: payload[32],
        dist_unit_cfg: payload[33],
        fuel_unit_cfg: payload[34],
        regen_type: payload[35],
        bisg_type: payload[36],
        fuel_type: payload[37],
        oil_deteriorate_lvl: payload[38],
        trip_reset_sync_mode: payload[39],
        dcdc_flags: payload[40],
        dcdc_out_u_rq: payload[41],
        dcdc_soc_chrg_over_u_rq: payload[42],
        regen_ctl_stat: payload[43],
    })
}

fn push_bt_device_tlv(p: &mut Vec<u8>, dev: &BluetoothDevice) -> Result<(), ProtocolError> {
    let addr_len = u8::try_from(dev.address.len())
        .map_err(|_| ProtocolError::InvalidField("bt_device.address"))?;
    let name_len =
        u16::try_from(dev.name.len()).map_err(|_| ProtocolError::InvalidField("bt_device.name"))?;
    let mut dflags = 0u8;
    if dev.connected {
        dflags |= 1 << 0;
    }
    if dev.connecting {
        dflags |= 1 << 1;
    }
    let mut item = Vec::with_capacity(4 + dev.address.len() + dev.name.len());
    item.push(dflags);
    item.push(addr_len);
    item.extend_from_slice(&name_len.to_le_bytes());
    item.extend_from_slice(dev.address.as_bytes());
    item.extend_from_slice(dev.name.as_bytes());
    push_tlv(p, tlv_tags::BT_DEVICE, &item)?;
    Ok(())
}

fn decode_bt_device_tlv(val: &[u8]) -> Result<BluetoothDevice, ProtocolError> {
    if val.len() < 4 {
        return Err(ProtocolError::Truncated);
    }
    let dflags = val[0];
    let addr_len = usize::from(val[1]);
    let name_len = usize::from(u16::from_le_bytes([val[2], val[3]]));
    let end_addr = 4usize.saturating_add(addr_len);
    let end_name = end_addr.saturating_add(name_len);
    if val.len() < end_name {
        return Err(ProtocolError::Truncated);
    }
    Ok(BluetoothDevice {
        address: tlv_as_str(&val[4..end_addr])?.to_owned(),
        name: tlv_as_str(&val[end_addr..end_name])?.to_owned(),
        connected: (dflags & (1 << 0)) != 0,
        connecting: (dflags & (1 << 1)) != 0,
    })
}

fn encode_vehicle_capabilities_event(c: &VehicleCapabilitiesEvent) -> [u8; 32] {
    let mut p = [0u8; 32];
    p[0..4].copy_from_slice(&c.observed_blocks_mask.to_le_bytes());
    p[4..8].copy_from_slice(&c.feature_flags.to_le_bytes());
    p[8..10].copy_from_slice(&c.vehicle_type.to_le_bytes());
    p[10..12].copy_from_slice(&c.tire_circumference_mm.to_le_bytes());
    p[12] = c.brand;
    p[13] = c.body_style;
    p[14] = c.fuel_capability;
    p[15] = c.gearbox_type;
    p[16] = c.amp_type;
    p[17] = c.bsm_type;
    p[18] = c.regen_type;
    p[19] = c.pcs_mrcc_type;
    p[20] = c.psm_type;
    p[21] = c.hud_type;
    p[22] = c.destination_region;
    p[23] = c.drive_type;
    p
}

fn decode_vehicle_capabilities_event(
    payload: &[u8],
) -> Result<VehicleCapabilitiesEvent, ProtocolError> {
    if payload.len() < 32 {
        return Err(ProtocolError::Truncated);
    }
    Ok(VehicleCapabilitiesEvent {
        observed_blocks_mask: read_u32_le(payload, 0)?,
        feature_flags: read_u32_le(payload, 4)?,
        vehicle_type: read_u16_le(payload, 8)?,
        tire_circumference_mm: read_u16_le(payload, 10)?,
        brand: payload[12],
        body_style: payload[13],
        fuel_capability: payload[14],
        gearbox_type: payload[15],
        amp_type: payload[16],
        bsm_type: payload[17],
        regen_type: payload[18],
        pcs_mrcc_type: payload[19],
        psm_type: payload[20],
        hud_type: payload[21],
        destination_region: payload[22],
        drive_type: payload[23],
    })
}

fn encode_parking_sensors_event(ps: &ParkingSensorsEvent) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0] = ps.valid_mask;
    p[1] = ps.status_flags;
    p[2] = ps.sys_variation;
    p[3..9].copy_from_slice(&ps.zones);
    p[9] = ps.camera_view_status;
    p[10] = ps.view_system_status;
    p
}

fn decode_parking_sensors_event(payload: &[u8]) -> Result<ParkingSensorsEvent, ProtocolError> {
    if payload.len() < 16 {
        return Err(ProtocolError::Truncated);
    }
    Ok(ParkingSensorsEvent {
        valid_mask: payload[0],
        status_flags: payload[1],
        sys_variation: payload[2],
        zones: [
            payload[3], payload[4], payload[5], payload[6], payload[7], payload[8],
        ],
        camera_view_status: payload[9],
        view_system_status: payload[10],
    })
}

fn encode_vehicle_dynamics_event(d: &VehicleDynamicsEvent) -> [u8; 24] {
    let mut p = [0u8; 24];
    p[0..4].copy_from_slice(&d.valid_mask.to_le_bytes());
    p[4..6].copy_from_slice(&d.yaw_rate_sum_raw.to_le_bytes());
    p[6..8].copy_from_slice(&d.long_accel_raw.to_le_bytes());
    p[8..10].copy_from_slice(&d.brake_pressure_raw.to_le_bytes());
    p[10..12].copy_from_slice(&d.lat_accel_raw.to_le_bytes());
    p[12..14].copy_from_slice(&d.yaw_rate_deg_s_x10.to_le_bytes());
    p[14..16].copy_from_slice(&d.lat_accel_cm_s2.to_le_bytes());
    p[16..18].copy_from_slice(&d.long_accel_cm_s2.to_le_bytes());
    p[18..20].copy_from_slice(&d.brake_pressure_kpa.to_le_bytes());
    p[20] = d.yaw_sample_count;
    p[21] = d.long_accel_qf;
    p[22] = d.brake_pressure_qf;
    p[23] = d.lat_accel_qf;
    p
}

fn decode_vehicle_dynamics_event(payload: &[u8]) -> Result<VehicleDynamicsEvent, ProtocolError> {
    if payload.len() < 24 {
        return Err(ProtocolError::Truncated);
    }
    Ok(VehicleDynamicsEvent {
        valid_mask: read_u32_le(payload, 0)?,
        yaw_rate_sum_raw: read_u16_le(payload, 4)?,
        long_accel_raw: read_u16_le(payload, 6)?,
        brake_pressure_raw: read_u16_le(payload, 8)?,
        lat_accel_raw: read_u16_le(payload, 10)?,
        yaw_rate_deg_s_x10: read_i16_le(payload, 12)?,
        lat_accel_cm_s2: read_i16_le(payload, 14)?,
        long_accel_cm_s2: read_i16_le(payload, 16)?,
        brake_pressure_kpa: read_i16_le(payload, 18)?,
        yaw_sample_count: payload[20],
        long_accel_qf: payload[21],
        brake_pressure_qf: payload[22],
        lat_accel_qf: payload[23],
    })
}

fn encode_keyless_driver_event(k: &KeylessDriverEvent) -> [u8; 20] {
    let mut p = [0u8; 20];
    p[0..4].copy_from_slice(&k.valid_mask.to_le_bytes());
    p[4..6].copy_from_slice(&k.engine_start_key.to_le_bytes());
    p[6] = k.transmitter_no;
    p[7] = k.door_lock_state;
    p[8] = k.key_flags;
    p[9] = k.lamp_key_red;
    p[10] = k.escl_display;
    p
}

fn decode_keyless_driver_event(payload: &[u8]) -> Result<KeylessDriverEvent, ProtocolError> {
    if payload.len() < 20 {
        return Err(ProtocolError::Truncated);
    }
    Ok(KeylessDriverEvent {
        valid_mask: read_u32_le(payload, 0)?,
        engine_start_key: read_u16_le(payload, 4)?,
        transmitter_no: payload[6],
        door_lock_state: payload[7],
        key_flags: payload[8],
        lamp_key_red: payload[9],
        escl_display: payload[10],
    })
}

fn encode_body_lighting_wipers_event(b: &BodyLightingWipersEvent) -> [u8; 24] {
    let mut p = [0u8; 24];
    p[0..4].copy_from_slice(&b.valid_mask.to_le_bytes());
    p[4] = b.doors_ajar_mask;
    p[5] = b.turn_hazard_mask;
    p[6] = b.exterior_lamp_mask;
    p[7] = b.headlight_mode;
    p[8] = b.rls_headlight_req;
    p[9] = b.front_wiper_state;
    p[10] = b.rls_wiper_req;
    p[11] = b.rear_wiper_active;
    p[12] = b.washer_fluid_level;
    p[13] = b.brake_fluid_level;
    p[14] = b.oil_pressure_warn;
    p
}

fn decode_body_lighting_wipers_event(
    payload: &[u8],
) -> Result<BodyLightingWipersEvent, ProtocolError> {
    if payload.len() < 24 {
        return Err(ProtocolError::Truncated);
    }
    Ok(BodyLightingWipersEvent {
        valid_mask: read_u32_le(payload, 0)?,
        doors_ajar_mask: payload[4],
        turn_hazard_mask: payload[5],
        exterior_lamp_mask: payload[6],
        headlight_mode: payload[7],
        rls_headlight_req: payload[8],
        front_wiper_state: payload[9],
        rls_wiper_req: payload[10],
        rear_wiper_active: payload[11],
        washer_fluid_level: payload[12],
        brake_fluid_level: payload[13],
        oil_pressure_warn: payload[14],
    })
}

fn encode_safety_adas_event(s: &SafetyAdasEvent) -> [u8; 32] {
    let mut p = [0u8; 32];
    p[0..4].copy_from_slice(&s.valid_mask.to_le_bytes());
    p[4] = s.occupant_flags;
    p[5] = s.rcm_ril_req;
    p[6] = s.ocs_status;
    p[7] = s.pad_ind;
    p[8] = s.bsm_warn_left;
    p[9] = s.bsm_warn_right;
    p[10] = s.bsm_status;
    p[11] = s.rcta_status;
    p[12] = s.bsm_rcta_flags;
    p[13] = s.tpms_lamp;
    p[14] = s.tpms_display;
    p[15] = s.tpms_buzzer;
    p[16] = s.dsc_active_flags;
    p[17] = s.abs_lamp;
    p[18] = s.slip_lamp;
    p[19] = s.scbs_status;
    p[20..23].copy_from_slice(&s.adas_lamps_acc_ldw_hbc);
    p[23] = s.adas_fault_flags;
    p
}

fn decode_safety_adas_event(payload: &[u8]) -> Result<SafetyAdasEvent, ProtocolError> {
    if payload.len() < 32 {
        return Err(ProtocolError::Truncated);
    }
    Ok(SafetyAdasEvent {
        valid_mask: read_u32_le(payload, 0)?,
        occupant_flags: payload[4],
        rcm_ril_req: payload[5],
        ocs_status: payload[6],
        pad_ind: payload[7],
        bsm_warn_left: payload[8],
        bsm_warn_right: payload[9],
        bsm_status: payload[10],
        rcta_status: payload[11],
        bsm_rcta_flags: payload[12],
        tpms_lamp: payload[13],
        tpms_display: payload[14],
        tpms_buzzer: payload[15],
        dsc_active_flags: payload[16],
        abs_lamp: payload[17],
        slip_lamp: payload[18],
        scbs_status: payload[19],
        adas_lamps_acc_ldw_hbc: [payload[20], payload[21], payload[22]],
        adas_fault_flags: payload[23],
    })
}

fn encode_vehicle_clock_event(vc: &VehicleClockEvent) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0..8].copy_from_slice(&vc.observed_mono_ms.to_le_bytes());
    p[8..12].copy_from_slice(&vc.global_real_time_ds.to_le_bytes());
    p[12..14].copy_from_slice(&vc.ig_on_timer_s.to_le_bytes());
    p[14] = vc.flags;
    p[15] = vc.power_mode_raw;
    p
}

fn decode_vehicle_clock_event(payload: &[u8]) -> Result<VehicleClockEvent, ProtocolError> {
    if payload.len() < 16 {
        return Err(ProtocolError::Truncated);
    }
    Ok(VehicleClockEvent {
        observed_mono_ms: read_u64_le(payload, 0)?,
        global_real_time_ds: read_u32_le(payload, 8)?,
        ig_on_timer_s: read_u16_le(payload, 12)?,
        flags: payload[14],
        power_mode_raw: payload[15],
    })
}

fn encode_hud_status_event(h: &HudStatusEvent) -> [u8; 12] {
    let mut p = [0u8; 12];
    p[0..4].copy_from_slice(&h.valid_mask.to_le_bytes());
    p[4] = h.equipped;
    p[5] = h.active;
    p[6] = h.hud_type;
    p[7] = h.owner;
    p[8] = h.tsr_status;
    p[9] = h.tsr_mode;
    p
}

fn decode_hud_status_event(payload: &[u8]) -> Result<HudStatusEvent, ProtocolError> {
    if payload.len() < 12 {
        return Err(ProtocolError::Truncated);
    }
    Ok(HudStatusEvent {
        valid_mask: read_u32_le(payload, 0)?,
        equipped: payload[4],
        active: payload[5],
        hud_type: payload[6],
        owner: payload[7],
        tsr_status: payload[8],
        tsr_mode: payload[9],
    })
}

fn encode_vehicle_warnings_event(w: &VehicleWarningsEvent) -> [u8; 24] {
    let mut p = [0u8; 24];
    p[0..8].copy_from_slice(&w.warning_bits_lo.to_le_bytes());
    p[8..12].copy_from_slice(&w.valid_mask.to_le_bytes());
    p[12] = w.tpms_state_raw;
    p[13] = w.coolant_warn_raw;
    p[14] = w.epb_disp_raw;
    p
}

fn decode_vehicle_warnings_event(payload: &[u8]) -> Result<VehicleWarningsEvent, ProtocolError> {
    if payload.len() < 24 {
        return Err(ProtocolError::Truncated);
    }
    Ok(VehicleWarningsEvent {
        warning_bits_lo: read_u64_le(payload, 0)?,
        valid_mask: read_u32_le(payload, 8)?,
        tpms_state_raw: payload[12],
        coolant_warn_raw: payload[13],
        epb_disp_raw: payload[14],
    })
}

fn encode_maintenance_event(m: &MaintenanceEvent) -> [u8; 24] {
    let mut p = [0u8; 24];
    p[0..4].copy_from_slice(&m.valid_mask.to_le_bytes());
    p[4] = m.oil_deterioration_pct;
    p[5] = m.oil_deterioration_warn;
    p[6] = m.oil_deterioration_active;
    p[7] = m.oil_deterioration_reset_echo;
    p[8] = m.oil_level_monitor;
    p[9] = m.oil_level_sens_warn;
    p[10] = m.maint_wrench_active;
    p[11] = m.fuel_type;
    p[12] = m.ols_variant;
    p
}

fn decode_maintenance_event(payload: &[u8]) -> Result<MaintenanceEvent, ProtocolError> {
    if payload.len() < 24 {
        return Err(ProtocolError::Truncated);
    }
    Ok(MaintenanceEvent {
        valid_mask: read_u32_le(payload, 0)?,
        oil_deterioration_pct: payload[4],
        oil_deterioration_warn: payload[5],
        oil_deterioration_active: payload[6],
        oil_deterioration_reset_echo: payload[7],
        oil_level_monitor: payload[8],
        oil_level_sens_warn: payload[9],
        maint_wrench_active: payload[10],
        fuel_type: payload[11],
        ols_variant: payload[12],
    })
}

fn encode_maintenance_action(act: &MaintenanceAction) -> [u8; 8] {
    let mut p = [0u8; 8];
    p[0] = act.action;
    p[1] = act.value_u8;
    p[4..8].copy_from_slice(&act.distance_u32.to_le_bytes());
    p
}

fn decode_maintenance_action(payload: &[u8]) -> Result<MaintenanceAction, ProtocolError> {
    if payload.len() < 8 {
        return Err(ProtocolError::Truncated);
    }
    Ok(MaintenanceAction {
        action: payload[0],
        value_u8: payload[1],
        distance_u32: read_u32_le(payload, 4)?,
    })
}

fn encode_gnss_fix(fix: &GnssFixObservation) -> Result<Vec<u8>, ProtocolError> {
    if fix.nmea_sentences.len() > MAX_GNSS_NMEA_SENTENCES {
        return Err(ProtocolError::InvalidField("gnss.nmea_sentences"));
    }
    if let (Some(lat), Some(lon)) = (fix.lat_e7, fix.lon_e7) {
        if !(-900_000_000..=900_000_000).contains(&lat) {
            return Err(ProtocolError::InvalidField("gnss.lat_e7"));
        }
        if !(-1_800_000_000..=1_800_000_000).contains(&lon) {
            return Err(ProtocolError::InvalidField("gnss.lon_e7"));
        }
    }
    if let Some(hdg) = fix.heading_mdeg {
        if hdg > 360_000 {
            return Err(ProtocolError::InvalidField("gnss.heading_mdeg"));
        }
    }
    let mut p = Vec::with_capacity(48 + fix.nmea_sentences.len() * 88);
    let mut fixed = [0u8; 48];
    fixed[0..8].copy_from_slice(&fix.observed_mono_ms.to_le_bytes());
    if let Some(utc) = fix.utc_ms {
        fixed[8..16].copy_from_slice(&utc.to_le_bytes());
    }
    fixed[16..20].copy_from_slice(&fix.valid_mask().to_le_bytes());
    if let (Some(lat), Some(lon)) = (fix.lat_e7, fix.lon_e7) {
        fixed[20..24].copy_from_slice(&lat.to_le_bytes());
        fixed[24..28].copy_from_slice(&lon.to_le_bytes());
    }
    if let Some(alt) = fix.alt_mm {
        fixed[28..32].copy_from_slice(&alt.to_le_bytes());
    }
    if let Some(geoid) = fix.geoid_sep_mm {
        fixed[32..36].copy_from_slice(&geoid.to_le_bytes());
    }
    if let Some(spd) = fix.speed_cm_s {
        fixed[36..40].copy_from_slice(&spd.to_le_bytes());
    }
    if let Some(hdg) = fix.heading_mdeg {
        fixed[40..44].copy_from_slice(&hdg.to_le_bytes());
    }
    if let Some(hdop) = fix.hdop_e2 {
        fixed[44..46].copy_from_slice(&hdop.to_le_bytes());
    }
    fixed[46] = fix.fix_quality as u8;
    fixed[47] = fix.satellites;
    p.extend_from_slice(&fixed);

    for sentence in &fix.nmea_sentences {
        if !is_valid_gnss_nmea_sentence(sentence) {
            return Err(ProtocolError::InvalidField("gnss.nmea_sentence"));
        }
        push_tlv_str(&mut p, tlv_tags::NMEA_SENTENCE, sentence)?;
    }
    Ok(p)
}

fn decode_gnss_fix(payload: &[u8]) -> Result<GnssFixObservation, ProtocolError> {
    if payload.len() < 48 {
        return Err(ProtocolError::Truncated);
    }
    let observed_mono_ms = read_u64_le(payload, 0)?;
    let mask = read_u32_le(payload, 16)?;
    let utc_ms = ((mask & GNSS_VALID_UTC) != 0)
        .then(|| read_i64_le(payload, 8))
        .transpose()?;
    let (lat_e7, lon_e7) = if (mask & GNSS_VALID_POS) != 0 {
        let lat = read_i32_le(payload, 20)?;
        let lon = read_i32_le(payload, 24)?;
        if !(-900_000_000..=900_000_000).contains(&lat) {
            return Err(ProtocolError::InvalidField("gnss.lat_e7"));
        }
        if !(-1_800_000_000..=1_800_000_000).contains(&lon) {
            return Err(ProtocolError::InvalidField("gnss.lon_e7"));
        }
        (Some(lat), Some(lon))
    } else {
        (None, None)
    };
    let alt_mm = ((mask & GNSS_VALID_ALT) != 0)
        .then(|| read_i32_le(payload, 28))
        .transpose()?;
    let geoid_sep_mm = ((mask & GNSS_VALID_GEOID) != 0)
        .then(|| read_i32_le(payload, 32))
        .transpose()?;
    let speed_cm_s = ((mask & GNSS_VALID_SPEED) != 0)
        .then(|| read_u32_le(payload, 36))
        .transpose()?;
    let heading_mdeg = if (mask & GNSS_VALID_HEADING) != 0 {
        let hdg = read_u32_le(payload, 40)?;
        if hdg > 360_000 {
            return Err(ProtocolError::InvalidField("gnss.heading_mdeg"));
        }
        Some(hdg)
    } else {
        None
    };
    let hdop_e2 = ((mask & GNSS_VALID_HDOP) != 0)
        .then(|| read_u16_le(payload, 44))
        .transpose()?;
    let fix_quality = GnssFixQuality::try_from(payload[46])
        .map_err(|_| ProtocolError::InvalidField("gnss.fix_quality"))?;
    let satellites = payload[47];

    let mut nmea_sentences = Vec::new();
    for item in TlvIter::new(&payload[48..]) {
        let (tag, val) = item?;
        if tag == tlv_tags::NMEA_SENTENCE {
            if nmea_sentences.len() >= MAX_GNSS_NMEA_SENTENCES {
                return Err(ProtocolError::InvalidField("gnss.nmea_sentences"));
            }
            let s = tlv_as_str(val)?;
            if !is_valid_gnss_nmea_sentence(s) {
                return Err(ProtocolError::InvalidField("gnss.nmea_sentence"));
            }
            nmea_sentences.push(s.to_owned());
        }
    }

    Ok(GnssFixObservation {
        observed_mono_ms,
        utc_ms,
        fix_quality,
        satellites,
        lat_e7,
        lon_e7,
        alt_mm,
        geoid_sep_mm,
        speed_cm_s,
        heading_mdeg,
        hdop_e2,
        nmea_sentences,
    })
}

fn finish_frame(
    op: HalOpcode,
    flags: u16,
    status: u16,
    id: u32,
    payload: &[u8],
) -> Result<Vec<u8>, ProtocolError> {
    if payload.len() > MAX_HAL_PAYLOAD_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_HAL_PAYLOAD_BYTES,
            actual: payload.len(),
        });
    }
    let hdr = MzdHalHdr::new(op as u16, flags, status, id, payload.len() as u32);
    let mut out = Vec::with_capacity(MZD_HAL_HDR_SIZE + payload.len());
    out.extend_from_slice(&hdr.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

fn encode_setting_payload(
    key_id: VehicleSettingKey,
    key: &str,
    value: VehicleSettingValue,
) -> Result<Vec<u8>, ProtocolError> {
    let resolved_id = if key_id != VehicleSettingKey::Custom {
        key_id
    } else {
        VehicleSettingKey::from_key_str(key)
    };
    let resolved_key = if !key.is_empty() {
        key
    } else {
        resolved_id.as_str()
    };
    let mut p = Vec::with_capacity(16 + resolved_key.len());
    let (kind, raw_val) = match value {
        VehicleSettingValue::Bool(b) => (0u8, i32::from(b)),
        VehicleSettingValue::Int(i) => (1u8, i),
    };
    let id_bytes = (resolved_id as u16).to_le_bytes();
    p.extend_from_slice(&[kind, 0, id_bytes[0], id_bytes[1]]);
    p.extend_from_slice(&raw_val.to_le_bytes());
    if !resolved_key.is_empty() {
        push_tlv_str(&mut p, tlv_tags::SETTING_KEY, resolved_key)?;
    }
    Ok(p)
}

fn decode_setting_payload(
    payload: &[u8],
) -> Result<(VehicleSettingKey, String, VehicleSettingValue), ProtocolError> {
    if payload.len() < 8 {
        return Err(ProtocolError::Truncated);
    }
    let kind = payload[0];
    let raw_key_id = read_u16_le(payload, 2)?;
    let mut key_id = VehicleSettingKey::try_from(raw_key_id)
        .map_err(|_| ProtocolError::InvalidField("setting_key_id"))?;
    let raw_val = read_i32_le(payload, 4)?;
    let value = match kind {
        0 => VehicleSettingValue::Bool(raw_val != 0),
        1 => VehicleSettingValue::Int(raw_val),
        _ => return Err(ProtocolError::InvalidField("setting_value_kind")),
    };
    let mut key = None;
    for item in TlvIter::new(&payload[8..]) {
        let (tag, val) = item?;
        if tag == tlv_tags::SETTING_KEY {
            key = Some(tlv_as_str(val)?.to_owned());
        }
    }
    let key = match key {
        Some(k) => {
            if key_id == VehicleSettingKey::Custom {
                key_id = VehicleSettingKey::from_key_str(&k);
            }
            k
        }
        None if key_id != VehicleSettingKey::Custom => key_id.as_str().to_owned(),
        None => return Err(ProtocolError::InvalidField("setting_key")),
    };
    Ok((key_id, key, value))
}

impl HalFrame {
    /// Encode this frame into exact wire bytes: `[MzdHalHdr (16 B) || payload]`.
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        match self {
            Self::Hello(h) => encode_hello(h),
            Self::Event(ev) => encode_event(ev),
            Self::Command { id, want_ack, cmd } => encode_command(*id, *want_ack, cmd),
            Self::Ack { id, ack } => encode_ack(*id, ack),
        }
    }

    /// Decode a complete binary wire frame (`[MzdHalHdr (16 B) || payload]`).
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() < MZD_HAL_HDR_SIZE {
            return Err(ProtocolError::Truncated);
        }
        let raw_hdr: [u8; MZD_HAL_HDR_SIZE] = bytes[..MZD_HAL_HDR_SIZE]
            .try_into()
            .map_err(|_| ProtocolError::Truncated)?;
        let hdr = MzdHalHdr::from_le_bytes(&raw_hdr);
        if hdr.magic_ver != MZD_HAL_MAGIC_VER {
            return Err(ProtocolError::BadMagic {
                expected: MZD_HAL_MAGIC_VER,
                actual: hdr.magic_ver,
            });
        }
        let plen = hdr.payload_len as usize;
        if plen > MAX_HAL_PAYLOAD_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                max: MAX_HAL_PAYLOAD_BYTES,
                actual: plen,
            });
        }
        if bytes.len() != MZD_HAL_HDR_SIZE + plen {
            return Err(ProtocolError::Truncated);
        }
        Self::decode_parts(hdr, &bytes[MZD_HAL_HDR_SIZE..])
    }

    /// Decode using an already-validated header and exact payload slice.
    pub fn decode_parts(hdr: MzdHalHdr, payload: &[u8]) -> Result<Self, ProtocolError> {
        if hdr.magic_ver != MZD_HAL_MAGIC_VER {
            return Err(ProtocolError::BadMagic {
                expected: MZD_HAL_MAGIC_VER,
                actual: hdr.magic_ver,
            });
        }
        if payload.len() != hdr.payload_len as usize {
            return Err(ProtocolError::Truncated);
        }
        if payload.len() > MAX_HAL_PAYLOAD_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                max: MAX_HAL_PAYLOAD_BYTES,
                actual: payload.len(),
            });
        }
        let op = HalOpcode::try_from(hdr.op).map_err(ProtocolError::UnknownOpcode)?;
        match op {
            HalOpcode::EvtHello => Ok(Self::Hello(Box::new(decode_hello(payload)?))),
            HalOpcode::Ack => Ok(Self::Ack {
                id: hdr.id,
                ack: decode_ack(hdr, payload)?,
            }),
            HalOpcode::EvtReverse
            | HalOpcode::EvtCamera
            | HalOpcode::EvtAudio
            | HalOpcode::EvtDisplay
            | HalOpcode::EvtPower
            | HalOpcode::EvtDoorUnlockWake
            | HalOpcode::EvtShutdownRequested
            | HalOpcode::EvtWatchdogHeartbeat
            | HalOpcode::EvtVehicle
            | HalOpcode::EvtTuner
            | HalOpcode::EvtBluetooth
            | HalOpcode::EvtBtSspRequest
            | HalOpcode::EvtBtSspCleared
            | HalOpcode::EvtVehicleSetting
            | HalOpcode::EvtLifecycle
            | HalOpcode::EvtVolumeUi
            | HalOpcode::EvtYieldDrmMaster
            | HalOpcode::EvtFlightRecorder
            | HalOpcode::EvtTimeObservation
            | HalOpcode::EvtUsbBundleReady
            | HalOpcode::EvtPowertrain
            | HalOpcode::EvtGnssFix
            | HalOpcode::EvtVehicleCapabilities
            | HalOpcode::EvtKeylessAndDriver
            | HalOpcode::EvtBodyLightingWipers
            | HalOpcode::EvtSafetyAndAdas
            | HalOpcode::EvtParkingSensors
            | HalOpcode::EvtVehicleDynamics
            | HalOpcode::EvtEnergyEconomy
            | HalOpcode::EvtHudStatus
            | HalOpcode::EvtMaintenance
            | HalOpcode::EvtVehicleWarnings
            | HalOpcode::EvtVehicleClock => Ok(Self::Event(decode_event(op, payload)?)),
            _ => Ok(Self::Command {
                id: hdr.id,
                want_ack: (hdr.flags & HalFlags::WANT_ACK) != 0,
                cmd: decode_command(op, payload)?,
            }),
        }
    }
}

fn encode_hello(h: &HalHello) -> Result<Vec<u8>, ProtocolError> {
    let mut p = Vec::with_capacity(160);
    p.extend_from_slice(&h.display[0].to_le_bytes());
    p.extend_from_slice(&h.display[1].to_le_bytes());
    let mut caps = 0u32;
    if h.has_backup_camera {
        caps |= 1 << 0;
    }
    if h.has_carplay {
        caps |= 1 << 1;
    }
    if h.has_tuner {
        caps |= 1 << 2;
    }
    if h.hud_live_tx_enabled {
        caps |= 1 << 3;
    }
    if h.bose_amp {
        caps |= 1 << 4;
    }
    if h.has_hud {
        caps |= 1 << 5;
    }
    p.extend_from_slice(&caps.to_le_bytes());
    p.push(h.hud_support as u8);
    p.push(h.max_volume);
    p.push(h.guest_storage.backing as u8);
    p.push(h.region as u8);
    p.extend_from_slice(&h.verified_eq_mask.to_le_bytes());
    p.extend_from_slice(&h.guest_storage.quota_bytes.to_le_bytes());
    p.extend_from_slice(&h.boot1_bytes.to_le_bytes());
    p.extend_from_slice(&h.verified_bcm_mask.to_le_bytes());
    p.extend_from_slice(&0u32.to_le_bytes()); // _reserved (aligns fixed header to 40 bytes)

    push_tlv_str(&mut p, tlv_tags::BOARD_ID, &h.board_id)?;
    push_tlv_str(&mut p, tlv_tags::GUEST_STORAGE_PATH, &h.guest_storage.path)?;

    for eq in &h.audio_eq {
        let entry = [
            eq.param as u8,
            eq.support as u8,
            eq.min as u8,
            eq.max as u8,
            eq.default as u8,
            u8::from(eq.live_tx),
            0,
            0,
        ];
        push_tlv(&mut p, tlv_tags::AUDIO_EQ_DESC, &entry)?;
    }

    for vs in &h.vehicle_settings {
        let resolved_id = if vs.key_id != VehicleSettingKey::Custom {
            vs.key_id
        } else {
            VehicleSettingKey::from_key_str(&vs.key)
        };
        let resolved_key = if !vs.key.is_empty() {
            vs.key.as_str()
        } else {
            resolved_id.as_str()
        };
        let id_bytes = (resolved_id as u16).to_le_bytes();
        let mut entry = Vec::with_capacity(8 + resolved_key.len());
        entry.push(vs.support as u8);
        entry.push(vs.value_kind);
        entry.push(u8::from(vs.live_tx));
        entry.push(0);
        entry.extend_from_slice(&id_bytes);
        entry.extend_from_slice(&[0, 0]);
        entry.extend_from_slice(resolved_key.as_bytes());
        push_tlv(&mut p, tlv_tags::VEH_SETTING_DESC, &entry)?;
    }

    finish_frame(HalOpcode::EvtHello, HalFlags::EVENT, 0, 0, &p)
}

fn decode_hello(payload: &[u8]) -> Result<HalHello, ProtocolError> {
    if payload.len() < 40 {
        return Err(ProtocolError::Truncated);
    }
    let display = [read_u16_le(payload, 0)?, read_u16_le(payload, 2)?];
    let caps = read_u32_le(payload, 4)?;
    let hud_support = CapabilitySupport::try_from(payload[8])
        .map_err(|_| ProtocolError::InvalidField("hud_support"))?;
    let max_volume = payload[9];
    let backing = GuestStorageBacking::try_from(payload[10])
        .map_err(|_| ProtocolError::InvalidField("storage_backing"))?;
    let region =
        VehicleRegion::try_from(payload[11]).map_err(|_| ProtocolError::InvalidField("region"))?;
    let verified_eq_mask = read_u32_le(payload, 12)?;
    let quota_bytes = read_u64_le(payload, 16)?;
    let boot1_bytes = read_u64_le(payload, 24)?;
    let verified_bcm_mask = read_u32_le(payload, 32)?;

    let mut board_id = String::new();
    let mut storage_path = String::new();
    let mut audio_eq = Vec::new();
    let mut vehicle_settings = Vec::new();

    for item in TlvIter::new(&payload[40..]) {
        let (tag, val) = item?;
        match tag {
            tlv_tags::BOARD_ID => board_id = tlv_as_str(val)?.to_owned(),
            tlv_tags::GUEST_STORAGE_PATH => storage_path = tlv_as_str(val)?.to_owned(),
            tlv_tags::AUDIO_EQ_DESC => {
                if val.len() < 6 {
                    return Err(ProtocolError::Truncated);
                }
                audio_eq.push(AudioEqDescriptor {
                    param: AudioEqParam::try_from(val[0])
                        .map_err(|_| ProtocolError::InvalidField("audio_eq.param"))?,
                    support: CapabilitySupport::try_from(val[1])
                        .map_err(|_| ProtocolError::InvalidField("audio_eq.support"))?,
                    min: val[2] as i8,
                    max: val[3] as i8,
                    default: val[4] as i8,
                    live_tx: val[5] != 0,
                });
            }
            tlv_tags::VEH_SETTING_DESC => {
                if val.len() < 8 {
                    return Err(ProtocolError::Truncated);
                }
                let raw_id = u16::from_le_bytes([val[4], val[5]]);
                let mut key_id = VehicleSettingKey::try_from(raw_id)
                    .map_err(|_| ProtocolError::InvalidField("veh_setting.key_id"))?;
                let raw_key = tlv_as_str(&val[8..])?;
                let key = if !raw_key.is_empty() {
                    if key_id == VehicleSettingKey::Custom {
                        key_id = VehicleSettingKey::from_key_str(raw_key);
                    }
                    raw_key.to_owned()
                } else {
                    key_id.as_str().to_owned()
                };
                vehicle_settings.push(VehicleSettingDescriptor {
                    key_id,
                    support: CapabilitySupport::try_from(val[0])
                        .map_err(|_| ProtocolError::InvalidField("veh_setting.support"))?,
                    value_kind: val[1],
                    live_tx: val[2] != 0,
                    key,
                });
            }
            _ => {} // Unknown v1 additive TLV tag skipped cleanly.
        }
    }

    Ok(HalHello {
        board_id,
        display,
        has_backup_camera: (caps & (1 << 0)) != 0,
        has_carplay: (caps & (1 << 1)) != 0,
        has_tuner: (caps & (1 << 2)) != 0,
        has_hud: (caps & (1 << 5)) != 0,
        hud_support,
        hud_live_tx_enabled: (caps & (1 << 3)) != 0,
        bose_amp: (caps & (1 << 4)) != 0,
        max_volume,
        region,
        boot1_bytes,
        verified_eq_mask,
        verified_bcm_mask,
        audio_eq,
        vehicle_settings,
        guest_storage: GuestStorageInfo {
            path: storage_path,
            backing,
            quota_bytes,
        },
    })
}

fn encode_ack(id: u32, ack: &HalAck) -> Result<Vec<u8>, ProtocolError> {
    let mut flags = HalFlags::ACK;
    if ack.persisted {
        flags |= HalFlags::PERSISTED;
    }
    let mut p = Vec::new();
    if !ack.detail.is_empty() {
        push_tlv_str(&mut p, tlv_tags::DETAIL_TEXT, &ack.detail)?;
    }
    finish_frame(HalOpcode::Ack, flags, ack.status as u16, id, &p)
}

fn decode_ack(hdr: MzdHalHdr, payload: &[u8]) -> Result<HalAck, ProtocolError> {
    let status =
        AckStatus::try_from(hdr.status).map_err(|_| ProtocolError::InvalidField("ack.status"))?;
    let mut detail = String::new();
    for item in TlvIter::new(payload) {
        let (tag, val) = item?;
        if tag == tlv_tags::DETAIL_TEXT {
            detail = tlv_as_str(val)?.to_owned();
        }
    }
    Ok(HalAck {
        status,
        detail,
        persisted: (hdr.flags & HalFlags::PERSISTED) != 0,
    })
}

fn encode_event(ev: &HalEvent) -> Result<Vec<u8>, ProtocolError> {
    match ev {
        HalEvent::Reverse { engaged, source } => {
            let p = [u8::from(*engaged), *source as u8, 0, 0];
            finish_frame(HalOpcode::EvtReverse, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::Camera {
            signal,
            standard,
            power_good,
        } => {
            let p = [*signal as u8, *standard as u8, u8::from(*power_good), 0];
            finish_frame(HalOpcode::EvtCamera, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::Audio {
            active_stream,
            latched_stream,
            volume,
            media_volume,
            nav_volume,
            call_volume,
            max_volume,
            muted,
            ducked,
            mic_enabled,
            bose_amp,
            eq,
        } => {
            let mut flags = 0u8;
            if *muted {
                flags |= 1 << 0;
            }
            if *ducked {
                flags |= 1 << 1;
            }
            if *mic_enabled {
                flags |= 1 << 2;
            }
            if *bose_amp {
                flags |= 1 << 3;
            }
            let mut p = Vec::with_capacity(12 + eq.len() * 8);
            p.extend_from_slice(&[
                *active_stream as u8,
                *latched_stream as u8,
                *volume,
                *media_volume,
                *nav_volume,
                *call_volume,
                *max_volume,
                flags,
                0,
                0,
                0,
                0,
            ]);
            for (&param, &val) in eq {
                push_tlv(&mut p, tlv_tags::EQ_ENTRY, &[param as u8, val as u8, 0, 0])?;
            }
            finish_frame(HalOpcode::EvtAudio, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::Display {
            backlight_pct,
            scrim_alpha,
            night_mode,
            screen_off,
            drm_failover,
            reverse_override,
            last_wake,
        } => {
            let mut flags = 0u8;
            if *night_mode {
                flags |= 1 << 0;
            }
            if *screen_off {
                flags |= 1 << 1;
            }
            if *drm_failover {
                flags |= 1 << 2;
            }
            if *reverse_override {
                flags |= 1 << 3;
            }
            let mut p = Vec::with_capacity(24);
            p.extend_from_slice(&[*backlight_pct, *scrim_alpha, flags, 0, 0, 0, 0, 0]);
            if let Some(wake) = last_wake {
                push_tlv_str(&mut p, tlv_tags::LAST_WAKE, wake)?;
            }
            finish_frame(HalOpcode::EvtDisplay, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::Power {
            acc_on,
            ignition,
            battery_mv,
            prewake_active,
            stealth_dark,
            quiescing,
            power_hold_active,
            battery_fresh,
            power_phase,
        } => {
            let mut flags = 0u8;
            if *acc_on {
                flags |= 1 << 0;
            }
            if *prewake_active {
                flags |= 1 << 1;
            }
            if *stealth_dark {
                flags |= 1 << 2;
            }
            if *quiescing {
                flags |= 1 << 3;
            }
            if *power_hold_active {
                flags |= 1 << 4;
            }
            if *battery_fresh {
                flags |= 1 << 5;
            }
            let batt = battery_mv.unwrap_or(0).to_le_bytes();
            let p = [
                *ignition as u8,
                flags,
                batt[0],
                batt[1],
                *power_phase as u8,
                0,
                0,
                0,
            ];
            finish_frame(HalOpcode::EvtPower, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::DoorUnlockWake => {
            finish_frame(HalOpcode::EvtDoorUnlockWake, HalFlags::EVENT, 0, 0, &[])
        }
        HalEvent::ShutdownRequested {
            reason,
            deadline_ms,
        } => {
            let mut p = [0u8; 8];
            p[0] = *reason as u8;
            p[4..8].copy_from_slice(&deadline_ms.to_le_bytes());
            finish_frame(HalOpcode::EvtShutdownRequested, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::WatchdogHeartbeat { seq, uptime_ms } => {
            let mut p = [0u8; 16];
            p[0..4].copy_from_slice(&seq.to_le_bytes());
            p[8..16].copy_from_slice(&uptime_ms.to_le_bytes());
            finish_frame(HalOpcode::EvtWatchdogHeartbeat, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::Vehicle {
            speed_kph_x10,
            gear,
            parking_brake,
            steering_deg_x10,
            night_mode,
            dimmer_level,
        } => {
            let mut flags = 0u8;
            if *parking_brake {
                flags |= 1 << 0;
            }
            if *night_mode {
                flags |= 1 << 1;
            }
            let mut p = [0u8; 12];
            p[0..2].copy_from_slice(&speed_kph_x10.to_le_bytes());
            p[2..4].copy_from_slice(&steering_deg_x10.to_le_bytes());
            p[4] = *gear as u8;
            p[5] = *dimmer_level;
            p[6] = flags;
            finish_frame(HalOpcode::EvtVehicle, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::Tuner {
            band,
            freq_khz,
            station,
            radio_text,
            pty,
            stereo,
            signal,
            hd_subchannel,
        } => {
            let mut p = Vec::with_capacity(64);
            p.extend_from_slice(&freq_khz.to_le_bytes());
            p.push(*band as u8);
            p.push(*signal);
            p.push(hd_subchannel.unwrap_or(0xFF));
            p.push(u8::from(*stereo));
            p.extend_from_slice(&[0, 0, 0, 0]);
            if let Some(s) = station {
                push_tlv_str(&mut p, tlv_tags::STATION_NAME, s)?;
            }
            if let Some(s) = radio_text {
                push_tlv_str(&mut p, tlv_tags::RADIO_TEXT, s)?;
            }
            if let Some(s) = pty {
                push_tlv_str(&mut p, tlv_tags::PTY_TEXT, s)?;
            }
            finish_frame(HalOpcode::EvtTuner, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::Bluetooth {
            adapter_name,
            discoverable,
            remaining_s,
            pairable,
            bt_ready,
            devices,
            fault,
        } => {
            let mut flags = 0u8;
            if *discoverable {
                flags |= BT_FLAG_DISCOVERABLE;
            }
            if *pairable {
                flags |= BT_FLAG_PAIRABLE;
            }
            if *bt_ready {
                flags |= BT_FLAG_READY;
            }
            let mut p = Vec::with_capacity(64);
            p.extend_from_slice(&remaining_s.to_le_bytes());
            p.push(flags);
            p.push(0);
            p.extend_from_slice(&[0, 0, 0, 0]);
            push_tlv_str(&mut p, tlv_tags::BT_ADAPTER_NAME, adapter_name)?;
            for dev in devices {
                push_bt_device_tlv(&mut p, dev)?;
            }
            if let Some(f) = fault {
                push_tlv_str(&mut p, tlv_tags::BT_FAULT, f)?;
            }
            finish_frame(HalOpcode::EvtBluetooth, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::BtSspRequest {
            address,
            name,
            passkey,
        } => {
            let mut p = Vec::with_capacity(48);
            p.extend_from_slice(&passkey.to_le_bytes());
            push_tlv_str(&mut p, tlv_tags::BT_ADDRESS, address)?;
            push_tlv_str(&mut p, tlv_tags::BT_NAME, name)?;
            finish_frame(HalOpcode::EvtBtSspRequest, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::BtSspCleared => {
            finish_frame(HalOpcode::EvtBtSspCleared, HalFlags::EVENT, 0, 0, &[])
        }
        HalEvent::VehicleSetting { key_id, key, value } => {
            let p = encode_setting_payload(*key_id, key, *value)?;
            finish_frame(HalOpcode::EvtVehicleSetting, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::Lifecycle {
            storage,
            can_reboot_stock,
            can_uninstall,
            usb_update_ready,
            first_boot_notice,
            interlock_block,
        } => {
            let mut flags = 0u8;
            if *can_reboot_stock {
                flags |= 1 << 0;
            }
            if *can_uninstall {
                flags |= 1 << 1;
            }
            if *usb_update_ready {
                flags |= 1 << 2;
            }
            if *first_boot_notice {
                flags |= 1 << 3;
            }
            let p = [*storage as u8, *interlock_block as u8, flags, 0, 0, 0, 0, 0];
            finish_frame(HalOpcode::EvtLifecycle, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::VolumeUi(ui) => {
            let p = [
                ui.display_stream as u8,
                ui.latched_stream as u8,
                ui.level,
                ui.max_level,
                u8::from(ui.music_muted),
                u8::from(ui.user_initiated),
                ui.event_origin as u8,
                0,
            ];
            finish_frame(HalOpcode::EvtVolumeUi, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::YieldDrmMaster {
            reason,
            deadline_ms,
        } => {
            let dl = deadline_ms.to_le_bytes();
            let p = [*reason as u8, 0, dl[0], dl[1]];
            finish_frame(HalOpcode::EvtYieldDrmMaster, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::FlightRecorder {
            chunk_index,
            total_chunks,
            total_entries,
            dropped_entries,
            text,
        } => {
            let mut p = Vec::with_capacity(16 + text.len());
            p.extend_from_slice(&chunk_index.to_le_bytes());
            p.extend_from_slice(&total_chunks.to_le_bytes());
            p.extend_from_slice(&total_entries.to_le_bytes());
            p.extend_from_slice(&dropped_entries.to_le_bytes());
            if !text.is_empty() {
                push_tlv_str(&mut p, tlv_tags::FLIGHT_LOG, text)?;
            }
            finish_frame(HalOpcode::EvtFlightRecorder, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::TimeObservation(obs) => {
            let p = encode_time_observation(obs);
            finish_frame(HalOpcode::EvtTimeObservation, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::UsbBundleReady(info) => {
            let p = encode_usb_bundle_info(info)?;
            finish_frame(HalOpcode::EvtUsbBundleReady, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::Powertrain(pt) => {
            let p = encode_powertrain_telemetry(pt);
            finish_frame(HalOpcode::EvtPowertrain, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::GnssFix(fix) => {
            let p = encode_gnss_fix(fix)?;
            finish_frame(HalOpcode::EvtGnssFix, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::VehicleCapabilities(caps) => {
            let p = encode_vehicle_capabilities_event(caps);
            finish_frame(HalOpcode::EvtVehicleCapabilities, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::KeylessAndDriver(k) => {
            let p = encode_keyless_driver_event(k);
            finish_frame(HalOpcode::EvtKeylessAndDriver, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::BodyLightingWipers(b) => {
            let p = encode_body_lighting_wipers_event(b);
            finish_frame(HalOpcode::EvtBodyLightingWipers, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::SafetyAndAdas(s) => {
            let p = encode_safety_adas_event(s);
            finish_frame(HalOpcode::EvtSafetyAndAdas, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::ParkingSensors(ps) => {
            let p = encode_parking_sensors_event(ps);
            finish_frame(HalOpcode::EvtParkingSensors, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::VehicleDynamics(d) => {
            let p = encode_vehicle_dynamics_event(d);
            finish_frame(HalOpcode::EvtVehicleDynamics, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::EnergyEconomy(eem) => {
            let p = encode_energy_economy(eem);
            finish_frame(HalOpcode::EvtEnergyEconomy, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::HudStatus(hud) => {
            let p = encode_hud_status_event(hud);
            finish_frame(HalOpcode::EvtHudStatus, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::Maintenance(maint) => {
            let p = encode_maintenance_event(maint);
            finish_frame(HalOpcode::EvtMaintenance, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::VehicleWarnings(warn) => {
            let p = encode_vehicle_warnings_event(warn);
            finish_frame(HalOpcode::EvtVehicleWarnings, HalFlags::EVENT, 0, 0, &p)
        }
        HalEvent::VehicleClock(vc) => {
            let p = encode_vehicle_clock_event(vc);
            finish_frame(HalOpcode::EvtVehicleClock, HalFlags::EVENT, 0, 0, &p)
        }
    }
}

fn decode_event(op: HalOpcode, payload: &[u8]) -> Result<HalEvent, ProtocolError> {
    match op {
        HalOpcode::EvtReverse => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalEvent::Reverse {
                engaged: payload[0] != 0,
                source: ReverseSource::try_from(payload[1])
                    .map_err(|_| ProtocolError::InvalidField("reverse.source"))?,
            })
        }
        HalOpcode::EvtCamera => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalEvent::Camera {
                signal: match payload[0] {
                    0 => CameraSignalState::Unknown,
                    1 => CameraSignalState::NoSignal,
                    2 => CameraSignalState::Locked,
                    _ => return Err(ProtocolError::InvalidField("camera.signal")),
                },
                standard: VideoStandard::try_from(payload[1])
                    .map_err(|_| ProtocolError::InvalidField("camera.standard"))?,
                power_good: payload[2] != 0,
            })
        }
        HalOpcode::EvtAudio => {
            if payload.len() < 12 {
                return Err(ProtocolError::Truncated);
            }
            let flags = payload[7];
            let mut eq = BTreeMap::new();
            for item in TlvIter::new(&payload[12..]) {
                let (tag, val) = item?;
                if tag == tlv_tags::EQ_ENTRY {
                    if val.len() < 2 {
                        return Err(ProtocolError::Truncated);
                    }
                    let param = AudioEqParam::try_from(val[0])
                        .map_err(|_| ProtocolError::InvalidField("audio.eq.param"))?;
                    eq.insert(param, val[1] as i8);
                }
            }
            Ok(HalEvent::Audio {
                active_stream: AudioStream::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("audio.active_stream"))?,
                latched_stream: AudioStream::try_from(payload[1])
                    .map_err(|_| ProtocolError::InvalidField("audio.latched_stream"))?,
                volume: payload[2],
                media_volume: payload[3],
                nav_volume: payload[4],
                call_volume: payload[5],
                max_volume: payload[6],
                muted: (flags & (1 << 0)) != 0,
                ducked: (flags & (1 << 1)) != 0,
                mic_enabled: (flags & (1 << 2)) != 0,
                bose_amp: (flags & (1 << 3)) != 0,
                eq,
            })
        }
        HalOpcode::EvtDisplay => {
            if payload.len() < 8 {
                return Err(ProtocolError::Truncated);
            }
            let flags = payload[2];
            let mut last_wake = None;
            for item in TlvIter::new(&payload[8..]) {
                let (tag, val) = item?;
                if tag == tlv_tags::LAST_WAKE {
                    last_wake = Some(tlv_as_str(val)?.to_owned());
                }
            }
            Ok(HalEvent::Display {
                backlight_pct: payload[0],
                scrim_alpha: payload[1],
                night_mode: (flags & (1 << 0)) != 0,
                screen_off: (flags & (1 << 1)) != 0,
                drm_failover: (flags & (1 << 2)) != 0,
                reverse_override: (flags & (1 << 3)) != 0,
                last_wake,
            })
        }
        HalOpcode::EvtPower => {
            if payload.len() < 8 {
                return Err(ProtocolError::Truncated);
            }
            let flags = payload[1];
            let batt_raw = read_u16_le(payload, 2)?;
            let battery_mv =
                (batt_raw > 0 && batt_raw <= crate::MAX_PLAUSIBLE_BATTERY_MV).then_some(batt_raw);
            let power_phase = PowerPhase::try_from(payload[4])
                .map_err(|_| ProtocolError::InvalidField("power.power_phase"))?;
            Ok(HalEvent::Power {
                ignition: IgnitionState::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("power.ignition"))?,
                acc_on: (flags & (1 << 0)) != 0,
                prewake_active: (flags & (1 << 1)) != 0,
                stealth_dark: (flags & (1 << 2)) != 0,
                quiescing: (flags & (1 << 3)) != 0,
                power_hold_active: (flags & (1 << 4)) != 0,
                battery_fresh: (flags & (1 << 5)) != 0,
                power_phase,
                battery_mv,
            })
        }
        HalOpcode::EvtDoorUnlockWake => Ok(HalEvent::DoorUnlockWake),
        HalOpcode::EvtShutdownRequested => {
            if payload.len() < 8 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalEvent::ShutdownRequested {
                reason: ShutdownReason::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("shutdown.reason"))?,
                deadline_ms: read_u32_le(payload, 4)?,
            })
        }
        HalOpcode::EvtWatchdogHeartbeat => {
            if payload.len() < 16 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalEvent::WatchdogHeartbeat {
                seq: read_u32_le(payload, 0)?,
                uptime_ms: read_u64_le(payload, 8)?,
            })
        }
        HalOpcode::EvtVehicle => {
            if payload.len() < 12 {
                return Err(ProtocolError::Truncated);
            }
            let flags = payload[6];
            Ok(HalEvent::Vehicle {
                speed_kph_x10: read_u16_le(payload, 0)?,
                steering_deg_x10: read_i16_le(payload, 2)?,
                gear: VehicleGear::try_from(payload[4])
                    .map_err(|_| ProtocolError::InvalidField("vehicle.gear"))?,
                dimmer_level: payload[5],
                parking_brake: (flags & (1 << 0)) != 0,
                night_mode: (flags & (1 << 1)) != 0,
            })
        }
        HalOpcode::EvtTuner => {
            if payload.len() < 12 {
                return Err(ProtocolError::Truncated);
            }
            let freq_khz = read_u32_le(payload, 0)?;
            let band = RadioBand::try_from(payload[4])
                .map_err(|_| ProtocolError::InvalidField("tuner.band"))?;
            let signal = payload[5];
            let hd_subchannel = (payload[6] != 0xFF).then_some(payload[6]);
            let stereo = (payload[7] & 1) != 0;

            let mut station = None;
            let mut radio_text = None;
            let mut pty = None;
            for item in TlvIter::new(&payload[12..]) {
                let (tag, val) = item?;
                match tag {
                    tlv_tags::STATION_NAME => station = Some(tlv_as_str(val)?.to_owned()),
                    tlv_tags::RADIO_TEXT => radio_text = Some(tlv_as_str(val)?.to_owned()),
                    tlv_tags::PTY_TEXT => pty = Some(tlv_as_str(val)?.to_owned()),
                    _ => {}
                }
            }
            Ok(HalEvent::Tuner {
                band,
                freq_khz,
                station,
                radio_text,
                pty,
                stereo,
                signal,
                hd_subchannel,
            })
        }
        HalOpcode::EvtBluetooth => {
            if payload.len() < 8 {
                return Err(ProtocolError::Truncated);
            }
            let remaining_s = read_u16_le(payload, 0)?;
            let flags = payload[2];
            let mut adapter_name = String::new();
            let mut devices = Vec::new();
            let mut fault = None;
            for item in TlvIter::new(&payload[8..]) {
                let (tag, val) = item?;
                match tag {
                    tlv_tags::BT_ADAPTER_NAME => adapter_name = tlv_as_str(val)?.to_owned(),
                    tlv_tags::BT_DEVICE => {
                        devices.push(decode_bt_device_tlv(val)?);
                    }
                    tlv_tags::BT_FAULT => fault = Some(tlv_as_str(val)?.to_owned()),
                    _ => {}
                }
            }
            Ok(HalEvent::Bluetooth {
                adapter_name,
                discoverable: (flags & BT_FLAG_DISCOVERABLE) != 0,
                remaining_s,
                pairable: (flags & BT_FLAG_PAIRABLE) != 0,
                bt_ready: (flags & BT_FLAG_READY) != 0,
                devices,
                fault,
            })
        }
        HalOpcode::EvtBtSspRequest => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            let passkey = read_u32_le(payload, 0)?;
            let mut address = String::new();
            let mut name = String::new();
            for item in TlvIter::new(&payload[4..]) {
                let (tag, val) = item?;
                match tag {
                    tlv_tags::BT_ADDRESS => address = tlv_as_str(val)?.to_owned(),
                    tlv_tags::BT_NAME => name = tlv_as_str(val)?.to_owned(),
                    _ => {}
                }
            }
            Ok(HalEvent::BtSspRequest {
                address,
                name,
                passkey,
            })
        }
        HalOpcode::EvtBtSspCleared => Ok(HalEvent::BtSspCleared),
        HalOpcode::EvtVehicleSetting => {
            let (key_id, key, value) = decode_setting_payload(payload)?;
            Ok(HalEvent::VehicleSetting { key_id, key, value })
        }
        HalOpcode::EvtLifecycle => {
            if payload.len() < 8 {
                return Err(ProtocolError::Truncated);
            }
            let flags = payload[2];
            Ok(HalEvent::Lifecycle {
                storage: GuestStorageBacking::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("lifecycle.storage"))?,
                interlock_block: InterlockBlock::try_from(payload[1])
                    .map_err(|_| ProtocolError::InvalidField("lifecycle.interlock_block"))?,
                can_reboot_stock: (flags & (1 << 0)) != 0,
                can_uninstall: (flags & (1 << 1)) != 0,
                usb_update_ready: (flags & (1 << 2)) != 0,
                first_boot_notice: (flags & (1 << 3)) != 0,
            })
        }
        HalOpcode::EvtVolumeUi => {
            if payload.len() < 8 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalEvent::VolumeUi(VolumeUiEvent {
                display_stream: AudioStream::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("volume_ui.display_stream"))?,
                latched_stream: AudioStream::try_from(payload[1])
                    .map_err(|_| ProtocolError::InvalidField("volume_ui.latched_stream"))?,
                level: payload[2],
                max_level: payload[3],
                music_muted: payload[4] != 0,
                user_initiated: payload[5] != 0,
                event_origin: VolumeEventOrigin::try_from(payload[6])
                    .map_err(|_| ProtocolError::InvalidField("volume_ui.event_origin"))?,
            }))
        }
        HalOpcode::EvtYieldDrmMaster => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("yield_drm.reason"))?,
                deadline_ms: read_u16_le(payload, 2)?,
            })
        }
        HalOpcode::EvtFlightRecorder => {
            if payload.len() < 12 {
                return Err(ProtocolError::Truncated);
            }
            let chunk_index = read_u16_le(payload, 0)?;
            let total_chunks = read_u16_le(payload, 2)?;
            let total_entries = read_u32_le(payload, 4)?;
            let dropped_entries = read_u32_le(payload, 8)?;
            let mut text = String::new();
            for item in TlvIter::new(&payload[12..]) {
                let (tag, val) = item?;
                if tag == tlv_tags::FLIGHT_LOG {
                    text = tlv_as_str(val)?.to_owned();
                }
            }
            Ok(HalEvent::FlightRecorder {
                chunk_index,
                total_chunks,
                total_entries,
                dropped_entries,
                text,
            })
        }
        HalOpcode::EvtTimeObservation => {
            Ok(HalEvent::TimeObservation(decode_time_observation(payload)?))
        }
        HalOpcode::EvtUsbBundleReady => {
            Ok(HalEvent::UsbBundleReady(decode_usb_bundle_info(payload)?))
        }
        HalOpcode::EvtPowertrain => Ok(HalEvent::Powertrain(decode_powertrain_telemetry(payload)?)),
        HalOpcode::EvtGnssFix => Ok(HalEvent::GnssFix(decode_gnss_fix(payload)?)),
        HalOpcode::EvtVehicleCapabilities => Ok(HalEvent::VehicleCapabilities(
            decode_vehicle_capabilities_event(payload)?,
        )),
        HalOpcode::EvtKeylessAndDriver => Ok(HalEvent::KeylessAndDriver(
            decode_keyless_driver_event(payload)?,
        )),
        HalOpcode::EvtBodyLightingWipers => Ok(HalEvent::BodyLightingWipers(
            decode_body_lighting_wipers_event(payload)?,
        )),
        HalOpcode::EvtSafetyAndAdas => {
            Ok(HalEvent::SafetyAndAdas(decode_safety_adas_event(payload)?))
        }
        HalOpcode::EvtParkingSensors => Ok(HalEvent::ParkingSensors(decode_parking_sensors_event(
            payload,
        )?)),
        HalOpcode::EvtVehicleDynamics => Ok(HalEvent::VehicleDynamics(
            decode_vehicle_dynamics_event(payload)?,
        )),
        HalOpcode::EvtEnergyEconomy => Ok(HalEvent::EnergyEconomy(decode_energy_economy(payload)?)),
        HalOpcode::EvtHudStatus => Ok(HalEvent::HudStatus(decode_hud_status_event(payload)?)),
        HalOpcode::EvtMaintenance => Ok(HalEvent::Maintenance(decode_maintenance_event(payload)?)),
        HalOpcode::EvtVehicleWarnings => Ok(HalEvent::VehicleWarnings(
            decode_vehicle_warnings_event(payload)?,
        )),
        HalOpcode::EvtVehicleClock => {
            Ok(HalEvent::VehicleClock(decode_vehicle_clock_event(payload)?))
        }
        other => Err(ProtocolError::UnknownOpcode(other as u16)),
    }
}

fn encode_command(id: u32, want_ack: bool, cmd: &HalCommand) -> Result<Vec<u8>, ProtocolError> {
    let flags = HalFlags::CMD | if want_ack { HalFlags::WANT_ACK } else { 0 };
    match cmd {
        HalCommand::SetVolume { level, stream } => {
            let s = stream.map_or(0xFF, |v| v as u8);
            finish_frame(HalOpcode::CmdSetVolume, flags, 0, id, &[*level, s, 0, 0])
        }
        HalCommand::AdjustVolume { delta } => finish_frame(
            HalOpcode::CmdAdjustVolume,
            flags,
            0,
            id,
            &delta.to_le_bytes(),
        ),
        HalCommand::SetMute { muted } => finish_frame(
            HalOpcode::CmdSetMute,
            flags,
            0,
            id,
            &[u8::from(*muted), 0, 0, 0],
        ),
        HalCommand::SetAudioFocus { stream, active } => finish_frame(
            HalOpcode::CmdSetAudioFocus,
            flags,
            0,
            id,
            &[*stream as u8, u8::from(*active), 0, 0],
        ),
        HalCommand::SetVolumeHudHold { active } => finish_frame(
            HalOpcode::CmdSetVolumeHudHold,
            flags,
            0,
            id,
            &[u8::from(*active), 0, 0, 0],
        ),
        HalCommand::SetEq { param, value } => finish_frame(
            HalOpcode::CmdSetEq,
            flags,
            0,
            id,
            &[*param as u8, *value as u8, 0, 0],
        ),
        HalCommand::SetBrightness { percent } => finish_frame(
            HalOpcode::CmdSetBrightness,
            flags,
            0,
            id,
            &[*percent, 0, 0, 0],
        ),
        HalCommand::SetBrightnessStep { step } => finish_frame(
            HalOpcode::CmdSetBrightnessStep,
            flags,
            0,
            id,
            &[*step as u8, 0, 0, 0],
        ),
        HalCommand::SetNightMode { mode } => finish_frame(
            HalOpcode::CmdSetNightMode,
            flags,
            0,
            id,
            &[*mode as u8, 0, 0, 0],
        ),
        HalCommand::SetScreenOff { off } => finish_frame(
            HalOpcode::CmdSetScreenOff,
            flags,
            0,
            id,
            &[u8::from(*off), 0, 0, 0],
        ),
        HalCommand::SetScreenOffTimeout {
            seconds,
            wake_for_nav,
        } => {
            let s = seconds.to_le_bytes();
            let w = match wake_for_nav {
                None => 0xFF,
                Some(false) => 0,
                Some(true) => 1,
            };
            finish_frame(
                HalOpcode::CmdSetScreenOffTimeout,
                flags,
                0,
                id,
                &[s[0], s[1], w, 0],
            )
        }
        HalCommand::ClaimDrmMaster => finish_frame(HalOpcode::CmdClaimDrmMaster, flags, 0, id, &[]),
        HalCommand::SetNightTrimStep { step } => finish_frame(
            HalOpcode::CmdSetNightTrimStep,
            flags,
            0,
            id,
            &[*step as u8, 0, 0, 0],
        ),
        HalCommand::DrmYielded => finish_frame(HalOpcode::CmdDrmYielded, flags, 0, id, &[]),
        HalCommand::SetBacklightScale { scale_pct, ramp_ms } => {
            let mut p = [0u8; 4];
            p[0] = (*scale_pct).min(100);
            p[1] = 0;
            p[2..4].copy_from_slice(&(*ramp_ms).min(BACKLIGHT_SCALE_MAX_RAMP_MS).to_le_bytes());
            finish_frame(HalOpcode::CmdSetBacklightScale, flags, 0, id, &p)
        }
        HalCommand::TuneRadio { band, freq_khz } => {
            let mut p = [0u8; 8];
            p[0..4].copy_from_slice(&freq_khz.to_le_bytes());
            p[4] = *band as u8;
            finish_frame(HalOpcode::CmdTuneRadio, flags, 0, id, &p)
        }
        HalCommand::SeekRadio { up } => finish_frame(
            HalOpcode::CmdSeekRadio,
            flags,
            0,
            id,
            &[u8::from(*up), 0, 0, 0],
        ),
        HalCommand::SetHudNav {
            source,
            maneuver,
            distance_m,
            road,
            speed_limit_kph,
        } => {
            let mut p = Vec::with_capacity(48);
            p.extend_from_slice(&distance_m.to_le_bytes());
            p.extend_from_slice(&speed_limit_kph.unwrap_or(0).to_le_bytes());
            p.push(*source as u8);
            p.push(0);
            push_tlv_str(&mut p, tlv_tags::HUD_MANEUVER, maneuver)?;
            if let Some(r) = road {
                push_tlv_str(&mut p, tlv_tags::HUD_ROAD, r)?;
            }
            finish_frame(HalOpcode::CmdSetHudNav, flags, 0, id, &p)
        }
        HalCommand::SetHudBrightness { percent } => finish_frame(
            HalOpcode::CmdSetHudBrightness,
            flags,
            0,
            id,
            &[*percent, 0, 0, 0],
        ),
        HalCommand::ClearHud { source } => finish_frame(
            HalOpcode::CmdClearHud,
            flags,
            0,
            id,
            &[*source as u8, 0, 0, 0],
        ),
        HalCommand::SetVehicleSetting { key_id, key, value } => {
            let p = encode_setting_payload(*key_id, key, *value)?;
            finish_frame(HalOpcode::CmdSetVehicleSetting, flags, 0, id, &p)
        }
        HalCommand::MaintenanceAction(act) => {
            let p = encode_maintenance_action(act);
            finish_frame(HalOpcode::CmdMaintenanceAction, flags, 0, id, &p)
        }
        HalCommand::BtStartPairing => finish_frame(HalOpcode::CmdBtStartPairing, flags, 0, id, &[]),
        HalCommand::BtCancelPairing => {
            finish_frame(HalOpcode::CmdBtCancelPairing, flags, 0, id, &[])
        }
        HalCommand::BtRespondSsp { address, accepted } => {
            let mut p = Vec::with_capacity(32);
            p.extend_from_slice(&[u8::from(*accepted), 0, 0, 0]);
            push_tlv_str(&mut p, tlv_tags::BT_ADDRESS, address)?;
            finish_frame(HalOpcode::CmdBtRespondSsp, flags, 0, id, &p)
        }
        HalCommand::BtConnect { address } => {
            let mut p = Vec::with_capacity(28);
            push_tlv_str(&mut p, tlv_tags::BT_ADDRESS, address)?;
            finish_frame(HalOpcode::CmdBtConnect, flags, 0, id, &p)
        }
        HalCommand::BtDisconnect { address } => {
            let mut p = Vec::with_capacity(28);
            push_tlv_str(&mut p, tlv_tags::BT_ADDRESS, address)?;
            finish_frame(HalOpcode::CmdBtDisconnect, flags, 0, id, &p)
        }
        HalCommand::BtForget { address } => {
            let mut p = Vec::with_capacity(28);
            push_tlv_str(&mut p, tlv_tags::BT_ADDRESS, address)?;
            finish_frame(HalOpcode::CmdBtForget, flags, 0, id, &p)
        }
        HalCommand::BtClearAll => finish_frame(HalOpcode::CmdBtClearAll, flags, 0, id, &[]),
        HalCommand::SetRadioCoex { wifi_priority } => finish_frame(
            HalOpcode::CmdSetRadioCoex,
            flags,
            0,
            id,
            &[u8::from(*wifi_priority), 0, 0, 0],
        ),
        HalCommand::PowerHold { hold } => finish_frame(
            HalOpcode::CmdPowerHold,
            flags,
            0,
            id,
            &[u8::from(*hold), 0, 0, 0],
        ),
        HalCommand::GuestReady { caps } => {
            finish_frame(HalOpcode::CmdGuestReady, flags, 0, id, &caps.to_le_bytes())
        }
        HalCommand::PowerdownReady => finish_frame(HalOpcode::CmdPowerdownReady, flags, 0, id, &[]),
        HalCommand::GuestHeartbeat { seq } => finish_frame(
            HalOpcode::CmdGuestHeartbeat,
            flags,
            0,
            id,
            &seq.to_le_bytes(),
        ),
        HalCommand::SyncGuestStorage => {
            finish_frame(HalOpcode::CmdSyncGuestStorage, flags, 0, id, &[])
        }
        HalCommand::RebootStock => finish_frame(HalOpcode::CmdRebootStock, flags, 0, id, &[]),
        HalCommand::Uninstall => finish_frame(HalOpcode::CmdUninstall, flags, 0, id, &[]),
        HalCommand::UsbUpdate { mode } => {
            finish_frame(HalOpcode::CmdUsbUpdate, flags, 0, id, &[*mode as u8])
        }
        HalCommand::DumpFlightRecorder => {
            finish_frame(HalOpcode::CmdDumpFlightRecorder, flags, 0, id, &[])
        }
        HalCommand::EnterBootMenu => finish_frame(HalOpcode::CmdEnterBootMenu, flags, 0, id, &[]),
        HalCommand::CameraTestPattern { enabled } => finish_frame(
            HalOpcode::CmdCameraTestPattern,
            flags,
            0,
            id,
            &[u8::from(*enabled), 0, 0, 0],
        ),
        HalCommand::SimInject(sim) => {
            let p = encode_sim_inject(sim)?;
            finish_frame(HalOpcode::CmdSimInject, flags, 0, id, &p)
        }
    }
}

fn encode_sim_inject(sim: &SimInject) -> Result<Vec<u8>, ProtocolError> {
    let mut p = Vec::with_capacity(32);
    match sim {
        SimInject::Reverse { engaged, source } => {
            p.extend_from_slice(&[1, 0, 0, 0, u8::from(*engaged), *source as u8, 0, 0]);
        }
        SimInject::Acc { on, ignition } => {
            p.extend_from_slice(&[2, 0, 0, 0, u8::from(*on), *ignition as u8, 0, 0]);
        }
        SimInject::DoorUnlockWake => {
            p.extend_from_slice(&[3, 0, 0, 0]);
        }
        SimInject::BatteryMv { mv } => {
            let b = mv.to_le_bytes();
            p.extend_from_slice(&[4, 0, 0, 0, b[0], b[1], 0, 0]);
        }
        SimInject::Vehicle {
            speed_kph_x10,
            steering_deg_x10,
            gear,
            parking_brake,
        } => {
            p.extend_from_slice(&[5, 0, 0, 0]);
            p.extend_from_slice(&speed_kph_x10.to_le_bytes());
            p.extend_from_slice(&steering_deg_x10.to_le_bytes());
            p.extend_from_slice(&[*gear as u8, u8::from(*parking_brake), 0, 0]);
        }
        SimInject::Illumination {
            night_mode,
            dimmer_level,
        } => {
            p.extend_from_slice(&[6, 0, 0, 0, u8::from(*night_mode), *dimmer_level, 0, 0]);
        }
        SimInject::Input(ev) => {
            p.extend_from_slice(&[7, 0, 0, 0]);
            p.extend_from_slice(&ev.to_le_bytes());
        }
        SimInject::Tuner {
            band,
            freq_khz,
            signal,
            stereo,
            station,
            radio_text,
        } => {
            p.extend_from_slice(&[8, 0, 0, 0]);
            p.extend_from_slice(&freq_khz.to_le_bytes());
            p.extend_from_slice(&[*band as u8, *signal, u8::from(*stereo), 0]);
            if let Some(s) = station {
                push_tlv_str(&mut p, tlv_tags::STATION_NAME, s)?;
            }
            if let Some(s) = radio_text {
                push_tlv_str(&mut p, tlv_tags::RADIO_TEXT, s)?;
            }
        }
        SimInject::AmpProfile { bose_amp } => {
            p.extend_from_slice(&[9, 0, 0, 0, u8::from(*bose_amp), 0, 0, 0]);
        }
        SimInject::CameraSignal {
            signal,
            standard,
            power_good,
        } => {
            p.extend_from_slice(&[
                10,
                0,
                0,
                0,
                *signal as u8,
                *standard as u8,
                u8::from(*power_good),
                0,
            ]);
        }
        SimInject::TimeObservation(obs) => {
            p.extend_from_slice(&[11, 0, 0, 0]);
            p.extend_from_slice(&encode_time_observation(obs));
        }
        SimInject::UsbBundle(info) => {
            p.extend_from_slice(&[12, 0, 0, 0]);
            p.extend_from_slice(&encode_usb_bundle_info(info)?);
        }
        SimInject::Powertrain(pt) => {
            p.extend_from_slice(&[13, 0, 0, 0]);
            p.extend_from_slice(&encode_powertrain_telemetry(pt));
        }
        SimInject::GnssFix(fix) => {
            p.extend_from_slice(&[14, 0, 0, 0]);
            p.extend_from_slice(&encode_gnss_fix(fix)?);
        }
        SimInject::EnergyEconomy(eem) => {
            p.extend_from_slice(&[15, 0, 0, 0]);
            p.extend_from_slice(&encode_energy_economy(eem));
        }
        SimInject::Maintenance(maint) => {
            p.extend_from_slice(&[16, 0, 0, 0]);
            p.extend_from_slice(&encode_maintenance_event(maint));
        }
        SimInject::BtSsp {
            address,
            name,
            passkey,
            clear,
        } => {
            p.extend_from_slice(&[17, 0, 0, 0]);
            p.extend_from_slice(&passkey.to_le_bytes());
            p.extend_from_slice(&[u8::from(*clear), 0, 0, 0]);
            if !address.is_empty() {
                push_tlv_str(&mut p, tlv_tags::BT_ADDRESS, address)?;
            }
            if !name.is_empty() {
                push_tlv_str(&mut p, tlv_tags::BT_NAME, name)?;
            }
        }
        SimInject::BtDevices(devices) => {
            p.extend_from_slice(&[18, 0, 0, 0]);
            for dev in devices {
                push_bt_device_tlv(&mut p, dev)?;
            }
        }
        SimInject::KeylessAndDriver(k) => {
            p.extend_from_slice(&[19, 0, 0, 0]);
            p.extend_from_slice(&encode_keyless_driver_event(k));
        }
        SimInject::BodyLightingWipers(b) => {
            p.extend_from_slice(&[20, 0, 0, 0]);
            p.extend_from_slice(&encode_body_lighting_wipers_event(b));
        }
        SimInject::SafetyAndAdas(s) => {
            p.extend_from_slice(&[21, 0, 0, 0]);
            p.extend_from_slice(&encode_safety_adas_event(s));
        }
        SimInject::VehicleClock(vc) => {
            p.extend_from_slice(&[22, 0, 0, 0]);
            p.extend_from_slice(&encode_vehicle_clock_event(vc));
        }
        SimInject::VehicleCapabilities(caps) => {
            p.extend_from_slice(&[23, 0, 0, 0]);
            p.extend_from_slice(&encode_vehicle_capabilities_event(caps));
        }
        SimInject::ParkingSensors(ps) => {
            p.extend_from_slice(&[24, 0, 0, 0]);
            p.extend_from_slice(&encode_parking_sensors_event(ps));
        }
        SimInject::VehicleDynamics(dyn_ev) => {
            p.extend_from_slice(&[25, 0, 0, 0]);
            p.extend_from_slice(&encode_vehicle_dynamics_event(dyn_ev));
        }
        SimInject::HudStatus(hud) => {
            p.extend_from_slice(&[26, 0, 0, 0]);
            p.extend_from_slice(&encode_hud_status_event(hud));
        }
        SimInject::VehicleWarnings(warn) => {
            p.extend_from_slice(&[27, 0, 0, 0]);
            p.extend_from_slice(&encode_vehicle_warnings_event(warn));
        }
    }
    Ok(p)
}

fn decode_sim_inject(payload: &[u8]) -> Result<SimInject, ProtocolError> {
    if payload.len() < 4 {
        return Err(ProtocolError::Truncated);
    }
    let body = &payload[4..];
    match payload[0] {
        1 => {
            if body.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(SimInject::Reverse {
                engaged: body[0] != 0,
                source: ReverseSource::try_from(body[1])
                    .map_err(|_| ProtocolError::InvalidField("sim.reverse.source"))?,
            })
        }
        2 => {
            if body.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(SimInject::Acc {
                on: body[0] != 0,
                ignition: IgnitionState::try_from(body[1])
                    .map_err(|_| ProtocolError::InvalidField("sim.acc.ignition"))?,
            })
        }
        3 => Ok(SimInject::DoorUnlockWake),
        4 => {
            if body.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(SimInject::BatteryMv {
                mv: read_u16_le(body, 0)?,
            })
        }
        5 => {
            if body.len() < 8 {
                return Err(ProtocolError::Truncated);
            }
            Ok(SimInject::Vehicle {
                speed_kph_x10: read_u16_le(body, 0)?,
                steering_deg_x10: read_i16_le(body, 2)?,
                gear: VehicleGear::try_from(body[4])
                    .map_err(|_| ProtocolError::InvalidField("sim.vehicle.gear"))?,
                parking_brake: body[5] != 0,
            })
        }
        6 => {
            if body.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(SimInject::Illumination {
                night_mode: body[0] != 0,
                dimmer_level: body[1],
            })
        }
        7 => {
            if body.len() < MzdInputEvent::WIRE_LEN {
                return Err(ProtocolError::Truncated);
            }
            let raw: [u8; 16] = body[..16]
                .try_into()
                .map_err(|_| ProtocolError::Truncated)?;
            Ok(SimInject::Input(MzdInputEvent::from_le_bytes(&raw)))
        }
        8 => {
            if body.len() < 8 {
                return Err(ProtocolError::Truncated);
            }
            let freq_khz = read_u32_le(body, 0)?;
            let band = RadioBand::try_from(body[4])
                .map_err(|_| ProtocolError::InvalidField("sim.tuner.band"))?;
            let signal = body[5];
            let stereo = body[6] != 0;
            let mut station = None;
            let mut radio_text = None;
            for item in TlvIter::new(&body[8..]) {
                let (tag, val) = item?;
                match tag {
                    tlv_tags::STATION_NAME => station = Some(tlv_as_str(val)?.to_owned()),
                    tlv_tags::RADIO_TEXT => radio_text = Some(tlv_as_str(val)?.to_owned()),
                    _ => {}
                }
            }
            Ok(SimInject::Tuner {
                band,
                freq_khz,
                signal,
                stereo,
                station,
                radio_text,
            })
        }
        9 => {
            if body.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(SimInject::AmpProfile {
                bose_amp: body[0] != 0,
            })
        }
        10 => {
            if body.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(SimInject::CameraSignal {
                signal: match body[0] {
                    0 => CameraSignalState::Unknown,
                    1 => CameraSignalState::NoSignal,
                    2 => CameraSignalState::Locked,
                    _ => return Err(ProtocolError::InvalidField("sim.camera.signal")),
                },
                standard: VideoStandard::try_from(body[1])
                    .map_err(|_| ProtocolError::InvalidField("sim.camera.standard"))?,
                power_good: body[2] != 0,
            })
        }
        11 => Ok(SimInject::TimeObservation(decode_time_observation(body)?)),
        12 => Ok(SimInject::UsbBundle(decode_usb_bundle_info(body)?)),
        13 => Ok(SimInject::Powertrain(decode_powertrain_telemetry(body)?)),
        14 => Ok(SimInject::GnssFix(decode_gnss_fix(body)?)),
        15 => Ok(SimInject::EnergyEconomy(decode_energy_economy(body)?)),
        16 => Ok(SimInject::Maintenance(decode_maintenance_event(body)?)),
        17 => {
            if body.len() < 8 {
                return Err(ProtocolError::Truncated);
            }
            let passkey = read_u32_le(body, 0)?;
            let clear = body[4] != 0;
            let mut address = String::new();
            let mut name = String::new();
            for item in TlvIter::new(&body[8..]) {
                let (tag, val) = item?;
                match tag {
                    tlv_tags::BT_ADDRESS => address = tlv_as_str(val)?.to_owned(),
                    tlv_tags::BT_NAME => name = tlv_as_str(val)?.to_owned(),
                    _ => {}
                }
            }
            Ok(SimInject::BtSsp {
                address,
                name,
                passkey,
                clear,
            })
        }
        18 => {
            let mut devices = Vec::new();
            for item in TlvIter::new(body) {
                let (tag, val) = item?;
                if tag == tlv_tags::BT_DEVICE {
                    devices.push(decode_bt_device_tlv(val)?);
                }
            }
            Ok(SimInject::BtDevices(devices))
        }
        19 => Ok(SimInject::KeylessAndDriver(decode_keyless_driver_event(
            body,
        )?)),
        20 => Ok(SimInject::BodyLightingWipers(
            decode_body_lighting_wipers_event(body)?,
        )),
        21 => Ok(SimInject::SafetyAndAdas(decode_safety_adas_event(body)?)),
        22 => Ok(SimInject::VehicleClock(decode_vehicle_clock_event(body)?)),
        23 => Ok(SimInject::VehicleCapabilities(
            decode_vehicle_capabilities_event(body)?,
        )),
        24 => Ok(SimInject::ParkingSensors(decode_parking_sensors_event(
            body,
        )?)),
        25 => Ok(SimInject::VehicleDynamics(decode_vehicle_dynamics_event(
            body,
        )?)),
        26 => Ok(SimInject::HudStatus(decode_hud_status_event(body)?)),
        27 => Ok(SimInject::VehicleWarnings(decode_vehicle_warnings_event(
            body,
        )?)),
        _ => Err(ProtocolError::InvalidField("sim.kind")),
    }
}

fn extract_bt_address(tlvs: &[u8]) -> Result<String, ProtocolError> {
    for item in TlvIter::new(tlvs) {
        let (tag, val) = item?;
        if tag == tlv_tags::BT_ADDRESS {
            return Ok(tlv_as_str(val)?.to_owned());
        }
    }
    Err(ProtocolError::InvalidField("bt_address"))
}

fn decode_command(op: HalOpcode, payload: &[u8]) -> Result<HalCommand, ProtocolError> {
    match op {
        HalOpcode::CmdSetVolume => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            let stream = match payload[1] {
                0xFF => None,
                other => Some(
                    AudioStream::try_from(other)
                        .map_err(|_| ProtocolError::InvalidField("set_volume.stream"))?,
                ),
            };
            Ok(HalCommand::SetVolume {
                level: payload[0],
                stream,
            })
        }
        HalOpcode::CmdAdjustVolume => Ok(HalCommand::AdjustVolume {
            delta: read_i32_le(payload, 0)?,
        }),
        HalOpcode::CmdSetMute => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SetMute {
                muted: payload[0] != 0,
            })
        }
        HalOpcode::CmdSetAudioFocus => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SetAudioFocus {
                stream: AudioStream::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("audio_focus.stream"))?,
                active: payload[1] != 0,
            })
        }
        HalOpcode::CmdSetVolumeHudHold => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SetVolumeHudHold {
                active: payload[0] != 0,
            })
        }
        HalOpcode::CmdSetEq => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SetEq {
                param: AudioEqParam::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("set_eq.param"))?,
                value: payload[1] as i8,
            })
        }
        HalOpcode::CmdSetBrightness => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SetBrightness {
                percent: payload[0],
            })
        }
        HalOpcode::CmdSetBrightnessStep => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SetBrightnessStep {
                step: payload[0] as i8,
            })
        }
        HalOpcode::CmdSetNightMode => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SetNightMode {
                mode: NightModePolicy::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("night_mode"))?,
            })
        }
        HalOpcode::CmdSetScreenOff => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SetScreenOff {
                off: payload[0] != 0,
            })
        }
        HalOpcode::CmdSetScreenOffTimeout => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            let seconds = read_u16_le(payload, 0)?;
            let wake_for_nav = match payload[2] {
                0xFF => None,
                0 => Some(false),
                1 => Some(true),
                _ => return Err(ProtocolError::InvalidField("wake_for_nav")),
            };
            Ok(HalCommand::SetScreenOffTimeout {
                seconds,
                wake_for_nav,
            })
        }
        HalOpcode::CmdClaimDrmMaster => Ok(HalCommand::ClaimDrmMaster),
        HalOpcode::CmdSetNightTrimStep => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SetNightTrimStep {
                step: payload[0] as i8,
            })
        }
        HalOpcode::CmdDrmYielded => Ok(HalCommand::DrmYielded),
        HalOpcode::CmdSetBacklightScale => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SetBacklightScale {
                scale_pct: payload[0].min(100),
                ramp_ms: read_u16_le(payload, 2)?.min(BACKLIGHT_SCALE_MAX_RAMP_MS),
            })
        }
        HalOpcode::CmdTuneRadio => {
            if payload.len() < 8 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::TuneRadio {
                freq_khz: read_u32_le(payload, 0)?,
                band: RadioBand::try_from(payload[4])
                    .map_err(|_| ProtocolError::InvalidField("tune_radio.band"))?,
            })
        }
        HalOpcode::CmdSeekRadio => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SeekRadio {
                up: payload[0] != 0,
            })
        }
        HalOpcode::CmdSetHudNav => {
            if payload.len() < 8 {
                return Err(ProtocolError::Truncated);
            }
            let distance_m = read_u32_le(payload, 0)?;
            let limit_raw = read_u16_le(payload, 4)?;
            let source = HudGuidanceSource::try_from(payload[6])
                .map_err(|_| ProtocolError::InvalidField("hud_nav.source"))?;
            let mut maneuver = String::new();
            let mut road = None;
            for item in TlvIter::new(&payload[8..]) {
                let (tag, val) = item?;
                match tag {
                    tlv_tags::HUD_MANEUVER => maneuver = tlv_as_str(val)?.to_owned(),
                    tlv_tags::HUD_ROAD => road = Some(tlv_as_str(val)?.to_owned()),
                    _ => {}
                }
            }
            Ok(HalCommand::SetHudNav {
                source,
                maneuver,
                distance_m,
                road,
                speed_limit_kph: (limit_raw != 0).then_some(limit_raw),
            })
        }
        HalOpcode::CmdSetHudBrightness => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SetHudBrightness {
                percent: payload[0],
            })
        }
        HalOpcode::CmdClearHud => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::ClearHud {
                source: HudGuidanceSource::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("clear_hud.source"))?,
            })
        }
        HalOpcode::CmdSetVehicleSetting => {
            let (key_id, key, value) = decode_setting_payload(payload)?;
            Ok(HalCommand::SetVehicleSetting { key_id, key, value })
        }
        HalOpcode::CmdMaintenanceAction => Ok(HalCommand::MaintenanceAction(
            decode_maintenance_action(payload)?,
        )),
        HalOpcode::CmdBtStartPairing => Ok(HalCommand::BtStartPairing),
        HalOpcode::CmdBtCancelPairing => Ok(HalCommand::BtCancelPairing),
        HalOpcode::CmdBtRespondSsp => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::BtRespondSsp {
                accepted: payload[0] != 0,
                address: extract_bt_address(&payload[4..])?,
            })
        }
        HalOpcode::CmdBtConnect => Ok(HalCommand::BtConnect {
            address: extract_bt_address(payload)?,
        }),
        HalOpcode::CmdBtDisconnect => Ok(HalCommand::BtDisconnect {
            address: extract_bt_address(payload)?,
        }),
        HalOpcode::CmdBtForget => Ok(HalCommand::BtForget {
            address: extract_bt_address(payload)?,
        }),
        HalOpcode::CmdBtClearAll => Ok(HalCommand::BtClearAll),
        HalOpcode::CmdSetRadioCoex => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SetRadioCoex {
                wifi_priority: payload[0] != 0,
            })
        }
        HalOpcode::CmdPowerHold => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::PowerHold {
                hold: payload[0] != 0,
            })
        }
        HalOpcode::CmdGuestReady => Ok(HalCommand::GuestReady {
            caps: read_u32_le(payload, 0)?,
        }),
        HalOpcode::CmdPowerdownReady => Ok(HalCommand::PowerdownReady),
        HalOpcode::CmdGuestHeartbeat => Ok(HalCommand::GuestHeartbeat {
            seq: read_u32_le(payload, 0)?,
        }),
        HalOpcode::CmdSyncGuestStorage => Ok(HalCommand::SyncGuestStorage),
        HalOpcode::CmdRebootStock => Ok(HalCommand::RebootStock),
        HalOpcode::CmdUninstall => Ok(HalCommand::Uninstall),
        HalOpcode::CmdUsbUpdate => match payload.len() {
            0 => Ok(HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Install,
            }),
            1 => Ok(HalCommand::UsbUpdate {
                mode: UsbUpdateMode::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("usb_update.mode"))?,
            }),
            _ => Err(ProtocolError::InvalidField("usb_update.len")),
        },
        HalOpcode::CmdDumpFlightRecorder => Ok(HalCommand::DumpFlightRecorder),
        HalOpcode::CmdEnterBootMenu => Ok(HalCommand::EnterBootMenu),
        HalOpcode::CmdCameraTestPattern => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::CameraTestPattern {
                enabled: payload[0] != 0,
            })
        }
        HalOpcode::CmdSimInject => Ok(HalCommand::SimInject(decode_sim_inject(payload)?)),
        other => Err(ProtocolError::UnknownOpcode(other as u16)),
    }
}

// ── POSIX AF_UNIX Transport (`SOCK_SEQPACKET` on Linux, framed `SOCK_STREAM` on macOS) ─

#[cfg(target_os = "linux")]
const HAL_SOCK_TYPE: libc::c_int = libc::SOCK_SEQPACKET;
#[cfg(not(target_os = "linux"))]
const HAL_SOCK_TYPE: libc::c_int = libc::SOCK_STREAM;

fn make_sockaddr_un(path: &Path) -> io::Result<libc::sockaddr_un> {
    let bytes = path.as_os_str().as_encoded_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let max_len = addr.sun_path.len().saturating_sub(1);
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unix socket path must not be empty",
        ));
    }
    if bytes.len() > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Unix socket path too long ({} bytes > {} byte sun_path limit): {} — hint: use a shorter path such as `--run-dir /tmp/mzd-vm`",
                bytes.len(),
                max_len,
                path.display()
            ),
        ));
    }
    for (dst, &b) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = b as libc::c_char;
    }
    Ok(addr)
}

fn configure_fd(fd: RawFd, nonblocking: bool) -> io::Result<()> {
    unsafe {
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl < 0 {
            return Err(io::Error::last_os_error());
        }
        let new_fl = if nonblocking {
            fl | libc::O_NONBLOCK
        } else {
            fl & !libc::O_NONBLOCK
        };
        if libc::fcntl(fd, libc::F_SETFL, new_fl) < 0 {
            return Err(io::Error::last_os_error());
        }
        #[cfg(not(target_os = "linux"))]
        {
            let one: libc::c_int = 1;
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                &one as *const _ as *const libc::c_void,
                size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    Ok(())
}

fn create_hal_socket(nonblocking: bool) -> io::Result<RawFd> {
    #[cfg(target_os = "linux")]
    let fd = unsafe {
        let extra = libc::SOCK_CLOEXEC | if nonblocking { libc::SOCK_NONBLOCK } else { 0 };
        libc::socket(libc::AF_UNIX, HAL_SOCK_TYPE | extra, 0)
    };
    #[cfg(not(target_os = "linux"))]
    let fd = unsafe { libc::socket(libc::AF_UNIX, HAL_SOCK_TYPE, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(not(target_os = "linux"))]
    if let Err(e) = configure_fd(fd, nonblocking) {
        unsafe { libc::close(fd) };
        return Err(e);
    }
    Ok(fd)
}

fn send_raw_frame(fd: RawFd, raw: &[u8]) -> Result<(), ProtocolError> {
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;

    #[cfg(target_os = "linux")]
    {
        loop {
            let n =
                unsafe { libc::send(fd, raw.as_ptr() as *const libc::c_void, raw.len(), flags) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(ProtocolError::Io(err));
            }
            if n as usize != raw.len() {
                return Err(ProtocolError::Io(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short SEQPACKET send on hal.sock",
                )));
            }
            return Ok(());
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let mut off = 0;
        let mut partial_deadline: Option<std::time::Instant> = None;
        while off < raw.len() {
            let n = unsafe {
                libc::send(
                    fd,
                    raw.as_ptr().add(off) as *const libc::c_void,
                    raw.len() - off,
                    flags,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock && off > 0 {
                    // Never leave a half-written frame on SOCK_STREAM: wait briefly for POLLOUT
                    // or fail closed with WriteZero so the caller tears down the desynced socket.
                    let deadline = *partial_deadline.get_or_insert_with(|| {
                        std::time::Instant::now() + std::time::Duration::from_millis(50)
                    });
                    let remaining_ms = deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .as_millis() as libc::c_int;
                    if remaining_ms <= 0 {
                        return Err(ProtocolError::Io(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "partial frame write timed out on hal.sock",
                        )));
                    }
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let prc = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
                    if prc > 0
                        && (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) == 0
                    {
                        continue;
                    }
                    return Err(ProtocolError::Io(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "partial frame write aborted on hal.sock",
                    )));
                }
                return Err(ProtocolError::Io(err));
            }
            if n == 0 {
                return Err(ProtocolError::Io(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "hal.sock closed while writing",
                )));
            }
            off += n as usize;
        }
        Ok(())
    }
}

/// Shared non-blocking / blocking binary frame connection (used by both [`HalConn`] and [`HalClient`]).
pub struct HalConn {
    fd: RawFd,
    rx_buf: Vec<u8>,
}

impl HalConn {
    fn from_raw_fd(fd: RawFd) -> Self {
        Self {
            fd,
            rx_buf: Vec::with_capacity(2048),
        }
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd
    }

    /// Query the connected peer's kernel-verified PID (`SO_PEERCRED` on Linux, `LOCAL_PEERPID` on macOS).
    pub fn peer_pid(&self) -> Option<libc::pid_t> {
        #[cfg(target_os = "linux")]
        {
            let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
            let mut len = size_of::<libc::ucred>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    self.fd,
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    &mut cred as *mut libc::ucred as *mut libc::c_void,
                    &mut len,
                )
            };
            if rc == 0 && len == size_of::<libc::ucred>() as libc::socklen_t && cred.pid > 0 {
                Some(cred.pid)
            } else {
                None
            }
        }
        #[cfg(target_os = "macos")]
        {
            let mut pid: libc::pid_t = 0;
            let mut len = size_of::<libc::pid_t>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    self.fd,
                    libc::SOL_LOCAL,
                    libc::LOCAL_PEERPID,
                    &mut pid as *mut libc::pid_t as *mut libc::c_void,
                    &mut len,
                )
            };
            if rc == 0 && len == size_of::<libc::pid_t>() as libc::socklen_t && pid > 0 {
                Some(pid)
            } else {
                None
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            None
        }
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        configure_fd(self.fd, nonblocking)
    }

    pub fn send_frame(&self, frame: &HalFrame) -> Result<(), ProtocolError> {
        let raw = frame.encode()?;
        send_raw_frame(self.fd, &raw)
    }

    pub fn send_hello(&self, hello: HalHello) -> Result<(), ProtocolError> {
        self.send_frame(&HalFrame::Hello(Box::new(hello)))
    }

    pub fn send_event(&self, event: HalEvent) -> Result<(), ProtocolError> {
        self.send_frame(&HalFrame::Event(event))
    }

    pub fn send_ack(&self, id: u32, ack: HalAck) -> Result<(), ProtocolError> {
        self.send_frame(&HalFrame::Ack { id, ack })
    }

    pub fn send_cmd(&self, id: u32, want_ack: bool, cmd: HalCommand) -> Result<(), ProtocolError> {
        self.send_frame(&HalFrame::Command { id, want_ack, cmd })
    }

    pub fn set_backlight_scale(
        &self,
        id: u32,
        want_ack: bool,
        scale_pct: u8,
        ramp_ms: u16,
    ) -> Result<(), ProtocolError> {
        self.send_cmd(
            id,
            want_ack,
            HalCommand::SetBacklightScale {
                scale_pct: scale_pct.min(100),
                ramp_ms: ramp_ms.min(BACKLIGHT_SCALE_MAX_RAMP_MS),
            },
        )
    }

    /// Non-blocking receive of one binary [`HalFrame`]. Returns `Ok(None)` when no complete frame
    /// is queued (`WouldBlock`), or `Err(ProtocolError::Io(UnexpectedEof))` on clean disconnect.
    pub fn try_recv(&mut self) -> Result<Option<HalFrame>, ProtocolError> {
        self.recv_inner(true)
    }

    /// Blocking receive of one binary [`HalFrame`] (convenient for CLI tools like `mzdctl`).
    pub fn recv(&mut self) -> Result<HalFrame, ProtocolError> {
        loop {
            if let Some(frame) = self.recv_inner(false)? {
                return Ok(frame);
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn recv_inner(&mut self, nonblocking: bool) -> Result<Option<HalFrame>, ProtocolError> {
        let max_frame = MZD_HAL_HDR_SIZE + MAX_HAL_PAYLOAD_BYTES;
        if self.rx_buf.len() < max_frame {
            self.rx_buf.resize(max_frame, 0);
        }
        let flags = libc::MSG_TRUNC | if nonblocking { libc::MSG_DONTWAIT } else { 0 };
        loop {
            let n = unsafe {
                libc::recv(
                    self.fd,
                    self.rx_buf.as_mut_ptr() as *mut libc::c_void,
                    max_frame,
                    flags,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if nonblocking && err.kind() == io::ErrorKind::WouldBlock {
                    return Ok(None);
                }
                return Err(ProtocolError::Io(err));
            }
            if n == 0 {
                return Err(ProtocolError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "hal.sock peer closed",
                )));
            }
            let actual = n as usize;
            if actual > max_frame {
                return Err(ProtocolError::PayloadTooLarge {
                    max: MAX_HAL_PAYLOAD_BYTES,
                    actual: actual.saturating_sub(MZD_HAL_HDR_SIZE),
                });
            }
            return Ok(Some(HalFrame::decode(&self.rx_buf[..actual])?));
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn recv_inner(&mut self, nonblocking: bool) -> Result<Option<HalFrame>, ProtocolError> {
        let flags = if nonblocking { libc::MSG_DONTWAIT } else { 0 };
        loop {
            if self.rx_buf.len() >= MZD_HAL_HDR_SIZE {
                let raw_hdr: [u8; MZD_HAL_HDR_SIZE] = self.rx_buf[..MZD_HAL_HDR_SIZE]
                    .try_into()
                    .map_err(|_| ProtocolError::Truncated)?;
                let hdr = MzdHalHdr::from_le_bytes(&raw_hdr);
                if hdr.magic_ver != MZD_HAL_MAGIC_VER {
                    self.rx_buf.clear();
                    return Err(ProtocolError::BadMagic {
                        expected: MZD_HAL_MAGIC_VER,
                        actual: hdr.magic_ver,
                    });
                }
                let plen = hdr.payload_len as usize;
                if plen > MAX_HAL_PAYLOAD_BYTES {
                    self.rx_buf.clear();
                    return Err(ProtocolError::PayloadTooLarge {
                        max: MAX_HAL_PAYLOAD_BYTES,
                        actual: plen,
                    });
                }
                let total = MZD_HAL_HDR_SIZE + plen;
                if self.rx_buf.len() >= total {
                    let payload = self.rx_buf[MZD_HAL_HDR_SIZE..total].to_vec();
                    self.rx_buf.drain(..total);
                    return Ok(Some(HalFrame::decode_parts(hdr, &payload)?));
                }
            }

            let mut tmp = [0u8; 2048];
            let n = unsafe {
                libc::recv(
                    self.fd,
                    tmp.as_mut_ptr() as *mut libc::c_void,
                    tmp.len(),
                    flags,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if nonblocking && err.kind() == io::ErrorKind::WouldBlock {
                    return Ok(None);
                }
                return Err(ProtocolError::Io(err));
            }
            if n == 0 {
                return Err(ProtocolError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "hal.sock peer closed",
                )));
            }
            self.rx_buf.extend_from_slice(&tmp[..n as usize]);
        }
    }
}

#[cfg(unix)]
impl AsRawFd for HalConn {
    fn as_raw_fd(&self) -> RawFd {
        self.raw_fd()
    }
}

impl Drop for HalConn {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

/// Guest / CLI binary client for `/run/mzd/hal.sock`.
pub struct HalClient {
    conn: HalConn,
}

impl HalClient {
    pub fn connect_default() -> io::Result<Self> {
        Self::connect(&crate::default_hal_sock_path())
    }

    pub fn connect(path: &Path) -> io::Result<Self> {
        let fd = create_hal_socket(false)?;
        let addr = make_sockaddr_un(path)?;
        let rc = unsafe {
            libc::connect(
                fd,
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }
        Ok(Self {
            conn: HalConn::from_raw_fd(fd),
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.conn.raw_fd()
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.conn.set_nonblocking(nonblocking)
    }

    pub fn send_cmd(&self, id: u32, want_ack: bool, cmd: HalCommand) -> Result<(), ProtocolError> {
        self.conn.send_cmd(id, want_ack, cmd)
    }

    /// Request a transient hardware LVDS backlight PWM scale (`0..=100%`) with optional
    /// `easeOutCubic` ramp (`0..=3000 ms`). Never mutates user Day/Night settings.
    pub fn set_backlight_scale(
        &self,
        id: u32,
        want_ack: bool,
        scale_pct: u8,
        ramp_ms: u16,
    ) -> Result<(), ProtocolError> {
        self.conn
            .set_backlight_scale(id, want_ack, scale_pct, ramp_ms)
    }

    pub fn send_frame(&self, frame: &HalFrame) -> Result<(), ProtocolError> {
        self.conn.send_frame(frame)
    }

    pub fn try_recv(&mut self) -> Result<Option<HalFrame>, ProtocolError> {
        self.conn.try_recv()
    }

    pub fn recv(&mut self) -> Result<HalFrame, ProtocolError> {
        self.conn.recv()
    }
}

#[cfg(unix)]
impl AsRawFd for HalClient {
    fn as_raw_fd(&self) -> RawFd {
        self.raw_fd()
    }
}

/// Non-blocking Layer-1 binary server for `/run/mzd/hal.sock` (`mzdd` / `mzdd-sim`).
pub struct HalServer {
    listen_fd: RawFd,
    path: PathBuf,
}

impl HalServer {
    pub fn bind(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let _ = std::fs::remove_file(path);
        let fd = create_hal_socket(true)?;
        let addr = make_sockaddr_un(path)?;
        let rc = unsafe {
            libc::bind(
                fd,
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }
        if let Err(err) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660)) {
            unsafe { libc::close(fd) };
            let _ = std::fs::remove_file(path);
            return Err(err);
        }
        if unsafe { libc::listen(fd, 8) } != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            let _ = std::fs::remove_file(path);
            return Err(err);
        }
        Ok(Self {
            listen_fd: fd,
            path: path.to_path_buf(),
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.listen_fd
    }

    pub fn accept_nonblocking(&self) -> io::Result<Option<HalConn>> {
        #[cfg(target_os = "linux")]
        let cfd = unsafe {
            libc::accept4(
                self.listen_fd,
                ptr::null_mut(),
                ptr::null_mut(),
                libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            )
        };
        #[cfg(not(target_os = "linux"))]
        let cfd = unsafe { libc::accept(self.listen_fd, ptr::null_mut(), ptr::null_mut()) };
        if cfd < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                return Ok(None);
            }
            return Err(err);
        }
        #[cfg(not(target_os = "linux"))]
        if let Err(e) = configure_fd(cfd, true) {
            unsafe { libc::close(cfd) };
            return Err(e);
        }
        Ok(Some(HalConn::from_raw_fd(cfd)))
    }
}

impl Drop for HalServer {
    fn drop(&mut self) {
        unsafe { libc::close(self.listen_fd) };
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(frame: HalFrame) {
        let wire = frame.encode().expect("encode must succeed");
        assert!(wire.len() >= MZD_HAL_HDR_SIZE);
        let decoded = HalFrame::decode(&wire).expect("decode must succeed");
        assert_eq!(decoded, frame);
    }

    #[test]
    fn roundtrip_hello_with_descriptors_and_unknown_tlv_skip() {
        let hello = HalHello {
            board_id: "mazda-gen1-cmu".into(),
            display: [800, 480],
            has_backup_camera: true,
            has_carplay: true,
            has_tuner: true,
            has_hud: true,
            hud_support: CapabilitySupport::OptInExperimental,
            hud_live_tx_enabled: false,
            bose_amp: true,
            max_volume: 63,
            region: VehicleRegion::NorthAmerica,
            boot1_bytes: 16_777_216,
            verified_eq_mask: AudioEqParam::Bass.mask_bit() | AudioEqParam::Treble.mask_bit(),
            verified_bcm_mask: VehicleSettingKey::WalkAwayLock.mask_bit(),
            audio_eq: vec![
                AudioEqDescriptor {
                    param: AudioEqParam::Bass,
                    support: CapabilitySupport::Verified,
                    min: -6,
                    max: 6,
                    default: 0,
                    live_tx: true,
                },
                AudioEqDescriptor {
                    param: AudioEqParam::Audiopilot,
                    support: CapabilitySupport::OptInExperimental,
                    min: 0,
                    max: 1,
                    default: 0,
                    live_tx: false,
                },
            ],
            vehicle_settings: vec![VehicleSettingDescriptor {
                key_id: VehicleSettingKey::WalkAwayLock,
                key: "walk_away_lock".into(),
                support: CapabilitySupport::OptInExperimental,
                value_kind: 0,
                live_tx: false,
            }],
            guest_storage: GuestStorageInfo {
                path: "/var/lib/mzd/guest/app".into(),
                backing: GuestStorageBacking::Boot1,
                quota_bytes: 16_777_216,
            },
        };

        let frame = HalFrame::Hello(Box::new(hello.clone()));
        let mut wire = frame.encode().unwrap();

        // Append an unknown additive v1 TLV tag and bump payload_len -> must skip cleanly!
        let mut extra = Vec::new();
        push_tlv_str(&mut extra, 0x0999, "future-v1-field").unwrap();
        let new_plen = (wire.len() - MZD_HAL_HDR_SIZE + extra.len()) as u32;
        wire[12..16].copy_from_slice(&new_plen.to_le_bytes());
        wire.extend_from_slice(&extra);

        let decoded = HalFrame::decode(&wire).unwrap();
        assert_eq!(decoded, HalFrame::Hello(Box::new(hello)));
    }

    #[test]
    fn roundtrip_all_events_and_commands_and_acks() {
        let mut eq = BTreeMap::new();
        eq.insert(AudioEqParam::Bass, -2);
        eq.insert(AudioEqParam::Treble, 3);
        eq.insert(AudioEqParam::SpeedVolume, 4);

        let frames = vec![
            HalFrame::Event(HalEvent::Reverse {
                engaged: true,
                source: ReverseSource::Gpio,
            }),
            HalFrame::Event(HalEvent::Camera {
                signal: CameraSignalState::Locked,
                standard: VideoStandard::Ntsc,
                power_good: true,
            }),
            HalFrame::Event(HalEvent::Audio {
                active_stream: AudioStream::Nav,
                latched_stream: AudioStream::Media,
                volume: 24,
                media_volume: 24,
                nav_volume: 18,
                call_volume: 20,
                max_volume: 63,
                muted: false,
                ducked: true,
                mic_enabled: true,
                bose_amp: true,
                eq,
            }),
            HalFrame::Event(HalEvent::Display {
                backlight_pct: 70,
                scrim_alpha: 12,
                night_mode: true,
                screen_off: false,
                drm_failover: false,
                reverse_override: false,
                last_wake: Some("touch".into()),
            }),
            HalFrame::Event(HalEvent::Power {
                acc_on: true,
                ignition: IgnitionState::Run,
                battery_mv: Some(13_850),
                prewake_active: false,
                stealth_dark: false,
                quiescing: false,
                power_hold_active: true,
                battery_fresh: true,
                power_phase: PowerPhase::Running,
            }),
            HalFrame::Event(HalEvent::Power {
                acc_on: false,
                ignition: IgnitionState::Off,
                battery_mv: None,
                prewake_active: true,
                stealth_dark: true,
                quiescing: true,
                power_hold_active: false,
                battery_fresh: false,
                power_phase: PowerPhase::Quiescing,
            }),
            HalFrame::Event(HalEvent::DoorUnlockWake),
            HalFrame::Event(HalEvent::ShutdownRequested {
                reason: ShutdownReason::AccOff,
                deadline_ms: 250,
            }),
            HalFrame::Event(HalEvent::WatchdogHeartbeat {
                seq: 99,
                uptime_ms: 123_456_789,
            }),
            HalFrame::Event(HalEvent::Vehicle {
                speed_kph_x10: 625,
                gear: VehicleGear::Drive,
                parking_brake: false,
                steering_deg_x10: -142,
                night_mode: true,
                dimmer_level: 5,
            }),
            HalFrame::Event(HalEvent::Tuner {
                band: RadioBand::Fm,
                freq_khz: 89_900,
                station: Some("WORT".into()),
                radio_text: Some("Back Porch Radio".into()),
                pty: Some("Public".into()),
                stereo: true,
                signal: 84,
                hd_subchannel: Some(1),
            }),
            HalFrame::Event(HalEvent::Bluetooth {
                adapter_name: "Mazda CMU".into(),
                discoverable: true,
                remaining_s: 118,
                pairable: true,
                bt_ready: true,
                devices: vec![BluetoothDevice {
                    address: "AA:BB:CC:DD:EE:FF".into(),
                    name: "Phone".into(),
                    connected: true,
                    connecting: false,
                }],
                fault: None,
            }),
            HalFrame::Event(HalEvent::BtSspRequest {
                address: "11:22:33:44:55:66".into(),
                name: "Driver Phone".into(),
                passkey: 482_910,
            }),
            HalFrame::Event(HalEvent::BtSspCleared),
            HalFrame::Event(HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::AutoRelockTimeSec,
                key: "auto_relock_time_sec".into(),
                value: VehicleSettingValue::Int(30),
            }),
            HalFrame::Event(HalEvent::Lifecycle {
                storage: GuestStorageBacking::Boot1,
                can_reboot_stock: true,
                can_uninstall: false,
                usb_update_ready: false,
                first_boot_notice: true,
                interlock_block: InterlockBlock::NotParked,
            }),
            HalFrame::Event(HalEvent::VolumeUi(VolumeUiEvent {
                display_stream: AudioStream::Media,
                latched_stream: AudioStream::Nav,
                level: 22,
                max_level: 63,
                music_muted: true,
                user_initiated: true,
                event_origin: VolumeEventOrigin::UserMute,
            })),
            HalFrame::Event(HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::Reverse,
                deadline_ms: 150,
            }),
            HalFrame::Event(HalEvent::FlightRecorder {
                chunk_index: 0,
                total_chunks: 1,
                total_entries: 42,
                dropped_entries: 0,
                text: "[     100ms] [boot] hal_ready\n".into(),
            }),
            HalFrame::Event(HalEvent::TimeObservation(TimeObservation {
                source: TimeSource::Gnss,
                valid: true,
                observed_mono_ms: 12_340,
                utc_ms: Some(1_765_315_200_000),
                utc_offset_min: Some(-360),
                dst_offset_min: Some(0),
                uncertainty_ms: Some(250),
            })),
            HalFrame::Event(HalEvent::TimeObservation(TimeObservation::invalid(
                TimeSource::Rtc,
                42_000,
            ))),
            HalFrame::Ack {
                id: 7,
                ack: HalAck {
                    status: AckStatus::InhibitedByReverse,
                    detail: "blocked while reverse engaged".into(),
                    persisted: false,
                },
            },
            HalFrame::Ack {
                id: 8,
                ack: HalAck {
                    status: AckStatus::Ok,
                    detail: String::new(),
                    persisted: true,
                },
            },
            // Every HalCommand variant
            HalFrame::Command {
                id: 1,
                want_ack: true,
                cmd: HalCommand::SetVolume {
                    level: 24,
                    stream: None,
                },
            },
            HalFrame::Command {
                id: 101,
                want_ack: true,
                cmd: HalCommand::SetVolume {
                    level: 18,
                    stream: Some(AudioStream::Nav),
                },
            },
            HalFrame::Command {
                id: 2,
                want_ack: false,
                cmd: HalCommand::AdjustVolume { delta: -2 },
            },
            HalFrame::Command {
                id: 3,
                want_ack: true,
                cmd: HalCommand::SetMute { muted: true },
            },
            HalFrame::Command {
                id: 4,
                want_ack: true,
                cmd: HalCommand::SetAudioFocus {
                    stream: AudioStream::Voice,
                    active: true,
                },
            },
            HalFrame::Command {
                id: 5,
                want_ack: false,
                cmd: HalCommand::SetVolumeHudHold { active: true },
            },
            HalFrame::Command {
                id: 6,
                want_ack: true,
                cmd: HalCommand::SetEq {
                    param: AudioEqParam::Bass,
                    value: -4,
                },
            },
            HalFrame::Command {
                id: 7,
                want_ack: true,
                cmd: HalCommand::SetBrightness { percent: 80 },
            },
            HalFrame::Command {
                id: 8,
                want_ack: true,
                cmd: HalCommand::SetBrightnessStep { step: -3 },
            },
            HalFrame::Command {
                id: 9,
                want_ack: true,
                cmd: HalCommand::SetNightMode {
                    mode: NightModePolicy::Night,
                },
            },
            HalFrame::Command {
                id: 10,
                want_ack: true,
                cmd: HalCommand::SetScreenOff { off: true },
            },
            HalFrame::Command {
                id: 11,
                want_ack: true,
                cmd: HalCommand::SetScreenOffTimeout {
                    seconds: 30,
                    wake_for_nav: Some(true),
                },
            },
            HalFrame::Command {
                id: 12,
                want_ack: true,
                cmd: HalCommand::ClaimDrmMaster,
            },
            HalFrame::Command {
                id: 112,
                want_ack: true,
                cmd: HalCommand::SetNightTrimStep { step: -4 },
            },
            HalFrame::Command {
                id: 113,
                want_ack: true,
                cmd: HalCommand::DrmYielded,
            },
            HalFrame::Command {
                id: 114,
                want_ack: true,
                cmd: HalCommand::SetBacklightScale {
                    scale_pct: 28,
                    ramp_ms: 380,
                },
            },
            HalFrame::Command {
                id: 13,
                want_ack: true,
                cmd: HalCommand::TuneRadio {
                    band: RadioBand::Am,
                    freq_khz: 1010,
                },
            },
            HalFrame::Command {
                id: 14,
                want_ack: false,
                cmd: HalCommand::SeekRadio { up: true },
            },
            HalFrame::Command {
                id: 15,
                want_ack: true,
                cmd: HalCommand::SetHudNav {
                    source: HudGuidanceSource::Carplay,
                    maneuver: "turn_left".into(),
                    distance_m: 350,
                    road: Some("Main St".into()),
                    speed_limit_kph: Some(50),
                },
            },
            HalFrame::Command {
                id: 16,
                want_ack: true,
                cmd: HalCommand::SetHudBrightness { percent: 60 },
            },
            HalFrame::Command {
                id: 17,
                want_ack: true,
                cmd: HalCommand::ClearHud {
                    source: HudGuidanceSource::Carplay,
                },
            },
            HalFrame::Command {
                id: 18,
                want_ack: true,
                cmd: HalCommand::SetVehicleSetting {
                    key_id: VehicleSettingKey::WalkAwayLock,
                    key: "walk_away_lock".into(),
                    value: VehicleSettingValue::Bool(true),
                },
            },
            HalFrame::Command {
                id: 19,
                want_ack: true,
                cmd: HalCommand::BtStartPairing,
            },
            HalFrame::Command {
                id: 20,
                want_ack: true,
                cmd: HalCommand::BtCancelPairing,
            },
            HalFrame::Command {
                id: 21,
                want_ack: true,
                cmd: HalCommand::BtRespondSsp {
                    address: "11:22:33:44:55:66".into(),
                    accepted: true,
                },
            },
            HalFrame::Command {
                id: 22,
                want_ack: true,
                cmd: HalCommand::BtConnect {
                    address: "11:22:33:44:55:66".into(),
                },
            },
            HalFrame::Command {
                id: 23,
                want_ack: true,
                cmd: HalCommand::BtDisconnect {
                    address: "11:22:33:44:55:66".into(),
                },
            },
            HalFrame::Command {
                id: 24,
                want_ack: true,
                cmd: HalCommand::BtForget {
                    address: "11:22:33:44:55:66".into(),
                },
            },
            HalFrame::Command {
                id: 25,
                want_ack: true,
                cmd: HalCommand::BtClearAll,
            },
            HalFrame::Command {
                id: 125,
                want_ack: true,
                cmd: HalCommand::SetRadioCoex {
                    wifi_priority: true,
                },
            },
            HalFrame::Command {
                id: 26,
                want_ack: true,
                cmd: HalCommand::PowerHold { hold: true },
            },
            HalFrame::Command {
                id: 27,
                want_ack: true,
                cmd: HalCommand::GuestReady {
                    caps: GUEST_CAP_REVERSE_RENDER,
                },
            },
            HalFrame::Command {
                id: 127,
                want_ack: true,
                cmd: HalCommand::GuestReady { caps: 0 },
            },
            HalFrame::Command {
                id: 28,
                want_ack: true,
                cmd: HalCommand::PowerdownReady,
            },
            HalFrame::Command {
                id: 29,
                want_ack: false,
                cmd: HalCommand::GuestHeartbeat { seq: 42 },
            },
            HalFrame::Command {
                id: 30,
                want_ack: true,
                cmd: HalCommand::SyncGuestStorage,
            },
            HalFrame::Command {
                id: 31,
                want_ack: true,
                cmd: HalCommand::RebootStock,
            },
            HalFrame::Command {
                id: 133,
                want_ack: true,
                cmd: HalCommand::EnterBootMenu,
            },
            HalFrame::Command {
                id: 32,
                want_ack: true,
                cmd: HalCommand::Uninstall,
            },
            HalFrame::Command {
                id: 33,
                want_ack: true,
                cmd: HalCommand::UsbUpdate {
                    mode: UsbUpdateMode::Install,
                },
            },
            HalFrame::Command {
                id: 132,
                want_ack: true,
                cmd: HalCommand::UsbUpdate {
                    mode: UsbUpdateMode::Try,
                },
            },
            HalFrame::Event(HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::BootPrompt,
                deadline_ms: crate::BOOT_PROMPT_YIELD_TIMEOUT_MS as u16,
            }),
            HalFrame::Event(HalEvent::UsbBundleReady(UsbBundleInfo {
                present: true,
                can_install: true,
                has_initramfs: true,
                schema: 1,
                kernel_bytes: 4_123_456,
                initramfs_bytes: 5_123_456,
                total_bytes: 9_292_590,
                name: "Greenlight".into(),
                version: "0.5.0".into(),
                board: "mazda-gen1-imx6q".into(),
                sha256: "a".repeat(64),
                bundle_dir: "/run/mzd/usb-bundle/sda1".into(),
            })),
            HalFrame::Event(HalEvent::UsbBundleReady(UsbBundleInfo {
                present: true,
                can_install: false,
                has_initramfs: false,
                schema: 1,
                kernel_bytes: 3_000_000,
                initramfs_bytes: 0,
                total_bytes: 3_050_000,
                name: String::new(),
                version: String::new(),
                board: "mazda-gen1-imx6q".into(),
                sha256: "c".repeat(64),
                bundle_dir: "/run/mzd/usb-bundle/sdb1".into(),
            })),
            HalFrame::Event(HalEvent::UsbBundleReady(UsbBundleInfo::absent())),
            HalFrame::Event(HalEvent::Powertrain(PowertrainTelemetry {
                engine_rpm: Some(1_478),
                pcm_speed_kph_x100: Some(2_506),
                accel_pedal_raw: Some(145),
                coolant_temp_c: Some(85),
                baro_kpa: Some(98),
                odometer_km: Some(123_456),
                ambient_temp_c: Some(-3),
                can_battery_mv: Some(14_500),
                fuel_level_raw: Some(60),
                steering_torque: Some(-30),
                epas_assist_power: Some(15),
            })),
            HalFrame::Event(HalEvent::Powertrain(PowertrainTelemetry::default())),
            HalFrame::Command {
                id: 133,
                want_ack: true,
                cmd: HalCommand::DumpFlightRecorder,
            },
            HalFrame::Command {
                id: 34,
                want_ack: true,
                cmd: HalCommand::CameraTestPattern { enabled: true },
            },
            // Every SimInject variant (0x0F00)
            HalFrame::Command {
                id: 35,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::Reverse {
                    engaged: true,
                    source: ReverseSource::Sim,
                }),
            },
            HalFrame::Command {
                id: 36,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::Acc {
                    on: true,
                    ignition: IgnitionState::Run,
                }),
            },
            HalFrame::Command {
                id: 37,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::DoorUnlockWake),
            },
            HalFrame::Command {
                id: 38,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::BatteryMv { mv: 13_400 }),
            },
            HalFrame::Command {
                id: 39,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::Vehicle {
                    speed_kph_x10: 420,
                    steering_deg_x10: 95,
                    gear: VehicleGear::Drive,
                    parking_brake: false,
                }),
            },
            HalFrame::Command {
                id: 40,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::Illumination {
                    night_mode: true,
                    dimmer_level: 3,
                }),
            },
            HalFrame::Command {
                id: 41,
                want_ack: false,
                cmd: HalCommand::SimInject(SimInject::Input(MzdInputEvent::button(
                    2500,
                    crate::input::CarKey::Home,
                    true,
                    7,
                ))),
            },
            HalFrame::Command {
                id: 42,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::Tuner {
                    band: RadioBand::Fm,
                    freq_khz: 89_900,
                    signal: 90,
                    stereo: true,
                    station: Some("WORT".into()),
                    radio_text: Some("Sim Broadcast".into()),
                }),
            },
            HalFrame::Command {
                id: 43,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::AmpProfile { bose_amp: false }),
            },
            HalFrame::Command {
                id: 44,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::CameraSignal {
                    signal: CameraSignalState::Locked,
                    standard: VideoStandard::Ntsc,
                    power_good: true,
                }),
            },
            HalFrame::Command {
                id: 45,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::TimeObservation(TimeObservation {
                    source: TimeSource::Rtc,
                    valid: true,
                    observed_mono_ms: 9_876,
                    utc_ms: Some(172_065_600_000), // 1975-06-15T12:00:00Z
                    utc_offset_min: None,
                    dst_offset_min: None,
                    uncertainty_ms: Some(1_000),
                })),
            },
            HalFrame::Command {
                id: 46,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::UsbBundle(UsbBundleInfo {
                    present: true,
                    can_install: true,
                    has_initramfs: true,
                    schema: 1,
                    kernel_bytes: 4_123_456,
                    initramfs_bytes: 5_123_456,
                    total_bytes: 9_292_590,
                    name: "Sim OS".into(),
                    version: "1.0".into(),
                    board: "mazda-gen1-imx6q".into(),
                    sha256: "b".repeat(64),
                    bundle_dir: "/run/mzd/usb-bundle/sim".into(),
                })),
            },
            HalFrame::Command {
                id: 47,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::UsbBundle(UsbBundleInfo::absent())),
            },
            HalFrame::Command {
                id: 48,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::Powertrain(PowertrainTelemetry {
                    engine_rpm: Some(1_020),
                    coolant_temp_c: Some(33),
                    baro_kpa: Some(96),
                    ..PowertrainTelemetry::default()
                })),
            },
            HalFrame::Event(HalEvent::GnssFix(GnssFixObservation {
                observed_mono_ms: 42_500,
                utc_ms: Some(1_775_845_797_000),
                fix_quality: GnssFixQuality::Gps,
                satellites: 9,
                lat_e7: Some(342_402_940),
                lon_e7: Some(-778_816_837),
                alt_mm: Some(12_340),
                geoid_sep_mm: Some(-33_800),
                speed_cm_s: Some(643),
                heading_mdeg: Some(180_250),
                hdop_e2: Some(125),
                nmea_sentences: vec![
                    "$GPGGA,182957.000,3414.41764,N,07752.90102,W,1,09,1.25,12.34,M,-33.80,M,,*6F"
                        .to_owned(),
                    "$GPRMC,182957.000,A,3414.41764,N,07752.90102,W,12.50,180.25,100426,,,A*4A"
                        .to_owned(),
                    "$GPVTG,180.25,T,,M,12.50,N,23.15,K,A*30".to_owned(),
                ],
            })),
            HalFrame::Event(HalEvent::GnssFix(GnssFixObservation::default())),
            HalFrame::Command {
                id: 49,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::GnssFix(GnssFixObservation {
                    observed_mono_ms: 43_500,
                    utc_ms: Some(1_775_845_798_000),
                    fix_quality: GnssFixQuality::Dgps,
                    satellites: 11,
                    lat_e7: Some(342_402_940),
                    lon_e7: Some(-778_816_837),
                    alt_mm: Some(12_340),
                    geoid_sep_mm: None,
                    speed_cm_s: Some(0),
                    heading_mdeg: None,
                    hdop_e2: Some(90),
                    nmea_sentences: vec!["$GPHDT,180.2,T*3E".to_owned()],
                })),
            },
        ];

        for frame in frames {
            roundtrip(frame);
        }
    }

    #[test]
    fn gnss_fix_codec_fails_closed_on_bad_checksum_overflow_and_bounds() {
        let mut bad_csum = GnssFixObservation::default();
        bad_csum.nmea_sentences.push(
            "$GPRMC,182957.000,A,3414.41764,N,07752.90102,W,12.50,180.25,100426,,,A*00".to_owned(),
        );
        assert!(matches!(
            HalFrame::Event(HalEvent::GnssFix(bad_csum)).encode(),
            Err(ProtocolError::InvalidField("gnss.nmea_sentence"))
        ));

        let mut proprietary = GnssFixObservation::default();
        proprietary
            .nmea_sentences
            .push("$PSTMCPU,100,-1,98*4E".to_owned());
        assert!(matches!(
            HalFrame::Event(HalEvent::GnssFix(proprietary)).encode(),
            Err(ProtocolError::InvalidField("gnss.nmea_sentence"))
        ));

        let mut too_many = GnssFixObservation::default();
        for _ in 0..5 {
            too_many.nmea_sentences.push("$GPHDT,180.2,T*3E".to_owned());
        }
        assert!(matches!(
            HalFrame::Event(HalEvent::GnssFix(too_many)).encode(),
            Err(ProtocolError::InvalidField("gnss.nmea_sentences"))
        ));

        let bad_lat = GnssFixObservation {
            lat_e7: Some(900_000_001),
            lon_e7: Some(0),
            ..GnssFixObservation::default()
        };
        assert!(matches!(
            HalFrame::Event(HalEvent::GnssFix(bad_lat)).encode(),
            Err(ProtocolError::InvalidField("gnss.lat_e7"))
        ));

        let bad_hdg = GnssFixObservation {
            heading_mdeg: Some(360_001),
            ..GnssFixObservation::default()
        };
        assert!(matches!(
            HalFrame::Event(HalEvent::GnssFix(bad_hdg)).encode(),
            Err(ProtocolError::InvalidField("gnss.heading_mdeg"))
        ));
    }

    #[test]
    fn fail_closed_on_bad_magic_oversized_truncated_and_unknown_opcode() {
        // Bad magic/version (0x4D02 instead of 0x4D01)
        let bad_magic = MzdHalHdr {
            magic_ver: 0x4D02,
            op: HalOpcode::CmdGuestReady as u16,
            flags: HalFlags::CMD,
            status: 0,
            id: 1,
            payload_len: 0,
        }
        .to_le_bytes();
        assert!(matches!(
            HalFrame::decode(&bad_magic),
            Err(ProtocolError::BadMagic {
                expected: 0x4D01,
                actual: 0x4D02
            })
        ));

        // Oversized payload_len (> 16 KiB)
        let huge = MzdHalHdr::new(
            HalOpcode::CmdGuestReady as u16,
            HalFlags::CMD,
            0,
            1,
            (MAX_HAL_PAYLOAD_BYTES + 4) as u32,
        )
        .to_le_bytes();
        assert!(matches!(
            HalFrame::decode(&huge),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));

        // Truncated header
        assert!(matches!(
            HalFrame::decode(&[0x01, 0x4D, 0x00]),
            Err(ProtocolError::Truncated)
        ));

        // Unknown opcode
        let unknown_op = MzdHalHdr::new(0x0999, HalFlags::CMD, 0, 1, 0).to_le_bytes();
        assert!(matches!(
            HalFrame::decode(&unknown_op),
            Err(ProtocolError::UnknownOpcode(0x0999))
        ));
    }

    #[test]
    fn hal_server_and_client_binary_socket_roundtrip() {
        let dir = std::env::temp_dir().join(format!("mzd-hal-bin-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock_path = dir.join("hal.sock");

        let srv = HalServer::bind(&sock_path).unwrap();
        let mut cli = HalClient::connect(&sock_path).unwrap();
        cli.set_nonblocking(true).unwrap();

        let mut peer = srv.accept_nonblocking().unwrap().expect("accepted client");
        assert_eq!(peer.peer_pid(), Some(std::process::id() as libc::pid_t));

        let ev = HalEvent::Display {
            backlight_pct: 70,
            scrim_alpha: 0,
            night_mode: true,
            screen_off: false,
            drm_failover: false,
            reverse_override: false,
            last_wake: Some("manual".into()),
        };
        peer.send_event(ev.clone()).unwrap();
        assert_eq!(cli.try_recv().unwrap(), Some(HalFrame::Event(ev)));

        cli.send_cmd(7, true, HalCommand::ClaimDrmMaster).unwrap();
        let rx = peer.try_recv().unwrap().expect("received cmd");
        assert_eq!(
            rx,
            HalFrame::Command {
                id: 7,
                want_ack: true,
                cmd: HalCommand::ClaimDrmMaster,
            }
        );

        let ack = HalAck {
            status: AckStatus::Ok,
            detail: "drm master released".into(),
            persisted: false,
        };
        peer.send_ack(7, ack.clone()).unwrap();
        assert_eq!(cli.try_recv().unwrap(), Some(HalFrame::Ack { id: 7, ack }));
        assert_eq!(cli.try_recv().unwrap(), None);

        // Back-to-back pipelined frames must deframe cleanly without losing bytes.
        let ev1 = HalEvent::Reverse {
            engaged: true,
            source: ReverseSource::Gpio,
        };
        let ev2 = HalEvent::DoorUnlockWake;
        let ev3 = HalEvent::ShutdownRequested {
            reason: ShutdownReason::AccOff,
            deadline_ms: 250,
        };
        peer.send_event(ev1.clone()).unwrap();
        peer.send_event(ev2.clone()).unwrap();
        peer.send_event(ev3.clone()).unwrap();
        assert_eq!(cli.try_recv().unwrap(), Some(HalFrame::Event(ev1)));
        assert_eq!(cli.try_recv().unwrap(), Some(HalFrame::Event(ev2)));
        assert_eq!(cli.try_recv().unwrap(), Some(HalFrame::Event(ev3)));
        assert_eq!(cli.try_recv().unwrap(), None);

        drop(cli);
        drop(peer);
        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn guest_ready_rejects_truncated_payload_and_typed_vehicle_setting_works_without_tlv() {
        // Canonical v1 CmdGuestReady strictly requires 4-byte { caps: u32 }; 0-byte or short
        // payloads MUST be rejected fail-closed!
        let empty_ready = MzdHalHdr::new(
            HalOpcode::CmdGuestReady as u16,
            HalFlags::CMD | HalFlags::WANT_ACK,
            0,
            55,
            0,
        )
        .to_le_bytes();
        assert!(matches!(
            HalFrame::decode(&empty_ready),
            Err(ProtocolError::Truncated)
        ));

        let mut short_ready = Vec::new();
        short_ready.extend_from_slice(
            &MzdHalHdr::new(
                HalOpcode::CmdGuestReady as u16,
                HalFlags::CMD | HalFlags::WANT_ACK,
                0,
                55,
                2,
            )
            .to_le_bytes(),
        );
        short_ready.extend_from_slice(&[0u8; 2]);
        assert!(matches!(
            HalFrame::decode(&short_ready),
            Err(ProtocolError::Truncated)
        ));

        // Canonical 4-byte CmdGuestReady { caps } round-trips cleanly.
        for caps in [
            0u32,
            GUEST_CAP_REVERSE_RENDER,
            GUEST_CAP_BOOT_UI,
            GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI,
        ] {
            let encoded = HalFrame::Command {
                id: 55,
                want_ack: true,
                cmd: HalCommand::GuestReady { caps },
            }
            .encode()
            .unwrap();
            assert_eq!(encoded.len(), MZD_HAL_HDR_SIZE + 4);
            assert_eq!(
                HalFrame::decode(&encoded).unwrap(),
                HalFrame::Command {
                    id: 55,
                    want_ack: true,
                    cmd: HalCommand::GuestReady { caps },
                }
            );
        }

        // Zero-TLV pure 8-byte typed VehicleSettingKey payload resolves canonical name cleanly
        let mut wire = Vec::new();
        let hdr = MzdHalHdr::new(
            HalOpcode::CmdSetVehicleSetting as u16,
            HalFlags::CMD | HalFlags::WANT_ACK,
            0,
            56,
            8,
        );
        wire.extend_from_slice(&hdr.to_le_bytes());
        wire.extend_from_slice(&[0, 0, (VehicleSettingKey::WalkAwayLock as u16) as u8, 0]);
        wire.extend_from_slice(&1i32.to_le_bytes());
        assert_eq!(
            HalFrame::decode(&wire).unwrap(),
            HalFrame::Command {
                id: 56,
                want_ack: true,
                cmd: HalCommand::SetVehicleSetting {
                    key_id: VehicleSettingKey::WalkAwayLock,
                    key: "walk_away_lock".into(),
                    value: VehicleSettingValue::Bool(true),
                },
            }
        );
    }

    #[test]
    fn canonical_eq_bounds_radio_grids_and_brightness_step_helpers() {
        assert_eq!(AudioEqParam::Bass.bounds(), (-6, 6));
        assert_eq!(AudioEqParam::Treble.bounds(), (-6, 6));
        assert_eq!(AudioEqParam::Fade.bounds(), (-8, 8));
        assert_eq!(AudioEqParam::Balance.bounds(), (-8, 8));
        assert_eq!(AudioEqParam::SpeedVolume.bounds(), (0, 7));
        assert_eq!(AudioEqParam::Centerpoint.bounds(), (0, 1));
        assert_eq!(AudioEqParam::Audiopilot.bounds(), (0, 1));

        assert!(AudioEqParam::Fade.is_valid(-8));
        assert!(AudioEqParam::Fade.is_valid(8));
        assert!(!AudioEqParam::Fade.is_valid(9));
        assert_eq!(AudioEqParam::SpeedVolume.clamp(12), 7);
        assert!(AudioEqParam::SpeedVolume.is_non_bose_only());
        assert!(!AudioEqParam::Bass.is_non_bose_only());
        assert!(!AudioEqParam::SpeedVolume.is_supported_on(true));
        assert!(AudioEqParam::SpeedVolume.is_supported_on(false));
        assert!(AudioEqParam::Centerpoint.is_supported_on(true));
        assert!(!AudioEqParam::Centerpoint.is_supported_on(false));
        assert_eq!(AudioEqParam::verified_mask(true), 0x6F);
        assert_eq!(AudioEqParam::verified_mask(false), 0x1F);

        let bose_descs = AudioEqParam::canonical_descriptors(true, true);
        assert_eq!(bose_descs.len(), 7);
        for d in &bose_descs {
            if d.param == AudioEqParam::SpeedVolume {
                assert_eq!(d.support, CapabilitySupport::Unsupported);
                assert!(!d.live_tx);
            } else {
                assert_eq!(d.support, CapabilitySupport::Verified);
                assert!(d.live_tx);
            }
        }
        let std_descs = AudioEqParam::canonical_descriptors(false, true);
        assert_eq!(std_descs[4].support, CapabilitySupport::Verified);
        assert!(std_descs[4].live_tx);
        assert_eq!(std_descs[5].support, CapabilitySupport::Unsupported);
        assert!(!std_descs[5].live_tx);
        assert_eq!(std_descs[6].support, CapabilitySupport::Unsupported);
        assert!(!std_descs[6].live_tx);

        assert!(RadioBand::Fm.is_valid_frequency(VehicleRegion::NorthAmerica, 89_900));
        assert!(!RadioBand::Fm.is_valid_frequency(VehicleRegion::NorthAmerica, 89_800));
        assert!(RadioBand::Fm.is_valid_frequency(VehicleRegion::Europe, 89_800));
        assert!(RadioBand::Fm.is_valid_frequency(VehicleRegion::Japan, 76_000));
        assert_eq!(
            RadioBand::Fm.step_frequency(VehicleRegion::NorthAmerica, 107_900, true),
            87_700
        );
        assert_eq!(
            RadioBand::Am.step_frequency(VehicleRegion::NorthAmerica, 530, false),
            1_710
        );

        assert_eq!(crate::brightness_step_to_percent(-5), 0);
        assert_eq!(crate::brightness_step_to_percent(0), 50);
        assert_eq!(crate::brightness_step_to_percent(5), 100);
        assert_eq!(PowerPhase::try_from(0), Ok(PowerPhase::Running));
        assert_eq!(PowerPhase::try_from(5), Ok(PowerPhase::PoweringDown));
        assert!(PowerPhase::try_from(6).is_err());

        // Legacy 0-byte CmdUsbUpdate decodes as Install; invalid mode/len fails closed.
        let legacy_usb = MzdHalHdr::new(
            HalOpcode::CmdUsbUpdate as u16,
            HalFlags::CMD | HalFlags::WANT_ACK,
            0,
            99,
            0,
        )
        .to_le_bytes();
        assert_eq!(
            HalFrame::decode(&legacy_usb).unwrap(),
            HalFrame::Command {
                id: 99,
                want_ack: true,
                cmd: HalCommand::UsbUpdate {
                    mode: UsbUpdateMode::Install,
                },
            }
        );

        let mut bad_mode = Vec::new();
        bad_mode.extend_from_slice(
            &MzdHalHdr::new(HalOpcode::CmdUsbUpdate as u16, HalFlags::CMD, 0, 100, 1).to_le_bytes(),
        );
        bad_mode.push(2);
        assert!(matches!(
            HalFrame::decode(&bad_mode),
            Err(ProtocolError::InvalidField("usb_update.mode"))
        ));

        let mut bad_len = Vec::new();
        bad_len.extend_from_slice(
            &MzdHalHdr::new(HalOpcode::CmdUsbUpdate as u16, HalFlags::CMD, 0, 101, 2).to_le_bytes(),
        );
        bad_len.extend_from_slice(&[0, 0]);
        assert!(matches!(
            HalFrame::decode(&bad_len),
            Err(ProtocolError::InvalidField("usb_update.len"))
        ));
    }

    #[test]
    fn evt_bluetooth_bt_ready_flag_roundtrip_and_legacy_backcompat() {
        // Legacy wire payload with bit 2 unset (`flags = 0x03`) MUST decode `bt_ready = false`.
        let mut legacy_payload = Vec::new();
        legacy_payload.extend_from_slice(&120u16.to_le_bytes());
        legacy_payload.push(BT_FLAG_DISCOVERABLE | BT_FLAG_PAIRABLE);
        legacy_payload.push(0);
        legacy_payload.extend_from_slice(&[0; 4]);
        push_tlv_str(&mut legacy_payload, tlv_tags::BT_ADAPTER_NAME, "Mazda").unwrap();
        let legacy_frame = finish_frame(
            HalOpcode::EvtBluetooth,
            HalFlags::EVENT,
            0,
            0,
            &legacy_payload,
        )
        .unwrap();
        assert_eq!(
            HalFrame::decode(&legacy_frame).unwrap(),
            HalFrame::Event(HalEvent::Bluetooth {
                adapter_name: "Mazda".into(),
                discoverable: true,
                remaining_s: 120,
                pairable: true,
                bt_ready: false,
                devices: Vec::new(),
                fault: None,
            })
        );

        // Ready-only (`flags = BT_FLAG_READY = 1 << 2`) roundtrips cleanly without discoverable/pairable.
        let ready_only = HalFrame::Event(HalEvent::Bluetooth {
            adapter_name: "Mazda Connect".into(),
            discoverable: false,
            remaining_s: 0,
            pairable: false,
            bt_ready: true,
            devices: Vec::new(),
            fault: None,
        });
        let encoded = ready_only.encode().unwrap();
        assert_eq!(encoded[MZD_HAL_HDR_SIZE + 2], BT_FLAG_READY);
        assert_eq!(HalFrame::decode(&encoded).unwrap(), ready_only);
    }

    #[test]
    fn cmd_set_backlight_scale_roundtrip_clamping_and_reserved_ignored() {
        // Out-of-range inputs clamp cleanly on encode; reserved byte is ignored on RX.
        let raw_over = HalFrame::Command {
            id: 77,
            want_ack: true,
            cmd: HalCommand::SetBacklightScale {
                scale_pct: 250,
                ramp_ms: 9_999,
            },
        }
        .encode()
        .unwrap();
        assert_eq!(raw_over.len(), MZD_HAL_HDR_SIZE + 4);
        assert_eq!(raw_over[MZD_HAL_HDR_SIZE], 100);
        assert_eq!(raw_over[MZD_HAL_HDR_SIZE + 1], 0);
        assert_eq!(
            u16::from_le_bytes([
                raw_over[MZD_HAL_HDR_SIZE + 2],
                raw_over[MZD_HAL_HDR_SIZE + 3]
            ]),
            BACKLIGHT_SCALE_MAX_RAMP_MS
        );
        assert_eq!(
            HalFrame::decode(&raw_over).unwrap(),
            HalFrame::Command {
                id: 77,
                want_ack: true,
                cmd: HalCommand::SetBacklightScale {
                    scale_pct: 100,
                    ramp_ms: BACKLIGHT_SCALE_MAX_RAMP_MS,
                },
            }
        );

        // Non-zero reserved byte + unclamped wire values from a peer clamp cleanly on decode.
        let mut wire = Vec::new();
        wire.extend_from_slice(
            &MzdHalHdr::new(
                HalOpcode::CmdSetBacklightScale as u16,
                HalFlags::CMD | HalFlags::WANT_ACK,
                0,
                78,
                4,
            )
            .to_le_bytes(),
        );
        wire.extend_from_slice(&[180, 0xAB, 0x88, 0x13]); // scale=180->100, rsv=0xAB ignored, ramp=5000->3000
        assert_eq!(
            HalFrame::decode(&wire).unwrap(),
            HalFrame::Command {
                id: 78,
                want_ack: true,
                cmd: HalCommand::SetBacklightScale {
                    scale_pct: 100,
                    ramp_ms: 3_000,
                },
            }
        );

        // Truncated payload fails closed.
        let mut short = Vec::new();
        short.extend_from_slice(
            &MzdHalHdr::new(
                HalOpcode::CmdSetBacklightScale as u16,
                HalFlags::CMD,
                0,
                79,
                2,
            )
            .to_le_bytes(),
        );
        short.extend_from_slice(&[28, 0]);
        assert!(matches!(
            HalFrame::decode(&short),
            Err(ProtocolError::Truncated)
        ));
    }

    #[test]
    fn wave28_energy_economy_maintenance_frames_and_guest_cap_roundtrip() {
        assert_eq!(GUEST_CAP_EXTENDED_TELEMETRY, 1 << 2);

        let eem = EnergyEconomyEvent {
            valid_mask: EEM_VALID_PULSES
                | EEM_VALID_CLUSTER_AVG
                | EEM_VALID_IELOOP_BARS
                | EEM_VALID_IELOOP_TOTALS
                | EEM_VALID_IELOOP_FLOW
                | EEM_VALID_IELOOP_WARN
                | EEM_VALID_ISTOP_STATE
                | EEM_VALID_ISTOP_READINESS
                | EEM_VALID_CYL_DEACT
                | EEM_VALID_UNITS
                | EEM_VALID_EQUIP_FLAGS
                | EEM_VALID_OIL_DETERIOR,
            odo_pulse_total: 12_345,
            fuel_pulse_total: 6_789,
            cluster_avg_fuel_raw: 793,
            svd_fuel_rate_raw: 32_500,
            svd_fuel_ieloop_raw: 1_250,
            regen_power_iel_raw: 1_000,
            elec_load_iel_raw: 578,
            istop_flags: ISTOP_FLAG_READY | ISTOP_FLAG_PT_READY | ISTOP_FLAG_LAMP_GREEN,
            regen_bar_lvl: 6,
            cap_charge_bar_lvl: 2,
            cap_to_elec_active: 1,
            energy_flow_state: 4,
            cap_soc_level: 5,
            cap_soc_pct_warn: 78,
            siss_status: 1,
            siss_engine_state: 3,
            cyl_state: 2,
            dist_unit_cfg: 2,
            fuel_unit_cfg: 1,
            regen_type: 1,
            bisg_type: 0,
            fuel_type: 1,
            oil_deteriorate_lvl: 9,
            trip_reset_sync_mode: 1,
            dcdc_flags: DCDC_FLAG_CTL_START | DCDC_FLAG_DIR_CNNCT_RLY,
            dcdc_out_u_rq: 170,
            dcdc_soc_chrg_over_u_rq: 31,
            regen_ctl_stat: 2,
        };
        let eem_ev = HalEvent::EnergyEconomy(eem);
        assert!(eem_ev.requires_extended_telemetry());
        let eem_wire = HalFrame::Event(eem_ev.clone()).encode().unwrap();
        assert_eq!(eem_wire.len(), MZD_HAL_HDR_SIZE + 48);
        // Verify trailing _reserved[4] (bytes 44..48 of payload) remain zero-filled.
        assert_eq!(&eem_wire[MZD_HAL_HDR_SIZE + 44..], &[0, 0, 0, 0]);
        assert_eq!(
            HalFrame::decode(&eem_wire).unwrap(),
            HalFrame::Event(eem_ev)
        );

        let maint = MaintenanceEvent {
            valid_mask: MAINT_VALID_OIL_DTR_PCT
                | MAINT_VALID_OIL_DTR_WARN
                | MAINT_VALID_OIL_DTR_ACTIVE
                | MAINT_VALID_OIL_DTR_RESET_ECHO
                | MAINT_VALID_OIL_LEVEL_MONITOR
                | MAINT_VALID_OIL_LEVEL_SENS_WARN
                | MAINT_VALID_MAINT_WRENCH
                | MAINT_VALID_FUEL_TYPE
                | MAINT_VALID_OLS_VARIANT,
            oil_deterioration_pct: 80,
            oil_deterioration_warn: 0,
            oil_deterioration_active: 1,
            oil_deterioration_reset_echo: 0,
            oil_level_monitor: 4,
            oil_level_sens_warn: 0,
            maint_wrench_active: 1,
            fuel_type: 1,
            ols_variant: 2,
        };
        let maint_ev = HalEvent::Maintenance(maint);
        assert!(maint_ev.requires_extended_telemetry());
        assert!(!HalEvent::DoorUnlockWake.requires_extended_telemetry());
        let maint_wire = HalFrame::Event(maint_ev.clone()).encode().unwrap();
        assert_eq!(maint_wire.len(), MZD_HAL_HDR_SIZE + 24);
        assert_eq!(
            HalFrame::decode(&maint_wire).unwrap(),
            HalFrame::Event(maint_ev)
        );

        let act = MaintenanceAction {
            action: MAINT_ACTION_SET_SCHEDULED_DIST,
            value_u8: 0,
            distance_u32: 12_000,
        };
        let act_frame = HalFrame::Command {
            id: 91,
            want_ack: true,
            cmd: HalCommand::MaintenanceAction(act),
        };
        let act_wire = act_frame.encode().unwrap();
        assert_eq!(act_wire.len(), MZD_HAL_HDR_SIZE + 8);
        assert_eq!(HalFrame::decode(&act_wire).unwrap(), act_frame);

        // Single-source `MaintenanceAction::validate()` bounds coverage:
        assert_eq!(
            MaintenanceAction::set_scheduled_dist(MAINT_SCHED_DIST_MAX).validate(),
            Ok(MaintenanceActionKind::SetScheduledDist)
        );
        assert!(
            MaintenanceAction::set_scheduled_dist(MAINT_SCHED_DIST_MAX + 1)
                .validate()
                .is_err()
        );
        for action in [
            MAINT_ACTION_RESET_SCHEDULED_MAINT,
            MAINT_ACTION_RESET_TIRE_ROTATION,
            MAINT_ACTION_RESET_OIL_CHANGE,
            MAINT_ACTION_RESET_AVG_FUEL,
        ] {
            assert!(MaintenanceAction {
                action,
                value_u8: 0,
                distance_u32: 0,
            }
            .validate()
            .is_ok());
            assert!(MaintenanceAction {
                action,
                value_u8: 1,
                distance_u32: 0,
            }
            .validate()
            .is_ok());
            assert!(MaintenanceAction {
                action,
                value_u8: 2,
                distance_u32: 0,
            }
            .validate()
            .is_err());
        }
        assert!(MaintenanceAction {
            action: MAINT_ACTION_SET_SCHEDULED_PERIOD,
            value_u8: 31,
            distance_u32: 0,
        }
        .validate()
        .is_err());
        assert!(MaintenanceAction {
            action: MAINT_ACTION_SET_SCHEDULED_PERIOD,
            value_u8: 67,
            distance_u32: 0,
        }
        .validate()
        .is_ok());
        assert!(MaintenanceAction {
            action: MAINT_ACTION_SET_SCHEDULED_PERIOD,
            value_u8: 68,
            distance_u32: 0,
        }
        .validate()
        .is_err());
        assert!(MaintenanceAction {
            action: MAINT_ACTION_SET_OIL_MONITOR_MODE,
            value_u8: 2,
            distance_u32: 0,
        }
        .validate()
        .is_ok());
        assert!(MaintenanceAction {
            action: MAINT_ACTION_SET_OIL_MONITOR_MODE,
            value_u8: 3,
            distance_u32: 0,
        }
        .validate()
        .is_err());
        assert!(MaintenanceAction {
            action: 9,
            value_u8: 0,
            distance_u32: 0,
        }
        .validate()
        .is_err());

        // Truncated payloads fail closed.
        for (op, flags, bad_len) in [
            (HalOpcode::EvtKeylessAndDriver, HalFlags::EVENT, 19u32),
            (HalOpcode::EvtBodyLightingWipers, HalFlags::EVENT, 23u32),
            (HalOpcode::EvtSafetyAndAdas, HalFlags::EVENT, 31u32),
            (HalOpcode::EvtEnergyEconomy, HalFlags::EVENT, 47u32),
            (HalOpcode::EvtMaintenance, HalFlags::EVENT, 23u32),
            (HalOpcode::EvtVehicleClock, HalFlags::EVENT, 15u32),
            (HalOpcode::CmdMaintenanceAction, HalFlags::CMD, 7u32),
        ] {
            let mut bad = Vec::new();
            bad.extend_from_slice(&MzdHalHdr::new(op as u16, flags, 0, 1, bad_len).to_le_bytes());
            bad.resize(MZD_HAL_HDR_SIZE + bad_len as usize, 0);
            assert!(matches!(
                HalFrame::decode(&bad),
                Err(ProtocolError::Truncated)
            ));
        }
    }

    #[test]
    fn keyless_body_and_safety_extended_events_roundtrip_helpers_and_merge() {
        // 1. KeylessDriverEvent (0x0019, 20 B)
        let mut kd = KeylessDriverEvent::default();
        assert!(kd.is_empty());
        assert_eq!(kd.engine_start_key, KEYLESS_START_KEY_UNSEEN);
        assert_eq!(kd.driver_id(), None);
        assert!(!kd.is_key_green());
        assert!(!kd.is_key_battery_low());
        assert!(!kd.is_key_not_found());

        kd.merge_from(&KeylessDriverEvent {
            valid_mask: KEYLESS_VALID_STATUS,
            transmitter_no: 2,
            door_lock_state: 1,
            key_flags: KEY_FLAG_GREEN | KEY_FLAG_BATTERY_LOW,
            lamp_key_red: 1,
            escl_display: 3,
            ..KeylessDriverEvent::default()
        });
        assert_eq!(kd.engine_start_key, KEYLESS_START_KEY_UNSEEN);
        assert_eq!(kd.driver_id(), None);
        assert!(kd.is_key_green());
        assert!(kd.is_key_battery_low());
        assert!(!kd.is_key_not_found());

        kd.merge_from(&KeylessDriverEvent {
            valid_mask: KEYLESS_VALID_START_KEY,
            engine_start_key: 3,
            ..KeylessDriverEvent::default()
        });
        assert_eq!(kd.driver_id(), Some(3));
        assert!(kd.is_key_green());

        // > 5 clamps to 0 (Unknown) per Stock DRIVERID_vbs_Eng_StartKey_cb.
        let mut kd_clamp = kd;
        kd_clamp.merge_from(&KeylessDriverEvent {
            valid_mask: KEYLESS_VALID_START_KEY,
            engine_start_key: 7,
            ..KeylessDriverEvent::default()
        });
        assert_eq!(kd_clamp.engine_start_key, 0);
        assert_eq!(kd_clamp.driver_id(), None);

        let kd_ev = HalEvent::KeylessAndDriver(kd);
        assert!(kd_ev.requires_extended_telemetry());
        let kd_wire = HalFrame::Event(kd_ev.clone()).encode().unwrap();
        assert_eq!(kd_wire.len(), MZD_HAL_HDR_SIZE + 20);
        assert_eq!(HalFrame::decode(&kd_wire).unwrap(), HalFrame::Event(kd_ev));

        // 2. BodyLightingWipersEvent (0x001A, 24 B)
        let mut body = BodyLightingWipersEvent::default();
        assert!(!body.any_door_ajar());
        assert!(!body.is_high_beam());
        assert!(!body.is_hazard_active());
        assert!(!body.is_brake_lamp_on());
        assert!(!body.is_front_wiper_active());

        body.merge_from(&BodyLightingWipersEvent {
            valid_mask: BODY_VALID_DOORS,
            doors_ajar_mask: DOOR_AJAR_PASSENGER | DOOR_AJAR_REAR_LEFT,
            ..BodyLightingWipersEvent::default()
        });
        assert!(body.any_door_ajar());
        assert!(!body.driver_door_ajar());
        assert!(body.passenger_door_ajar());
        assert!(body.rear_left_door_ajar());
        assert!(!body.rear_right_door_ajar());

        body.merge_from(&BodyLightingWipersEvent {
            valid_mask: BODY_VALID_LIGHTS_WIPERS,
            turn_hazard_mask: TURN_HAZARD_LEFT,
            exterior_lamp_mask: EXT_LAMP_PARK | EXT_LAMP_HIGH_BEAM | EXT_LAMP_FRONT_FOG,
            headlight_mode: 3,
            rls_headlight_req: 3,
            front_wiper_state: 1,
            washer_fluid_level: 0,
            brake_fluid_level: 0,
            ..BodyLightingWipersEvent::default()
        });
        body.merge_from(&BodyLightingWipersEvent {
            valid_mask: BODY_VALID_STOP_HAZARD,
            turn_hazard_mask: TURN_HAZARD_HAZARD,
            exterior_lamp_mask: EXT_LAMP_STOP,
            ..BodyLightingWipersEvent::default()
        });
        body.merge_from(&BodyLightingWipersEvent {
            valid_mask: BODY_VALID_FBCM,
            exterior_lamp_mask: EXT_LAMP_HEADLIGHT_FAULT,
            rear_wiper_active: 1,
            oil_pressure_warn: 0,
            ..BodyLightingWipersEvent::default()
        });
        assert!(body.passenger_door_ajar());
        assert!(body.is_high_beam());
        assert!(body.is_hazard_active());
        assert!(body.is_brake_lamp_on());
        assert!(body.is_front_wiper_active());
        assert_eq!(body.turn_hazard_mask, TURN_HAZARD_LEFT | TURN_HAZARD_HAZARD);
        assert_eq!(
            body.exterior_lamp_mask,
            EXT_LAMP_PARK
                | EXT_LAMP_HIGH_BEAM
                | EXT_LAMP_FRONT_FOG
                | EXT_LAMP_STOP
                | EXT_LAMP_HEADLIGHT_FAULT
        );

        let body_ev = HalEvent::BodyLightingWipers(body);
        assert!(body_ev.requires_extended_telemetry());
        let body_wire = HalFrame::Event(body_ev.clone()).encode().unwrap();
        assert_eq!(body_wire.len(), MZD_HAL_HDR_SIZE + 24);
        assert_eq!(
            HalFrame::decode(&body_wire).unwrap(),
            HalFrame::Event(body_ev)
        );

        // Regression: stateless merge_from() never creates a one-way EXT_LAMP_REAR_FOG latch
        // when BODY_VALID_LIGHTS_WIPERS is already present (dual-source 0x0101||0x0122
        // coalescing lives in stateful Layer 1 MzdCoreEngine).
        let mut no_latch = BodyLightingWipersEvent {
            valid_mask: BODY_VALID_LIGHTS_WIPERS,
            ..BodyLightingWipersEvent::default()
        };
        no_latch.merge_from(&BodyLightingWipersEvent {
            valid_mask: BODY_VALID_DOORS,
            doors_ajar_mask: DOOR_AJAR_DRIVER,
            exterior_lamp_mask: EXT_LAMP_REAR_FOG,
            ..BodyLightingWipersEvent::default()
        });
        assert_eq!(no_latch.exterior_lamp_mask & EXT_LAMP_REAR_FOG, 0);
        assert!(no_latch.driver_door_ajar());

        // Before BODY_VALID_LIGHTS_WIPERS arrives, BODY_VALID_DOORS sets and clears rear fog cleanly.
        let mut doors_first = BodyLightingWipersEvent::default();
        doors_first.merge_from(&BodyLightingWipersEvent {
            valid_mask: BODY_VALID_DOORS,
            exterior_lamp_mask: EXT_LAMP_REAR_FOG,
            ..BodyLightingWipersEvent::default()
        });
        assert_ne!(doors_first.exterior_lamp_mask & EXT_LAMP_REAR_FOG, 0);
        doors_first.merge_from(&BodyLightingWipersEvent {
            valid_mask: BODY_VALID_DOORS,
            exterior_lamp_mask: 0,
            ..BodyLightingWipersEvent::default()
        });
        assert_eq!(doors_first.exterior_lamp_mask & EXT_LAMP_REAR_FOG, 0);

        // 3. SafetyAdasEvent (0x001B, 32 B)
        let mut safety = SafetyAdasEvent::default();
        assert_eq!(safety.driver_seatbelt_buckled(), None);
        assert_eq!(safety.passenger_seatbelt_buckled(), None);
        assert!(!safety.is_tpms_warning());
        assert!(!safety.is_bsm_left_alert());
        assert!(!safety.is_bsm_right_alert());
        assert!(!safety.is_airbag_warning());

        safety.merge_from(&SafetyAdasEvent {
            valid_mask: SAFETY_VALID_RCM,
            occupant_flags: OCCUPANT_BUCKLE_DRIVER | OCCUPANT_AIRBAG_WARN,
            rcm_ril_req: 1,
            ocs_status: 1,
            pad_ind: 2,
            ..SafetyAdasEvent::default()
        });
        assert_eq!(safety.driver_seatbelt_buckled(), Some(true));
        assert_eq!(safety.passenger_seatbelt_buckled(), Some(false));
        assert!(safety.is_airbag_warning());

        safety.merge_from(&SafetyAdasEvent {
            valid_mask: SAFETY_VALID_BSM | SAFETY_VALID_TPMS | SAFETY_VALID_DSC,
            bsm_warn_left: 1,
            bsm_status: 2,
            rcta_status: 1,
            bsm_rcta_flags: BSM_RCTA_BSM_BUZZER,
            tpms_lamp: 1,
            dsc_active_flags: DSC_ACTIVE_DSC | DSC_ACTIVE_ABS,
            abs_lamp: 0,
            slip_lamp: 1,
            ..SafetyAdasEvent::default()
        });
        safety.merge_from(&SafetyAdasEvent {
            valid_mask: SAFETY_VALID_SCBS,
            scbs_status: 1,
            adas_fault_flags: ADAS_FAULT_CAM_OVERTEMP,
            ..SafetyAdasEvent::default()
        });
        safety.merge_from(&SafetyAdasEvent {
            valid_mask: SAFETY_VALID_SMARTBRAKE,
            adas_lamps_acc_ldw_hbc: [0, 0, 1],
            adas_fault_flags: ADAS_FAULT_PCS_FAIL,
            ..SafetyAdasEvent::default()
        });
        safety.merge_from(&SafetyAdasEvent {
            valid_mask: SAFETY_VALID_CCM,
            adas_fault_flags: ADAS_FAULT_RADAR_BLOCKED,
            ..SafetyAdasEvent::default()
        });
        assert!(safety.is_tpms_warning());
        assert!(safety.is_bsm_left_alert());
        assert!(!safety.is_bsm_right_alert());
        assert_eq!(
            safety.adas_fault_flags,
            ADAS_FAULT_CAM_OVERTEMP | ADAS_FAULT_PCS_FAIL | ADAS_FAULT_RADAR_BLOCKED
        );

        let safety_ev = HalEvent::SafetyAndAdas(safety);
        assert!(safety_ev.requires_extended_telemetry());
        let safety_wire = HalFrame::Event(safety_ev.clone()).encode().unwrap();
        assert_eq!(safety_wire.len(), MZD_HAL_HDR_SIZE + 32);
        assert_eq!(
            HalFrame::decode(&safety_wire).unwrap(),
            HalFrame::Event(safety_ev)
        );

        // 4. SimInject kinds 19, 20, 21 roundtrip cleanly.
        for sim in [
            SimInject::KeylessAndDriver(kd),
            SimInject::BodyLightingWipers(body),
            SimInject::SafetyAndAdas(safety),
        ] {
            let f = HalFrame::Command {
                id: 99,
                want_ack: true,
                cmd: HalCommand::SimInject(sim),
            };
            let w = f.encode().unwrap();
            assert_eq!(HalFrame::decode(&w).unwrap(), f);
        }
    }

    #[test]
    fn wave30_energy_economy_dcdc_wire_helpers_and_sim_inject() {
        let empty = EnergyEconomyEvent::default();
        assert!(empty.is_empty());
        assert!(!empty.dcdc_valid());
        assert_eq!(empty.dcdc_ctl_start(), None);
        assert_eq!(empty.dcdc_direct_connect_relay(), None);
        assert_eq!(empty.dcdc_forced_termination(), None);
        assert!(!empty.dcdc_charging_12v_recovery());
        assert_eq!(empty.ieloop_equipped(), None);
        assert_eq!(empty.istop_equipped(), None);

        // Even with non-zero raw fields, helpers remain gated on their respective valid_mask bits.
        let unvalidated = EnergyEconomyEvent {
            regen_type: 2,
            fuel_type: 10,
            dcdc_flags: DCDC_FLAG_CTL_START | DCDC_FLAG_DIR_CNNCT_RLY | DCDC_FLAG_FORCED_TERM,
            dcdc_out_u_rq: 170,
            dcdc_soc_chrg_over_u_rq: 17,
            ..EnergyEconomyEvent::default()
        };
        assert!(!unvalidated.dcdc_valid());
        assert_eq!(unvalidated.dcdc_ctl_start(), None);
        assert_eq!(unvalidated.dcdc_direct_connect_relay(), None);
        assert_eq!(unvalidated.dcdc_forced_termination(), None);
        assert!(!unvalidated.dcdc_charging_12v_recovery());
        assert_eq!(unvalidated.ieloop_equipped(), None);
        assert_eq!(unvalidated.istop_equipped(), None);

        // US i-ELOOP (regen_type=2), non-i-stop (fuel_type=1), 12V recovery cap (over_u=17).
        let us_ieloop = EnergyEconomyEvent {
            valid_mask: EEM_VALID_DCDC
                | EEM_VALID_REGEN_EQUIP
                | EEM_VALID_FUEL_EQUIP
                | EEM_VALID_EQUIP_FLAGS
                | EEM_VALID_IELOOP_WARN,
            regen_type: 2,
            fuel_type: 1,
            dcdc_flags: DCDC_FLAG_CTL_START,
            dcdc_out_u_rq: 162,
            dcdc_soc_chrg_over_u_rq: 17,
            regen_ctl_stat: 2,
            ..EnergyEconomyEvent::default()
        };
        assert!(us_ieloop.dcdc_valid());
        assert_eq!(us_ieloop.dcdc_ctl_start(), Some(true));
        assert_eq!(us_ieloop.dcdc_direct_connect_relay(), Some(false));
        assert_eq!(us_ieloop.dcdc_forced_termination(), Some(false));
        assert!(us_ieloop.dcdc_charging_12v_recovery());
        assert_eq!(us_ieloop.ieloop_equipped(), Some(true));
        assert_eq!(us_ieloop.istop_equipped(), Some(false));

        // Stock svcjcieem.so EEM_sendEquippedData @ 0x3d78: i-ELOOP iff regen_type == 2;
        // i-stop iff fuel_type in {10, 11}.
        let eu_istop_only = EnergyEconomyEvent {
            valid_mask: EEM_VALID_REGEN_EQUIP | EEM_VALID_FUEL_EQUIP | EEM_VALID_EQUIP_FLAGS,
            regen_type: 0,
            fuel_type: 10,
            ..EnergyEconomyEvent::default()
        };
        assert_eq!(eu_istop_only.ieloop_equipped(), Some(false));
        assert_eq!(eu_istop_only.istop_equipped(), Some(true));

        let eu_diesel_istop = EnergyEconomyEvent {
            valid_mask: EEM_VALID_REGEN_EQUIP | EEM_VALID_FUEL_EQUIP | EEM_VALID_EQUIP_FLAGS,
            regen_type: 1,
            fuel_type: 11,
            ..EnergyEconomyEvent::default()
        };
        assert_eq!(eu_diesel_istop.ieloop_equipped(), Some(false));
        assert_eq!(eu_diesel_istop.istop_equipped(), Some(true));

        // Direct-connect bypass relay closed + full 25V regen unlocked (over_u=31).
        let bypass = EnergyEconomyEvent {
            valid_mask: EEM_VALID_DCDC,
            dcdc_flags: DCDC_FLAG_CTL_START | DCDC_FLAG_DIR_CNNCT_RLY | DCDC_FLAG_FORCED_TERM,
            dcdc_out_u_rq: 171,
            dcdc_soc_chrg_over_u_rq: 31,
            ..EnergyEconomyEvent::default()
        };
        assert_eq!(bypass.dcdc_direct_connect_relay(), Some(true));
        assert_eq!(bypass.dcdc_forced_termination(), Some(true));
        assert!(!bypass.dcdc_charging_12v_recovery());

        // SimInject::EnergyEconomy (kind 15) wire round-trip (4 B header + 48 B payload).
        let sim_frame = HalFrame::Command {
            id: 77,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::EnergyEconomy(us_ieloop)),
        };
        let wire = sim_frame.encode().unwrap();
        assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 4 + 48);
        assert_eq!(wire[MZD_HAL_HDR_SIZE], 15);
        assert_eq!(HalFrame::decode(&wire).unwrap(), sim_frame);
    }

    #[test]
    fn hello_eq_and_setting_liveness_helpers_respect_descriptors_and_mask_fallback() {
        let mut hello = HalHello {
            board_id: "mazda-gen1".into(),
            display: [800, 480],
            has_backup_camera: true,
            has_carplay: true,
            has_tuner: true,
            has_hud: false,
            hud_support: CapabilitySupport::Unsupported,
            hud_live_tx_enabled: false,
            bose_amp: true,
            max_volume: 63,
            region: VehicleRegion::NorthAmerica,
            boot1_bytes: 2 * 1024 * 1024,
            verified_eq_mask: AudioEqParam::verified_mask(true),
            verified_bcm_mask: VehicleSettingKey::WalkAwayLock.mask_bit()
                | VehicleSettingKey::RainSensingWipers.mask_bit(),
            audio_eq: Vec::new(),
            vehicle_settings: Vec::new(),
            guest_storage: GuestStorageInfo {
                path: "/var/lib/mzd/guest/test".into(),
                backing: GuestStorageBacking::Memory,
                quota_bytes: 1024,
            },
        };

        // Empty descriptor lists fall back to masks (`Custom` is always false).
        assert!(hello.eq_descriptor(AudioEqParam::Bass).is_none());
        assert!(hello.is_eq_live(AudioEqParam::Bass));
        assert!(hello.is_eq_live(AudioEqParam::Audiopilot));
        assert!(!hello.is_eq_live(AudioEqParam::SpeedVolume));
        assert!(hello
            .setting_descriptor(VehicleSettingKey::Custom)
            .is_none());
        assert!(!hello.is_setting_live(VehicleSettingKey::Custom));
        assert!(hello.is_setting_live(VehicleSettingKey::WalkAwayLock));
        assert!(!hello.is_setting_live(VehicleSettingKey::HudHeight));

        // Populated descriptors take strict precedence over raw masks (`live_tx` required!).
        hello.audio_eq = AudioEqParam::canonical_descriptors(true, true);
        hello.audio_eq[0].live_tx = false; // Bass policy-disabled even though bit set in mask.
        assert_eq!(
            hello.eq_descriptor(AudioEqParam::Bass).unwrap().param,
            AudioEqParam::Bass
        );
        assert!(!hello.is_eq_live(AudioEqParam::Bass));
        assert!(hello.is_eq_live(AudioEqParam::Treble));
        assert!(!hello.is_eq_live(AudioEqParam::SpeedVolume));

        hello.vehicle_settings = vec![
            VehicleSettingKey::WalkAwayLock.verified_descriptor(true),
            VehicleSettingKey::RainSensingWipers.verified_descriptor(false),
            VehicleSettingDescriptor {
                key_id: VehicleSettingKey::Custom,
                key: "custom_key".into(),
                support: CapabilitySupport::Verified,
                value_kind: 0,
                live_tx: true,
            },
        ];
        assert_eq!(
            hello
                .setting_descriptor(VehicleSettingKey::WalkAwayLock)
                .unwrap()
                .key_id,
            VehicleSettingKey::WalkAwayLock
        );
        assert!(hello.is_setting_live(VehicleSettingKey::WalkAwayLock));
        assert!(!hello.is_setting_live(VehicleSettingKey::RainSensingWipers));
        assert!(!hello.is_setting_live(VehicleSettingKey::HudHeight));
        assert!(hello
            .setting_descriptor(VehicleSettingKey::Custom)
            .is_none());
        assert!(!hello.is_setting_live(VehicleSettingKey::Custom));
    }

    #[test]
    fn energy_economy_ergonomic_helpers_cover_units_mpg_bars_and_regen_precedence() {
        let empty = EnergyEconomyEvent::default();
        assert_eq!(empty.fuel_unit(None), FuelEconomyUnit::LPer100Km);
        assert_eq!(empty.fuel_unit(Some(true)), FuelEconomyUnit::MpgUs);
        assert_eq!(empty.cluster_avg_fuel_l_per_100km_x100(), None);
        assert_eq!(empty.cluster_avg_fuel_us_mpg_x10(), None);
        assert_eq!(empty.cap_charge_bars(), None);
        assert_eq!(empty.cap_soc_pct(), None);
        assert_eq!(empty.regen_watts(), None);
        assert_eq!(empty.elec_load_watts(), None);
        assert!(!empty.is_regen_active());

        // Cluster fuel unit selection (MpgUs vs KmPerL vs LPer100Km) & override.
        let jp_metric = EnergyEconomyEvent {
            valid_mask: EEM_VALID_UNITS,
            dist_unit_cfg: 1,
            fuel_unit_cfg: 2,
            ..EnergyEconomyEvent::default()
        };
        assert_eq!(jp_metric.fuel_unit(None), FuelEconomyUnit::KmPerL);
        assert_eq!(jp_metric.fuel_unit(Some(true)), FuelEconomyUnit::MpgUs);

        let us_imperial = EnergyEconomyEvent {
            valid_mask: EEM_VALID_UNITS,
            dist_unit_cfg: 2,
            fuel_unit_cfg: 2,
            ..EnergyEconomyEvent::default()
        };
        assert_eq!(us_imperial.fuel_unit(None), FuelEconomyUnit::MpgUs);
        assert_eq!(us_imperial.fuel_unit(Some(false)), FuelEconomyUnit::KmPerL);

        // Cluster avg fuel L/100km & exact 0.1 US MPG conversion + clamp + div-by-zero safety.
        for (raw, expected_l100, expected_mpg_x10) in [
            (0u16, Some(0), Some(999)),
            (235, Some(235), Some(999)),
            (236, Some(236), Some(997)),
            (793, Some(793), Some(297)),
            (16_100, Some(16_100), Some(15)),
            (16_101, None, None),
            (0xFFFD, None, None),
            (0xFFFF, None, None),
        ] {
            let ev = EnergyEconomyEvent {
                valid_mask: EEM_VALID_CLUSTER_AVG,
                cluster_avg_fuel_raw: raw,
                ..EnergyEconomyEvent::default()
            };
            assert_eq!(ev.cluster_avg_fuel_l_per_100km_x100(), expected_l100);
            assert_eq!(ev.cluster_avg_fuel_us_mpg_x10(), expected_mpg_x10);
        }

        // Capacitor bars: 0x0147 (0..=6) takes precedence over 0x0179 (1..=6; 0/7/8 -> None).
        let bars_0147 = EnergyEconomyEvent {
            valid_mask: EEM_VALID_IELOOP_BARS | EEM_VALID_IELOOP_FLOW,
            cap_charge_bar_lvl: 4,
            cap_soc_level: 0,
            ..EnergyEconomyEvent::default()
        };
        assert_eq!(bars_0147.cap_charge_bars(), Some(4));
        for (soc, expect) in [
            (0u8, None),
            (1, Some(1)),
            (6, Some(6)),
            (7, None),
            (8, None),
        ] {
            let ev = EnergyEconomyEvent {
                valid_mask: EEM_VALID_IELOOP_FLOW,
                cap_soc_level: soc,
                ..EnergyEconomyEvent::default()
            };
            assert_eq!(ev.cap_charge_bars(), expect);
        }

        // Capacitor SOC % (0..=100; 0xFF SNA -> None) and live Watts (0xFFFF SNA -> None).
        assert_eq!(
            EnergyEconomyEvent {
                valid_mask: EEM_VALID_IELOOP_WARN,
                cap_soc_pct_warn: 82,
                ..EnergyEconomyEvent::default()
            }
            .cap_soc_pct(),
            Some(82)
        );
        assert_eq!(
            EnergyEconomyEvent {
                valid_mask: EEM_VALID_IELOOP_WARN,
                cap_soc_pct_warn: 0xFF,
                ..EnergyEconomyEvent::default()
            }
            .cap_soc_pct(),
            None
        );

        let live_w = EnergyEconomyEvent {
            valid_mask: EEM_VALID_IELOOP_TOTALS,
            regen_power_iel_raw: 1_850,
            elec_load_iel_raw: 420,
            ..EnergyEconomyEvent::default()
        };
        assert_eq!(live_w.regen_watts(), Some(1_850));
        assert_eq!(live_w.elec_load_watts(), Some(420));
        assert!(live_w.is_regen_active());

        let sna_w = EnergyEconomyEvent {
            valid_mask: EEM_VALID_IELOOP_TOTALS,
            regen_power_iel_raw: 0xFFFF,
            elec_load_iel_raw: 0xFFFF,
            ..EnergyEconomyEvent::default()
        };
        assert_eq!(sna_w.regen_watts(), None);
        assert_eq!(sna_w.elec_load_watts(), None);

        // Drive-30 precedence: live 0x0149 == 0 W overrides stale latched 0x0147 regen_bar_lvl=6!
        let stale_bar = EnergyEconomyEvent {
            valid_mask: EEM_VALID_IELOOP_TOTALS | EEM_VALID_IELOOP_BARS | EEM_VALID_IELOOP_WARN,
            regen_power_iel_raw: 0,
            regen_bar_lvl: 6,
            regen_ctl_stat: 2,
            ..EnergyEconomyEvent::default()
        };
        assert!(!stale_bar.is_regen_active());

        // Fallback to 0x0147 or 0x0112 when 0x0149 is absent or SNA (`regen_bar_lvl == 0` must NOT
        // shadow `0x0112` `regen_ctl_stat == 2`, and out-of-range SNA `regen_bar_lvl` must be false).
        assert!(EnergyEconomyEvent {
            valid_mask: EEM_VALID_IELOOP_TOTALS | EEM_VALID_IELOOP_BARS,
            regen_power_iel_raw: 0xFFFF,
            regen_bar_lvl: 3,
            ..EnergyEconomyEvent::default()
        }
        .is_regen_active());
        assert!(EnergyEconomyEvent {
            valid_mask: EEM_VALID_IELOOP_BARS | EEM_VALID_IELOOP_WARN,
            regen_bar_lvl: 0,
            regen_ctl_stat: 2,
            ..EnergyEconomyEvent::default()
        }
        .is_regen_active());
        assert!(EnergyEconomyEvent {
            valid_mask: EEM_VALID_IELOOP_TOTALS | EEM_VALID_IELOOP_BARS | EEM_VALID_IELOOP_WARN,
            regen_power_iel_raw: 0xFFFF,
            regen_bar_lvl: 0,
            regen_ctl_stat: 2,
            ..EnergyEconomyEvent::default()
        }
        .is_regen_active());
        for bad_bar in [11u8, 0x0F, 0xFF] {
            assert!(!EnergyEconomyEvent {
                valid_mask: EEM_VALID_IELOOP_BARS,
                regen_bar_lvl: bad_bar,
                ..EnergyEconomyEvent::default()
            }
            .is_regen_active());
        }
        assert!(EnergyEconomyEvent {
            valid_mask: EEM_VALID_IELOOP_WARN,
            regen_ctl_stat: 2,
            ..EnergyEconomyEvent::default()
        }
        .is_regen_active());
        assert!(!EnergyEconomyEvent {
            valid_mask: EEM_VALID_IELOOP_WARN,
            regen_ctl_stat: 1,
            ..EnergyEconomyEvent::default()
        }
        .is_regen_active());
    }

    #[test]
    fn maintenance_action_typed_constructors_and_period_encoder_all_validate() {
        // Exhaustive day-to-period checks across negative, 0..=30, 31..=1080, overflow & None.
        assert_eq!(
            MaintenanceAction::encode_scheduled_period_days(None),
            MAINT_SCHED_PERIOD_INACTIVE
        );
        assert_eq!(
            MaintenanceAction::encode_scheduled_period_days(Some(i32::MIN)),
            0
        );
        assert_eq!(MaintenanceAction::encode_scheduled_period_days(Some(-1)), 0);
        assert_eq!(MaintenanceAction::encode_scheduled_period_days(Some(0)), 0);
        assert_eq!(MaintenanceAction::encode_scheduled_period_days(Some(1)), 1);
        assert_eq!(
            MaintenanceAction::encode_scheduled_period_days(Some(30)),
            30
        );
        assert_eq!(
            MaintenanceAction::encode_scheduled_period_days(Some(31)),
            32
        );
        assert_eq!(
            MaintenanceAction::encode_scheduled_period_days(Some(60)),
            32
        );
        assert_eq!(
            MaintenanceAction::encode_scheduled_period_days(Some(61)),
            33
        );
        assert_eq!(
            MaintenanceAction::encode_scheduled_period_days(Some(1_050)),
            65
        );
        assert_eq!(
            MaintenanceAction::encode_scheduled_period_days(Some(1_051)),
            66
        );
        assert_eq!(
            MaintenanceAction::encode_scheduled_period_days(Some(1_080)),
            66
        );
        assert_eq!(
            MaintenanceAction::encode_scheduled_period_days(Some(1_081)),
            MAINT_SCHED_PERIOD_INACTIVE
        );
        assert_eq!(
            MaintenanceAction::encode_scheduled_period_days(Some(i32::MAX)),
            MAINT_SCHED_PERIOD_INACTIVE
        );
        for d in -5..=1_100 {
            let enc = MaintenanceAction::encode_scheduled_period_days(Some(d));
            assert_ne!(enc, 31, "days={d} must never encode invalid wire value 31");
            assert!(
                MaintenanceAction::set_scheduled_period_days(Some(d))
                    .validate()
                    .is_ok(),
                "days={d} encoded {enc} failed validate()"
            );
        }

        // Every typed constructor must pass validate() with exact wire fields.
        let cases = [
            (
                MaintenanceAction::poll_engine_conf(),
                MaintenanceActionKind::PollEngineConf,
                0,
                0,
            ),
            (
                MaintenanceAction::reset_oil_deterioration(),
                MaintenanceActionKind::ResetOilDeterioration,
                0,
                0,
            ),
            (
                MaintenanceAction::clear_scheduled_dist(),
                MaintenanceActionKind::SetScheduledDist,
                0,
                MAINT_SCHED_DIST_MAX,
            ),
            (
                MaintenanceAction::clear_scheduled_period(),
                MaintenanceActionKind::SetScheduledPeriod,
                MAINT_SCHED_PERIOD_INACTIVE,
                0,
            ),
            (
                MaintenanceAction::set_scheduled_period_days(None),
                MaintenanceActionKind::SetScheduledPeriod,
                MAINT_SCHED_PERIOD_INACTIVE,
                0,
            ),
            (
                MaintenanceAction::clear_scheduled_maint(),
                MaintenanceActionKind::ResetScheduledMaint,
                0,
                0,
            ),
            (
                MaintenanceAction::set_scheduled_maint_due(),
                MaintenanceActionKind::ResetScheduledMaint,
                1,
                0,
            ),
            (
                MaintenanceAction::clear_tire_rotation(),
                MaintenanceActionKind::ResetTireRotation,
                0,
                0,
            ),
            (
                MaintenanceAction::set_tire_rotation_due(),
                MaintenanceActionKind::ResetTireRotation,
                1,
                0,
            ),
            (
                MaintenanceAction::clear_oil_change(),
                MaintenanceActionKind::ResetOilChange,
                0,
                0,
            ),
            (
                MaintenanceAction::set_oil_change_due(),
                MaintenanceActionKind::ResetOilChange,
                1,
                0,
            ),
            (
                MaintenanceAction::reset_avg_fuel(),
                MaintenanceActionKind::ResetAvgFuel,
                1,
                0,
            ),
            (
                MaintenanceAction::set_oil_monitor_fixed(),
                MaintenanceActionKind::SetOilMonitorMode,
                1,
                0,
            ),
            (
                MaintenanceAction::set_oil_monitor_flexible(),
                MaintenanceActionKind::SetOilMonitorMode,
                2,
                0,
            ),
        ];
        for (act, expected_kind, expected_v, expected_d) in cases {
            assert_eq!(act.validate(), Ok(expected_kind));
            assert_eq!(act.value_u8, expected_v);
            assert_eq!(act.distance_u32, expected_d);
        }
    }

    #[test]
    fn maintenance_event_helpers_enforce_valid_bits_and_sna() {
        let mut m = MaintenanceEvent::default();
        assert_eq!(m.oil_life_pct(), None);
        assert!(!m.is_oil_warning_active());
        assert!(!m.is_wrench_active());

        // oil_deterioration_pct == 0xFF (SNA) or > 100 rejected even with valid bit set.
        m.valid_mask = MAINT_VALID_OIL_DTR_PCT;
        m.oil_deterioration_pct = 0xFF;
        assert_eq!(m.oil_life_pct(), None);
        m.oil_deterioration_pct = 101;
        assert_eq!(m.oil_life_pct(), None);

        // 100 = fresh oil, 0 = oil change due.
        m.oil_deterioration_pct = 100;
        assert_eq!(m.oil_life_pct(), Some(100));
        m.oil_deterioration_pct = 0;
        assert_eq!(m.oil_life_pct(), Some(0));

        // Warning / wrench strictly gated by valid bits.
        m.oil_deterioration_warn = 1;
        m.maint_wrench_active = 1;
        assert!(!m.is_oil_warning_active());
        assert!(!m.is_wrench_active());
        m.valid_mask |= MAINT_VALID_OIL_DTR_WARN | MAINT_VALID_MAINT_WRENCH;
        assert!(m.is_oil_warning_active());
        assert!(m.is_wrench_active());
    }

    #[test]
    fn energy_economy_km_per_l_helper_matches_factory_formula_and_clamp() {
        let mut e = EnergyEconomyEvent::default();
        assert_eq!(e.cluster_avg_fuel_km_per_l_x10(), None);

        e.valid_mask = EEM_VALID_CLUSTER_AVG;
        // <= 166 clamps to 60.0 km/L (600) with div-by-zero protection.
        for raw in [0u16, 1, 100, 166] {
            e.cluster_avg_fuel_raw = raw;
            assert_eq!(e.cluster_avg_fuel_km_per_l_x10(), Some(600), "raw={raw}");
        }
        // Strictly monotonic across boundary: 167 -> 59.9 km/L (599).
        e.cluster_avg_fuel_raw = 167;
        assert_eq!(e.cluster_avg_fuel_km_per_l_x10(), Some(599));
        // Real-car sample: 7.93 L/100km -> 12.6 km/L (126).
        e.cluster_avg_fuel_raw = 793;
        assert_eq!(e.cluster_avg_fuel_km_per_l_x10(), Some(126));
        // Upper bound 161.00 L/100km -> 0.6 km/L (6).
        e.cluster_avg_fuel_raw = 16_100;
        assert_eq!(e.cluster_avg_fuel_km_per_l_x10(), Some(6));
        // Over-range & SNA return None.
        for raw in [16_101u16, 0xFFFD, 0xFFFF] {
            e.cluster_avg_fuel_raw = raw;
            assert_eq!(e.cluster_avg_fuel_km_per_l_x10(), None, "raw={raw}");
        }
    }

    #[test]
    fn vehicle_setting_discrete_values_and_step_value_always_validate() {
        assert_eq!(
            VehicleSettingKey::InteriorLightTimeoutSec.discrete_values(),
            Some(&[7, 15, 30, 60][..])
        );
        assert_eq!(
            VehicleSettingKey::AutoRelockTimeSec.discrete_values(),
            Some(&[30, 60, 90][..])
        );
        assert_eq!(
            VehicleSettingKey::InteriorLightDoorOpenMin.discrete_values(),
            Some(&[10, 30, 60][..])
        );
        assert_eq!(
            VehicleSettingKey::HeadlightOffTimerSec.discrete_values(),
            Some(&[0, 30, 60, 90, 120][..])
        );
        assert_eq!(
            VehicleSettingKey::ComingHomeLightSec.discrete_values(),
            Some(&[0, 30, 60, 90, 120][..])
        );
        assert_eq!(VehicleSettingKey::HudHeight.discrete_values(), None);
        assert_eq!(VehicleSettingKey::WalkAwayLock.discrete_values(), None);

        // Discrete step + clamp + off-grid snap.
        assert_eq!(
            VehicleSettingKey::InteriorLightTimeoutSec.step_value(
                VehicleSettingValue::Int(7),
                1,
                None
            ),
            VehicleSettingValue::Int(15)
        );
        assert_eq!(
            VehicleSettingKey::InteriorLightTimeoutSec.step_value(
                VehicleSettingValue::Int(15),
                -5,
                None
            ),
            VehicleSettingValue::Int(7)
        );
        assert_eq!(
            VehicleSettingKey::InteriorLightTimeoutSec.step_value(
                VehicleSettingValue::Int(30),
                10,
                None
            ),
            VehicleSettingValue::Int(60)
        );
        // Off-grid 20 snaps to nearest (15), then +1 -> 30.
        assert_eq!(
            VehicleSettingKey::InteriorLightTimeoutSec.step_value(
                VehicleSettingValue::Int(20),
                1,
                None
            ),
            VehicleSettingValue::Int(30)
        );

        // DoorLockMode honors dynamic door_lock_max (MT=2, AT5=4, AT6=5).
        assert_eq!(
            VehicleSettingKey::DoorLockMode.step_value(VehicleSettingValue::Int(2), 1, Some(2)),
            VehicleSettingValue::Int(2)
        );
        assert_eq!(
            VehicleSettingKey::DoorLockMode.step_value(VehicleSettingValue::Int(4), 1, None),
            VehicleSettingValue::Int(5)
        );

        // Exhaustive check across all 31 typed keys & extreme deltas (incl. i32::MIN / i32::MAX).
        for id in 1u16..=31 {
            let key = VehicleSettingKey::try_from(id).unwrap();
            for door_max in [None, Some(2), Some(4), Some(5)] {
                let starts = [
                    VehicleSettingValue::Bool(false),
                    VehicleSettingValue::Bool(true),
                    VehicleSettingValue::Int(-999),
                    VehicleSettingValue::Int(0),
                    VehicleSettingValue::Int(17),
                    VehicleSettingValue::Int(999),
                ];
                for cur in starts {
                    for delta in [i32::MIN, -100, -1, 0, 1, 100, i32::MAX] {
                        let next = key.step_value(cur, delta, door_max);
                        assert!(
                            key.validate_value(next, door_max).is_ok(),
                            "step_value({key:?}, {cur:?}, {delta}, {door_max:?}) = {next:?} failed validation"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn overlong_hal_socket_path_reports_limit_and_hint() {
        let long_path = PathBuf::from(format!("/tmp/{}/hal.sock", "b".repeat(120)));
        let err = HalClient::connect(&long_path).err().expect("must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let msg = err.to_string();
        assert!(msg.contains("sun_path limit"), "got: {msg}");
        assert!(msg.contains("--run-dir /tmp/mzd-vm"), "got: {msg}");
        assert!(msg.contains(&long_path.display().to_string()), "got: {msg}");
    }

    #[test]
    fn hal_client_implements_as_raw_fd_and_new_sim_inject_roundtrips() {
        let dir = std::env::temp_dir().join(format!("mzd-hal-asrawfd-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock_path = dir.join("hal.sock");
        let srv = HalServer::bind(&sock_path).unwrap();
        let cli = HalClient::connect(&sock_path).unwrap();
        assert_eq!(cli.as_raw_fd(), cli.raw_fd());
        drop(cli);
        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);

        let frames = [
            HalFrame::Command {
                id: 1,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::Maintenance(MaintenanceEvent {
                    valid_mask: MAINT_VALID_OIL_DTR_PCT | MAINT_VALID_MAINT_WRENCH,
                    oil_deterioration_pct: 40,
                    maint_wrench_active: 1,
                    ..MaintenanceEvent::default()
                })),
            },
            HalFrame::Command {
                id: 2,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::BtSsp {
                    address: "11:22:33:44:55:66".to_owned(),
                    name: "Roadster".to_owned(),
                    passkey: 654_321,
                    clear: false,
                }),
            },
            HalFrame::Command {
                id: 3,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::BtSsp {
                    address: String::new(),
                    name: String::new(),
                    passkey: 0,
                    clear: true,
                }),
            },
            HalFrame::Command {
                id: 4,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::BtDevices(vec![
                    BluetoothDevice {
                        address: "11:22:33:44:55:66".to_owned(),
                        name: "Roadster".to_owned(),
                        connected: true,
                        connecting: false,
                    },
                    BluetoothDevice {
                        address: "AA:BB:CC:DD:EE:FF".to_owned(),
                        name: "Backup".to_owned(),
                        connected: false,
                        connecting: true,
                    },
                ])),
            },
            HalFrame::Command {
                id: 5,
                want_ack: true,
                cmd: HalCommand::SimInject(SimInject::BtDevices(Vec::new())),
            },
        ];
        for f in frames {
            let raw = f.encode().unwrap();
            let dec = HalFrame::decode(&raw).unwrap();
            assert_eq!(dec, f);
        }
    }

    #[test]
    fn energy_economy_merge_from_preserves_dcdc_flags_on_ff_sentinel() {
        // Fresh state with sentinel 0xFF initializes dcdc_flags to 0 (never leaking 0xFF).
        let mut fresh = EnergyEconomyEvent::default();
        fresh.merge_from(&EnergyEconomyEvent {
            valid_mask: EEM_VALID_DCDC,
            dcdc_flags: 0xFF,
            dcdc_out_u_rq: 145,
            dcdc_soc_chrg_over_u_rq: 17,
            ..EnergyEconomyEvent::default()
        });
        assert_eq!(fresh.dcdc_flags, 0);
        assert_eq!(fresh.dcdc_out_u_rq, 145);
        assert_eq!(fresh.dcdc_soc_chrg_over_u_rq, 17);

        // Existing DCDC_FLAG_CTL_START stays intact across sparse voltage-only merge (dcdc_flags=0xFF).
        let mut live = EnergyEconomyEvent {
            valid_mask: EEM_VALID_DCDC,
            dcdc_flags: DCDC_FLAG_CTL_START,
            dcdc_out_u_rq: 160,
            dcdc_soc_chrg_over_u_rq: 31,
            ..EnergyEconomyEvent::default()
        };
        live.merge_from(&EnergyEconomyEvent {
            valid_mask: EEM_VALID_DCDC,
            dcdc_flags: 0xFF,
            dcdc_out_u_rq: 0,
            dcdc_soc_chrg_over_u_rq: 17,
            ..EnergyEconomyEvent::default()
        });
        assert_eq!(live.dcdc_flags, DCDC_FLAG_CTL_START);
        assert_eq!(live.dcdc_out_u_rq, 160);
        assert_eq!(live.dcdc_soc_chrg_over_u_rq, 17);

        // Explicit dcdc_flags = 0 clears DCDC_FLAG_CTL_START cleanly.
        live.merge_from(&EnergyEconomyEvent {
            valid_mask: EEM_VALID_DCDC,
            dcdc_flags: 0,
            dcdc_out_u_rq: 0,
            dcdc_soc_chrg_over_u_rq: 0,
            ..EnergyEconomyEvent::default()
        });
        assert_eq!(live.dcdc_flags, 0);
        assert_eq!(live.dcdc_out_u_rq, 160);
        assert_eq!(live.dcdc_soc_chrg_over_u_rq, 17);
    }

    #[test]
    fn vehicle_clock_event_roundtrip_sna_rejection_and_grt_mono_anchoring() {
        let mut vc = VehicleClockEvent::default();
        assert!(vc.is_empty());
        assert_eq!(vc.global_real_time_ds(), None);
        assert_eq!(vc.ig_on_timer_s(), None);
        assert_eq!(vc.power_mode_raw(), None);

        // 1. Initial 0xBF00 (ig_on_timer_s only) sets observed_mono_ms before GRT arrives.
        vc.merge_from(&VehicleClockEvent {
            observed_mono_ms: 500,
            ig_on_timer_s: 20,
            flags: VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
            ..VehicleClockEvent::default()
        });
        assert!(!vc.is_empty());
        assert_eq!(vc.observed_mono_ms, 500);
        assert_eq!(vc.ig_on_timer_s(), Some(20));
        assert_eq!(vc.global_real_time_ds(), None);

        // 2. 0xC000 arrives with GRT + power_mode -> anchors observed_mono_ms to 1200.
        vc.merge_from(&VehicleClockEvent {
            observed_mono_ms: 1_200,
            global_real_time_ds: 0xc060_bc3b,
            flags: VEHICLE_CLOCK_FLAG_HAS_GRT | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
            power_mode_raw: 6,
            ..VehicleClockEvent::default()
        });
        assert_eq!(vc.observed_mono_ms, 1_200);
        assert_eq!(vc.global_real_time_ds(), Some(0xc060_bc3b));
        assert_eq!(vc.ig_on_timer_s(), Some(20));
        assert_eq!(vc.power_mode_raw(), Some(6));

        // 3. Subsequent interleaved 0xBF00 updates ig_on_timer_s WITHOUT skewing GRT observed_mono_ms!
        vc.merge_from(&VehicleClockEvent {
            observed_mono_ms: 1_750,
            ig_on_timer_s: 21,
            flags: VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
            ..VehicleClockEvent::default()
        });
        assert_eq!(vc.observed_mono_ms, 1_200);
        assert_eq!(vc.ig_on_timer_s(), Some(21));

        // 4. SNA sentinels are rejected fail-closed and never overwrite valid latched values.
        vc.merge_from(&VehicleClockEvent {
            observed_mono_ms: 2_000,
            global_real_time_ds: VEHICLE_CLOCK_GRT_SNA,
            ig_on_timer_s: VEHICLE_CLOCK_IG_TIMER_SNA,
            flags: VEHICLE_CLOCK_FLAG_HAS_GRT
                | VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
                | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
            power_mode_raw: VEHICLE_CLOCK_POWER_MODE_SNA,
        });
        assert_eq!(vc.observed_mono_ms, 1_200);
        assert_eq!(vc.global_real_time_ds(), Some(0xc060_bc3b));
        assert_eq!(vc.ig_on_timer_s(), Some(21));
        assert_eq!(vc.power_mode_raw(), Some(6));

        // 5. Wire roundtrip + SimInject + extended telemetry gating check.
        let ev = HalEvent::VehicleClock(vc);
        assert!(ev.requires_extended_telemetry());
        let wire = HalFrame::Event(ev.clone()).encode().unwrap();
        assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 16);
        assert_eq!(HalFrame::decode(&wire).unwrap(), HalFrame::Event(ev));

        let sim = HalFrame::Command {
            id: 99,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::VehicleClock(vc)),
        };
        let sim_wire = sim.encode().unwrap();
        assert_eq!(sim_wire.len(), MZD_HAL_HDR_SIZE + 4 + 16);
        assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
    }

    #[test]
    fn vehicle_capabilities_merge_isolation_roundtrip_and_truncation() {
        let mut caps = VehicleCapabilitiesEvent::default();
        assert!(caps.is_empty());
        assert_eq!(caps.has_bose_amp(), None);
        assert_eq!(caps.has_bsm(), None);
        assert_eq!(caps.has_ieloop(), None);
        assert_eq!(caps.has_hud_active(), None);
        assert_eq!(caps.has_psm(), None);
        assert_eq!(caps.is_lhd(), None);
        assert_eq!(caps.tire_circumference_mm(), None);

        // Unknown upper bits are ignored fail-closed.
        caps.merge_from(&VehicleCapabilitiesEvent {
            observed_blocks_mask: 1 << 30,
            feature_flags: VEH_CAP_FEAT_BOSE,
            ..VehicleCapabilitiesEvent::default()
        });
        assert!(caps.is_empty());
        assert_eq!(caps.feature_flags, 0);

        // BF11_P1 provides fallback destination_region before BF01 arrives.
        caps.merge_from(&VehicleCapabilitiesEvent {
            observed_blocks_mask: VEH_CAP_BLK_BF11_P1,
            feature_flags: VEH_CAP_FEAT_DRIVER_ID_UI | VEH_CAP_FEAT_CARPLAY_OEM,
            destination_region: 0x05,
            ..VehicleCapabilitiesEvent::default()
        });
        assert_eq!(caps.destination_region, 0x05);
        assert!(caps.has_feature(VEH_CAP_FEAT_DRIVER_ID_UI));
        assert!(caps.has_feature(VEH_CAP_FEAT_CARPLAY_OEM));

        // BF01 overrides destination_region and sets drive_type without touching BF11_P1 bits.
        caps.merge_from(&VehicleCapabilitiesEvent {
            observed_blocks_mask: VEH_CAP_BLK_BF01,
            destination_region: 0x01,
            drive_type: 0x02,
            ..VehicleCapabilitiesEvent::default()
        });
        assert_eq!(caps.destination_region, 0x01);
        assert_eq!(caps.drive_type, 0x02);
        assert!(caps.has_feature(VEH_CAP_FEAT_DRIVER_ID_UI));

        // Subsequent BF11_P1 update does NOT clobber BF01 destination_region.
        caps.merge_from(&VehicleCapabilitiesEvent {
            observed_blocks_mask: VEH_CAP_BLK_BF11_P1,
            feature_flags: VEH_CAP_FEAT_TOP_VIEW,
            destination_region: 0x99,
            ..VehicleCapabilitiesEvent::default()
        });
        assert_eq!(caps.destination_region, 0x01);
        assert!(!caps.has_feature(VEH_CAP_FEAT_DRIVER_ID_UI));
        assert!(caps.has_feature(VEH_CAP_FEAT_TOP_VIEW));

        // C104 rejects 0 and 0xFFFF SNA, accepts 1981 mm.
        caps.merge_from(&VehicleCapabilitiesEvent {
            observed_blocks_mask: VEH_CAP_BLK_C104,
            tire_circumference_mm: u16::MAX,
            ..VehicleCapabilitiesEvent::default()
        });
        assert_eq!(caps.tire_circumference_mm(), None);
        caps.merge_from(&VehicleCapabilitiesEvent {
            observed_blocks_mask: VEH_CAP_BLK_C104,
            tire_circumference_mm: 1_981,
            ..VehicleCapabilitiesEvent::default()
        });
        assert_eq!(caps.tire_circumference_mm(), Some(1_981));

        // BF10 + C103 + HEC_0134 + BF07 + BF04 merge independently.
        caps.merge_from(&VehicleCapabilitiesEvent {
            observed_blocks_mask: VEH_CAP_BLK_BF10 | VEH_CAP_BLK_C103 | VEH_CAP_BLK_HEC_0134,
            feature_flags: VEH_CAP_FEAT_BOSE
                | VEH_CAP_FEAT_IELOOP
                | VEH_CAP_FEAT_LHD
                | VEH_CAP_FEAT_HUD_ACTIVE,
            brand: 0x07,
            vehicle_type: 0x0036,
            body_style: 0x13,
            gearbox_type: 0x02,
            amp_type: 2,
            regen_type: 2,
            hud_type: 1,
            ..VehicleCapabilitiesEvent::default()
        });
        assert_eq!(caps.has_bose_amp(), Some(true));
        assert_eq!(caps.has_ieloop(), Some(true));
        assert_eq!(caps.is_lhd(), Some(true));
        assert_eq!(caps.has_hud_active(), Some(true));
        assert_eq!(caps.has_bsm(), None);

        let ev = HalEvent::VehicleCapabilities(caps);
        assert!(ev.requires_extended_telemetry());
        let wire = HalFrame::Event(ev.clone()).encode().unwrap();
        assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 32);
        assert_eq!(HalFrame::decode(&wire).unwrap(), HalFrame::Event(ev));

        // Truncated payload rejected fail-closed.
        let mut trunc_hdr = MzdHalHdr::new(
            HalOpcode::EvtVehicleCapabilities as u16,
            HalFlags::EVENT,
            0,
            0,
            31,
        );
        assert!(matches!(
            HalFrame::decode_parts(trunc_hdr, &[0u8; 31]),
            Err(ProtocolError::Truncated)
        ));
        trunc_hdr.payload_len = 0;
        assert!(matches!(
            HalFrame::decode_parts(trunc_hdr, &[]),
            Err(ProtocolError::Truncated)
        ));

        let sim = HalFrame::Command {
            id: 100,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::VehicleCapabilities(caps)),
        };
        let sim_wire = sim.encode().unwrap();
        assert_eq!(sim_wire.len(), MZD_HAL_HDR_SIZE + 4 + 32);
        assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
    }

    #[test]
    fn parking_sensors_merge_roundtrip_and_truncation() {
        let mut ps = ParkingSensorsEvent::default();
        assert!(ps.is_empty());
        assert_eq!(ps.front_zones(), None);
        assert_eq!(ps.rear_zones(), None);
        assert!(!ps.any_zone_active());

        ps.merge_from(&ParkingSensorsEvent {
            valid_mask: PARKING_VALID_SONAR_0114,
            status_flags: PARKING_STATUS_ACTIVE | PARKING_STATUS_DISP_REQ,
            sys_variation: 3,
            zones: [1, 2, 0, 4, 5, 3],
            camera_view_status: 9,
            view_system_status: 9,
        });
        assert!(ps.has_sonar());
        assert!(!ps.has_view());
        assert!(ps.is_active());
        assert!(!ps.is_error());
        assert!(ps.is_display_requested());
        assert_eq!(ps.front_zones(), Some([1, 2, 0]));
        assert_eq!(ps.rear_zones(), Some([4, 5, 3]));
        assert!(ps.any_zone_active());
        assert_eq!(ps.camera_view_status, 0);
        assert_eq!(ps.view_system_status, 0);

        // Merging 0x0102 view preserves 0x0114 sonar verbatim.
        ps.merge_from(&ParkingSensorsEvent {
            valid_mask: PARKING_VALID_VIEW_0102,
            camera_view_status: 2,
            view_system_status: 1,
            ..ParkingSensorsEvent::default()
        });
        assert!(ps.has_sonar() && ps.has_view());
        assert_eq!(ps.zones, [1, 2, 0, 4, 5, 3]);
        assert_eq!(ps.camera_view_status, 2);
        assert_eq!(ps.view_system_status, 1);

        let ev = HalEvent::ParkingSensors(ps);
        assert!(ev.requires_extended_telemetry());
        let wire = HalFrame::Event(ev.clone()).encode().unwrap();
        assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 16);
        assert_eq!(HalFrame::decode(&wire).unwrap(), HalFrame::Event(ev));

        let trunc_hdr = MzdHalHdr::new(
            HalOpcode::EvtParkingSensors as u16,
            HalFlags::EVENT,
            0,
            0,
            15,
        );
        assert!(matches!(
            HalFrame::decode_parts(trunc_hdr, &[0u8; 15]),
            Err(ProtocolError::Truncated)
        ));

        let sim = HalFrame::Command {
            id: 101,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::ParkingSensors(ps)),
        };
        let sim_wire = sim.encode().unwrap();
        assert_eq!(sim_wire.len(), MZD_HAL_HDR_SIZE + 4 + 16);
        assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
    }

    #[test]
    fn vehicle_dynamics_factory_calibration_exactness_and_source_group_clear() {
        // Verify integer brake calibration agrees 100% with IEEE-754 f64::round() across all 0..=762!
        for raw in 0u16..=762 {
            let expected = ((f64::from(raw) * 32.768) - 5000.0).round() as i16;
            assert_eq!(
                calibrate_brake_pressure_kpa(raw, 3),
                Some(expected),
                "brake_pressure_kpa mismatch at raw={raw}"
            );
        }
        assert_eq!(calibrate_brake_pressure_kpa(763, 3), None);
        assert_eq!(calibrate_brake_pressure_kpa(152, 1), None);
        assert_eq!(calibrate_brake_pressure_kpa(152, 0), None);
        assert_eq!(calibrate_brake_pressure_kpa(152, 3), Some(-19));
        assert_eq!(calibrate_brake_pressure_kpa(318, 3), Some(5420));

        // Verify integer yaw calibration agrees 100% with IEEE-754 f64::round() on representative counts.
        for cnt in [1u8, 4, 5, 6] {
            for avg in [0u32, 1154, 2032, 2047, 2048, 2841, 4093] {
                let sum = (avg * u32::from(cnt)) as u16;
                let expected =
                    (((f64::from(sum) / f64::from(cnt)) - 2047.0) * 10.0 / 26.5).round() as i16;
                assert_eq!(
                    calibrate_yaw_rate_deg_s_x10(sum, cnt),
                    Some(expected),
                    "yaw mismatch at sum={sum} cnt={cnt}"
                );
            }
            assert_eq!(
                calibrate_yaw_rate_deg_s_x10((4094 * u32::from(cnt)) as u16, cnt),
                None
            );
        }
        assert_eq!(calibrate_yaw_rate_deg_s_x10(10235, 0), None);
        assert_eq!(calibrate_yaw_rate_deg_s_x10(10235, 5), Some(0));

        // Accel range + QF checks.
        assert_eq!(calibrate_accel_cm_s2(4000, 3), Some(0));
        assert_eq!(calibrate_accel_cm_s2(3738, 3), Some(-262));
        assert_eq!(calibrate_accel_cm_s2(4264, 3), Some(264));
        assert_eq!(calibrate_accel_cm_s2(8191, 3), Some(4191));
        assert_eq!(calibrate_accel_cm_s2(8192, 3), None);
        assert_eq!(calibrate_accel_cm_s2(4000, 1), None);

        // Default sentinels & apply_source_group SNA clear without touching sibling source.
        let mut d = VehicleDynamicsEvent::default();
        assert!(d.is_empty());
        assert_eq!(d.yaw_rate_deg_s_x10, DYNAMICS_INVALID_I16);
        assert_eq!(d.lat_accel_cm_s2, DYNAMICS_INVALID_I16);
        assert_eq!(d.long_accel_cm_s2, DYNAMICS_INVALID_I16);
        assert_eq!(d.brake_pressure_kpa, DYNAMICS_INVALID_I16);

        d.apply_source_group(
            &VehicleDynamicsEvent {
                valid_mask: DYNAMICS_VALID_YAW
                    | DYNAMICS_VALID_LONG_ACCEL
                    | DYNAMICS_VALID_BRAKE_PRESSURE,
                yaw_rate_sum_raw: 11_000,
                yaw_sample_count: 5,
                yaw_rate_deg_s_x10: calibrate_yaw_rate_deg_s_x10(11_000, 5).unwrap(),
                long_accel_raw: 4_120,
                long_accel_qf: 3,
                long_accel_cm_s2: 120,
                brake_pressure_raw: 220,
                brake_pressure_qf: 3,
                brake_pressure_kpa: calibrate_brake_pressure_kpa(220, 3).unwrap(),
                ..VehicleDynamicsEvent::default()
            },
            DYNAMICS_VALID_YAW | DYNAMICS_VALID_LONG_ACCEL | DYNAMICS_VALID_BRAKE_PRESSURE,
        );
        d.apply_source_group(
            &VehicleDynamicsEvent {
                valid_mask: DYNAMICS_VALID_LAT_ACCEL,
                lat_accel_raw: 3_850,
                lat_accel_qf: 3,
                lat_accel_cm_s2: -150,
                ..VehicleDynamicsEvent::default()
            },
            DYNAMICS_VALID_LAT_ACCEL,
        );
        assert_eq!(d.lat_accel_cm_s2(), Some(-150));
        assert_eq!(d.brake_pressure_kpa(), Some(2209));

        // 0x0116 drops brake pressure to QF=0 -> clears brake bit, preserves lat accel!
        d.apply_source_group(
            &VehicleDynamicsEvent {
                valid_mask: DYNAMICS_VALID_YAW | DYNAMICS_VALID_LONG_ACCEL,
                yaw_rate_sum_raw: 10_235,
                yaw_sample_count: 5,
                yaw_rate_deg_s_x10: 0,
                long_accel_raw: 4_000,
                long_accel_qf: 3,
                long_accel_cm_s2: 0,
                brake_pressure_raw: 0xFFFF,
                brake_pressure_qf: 0,
                brake_pressure_kpa: DYNAMICS_INVALID_I16,
                ..VehicleDynamicsEvent::default()
            },
            DYNAMICS_VALID_YAW | DYNAMICS_VALID_LONG_ACCEL | DYNAMICS_VALID_BRAKE_PRESSURE,
        );
        assert_eq!(d.brake_pressure_kpa(), None);
        assert_eq!(d.brake_pressure_kpa, DYNAMICS_INVALID_I16);
        assert_eq!(d.lat_accel_cm_s2(), Some(-150));

        // Wire roundtrip + truncation + SimInject.
        let ev = HalEvent::VehicleDynamics(d);
        assert!(ev.requires_extended_telemetry());
        let wire = HalFrame::Event(ev.clone()).encode().unwrap();
        assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 24);
        assert_eq!(HalFrame::decode(&wire).unwrap(), HalFrame::Event(ev));

        let trunc_hdr = MzdHalHdr::new(
            HalOpcode::EvtVehicleDynamics as u16,
            HalFlags::EVENT,
            0,
            0,
            23,
        );
        assert!(matches!(
            HalFrame::decode_parts(trunc_hdr, &[0u8; 23]),
            Err(ProtocolError::Truncated)
        ));

        let sim = HalFrame::Command {
            id: 102,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::VehicleDynamics(d)),
        };
        let sim_wire = sim.encode().unwrap();
        assert_eq!(sim_wire.len(), MZD_HAL_HDR_SIZE + 4 + 24);
        assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
    }

    #[test]
    fn hud_status_merge_fail_closed_roundtrip_and_truncation() {
        let mut h = HudStatusEvent::default();
        assert!(h.is_empty());
        assert_eq!(h.owner, HUD_OWNER_NONE);
        assert_eq!(h.is_equipped(), None);
        assert_eq!(h.is_active(), None);
        assert_eq!(h.hud_type(), None);
        assert_eq!(h.guidance_owner(), None);
        assert_eq!(h.tsr(), None);
        assert_eq!(
            HudStatusEvent::map_wire_hud_type(0),
            Some(HUD_TYPE_MONO_COMBINER)
        );
        assert_eq!(
            HudStatusEvent::map_wire_hud_type(1),
            Some(HUD_TYPE_COLOR_COMBINER)
        );
        assert_eq!(
            HudStatusEvent::map_wire_hud_type(2),
            Some(HUD_TYPE_J78_WINDSHIELD)
        );
        assert_eq!(HudStatusEvent::map_wire_hud_type(3), None);
        assert_eq!(HudStatusEvent::map_wire_hud_type(0xFF), None);

        // Partial merge: equipped + active + type without clobbering owner or TSR.
        h.merge_from(&HudStatusEvent {
            valid_mask: HUD_VALID_EQUIPPED | HUD_VALID_ACTIVE | HUD_VALID_TYPE,
            equipped: 1,
            active: 1,
            hud_type: HUD_TYPE_MONO_COMBINER,
            owner: HudGuidanceSource::Carplay as u8,
            tsr_status: 9,
            tsr_mode: 9,
        });
        assert_eq!(h.is_equipped(), Some(true));
        assert_eq!(h.is_active(), Some(true));
        assert_eq!(h.hud_type(), Some(HUD_TYPE_MONO_COMBINER));
        assert_eq!(h.owner, HUD_OWNER_NONE);
        assert_eq!(h.tsr(), None);

        // Out-of-range type / SNA TSR / invalid owner / unknown mask bits fail closed.
        h.merge_from(&HudStatusEvent {
            valid_mask: HUD_VALID_TYPE | HUD_VALID_TSR | HUD_VALID_OWNER | (1 << 30),
            equipped: 0,
            active: 0,
            hud_type: 99,
            owner: 42,
            tsr_status: 0xFF,
            tsr_mode: 1,
        });
        assert_eq!(h.hud_type(), Some(HUD_TYPE_MONO_COMBINER));
        assert_eq!(h.tsr(), None);
        assert!(!h.has_valid(HUD_VALID_OWNER));
        assert_eq!(h.valid_mask & (1 << 30), 0);

        // Valid TSR and owner updates merge cleanly without wiping equipped/active/type.
        h.merge_from(&HudStatusEvent {
            valid_mask: HUD_VALID_TSR | HUD_VALID_OWNER,
            owner: HudGuidanceSource::Guest as u8,
            tsr_status: 2,
            tsr_mode: 1,
            ..HudStatusEvent::default()
        });
        assert_eq!(h.is_equipped(), Some(true));
        assert_eq!(h.is_active(), Some(true));
        assert_eq!(h.hud_type(), Some(HUD_TYPE_MONO_COMBINER));
        assert_eq!(h.guidance_owner(), Some(HudGuidanceSource::Guest));
        assert_eq!(h.tsr(), Some((1, 2)));

        // Wire roundtrip + truncation + SimInject.
        let ev = HalEvent::HudStatus(h);
        assert!(ev.requires_extended_telemetry());
        let wire = HalFrame::Event(ev.clone()).encode().unwrap();
        assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 12);
        assert_eq!(HalFrame::decode(&wire).unwrap(), HalFrame::Event(ev));

        let trunc_hdr = MzdHalHdr::new(HalOpcode::EvtHudStatus as u16, HalFlags::EVENT, 0, 0, 11);
        assert!(matches!(
            HalFrame::decode_parts(trunc_hdr, &[0u8; 11]),
            Err(ProtocolError::Truncated)
        ));

        let sim = HalFrame::Command {
            id: 103,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::HudStatus(h)),
        };
        let sim_wire = sim.encode().unwrap();
        assert_eq!(sim_wire.len(), MZD_HAL_HDR_SIZE + 4 + 12);
        assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
    }

    #[test]
    fn vehicle_warnings_disjoint_merge_clear_roundtrip_and_truncation() {
        let mut w = VehicleWarningsEvent::default();
        assert!(w.is_empty());
        assert!(!w.any_warning_active());
        assert_eq!(w.active_warning_count(), 0);
        assert!(!w.is_coolant_cold());
        assert!(!w.is_coolant_overheat());

        // 0x0157 sets MIL + BATTERY_CHARGING; bits outside 0x0157 mask in delta are ignored.
        w.merge_from(&VehicleWarningsEvent {
            valid_mask: WARN_SRC_0157 | (1 << 29),
            warning_bits_lo: WARN_MIL | WARN_BATTERY_CHARGING | WARN_LOW_FUEL,
            tpms_state_raw: 2,
            coolant_warn_raw: 1,
            epb_disp_raw: 1,
        });
        assert_eq!(w.valid_mask, WARN_SRC_0157);
        assert!(w.has_warning(WARN_MIL));
        assert!(w.has_warning(WARN_BATTERY_CHARGING));
        assert!(!w.has_warning(WARN_LOW_FUEL));
        assert_eq!(w.active_warning_count(), 2);
        assert_eq!(w.tpms_state_raw, 0);
        assert_eq!(w.coolant_warn_raw, 0);
        assert_eq!(w.epb_disp_raw, 0);

        // 0x0143 sets cold blue lamp (coolant_warn_raw=3 -> NOT overheat!) + LOW_FUEL + TPMS.
        w.merge_from(&VehicleWarningsEvent {
            valid_mask: WARN_SRC_0143,
            warning_bits_lo: WARN_LOW_FUEL | WARN_TPMS,
            tpms_state_raw: 1,
            coolant_warn_raw: 3,
            epb_disp_raw: 0,
        });
        assert!(w.has_warning(WARN_MIL));
        assert!(w.has_warning(WARN_BATTERY_CHARGING));
        assert!(w.has_warning(WARN_LOW_FUEL));
        assert!(w.has_warning(WARN_TPMS));
        assert!(w.is_coolant_cold());
        assert!(!w.is_coolant_overheat());
        assert_eq!(w.active_warning_count(), 4);

        // 0x0157 clears to 0 -> clears MIL & BATTERY_CHARGING while preserving 0x0143 warnings!
        w.merge_from(&VehicleWarningsEvent {
            valid_mask: WARN_SRC_0157,
            warning_bits_lo: 0,
            ..VehicleWarningsEvent::default()
        });
        assert!(!w.has_warning(WARN_MIL));
        assert!(!w.has_warning(WARN_BATTERY_CHARGING));
        assert!(w.has_warning(WARN_LOW_FUEL));
        assert!(w.has_warning(WARN_TPMS));
        assert_eq!(w.active_warning_count(), 2);

        // 0x0106 + 0x0102 + 0x0158 merge cleanly.
        w.merge_from(&VehicleWarningsEvent {
            valid_mask: WARN_SRC_0106 | WARN_SRC_0102 | WARN_SRC_0158,
            warning_bits_lo: WARN_BMS | WARN_EPB_MALFUNCTION | WARN_OVER_REV,
            epb_disp_raw: 1,
            ..VehicleWarningsEvent::default()
        });
        assert!(w.has_warning(WARN_BMS));
        assert!(w.has_warning(WARN_EPB_MALFUNCTION));
        assert!(w.has_warning(WARN_OVER_REV));
        assert_eq!(w.epb_disp_raw, 1);
        assert_eq!(w.active_warning_count(), 5);

        // Wire roundtrip + truncation + SimInject.
        let ev = HalEvent::VehicleWarnings(w);
        assert!(ev.requires_extended_telemetry());
        let wire = HalFrame::Event(ev.clone()).encode().unwrap();
        assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 24);
        assert_eq!(HalFrame::decode(&wire).unwrap(), HalFrame::Event(ev));

        let trunc_hdr = MzdHalHdr::new(
            HalOpcode::EvtVehicleWarnings as u16,
            HalFlags::EVENT,
            0,
            0,
            23,
        );
        assert!(matches!(
            HalFrame::decode_parts(trunc_hdr, &[0u8; 23]),
            Err(ProtocolError::Truncated)
        ));

        let sim = HalFrame::Command {
            id: 104,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::VehicleWarnings(w)),
        };
        let sim_wire = sim.encode().unwrap();
        assert_eq!(sim_wire.len(), MZD_HAL_HDR_SIZE + 4 + 24);
        assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
    }
}
