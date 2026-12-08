// SPDX-License-Identifier: GPL-3.0-or-later
//! Generation-tracked, leak-free, VSYNC-paced DMABUF buffer ring for CODA960 (`mzd-vpu`)
//! and IPU2 IC (`mzd-cam`).
//!
//! Guarantees preserved from production Mazda i.MX6Q silicon testing:
//! - **Latest-frame-wins (depth 1):** if a newer decoded frame arrives before the previous
//!   unpresented frame was bound, the superseded index is returned immediately for `RELEASE`.
//! - **VSYNC scanout pinning:** `displayed_idx` stays pinned across the entire GPU render +
//!   `drmModePageFlip` VSYNC wait so CODA960 / IPU2 NEVER overwrite a buffer while GC2000 is
//!   sampling it!
//! - **Two-phase bind (`peek_pending` -> `commit_bound` / `reject_pending`):** a failed
//!   `EGLImage` bind never mutates `displayed_idx` and immediately returns the bad index.
//! - **Monotonic `generation` counter:** prevents recycled FD aliasing or stale generation
//!   `RELEASE` corruption across stream restarts / resolution changes.
//! - **Owned FD lifecycle (`Vec<OwnedFd>`):** impossible to leak DMABUF FDs; callers destroy
//!   `EGLImageKHR` handles BEFORE dropping returned `old_fds`!

use crate::attribs::{DmabufFrameDesc, DmabufGeometry};
use mzd_protocol::{CameraSignalState, DmabufPresent, MAX_DMABUF_FDS};
use std::os::fd::{AsRawFd, OwnedFd};

/// Fixed capacity of the zero-alloc post-VSYNC DMABUF retirement queue.
pub const MAX_RETIRING_DMABUFS: usize = MAX_DMABUF_FDS;

/// Per-frame metadata carried alongside each `PRESENT` notification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PresentMeta {
    pub seq: u32,
    pub fps_x10: u32,
    pub right_edge_luma: Option<u8>,
    pub camera_signal_state: Option<CameraSignalState>,
}

impl From<DmabufPresent> for PresentMeta {
    fn from(p: DmabufPresent) -> Self {
        Self {
            seq: p.seq,
            fps_x10: p.fps_x10,
            right_edge_luma: p.right_edge_luma(),
            camera_signal_state: p.camera_signal_state(),
        }
    }
}

/// Ownership transfer returned by [`DmabufSlotRing::register`] and [`DmabufSlotRing::clear`].
///
/// **Important teardown ordering:** destroy any cached `EGLImageKHR` handles referencing
/// `old_generation` BEFORE dropping `old_fds`!
#[derive(Debug)]
pub struct RingTransition {
    pub old_generation: u64,
    pub new_generation: u64,
    pub old_fds: Vec<OwnedFd>,
    pub release_indices: Vec<u32>,
}

/// Snapshot of the next pending frame returned by [`DmabufSlotRing::peek_pending`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingSlot {
    pub generation: u64,
    pub slot_index: u32,
    pub frame: DmabufFrameDesc,
    pub meta: PresentMeta,
}

/// Pure-Rust VSYNC-paced DMABUF slot ring with strict `OwnedFd` & generation tracking.
#[derive(Debug, Default)]
pub struct DmabufSlotRing {
    generation: u64,
    geometry: Option<DmabufGeometry>,
    fds: Vec<OwnedFd>,
    displayed_idx: Option<u32>,
    displayed_meta: Option<PresentMeta>,
    pending_idx: Option<u32>,
    pending_meta: Option<PresentMeta>,
    retiring: [u32; MAX_RETIRING_DMABUFS],
    retiring_len: usize,
}

impl DmabufSlotRing {
    pub fn new() -> Self {
        Self::default()
    }

    /// Monotonic pool generation incremented on every [`Self::register`].
    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Registered plane geometry (if a pool is active).
    #[inline]
    pub fn geometry(&self) -> Option<DmabufGeometry> {
        self.geometry
    }

    /// Number of currently registered DMABUF slots.
    #[inline]
    pub fn slot_count(&self) -> usize {
        self.fds.len()
    }

    /// True while a DMABUF pool is registered.
    #[inline]
    pub fn is_live(&self) -> bool {
        self.geometry.is_some() && !self.fds.is_empty()
    }

    /// True strictly once at least one decoded/captured frame has been bound (`displayed_idx.is_some()`),
    /// preventing zero-frame black blinks between `REGISTER_BUFFERS` and the first `PRESENT`.
    #[inline]
    pub fn has_bound_frame(&self) -> bool {
        self.is_live() && self.displayed_idx.is_some()
    }

    /// Currently displayed slot index and metadata (pinned until post-VSYNC retirement).
    #[inline]
    pub fn displayed(&self) -> Option<(u32, PresentMeta)> {
        Some((self.displayed_idx?, self.displayed_meta.unwrap_or_default()))
    }

    /// True if any buffer index is currently held (`pending`, `displayed`, or `retiring`).
    #[inline]
    pub fn has_any_tracked(&self) -> bool {
        self.pending_idx.is_some() || self.displayed_idx.is_some() || self.retiring_len > 0
    }

    fn push_retiring(&mut self, idx: u32) {
        if self.retiring[..self.retiring_len].contains(&idx) {
            return;
        }
        if self.retiring_len < MAX_RETIRING_DMABUFS {
            self.retiring[self.retiring_len] = idx;
            self.retiring_len += 1;
        }
    }

    fn drain_all_tracked(&mut self) -> Vec<u32> {
        let mut released = Vec::with_capacity(self.retiring_len + 2);
        if let Some(idx) = self.pending_idx.take() {
            released.push(idx);
        }
        self.pending_meta = None;
        if let Some(idx) = self.displayed_idx.take() {
            if !released.contains(&idx) {
                released.push(idx);
            }
        }
        self.displayed_meta = None;
        for &idx in &self.retiring[..self.retiring_len] {
            if !released.contains(&idx) {
                released.push(idx);
            }
        }
        self.retiring_len = 0;
        released
    }

    /// Replace the registered DMABUF pool and bump `generation`.
    ///
    /// Destroy cached `EGLImageKHR` handles for `transition.old_generation` BEFORE dropping
    /// `transition.old_fds`, and send `DMABUF_CMD_RELEASE` for `transition.release_indices`.
    pub fn register(&mut self, geometry: DmabufGeometry, fds: Vec<OwnedFd>) -> RingTransition {
        let old_generation = self.generation;
        self.generation = self.generation.wrapping_add(1).max(1);
        let release_indices = self.drain_all_tracked();
        let old_fds = std::mem::replace(&mut self.fds, fds);
        self.geometry = if self.fds.is_empty() {
            None
        } else {
            Some(geometry)
        };
        RingTransition {
            old_generation,
            new_generation: self.generation,
            old_fds,
            release_indices,
        }
    }

    /// Clear the active pool on `Stopped` or disconnect.
    pub fn clear(&mut self) -> RingTransition {
        let old_generation = self.generation;
        let release_indices = self.drain_all_tracked();
        self.geometry = None;
        let old_fds = std::mem::take(&mut self.fds);
        RingTransition {
            old_generation,
            new_generation: self.generation,
            old_fds,
            release_indices,
        }
    }

    /// Release all tracked buffer indices while keeping the DMABUF FDs and geometry warm.
    pub fn release_active_buffers(&mut self) -> Vec<u32> {
        self.drain_all_tracked()
    }

    /// Enqueue a newly arrived `PRESENT` frame (latest-frame-wins, depth 1).
    /// Returns `Some(dropped_idx)` if an out-of-range or superseded unpresented slot must be
    /// released immediately.
    pub fn enqueue_present(&mut self, present: DmabufPresent) -> Option<u32> {
        let idx = present.buf_idx;
        if (idx as usize) >= self.fds.len() {
            return Some(idx);
        }
        let meta = PresentMeta::from(present);
        if self.pending_idx == Some(idx) {
            self.pending_meta = Some(meta);
            return None;
        }
        self.pending_meta = Some(meta);
        self.pending_idx.replace(idx)
    }

    /// Inspect the latest pending slot WITHOUT mutating ring ownership.
    /// Follow with [`Self::commit_bound`] on `Ok(())` or [`Self::reject_pending`] on `Err(_)`.
    pub fn peek_pending(&self) -> Option<PendingSlot> {
        let geometry = self.geometry?;
        let slot_index = self.pending_idx?;
        let fd = self.fds.get(slot_index as usize)?;
        Some(PendingSlot {
            generation: self.generation,
            slot_index,
            frame: DmabufFrameDesc {
                dmabuf_fd: fd.as_raw_fd(),
                geometry,
            },
            meta: self.pending_meta.unwrap_or_default(),
        })
    }

    /// Commit a successfully bound slot, queueing the prior `displayed_idx` for post-VSYNC release.
    pub fn commit_bound(&mut self, slot_index: u32) {
        if self.pending_idx == Some(slot_index) {
            self.pending_idx = None;
            self.displayed_meta = self.pending_meta.take();
        }
        if let Some(prev) = self.displayed_idx.replace(slot_index) {
            if prev != slot_index {
                self.push_retiring(prev);
            }
        }
    }

    /// Reject a pending slot whose EGLImage bind failed: leaves `displayed_idx` untouched and
    /// returns `Some(slot_index)` for immediate `RELEASE` (unless already `displayed_idx`).
    pub fn reject_pending(&mut self, slot_index: u32) -> Option<u32> {
        if self.pending_idx == Some(slot_index) {
            self.pending_idx = None;
            self.pending_meta = None;
        }
        if self.displayed_idx == Some(slot_index) {
            None
        } else {
            Some(slot_index)
        }
    }

    /// Call IMMEDIATELY AFTER `eglSwapBuffers()` / `drmModePageFlip` VSYNC completion.
    /// Returns `(indices, count)` ready for `send_release()` with zero heap allocations.
    pub fn on_post_vsync_swap(&mut self) -> ([u32; MAX_RETIRING_DMABUFS], usize) {
        let out = self.retiring;
        let len = self.retiring_len;
        self.retiring_len = 0;
        (out, len)
    }

    /// Explicit generation-checked manual release for callers not using VSYNC-buffered retirement.
    ///
    /// Returns `Some(slot_index)` if `generation` matches the current pool and the slot was tracked;
    /// ignores stale generations safely so late releases from generation `N-1` never corrupt `N`.
    pub fn release_slot(&mut self, generation: u64, slot_index: u32) -> Option<u32> {
        if generation != self.generation || (slot_index as usize) >= self.fds.len() {
            return None;
        }
        let mut found = false;
        if self.pending_idx == Some(slot_index) {
            self.pending_idx = None;
            self.pending_meta = None;
            found = true;
        }
        if self.displayed_idx == Some(slot_index) {
            self.displayed_idx = None;
            self.displayed_meta = None;
            found = true;
        }
        let mut i = 0;
        while i < self.retiring_len {
            if self.retiring[i] == slot_index {
                self.retiring_len -= 1;
                self.retiring[i] = self.retiring[self.retiring_len];
                found = true;
            } else {
                i += 1;
            }
        }
        found.then_some(slot_index)
    }
}
