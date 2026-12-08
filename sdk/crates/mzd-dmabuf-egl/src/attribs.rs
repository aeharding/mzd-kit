// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-allocation `EGL_EXT_image_dma_buf_import` attribute builder and geometry descriptors
//! tuned for i.MX6Q Vivante GC2000 (Etnaviv) + CODA960 (`NV12`/`YU12`) + IPU2 IC (`RG16`).

use mzd_protocol::{DmabufRegV1, DmabufRegV2, FOURCC_NV12, FOURCC_RG16, FOURCC_YU12};
use std::fmt;

/// DRM FourCC `'NV12'` (`DRM_FORMAT_NV12`: 2-plane Y + interleaved UV 4:2:0).
pub const DRM_FORMAT_NV12: u32 = FOURCC_NV12;
/// DRM FourCC `'YU12'` (`DRM_FORMAT_YUV420`: 3-plane Y + U + V 4:2:0).
pub const DRM_FORMAT_YUV420: u32 = FOURCC_YU12;
/// DRM FourCC `'RG16'` (`DRM_FORMAT_RGB565`: 1-plane packed 16-bit RGB565, linear).
pub const DRM_FORMAT_RGB565: u32 = FOURCC_RG16;
/// Linear DRM format modifier (`DRM_FORMAT_MOD_LINEAR`).
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

// Khronos EGL/eglext.h constants for `EGL_EXT_image_dma_buf_import(_modifiers)`.
pub const EGL_NONE: i32 = 0x3038;
pub const EGL_HEIGHT: i32 = 0x3056;
pub const EGL_WIDTH: i32 = 0x3057;
pub const EGL_EXTENSIONS: i32 = 0x3055;
pub const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
pub const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
pub const EGL_DMA_BUF_PLANE0_FD_EXT: i32 = 0x3272;
pub const EGL_DMA_BUF_PLANE0_OFFSET_EXT: i32 = 0x3273;
pub const EGL_DMA_BUF_PLANE0_PITCH_EXT: i32 = 0x3274;
pub const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: i32 = 0x3443;
pub const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: i32 = 0x3444;
pub const EGL_DMA_BUF_PLANE1_FD_EXT: i32 = 0x3275;
pub const EGL_DMA_BUF_PLANE1_OFFSET_EXT: i32 = 0x3276;
pub const EGL_DMA_BUF_PLANE1_PITCH_EXT: i32 = 0x3277;
pub const EGL_DMA_BUF_PLANE2_FD_EXT: i32 = 0x3278;
pub const EGL_DMA_BUF_PLANE2_OFFSET_EXT: i32 = 0x3279;
pub const EGL_DMA_BUF_PLANE2_PITCH_EXT: i32 = 0x327A;
pub const EGL_YUV_COLOR_SPACE_HINT_EXT: i32 = 0x327B;
pub const EGL_SAMPLE_RANGE_HINT_EXT: i32 = 0x327C;
pub const EGL_YUV_CHROMA_HORIZONTAL_SITING_HINT_EXT: i32 = 0x327D;
pub const EGL_YUV_CHROMA_VERTICAL_SITING_HINT_EXT: i32 = 0x327E;
pub const EGL_ITU_REC709_EXT: i32 = 0x3280;
pub const EGL_YUV_NARROW_RANGE_EXT: i32 = 0x3283;
pub const EGL_YUV_CHROMA_SITING_0_EXT: i32 = 0x3284;

// GLES 2.0 texture constants (Khronos GLES2/gl2.h & gl2ext.h).
pub const GL_TEXTURE_2D: u32 = 0x0DE1;
pub const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
pub const GL_TEXTURE0: u32 = 0x84C0;
pub const GL_ACTIVE_TEXTURE: u32 = 0x84E0;
pub const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
pub const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
pub const GL_TEXTURE_WRAP_S: u32 = 0x2802;
pub const GL_TEXTURE_WRAP_T: u32 = 0x2803;
pub const GL_LINEAR: i32 = 0x2601;
pub const GL_CLAMP_TO_EDGE: i32 = 0x812F;

/// Maximum attribute array length for 3-plane `YU12` + BT.709 hints + `EGL_NONE`.
pub const MAX_DMABUF_EGL_ATTRIBS: usize = 35;

/// Target GLES 2.0 texture binding required by Vivante GC2000 for a DMABUF pixel format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextureTarget {
    /// `GL_TEXTURE_2D` (`0x0DE1`) — used for 1-plane packed `DRM_FORMAT_RGB565` (`'RG16'`,
    /// IPU2 IC rear camera; zero `samplerExternalOES` required on GC2000).
    Texture2d,
    /// `GL_TEXTURE_EXTERNAL_OES` (`0x8D65`) — required for multi-planar `NV12` / `YU12`
    /// (`CODA960` H.264 decode output; pair strictly with `samplerExternalOES`).
    ExternalOes,
}

impl TextureTarget {
    #[inline]
    pub const fn gl_enum(self) -> u32 {
        match self {
            Self::Texture2d => GL_TEXTURE_2D,
            Self::ExternalOes => GL_TEXTURE_EXTERNAL_OES,
        }
    }

    #[inline]
    pub const fn is_external_oes(self) -> bool {
        matches!(self, Self::ExternalOes)
    }
}

/// Active visible pixel rectangle within a DMABUF surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl CropRect {
    #[inline]
    pub const fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    /// Normalized `(u0, v0, u_scale, v_scale)` vector ready for [`crate::shaders::FULLSCREEN_QUAD_VERT`].
    #[inline]
    pub fn normalized_uv(self, surface_w: u32, surface_h: u32) -> [f32; 4] {
        if surface_w == 0 || surface_h == 0 {
            return [0.0, 0.0, 1.0, 1.0];
        }
        let sw = surface_w as f32;
        let sh = surface_h as f32;
        [
            self.x as f32 / sw,
            self.y as f32 / sh,
            self.width as f32 / sw,
            self.height as f32 / sh,
        ]
    }
}

/// Plane layout & format geometry for a registered zero-copy DMABUF ring (`video.sock` or `camera.sock`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct DmabufGeometry {
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub u_offset: u32,
    /// Explicit V-plane byte offset for 3-plane `YU12`; `0` infers `NV12` when `fourcc == 0`.
    pub v_offset: u32,
    pub uv_stride: u32,
    pub buf_size: u32,
    /// Explicit DRM fourcc (`0` = legacy inference from `v_offset`).
    pub fourcc: u32,
    /// Active pixel crop rectangle (defaults to full `0, 0, width, height`).
    pub crop: CropRect,
}

impl DmabufGeometry {
    /// Construct a 1-plane packed `DRM_FORMAT_RGB565` (`'RG16'`) geometry (IPU2 IC camera).
    pub const fn rgb565(width: u32, height: u32, stride: u32) -> Self {
        Self {
            width,
            height,
            y_stride: stride,
            u_offset: 0,
            v_offset: 0,
            uv_stride: 0,
            buf_size: stride.saturating_mul(height),
            fourcc: DRM_FORMAT_RGB565,
            crop: CropRect::full(width, height),
        }
    }

    /// Construct a 2-plane `DRM_FORMAT_NV12` geometry (CODA960 H.264 video).
    pub const fn nv12(
        width: u32,
        height: u32,
        y_stride: u32,
        uv_offset: u32,
        uv_stride: u32,
    ) -> Self {
        Self {
            width,
            height,
            y_stride,
            u_offset: uv_offset,
            v_offset: 0,
            uv_stride,
            buf_size: uv_offset.saturating_add(uv_stride.saturating_mul(height / 2)),
            fourcc: DRM_FORMAT_NV12,
            crop: CropRect::full(width, height),
        }
    }

    /// Resolve explicit or legacy-inferred DRM FourCC.
    #[inline]
    pub const fn resolved_fourcc(self) -> u32 {
        if self.fourcc != 0 {
            self.fourcc
        } else if self.v_offset == 0 {
            DRM_FORMAT_NV12
        } else {
            DRM_FORMAT_YUV420
        }
    }

    /// Required GLES 2.0 texture target on Vivante GC2000 (`Texture2d` for `RG16`, `ExternalOes` for `NV12`/`YU12`).
    #[inline]
    pub const fn texture_target(self) -> TextureTarget {
        if self.resolved_fourcc() == DRM_FORMAT_RGB565 {
            TextureTarget::Texture2d
        } else {
            TextureTarget::ExternalOes
        }
    }

    /// Human-readable short FourCC name.
    #[inline]
    pub const fn format_name(self) -> &'static str {
        match self.resolved_fourcc() {
            DRM_FORMAT_RGB565 => "RG16",
            DRM_FORMAT_NV12 => "NV12",
            DRM_FORMAT_YUV420 => "YU12",
            _ => "UNKNOWN",
        }
    }
}

impl From<DmabufRegV2> for DmabufGeometry {
    fn from(reg: DmabufRegV2) -> Self {
        Self {
            width: reg.width,
            height: reg.height,
            y_stride: reg.y_stride,
            u_offset: reg.u_offset,
            v_offset: reg.v_offset,
            uv_stride: reg.uv_stride,
            buf_size: reg.buf_size,
            fourcc: reg.fourcc,
            crop: CropRect::full(reg.width, reg.height),
        }
    }
}

impl From<DmabufRegV1> for DmabufGeometry {
    fn from(reg: DmabufRegV1) -> Self {
        Self::from(DmabufRegV2::from_v1(reg))
    }
}

/// Complete single-frame descriptor passed to [`build_dmabuf_egl_attribs_with_modifier`]
/// and [`crate::EglDmabufImporter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DmabufFrameDesc {
    pub dmabuf_fd: i32,
    pub geometry: DmabufGeometry,
}

/// Validation failure when constructing `EGL_EXT_image_dma_buf_import` attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttribError {
    InvalidFd(i32),
    InvalidDimensions { width: u32, height: u32 },
    OddSubsampledDimensions { width: u32, height: u32 },
    StrideTooSmall { stride: u32, min_required: u32 },
    StrideOverflow(u32),
    ZeroUvStride,
    UnsupportedFourcc(u32),
}

impl fmt::Display for AttribError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InvalidFd(fd) => write!(f, "invalid DMABUF fd: {fd}"),
            Self::InvalidDimensions { width, height } => {
                write!(f, "invalid DMABUF dimensions: {width}x{height}")
            }
            Self::OddSubsampledDimensions { width, height } => {
                write!(
                    f,
                    "4:2:0 DMABUF dimensions must be even, got {width}x{height}"
                )
            }
            Self::StrideTooSmall {
                stride,
                min_required,
            } => write!(
                f,
                "DMABUF stride ({stride}) smaller than minimum ({min_required})"
            ),
            Self::StrideOverflow(width) => write!(f, "RGB565 stride overflow for width {width}"),
            Self::ZeroUvStride => write!(f, "4:2:0 DMABUF uv_stride must be non-zero"),
            Self::UnsupportedFourcc(fourcc) => write!(
                f,
                "unsupported DMABUF fourcc 0x{fourcc:08x} (expected NV12, YU12, or RG16)"
            ),
        }
    }
}

impl std::error::Error for AttribError {}

/// Build a zero-allocation `EGL_EXT_image_dma_buf_import` attribute array without DRM modifiers.
pub fn build_dmabuf_egl_attribs(
    frame: &DmabufFrameDesc,
) -> Result<([i32; MAX_DMABUF_EGL_ATTRIBS], usize), AttribError> {
    build_dmabuf_egl_attribs_with_modifier(frame, None)
}

/// Build a zero-allocation `EGL_EXT_image_dma_buf_import` attribute array for Vivante GC2000:
/// - **`RG16` (`DRM_FORMAT_RGB565`, IPU2 IC camera):** 1-plane ONLY, optional `plane0_modifier`
///   (`Some(0)` for `DRM_FORMAT_MOD_LINEAR`), NO Plane 1/2 attributes, NO `EGL_YUV_*` hints
///   (forbidden by Khronos spec on RGB formats).
/// - **`NV12` (2-plane) & `YU12` (3-plane, CODA960 H.264):** Multi-plane Y/UV(/V) attributes with
///   ITU-R BT.709 limited-range cosited chroma hints. If `YU12` `v_offset == 0`, derives
///   `u_offset + uv_stride * (height / 2)`.
pub fn build_dmabuf_egl_attribs_with_modifier(
    frame: &DmabufFrameDesc,
    plane0_modifier: Option<u64>,
) -> Result<([i32; MAX_DMABUF_EGL_ATTRIBS], usize), AttribError> {
    let g = frame.geometry;
    if frame.dmabuf_fd < 0 {
        return Err(AttribError::InvalidFd(frame.dmabuf_fd));
    }
    if g.width == 0 || g.height == 0 {
        return Err(AttribError::InvalidDimensions {
            width: g.width,
            height: g.height,
        });
    }

    let fourcc = g.resolved_fourcc();
    let mut attrs = [EGL_NONE; MAX_DMABUF_EGL_ATTRIBS];
    let mut i = 0usize;
    let mut push = |k: i32, v: i32| {
        attrs[i] = k;
        attrs[i + 1] = v;
        i += 2;
    };

    if fourcc == DRM_FORMAT_RGB565 {
        let min_stride = g
            .width
            .checked_mul(2)
            .ok_or(AttribError::StrideOverflow(g.width))?;
        if g.y_stride < min_stride {
            return Err(AttribError::StrideTooSmall {
                stride: g.y_stride,
                min_required: min_stride,
            });
        }

        push(EGL_WIDTH, g.width as i32);
        push(EGL_HEIGHT, g.height as i32);
        push(EGL_LINUX_DRM_FOURCC_EXT, DRM_FORMAT_RGB565 as i32);

        // Plane 0: packed 16-bit RGB565 (strictly no Plane 1/2 and no EGL_YUV_* hints).
        push(EGL_DMA_BUF_PLANE0_FD_EXT, frame.dmabuf_fd);
        push(EGL_DMA_BUF_PLANE0_OFFSET_EXT, 0);
        push(EGL_DMA_BUF_PLANE0_PITCH_EXT, g.y_stride as i32);
        if let Some(modifier) = plane0_modifier {
            push(
                EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
                (modifier & 0xFFFF_FFFF) as u32 as i32,
            );
            push(
                EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
                ((modifier >> 32) & 0xFFFF_FFFF) as u32 as i32,
            );
        }

        attrs[i] = EGL_NONE;
        i += 1;
        return Ok((attrs, i));
    }

    if (g.width & 1) != 0 || (g.height & 1) != 0 {
        return Err(AttribError::OddSubsampledDimensions {
            width: g.width,
            height: g.height,
        });
    }
    if g.y_stride < g.width {
        return Err(AttribError::StrideTooSmall {
            stride: g.y_stride,
            min_required: g.width,
        });
    }
    if g.uv_stride == 0 {
        return Err(AttribError::ZeroUvStride);
    }

    let is_yu12 = match fourcc {
        DRM_FORMAT_NV12 => false,
        DRM_FORMAT_YUV420 => true,
        other => return Err(AttribError::UnsupportedFourcc(other)),
    };

    push(EGL_WIDTH, g.width as i32);
    push(EGL_HEIGHT, g.height as i32);
    push(EGL_LINUX_DRM_FOURCC_EXT, fourcc as i32);

    // Plane 0: Luma (Y)
    push(EGL_DMA_BUF_PLANE0_FD_EXT, frame.dmabuf_fd);
    push(EGL_DMA_BUF_PLANE0_OFFSET_EXT, 0);
    push(EGL_DMA_BUF_PLANE0_PITCH_EXT, g.y_stride as i32);

    // Plane 1: Interleaved UV (NV12) or U (YU12)
    push(EGL_DMA_BUF_PLANE1_FD_EXT, frame.dmabuf_fd);
    push(EGL_DMA_BUF_PLANE1_OFFSET_EXT, g.u_offset as i32);
    push(EGL_DMA_BUF_PLANE1_PITCH_EXT, g.uv_stride as i32);

    // Plane 2: V plane (YU12 only)
    if is_yu12 {
        let v_offset = if g.v_offset != 0 {
            g.v_offset
        } else {
            g.u_offset
                .saturating_add(g.uv_stride.saturating_mul(g.height / 2))
        };
        push(EGL_DMA_BUF_PLANE2_FD_EXT, frame.dmabuf_fd);
        push(EGL_DMA_BUF_PLANE2_OFFSET_EXT, v_offset as i32);
        push(EGL_DMA_BUF_PLANE2_PITCH_EXT, g.uv_stride as i32);
    }

    // Standard HD H.264 colorimetry (CODA960): ITU-R BT.709 limited range, cosited chroma.
    push(EGL_YUV_COLOR_SPACE_HINT_EXT, EGL_ITU_REC709_EXT);
    push(EGL_SAMPLE_RANGE_HINT_EXT, EGL_YUV_NARROW_RANGE_EXT);
    push(
        EGL_YUV_CHROMA_HORIZONTAL_SITING_HINT_EXT,
        EGL_YUV_CHROMA_SITING_0_EXT,
    );
    push(
        EGL_YUV_CHROMA_VERTICAL_SITING_HINT_EXT,
        EGL_YUV_CHROMA_SITING_0_EXT,
    );

    attrs[i] = EGL_NONE;
    i += 1;
    Ok((attrs, i))
}
