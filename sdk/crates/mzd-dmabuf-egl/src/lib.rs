// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-dmabuf-egl` — Zero-opinion, zero-copy Vivante GC2000 DMABUF `EGLImageKHR` importer and
//! Fork A `SOCK_SEQPACKET` client for `mzd-kit` (`/run/mzd/video.sock` & `/run/mzd/camera.sock`).
//!
//! No windowing, no chrome, no layout, and zero build-time EGL/GLES library linkage — just clean
//! Rust plumbing connecting any Layer-2 Guest compositor to `mzd-vpu` (CODA960 `NV12`/`YU12`) and
//! `mzd-cam` (IPU2 IC `RG16`) with:
//! - Non-blocking Fork A `connect()` to L1-bound `/run/mzd/video.sock` and `/run/mzd/camera.sock`
//! - Generation-tracked, `OwnedFd`-backed, VSYNC-paced [`DmabufSlotRing`]
//! - Vivante GC2000-verified [`EglDmabufImporter`] (`GL_TEXTURE_EXTERNAL_OES` + BT.709 hints for
//!   `NV12`/`YU12`; `GL_TEXTURE_2D` + `DRM_FORMAT_MOD_LINEAR` with fallback retry for `RG16`)
//! - Strict teardown ordering (`eglDestroyImageKHR` before closing DMABUF FDs) and clean `RELEASE`
//! - Documented GLSL ES 1.00-compliant shaders ([`shaders`]) obeying Vivante GC2000 constraints.

pub mod attribs;
pub mod egl;
pub mod ipc;
pub mod ring;
pub mod shaders;
pub mod stream;

pub use attribs::{
    build_dmabuf_egl_attribs, build_dmabuf_egl_attribs_with_modifier, AttribError, CropRect,
    DmabufFrameDesc, DmabufGeometry, TextureTarget, DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_NV12,
    DRM_FORMAT_RGB565, DRM_FORMAT_YUV420, EGL_LINUX_DMA_BUF_EXT, EGL_NONE, GL_TEXTURE_2D,
    GL_TEXTURE_EXTERNAL_OES, MAX_DMABUF_EGL_ATTRIBS,
};
pub use egl::{
    EglClientBuffer, EglContext, EglDisplay, EglDmabufImporter, EglGlesProcs, EglImageKhr,
    EglImportError, EGL_NO_CONTEXT, EGL_NO_DISPLAY, EGL_NO_IMAGE_KHR,
};
pub use ipc::{
    resolve_camera_sock_path, resolve_video_sock_path, DmabufIpcClient, DmabufIpcEvent,
    ENV_CAM_SOCK, ENV_VPU_VIDEO_SOCK,
};
pub use ring::{
    DmabufSlotRing, PendingSlot, PresentMeta, RingTransition, MAX_PENDING_DMABUFS,
    MAX_RETIRING_DMABUFS,
};
pub use stream::{BoundTextureFrame, DmabufTextureStream, StreamError};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attribs::{
        EGL_DMA_BUF_PLANE0_FD_EXT, EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
        EGL_DMA_BUF_PLANE0_PITCH_EXT, EGL_DMA_BUF_PLANE1_OFFSET_EXT, EGL_DMA_BUF_PLANE2_OFFSET_EXT,
        EGL_ITU_REC709_EXT, EGL_LINUX_DRM_FOURCC_EXT, EGL_YUV_COLOR_SPACE_HINT_EXT,
        GL_ACTIVE_TEXTURE, GL_TEXTURE0,
    };
    use mzd_protocol::dmabuf::{
        DMABUF_CMD_PRESENT, DMABUF_CMD_REGISTER_V1, DMABUF_CMD_REGISTER_V2, DMABUF_CMD_RELEASE,
        DMABUF_CMD_STOP,
    };
    use mzd_protocol::{
        CameraSignalState, DmabufPresent, DmabufRegV1, DmabufRegV2, DmabufRelease, DmabufStop,
    };
    use std::ffi::c_char;
    use std::fs::{self, File};
    use std::mem::{size_of, zeroed};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::path::PathBuf;
    use std::ptr;
    use std::sync::Mutex;

    // ── 1. EGL Attribute Builder Tests (NV12 / YU12 / RG16 + Bounds) ─────────

    #[test]
    fn attribs_nv12_yu12_and_rg16_match_gc2000_contract() {
        // NV12 (2-plane + BT.709 hints, zero Plane 2)
        let nv12 = DmabufFrameDesc {
            dmabuf_fd: 17,
            geometry: DmabufGeometry::nv12(800, 480, 800, 384_000, 800),
        };
        let (attrs, len) = build_dmabuf_egl_attribs(&nv12).expect("NV12 attribs");
        assert_eq!(attrs[len - 1], EGL_NONE);
        assert_eq!(nv12.geometry.texture_target(), TextureTarget::ExternalOes);
        let pairs = |a: &[i32], k: i32| -> Option<i32> {
            a.chunks_exact(2).find(|p| p[0] == k).map(|p| p[1])
        };
        let slice = &attrs[..len - 1];
        assert_eq!(
            pairs(slice, EGL_LINUX_DRM_FOURCC_EXT),
            Some(DRM_FORMAT_NV12 as i32)
        );
        assert_eq!(pairs(slice, EGL_DMA_BUF_PLANE0_FD_EXT), Some(17));
        assert_eq!(pairs(slice, EGL_DMA_BUF_PLANE1_OFFSET_EXT), Some(384_000));
        assert_eq!(pairs(slice, EGL_DMA_BUF_PLANE2_OFFSET_EXT), None);
        assert_eq!(
            pairs(slice, EGL_YUV_COLOR_SPACE_HINT_EXT),
            Some(EGL_ITU_REC709_EXT)
        );

        // YU12 with v_offset == 0 derives v_offset = u_offset + uv_stride * (height / 2)
        let mut yu12_geom = DmabufGeometry::nv12(800, 480, 800, 384_000, 400);
        yu12_geom.fourcc = DRM_FORMAT_YUV420;
        let yu12 = DmabufFrameDesc {
            dmabuf_fd: 18,
            geometry: yu12_geom,
        };
        let (attrs, len) = build_dmabuf_egl_attribs(&yu12).expect("YU12 attribs");
        let slice = &attrs[..len - 1];
        assert_eq!(
            pairs(slice, EGL_DMA_BUF_PLANE2_OFFSET_EXT),
            Some(384_000 + 400 * 240)
        );

        // RG16 (1-plane packed RGB565 + DRM_FORMAT_MOD_LINEAR, strictly NO Plane 1/2 or YUV hints!)
        let rg16 = DmabufFrameDesc {
            dmabuf_fd: 21,
            geometry: DmabufGeometry::rgb565(720, 480, 1440),
        };
        assert_eq!(rg16.geometry.texture_target(), TextureTarget::Texture2d);
        let (attrs, len) =
            build_dmabuf_egl_attribs_with_modifier(&rg16, Some(DRM_FORMAT_MOD_LINEAR))
                .expect("RG16 attribs");
        let slice = &attrs[..len - 1];
        assert_eq!(
            pairs(slice, EGL_LINUX_DRM_FOURCC_EXT),
            Some(DRM_FORMAT_RGB565 as i32)
        );
        assert_eq!(pairs(slice, EGL_DMA_BUF_PLANE0_PITCH_EXT), Some(1440));
        assert_eq!(pairs(slice, EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT), Some(0));
        assert_eq!(pairs(slice, EGL_DMA_BUF_PLANE1_OFFSET_EXT), None);
        assert_eq!(pairs(slice, EGL_YUV_COLOR_SPACE_HINT_EXT), None);

        // Fail-closed validation cases
        assert_eq!(
            build_dmabuf_egl_attribs(&DmabufFrameDesc {
                dmabuf_fd: -1,
                geometry: rg16.geometry
            }),
            Err(AttribError::InvalidFd(-1))
        );
        assert_eq!(
            build_dmabuf_egl_attribs(&DmabufFrameDesc {
                dmabuf_fd: 5,
                geometry: DmabufGeometry::rgb565(720, 480, 720)
            }),
            Err(AttribError::StrideTooSmall {
                stride: 720,
                min_required: 1440
            })
        );
        assert_eq!(
            build_dmabuf_egl_attribs(&DmabufFrameDesc {
                dmabuf_fd: 5,
                geometry: DmabufGeometry::nv12(801, 480, 801, 384_000, 801)
            }),
            Err(AttribError::OddSubsampledDimensions {
                width: 801,
                height: 480
            })
        );
    }

    // ── 2. Generation-Tracked VSYNC Ring Tests ───────────────────────────────

    fn make_dummy_fds(count: usize) -> Vec<OwnedFd> {
        (0..count)
            .map(|_| File::open("/dev/null").unwrap().into())
            .collect()
    }

    #[test]
    fn slot_ring_enforces_vsync_pinning_generations_and_two_phase_bind() {
        let mut ring = DmabufSlotRing::new();
        assert_eq!(ring.generation(), 0);
        assert!(!ring.is_live());

        let tr1 = ring.register(
            DmabufGeometry::nv12(800, 480, 800, 384_000, 800),
            make_dummy_fds(4),
        );
        assert_eq!(tr1.new_generation, 1);
        assert!(tr1.old_fds.is_empty());
        assert!(ring.is_live());
        assert!(
            !ring.has_bound_frame(),
            "no black blink before first bound PRESENT"
        );

        // Enqueue 0, then 1 before bind -> 0 superseded & returned immediately for RELEASE.
        assert_eq!(
            ring.enqueue_present(DmabufPresent {
                cmd: DMABUF_CMD_PRESENT,
                buf_idx: 0,
                seq: 1,
                fps_x10: 600,
                meta_word: 0
            }),
            None
        );
        assert_eq!(
            ring.enqueue_present(DmabufPresent {
                cmd: DMABUF_CMD_PRESENT,
                buf_idx: 1,
                seq: 2,
                fps_x10: 600,
                meta_word: DmabufPresent::encode_right_edge_luma(200)
            }),
            Some(0)
        );

        let pending = ring.peek_pending().unwrap();
        assert_eq!(pending.generation, 1);
        assert_eq!(pending.slot_index, 1);
        assert_eq!(pending.meta.right_edge_luma, Some(200));
        ring.commit_bound(1);
        assert!(ring.has_bound_frame());

        // Next frame 2 fails EGL bind -> slot 1 stays displayed, slot 2 returned immediately.
        assert_eq!(
            ring.enqueue_present(DmabufPresent {
                cmd: DMABUF_CMD_PRESENT,
                buf_idx: 2,
                seq: 3,
                fps_x10: 600,
                meta_word: 0
            }),
            None
        );
        assert_eq!(ring.reject_pending(2), Some(2));
        assert_eq!(ring.displayed().map(|(i, _)| i), Some(1));

        // Frame 3 binds cleanly -> slot 1 queued for post-VSYNC retirement (not released yet!).
        assert_eq!(
            ring.enqueue_present(DmabufPresent {
                cmd: DMABUF_CMD_PRESENT,
                buf_idx: 3,
                seq: 4,
                fps_x10: 600,
                meta_word: 0
            }),
            None
        );
        ring.commit_bound(3);
        let (ret, n) = ring.on_post_vsync_swap();
        assert_eq!(&ret[..n], &[1]);

        // Re-register bumps generation -> stale generation-1 manual release MUST be ignored!
        let tr2 = ring.register(DmabufGeometry::rgb565(720, 480, 1440), make_dummy_fds(2));
        assert_eq!(tr2.old_generation, 1);
        assert_eq!(tr2.new_generation, 2);
        assert_eq!(tr2.old_fds.len(), 4);
        assert_eq!(tr2.release_indices, vec![3]);
        assert_eq!(ring.release_slot(1, 0), None);
    }

    #[test]
    fn slot_ring_depth2_elastic_fifo_absorbs_burst_caps_overflow_and_cleans_up() {
        let mk_present = |idx: u32, seq: u32, luma: u8| DmabufPresent {
            cmd: DMABUF_CMD_PRESENT,
            buf_idx: idx,
            seq,
            fps_x10: 600,
            meta_word: DmabufPresent::encode_right_edge_luma(luma),
        };

        // 1. Default / new() stays strictly depth-1 legacy parity; with_max_pending clamps 1..=2.
        let def = DmabufSlotRing::new();
        assert_eq!(def.max_pending(), 1);
        assert_eq!(def.pending_len(), 0);
        assert_eq!(DmabufSlotRing::default().max_pending(), 1);
        assert_eq!(DmabufSlotRing::with_max_pending(0).max_pending(), 1);
        assert_eq!(
            DmabufSlotRing::with_max_pending(99).max_pending(),
            MAX_PENDING_DMABUFS
        );
        assert_eq!(MAX_PENDING_DMABUFS, 2);

        // 2. Depth-2 ring accepts a 2-frame burst [0, 1] with ZERO drops and delivers FIFO!
        let mut ring = DmabufSlotRing::with_max_pending(2);
        assert_eq!(ring.max_pending(), 2);
        let tr1 = ring.register(
            DmabufGeometry::nv12(800, 480, 800, 384_000, 800),
            make_dummy_fds(6),
        );
        assert_eq!(tr1.new_generation, 1);
        assert_eq!(
            ring.max_pending(),
            2,
            "register() must preserve max_pending"
        );

        // Out-of-range index still returns Some(idx) immediately without mutating queue.
        assert_eq!(ring.enqueue_present(mk_present(9, 1, 10)), Some(9));
        assert_eq!(ring.pending_len(), 0);

        assert_eq!(ring.enqueue_present(mk_present(0, 10, 100)), None);
        assert_eq!(ring.pending_len(), 1);
        assert_eq!(ring.enqueue_present(mk_present(1, 11, 110)), None);
        assert_eq!(ring.pending_len(), 2);

        // Duplicate slot index already queued updates metadata in place with None returned (no double-release).
        assert_eq!(ring.enqueue_present(mk_present(1, 12, 120)), None);
        assert_eq!(ring.pending_len(), 2);

        // FIFO delivery: peek -> commit delivers slot 0 first, then slot 1 (with updated seq=12/luma=120).
        let p0 = ring.peek_pending().expect("slot 0 first");
        assert_eq!(p0.slot_index, 0);
        assert_eq!(p0.meta.seq, 10);
        assert_eq!(p0.meta.right_edge_luma, Some(100));
        ring.commit_bound(0);
        assert_eq!(ring.pending_len(), 1);
        assert_eq!(ring.displayed().map(|(i, m)| (i, m.seq)), Some((0, 10)));

        let p1 = ring.peek_pending().expect("slot 1 second");
        assert_eq!(p1.slot_index, 1);
        assert_eq!(p1.meta.seq, 12);
        assert_eq!(p1.meta.right_edge_luma, Some(120));
        ring.commit_bound(1);
        assert_eq!(ring.pending_len(), 0);
        assert_eq!(ring.displayed().map(|(i, m)| (i, m.seq)), Some((1, 12)));
        let (ret, n) = ring.on_post_vsync_swap();
        assert_eq!(&ret[..n], &[0]);

        // 3. Depth-2 3-frame overflow [2, 3, 4]: 3rd arrival drops oldest (2), leaving FIFO [3, 4].
        assert_eq!(ring.enqueue_present(mk_present(2, 20, 20)), None);
        assert_eq!(ring.enqueue_present(mk_present(3, 21, 30)), None);
        assert_eq!(ring.enqueue_present(mk_present(4, 22, 40)), Some(2));
        assert_eq!(ring.pending_len(), 2);
        assert_eq!(ring.peek_pending().map(|p| p.slot_index), Some(3));

        // 4. reject_pending removes failed slot 3 while leaving displayed=1 untouched & promoting slot 4!
        assert_eq!(ring.reject_pending(3), Some(3));
        assert_eq!(ring.displayed().map(|(i, _)| i), Some(1));
        assert_eq!(ring.pending_len(), 1);
        assert_eq!(ring.peek_pending().map(|p| p.slot_index), Some(4));

        // 5. release_slot removes queued slot 4 while preserving remaining order & ignoring stale gen.
        assert_eq!(ring.enqueue_present(mk_present(5, 23, 50)), None);
        assert_eq!(ring.pending_len(), 2);
        assert_eq!(ring.release_slot(99, 4), None);
        assert_eq!(ring.release_slot(1, 4), Some(4));
        assert_eq!(ring.pending_len(), 1);
        assert_eq!(ring.peek_pending().map(|p| p.slot_index), Some(5));

        // 6. release_active_buffers, register, and clear cleanly drain & dedup all tracked slots
        //    while preserving max_pending == 2!
        assert_eq!(ring.enqueue_present(mk_present(2, 24, 60)), None);
        // Currently tracked: pending=[5, 2], displayed=1 -> commit 5 puts 1 in retiring, pending=[2], displayed=5!
        ring.commit_bound(5);
        let active = ring.release_active_buffers();
        assert_eq!(active, vec![2, 5, 1]);
        assert!(!ring.has_any_tracked());
        assert_eq!(ring.pending_len(), 0);
        assert_eq!(ring.max_pending(), 2);

        // Re-populate pending=[0, 1], displayed=2 -> register() drains all 3 & preserves max_pending == 2.
        assert_eq!(ring.enqueue_present(mk_present(2, 30, 1)), None);
        ring.commit_bound(2);
        assert_eq!(ring.enqueue_present(mk_present(0, 31, 2)), None);
        assert_eq!(ring.enqueue_present(mk_present(1, 32, 3)), None);
        let tr2 = ring.register(
            DmabufGeometry::nv12(800, 480, 800, 384_000, 800),
            make_dummy_fds(4),
        );
        assert_eq!(tr2.release_indices, vec![0, 1, 2]);
        assert_eq!(ring.max_pending(), 2);
        assert_eq!(ring.pending_len(), 0);

        // Populate pending=[0, 1] -> clear() drains both & preserves max_pending == 2.
        assert_eq!(ring.enqueue_present(mk_present(0, 40, 4)), None);
        assert_eq!(ring.enqueue_present(mk_present(1, 41, 5)), None);
        let tr3 = ring.clear();
        assert_eq!(tr3.release_indices, vec![0, 1]);
        assert_eq!(ring.max_pending(), 2);
        assert_eq!(ring.pending_len(), 0);
        assert!(!ring.has_any_tracked());
    }

    // ── 3. Mock EGL/GLES2 Importer Tests ─────────────────────────────────────

    #[derive(Default)]
    struct MockEglState {
        exts: &'static [u8],
        reject_modifier_once: bool,
        next_img_id: usize,
        create_calls: usize,
        destroy_calls: usize,
        live_images: Vec<usize>,
        last_bind_target: u32,
        last_bind_tex: u32,
        active_tex_unit: u32,
        active_tex_history: Vec<u32>,
    }

    static MOCK_EGL: Mutex<MockEglState> = Mutex::new(MockEglState {
        exts: b"EGL_EXT_image_dma_buf_import EGL_EXT_image_dma_buf_import_modifiers\0",
        reject_modifier_once: false,
        next_img_id: 1,
        create_calls: 0,
        destroy_calls: 0,
        live_images: Vec::new(),
        last_bind_target: 0,
        last_bind_tex: 0,
        active_tex_unit: GL_TEXTURE0 + 3,
        active_tex_history: Vec::new(),
    });
    static MOCK_EGL_LOCK: Mutex<()> = Mutex::new(());

    unsafe extern "C" fn mock_query_string(_d: EglDisplay, _name: i32) -> *const c_char {
        MOCK_EGL.lock().unwrap().exts.as_ptr() as *const c_char
    }
    unsafe extern "C" fn mock_get_error() -> i32 {
        0x3004
    }
    unsafe extern "C" fn mock_create_image(
        _d: EglDisplay,
        _ctx: EglContext,
        target: u32,
        _buf: EglClientBuffer,
        attribs: *const i32,
    ) -> EglImageKhr {
        assert_eq!(target, EGL_LINUX_DMA_BUF_EXT);
        let mut st = MOCK_EGL.lock().unwrap();
        st.create_calls += 1;
        // Scan attribs for modifier if testing modifier fallback retry
        let mut has_mod = false;
        let mut i = 0isize;
        loop {
            let k = *attribs.offset(i);
            if k == EGL_NONE {
                break;
            }
            if k == EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT {
                has_mod = true;
            }
            i += 2;
        }
        if has_mod && st.reject_modifier_once {
            st.reject_modifier_once = false;
            return EGL_NO_IMAGE_KHR;
        }
        let id = st.next_img_id;
        st.next_img_id += 1;
        st.live_images.push(id);
        id as EglImageKhr
    }
    unsafe extern "C" fn mock_destroy_image(_d: EglDisplay, img: EglImageKhr) -> u32 {
        let mut st = MOCK_EGL.lock().unwrap();
        st.destroy_calls += 1;
        let id = img as usize;
        if let Some(pos) = st.live_images.iter().position(|&x| x == id) {
            st.live_images.remove(pos);
        }
        1
    }
    unsafe extern "C" fn mock_egl_image_target(target: u32, _img: EglImageKhr) {
        MOCK_EGL.lock().unwrap().last_bind_target = target;
    }
    unsafe extern "C" fn mock_get_integerv(pname: u32, params: *mut i32) {
        if pname == GL_ACTIVE_TEXTURE {
            *params = MOCK_EGL.lock().unwrap().active_tex_unit as i32;
        }
    }
    unsafe extern "C" fn mock_active_texture(unit: u32) {
        let mut st = MOCK_EGL.lock().unwrap();
        st.active_tex_unit = unit;
        st.active_tex_history.push(unit);
    }
    unsafe extern "C" fn mock_bind_texture(_target: u32, tex: u32) {
        if tex != 0 {
            MOCK_EGL.lock().unwrap().last_bind_tex = tex;
        }
    }
    unsafe extern "C" fn mock_tex_parameteri(_target: u32, _pname: u32, _param: i32) {}

    fn mock_procs() -> EglGlesProcs {
        EglGlesProcs {
            egl_query_string: mock_query_string,
            egl_get_error: mock_get_error,
            egl_create_image_khr: mock_create_image,
            egl_destroy_image_khr: mock_destroy_image,
            gl_egl_image_target_texture2d_oes: mock_egl_image_target,
            gl_get_integerv: mock_get_integerv,
            gl_active_texture: mock_active_texture,
            gl_bind_texture: mock_bind_texture,
            gl_tex_parameteri: mock_tex_parameteri,
        }
    }

    fn reset_mock_egl(reject_modifier_once: bool) {
        let mut st = MOCK_EGL.lock().unwrap();
        st.exts = b"EGL_EXT_image_dma_buf_import EGL_EXT_image_dma_buf_import_modifiers\0";
        st.reject_modifier_once = reject_modifier_once;
        st.next_img_id = 1;
        st.create_calls = 0;
        st.destroy_calls = 0;
        st.live_images.clear();
        st.last_bind_target = 0;
        st.last_bind_tex = 0;
        st.active_tex_unit = GL_TEXTURE0 + 3;
        st.active_tex_history.clear();
    }

    #[test]
    fn egl_importer_caches_retries_modifier_fallback_restores_texture_unit_and_drops_cleanly() {
        let _guard = MOCK_EGL_LOCK.lock().unwrap();
        reset_mock_egl(true);

        let fake_display = 0x1234usize as EglDisplay;
        let mut imp = unsafe { EglDmabufImporter::from_procs(fake_display, mock_procs()) }.unwrap();
        assert!(imp.has_dmabuf_modifiers());

        // RG16 with reject_modifier_once=true -> fails with mod=0, retries cleanly without mod -> GL_TEXTURE_2D!
        let rg16 = DmabufFrameDesc {
            dmabuf_fd: 10,
            geometry: DmabufGeometry::rgb565(720, 480, 1440),
        };
        let target = imp.bind_frame(1, &rg16, 42).unwrap();
        assert_eq!(target, TextureTarget::Texture2d);
        assert_eq!(imp.cached_image_count(), 1);
        {
            let st = MOCK_EGL.lock().unwrap();
            assert_eq!(
                st.create_calls, 2,
                "must fallback retry once after mod=0 rejection"
            );
            assert_eq!(st.last_bind_target, GL_TEXTURE_2D);
            assert_eq!(st.last_bind_tex, 42);
            // Active texture unit GL_TEXTURE3 MUST be restored!
            assert_eq!(st.active_tex_unit, GL_TEXTURE0 + 3);
            assert_eq!(st.active_tex_history, vec![GL_TEXTURE0, GL_TEXTURE0 + 3]);
        }

        // Second bind of same (gen=1, fd=10) hits cache (0 extra eglCreateImageKHR calls!).
        let _ = imp.bind_frame(1, &rg16, 42).unwrap();
        assert_eq!(MOCK_EGL.lock().unwrap().create_calls, 2);

        // NV12 binds to GL_TEXTURE_EXTERNAL_OES.
        let nv12 = DmabufFrameDesc {
            dmabuf_fd: 11,
            geometry: DmabufGeometry::nv12(800, 480, 800, 384_000, 800),
        };
        assert_eq!(
            imp.bind_frame(1, &nv12, 43).unwrap(),
            TextureTarget::ExternalOes
        );
        assert_eq!(
            MOCK_EGL.lock().unwrap().last_bind_target,
            GL_TEXTURE_EXTERNAL_OES
        );
        assert_eq!(imp.cached_image_count(), 2);

        // Generation eviction destroys all gen-1 images cleanly!
        imp.evict_generation(1);
        assert_eq!(imp.cached_image_count(), 0);
        assert!(MOCK_EGL.lock().unwrap().live_images.is_empty());

        drop(imp);
        let st = MOCK_EGL.lock().unwrap();
        assert!(st.live_images.is_empty());
        assert_eq!(st.destroy_calls, 2);
    }

    // ── 4. End-to-End Mock L1 Socket -> DmabufTextureStream Test ─────────────

    struct MockL1Server {
        listen_fd: OwnedFd,
        path: PathBuf,
    }

    impl MockL1Server {
        fn bind(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "mzd-de-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
                    % 1_000_000
            ));
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("video.sock");
            #[cfg(target_os = "linux")]
            let stype = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
            #[cfg(not(target_os = "linux"))]
            let stype = libc::SOCK_STREAM;
            let fd = unsafe { libc::socket(libc::AF_UNIX, stype, 0) };
            assert!(fd >= 0);
            let listen_fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut addr: libc::sockaddr_un = unsafe { zeroed() };
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            for (i, &b) in path.as_os_str().as_encoded_bytes().iter().enumerate() {
                addr.sun_path[i] = b as libc::c_char;
            }
            let rc = unsafe {
                libc::bind(
                    listen_fd.as_raw_fd(),
                    &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                    size_of::<libc::sockaddr_un>() as libc::socklen_t,
                )
            };
            assert_eq!(rc, 0);
            assert_eq!(unsafe { libc::listen(listen_fd.as_raw_fd(), 4) }, 0);
            Self { listen_fd, path }
        }

        fn accept(&self) -> OwnedFd {
            let cfd = unsafe {
                libc::accept(self.listen_fd.as_raw_fd(), ptr::null_mut(), ptr::null_mut())
            };
            assert!(cfd >= 0);
            unsafe { OwnedFd::from_raw_fd(cfd) }
        }
    }

    impl Drop for MockL1Server {
        fn drop(&mut self) {
            if let Some(parent) = self.path.parent() {
                let _ = fs::remove_dir_all(parent);
            }
        }
    }

    fn send_with_fds(sock: RawFd, bytes: &[u8], fds: &[RawFd]) {
        let mut iov = libc::iovec {
            iov_base: bytes.as_ptr() as *mut libc::c_void,
            iov_len: bytes.len(),
        };
        #[repr(C)]
        union Cbuf {
            buf: [u8; 128],
            _align: libc::cmsghdr,
        }
        let mut cbuf = Cbuf { buf: [0u8; 128] };
        let mut msg: libc::msghdr = unsafe { zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if !fds.is_empty() {
            let fd_bytes = std::mem::size_of_val(fds);
            msg.msg_control = unsafe { cbuf.buf.as_mut_ptr() as *mut libc::c_void };
            msg.msg_controllen = unsafe { libc::CMSG_SPACE(fd_bytes as _) } as _;
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as _) as _;
                ptr::copy_nonoverlapping(
                    fds.as_ptr() as *const u8,
                    libc::CMSG_DATA(cmsg),
                    fd_bytes,
                );
            }
        }
        let rc = unsafe { libc::sendmsg(sock, &msg, 0) };
        assert_eq!(rc as usize, bytes.len());
    }

    fn recv_release(sock: RawFd) -> DmabufRelease {
        let mut rel = DmabufRelease::default();
        let rc = unsafe {
            libc::recv(
                sock,
                &mut rel as *mut DmabufRelease as *mut libc::c_void,
                size_of::<DmabufRelease>(),
                0,
            )
        };
        assert_eq!(rc as usize, size_of::<DmabufRelease>());
        assert_eq!(rel.cmd, DMABUF_CMD_RELEASE);
        rel
    }

    #[test]
    fn e2e_stream_connects_registers_presents_releases_and_restarts_cleanly() {
        let _guard = MOCK_EGL_LOCK.lock().unwrap();
        reset_mock_egl(false);

        let srv = MockL1Server::bind("e2e");
        let fake_display = 0x5678usize as EglDisplay;
        let imp = unsafe { EglDmabufImporter::from_procs(fake_display, mock_procs()) }.unwrap();
        let mut stream = DmabufTextureStream::connect(&srv.path, imp, 99).unwrap();
        let peer = srv.accept();

        // 1. Producer sends REGISTER_BUFFERS_V2 (RG16 camera, count=2, plus 1 excess fd closed cleanly!)
        let f0 = File::open("/dev/null").unwrap();
        let f1 = File::open("/dev/null").unwrap();
        let f_extra = File::open("/dev/null").unwrap();
        let reg_v2 = DmabufRegV2 {
            cmd: DMABUF_CMD_REGISTER_V2,
            count: 2,
            width: 720,
            height: 480,
            y_stride: 1440,
            u_offset: 0,
            v_offset: 0,
            uv_stride: 0,
            buf_size: 720 * 480 * 2,
            fourcc: DRM_FORMAT_RGB565,
        };
        let reg_bytes = unsafe {
            std::slice::from_raw_parts(
                &reg_v2 as *const DmabufRegV2 as *const u8,
                size_of::<DmabufRegV2>(),
            )
        };
        send_with_fds(
            peer.as_raw_fd(),
            reg_bytes,
            &[f0.as_raw_fd(), f1.as_raw_fd(), f_extra.as_raw_fd()],
        );

        // Send PRESENT slot 0 (camera signal LOCKED)
        let p0 = DmabufPresent {
            cmd: DMABUF_CMD_PRESENT,
            buf_idx: 0,
            seq: 10,
            fps_x10: 600,
            meta_word: DmabufPresent::encode_camera_signal(CameraSignalState::Locked),
        };
        let p0_bytes = unsafe {
            std::slice::from_raw_parts(
                &p0 as *const DmabufPresent as *const u8,
                size_of::<DmabufPresent>(),
            )
        };
        send_with_fds(peer.as_raw_fd(), p0_bytes, &[]);

        let bound = stream.poll_and_bind().unwrap().expect("bound RG16 frame");
        assert_eq!(bound.texture_id, 99);
        assert_eq!(bound.texture_target, TextureTarget::Texture2d);
        assert_eq!(bound.width, 720);
        assert_eq!(bound.height, 480);
        assert_eq!(bound.crop, CropRect::full(720, 480));
        assert_eq!(bound.generation, 1);
        assert_eq!(bound.slot_index, 0);
        assert_eq!(bound.camera_signal_state, Some(CameraSignalState::Locked));

        // Send PRESENT slot 1 -> binds slot 1, retires slot 0 on on_post_vsync_swap()!
        let p1 = DmabufPresent {
            cmd: DMABUF_CMD_PRESENT,
            buf_idx: 1,
            seq: 11,
            fps_x10: 600,
            meta_word: DmabufPresent::encode_camera_signal(CameraSignalState::Locked),
        };
        let p1_bytes = unsafe {
            std::slice::from_raw_parts(
                &p1 as *const DmabufPresent as *const u8,
                size_of::<DmabufPresent>(),
            )
        };
        send_with_fds(peer.as_raw_fd(), p1_bytes, &[]);
        let bound1 = stream.poll_and_bind().unwrap().expect("bound slot 1");
        assert_eq!(bound1.slot_index, 1);
        assert_eq!(stream.on_post_vsync_swap(), 1);
        assert_eq!(recv_release(peer.as_raw_fd()).buf_idx, 0);

        // 2. STOP keeps persistent connection alive, releases slot 1, and destroys EGLImages!
        let stop = DmabufStop {
            cmd: DMABUF_CMD_STOP,
        };
        let stop_bytes = unsafe {
            std::slice::from_raw_parts(
                &stop as *const DmabufStop as *const u8,
                size_of::<DmabufStop>(),
            )
        };
        send_with_fds(peer.as_raw_fd(), stop_bytes, &[]);
        assert_eq!(stream.poll_and_bind().unwrap(), None);
        assert!(
            stream.is_connected(),
            "CMD_STOP must keep Fork A socket connected"
        );
        assert_eq!(recv_release(peer.as_raw_fd()).buf_idx, 1);
        assert!(MOCK_EGL.lock().unwrap().live_images.is_empty());

        // 3. Re-register with v1 NV12 -> generation bumps to 2, binds GL_TEXTURE_EXTERNAL_OES!
        let reg_v1 = DmabufRegV1 {
            cmd: DMABUF_CMD_REGISTER_V1,
            count: 1,
            width: 800,
            height: 480,
            y_stride: 800,
            u_offset: 384_000,
            v_offset: 0,
            uv_stride: 800,
            buf_size: 576_000,
        };
        let reg1_bytes = unsafe {
            std::slice::from_raw_parts(
                &reg_v1 as *const DmabufRegV1 as *const u8,
                size_of::<DmabufRegV1>(),
            )
        };
        send_with_fds(peer.as_raw_fd(), reg1_bytes, &[f0.as_raw_fd()]);
        let p2 = DmabufPresent {
            cmd: DMABUF_CMD_PRESENT,
            buf_idx: 0,
            seq: 1,
            fps_x10: 600,
            meta_word: DmabufPresent::encode_right_edge_luma(128),
        };
        let p2_bytes = unsafe {
            std::slice::from_raw_parts(
                &p2 as *const DmabufPresent as *const u8,
                size_of::<DmabufPresent>(),
            )
        };
        send_with_fds(peer.as_raw_fd(), p2_bytes, &[]);
        let bound2 = stream.poll_and_bind().unwrap().expect("bound NV12 frame");
        assert_eq!(bound2.generation, 2);
        assert_eq!(bound2.texture_target, TextureTarget::ExternalOes);
        assert_eq!(bound2.right_edge_luma, Some(128));

        // 4. Drop sends final RELEASE(0) and destroys remaining EGLImages cleanly!
        drop(stream);
        assert_eq!(recv_release(peer.as_raw_fd()).buf_idx, 0);
        assert!(MOCK_EGL.lock().unwrap().live_images.is_empty());
    }

    #[test]
    fn fail_closed_on_missing_egl_ext_null_display_short_fds_disconnect_and_stale_release() {
        let _guard = MOCK_EGL_LOCK.lock().unwrap();
        reset_mock_egl(false);

        // Null display and missing EGL_EXT_image_dma_buf_import fail closed cleanly.
        assert!(matches!(
            unsafe { EglDmabufImporter::from_procs(EGL_NO_DISPLAY, mock_procs()) },
            Err(EglImportError::NoDisplay)
        ));
        MOCK_EGL.lock().unwrap().exts = b"EGL_KHR_image_base\0";
        assert!(matches!(
            unsafe { EglDmabufImporter::from_procs(0x1111usize as EglDisplay, mock_procs()) },
            Err(EglImportError::MissingExtension(
                "EGL_EXT_image_dma_buf_import"
            ))
        ));

        // Restore valid extensions & test invalid texture_id == 0.
        reset_mock_egl(false);
        let mut imp =
            unsafe { EglDmabufImporter::from_procs(0x1111usize as EglDisplay, mock_procs()) }
                .unwrap();
        let rg16 = DmabufFrameDesc {
            dmabuf_fd: 7,
            geometry: DmabufGeometry::rgb565(720, 480, 1440),
        };
        assert_eq!(
            imp.bind_frame(1, &rg16, 0),
            Err(EglImportError::InvalidTextureId)
        );

        // Short SCM_RIGHTS FD count on REGISTER_V2 fails closed (closes received FD, zero leak).
        let srv = MockL1Server::bind("err");
        let mut client = DmabufIpcClient::connect(&srv.path).unwrap();
        let peer = srv.accept();
        let f0 = File::open("/dev/null").unwrap();
        let bad_reg = DmabufRegV2 {
            cmd: DMABUF_CMD_REGISTER_V2,
            count: 3, // claims 3 FDs, only 1 sent!
            width: 720,
            height: 480,
            y_stride: 1440,
            u_offset: 0,
            v_offset: 0,
            uv_stride: 0,
            buf_size: 720 * 480 * 2,
            fourcc: DRM_FORMAT_RGB565,
        };
        let bad_bytes = unsafe {
            std::slice::from_raw_parts(
                &bad_reg as *const DmabufRegV2 as *const u8,
                size_of::<DmabufRegV2>(),
            )
        };
        send_with_fds(peer.as_raw_fd(), bad_bytes, &[f0.as_raw_fd()]);
        let err = client.try_recv().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        drop(peer);
        drop(client);

        // Disconnect + manual generation-checked release_frame + reconnect lifecycle
        let mut stream = DmabufTextureStream::connect(&srv.path, imp, 77).unwrap();
        let peer2 = srv.accept();
        let reg_ok = DmabufRegV2 {
            cmd: DMABUF_CMD_REGISTER_V2,
            count: 1,
            width: 720,
            height: 480,
            y_stride: 1440,
            u_offset: 0,
            v_offset: 0,
            uv_stride: 0,
            buf_size: 720 * 480 * 2,
            fourcc: DRM_FORMAT_RGB565,
        };
        let reg_bytes = unsafe {
            std::slice::from_raw_parts(
                &reg_ok as *const DmabufRegV2 as *const u8,
                size_of::<DmabufRegV2>(),
            )
        };
        send_with_fds(peer2.as_raw_fd(), reg_bytes, &[f0.as_raw_fd()]);
        let p0 = DmabufPresent {
            cmd: DMABUF_CMD_PRESENT,
            buf_idx: 0,
            seq: 1,
            fps_x10: 600,
            meta_word: 0,
        };
        let p0_bytes = unsafe {
            std::slice::from_raw_parts(
                &p0 as *const DmabufPresent as *const u8,
                size_of::<DmabufPresent>(),
            )
        };
        send_with_fds(peer2.as_raw_fd(), p0_bytes, &[]);
        let frame = stream.poll_and_bind().unwrap().unwrap();
        assert!(
            !stream.release_frame(frame.generation + 1, 0),
            "stale gen ignored"
        );
        assert!(
            stream.release_frame(frame.generation, 0),
            "matching gen released"
        );
        assert_eq!(recv_release(peer2.as_raw_fd()).buf_idx, 0);

        // Peer EOF cleans up EGLImages & marks disconnected, then reconnect() recovers cleanly!
        drop(peer2);
        assert_eq!(stream.poll_and_bind().unwrap(), None);
        assert!(!stream.is_connected());
        assert!(MOCK_EGL.lock().unwrap().live_images.is_empty());
        stream.reconnect().unwrap();
        let _peer3 = srv.accept();
        assert!(stream.is_connected());
    }

    #[test]
    fn reference_shaders_obey_glsl_es_100_and_gc2000_hygiene() {
        assert!(
            shaders::EXTERNAL_OES_FRAG.contains("#extension GL_OES_EGL_image_external : require")
        );
        assert!(shaders::EXTERNAL_OES_FRAG.contains("samplerExternalOES"));
        assert!(shaders::TEXTURE_2D_FRAG.contains("sampler2D"));
        assert!(shaders::FULLSCREEN_QUAD_VERT.contains("gl_Position"));
        for src in [
            shaders::FULLSCREEN_QUAD_VERT,
            shaders::EXTERNAL_OES_FRAG,
            shaders::TEXTURE_2D_FRAG,
        ] {
            assert!(!src.contains("#version 300"));
            assert!(!src.contains("OES_standard_derivatives"));
            assert!(!src.contains("pow("));
        }
    }

    #[test]
    fn bound_texture_frame_uv_crop_bottom_up_preserves_macroblock_padded_window() {
        let make_frame = |w: u32, h: u32, crop: CropRect| BoundTextureFrame {
            texture_id: 1,
            texture_target: TextureTarget::ExternalOes,
            width: w,
            height: h,
            crop,
            fourcc: DRM_FORMAT_NV12,
            generation: 1,
            slot_index: 0,
            seq: 1,
            fps_x10: 600,
            right_edge_luma: None,
            camera_signal_state: None,
        };

        // Full 800x480 frame: top (aUv.y=1) -> v=0.0 (DMABUF top); bottom (aUv.y=0) -> v=1.0.
        let full = make_frame(800, 480, CropRect::full(800, 480));
        assert_eq!(full.uv_crop_top_down(), [0.0, 0.0, 1.0, 1.0]);
        let full_bu = full.uv_crop_bottom_up();
        assert!((full_bu[1] + 1.0 * full_bu[3] - 0.0).abs() < 1e-6);
        assert!((full_bu[1] + 0.0 * full_bu[3] - 1.0).abs() < 1e-6);

        // Macroblock-padded CODA960 800x480 active window inside 800x496 surface:
        // screen top (aUv.y=1) -> v=0.0, screen bottom (aUv.y=0) -> v=480/496 (never bottom padding!).
        let padded = make_frame(
            800,
            496,
            CropRect {
                x: 0,
                y: 0,
                width: 800,
                height: 480,
            },
        );
        let v_scale = 480.0 / 496.0;
        let td = padded.uv_crop_top_down();
        assert!((td[1] - 0.0).abs() < 1e-6);
        assert!((td[3] - v_scale).abs() < 1e-6);

        let bu = padded.uv_crop_bottom_up();
        assert!((bu[0] - 0.0).abs() < 1e-6);
        assert!((bu[2] - 1.0).abs() < 1e-6);
        assert!((bu[1] + 1.0 * bu[3] - 0.0).abs() < 1e-6);
        assert!((bu[1] + 0.0 * bu[3] - v_scale).abs() < 1e-6);
    }
}
