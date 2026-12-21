// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux DRM/KMS + GBM + EGL/GLES 2.0 backend (`imx-drm` + Vivante GC2000 `etnaviv` kmsro).
//!
//! Zero build-time `.so` links: dynamically loads `libdrm.so.2`, `libgbm.so.1`, `libEGL.so.1`,
//! and `libGLESv2.so.2` via `libc::dlopen`/`dlsym`. Exposes non-blocking VSync page-flip
//! primitives (`drm_fd()` + `begin_flip()` / `poll_flip()`) and clean `drop_master()` /
//! `reclaim_master()` with zero hot-loop heap allocations.

use super::{cstr_to_string, with_c_symbol, GlConfig};
use crate::drm_common::{
    compute_swap_telemetry, dedup_overlay_gem_handles, env_drm_device, select_kms_card,
    validate_direct_overlay_slot, DirectOverlaySlotDesc, DrmCardProbe, FlipSubmission,
    OverlayFlipState, PageFlipTracker, SwapTelemetry, DRM_FORMAT_ARGB8888, DRM_FORMAT_NV12,
    DRM_FORMAT_XRGB8888, KMS_DISCOVERY_POLL, KMS_DISCOVERY_TIMEOUT, MAX_DRM_CARD_SCAN,
};
use crate::error::DisplayError;
use core::ffi::{c_char, c_int, c_uint, c_ulong, c_void, CStr};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

// Linux UAPI DRM ioctls (compiler-verified against ARMv7 & x86_64 <drm/drm.h> & <drm/drm_mode.h>).
const DRM_IOCTL_GEM_CLOSE: libc::c_ulong = 0x4008_6409;
const DRM_IOCTL_SET_CLIENT_CAP: libc::c_ulong = 0x4010_640d;
const DRM_IOCTL_SET_MASTER: libc::c_ulong = 0x0000_641e;
const DRM_IOCTL_DROP_MASTER: libc::c_ulong = 0x0000_641f;
const DRM_IOCTL_PRIME_FD_TO_HANDLE: libc::c_ulong = 0xc00c_642e;
const DRM_IOCTL_MODE_GETPROPERTY: libc::c_ulong = 0xc040_64aa;
const DRM_IOCTL_MODE_GETPLANERESOURCES: libc::c_ulong = 0xc010_64b5;
const DRM_IOCTL_MODE_GETPLANE: libc::c_ulong = 0xc020_64b6;
const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: libc::c_ulong = 0xc020_64b9;
const DRM_IOCTL_MODE_ATOMIC: libc::c_ulong = 0xc038_64bc;

const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
const DRM_CLIENT_CAP_ATOMIC: u64 = 3;

const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;
const DRM_MODE_CONNECTED: u32 = 1;
const DRM_MODE_CONNECTOR_LVDS: u32 = 7;
const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;
const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;
const DRM_MODE_ATOMIC_NONBLOCK: u32 = 0x0200;
const DRM_MODE_PROP_RANGE: u32 = 1 << 1;
const DRM_MODE_PROP_IMMUTABLE: u32 = 1 << 2;
const DRM_MODE_PROP_ENUM: u32 = 1 << 3;
const DRM_PLANE_TYPE_OVERLAY: u64 = 0;
const DRM_PLANE_TYPE_PRIMARY: u64 = 1;
const DRM_EVENT_CONTEXT_VERSION: c_int = 2;

const GBM_FORMAT_XRGB8888: u32 = DRM_FORMAT_XRGB8888;
const GBM_BO_USE_SCANOUT: u32 = 1 << 0;
const GBM_BO_USE_RENDERING: u32 = 1 << 2;

const EGL_FALSE: u32 = 0;
const EGL_NONE: i32 = 0x3038;
const EGL_PLATFORM_GBM_KHR: u32 = 0x31D7;
const EGL_OPENGL_ES_API: u32 = 0x30A0;
const EGL_OPENGL_ES2_BIT: i32 = 0x0004;
const EGL_WINDOW_BIT: i32 = 0x0004;
const EGL_SURFACE_TYPE: i32 = 0x3033;
const EGL_RED_SIZE: i32 = 0x3024;
const EGL_GREEN_SIZE: i32 = 0x3023;
const EGL_BLUE_SIZE: i32 = 0x3022;
const EGL_ALPHA_SIZE: i32 = 0x3021;
const EGL_DEPTH_SIZE: i32 = 0x3025;
const EGL_STENCIL_SIZE: i32 = 0x3026;
const EGL_NATIVE_VISUAL_ID: i32 = 0x302E;
const EGL_RENDERABLE_TYPE: i32 = 0x3040;
const EGL_CONTEXT_CLIENT_VERSION: i32 = 0x3098;

const GL_VENDOR: u32 = 0x1F00;
const GL_RENDERER: u32 = 0x1F01;
const GL_VERSION: u32 = 0x1F02;

type GbmDevice = c_void;
type GbmSurface = c_void;
type GbmBo = c_void;
type EglDisplay = *mut c_void;
type EglConfig = *mut c_void;
type EglContext = *mut c_void;
type EglSurface = *mut c_void;

const EGL_NO_DISPLAY: EglDisplay = ptr::null_mut();
const EGL_NO_CONTEXT: EglContext = ptr::null_mut();
const EGL_NO_SURFACE: EglSurface = ptr::null_mut();

#[repr(C)]
union GbmBoHandle {
    ptr: *mut c_void,
    s32: i32,
    u32_: u32,
    s64: i64,
    u64_: u64,
}

#[repr(C)]
struct DrmModeRes {
    count_fbs: c_int,
    fbs: *mut u32,
    count_crtcs: c_int,
    crtcs: *mut u32,
    count_connectors: c_int,
    connectors: *mut u32,
    count_encoders: c_int,
    encoders: *mut u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    type_: u32,
    name: [c_char; 32],
}

#[repr(C)]
struct DrmModeCrtc {
    crtc_id: u32,
    buffer_id: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    mode_valid: c_int,
    mode: DrmModeModeInfo,
    gamma_size: c_int,
}

#[repr(C)]
struct DrmModeEncoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[repr(C)]
struct DrmModeConnector {
    connector_id: u32,
    encoder_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    count_modes: c_int,
    modes: *mut DrmModeModeInfo,
    count_props: c_int,
    props: *mut u32,
    prop_values: *mut u64,
    count_encoders: c_int,
    encoders: *mut u32,
}

#[repr(C)]
struct DrmEventContext {
    version: c_int,
    vblank_handler: Option<
        unsafe extern "C" fn(
            fd: c_int,
            sequence: c_uint,
            tv_sec: c_uint,
            tv_usec: c_uint,
            user_data: *mut c_void,
        ),
    >,
    page_flip_handler: Option<
        unsafe extern "C" fn(
            fd: c_int,
            sequence: c_uint,
            tv_sec: c_uint,
            tv_usec: c_uint,
            user_data: *mut c_void,
        ),
    >,
}

type GbmBoDestroyFn = unsafe extern "C" fn(bo: *mut GbmBo, data: *mut c_void);

type EglGetPlatformDisplayFn = unsafe extern "C" fn(
    platform: u32,
    native_display: *mut c_void,
    attrib_list: *const isize,
) -> EglDisplay;

type EglGetPlatformDisplayExtFn = unsafe extern "C" fn(
    platform: u32,
    native_display: *mut c_void,
    attrib_list: *const i32,
) -> EglDisplay;

type EglCreatePlatformWindowSurfaceFn = unsafe extern "C" fn(
    dpy: EglDisplay,
    config: EglConfig,
    native_window: *mut c_void,
    attrib_list: *const isize,
) -> EglSurface;

struct DrmFns {
    get_resources: unsafe extern "C" fn(fd: c_int) -> *mut DrmModeRes,
    free_resources: unsafe extern "C" fn(ptr: *mut DrmModeRes),
    get_connector: unsafe extern "C" fn(fd: c_int, connector_id: u32) -> *mut DrmModeConnector,
    free_connector: unsafe extern "C" fn(ptr: *mut DrmModeConnector),
    get_encoder: unsafe extern "C" fn(fd: c_int, encoder_id: u32) -> *mut DrmModeEncoder,
    free_encoder: unsafe extern "C" fn(ptr: *mut DrmModeEncoder),
    get_crtc: unsafe extern "C" fn(fd: c_int, crtc_id: u32) -> *mut DrmModeCrtc,
    free_crtc: unsafe extern "C" fn(ptr: *mut DrmModeCrtc),
    set_crtc: unsafe extern "C" fn(
        fd: c_int,
        crtc_id: u32,
        buffer_id: u32,
        x: u32,
        y: u32,
        connectors: *mut u32,
        count: c_int,
        mode: *mut DrmModeModeInfo,
    ) -> c_int,
    add_fb: unsafe extern "C" fn(
        fd: c_int,
        width: u32,
        height: u32,
        depth: u8,
        bpp: u8,
        pitch: u32,
        bo_handle: u32,
        buf_id: *mut u32,
    ) -> c_int,
    add_fb2: unsafe extern "C" fn(
        fd: c_int,
        width: u32,
        height: u32,
        pixel_format: u32,
        bo_handles: *const u32,
        pitches: *const u32,
        offsets: *const u32,
        buf_id: *mut u32,
        flags: u32,
    ) -> c_int,
    rm_fb: unsafe extern "C" fn(fd: c_int, buffer_id: u32) -> c_int,
    page_flip: unsafe extern "C" fn(
        fd: c_int,
        crtc_id: u32,
        fb_id: u32,
        flags: u32,
        user_data: *mut c_void,
    ) -> c_int,
    handle_event: unsafe extern "C" fn(fd: c_int, evctx: *mut DrmEventContext) -> c_int,
}

struct GbmFns {
    create_device: unsafe extern "C" fn(fd: c_int) -> *mut GbmDevice,
    device_destroy: unsafe extern "C" fn(gbm: *mut GbmDevice),
    surface_create: unsafe extern "C" fn(
        gbm: *mut GbmDevice,
        width: u32,
        height: u32,
        format: u32,
        flags: u32,
    ) -> *mut GbmSurface,
    surface_destroy: unsafe extern "C" fn(surface: *mut GbmSurface),
    surface_lock_front_buffer: unsafe extern "C" fn(surface: *mut GbmSurface) -> *mut GbmBo,
    surface_release_buffer: unsafe extern "C" fn(surface: *mut GbmSurface, bo: *mut GbmBo),
    bo_get_width: unsafe extern "C" fn(bo: *mut GbmBo) -> u32,
    bo_get_height: unsafe extern "C" fn(bo: *mut GbmBo) -> u32,
    bo_get_stride: unsafe extern "C" fn(bo: *mut GbmBo) -> u32,
    bo_get_handle: unsafe extern "C" fn(bo: *mut GbmBo) -> GbmBoHandle,
    bo_set_user_data:
        unsafe extern "C" fn(bo: *mut GbmBo, data: *mut c_void, destroy_cb: Option<GbmBoDestroyFn>),
    bo_get_user_data: unsafe extern "C" fn(bo: *mut GbmBo) -> *mut c_void,
}

struct EglFns {
    get_display: unsafe extern "C" fn(display_id: *mut c_void) -> EglDisplay,
    get_platform_display: Option<EglGetPlatformDisplayFn>,
    create_platform_window_surface: Option<EglCreatePlatformWindowSurfaceFn>,
    initialize: unsafe extern "C" fn(dpy: EglDisplay, major: *mut i32, minor: *mut i32) -> u32,
    terminate: unsafe extern "C" fn(dpy: EglDisplay) -> u32,
    bind_api: unsafe extern "C" fn(api: u32) -> u32,
    choose_config: unsafe extern "C" fn(
        dpy: EglDisplay,
        attrib_list: *const i32,
        configs: *mut EglConfig,
        config_size: i32,
        num_config: *mut i32,
    ) -> u32,
    get_config_attrib: unsafe extern "C" fn(
        dpy: EglDisplay,
        config: EglConfig,
        attribute: i32,
        value: *mut i32,
    ) -> u32,
    create_context: unsafe extern "C" fn(
        dpy: EglDisplay,
        config: EglConfig,
        share_context: EglContext,
        attrib_list: *const i32,
    ) -> EglContext,
    destroy_context: unsafe extern "C" fn(dpy: EglDisplay, ctx: EglContext) -> u32,
    create_window_surface: unsafe extern "C" fn(
        dpy: EglDisplay,
        config: EglConfig,
        win: c_ulong,
        attrib_list: *const i32,
    ) -> EglSurface,
    destroy_surface: unsafe extern "C" fn(dpy: EglDisplay, surface: EglSurface) -> u32,
    make_current: unsafe extern "C" fn(
        dpy: EglDisplay,
        draw: EglSurface,
        read: EglSurface,
        ctx: EglContext,
    ) -> u32,
    swap_buffers: unsafe extern "C" fn(dpy: EglDisplay, surface: EglSurface) -> u32,
    get_proc_address: unsafe extern "C" fn(procname: *const c_char) -> *const c_void,
    get_error: unsafe extern "C" fn() -> i32,
}

struct Gles2Fns {
    handle: *mut c_void,
    get_string: unsafe extern "C" fn(name: u32) -> *const u8,
    viewport: unsafe extern "C" fn(x: c_int, y: c_int, w: c_int, h: c_int),
}

struct PlatformLibs {
    drm: DrmFns,
    gbm: GbmFns,
    egl: EglFns,
    gles2: Gles2Fns,
}

// SAFETY: Resolved dynamic symbols and `dlopen` handles are immutable process-wide entries
// kept alive for the lifetime of the process via `OnceLock`.
unsafe impl Send for PlatformLibs {}
unsafe impl Sync for PlatformLibs {}

static PLATFORM_LIBS: OnceLock<Result<PlatformLibs, String>> = OnceLock::new();

fn last_dlerror() -> String {
    unsafe {
        let err = libc::dlerror();
        if err.is_null() {
            "unknown dlerror".to_string()
        } else {
            CStr::from_ptr(err).to_string_lossy().into_owned()
        }
    }
}

fn dlopen_any(candidates: &[&str]) -> Result<*mut c_void, String> {
    let mut errors = Vec::with_capacity(candidates.len());
    for &name in candidates {
        let cname = CString::new(name).map_err(|_| format!("invalid soname: {name}"))?;
        // Use RTLD_LAZY to avoid eagerly paging in unused Mesa/etnaviv PLT relocations from
        // cold eMMC during boot; load_platform_libs() still validates every required symbol
        // eagerly via dlsym_req().
        let handle = unsafe { libc::dlopen(cname.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        if !handle.is_null() {
            return Ok(handle);
        }
        errors.push(format!("{name}: {}", last_dlerror()));
    }
    Err(format!("dlopen failed ({})", errors.join("; ")))
}

unsafe fn dlsym_req<T: Copy>(handle: *mut c_void, symbol: &str) -> Result<T, String> {
    let csym = CString::new(symbol).map_err(|_| format!("invalid symbol: {symbol}"))?;
    let p = libc::dlsym(handle, csym.as_ptr());
    if p.is_null() {
        return Err(format!("dlsym({symbol}) failed: {}", last_dlerror()));
    }
    Ok(core::mem::transmute_copy(&p))
}

unsafe fn dlsym_opt<T: Copy>(handle: *mut c_void, symbol: &str) -> Option<T> {
    let csym = CString::new(symbol).ok()?;
    let p = libc::dlsym(handle, csym.as_ptr());
    if p.is_null() {
        None
    } else {
        Some(core::mem::transmute_copy(&p))
    }
}

fn load_platform_libs() -> Result<&'static PlatformLibs, DisplayError> {
    let res = PLATFORM_LIBS.get_or_init(|| unsafe {
        let drm_h = dlopen_any(&["libdrm.so.2", "libdrm.so"])?;
        let gbm_h = dlopen_any(&["libgbm.so.1", "libgbm.so"])?;
        let egl_h = dlopen_any(&["libEGL.so.1", "libEGL.so"])?;
        let gles2_h = dlopen_any(&["libGLESv2.so.2", "libGLESv2.so"])?;

        let drm = DrmFns {
            get_resources: dlsym_req(drm_h, "drmModeGetResources")?,
            free_resources: dlsym_req(drm_h, "drmModeFreeResources")?,
            get_connector: dlsym_req(drm_h, "drmModeGetConnector")?,
            free_connector: dlsym_req(drm_h, "drmModeFreeConnector")?,
            get_encoder: dlsym_req(drm_h, "drmModeGetEncoder")?,
            free_encoder: dlsym_req(drm_h, "drmModeFreeEncoder")?,
            get_crtc: dlsym_req(drm_h, "drmModeGetCrtc")?,
            free_crtc: dlsym_req(drm_h, "drmModeFreeCrtc")?,
            set_crtc: dlsym_req(drm_h, "drmModeSetCrtc")?,
            add_fb: dlsym_req(drm_h, "drmModeAddFB")?,
            add_fb2: dlsym_req(drm_h, "drmModeAddFB2")?,
            rm_fb: dlsym_req(drm_h, "drmModeRmFB")?,
            page_flip: dlsym_req(drm_h, "drmModePageFlip")?,
            handle_event: dlsym_req(drm_h, "drmHandleEvent")?,
        };

        let gbm = GbmFns {
            create_device: dlsym_req(gbm_h, "gbm_create_device")?,
            device_destroy: dlsym_req(gbm_h, "gbm_device_destroy")?,
            surface_create: dlsym_req(gbm_h, "gbm_surface_create")?,
            surface_destroy: dlsym_req(gbm_h, "gbm_surface_destroy")?,
            surface_lock_front_buffer: dlsym_req(gbm_h, "gbm_surface_lock_front_buffer")?,
            surface_release_buffer: dlsym_req(gbm_h, "gbm_surface_release_buffer")?,
            bo_get_width: dlsym_req(gbm_h, "gbm_bo_get_width")?,
            bo_get_height: dlsym_req(gbm_h, "gbm_bo_get_height")?,
            bo_get_stride: dlsym_req(gbm_h, "gbm_bo_get_stride")?,
            bo_get_handle: dlsym_req(gbm_h, "gbm_bo_get_handle")?,
            bo_set_user_data: dlsym_req(gbm_h, "gbm_bo_set_user_data")?,
            bo_get_user_data: dlsym_req(gbm_h, "gbm_bo_get_user_data")?,
        };

        let egl = EglFns {
            get_display: dlsym_req(egl_h, "eglGetDisplay")?,
            get_platform_display: dlsym_opt(egl_h, "eglGetPlatformDisplay"),
            create_platform_window_surface: dlsym_opt(egl_h, "eglCreatePlatformWindowSurface"),
            initialize: dlsym_req(egl_h, "eglInitialize")?,
            terminate: dlsym_req(egl_h, "eglTerminate")?,
            bind_api: dlsym_req(egl_h, "eglBindAPI")?,
            choose_config: dlsym_req(egl_h, "eglChooseConfig")?,
            get_config_attrib: dlsym_req(egl_h, "eglGetConfigAttrib")?,
            create_context: dlsym_req(egl_h, "eglCreateContext")?,
            destroy_context: dlsym_req(egl_h, "eglDestroyContext")?,
            create_window_surface: dlsym_req(egl_h, "eglCreateWindowSurface")?,
            destroy_surface: dlsym_req(egl_h, "eglDestroySurface")?,
            make_current: dlsym_req(egl_h, "eglMakeCurrent")?,
            swap_buffers: dlsym_req(egl_h, "eglSwapBuffers")?,
            get_proc_address: dlsym_req(egl_h, "eglGetProcAddress")?,
            get_error: dlsym_req(egl_h, "eglGetError")?,
        };

        let gles2 = Gles2Fns {
            handle: gles2_h,
            get_string: dlsym_req(gles2_h, "glGetString")?,
            viewport: dlsym_req(gles2_h, "glViewport")?,
        };

        Ok(PlatformLibs {
            drm,
            gbm,
            egl,
            gles2,
        })
    });

    res.as_ref()
        .map_err(|e| DisplayError::LibraryLoad(e.clone()))
}

struct DrmFbData {
    drm_fd: RawFd,
    fb_id: u32,
    rm_fb: unsafe extern "C" fn(fd: c_int, buffer_id: u32) -> c_int,
}

unsafe extern "C" fn drm_fb_destroy_callback(_bo: *mut GbmBo, data: *mut c_void) {
    if data.is_null() {
        return;
    }
    let fb = Box::from_raw(data as *mut DrmFbData);
    if fb.fb_id != 0 {
        let _ = (fb.rm_fb)(fb.drm_fd, fb.fb_id);
    }
}

/// Heap-pinned VSync flip completion state passed as `user_data` to `drmModePageFlip`.
/// Stable heap address guarantees a delayed kernel flip event NEVER causes stack UAF.
#[derive(Default)]
struct PageFlipState {
    waiting: AtomicBool,
    vsync_us: AtomicU64,
}

unsafe extern "C" fn page_flip_handler(
    _fd: c_int,
    _sequence: c_uint,
    tv_sec: c_uint,
    tv_usec: c_uint,
    user_data: *mut c_void,
) {
    if !user_data.is_null() {
        let st = &*(user_data as *const PageFlipState);
        let ts = (tv_sec as u64)
            .saturating_mul(1_000_000)
            .saturating_add(tv_usec as u64);
        st.vsync_us.store(ts, Ordering::Release);
        st.waiting.store(false, Ordering::Release);
    }
}

fn drm_ioctl_noarg(fd: RawFd, req: libc::c_ulong) -> io::Result<()> {
    loop {
        if unsafe { libc::ioctl(fd, req as _) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

fn drm_ioctl<T>(fd: RawFd, req: libc::c_ulong, arg: &mut T) -> io::Result<()> {
    loop {
        if unsafe { libc::ioctl(fd, req as _, arg as *mut T) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

#[repr(C)]
#[derive(Default)]
struct DrmGemClose {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmSetClientCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Default)]
struct DrmPrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeGetPlaneRes {
    plane_id_ptr: u64,
    count_planes: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeGetPlane {
    plane_id: u32,
    crtc_id: u32,
    fb_id: u32,
    possible_crtcs: u32,
    gamma_size: u32,
    count_format_types: u32,
    format_type_ptr: u64,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeObjGetProperties {
    props_ptr: u64,
    prop_values_ptr: u64,
    count_props: u32,
    obj_id: u32,
    obj_type: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DrmModePropertyEnum {
    value: u64,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Default)]
struct DrmModeGetProperty {
    values_ptr: u64,
    enum_blob_ptr: u64,
    prop_id: u32,
    flags: u32,
    name: [u8; 32],
    count_values: u32,
    count_enum_blobs: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeAtomic {
    flags: u32,
    count_objs: u32,
    objs_ptr: u64,
    count_props_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    reserved: u64,
    user_data: u64,
}

// Compile-time UAPI size locks matching ARMv7 & x86_64 Linux <drm/drm.h> & <drm/drm_mode.h>.
const _: () = assert!(core::mem::size_of::<DrmGemClose>() == 8);
const _: () = assert!(core::mem::size_of::<DrmSetClientCap>() == 16);
const _: () = assert!(core::mem::size_of::<DrmPrimeHandle>() == 12);
const _: () = assert!(core::mem::size_of::<DrmModeGetPlaneRes>() == 16);
const _: () = assert!(core::mem::size_of::<DrmModeGetPlane>() == 32);
const _: () = assert!(core::mem::size_of::<DrmModeObjGetProperties>() == 32);
const _: () = assert!(core::mem::size_of::<DrmModePropertyEnum>() == 40);
const _: () = assert!(core::mem::size_of::<DrmModeGetProperty>() == 64);
const _: () = assert!(core::mem::size_of::<DrmModeAtomic>() == 56);

fn prop_name_str(raw: &[u8; 32]) -> &str {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    core::str::from_utf8(&raw[..end]).unwrap_or("")
}

#[derive(Debug, Clone, Copy)]
struct PlanePropIds {
    plane_id: u32,
    fb_id: u32,
    crtc_id: u32,
    src_x: u32,
    src_y: u32,
    src_w: u32,
    src_h: u32,
    crtc_x: u32,
    crtc_y: u32,
    crtc_w: u32,
    crtc_h: u32,
    /// Optional mutable `zpos` property ID and max range value (e.g. `2` on Mazda `DP-FG`).
    zpos_max: Option<(u32, u64)>,
    /// Optional mutable `COLOR_ENCODING` property ID and `BT.601` enum value (`0`).
    color_encoding_bt601: Option<(u32, u64)>,
    /// Optional mutable `COLOR_RANGE` property ID and `limited` enum value (`0`).
    color_range_limited: Option<(u32, u64)>,
}

struct AtomicOverlayCaps {
    primary: PlanePropIds,
    overlay: PlanePropIds,
    overlay_formats: Vec<u32>,
}

struct RegisteredOverlaySlot {
    fb_id: u32,
    width: u32,
    height: u32,
}

/// Zero-allocation stack builder for `DRM_IOCTL_MODE_ATOMIC` commits on the 60 Hz hot path.
struct AtomicCommitBuilder {
    objs: [u32; 2],
    count_props: [u32; 2],
    props: [u32; 28],
    vals: [u64; 28],
    n_objs: usize,
    n_props: usize,
}

impl AtomicCommitBuilder {
    const fn new() -> Self {
        Self {
            objs: [0; 2],
            count_props: [0; 2],
            props: [0; 28],
            vals: [0; 28],
            n_objs: 0,
            n_props: 0,
        }
    }

    #[inline]
    fn push_prop(&mut self, obj_idx: usize, prop_id: u32, value: u64) {
        self.props[self.n_props] = prop_id;
        self.vals[self.n_props] = value;
        self.n_props += 1;
        self.count_props[obj_idx] += 1;
    }

    fn push_plane_enable(
        &mut self,
        p: &PlanePropIds,
        crtc_id: u32,
        fb_id: u32,
        src_size: (u32, u32),
        crtc_size: (u32, u32),
        apply_overlay_extras: bool,
    ) {
        let (src_w, src_h) = src_size;
        let (crtc_w, crtc_h) = crtc_size;
        let obj_idx = self.n_objs;
        self.objs[obj_idx] = p.plane_id;
        self.count_props[obj_idx] = 0;
        self.n_objs += 1;

        self.push_prop(obj_idx, p.fb_id, u64::from(fb_id));
        self.push_prop(obj_idx, p.crtc_id, u64::from(crtc_id));
        self.push_prop(obj_idx, p.src_x, 0);
        self.push_prop(obj_idx, p.src_y, 0);
        self.push_prop(obj_idx, p.src_w, u64::from(src_w) << 16);
        self.push_prop(obj_idx, p.src_h, u64::from(src_h) << 16);
        self.push_prop(obj_idx, p.crtc_x, 0);
        self.push_prop(obj_idx, p.crtc_y, 0);
        self.push_prop(obj_idx, p.crtc_w, u64::from(crtc_w));
        self.push_prop(obj_idx, p.crtc_h, u64::from(crtc_h));
        if apply_overlay_extras {
            if let Some((pid, zmax)) = p.zpos_max {
                self.push_prop(obj_idx, pid, zmax);
            }
            if let Some((pid, enc)) = p.color_encoding_bt601 {
                self.push_prop(obj_idx, pid, enc);
            }
            if let Some((pid, rng)) = p.color_range_limited {
                self.push_prop(obj_idx, pid, rng);
            }
        }
    }

    fn push_plane_disable(&mut self, p: &PlanePropIds) {
        let obj_idx = self.n_objs;
        self.objs[obj_idx] = p.plane_id;
        self.count_props[obj_idx] = 0;
        self.n_objs += 1;

        self.push_prop(obj_idx, p.fb_id, 0);
        self.push_prop(obj_idx, p.crtc_id, 0);
        self.push_prop(obj_idx, p.src_x, 0);
        self.push_prop(obj_idx, p.src_y, 0);
        self.push_prop(obj_idx, p.src_w, 0);
        self.push_prop(obj_idx, p.src_h, 0);
        self.push_prop(obj_idx, p.crtc_x, 0);
        self.push_prop(obj_idx, p.crtc_y, 0);
        self.push_prop(obj_idx, p.crtc_w, 0);
        self.push_prop(obj_idx, p.crtc_h, 0);
    }

    fn commit(&self, fd: RawFd, flags: u32, user_data: u64) -> io::Result<()> {
        let mut req = DrmModeAtomic {
            flags,
            count_objs: self.n_objs as u32,
            objs_ptr: self.objs.as_ptr() as usize as u64,
            count_props_ptr: self.count_props.as_ptr() as usize as u64,
            props_ptr: self.props.as_ptr() as usize as u64,
            prop_values_ptr: self.vals.as_ptr() as usize as u64,
            reserved: 0,
            user_data,
        };
        drm_ioctl(fd, DRM_IOCTL_MODE_ATOMIC, &mut req)
    }
}

fn discover_plane_props(fd: RawFd, plane_id: u32) -> Option<(u64, PlanePropIds)> {
    let mut obj = DrmModeObjGetProperties {
        obj_id: plane_id,
        obj_type: DRM_MODE_OBJECT_PLANE,
        ..DrmModeObjGetProperties::default()
    };
    drm_ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut obj).ok()?;
    let count = obj.count_props as usize;
    if count == 0 || count > 128 {
        return None;
    }
    let mut prop_ids = vec![0u32; count];
    let mut prop_vals = vec![0u64; count];
    obj.props_ptr = prop_ids.as_mut_ptr() as usize as u64;
    obj.prop_values_ptr = prop_vals.as_mut_ptr() as usize as u64;
    drm_ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut obj).ok()?;

    let mut plane_type: Option<u64> = None;
    let mut fb_id = 0u32;
    let mut crtc_id = 0u32;
    let mut src_x = 0u32;
    let mut src_y = 0u32;
    let mut src_w = 0u32;
    let mut src_h = 0u32;
    let mut crtc_x = 0u32;
    let mut crtc_y = 0u32;
    let mut crtc_w = 0u32;
    let mut crtc_h = 0u32;
    let mut zpos_max: Option<(u32, u64)> = None;
    let mut color_encoding_bt601: Option<(u32, u64)> = None;
    let mut color_range_limited: Option<(u32, u64)> = None;

    for (&pid, &val) in prop_ids.iter().zip(prop_vals.iter()) {
        let mut gp = DrmModeGetProperty {
            prop_id: pid,
            ..DrmModeGetProperty::default()
        };
        if drm_ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &mut gp).is_err() {
            continue;
        }
        let name = prop_name_str(&gp.name);
        let mutable = (gp.flags & DRM_MODE_PROP_IMMUTABLE) == 0;
        match name {
            "type" => plane_type = Some(val),
            "FB_ID" => fb_id = pid,
            "CRTC_ID" => crtc_id = pid,
            "SRC_X" => src_x = pid,
            "SRC_Y" => src_y = pid,
            "SRC_W" => src_w = pid,
            "SRC_H" => src_h = pid,
            "CRTC_X" => crtc_x = pid,
            "CRTC_Y" => crtc_y = pid,
            "CRTC_W" => crtc_w = pid,
            "CRTC_H" => crtc_h = pid,
            "zpos" if mutable && (gp.flags & DRM_MODE_PROP_RANGE) != 0 && gp.count_values >= 2 => {
                let cv = (gp.count_values as usize).min(16);
                let mut vals = vec![0u64; cv];
                gp.values_ptr = vals.as_mut_ptr() as usize as u64;
                gp.count_values = cv as u32;
                gp.count_enum_blobs = 0;
                if drm_ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &mut gp).is_ok() {
                    zpos_max = Some((pid, vals[1]));
                }
            }
            "COLOR_ENCODING"
                if mutable && (gp.flags & DRM_MODE_PROP_ENUM) != 0 && gp.count_enum_blobs > 0 =>
            {
                let ce = (gp.count_enum_blobs as usize).min(16);
                let mut enums = vec![DrmModePropertyEnum::default(); ce];
                gp.enum_blob_ptr = enums.as_mut_ptr() as usize as u64;
                gp.count_enum_blobs = ce as u32;
                gp.count_values = 0;
                if drm_ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &mut gp).is_ok() {
                    if let Some(e) = enums
                        .iter()
                        .find(|e| prop_name_str(&e.name).contains("601"))
                    {
                        color_encoding_bt601 = Some((pid, e.value));
                    }
                }
            }
            "COLOR_RANGE"
                if mutable && (gp.flags & DRM_MODE_PROP_ENUM) != 0 && gp.count_enum_blobs > 0 =>
            {
                let ce = (gp.count_enum_blobs as usize).min(16);
                let mut enums = vec![DrmModePropertyEnum::default(); ce];
                gp.enum_blob_ptr = enums.as_mut_ptr() as usize as u64;
                gp.count_enum_blobs = ce as u32;
                gp.count_values = 0;
                if drm_ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &mut gp).is_ok() {
                    if let Some(e) = enums.iter().find(|e| {
                        prop_name_str(&e.name)
                            .to_ascii_lowercase()
                            .contains("limited")
                    }) {
                        color_range_limited = Some((pid, e.value));
                    }
                }
            }
            _ => {}
        }
    }

    let ptype = plane_type?;
    if fb_id == 0
        || crtc_id == 0
        || src_x == 0
        || src_y == 0
        || src_w == 0
        || src_h == 0
        || crtc_x == 0
        || crtc_y == 0
        || crtc_w == 0
        || crtc_h == 0
    {
        return None;
    }

    Some((
        ptype,
        PlanePropIds {
            plane_id,
            fb_id,
            crtc_id,
            src_x,
            src_y,
            src_w,
            src_h,
            crtc_x,
            crtc_y,
            crtc_w,
            crtc_h,
            zpos_max,
            color_encoding_bt601,
            color_range_limited,
        },
    ))
}

fn discover_atomic_overlay(fd: RawFd, crtc_idx: u32) -> Option<AtomicOverlayCaps> {
    if crtc_idx >= 32 {
        return None;
    }
    let crtc_bit = 1u32 << crtc_idx;

    let mut cap_univ = DrmSetClientCap {
        capability: DRM_CLIENT_CAP_UNIVERSAL_PLANES,
        value: 1,
    };
    drm_ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &mut cap_univ).ok()?;

    let mut cap_atomic = DrmSetClientCap {
        capability: DRM_CLIENT_CAP_ATOMIC,
        value: 1,
    };
    drm_ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &mut cap_atomic).ok()?;

    let mut pres = DrmModeGetPlaneRes::default();
    drm_ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &mut pres).ok()?;
    let n_planes = pres.count_planes as usize;
    if n_planes == 0 || n_planes > 64 {
        return None;
    }
    let mut plane_ids = vec![0u32; n_planes];
    pres.plane_id_ptr = plane_ids.as_mut_ptr() as usize as u64;
    drm_ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &mut pres).ok()?;

    let mut primary: Option<PlanePropIds> = None;
    let mut overlay: Option<(PlanePropIds, Vec<u32>)> = None;

    for &pid in &plane_ids {
        let mut gp = DrmModeGetPlane {
            plane_id: pid,
            ..DrmModeGetPlane::default()
        };
        if drm_ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &mut gp).is_err() {
            continue;
        }
        if (gp.possible_crtcs & crtc_bit) == 0 {
            continue;
        }
        let n_fmts = (gp.count_format_types as usize).min(128);
        let mut fmts = vec![0u32; n_fmts];
        if n_fmts > 0 {
            gp.format_type_ptr = fmts.as_mut_ptr() as usize as u64;
            gp.count_format_types = n_fmts as u32;
            if drm_ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &mut gp).is_err() {
                continue;
            }
        }

        let Some((ptype, props)) = discover_plane_props(fd, pid) else {
            continue;
        };
        if ptype == DRM_PLANE_TYPE_PRIMARY && primary.is_none() {
            primary = Some(props);
        } else if ptype == DRM_PLANE_TYPE_OVERLAY
            && fmts.contains(&DRM_FORMAT_NV12)
            && overlay.is_none()
        {
            overlay = Some((props, fmts));
        }
        if primary.is_some() && overlay.is_some() {
            break;
        }
    }

    let (overlay_props, overlay_formats) = overlay?;
    Some(AtomicOverlayCaps {
        primary: primary?,
        overlay: overlay_props,
        overlay_formats,
    })
}

fn drm_gem_close(fd: RawFd, handle: u32) {
    if handle != 0 {
        let mut arg = DrmGemClose { handle, pad: 0 };
        let _ = drm_ioctl(fd, DRM_IOCTL_GEM_CLOSE, &mut arg);
    }
}

struct DiscoveredCard {
    file: File,
    conn_id: u32,
    crtc_id: u32,
    crtc_idx: u32,
    mode: DrmModeModeInfo,
}

pub struct DrmEglDisplay {
    libs: &'static PlatformLibs,
    drm_file: File,
    gbm_device: *mut GbmDevice,
    gbm_surface: *mut GbmSurface,
    egl_display: EglDisplay,
    egl_context: EglContext,
    egl_surface: EglSurface,
    crtc_id: u32,
    connector_id: u32,
    mode: DrmModeModeInfo,
    saved_crtc: *mut DrmModeCrtc,
    flip_state: Box<PageFlipState>,
    flip_tracker: PageFlipTracker<*mut GbmBo>,
    atomic_overlay: Option<AtomicOverlayCaps>,
    overlay_slots: Vec<RegisteredOverlaySlot>,
    overlay_gem_handles: Vec<u32>,
    overlay_flip: OverlayFlipState,
    pending_submit_instant: Option<Instant>,
    last_vsync_us: Option<u64>,
    last_swap_instant: Option<Instant>,
    modeset_done: bool,
    master_held: bool,
    width: u32,
    height: u32,
    card_path: PathBuf,
    renderer_info: String,
}

// SAFETY: `DrmEglDisplay` owns its DRM master fd, GBM device/surface, and EGL handles
// exclusively and stays pinned to the caller's UI compositor thread.
unsafe impl Send for DrmEglDisplay {}

impl DrmEglDisplay {
    pub fn open_auto(config: GlConfig) -> Result<Self, DisplayError> {
        let libs = load_platform_libs()?;
        if let Some(env_path) = env_drm_device() {
            if let Ok(disp) = Self::open_path_with_libs(libs, &env_path, config) {
                return Ok(disp);
            }
        }

        if !Path::new("/dev/dri").exists() {
            return Err(DisplayError::NoBackend(
                "neither $MZD_SIM_DISPLAY_SHM nor /dev/dri is present".to_string(),
            ));
        }

        let t0 = Instant::now();
        let mut last_err =
            String::from("no connected KMS DRM display card found (card indices 0..=7)");

        loop {
            let mut probes = Vec::with_capacity(MAX_DRM_CARD_SCAN);
            let mut details: [Option<DiscoveredCard>; MAX_DRM_CARD_SCAN] =
                std::array::from_fn(|_| None);

            for (idx, detail_slot) in details.iter_mut().enumerate() {
                let path = PathBuf::from(format!("/dev/dri/card{idx}"));
                let Ok(file) = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_CLOEXEC)
                    .open(&path)
                else {
                    continue;
                };
                match Self::discover_mode(libs, file.as_raw_fd()) {
                    Ok((is_lvds, conn_id, crtc_id, crtc_idx, mode)) => {
                        probes.push(DrmCardProbe {
                            card_index: idx,
                            has_kms: true,
                            is_lvds,
                        });
                        *detail_slot = Some(DiscoveredCard {
                            file,
                            conn_id,
                            crtc_id,
                            crtc_idx,
                            mode,
                        });
                    }
                    Err(e) => {
                        probes.push(DrmCardProbe {
                            card_index: idx,
                            has_kms: false,
                            is_lvds: false,
                        });
                        last_err = format!("{}: {e}", path.display());
                    }
                }
            }

            if let Some(chosen_idx) = select_kms_card(&probes) {
                let path = PathBuf::from(format!("/dev/dri/card{chosen_idx}"));
                if let Some(card) = details[chosen_idx].take() {
                    // Close all other probed DRM fds before creating GBM/EGL on the selected card.
                    drop(details);
                    return Self::open_discovered(libs, path, card, config);
                }
                return Self::open_path_with_libs(libs, &path, config);
            }

            if t0.elapsed() >= KMS_DISCOVERY_TIMEOUT {
                return Err(DisplayError::NoBackend(format!(
                    "no connected KMS card across card0..={} after {} ms (last: {last_err})",
                    MAX_DRM_CARD_SCAN - 1,
                    t0.elapsed().as_millis()
                )));
            }
            thread::sleep(KMS_DISCOVERY_POLL);
        }
    }

    pub fn open_path(card_path: &Path, config: GlConfig) -> Result<Self, DisplayError> {
        let libs = load_platform_libs()?;
        Self::open_path_with_libs(libs, card_path, config)
    }

    fn open_path_with_libs(
        libs: &'static PlatformLibs,
        card_path: &Path,
        config: GlConfig,
    ) -> Result<Self, DisplayError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(card_path)
            .map_err(|e| DisplayError::Drm(format!("open {} failed: {e}", card_path.display())))?;
        let (_is_lvds, conn_id, crtc_id, crtc_idx, mode) =
            Self::discover_mode(libs, file.as_raw_fd())?;
        Self::open_discovered(
            libs,
            card_path.to_path_buf(),
            DiscoveredCard {
                file,
                conn_id,
                crtc_id,
                crtc_idx,
                mode,
            },
            config,
        )
    }

    fn open_discovered(
        libs: &'static PlatformLibs,
        card_path: PathBuf,
        card: DiscoveredCard,
        config: GlConfig,
    ) -> Result<Self, DisplayError> {
        let fd = card.file.as_raw_fd();
        let width = u32::from(card.mode.hdisplay);
        let height = u32::from(card.mode.vdisplay);
        if width == 0 || height == 0 {
            return Err(DisplayError::Drm(format!(
                "invalid KMS mode {}x{} on {}",
                width,
                height,
                card_path.display()
            )));
        }

        // Probe kernel DRM master truthfully on open: `SET_MASTER` is a harmless no-op when
        // already held or acquires master if free, and returns EACCES/EBUSY without disturbing
        // Layer 1 when `mzdd` currently holds `DRM_FAILOVER` (e.g. cold-boot Reverse).
        let master_held = drm_ioctl_noarg(fd, DRM_IOCTL_SET_MASTER).is_ok();

        let saved_crtc = if master_held {
            unsafe { (libs.drm.get_crtc)(fd, card.crtc_id) }
        } else {
            ptr::null_mut()
        };

        let gbm_device = unsafe { (libs.gbm.create_device)(fd) };
        if gbm_device.is_null() {
            unsafe {
                if !saved_crtc.is_null() {
                    (libs.drm.free_crtc)(saved_crtc);
                }
            }
            return Err(DisplayError::Gl(
                "gbm_create_device failed on DRM KMS fd".to_string(),
            ));
        }

        let gbm_surface = unsafe {
            (libs.gbm.surface_create)(
                gbm_device,
                width,
                height,
                GBM_FORMAT_XRGB8888,
                GBM_BO_USE_SCANOUT | GBM_BO_USE_RENDERING,
            )
        };
        if gbm_surface.is_null() {
            unsafe {
                (libs.gbm.device_destroy)(gbm_device);
                if !saved_crtc.is_null() {
                    (libs.drm.free_crtc)(saved_crtc);
                }
            }
            return Err(DisplayError::Gl(format!(
                "gbm_surface_create({width}x{height}, XRGB8888, SCANOUT|RENDERING) failed"
            )));
        }

        let (egl_display, egl_context, egl_surface, renderer_info) =
            match Self::init_egl_context(libs, gbm_device, gbm_surface, config) {
                Ok(v) => v,
                Err(err) => {
                    unsafe {
                        (libs.gbm.surface_destroy)(gbm_surface);
                        (libs.gbm.device_destroy)(gbm_device);
                        if !saved_crtc.is_null() {
                            (libs.drm.free_crtc)(saved_crtc);
                        }
                    }
                    return Err(err);
                }
            };

        unsafe {
            (libs.gles2.viewport)(0, 0, width as c_int, height as c_int);
        }

        let atomic_overlay = discover_atomic_overlay(fd, card.crtc_idx);

        Ok(Self {
            libs,
            drm_file: card.file,
            gbm_device,
            gbm_surface,
            egl_display,
            egl_context,
            egl_surface,
            crtc_id: card.crtc_id,
            connector_id: card.conn_id,
            mode: card.mode,
            saved_crtc,
            flip_state: Box::new(PageFlipState::default()),
            flip_tracker: PageFlipTracker::new(),
            atomic_overlay,
            overlay_slots: Vec::new(),
            overlay_gem_handles: Vec::new(),
            overlay_flip: OverlayFlipState::new(),
            pending_submit_instant: None,
            last_vsync_us: None,
            last_swap_instant: None,
            modeset_done: false,
            master_held,
            width,
            height,
            card_path,
            renderer_info,
        })
    }

    fn discover_mode(
        libs: &PlatformLibs,
        fd: RawFd,
    ) -> Result<(bool, u32, u32, u32, DrmModeModeInfo), DisplayError> {
        unsafe {
            let res = (libs.drm.get_resources)(fd);
            if res.is_null() {
                return Err(DisplayError::Drm(
                    "drmModeGetResources returned NULL".to_string(),
                ));
            }
            let crtcs = if (*res).count_crtcs > 0 && !(*res).crtcs.is_null() {
                core::slice::from_raw_parts((*res).crtcs, (*res).count_crtcs as usize).to_vec()
            } else {
                Vec::new()
            };
            let connectors = if (*res).count_connectors > 0 && !(*res).connectors.is_null() {
                core::slice::from_raw_parts((*res).connectors, (*res).count_connectors as usize)
                    .to_vec()
            } else {
                Vec::new()
            };
            (libs.drm.free_resources)(res);

            if crtcs.is_empty() || connectors.is_empty() {
                return Err(DisplayError::Drm(
                    "DRM device exposes no CRTCs or connectors".to_string(),
                ));
            }

            let mut best: Option<(bool, u32, u32, u32, DrmModeModeInfo)> = None;
            for &cid in &connectors {
                let conn = (libs.drm.get_connector)(fd, cid);
                if conn.is_null() {
                    continue;
                }
                let connected = (*conn).connection == DRM_MODE_CONNECTED && (*conn).count_modes > 0;
                if !connected || (*conn).modes.is_null() {
                    (libs.drm.free_connector)(conn);
                    continue;
                }

                let modes =
                    core::slice::from_raw_parts((*conn).modes, (*conn).count_modes as usize);
                let chosen_mode = modes
                    .iter()
                    .find(|m| m.hdisplay == 800 && m.vdisplay == 480 && m.vrefresh >= 58)
                    .or_else(|| {
                        modes
                            .iter()
                            .find(|m| m.hdisplay == 800 && m.vdisplay == 480)
                    })
                    .or_else(|| {
                        modes
                            .iter()
                            .find(|m| (m.type_ & DRM_MODE_TYPE_PREFERRED) != 0)
                    })
                    .copied()
                    .unwrap_or(modes[0]);

                let mut chosen_crtc = crtcs[0];
                let enc_id = (*conn).encoder_id;
                if enc_id != 0 {
                    let enc = (libs.drm.get_encoder)(fd, enc_id);
                    if !enc.is_null() {
                        if (*enc).crtc_id != 0 {
                            chosen_crtc = (*enc).crtc_id;
                        } else if (*enc).possible_crtcs != 0 {
                            for (idx, &cr) in crtcs.iter().take(32).enumerate() {
                                if ((*enc).possible_crtcs & (1u32 << idx)) != 0 {
                                    chosen_crtc = cr;
                                    break;
                                }
                            }
                        }
                        (libs.drm.free_encoder)(enc);
                    }
                } else if (*conn).count_encoders > 0 && !(*conn).encoders.is_null() {
                    let encs = core::slice::from_raw_parts(
                        (*conn).encoders,
                        (*conn).count_encoders as usize,
                    );
                    for &eid in encs {
                        let enc = (libs.drm.get_encoder)(fd, eid);
                        if enc.is_null() {
                            continue;
                        }
                        if (*enc).possible_crtcs != 0 {
                            for (idx, &cr) in crtcs.iter().take(32).enumerate() {
                                if ((*enc).possible_crtcs & (1u32 << idx)) != 0 {
                                    chosen_crtc = cr;
                                    break;
                                }
                            }
                            (libs.drm.free_encoder)(enc);
                            break;
                        }
                        (libs.drm.free_encoder)(enc);
                    }
                }

                let is_lvds = (*conn).connector_type == DRM_MODE_CONNECTOR_LVDS;
                (libs.drm.free_connector)(conn);

                let crtc_idx = crtcs.iter().position(|&c| c == chosen_crtc).unwrap_or(0) as u32;
                let candidate = (is_lvds, cid, chosen_crtc, crtc_idx, chosen_mode);
                if is_lvds {
                    best = Some(candidate);
                    break;
                } else if best.is_none() {
                    best = Some(candidate);
                }
            }

            best.ok_or_else(|| {
                DisplayError::Drm("no connected DRM display connector found".to_string())
            })
        }
    }

    fn init_egl_context(
        libs: &PlatformLibs,
        gbm_device: *mut GbmDevice,
        gbm_surface: *mut GbmSurface,
        config: GlConfig,
    ) -> Result<(EglDisplay, EglContext, EglSurface, String), DisplayError> {
        unsafe {
            let egl_display = if let Some(get_plat) = libs.egl.get_platform_display {
                get_plat(EGL_PLATFORM_GBM_KHR, gbm_device, ptr::null())
            } else {
                let ext_ptr = (libs.egl.get_proc_address)(
                    b"eglGetPlatformDisplayEXT\0".as_ptr() as *const c_char
                );
                if !ext_ptr.is_null() {
                    let get_plat_ext: EglGetPlatformDisplayExtFn = core::mem::transmute(ext_ptr);
                    get_plat_ext(EGL_PLATFORM_GBM_KHR, gbm_device, ptr::null())
                } else {
                    (libs.egl.get_display)(gbm_device)
                }
            };
            if egl_display == EGL_NO_DISPLAY {
                return Err(DisplayError::Gl(format!(
                    "eglGetPlatformDisplay(EGL_PLATFORM_GBM_KHR) failed (eglError=0x{:x})",
                    (libs.egl.get_error)()
                )));
            }

            let mut major: i32 = 0;
            let mut minor: i32 = 0;
            if (libs.egl.initialize)(egl_display, &mut major, &mut minor) == EGL_FALSE {
                return Err(DisplayError::Gl(format!(
                    "eglInitialize failed (eglError=0x{:x})",
                    (libs.egl.get_error)()
                )));
            }

            if (libs.egl.bind_api)(EGL_OPENGL_ES_API) == EGL_FALSE {
                (libs.egl.terminate)(egl_display);
                return Err(DisplayError::Gl(format!(
                    "eglBindAPI(EGL_OPENGL_ES_API) failed (eglError=0x{:x})",
                    (libs.egl.get_error)()
                )));
            }

            let cfg_attribs: [i32; 17] = [
                EGL_SURFACE_TYPE,
                EGL_WINDOW_BIT,
                EGL_RENDERABLE_TYPE,
                EGL_OPENGL_ES2_BIT,
                EGL_RED_SIZE,
                8,
                EGL_GREEN_SIZE,
                8,
                EGL_BLUE_SIZE,
                8,
                EGL_ALPHA_SIZE,
                0,
                EGL_DEPTH_SIZE,
                i32::from(config.depth_bits),
                EGL_STENCIL_SIZE,
                i32::from(config.stencil_bits),
                EGL_NONE,
            ];

            let mut configs: [EglConfig; 128] = [ptr::null_mut(); 128];
            let mut num_configs: i32 = 0;
            if (libs.egl.choose_config)(
                egl_display,
                cfg_attribs.as_ptr(),
                configs.as_mut_ptr(),
                configs.len() as i32,
                &mut num_configs,
            ) == EGL_FALSE
                || num_configs <= 0
            {
                (libs.egl.terminate)(egl_display);
                return Err(DisplayError::Gl(format!(
                    "eglChooseConfig(GLES2 depth={} stencil={}) returned 0 configs (eglError=0x{:x})",
                    config.depth_bits,
                    config.stencil_bits,
                    (libs.egl.get_error)()
                )));
            }

            let mut chosen_cfg = configs[0];
            let mut found_argb = None;
            let cfg_count = (num_configs as usize).min(configs.len());
            for &cfg in &configs[..cfg_count] {
                let mut visual_id: i32 = 0;
                if (libs.egl.get_config_attrib)(
                    egl_display,
                    cfg,
                    EGL_NATIVE_VISUAL_ID,
                    &mut visual_id,
                ) != EGL_FALSE
                {
                    if visual_id as u32 == GBM_FORMAT_XRGB8888 {
                        chosen_cfg = cfg;
                        found_argb = None;
                        break;
                    } else if visual_id as u32 == DRM_FORMAT_ARGB8888 && found_argb.is_none() {
                        found_argb = Some(cfg);
                    }
                }
            }
            if let Some(argb_cfg) = found_argb {
                chosen_cfg = argb_cfg;
            }

            let ctx_attribs: [i32; 3] = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
            let egl_context = (libs.egl.create_context)(
                egl_display,
                chosen_cfg,
                EGL_NO_CONTEXT,
                ctx_attribs.as_ptr(),
            );
            if egl_context == EGL_NO_CONTEXT {
                (libs.egl.terminate)(egl_display);
                return Err(DisplayError::Gl(format!(
                    "eglCreateContext(GLES2) failed (eglError=0x{:x})",
                    (libs.egl.get_error)()
                )));
            }

            let egl_surface = if let Some(create_plat) = libs.egl.create_platform_window_surface {
                create_plat(egl_display, chosen_cfg, gbm_surface, ptr::null())
            } else {
                (libs.egl.create_window_surface)(
                    egl_display,
                    chosen_cfg,
                    gbm_surface as c_ulong,
                    ptr::null(),
                )
            };
            if egl_surface == EGL_NO_SURFACE {
                (libs.egl.destroy_context)(egl_display, egl_context);
                (libs.egl.terminate)(egl_display);
                return Err(DisplayError::Gl(format!(
                    "eglCreateWindowSurface(gbm_surface) failed (eglError=0x{:x})",
                    (libs.egl.get_error)()
                )));
            }

            if (libs.egl.make_current)(egl_display, egl_surface, egl_surface, egl_context)
                == EGL_FALSE
            {
                (libs.egl.destroy_surface)(egl_display, egl_surface);
                (libs.egl.destroy_context)(egl_display, egl_context);
                (libs.egl.terminate)(egl_display);
                return Err(DisplayError::Gl(format!(
                    "eglMakeCurrent failed (eglError=0x{:x})",
                    (libs.egl.get_error)()
                )));
            }

            let renderer_info = format!(
                "EGL {major}.{minor} | {} | {} | {}",
                cstr_to_string((libs.gles2.get_string)(GL_VENDOR)),
                cstr_to_string((libs.gles2.get_string)(GL_RENDERER)),
                cstr_to_string((libs.gles2.get_string)(GL_VERSION)),
            );

            Ok((egl_display, egl_context, egl_surface, renderer_info))
        }
    }

    fn get_or_create_fb(&self, bo: *mut GbmBo) -> Result<u32, DisplayError> {
        unsafe {
            let existing = (self.libs.gbm.bo_get_user_data)(bo);
            if !existing.is_null() {
                let fb = &*(existing as *const DrmFbData);
                return Ok(fb.fb_id);
            }

            let w = (self.libs.gbm.bo_get_width)(bo);
            let h = (self.libs.gbm.bo_get_height)(bo);
            let stride = (self.libs.gbm.bo_get_stride)(bo);
            let handle = (self.libs.gbm.bo_get_handle)(bo).u32_;
            let fd = self.drm_file.as_raw_fd();

            let handles = [handle, 0, 0, 0];
            let pitches = [stride, 0, 0, 0];
            let offsets = [0u32; 4];
            let mut fb_id: u32 = 0;

            let rc = (self.libs.drm.add_fb2)(
                fd,
                w,
                h,
                GBM_FORMAT_XRGB8888,
                handles.as_ptr(),
                pitches.as_ptr(),
                offsets.as_ptr(),
                &mut fb_id,
                0,
            );
            if rc != 0 {
                let rc2 = (self.libs.drm.add_fb)(fd, w, h, 24, 32, stride, handle, &mut fb_id);
                if rc2 != 0 {
                    return Err(DisplayError::Drm(format!(
                        "drmModeAddFB2/AddFB failed for GBM BO ({w}x{h} stride={stride} handle={handle}): {}",
                        io::Error::last_os_error()
                    )));
                }
            }

            let fb_data = Box::new(DrmFbData {
                drm_fd: fd,
                fb_id,
                rm_fb: self.libs.drm.rm_fb,
            });
            (self.libs.gbm.bo_set_user_data)(
                bo,
                Box::into_raw(fb_data) as *mut c_void,
                Some(drm_fb_destroy_callback),
            );
            Ok(fb_id)
        }
    }

    #[inline]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[inline]
    pub fn height(&self) -> u32 {
        self.height
    }

    #[inline]
    pub fn device_path(&self) -> &Path {
        &self.card_path
    }

    #[inline]
    pub fn renderer_info(&self) -> &str {
        &self.renderer_info
    }

    #[inline]
    pub fn is_master(&self) -> bool {
        self.master_held
    }

    #[inline]
    pub fn is_flip_pending(&self) -> bool {
        self.flip_state.waiting.load(Ordering::Acquire)
    }

    #[inline]
    pub fn drm_fd(&self) -> RawFd {
        self.drm_file.as_raw_fd()
    }

    #[inline]
    pub fn egl_display(&self) -> *mut c_void {
        self.egl_display
    }

    #[inline]
    pub fn gbm_device(&self) -> *mut c_void {
        self.gbm_device
    }

    #[inline]
    pub fn supports_direct_overlay(&self) -> bool {
        self.atomic_overlay.is_some()
    }

    #[inline]
    pub fn is_direct_overlay_active(&self) -> bool {
        self.overlay_flip.is_overlay_active()
    }

    fn active_gbm_gem_handles(&self) -> [u32; 2] {
        let (front_bo, pending_bo) = self.flip_tracker.active_handles();
        let h0 = front_bo
            .map(|bo| unsafe { (self.libs.gbm.bo_get_handle)(bo).u32_ })
            .unwrap_or(0);
        let h1 = pending_bo
            .map(|bo| unsafe { (self.libs.gbm.bo_get_handle)(bo).u32_ })
            .unwrap_or(0);
        [h0, h1]
    }

    fn disable_direct_overlay_sync(&mut self) {
        if !self.overlay_flip.is_overlay_active() {
            return;
        }
        if self.master_held {
            if let Some(ref caps) = self.atomic_overlay {
                let mut builder = AtomicCommitBuilder::new();
                builder.push_plane_disable(&caps.overlay);
                let _ = builder.commit(self.drm_file.as_raw_fd(), 0, 0);
            }
        }
        self.overlay_flip.on_overlay_disabled_sync();
    }

    pub fn clear_direct_overlay_pool(&mut self) {
        if self.is_flip_pending() {
            let _ = self.wait_flip(Duration::from_millis(100));
        }
        self.disable_direct_overlay_sync();

        let fd = self.drm_file.as_raw_fd();
        for slot in self.overlay_slots.drain(..) {
            if slot.fb_id != 0 {
                unsafe {
                    let _ = (self.libs.drm.rm_fb)(fd, slot.fb_id);
                }
            }
        }
        let gbm_handles = self.active_gbm_gem_handles();
        let raw_handles = core::mem::take(&mut self.overlay_gem_handles);
        for h in dedup_overlay_gem_handles(&raw_handles, &gbm_handles) {
            drm_gem_close(fd, h);
        }
    }

    pub fn register_direct_overlay_pool(
        &mut self,
        slots: &[DirectOverlaySlotDesc],
    ) -> Result<bool, DisplayError> {
        self.clear_direct_overlay_pool();

        if slots.is_empty() {
            return Ok(false);
        }
        let Some(ref caps) = self.atomic_overlay else {
            return Ok(false);
        };
        for desc in slots {
            if !caps.overlay_formats.contains(&desc.fourcc) {
                return Ok(false);
            }
        }

        let fd = self.drm_file.as_raw_fd();
        let mut created_slots: Vec<RegisteredOverlaySlot> = Vec::with_capacity(slots.len());
        let mut created_handles: Vec<u32> = Vec::with_capacity(slots.len());

        for desc in slots {
            let (plane_count, pitches, offsets) = match validate_direct_overlay_slot(desc) {
                Ok(v) => v,
                Err(msg) => {
                    let gbm_handles = self.active_gbm_gem_handles();
                    for s in created_slots {
                        unsafe {
                            let _ = (self.libs.drm.rm_fb)(fd, s.fb_id);
                        }
                    }
                    for h in dedup_overlay_gem_handles(&created_handles, &gbm_handles) {
                        drm_gem_close(fd, h);
                    }
                    return Err(DisplayError::InvalidInput(msg.to_string()));
                }
            };

            let mut prime = DrmPrimeHandle {
                handle: 0,
                flags: 0,
                fd: desc.dmabuf_fd,
            };
            if let Err(e) = drm_ioctl(fd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut prime) {
                let gbm_handles = self.active_gbm_gem_handles();
                for s in created_slots {
                    unsafe {
                        let _ = (self.libs.drm.rm_fb)(fd, s.fb_id);
                    }
                }
                for h in dedup_overlay_gem_handles(&created_handles, &gbm_handles) {
                    drm_gem_close(fd, h);
                }
                return Err(DisplayError::Drm(format!(
                    "DRM_IOCTL_PRIME_FD_TO_HANDLE(fd={}) failed: {e}",
                    desc.dmabuf_fd
                )));
            }
            created_handles.push(prime.handle);

            let handles = if plane_count == 2 {
                [prime.handle, prime.handle, 0, 0]
            } else {
                [prime.handle, 0, 0, 0]
            };
            let mut fb_id: u32 = 0;
            let rc = unsafe {
                (self.libs.drm.add_fb2)(
                    fd,
                    desc.width,
                    desc.height,
                    desc.fourcc,
                    handles.as_ptr(),
                    pitches.as_ptr(),
                    offsets.as_ptr(),
                    &mut fb_id,
                    0,
                )
            };
            if rc != 0 {
                let err = io::Error::last_os_error();
                let gbm_handles = self.active_gbm_gem_handles();
                for s in created_slots {
                    unsafe {
                        let _ = (self.libs.drm.rm_fb)(fd, s.fb_id);
                    }
                }
                for h in dedup_overlay_gem_handles(&created_handles, &gbm_handles) {
                    drm_gem_close(fd, h);
                }
                return Err(DisplayError::Drm(format!(
                    "drmModeAddFB2(fourcc=0x{:08x} {}x{} strides={:?} offsets={:?}) failed: {err}",
                    desc.fourcc, desc.width, desc.height, pitches, offsets
                )));
            }

            created_slots.push(RegisteredOverlaySlot {
                fb_id,
                width: desc.width,
                height: desc.height,
            });
        }

        self.overlay_slots = created_slots;
        self.overlay_gem_handles = created_handles;
        Ok(true)
    }

    pub fn begin_direct_overlay_flip(
        &mut self,
        slot_index: usize,
    ) -> Result<FlipSubmission, DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        if self.is_flip_pending() {
            return Err(DisplayError::FlipPending);
        }
        if !self.modeset_done {
            return Err(DisplayError::Drm(
                "direct overlay requires completed initial modeset".to_string(),
            ));
        }
        let Some(ref caps) = self.atomic_overlay else {
            return Err(DisplayError::Drm(
                "atomic overlay unsupported on active DRM card".to_string(),
            ));
        };
        let Some(slot) = self.overlay_slots.get(slot_index) else {
            return Err(DisplayError::InvalidInput(format!(
                "direct overlay slot_index={slot_index} out of bounds (pool={})",
                self.overlay_slots.len()
            )));
        };

        let t_submit = Instant::now();
        let fd = self.drm_file.as_raw_fd();
        let mut builder = AtomicCommitBuilder::new();
        builder.push_plane_enable(
            &caps.overlay,
            self.crtc_id,
            slot.fb_id,
            (slot.width, slot.height),
            (self.width, self.height),
            true,
        );

        self.flip_state.waiting.store(true, Ordering::Release);
        self.flip_state.vsync_us.store(0, Ordering::Release);
        self.pending_submit_instant = Some(t_submit);
        let user_data = (&*self.flip_state) as *const PageFlipState as usize as u64;

        match builder.commit(
            fd,
            DRM_MODE_ATOMIC_NONBLOCK | DRM_MODE_PAGE_FLIP_EVENT,
            user_data,
        ) {
            Ok(()) => {
                self.overlay_flip.on_overlay_flip_submitted();
                Ok(FlipSubmission::Pending)
            }
            Err(e) => {
                self.flip_state.waiting.store(false, Ordering::Release);
                self.pending_submit_instant = None;
                Err(DisplayError::Drm(format!(
                    "atomic DP-FG overlay flip(plane={}, fb={}) failed: {e}",
                    caps.overlay.plane_id, slot.fb_id
                )))
            }
        }
    }

    pub fn get_proc_address(&self, name: &str) -> *const c_void {
        with_c_symbol(name, |cname| unsafe {
            let p = (self.libs.egl.get_proc_address)(cname);
            if !p.is_null() {
                return p;
            }
            libc::dlsym(self.libs.gles2.handle, cname) as *const c_void
        })
    }

    pub fn make_current(&mut self) -> Result<(), DisplayError> {
        let ok = unsafe {
            (self.libs.egl.make_current)(
                self.egl_display,
                self.egl_surface,
                self.egl_surface,
                self.egl_context,
            )
        };
        if ok == EGL_FALSE {
            Err(DisplayError::Gl(format!(
                "eglMakeCurrent failed (eglError=0x{:x})",
                unsafe { (self.libs.egl.get_error)() }
            )))
        } else {
            Ok(())
        }
    }

    pub fn begin_flip(&mut self) -> Result<FlipSubmission, DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        if self.is_flip_pending() {
            return Err(DisplayError::FlipPending);
        }

        let t_submit = Instant::now();
        let ok = unsafe { (self.libs.egl.swap_buffers)(self.egl_display, self.egl_surface) };
        if ok == EGL_FALSE {
            return Err(DisplayError::Gl(format!(
                "eglSwapBuffers failed (eglError=0x{:x})",
                unsafe { (self.libs.egl.get_error)() }
            )));
        }

        let next_bo = unsafe { (self.libs.gbm.surface_lock_front_buffer)(self.gbm_surface) };
        if next_bo.is_null() {
            return Err(DisplayError::Gl(
                "gbm_surface_lock_front_buffer returned NULL".to_string(),
            ));
        }

        let fb_id = match self.get_or_create_fb(next_bo) {
            Ok(id) => id,
            Err(e) => {
                unsafe {
                    (self.libs.gbm.surface_release_buffer)(self.gbm_surface, next_bo);
                }
                return Err(e);
            }
        };

        let fd = self.drm_file.as_raw_fd();
        if !self.modeset_done {
            self.disable_direct_overlay_sync();
            let mut conn_id = self.connector_id;
            let rc = unsafe {
                (self.libs.drm.set_crtc)(
                    fd,
                    self.crtc_id,
                    fb_id,
                    0,
                    0,
                    &mut conn_id,
                    1,
                    &mut self.mode,
                )
            };
            if rc != 0 {
                unsafe {
                    (self.libs.gbm.surface_release_buffer)(self.gbm_surface, next_bo);
                }
                return Err(DisplayError::Drm(format!(
                    "initial drmModeSetCrtc(crtc={}, fb={}) failed: {}",
                    self.crtc_id,
                    fb_id,
                    io::Error::last_os_error()
                )));
            }
            if let Some(old_front) = self.flip_tracker.on_initial_modeset(next_bo) {
                unsafe {
                    (self.libs.gbm.surface_release_buffer)(self.gbm_surface, old_front);
                }
            }
            self.modeset_done = true;
            let telem = self.record_sync_completion(t_submit);
            return Ok(FlipSubmission::Completed(telem));
        }

        // Atomic 0-seam exit from DP-FG overlay back to GLES Primary: in ONE single atomic commit,
        // flip Primary to `fb_id` AND disable Overlay (`FB_ID=0, CRTC_ID=0`) -> zero blink/gap!
        if self.overlay_flip.is_overlay_active() {
            if let Some(ref caps) = self.atomic_overlay {
                let mut builder = AtomicCommitBuilder::new();
                builder.push_plane_enable(
                    &caps.primary,
                    self.crtc_id,
                    fb_id,
                    (self.width, self.height),
                    (self.width, self.height),
                    false,
                );
                builder.push_plane_disable(&caps.overlay);

                self.flip_state.waiting.store(true, Ordering::Release);
                self.flip_state.vsync_us.store(0, Ordering::Release);
                self.pending_submit_instant = Some(t_submit);
                let user_data = (&*self.flip_state) as *const PageFlipState as usize as u64;
                if builder
                    .commit(
                        fd,
                        DRM_MODE_ATOMIC_NONBLOCK | DRM_MODE_PAGE_FLIP_EVENT,
                        user_data,
                    )
                    .is_ok()
                {
                    self.flip_tracker.on_flip_submitted(next_bo);
                    self.overlay_flip.on_gles_exit_flip_submitted();
                    return Ok(FlipSubmission::Pending);
                }
                self.flip_state.waiting.store(false, Ordering::Release);
                self.pending_submit_instant = None;
            }
            // Fallback if atomic exit failed: synchronously disable DP-FG before SetCrtc/page_flip.
            self.disable_direct_overlay_sync();
        }

        self.flip_state.waiting.store(true, Ordering::Release);
        self.flip_state.vsync_us.store(0, Ordering::Release);
        self.pending_submit_instant = Some(t_submit);
        let state_ptr = (&*self.flip_state) as *const PageFlipState as *mut c_void;
        let flip_rc = unsafe {
            (self.libs.drm.page_flip)(fd, self.crtc_id, fb_id, DRM_MODE_PAGE_FLIP_EVENT, state_ptr)
        };

        if flip_rc == 0 {
            self.flip_tracker.on_flip_submitted(next_bo);
            self.overlay_flip.on_gles_flip_submitted();
            return Ok(FlipSubmission::Pending);
        }

        // CRTC lost mode (e.g., external preemption) — recover cleanly via SetCrtc.
        self.flip_state.waiting.store(false, Ordering::Release);
        self.pending_submit_instant = None;
        let mut conn_id = self.connector_id;
        let set_rc = unsafe {
            (self.libs.drm.set_crtc)(
                fd,
                self.crtc_id,
                fb_id,
                0,
                0,
                &mut conn_id,
                1,
                &mut self.mode,
            )
        };
        if set_rc == 0 {
            if let Some(old_front) = self.flip_tracker.on_set_crtc_recovery(next_bo) {
                unsafe {
                    (self.libs.gbm.surface_release_buffer)(self.gbm_surface, old_front);
                }
            }
            let telem = self.record_sync_completion(t_submit);
            Ok(FlipSubmission::Completed(telem))
        } else {
            unsafe {
                (self.libs.gbm.surface_release_buffer)(self.gbm_surface, next_bo);
            }
            Err(DisplayError::Drm(format!(
                "drmModePageFlip and fallback SetCrtc both failed (crtc={}, fb={}): {}",
                self.crtc_id,
                fb_id,
                io::Error::last_os_error()
            )))
        }
    }

    pub fn poll_flip(&mut self) -> Result<Option<SwapTelemetry>, DisplayError> {
        if !self.is_flip_pending() {
            return Ok(None);
        }
        let fd = self.drm_file.as_raw_fd();
        let mut evctx = DrmEventContext {
            version: DRM_EVENT_CONTEXT_VERSION,
            vblank_handler: None,
            page_flip_handler: Some(page_flip_handler),
        };
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };

        // Drain all already-ready DRM events non-blockingly (bounded so stray events never spin).
        for _ in 0..8 {
            if !self.is_flip_pending() {
                break;
            }
            pfd.revents = 0;
            let prc = unsafe { libc::poll(&mut pfd, 1, 0) };
            if prc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(DisplayError::Io(err));
            }
            if prc == 0 {
                break;
            }
            if (pfd.revents & libc::POLLIN) != 0 {
                let _ = unsafe { (self.libs.drm.handle_event)(fd, &mut evctx) };
            } else if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                return Err(DisplayError::Drm(
                    "DRM fd reported POLLERR/POLLHUP while polling VSync flip".to_string(),
                ));
            } else {
                break;
            }
        }

        if !self.is_flip_pending() {
            Ok(Some(self.finish_completed_flip()))
        } else {
            Ok(None)
        }
    }

    pub fn wait_flip(&mut self, timeout: Duration) -> Result<Option<SwapTelemetry>, DisplayError> {
        if !self.is_flip_pending() {
            return Ok(None);
        }
        let fd = self.drm_file.as_raw_fd();
        let mut evctx = DrmEventContext {
            version: DRM_EVENT_CONTEXT_VERSION,
            vblank_handler: None,
            page_flip_handler: Some(page_flip_handler),
        };
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let deadline = Instant::now().checked_add(timeout);

        while self.is_flip_pending() {
            let rem_ms = match deadline {
                Some(dl) => match dl.checked_duration_since(Instant::now()) {
                    Some(rem) if !rem.is_zero() => {
                        rem.as_millis().clamp(1, i32::MAX as u128) as c_int
                    }
                    _ => break,
                },
                None => i32::MAX,
            };
            pfd.revents = 0;
            let prc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
            if prc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(DisplayError::Io(err));
            }
            if prc == 0 {
                break;
            }
            if (pfd.revents & libc::POLLIN) != 0 {
                let _ = unsafe { (self.libs.drm.handle_event)(fd, &mut evctx) };
            } else if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                return Err(DisplayError::Drm(
                    "DRM fd reported POLLERR/POLLHUP while waiting for VSync flip".to_string(),
                ));
            } else {
                break;
            }
        }

        if !self.is_flip_pending() {
            Ok(Some(self.finish_completed_flip()))
        } else {
            Ok(None)
        }
    }

    pub fn swap_buffers(&mut self) -> Result<SwapTelemetry, DisplayError> {
        if self.is_flip_pending() {
            let _ = self.wait_flip(Duration::from_millis(100))?;
            if self.is_flip_pending() {
                return Err(DisplayError::FlipPending);
            }
        }

        match self.begin_flip()? {
            FlipSubmission::Completed(telem) => Ok(telem),
            FlipSubmission::Pending => {
                if let Some(telem) = self.wait_flip(Duration::from_millis(100))? {
                    Ok(telem)
                } else {
                    // Watchdog timeout: keep both BOs pinned safely so scanout is never corrupted.
                    let now = Instant::now();
                    let gpu_wait_us = self
                        .pending_submit_instant
                        .map(|t0| now.saturating_duration_since(t0).as_micros() as u64)
                        .unwrap_or(100_000);
                    let frame_delta_us = self
                        .last_swap_instant
                        .map(|prev| now.saturating_duration_since(prev).as_micros() as u64)
                        .unwrap_or(gpu_wait_us);
                    self.last_swap_instant = Some(now);
                    Ok(compute_swap_telemetry(frame_delta_us, gpu_wait_us))
                }
            }
        }
    }

    pub fn drop_master(&mut self) -> Result<(), DisplayError> {
        if !self.master_held {
            return Ok(());
        }
        // Synchronously disable any active DP-FG overlay and destroy cached overlay FBs/handles
        // strictly BEFORE relinquishing DRM master so Reverse failover is never obscured.
        self.clear_direct_overlay_pool();
        drm_ioctl_noarg(self.drm_file.as_raw_fd(), DRM_IOCTL_DROP_MASTER)
            .map_err(|e| DisplayError::Drm(format!("DRM_IOCTL_DROP_MASTER failed: {e}")))?;
        self.master_held = false;
        self.modeset_done = false;
        self.overlay_flip.reset();
        self.last_vsync_us = None;
        self.last_swap_instant = None;
        Ok(())
    }

    pub fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        if self.master_held {
            return Ok(());
        }
        drm_ioctl_noarg(self.drm_file.as_raw_fd(), DRM_IOCTL_SET_MASTER)
            .map_err(|e| DisplayError::Drm(format!("DRM_IOCTL_SET_MASTER failed: {e}")))?;
        self.master_held = true;
        self.modeset_done = false;
        self.overlay_flip.reset();
        self.last_vsync_us = None;
        self.last_swap_instant = None;
        Ok(())
    }

    fn finish_completed_flip(&mut self) -> SwapTelemetry {
        // Pure DP-FG overlay flips leave Primary's `front_bo` pinned underneath; only release
        // the superseded Primary BO when a GLES Primary (or atomic exit) flip completes!
        if self.overlay_flip.on_flip_completed() {
            if let Some(old_front) = self.flip_tracker.on_flip_completed() {
                unsafe {
                    (self.libs.gbm.surface_release_buffer)(self.gbm_surface, old_front);
                }
            }
        }
        let now = Instant::now();
        let gpu_wait_us = self
            .pending_submit_instant
            .take()
            .map(|t0| now.saturating_duration_since(t0).as_micros() as u64)
            .unwrap_or(0);
        let ts = self.flip_state.vsync_us.load(Ordering::Acquire);
        let kernel_vsync_us = (ts != 0).then_some(ts);

        let frame_delta_us = match (kernel_vsync_us, self.last_vsync_us) {
            (Some(cur), Some(prev)) if cur >= prev => cur - prev,
            _ => self
                .last_swap_instant
                .map(|prev| now.saturating_duration_since(prev).as_micros() as u64)
                .unwrap_or(0),
        };
        if let Some(vsync) = kernel_vsync_us {
            self.last_vsync_us = Some(vsync);
        }
        self.last_swap_instant = Some(now);
        compute_swap_telemetry(frame_delta_us, gpu_wait_us)
    }

    fn record_sync_completion(&mut self, submit_t0: Instant) -> SwapTelemetry {
        let now = Instant::now();
        let gpu_wait_us = now.saturating_duration_since(submit_t0).as_micros() as u64;
        let frame_delta_us = self
            .last_swap_instant
            .map(|prev| now.saturating_duration_since(prev).as_micros() as u64)
            .unwrap_or(0);
        self.last_swap_instant = Some(now);
        compute_swap_telemetry(frame_delta_us, gpu_wait_us)
    }
}

impl Drop for DrmEglDisplay {
    fn drop(&mut self) {
        if self.is_flip_pending() {
            let _ = self.wait_flip(Duration::from_millis(250));
        }
        // Disable DP-FG overlay and destroy cached overlay FBs + deduplicated GEM handles
        // strictly BEFORE restoring saved CRTC or dropping GBM/DRM master.
        self.clear_direct_overlay_pool();
        let fd = self.drm_file.as_raw_fd();

        unsafe {
            if !self.saved_crtc.is_null() {
                if self.master_held
                    && (*self.saved_crtc).mode_valid != 0
                    && (*self.saved_crtc).buffer_id != 0
                {
                    let mut conn_id = self.connector_id;
                    let _ = (self.libs.drm.set_crtc)(
                        fd,
                        (*self.saved_crtc).crtc_id,
                        (*self.saved_crtc).buffer_id,
                        (*self.saved_crtc).x,
                        (*self.saved_crtc).y,
                        &mut conn_id,
                        1,
                        &mut (*self.saved_crtc).mode,
                    );
                }
                (self.libs.drm.free_crtc)(self.saved_crtc);
                self.saved_crtc = ptr::null_mut();
            }

            let (front_bo, pending_bo) = self.flip_tracker.take_all();
            if let Some(bo) = front_bo {
                (self.libs.gbm.surface_release_buffer)(self.gbm_surface, bo);
            }
            if let Some(bo) = pending_bo {
                (self.libs.gbm.surface_release_buffer)(self.gbm_surface, bo);
            }

            let _ = (self.libs.egl.make_current)(
                self.egl_display,
                EGL_NO_SURFACE,
                EGL_NO_SURFACE,
                EGL_NO_CONTEXT,
            );
            let _ = (self.libs.egl.destroy_surface)(self.egl_display, self.egl_surface);
            let _ = (self.libs.egl.destroy_context)(self.egl_display, self.egl_context);
            // Destroy GBM surface BEFORE eglTerminate/gbm_device_destroy/drm_file close so
            // per-BO `drm_fb_destroy_callback` invokes `drmModeRmFB` on a live DRM fd.
            (self.libs.gbm.surface_destroy)(self.gbm_surface);
            let _ = (self.libs.egl.terminate)(self.egl_display);
            (self.libs.gbm.device_destroy)(self.gbm_device);
        }

        if self.master_held {
            let _ = drm_ioctl_noarg(fd, DRM_IOCTL_DROP_MASTER);
        }

        // If a wedged kernel still holds a pending flip pointer after 250 ms drain, intentionally
        // leak the 16-byte PageFlipState rather than risk kernel callback UAF.
        if self.flip_state.waiting.load(Ordering::Acquire) {
            let leaked =
                core::mem::replace(&mut self.flip_state, Box::new(PageFlipState::default()));
            let _ = Box::into_raw(leaked);
        }
    }
}
