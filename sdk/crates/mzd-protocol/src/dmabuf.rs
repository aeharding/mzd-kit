// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-copy `camera.sock` (`mzd-cam`) & `video.sock` (`mzd-vpu`) DMABUF C-ABI (`sdk/include/mzd.h`).

use std::mem::{offset_of, size_of};
use std::os::unix::io::RawFd;

pub const MAX_DMABUF_FDS: usize = 16;

/// Magic word for `/run/mzd/camera.shm` (`"GLPR"` little-endian).
pub const CAM_SHM_MAGIC: u32 = 0x474C_5052;
/// Fixed header size of `/run/mzd/camera.shm` in bytes (`struct mzd_cam_shm_hdr`).
pub const CAM_SHM_HEADER_SIZE: usize = 64;
/// `CamShmHeader::provider_kind` identifying `mzd-cam`.
pub const CAM_SHM_PROVIDER_MZD_CAM: u32 = 3;
/// `CamShmHeader::pixel_format` identifying 2-slot RGB565 ping-pong buffers.
pub const CAM_PIXFMT_RGB565_PINGPONG: u32 = 1;
/// `CamShmHeader::camera_signal_state` values (`0 = unknown`, `1 = warming`, `2 = locked`).
pub const CAM_SHM_SIGNAL_UNKNOWN: u32 = 0;
pub const CAM_SHM_SIGNAL_WARMING: u32 = 1;
pub const CAM_SHM_SIGNAL_LOCKED: u32 = 2;
/// Byte offset of ping-pong slot 0 in `/run/mzd/camera.shm` (4 KiB page-aligned).
pub const CAM_SHM_SLOT0_OFFSET: usize = 4_096;
/// Byte stride between ping-pong slot 0 and slot 1 (`0xA9000`, 4 KiB-aligned `>= 720*480*2`).
pub const CAM_SHM_SLOT_STRIDE_BYTES: usize = 692_224;
/// Total size of `/run/mzd/camera.shm` (`4096 + 2 * 692224 = 1_388_544` bytes).
pub const CAM_SHM_TOTAL_BYTES: usize = CAM_SHM_SLOT0_OFFSET + CAM_SHM_SLOT_STRIDE_BYTES * 2;

/// Exact 64-byte header of `/run/mzd/camera.shm` (`struct mzd_cam_shm_hdr` in `sdk/include/mzd.h`).
///
/// Byte-for-byte compatible with `CamProjectionHeader` (`bsp/daemons/mzd-cam/cam_shm_rgb565.h`):
/// - `provider_kind` @ offset `24` (`== 3` for `mzd-cam`)
/// - `demand` @ offset `28` (`1` while failover/consumer requires SHM frames, `0` when idle)
/// - `camera_signal_state` @ offset `36` (`0=unknown`, `1=warming`, `2=locked`)
/// - `active_slot` @ offset `40` (`0` or `1`)
/// - `pixel_format` @ offset `44` (`== 1` `CAM_PIXFMT_RGB565_PINGPONG`)
/// - `slot_stride_bytes` @ offset `48` (`== 692224` `0xA9000`)
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CamShmHeader {
    pub magic: u32,
    pub active: u32,
    pub frame_seq: u32,
    pub width: u32,
    pub height: u32,
    pub fps_x10: u32,
    pub provider_kind: u32,
    pub demand: u32,
    pub direct_fb: u32,
    pub camera_signal_state: u32,
    pub active_slot: u32,
    pub pixel_format: u32,
    pub slot_stride_bytes: u32,
    pub reserved_tail: [u32; 3],
}

const _: () = {
    assert!(size_of::<CamShmHeader>() == CAM_SHM_HEADER_SIZE);
    assert!(offset_of!(CamShmHeader, magic) == 0);
    assert!(offset_of!(CamShmHeader, active) == 4);
    assert!(offset_of!(CamShmHeader, frame_seq) == 8);
    assert!(offset_of!(CamShmHeader, width) == 12);
    assert!(offset_of!(CamShmHeader, height) == 16);
    assert!(offset_of!(CamShmHeader, fps_x10) == 20);
    assert!(offset_of!(CamShmHeader, provider_kind) == 24);
    assert!(offset_of!(CamShmHeader, demand) == 28);
    assert!(offset_of!(CamShmHeader, direct_fb) == 32);
    assert!(offset_of!(CamShmHeader, camera_signal_state) == 36);
    assert!(offset_of!(CamShmHeader, active_slot) == 40);
    assert!(offset_of!(CamShmHeader, pixel_format) == 44);
    assert!(offset_of!(CamShmHeader, slot_stride_bytes) == 48);
    assert!(offset_of!(CamShmHeader, reserved_tail) == 52);
};

pub const DMABUF_CMD_REGISTER_V1: u32 = 1;
pub const DMABUF_CMD_PRESENT: u32 = 2;
pub const DMABUF_CMD_STOP: u32 = 3;
pub const DMABUF_CMD_REGISTER_V2: u32 = 4;
pub const DMABUF_CMD_RELEASE: u32 = 10;

pub const FOURCC_RG16: u32 = 0x3631_4752; // 'RG16' DRM_FORMAT_RGB565
pub const FOURCC_NV12: u32 = 0x3231_564E; // 'NV12' DRM_FORMAT_NV12
pub const FOURCC_YU12: u32 = 0x3231_5559; // 'YU12' DRM_FORMAT_YUV420

pub const PRESENT_FLAG_RIGHT_EDGE_LUMA: u32 = 0x100;
pub const PRESENT_FLAG_CAM_SIGNAL: u32 = 0x200;

/// Camera video signal lock state carried on `/run/mzd/camera.sock` (`DmabufPresent::meta_word`),
/// `/run/mzd/camera.shm` (`CamShmHeader::camera_signal_state`), and `/run/mzd/state.shm`
/// (`camera_sig_state`).
///
/// Wire values (`0`/`1`/`2`) match `mzd-cam` verbatim:
/// - `Unknown = 0`: `CAM_SIGNAL_LEGACY` / unprobed (no I2C lock telemetry or daemon idle).
/// - `NoSignal = 1`: `mzd-cam` `CAM_SIGNAL_WARMING` / unlocked (ADV7182 unlocked or no camera).
/// - `Locked = 2`: `mzd-cam` `CAM_SIGNAL_LOCKED` (ADV7182 `IN_LOCK=1 && FREE_RUN_ACT=0`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CameraSignalState {
    #[default]
    Unknown = 0,
    /// `mzd-cam` `CAM_SIGNAL_WARMING` / unlocked (wire value `1`).
    NoSignal = 1,
    /// `mzd-cam` `CAM_SIGNAL_LOCKED` (wire value `2`).
    Locked = 2,
}

impl From<u8> for CameraSignalState {
    fn from(v: u8) -> Self {
        match v {
            1 => Self::NoSignal,
            2 => Self::Locked,
            _ => Self::Unknown,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmabufRegV1 {
    pub cmd: u32,
    pub count: u32,
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub u_offset: u32,
    pub v_offset: u32,
    pub uv_stride: u32,
    pub buf_size: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmabufRegV2 {
    pub cmd: u32,
    pub count: u32,
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub u_offset: u32,
    pub v_offset: u32,
    pub uv_stride: u32,
    pub buf_size: u32,
    pub fourcc: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmabufPresent {
    pub cmd: u32,
    pub buf_idx: u32,
    pub seq: u32,
    pub fps_x10: u32,
    pub meta_word: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmabufStop {
    pub cmd: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmabufRelease {
    pub cmd: u32,
    pub buf_idx: u32,
}

const _: () = {
    assert!(size_of::<DmabufRegV1>() == 36);
    assert!(size_of::<DmabufRegV2>() == 40);
    assert!(size_of::<DmabufPresent>() == 20);
    assert!(size_of::<DmabufStop>() == 4);
    assert!(size_of::<DmabufRelease>() == 8);
};

impl DmabufRegV2 {
    pub fn from_v1(v1: DmabufRegV1) -> Self {
        let fourcc = if v1.v_offset == 0 {
            FOURCC_NV12
        } else {
            FOURCC_YU12
        };
        Self {
            cmd: DMABUF_CMD_REGISTER_V2,
            count: v1.count,
            width: v1.width,
            height: v1.height,
            y_stride: v1.y_stride,
            u_offset: v1.u_offset,
            v_offset: v1.v_offset,
            uv_stride: v1.uv_stride,
            buf_size: v1.buf_size,
            fourcc,
        }
    }
}

impl DmabufPresent {
    #[inline]
    pub fn encode_right_edge_luma(avg_y: u8) -> u32 {
        PRESENT_FLAG_RIGHT_EDGE_LUMA | u32::from(avg_y)
    }

    #[inline]
    pub fn encode_camera_signal(state: CameraSignalState) -> u32 {
        PRESENT_FLAG_CAM_SIGNAL | u32::from(state as u8)
    }

    #[inline]
    pub fn right_edge_luma(&self) -> Option<u8> {
        ((self.meta_word & PRESENT_FLAG_RIGHT_EDGE_LUMA) != 0)
            .then_some((self.meta_word & 0xFF) as u8)
    }

    #[inline]
    pub fn camera_signal_state(&self) -> Option<CameraSignalState> {
        ((self.meta_word & PRESENT_FLAG_CAM_SIGNAL) != 0)
            .then_some(CameraSignalState::from((self.meta_word & 0xFF) as u8))
    }
}

impl DmabufRelease {
    #[inline]
    pub const fn new(buf_idx: u32) -> Self {
        Self {
            cmd: DMABUF_CMD_RELEASE,
            buf_idx,
        }
    }
}

/// Decoded zero-copy DMABUF IPC event from `/run/mzd/camera.sock` or `/run/mzd/video.sock`.
#[derive(Debug, PartialEq, Eq)]
pub enum DmabufEvent {
    Registered { info: DmabufRegV2, fds: Vec<RawFd> },
    Present(DmabufPresent),
    Stopped,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmabuf_present_meta_flags_are_disjoint_and_v1_infers_fourcc() {
        let luma = DmabufPresent {
            cmd: DMABUF_CMD_PRESENT,
            buf_idx: 2,
            seq: 99,
            fps_x10: 600,
            meta_word: DmabufPresent::encode_right_edge_luma(210),
        };
        assert_eq!(luma.right_edge_luma(), Some(210));
        assert_eq!(luma.camera_signal_state(), None);

        let cam = DmabufPresent {
            cmd: DMABUF_CMD_PRESENT,
            buf_idx: 1,
            seq: 42,
            fps_x10: 600,
            meta_word: DmabufPresent::encode_camera_signal(CameraSignalState::Locked),
        };
        assert_eq!(cam.camera_signal_state(), Some(CameraSignalState::Locked));
        assert_eq!(cam.right_edge_luma(), None);

        let nv12 = DmabufRegV2::from_v1(DmabufRegV1 {
            cmd: DMABUF_CMD_REGISTER_V1,
            count: 8,
            width: 800,
            height: 480,
            y_stride: 800,
            u_offset: 384_000,
            v_offset: 0,
            uv_stride: 800,
            buf_size: 576_000,
        });
        assert_eq!(nv12.fourcc, FOURCC_NV12);

        let yu12 = DmabufRegV2::from_v1(DmabufRegV1 {
            v_offset: 480_000,
            ..Default::default()
        });
        assert_eq!(yu12.fourcc, FOURCC_YU12);
    }
}
