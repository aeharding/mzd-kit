// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-protocol` — Zero-dependency binary C-ABI + TLV `/run/mzd/*` protocol crate for `mzd-kit`
//! (`docs/PROTOCOL_V1.md` + `sdk/include/mzd.h`).
//!
//! Zero JSON, zero `serde`, zero external crates beyond `libc`:
//! - [`shm`]: `/run/mzd/state.shm` — 64-byte `MZDS` atomic seqlock snapshot (`< 50 ns`).
//! - [`input`]: `/run/mzd/input.sock` — 16-byte binary 100 Hz touch / rotary / button stream (`< 5 us`).
//! - [`hal`]: `/run/mzd/hal.sock` — 16-byte header + fixed `#[repr(C)]` payloads + 4-byte-aligned TLVs.
//! - [`dmabuf`]: `/run/mzd/camera.sock` & `/run/mzd/video.sock` — zero-copy `SCM_RIGHTS` DMABUF C-ABI.
//! - [`tlv`]: Netlink-style 4-byte-aligned binary TLV helpers (`#![forbid(unsafe_code)]`).

pub mod display_shm;
pub mod dmabuf;
pub mod hal;
pub mod input;
pub mod shm;
pub mod tlv;

use std::path::{Path, PathBuf};

/// Protocol major version (`v1`).
pub const PROTOCOL_VERSION: u16 = 1;

/// Default runtime directory owned by Layer 1 (`mzd-kit`).
pub const DEFAULT_RUN_DIR: &str = "/run/mzd";
/// Environment variable overriding [`DEFAULT_RUN_DIR`] (used by `mzdd-sim` / `mzd-vm`).
pub const ENV_RUN_DIR: &str = "MZD_RUN_DIR";
/// Environment variable specifying the discovered `imx-drm` KMS node.
pub const ENV_DRM_DEVICE: &str = "MZD_DRM_DEVICE";
/// Environment variable specifying the active Guest identifier.
pub const ENV_GUEST_ID: &str = "MZD_GUEST_ID";
/// Environment variable specifying the Guest's crash-safe persistent directory.
pub const ENV_GUEST_DIR: &str = "MZD_GUEST_DIR";
/// Simulator-only display framebuffer SHM path exported exclusively by `mzd-vm`
/// (NEVER set on real car hardware).
pub const ENV_SIM_DISPLAY_SHM: &str = "MZD_SIM_DISPLAY_SHM";

pub const STATE_SHM_FILE: &str = "state.shm";
pub const CAM_SHM_FILE: &str = "camera.shm";
pub const DISPLAY_SHM_FILE: &str = "display.shm";
pub const INPUT_SOCK_FILE: &str = "input.sock";
pub const HAL_SOCK_FILE: &str = "hal.sock";
pub const CAMERA_SOCK_FILE: &str = "camera.sock";
pub const VIDEO_SOCK_FILE: &str = "video.sock";
pub const VPU_STREAM_SOCK_FILE: &str = "vpu-stream.sock";
pub const HEALTHY_FILE: &str = "healthy";

/// Hard upper bound on a single `hal.sock` frame payload (`16 KiB`).
pub const MAX_HAL_PAYLOAD_BYTES: usize = 16 * 1024;
/// Hard upper bound on a single H.264 Annex-B frame on `vpu-stream.sock` (`4 MiB`).
pub const MAX_VPU_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Upper bound of plausible 12 V automotive rail readings (`20.0 V`).
pub const MAX_PLAUSIBLE_BATTERY_MV: u16 = 20_000;

/// Hardware timing ceilings encapsulated by `mzd-kit` (milliseconds).
pub const ACC_OFF_POWER_CUT_MS: u32 = 410;
pub const GUEST_QUIESCE_BUDGET_MS: u32 = 250;
pub const MAX_POWER_HOLD_MS: u32 = 50_000;
pub const VIP_POWER_CUT_CEILING_MS: u32 = 53_000;
pub const WDI_PERIOD_MS: u32 = 400;
pub const NAV_SILENCE_HOLD_MS: u32 = 180;
pub const ESCAPE_HATCH_HOLD_MS: u32 = 5_000;

/// Resolve the active `/run/mzd` runtime directory (`$MZD_RUN_DIR` or `/run/mzd`).
pub fn runtime_dir() -> PathBuf {
    std::env::var_os(ENV_RUN_DIR)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_RUN_DIR))
}

pub fn endpoint_path(base: &Path, name: &str) -> PathBuf {
    base.join(name)
}

pub fn default_state_shm_path() -> PathBuf {
    runtime_dir().join(STATE_SHM_FILE)
}

pub fn default_camera_shm_path() -> PathBuf {
    runtime_dir().join(CAM_SHM_FILE)
}

pub fn default_input_sock_path() -> PathBuf {
    runtime_dir().join(INPUT_SOCK_FILE)
}

pub fn default_hal_sock_path() -> PathBuf {
    runtime_dir().join(HAL_SOCK_FILE)
}

pub fn default_camera_sock_path() -> PathBuf {
    runtime_dir().join(CAMERA_SOCK_FILE)
}

pub fn default_video_sock_path() -> PathBuf {
    runtime_dir().join(VIDEO_SOCK_FILE)
}

pub fn default_vpu_stream_sock_path() -> PathBuf {
    runtime_dir().join(VPU_STREAM_SOCK_FILE)
}

pub use display_shm::{
    DisplayShmGuest, DisplayShmHeader, DisplayShmHost, DISPLAY_PIXFMT_RGBA8888,
    DISPLAY_PIXFMT_XRGB8888, DISPLAY_SHM_HEADER_SIZE, DISPLAY_SHM_HEIGHT, DISPLAY_SHM_MAGIC,
    DISPLAY_SHM_PIXEL_COUNT, DISPLAY_SHM_SLOT0_OFFSET, DISPLAY_SHM_SLOT_STRIDE_BYTES,
    DISPLAY_SHM_STRIDE_BYTES, DISPLAY_SHM_TOTAL_BYTES, DISPLAY_SHM_VERSION, DISPLAY_SHM_WIDTH,
};
pub use dmabuf::{
    CamShmHeader, CameraSignalState, DmabufEvent, DmabufPresent, DmabufRegV1, DmabufRegV2,
    DmabufRelease, DmabufStop, CAM_PIXFMT_RGB565_PINGPONG, CAM_SHM_HEADER_SIZE, CAM_SHM_MAGIC,
    CAM_SHM_PROVIDER_MZD_CAM, CAM_SHM_SIGNAL_LOCKED, CAM_SHM_SIGNAL_UNKNOWN,
    CAM_SHM_SIGNAL_WARMING, CAM_SHM_SLOT0_OFFSET, CAM_SHM_SLOT_STRIDE_BYTES, CAM_SHM_TOTAL_BYTES,
    FOURCC_NV12, FOURCC_RG16, FOURCC_YU12, MAX_DMABUF_FDS, PRESENT_FLAG_CAM_SIGNAL,
    PRESENT_FLAG_RIGHT_EDGE_LUMA,
};
pub use hal::{
    tlv_tags, AckStatus, AudioEqDescriptor, AudioEqParam, AudioStream, BluetoothDevice,
    CapabilitySupport, DrmYieldReason, GuestStorageBacking, GuestStorageInfo, HalAck, HalClient,
    HalCommand, HalConn, HalEvent, HalFlags, HalFrame, HalHello, HalOpcode, HalServer,
    HudGuidanceSource, IgnitionState, InterlockBlock, MzdHalHdr, NightModePolicy, ProtocolError,
    RadioBand, ReverseSource, ShutdownReason, SimInject, VehicleGear, VehicleRegion,
    VehicleSettingDescriptor, VehicleSettingKey, VehicleSettingValue, VideoStandard,
    VolumeEventOrigin, VolumeUiEvent, GUEST_CAP_REVERSE_RENDER, MZD_HAL_HDR_SIZE,
    MZD_HAL_MAGIC_VER,
};
pub use input::{
    CarKey, InputClient, InputKind, InputPhase, InputServer, MzdInputEvent, RotaryId,
    INPUT_FLAG_L1_CONSUMED, INPUT_FLAG_REPEAT, INPUT_FLAG_REVERSE_ACTIVE, INPUT_FLAG_SIM,
    INPUT_FLAG_STEALTH_DARK, INPUT_FLAG_WAKE_CONSUMED,
};
pub use shm::{
    MzdFlags, MzdStateShm, StateShmReader, StateShmWriter, StateSnapshot, MZD_STATE_MAGIC,
    MZD_STATE_SIZE, MZD_STATE_VERSION,
};
pub use tlv::{align4, push_tlv, push_tlv_str, TlvError, TlvIter, TLV_HDR_LEN};
