// SPDX-License-Identifier: GPL-3.0-or-later
//! Generation-tracked, leak-free, VSYNC-paced DMABUF buffer ring for CODA960 (`mzd-vpu`)
//! and IPU2 IC (`mzd-cam`).
//!
//! Guarantees preserved from production Mazda i.MX6Q silicon testing:
//! - **Configurable bounded pending FIFO (`1..=MAX_PENDING_DMABUFS`):** defaults to depth 1
//!   (latest-frame-wins, zero added latency for `mzd-cam` FMVSS 111 Reverse camera). Depth 2
//!   (`with_max_pending(2)`) absorbs 2-frame Wi-Fi `clump4` decode bursts with zero drops while
//!   strictly capping added buffering to at most 1 VSync (`16.7 ms`) and returning the oldest
//!   overflow slot immediately for `RELEASE`.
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
/// Maximum bounded FIFO depth for queued unpresented DMABUF frames (caps buffering to <= 1 VSync).
pub const MAX_PENDING_DMABUFS: usize = 2;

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

/// Pure-Rust VSYNC-paced DMABUF slot ring with strict `OwnedFd`, generation tracking, and
/// configurable bounded FIFO depth (`1..=MAX_PENDING_DMABUFS`).
#[derive(Debug)]
pub struct DmabufSlotRing {
    generation: u64,
    geometry: Option<DmabufGeometry>,
    fds: Vec<OwnedFd>,
    displayed_idx: Option<u32>,
    displayed_meta: Option<PresentMeta>,
    pending: [(u32, PresentMeta); MAX_PENDING_DMABUFS],
    pending_len: usize,
    max_pending: usize,
    retiring: [u32; MAX_RETIRING_DMABUFS],
    retiring_len: usize,
}

impl Default for DmabufSlotRing {
    fn default() -> Self {
        Self::with_max_pending(1)
    }
}

impl DmabufSlotRing {
    /// Create a depth-1 latest-frame-wins ring (`max_pending = 1`, zero added latency;
    /// default for `mzd-cam` FMVSS 111 Reverse camera and legacy callers).
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a ring with bounded FIFO pending capacity clamped to `1..=MAX_PENDING_DMABUFS`.
    pub fn with_max_pending(max_pending: usize) -> Self {
        Self {
            generation: 0,
            geometry: None,
            fds: Vec::new(),
            displayed_idx: None,
            displayed_meta: None,
            pending: [(0, PresentMeta::default()); MAX_PENDING_DMABUFS],
            pending_len: 0,
            max_pending: max_pending.clamp(1, MAX_PENDING_DMABUFS),
            retiring: [0; MAX_RETIRING_DMABUFS],
            retiring_len: 0,
        }
    }

    /// Configured pending FIFO depth (`1..=MAX_PENDING_DMABUFS`), preserved across `register()`/`clear()`.
    #[inline]
    pub fn max_pending(&self) -> usize {
        self.max_pending
    }

    /// Number of unpresented frames currently queued (`0..=self.max_pending()`).
    #[inline]
    pub fn pending_len(&self) -> usize {
        self.pending_len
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
        self.pending_len > 0 || self.displayed_idx.is_some() || self.retiring_len > 0
    }

    fn remove_pending_at(&mut self, pos: usize) -> (u32, PresentMeta) {
        debug_assert!(pos < self.pending_len);
        let removed = self.pending[pos];
        let last = self.pending_len - 1;
        for i in pos..last {
            self.pending[i] = self.pending[i + 1];
        }
        self.pending[last] = (0, PresentMeta::default());
        self.pending_len = last;
        removed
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
        let mut released = Vec::with_capacity(self.pending_len + self.retiring_len + 1);
        for i in 0..self.pending_len {
            let idx = self.pending[i].0;
            if !released.contains(&idx) {
                released.push(idx);
            }
            self.pending[i] = (0, PresentMeta::default());
        }
        self.pending_len = 0;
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

    /// Replace the registered DMABUF pool and bump `generation` (preserving `max_pending`).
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

    /// Clear the active pool on `Stopped` or disconnect (preserving `max_pending`).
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

    /// Enqueue a newly arrived `PRESENT` frame into the bounded FIFO (`1..=max_pending`).
    ///
    /// - Out-of-range `buf_idx` returns `Some(buf_idx)` immediately for `RELEASE`.
    /// - If `buf_idx` is already queued in `pending`, updates its metadata in place and returns `None`.
    /// - If the FIFO is full (`pending_len == max_pending`), drops the oldest pending slot (`pending[0]`),
    ///   appends the new frame at the tail, and returns `Some(dropped_idx)` (unless currently pinned
    ///   as `displayed_idx`).
    pub fn enqueue_present(&mut self, present: DmabufPresent) -> Option<u32> {
        let idx = present.buf_idx;
        if (idx as usize) >= self.fds.len() {
            return Some(idx);
        }
        let meta = PresentMeta::from(present);
        for entry in &mut self.pending[..self.pending_len] {
            if entry.0 == idx {
                entry.1 = meta;
                return None;
            }
        }
        if self.pending_len < self.max_pending {
            self.pending[self.pending_len] = (idx, meta);
            self.pending_len += 1;
            return None;
        }
        let (dropped_idx, _) = self.remove_pending_at(0);
        self.pending[self.pending_len] = (idx, meta);
        self.pending_len += 1;
        if self.displayed_idx == Some(dropped_idx) {
            None
        } else {
            Some(dropped_idx)
        }
    }

    /// Inspect the oldest pending slot (FIFO front `pending[0]`) WITHOUT mutating ring ownership.
    /// Follow with [`Self::commit_bound`] on `Ok(())` or [`Self::reject_pending`] on `Err(_)`.
    pub fn peek_pending(&self) -> Option<PendingSlot> {
        let geometry = self.geometry?;
        if self.pending_len == 0 {
            return None;
        }
        let (slot_index, meta) = self.pending[0];
        let fd = self.fds.get(slot_index as usize)?;
        Some(PendingSlot {
            generation: self.generation,
            slot_index,
            frame: DmabufFrameDesc {
                dmabuf_fd: fd.as_raw_fd(),
                geometry,
            },
            meta,
        })
    }

    /// Commit a successfully bound slot, queueing the prior `displayed_idx` for post-VSYNC release.
    pub fn commit_bound(&mut self, slot_index: u32) {
        if let Some(pos) = self.pending[..self.pending_len]
            .iter()
            .position(|(idx, _)| *idx == slot_index)
        {
            let (_, meta) = self.remove_pending_at(pos);
            self.displayed_meta = Some(meta);
        }
        if let Some(prev) = self.displayed_idx.replace(slot_index) {
            if prev != slot_index {
                self.push_retiring(prev);
            }
        }
    }

    /// Reject a pending slot whose EGLImage bind failed: removes it from the pending FIFO, leaves
    /// `displayed_idx` untouched, and returns `Some(slot_index)` for immediate `RELEASE` (unless
    /// already `displayed_idx`).
    pub fn reject_pending(&mut self, slot_index: u32) -> Option<u32> {
        if let Some(pos) = self.pending[..self.pending_len]
            .iter()
            .position(|(idx, _)| *idx == slot_index)
        {
            let _ = self.remove_pending_at(pos);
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
        if let Some(pos) = self.pending[..self.pending_len]
            .iter()
            .position(|(idx, _)| *idx == slot_index)
        {
            let _ = self.remove_pending_at(pos);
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
