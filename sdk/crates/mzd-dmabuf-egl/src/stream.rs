// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-opinion all-in-one DMABUF -> GLES 2.0 texture stream plumbing.
//!
//! Combines [`DmabufIpcClient`], [`DmabufSlotRing`], and [`EglDmabufImporter`] with enforced
//! teardown ordering (`eglDestroyImageKHR` strictly BEFORE closing DMABUF FDs and sending final
//! `RELEASE` acks) so any Rust OS or AI agent can consume `/run/mzd/video.sock` or
//! `/run/mzd/camera.sock` in a few lines with zero UI, windowing, or layout opinions.

use crate::attribs::{CropRect, DmabufGeometry, TextureTarget};
use crate::egl::{EglDmabufImporter, EglImportError};
use crate::ipc::{
    resolve_camera_sock_path, resolve_video_sock_path, DmabufIpcClient, DmabufIpcEvent,
};
use crate::ring::{DmabufSlotRing, PresentMeta};
use mzd_protocol::CameraSignalState;
use std::fmt;
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

/// Metadata for a zero-copy DMABUF frame currently bound to a GLES 2.0 texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundTextureFrame {
    pub texture_id: u32,
    pub texture_target: TextureTarget,
    pub width: u32,
    pub height: u32,
    pub crop: CropRect,
    pub fourcc: u32,
    pub generation: u64,
    pub slot_index: u32,
    pub seq: u32,
    pub fps_x10: u32,
    pub right_edge_luma: Option<u8>,
    pub camera_signal_state: Option<CameraSignalState>,
}

impl BoundTextureFrame {
    /// Normalized crop `[u0, v0, u_scale, v_scale]` for top-down UV quads (`aUv.y = 0` at screen top).
    #[inline]
    pub fn uv_crop_top_down(&self) -> [f32; 4] {
        self.crop.normalized_uv(self.width, self.height)
    }

    /// Normalized crop `[u0, v0 + v_scale, u_scale, -v_scale]` mapping top-down CODA960/IPU2
    /// DMABUF frames right-side-up onto standard bottom-up OpenGL quads (`aUv.y = 1` at screen
    /// top -> `v0`, `aUv.y = 0` at screen bottom -> `v0 + v_scale`).
    ///
    /// Pass this as `uUvCrop` with `uFlipY = 0.0` when using [`crate::shaders::FULLSCREEN_QUAD_VERT`]
    /// and [`crate::shaders::EXTERNAL_OES_FRAG`] / [`crate::shaders::TEXTURE_2D_FRAG`] so both
    /// unpadded and macroblock-padded (e.g. `800×480` cropped out of `800×496`) buffers sample the
    /// exact active window without bottom padding rows.
    #[inline]
    pub fn uv_crop_bottom_up(&self) -> [f32; 4] {
        let [u0, v0, u_scale, v_scale] = self.crop.normalized_uv(self.width, self.height);
        [u0, v0 + v_scale, u_scale, -v_scale]
    }
}

/// Errors returned by [`DmabufTextureStream`].
#[derive(Debug)]
pub enum StreamError {
    Io(io::Error),
    Egl(EglImportError),
}

impl From<io::Error> for StreamError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<EglImportError> for StreamError {
    fn from(e: EglImportError) -> Self {
        Self::Egl(e)
    }
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "DMABUF IPC error: {e}"),
            Self::Egl(e) => write!(f, "DMABUF EGL import error: {e}"),
        }
    }
}

impl std::error::Error for StreamError {}

/// Zero-opinion DMABUF stream binding an L1 `camera.sock` or `video.sock` producer directly onto
/// a caller-owned GLES 2.0 texture ID (`GL_TEXTURE_EXTERNAL_OES` for `NV12`/`YU12`,
/// `GL_TEXTURE_2D` for `RG16`).
///
/// Typical 60 FPS compositor loop:
/// 1. Call [`Self::poll_and_bind`] each frame before drawing to drain IPC events and bind the
///    latest decoded/captured DMABUF to `texture_id`.
/// 2. Draw using `frame.texture_id` and `frame.texture_target` (see [`crate::shaders`]).
/// 3. Immediately after `eglSwapBuffers` / VSYNC completion, call [`Self::on_post_vsync_swap`] so
///    superseded buffers return cleanly to `mzd-vpu` / `mzd-cam` via `DMABUF_CMD_RELEASE`.
pub struct DmabufTextureStream {
    // Field drop order is significant (and reinforced explicitly in `Drop`):
    // 1. `importer` destroys all `EGLImageKHR` handles first,
    // 2. `ring` closes all owned DMABUF FDs second,
    // 3. `ipc` closes the Unix SEQPACKET socket last.
    importer: EglDmabufImporter,
    ring: DmabufSlotRing,
    ipc: Option<DmabufIpcClient>,
    sock_path: PathBuf,
    texture_id: u32,
}

impl DmabufTextureStream {
    /// Connect non-blockingly to an L1-bound DMABUF socket (`video.sock` or `camera.sock`) and
    /// bind incoming frames onto `texture_id` (caller creates/deletes the GL texture name).
    pub fn connect(
        sock_path: &Path,
        importer: EglDmabufImporter,
        texture_id: u32,
    ) -> Result<Self, StreamError> {
        if texture_id == 0 {
            return Err(StreamError::Egl(EglImportError::InvalidTextureId));
        }
        let ipc = DmabufIpcClient::connect(sock_path)?;
        Ok(Self {
            importer,
            ring: DmabufSlotRing::new(),
            ipc: Some(ipc),
            sock_path: sock_path.to_path_buf(),
            texture_id,
        })
    }

    /// Connect to `/run/mzd/video.sock` (`$MZD_VPU_VIDEO_SOCK` -> `$MZD_RUN_DIR/video.sock`).
    pub fn connect_video(
        importer: EglDmabufImporter,
        texture_id: u32,
    ) -> Result<Self, StreamError> {
        Self::connect(&resolve_video_sock_path(), importer, texture_id)
    }

    /// Connect to `/run/mzd/camera.sock` (`$MZD_CAM_SOCK` -> `$MZD_RUN_DIR/camera.sock`).
    pub fn connect_camera(
        importer: EglDmabufImporter,
        texture_id: u32,
    ) -> Result<Self, StreamError> {
        Self::connect(&resolve_camera_sock_path(), importer, texture_id)
    }

    /// Create an initially disconnected stream that can call [`Self::reconnect`] when the L1
    /// producer socket appears.
    pub fn new_disconnected(
        sock_path: PathBuf,
        importer: EglDmabufImporter,
        texture_id: u32,
    ) -> Result<Self, EglImportError> {
        if texture_id == 0 {
            return Err(EglImportError::InvalidTextureId);
        }
        Ok(Self {
            importer,
            ring: DmabufSlotRing::new(),
            ipc: None,
            sock_path,
            texture_id,
        })
    }

    /// Reconnect to the L1-bound socket after producer restart or initial lazy startup.
    pub fn reconnect(&mut self) -> io::Result<()> {
        self.detach();
        let ipc = DmabufIpcClient::connect(&self.sock_path)?;
        self.ipc = Some(ipc);
        Ok(())
    }

    /// Socket path targeted by this stream.
    pub fn sock_path(&self) -> &Path {
        &self.sock_path
    }

    /// Underlying socket FD for `poll()` / `epoll()` reactor integration.
    pub fn raw_fd(&self) -> Option<RawFd> {
        self.ipc.as_ref().and_then(DmabufIpcClient::raw_fd)
    }

    /// True while connected to the L1 producer.
    pub fn is_connected(&self) -> bool {
        self.ipc.as_ref().is_some_and(DmabufIpcClient::is_connected)
    }

    /// True once at least one frame from the active pool has been bound to `texture_id`.
    pub fn has_bound_frame(&self) -> bool {
        self.ring.has_bound_frame()
    }

    /// Current monotonic pool generation (`0` before the first `REGISTER_BUFFERS`).
    pub fn generation(&self) -> u64 {
        self.ring.generation()
    }

    /// Registered plane geometry of the active DMABUF pool.
    pub fn geometry(&self) -> Option<DmabufGeometry> {
        self.ring.geometry()
    }

    /// Access the underlying [`EglDmabufImporter`] (e.g. to inspect modifier support or cache size).
    pub fn importer(&self) -> &EglDmabufImporter {
        &self.importer
    }

    /// Return the currently bound [`BoundTextureFrame`], if any.
    pub fn current_frame(&self) -> Option<BoundTextureFrame> {
        let geom = self.ring.geometry()?;
        let (slot_index, meta) = self.ring.displayed()?;
        Some(self.make_bound_frame(geom, self.ring.generation(), slot_index, meta))
    }

    /// Non-blockingly drain queued IPC events from the L1 producer, bind the newest pending DMABUF
    /// zero-copy onto `texture_id`, and return the active [`BoundTextureFrame`] (or `None` when no
    /// frame is currently live).
    ///
    /// - Superseded unpresented frames are released immediately (`latest-frame-wins`).
    /// - If EGLImage binding fails on a new slot, the previous bound frame remains untouched and
    ///   the bad slot is immediately released back to the producer.
    /// - On peer disconnect (EOF/error), all EGLImages are destroyed BEFORE DMABUF FDs close, the
    ///   socket is marked disconnected (`!is_connected()`), and `Ok(None)` is returned so callers
    ///   can retry [`Self::reconnect`].
    pub fn poll_and_bind(&mut self) -> Result<Option<BoundTextureFrame>, StreamError> {
        for _ in 0..64 {
            let ev = match self.ipc.as_mut() {
                Some(ipc) => match ipc.try_recv() {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(_) => {
                        self.detach();
                        return Ok(None);
                    }
                },
                None => return Ok(None),
            };

            match ev {
                DmabufIpcEvent::Registered { info, fds } => {
                    let geom = DmabufGeometry::from(info);
                    let tr = self.ring.register(geom, fds);
                    // CRITICAL ORDER: destroy EGLImages BEFORE dropping `tr.old_fds`!
                    self.importer.evict_generation(tr.old_generation);
                    self.send_releases(&tr.release_indices);
                    drop(tr.old_fds);
                }
                DmabufIpcEvent::Present(present) => {
                    if let Some(dropped) = self.ring.enqueue_present(present) {
                        self.send_release_one(dropped);
                    }
                }
                DmabufIpcEvent::Stopped => {
                    self.clear_pool_keep_socket();
                }
            }
        }

        // Two-phase bind of newest pending frame (if any).
        if let Some(pending) = self.ring.peek_pending() {
            match self
                .importer
                .bind_frame(pending.generation, &pending.frame, self.texture_id)
            {
                Ok(_target) => {
                    self.ring.commit_bound(pending.slot_index);
                }
                Err(e) => {
                    if let Some(bad_idx) = self.ring.reject_pending(pending.slot_index) {
                        self.send_release_one(bad_idx);
                    }
                    return Err(StreamError::Egl(e));
                }
            }
        }

        Ok(self.current_frame())
    }

    /// Flush all superseded buffer indices back to the L1 producer (`DMABUF_CMD_RELEASE`).
    ///
    /// Call strictly AFTER `eglSwapBuffers()` / `drmModePageFlip` VSYNC completion so the GPU is
    /// guaranteed to be done sampling the previous frame before `mzd-vpu` or `mzd-cam` reuses it.
    pub fn on_post_vsync_swap(&mut self) -> usize {
        let (indices, count) = self.ring.on_post_vsync_swap();
        for &idx in &indices[..count] {
            self.send_release_one(idx);
        }
        count
    }

    /// Explicit generation-checked manual buffer release for custom non-double-buffered callers.
    ///
    /// Returns `true` if `generation` matched the active pool and `DMABUF_CMD_RELEASE` was sent;
    /// safely ignores stale releases from earlier generations.
    pub fn release_frame(&mut self, generation: u64, slot_index: u32) -> bool {
        if let Some(idx) = self.ring.release_slot(generation, slot_index) {
            self.send_release_one(idx);
            true
        } else {
            false
        }
    }

    /// Destroy all EGLImages, send final `RELEASE`s, close all DMABUF FDs, and close the socket.
    pub fn detach(&mut self) {
        self.clear_pool_keep_socket();
        self.ipc = None;
    }

    fn clear_pool_keep_socket(&mut self) {
        let tr = self.ring.clear();
        // CRITICAL ORDER: destroy EGLImages BEFORE dropping `tr.old_fds`!
        self.importer.clear();
        self.send_releases(&tr.release_indices);
        drop(tr.old_fds);
    }

    fn send_releases(&self, indices: &[u32]) {
        for &idx in indices {
            self.send_release_one(idx);
        }
    }

    fn send_release_one(&self, idx: u32) {
        if let Some(ref ipc) = self.ipc {
            let _ = ipc.send_release(idx);
        }
    }

    fn make_bound_frame(
        &self,
        geom: DmabufGeometry,
        generation: u64,
        slot_index: u32,
        meta: PresentMeta,
    ) -> BoundTextureFrame {
        BoundTextureFrame {
            texture_id: self.texture_id,
            texture_target: geom.texture_target(),
            width: geom.width,
            height: geom.height,
            crop: geom.crop,
            fourcc: geom.resolved_fourcc(),
            generation,
            slot_index,
            seq: meta.seq,
            fps_x10: meta.fps_x10,
            right_edge_luma: meta.right_edge_luma,
            camera_signal_state: meta.camera_signal_state,
        }
    }
}

impl Drop for DmabufTextureStream {
    fn drop(&mut self) {
        self.detach();
    }
}
