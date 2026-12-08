// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-copy `camera.sock` (`mzd-cam`) & `video.sock` (`mzd-vpu`) DMABUF C-ABI (`sdk/include/mzd.h`).

use std::mem::size_of;
use std::os::unix::io::RawFd;

pub const MAX_DMABUF_FDS: usize = 16;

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

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CameraSignalState {
    #[default]
    Unknown = 0,
    NoSignal = 1,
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
