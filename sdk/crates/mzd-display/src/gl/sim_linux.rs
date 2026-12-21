// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux surfaceless EGL (strictly **ZERO X11 / XWayland!**) offscreen `800×480` backend
//! presenting into `mzd-vm` `$MZD_SIM_DISPLAY_SHM`.
//!
//! Uses `EGL_PLATFORM_SURFACELESS_MESA` (falling back to `EGL_PLATFORM_DEVICE_EXT`) via runtime
//! `dlopen("libEGL.so.1")` + `dlopen("libGLESv2.so.2")`. Never opens an X11 display even if
//! `$DISPLAY` is present in the environment. Zero build-time Mesa link deps and zero hot-loop
//! heap allocations.

use super::{cstr_to_string, flip_rgba_rows_in_place, with_c_symbol, GlConfig};
use crate::drm_common::{
    compute_swap_telemetry, SwapTelemetry, DEFAULT_HEIGHT, DEFAULT_WIDTH, PIXEL_COUNT,
};
use crate::error::DisplayError;
use core::ffi::{c_char, c_int, c_uint, c_void, CStr};
use mzd_protocol::DisplayShmGuest;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

const EGL_FALSE: u32 = 0;
const EGL_NONE: i32 = 0x3038;
const EGL_EXTENSIONS: i32 = 0x3055;
const EGL_PLATFORM_SURFACELESS_MESA: u32 = 0x31DD;
const EGL_PLATFORM_DEVICE_EXT: u32 = 0x313F;
const EGL_OPENGL_ES_API: u32 = 0x30A0;
const EGL_OPENGL_ES2_BIT: i32 = 0x0004;
const EGL_PBUFFER_BIT: i32 = 0x0001;
const EGL_SURFACE_TYPE: i32 = 0x3033;
const EGL_RENDERABLE_TYPE: i32 = 0x3040;
const EGL_RED_SIZE: i32 = 0x3024;
const EGL_GREEN_SIZE: i32 = 0x3023;
const EGL_BLUE_SIZE: i32 = 0x3022;
const EGL_ALPHA_SIZE: i32 = 0x3021;
const EGL_DEPTH_SIZE: i32 = 0x3025;
const EGL_STENCIL_SIZE: i32 = 0x3026;
const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_CONTEXT_CLIENT_VERSION: i32 = 0x3098;

const GL_VENDOR: c_uint = 0x1F00;
const GL_RENDERER: c_uint = 0x1F01;
const GL_VERSION: c_uint = 0x1F02;
const GL_TEXTURE_2D: c_uint = 0x0DE1;
const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
const GL_TEXTURE_WRAP_S: c_uint = 0x2802;
const GL_TEXTURE_WRAP_T: c_uint = 0x2803;
const GL_LINEAR: c_int = 0x2601;
const GL_CLAMP_TO_EDGE: c_int = 0x812F;
const GL_RGBA: c_uint = 0x1908;
const GL_UNSIGNED_BYTE: c_uint = 0x1401;
const GL_PACK_ALIGNMENT: c_uint = 0x0D05;
const GL_FRAMEBUFFER: c_uint = 0x8D40;
const GL_RENDERBUFFER: c_uint = 0x8D41;
const GL_COLOR_ATTACHMENT0: c_uint = 0x8CE0;
const GL_DEPTH_ATTACHMENT: c_uint = 0x8D00;
const GL_STENCIL_ATTACHMENT: c_uint = 0x8D20;
const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8CD5;
const GL_DEPTH_COMPONENT16: c_uint = 0x81A5;
const GL_DEPTH_COMPONENT24_OES: c_uint = 0x81A6;
const GL_STENCIL_INDEX8: c_uint = 0x8D48;
const GL_DEPTH24_STENCIL8_OES: c_uint = 0x88F0;

type EglDisplay = *mut c_void;
type EglConfig = *mut c_void;
type EglContext = *mut c_void;
type EglSurface = *mut c_void;
type EglDeviceExt = *mut c_void;

const EGL_NO_DISPLAY: EglDisplay = ptr::null_mut();
const EGL_NO_CONTEXT: EglContext = ptr::null_mut();
const EGL_NO_SURFACE: EglSurface = ptr::null_mut();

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

type EglQueryDevicesExtFn = unsafe extern "C" fn(
    max_devices: i32,
    devices: *mut EglDeviceExt,
    num_devices: *mut i32,
) -> u32;

struct SimEglLibs {
    egl_get_platform_display: Option<EglGetPlatformDisplayFn>,
    egl_initialize: unsafe extern "C" fn(EglDisplay, *mut i32, *mut i32) -> u32,
    egl_terminate: unsafe extern "C" fn(EglDisplay) -> u32,
    egl_bind_api: unsafe extern "C" fn(u32) -> u32,
    egl_choose_config:
        unsafe extern "C" fn(EglDisplay, *const i32, *mut EglConfig, i32, *mut i32) -> u32,
    egl_create_context:
        unsafe extern "C" fn(EglDisplay, EglConfig, EglContext, *const i32) -> EglContext,
    egl_destroy_context: unsafe extern "C" fn(EglDisplay, EglContext) -> u32,
    egl_create_pbuffer_surface:
        unsafe extern "C" fn(EglDisplay, EglConfig, *const i32) -> EglSurface,
    egl_destroy_surface: unsafe extern "C" fn(EglDisplay, EglSurface) -> u32,
    egl_make_current: unsafe extern "C" fn(EglDisplay, EglSurface, EglSurface, EglContext) -> u32,
    egl_query_string: unsafe extern "C" fn(EglDisplay, i32) -> *const c_char,
    egl_get_proc_address: unsafe extern "C" fn(*const c_char) -> *const c_void,
    egl_get_error: unsafe extern "C" fn() -> i32,

    gles2_handle: *mut c_void,
    gl_get_string: unsafe extern "C" fn(c_uint) -> *const u8,
    gl_get_error: unsafe extern "C" fn() -> c_uint,
    gl_get_integerv: unsafe extern "C" fn(c_uint, *mut c_int),
    gl_pixel_storei: unsafe extern "C" fn(c_uint, c_int),
    gl_read_pixels: unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_uint, c_uint, *mut c_void),
    gl_finish: unsafe extern "C" fn(),
    gl_viewport: unsafe extern "C" fn(c_int, c_int, c_int, c_int),
    gl_gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
    gl_bind_texture: unsafe extern "C" fn(c_uint, c_uint),
    gl_tex_parameteri: unsafe extern "C" fn(c_uint, c_uint, c_int),
    gl_tex_image_2d: unsafe extern "C" fn(
        c_uint,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_uint,
        c_uint,
        *const c_void,
    ),
    gl_delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
    gl_gen_framebuffers: unsafe extern "C" fn(c_int, *mut c_uint),
    gl_bind_framebuffer: unsafe extern "C" fn(c_uint, c_uint),
    gl_framebuffer_texture_2d: unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint, c_int),
    gl_check_framebuffer_status: unsafe extern "C" fn(c_uint) -> c_uint,
    gl_delete_framebuffers: unsafe extern "C" fn(c_int, *const c_uint),
    gl_gen_renderbuffers: unsafe extern "C" fn(c_int, *mut c_uint),
    gl_bind_renderbuffer: unsafe extern "C" fn(c_uint, c_uint),
    gl_renderbuffer_storage: unsafe extern "C" fn(c_uint, c_uint, c_int, c_int),
    gl_framebuffer_renderbuffer: unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint),
    gl_delete_renderbuffers: unsafe extern "C" fn(c_int, *const c_uint),
}

// SAFETY: Resolved dynamic symbols and `dlopen` handles are immutable process-wide entries
// kept alive for the lifetime of the process via `OnceLock`.
unsafe impl Send for SimEglLibs {}
unsafe impl Sync for SimEglLibs {}

static SIM_EGL_LIBS: OnceLock<Result<SimEglLibs, String>> = OnceLock::new();

struct EglDisplayRef {
    count: usize,
    major: i32,
    minor: i32,
}

/// Process-wide reference counts for shared `EGLDisplay` handles.
///
/// Per EGL 1.5 §3.2, `eglGetPlatformDisplay(EGL_PLATFORM_SURFACELESS_MESA, NULL, NULL)` returns
/// the same process-global `EGLDisplay` across all threads, and `eglTerminate()` immediately
/// invalidates it (`EGL_NOT_INITIALIZED = 0x3001`) for every thread in the process — even if
/// other `SimLinuxGl` instances still hold active contexts on that display. Reference-counting
/// under this mutex guarantees `eglInitialize()` / `eglTerminate()` are balanced and serialized.
static EGL_DISPLAY_REFS: OnceLock<Mutex<BTreeMap<usize, EglDisplayRef>>> = OnceLock::new();

fn egl_display_refs() -> &'static Mutex<BTreeMap<usize, EglDisplayRef>> {
    EGL_DISPLAY_REFS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

unsafe fn acquire_egl_display(
    libs: &'static SimEglLibs,
    egl_display: EglDisplay,
) -> Result<(i32, i32), DisplayError> {
    let mut guard = egl_display_refs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = egl_display as usize;
    if let Some(entry) = guard.get_mut(&key) {
        entry.count += 1;
        return Ok((entry.major, entry.minor));
    }
    let mut major: i32 = 0;
    let mut minor: i32 = 0;
    if (libs.egl_initialize)(egl_display, &mut major, &mut minor) == EGL_FALSE {
        return Err(DisplayError::Gl(format!(
            "eglInitialize(surfaceless) failed (eglError=0x{:x})",
            (libs.egl_get_error)()
        )));
    }
    guard.insert(
        key,
        EglDisplayRef {
            count: 1,
            major,
            minor,
        },
    );
    Ok((major, minor))
}

unsafe fn release_egl_display(libs: &'static SimEglLibs, egl_display: EglDisplay) {
    let mut guard = egl_display_refs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = egl_display as usize;
    let should_terminate = match guard.get_mut(&key) {
        Some(entry) if entry.count > 1 => {
            entry.count -= 1;
            false
        }
        Some(_) => {
            guard.remove(&key);
            true
        }
        None => false,
    };
    if should_terminate {
        // Hold the mutex across `eglTerminate` so a concurrent `acquire_egl_display` on another
        // thread cannot interleave `eglInitialize` while teardown is in flight.
        let _ = (libs.egl_terminate)(egl_display);
    }
}

/// RAII rollback guard for `SimLinuxGl::open()` error paths so failed initialization releases
/// only this instance's refcount instead of terminating a display shared by sibling threads.
struct EglDisplayGuard {
    libs: &'static SimEglLibs,
    egl_display: EglDisplay,
    armed: bool,
}

impl EglDisplayGuard {
    fn new(libs: &'static SimEglLibs, egl_display: EglDisplay) -> Self {
        Self {
            libs,
            egl_display,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for EglDisplayGuard {
    fn drop(&mut self) {
        if self.armed {
            unsafe { release_egl_display(self.libs, self.egl_display) };
        }
    }
}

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
        let handle = unsafe { libc::dlopen(cname.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if !handle.is_null() {
            return Ok(handle);
        }
        errors.push(format!("{name}: {}", last_dlerror()));
    }
    Err(format!("dlopen failed ({})", errors.join("; ")))
}

/// Promote a shared library into the process global symbol table (`RTLD_GLOBAL`) on a best-effort
/// basis. Used for `libm.so.6` so Mesa `llvmpipe` LLVM ORCJIT shaders invoking GLSL
/// transcendentals (`sin`/`cos`/`pow`/...) can resolve `sinf` etc. via `dlsym(RTLD_DEFAULT, ...)`
/// even in Rust binaries whose linker dropped `DT_NEEDED: libm.so.6` via `--as-needed` while
/// GLVND loads `libEGL_mesa.so.0` with `RTLD_LOCAL`.
fn dlopen_global_best_effort(candidates: &[&str]) {
    for &name in candidates {
        if let Ok(cname) = CString::new(name) {
            let handle =
                unsafe { libc::dlopen(cname.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
            if !handle.is_null() {
                return;
            }
        }
    }
    // Clear any leftover dlerror from best-effort probe.
    unsafe {
        let _ = libc::dlerror();
    }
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

fn load_sim_egl_libs() -> Result<&'static SimEglLibs, DisplayError> {
    let res = SIM_EGL_LIBS.get_or_init(|| unsafe {
        let egl_h = dlopen_any(&["libEGL.so.1", "libEGL.so"])?;
        let gles2_h = dlopen_any(&["libGLESv2.so.2", "libGLESv2.so"])?;
        dlopen_global_best_effort(&["libm.so.6", "libm.so"]);

        Ok(SimEglLibs {
            egl_get_platform_display: dlsym_opt(egl_h, "eglGetPlatformDisplay"),
            egl_initialize: dlsym_req(egl_h, "eglInitialize")?,
            egl_terminate: dlsym_req(egl_h, "eglTerminate")?,
            egl_bind_api: dlsym_req(egl_h, "eglBindAPI")?,
            egl_choose_config: dlsym_req(egl_h, "eglChooseConfig")?,
            egl_create_context: dlsym_req(egl_h, "eglCreateContext")?,
            egl_destroy_context: dlsym_req(egl_h, "eglDestroyContext")?,
            egl_create_pbuffer_surface: dlsym_req(egl_h, "eglCreatePbufferSurface")?,
            egl_destroy_surface: dlsym_req(egl_h, "eglDestroySurface")?,
            egl_make_current: dlsym_req(egl_h, "eglMakeCurrent")?,
            egl_query_string: dlsym_req(egl_h, "eglQueryString")?,
            egl_get_proc_address: dlsym_req(egl_h, "eglGetProcAddress")?,
            egl_get_error: dlsym_req(egl_h, "eglGetError")?,

            gles2_handle: gles2_h,
            gl_get_string: dlsym_req(gles2_h, "glGetString")?,
            gl_get_error: dlsym_req(gles2_h, "glGetError")?,
            gl_get_integerv: dlsym_req(gles2_h, "glGetIntegerv")?,
            gl_pixel_storei: dlsym_req(gles2_h, "glPixelStorei")?,
            gl_read_pixels: dlsym_req(gles2_h, "glReadPixels")?,
            gl_finish: dlsym_req(gles2_h, "glFinish")?,
            gl_viewport: dlsym_req(gles2_h, "glViewport")?,
            gl_gen_textures: dlsym_req(gles2_h, "glGenTextures")?,
            gl_bind_texture: dlsym_req(gles2_h, "glBindTexture")?,
            gl_tex_parameteri: dlsym_req(gles2_h, "glTexParameteri")?,
            gl_tex_image_2d: dlsym_req(gles2_h, "glTexImage2D")?,
            gl_delete_textures: dlsym_req(gles2_h, "glDeleteTextures")?,
            gl_gen_framebuffers: dlsym_req(gles2_h, "glGenFramebuffers")?,
            gl_bind_framebuffer: dlsym_req(gles2_h, "glBindFramebuffer")?,
            gl_framebuffer_texture_2d: dlsym_req(gles2_h, "glFramebufferTexture2D")?,
            gl_check_framebuffer_status: dlsym_req(gles2_h, "glCheckFramebufferStatus")?,
            gl_delete_framebuffers: dlsym_req(gles2_h, "glDeleteFramebuffers")?,
            gl_gen_renderbuffers: dlsym_req(gles2_h, "glGenRenderbuffers")?,
            gl_bind_renderbuffer: dlsym_req(gles2_h, "glBindRenderbuffer")?,
            gl_renderbuffer_storage: dlsym_req(gles2_h, "glRenderbufferStorage")?,
            gl_framebuffer_renderbuffer: dlsym_req(gles2_h, "glFramebufferRenderbuffer")?,
            gl_delete_renderbuffers: dlsym_req(gles2_h, "glDeleteRenderbuffers")?,
        })
    });

    res.as_ref()
        .map_err(|e| DisplayError::LibraryLoad(e.clone()))
}

pub struct SimLinuxGl {
    libs: &'static SimEglLibs,
    egl_display: EglDisplay,
    egl_context: EglContext,
    egl_surface: EglSurface,
    default_fbo: c_uint,
    color_tex: c_uint,
    depth_rbo: c_uint,
    stencil_rbo: c_uint,
    shm_guest: DisplayShmGuest,
    shm_path: PathBuf,
    readback_buf: Vec<u8>,
    renderer_info: String,
    last_swap_instant: Option<Instant>,
    master_held: bool,
}

// SAFETY: `SimLinuxGl` owns its private surfaceless EGL display/context/surface and
// `DisplayShmGuest`, pinned to the single UI compositor thread.
unsafe impl Send for SimLinuxGl {}

impl SimLinuxGl {
    pub fn open(shm_path: &Path, config: GlConfig) -> Result<Self, DisplayError> {
        let shm_guest = DisplayShmGuest::open(shm_path)?;
        let libs = load_sim_egl_libs()?;

        unsafe {
            let egl_display = Self::open_surfaceless_display(libs)?;
            let (major, minor) = acquire_egl_display(libs, egl_display)?;
            let mut display_guard = EglDisplayGuard::new(libs, egl_display);

            if (libs.egl_bind_api)(EGL_OPENGL_ES_API) == EGL_FALSE {
                return Err(DisplayError::Gl(format!(
                    "eglBindAPI(EGL_OPENGL_ES_API) failed (eglError=0x{:x})",
                    (libs.egl_get_error)()
                )));
            }

            // Path A (preferred): 800x480 EGL Pbuffer surface (default_framebuffer == 0!).
            // Path B (fallback): EGL_KHR_surfaceless_context (EGL_NO_SURFACE) + 800x480 FBO.
            let (egl_context, egl_surface, default_fbo, color_tex, depth_rbo, stencil_rbo) =
                match Self::try_pbuffer_context(libs, egl_display, config) {
                    Ok((ctx, surf)) => (ctx, surf, 0, 0, 0, 0),
                    Err(pbuf_err) => Self::try_surfaceless_fbo_context(libs, egl_display, config)
                        .map_err(|fbo_err| {
                        DisplayError::Gl(format!(
                            "surfaceless EGL init failed (pbuffer: {pbuf_err}; fbo: {fbo_err})"
                        ))
                    })?,
                };

            (libs.gl_viewport)(0, 0, DEFAULT_WIDTH as c_int, DEFAULT_HEIGHT as c_int);

            let renderer_info = format!(
                "EGL {major}.{minor} (surfaceless) | {} | {} | {}",
                cstr_to_string((libs.gl_get_string)(GL_VENDOR)),
                cstr_to_string((libs.gl_get_string)(GL_RENDERER)),
                cstr_to_string((libs.gl_get_string)(GL_VERSION)),
            );

            display_guard.disarm();

            Ok(Self {
                libs,
                egl_display,
                egl_context,
                egl_surface,
                default_fbo,
                color_tex,
                depth_rbo,
                stencil_rbo,
                shm_guest,
                shm_path: shm_path.to_path_buf(),
                readback_buf: vec![0u8; PIXEL_COUNT * 4],
                renderer_info,
                last_swap_instant: None,
                master_held: true,
            })
        }
    }

    unsafe fn get_platform_display(
        libs: &SimEglLibs,
        platform: u32,
        native_display: *mut c_void,
    ) -> EglDisplay {
        if let Some(get_plat) = libs.egl_get_platform_display {
            get_plat(platform, native_display, ptr::null())
        } else {
            let ext_ptr = (libs.egl_get_proc_address)(
                b"eglGetPlatformDisplayEXT\0".as_ptr() as *const c_char
            );
            if !ext_ptr.is_null() {
                let get_plat_ext: EglGetPlatformDisplayExtFn = core::mem::transmute(ext_ptr);
                get_plat_ext(platform, native_display, ptr::null())
            } else {
                EGL_NO_DISPLAY
            }
        }
    }

    /// Open a strictly X11-free offscreen EGL display (`EGL_PLATFORM_SURFACELESS_MESA`, falling
    /// back to `EGL_PLATFORM_DEVICE_EXT`). Never invokes X11 even if `$DISPLAY` is set.
    unsafe fn open_surfaceless_display(libs: &SimEglLibs) -> Result<EglDisplay, DisplayError> {
        let client_exts_ptr = (libs.egl_query_string)(EGL_NO_DISPLAY, EGL_EXTENSIONS);
        let client_exts = if client_exts_ptr.is_null() {
            String::new()
        } else {
            CStr::from_ptr(client_exts_ptr)
                .to_string_lossy()
                .into_owned()
        };

        if client_exts
            .split_whitespace()
            .any(|e| e == "EGL_MESA_platform_surfaceless")
        {
            let dpy =
                Self::get_platform_display(libs, EGL_PLATFORM_SURFACELESS_MESA, ptr::null_mut());
            if dpy != EGL_NO_DISPLAY {
                return Ok(dpy);
            }
        }

        if client_exts
            .split_whitespace()
            .any(|e| e == "EGL_EXT_platform_device")
        {
            let qptr =
                (libs.egl_get_proc_address)(b"eglQueryDevicesEXT\0".as_ptr() as *const c_char);
            if !qptr.is_null() {
                let query_devices: EglQueryDevicesExtFn = core::mem::transmute(qptr);
                let mut devices: [EglDeviceExt; 8] = [ptr::null_mut(); 8];
                let mut num: i32 = 0;
                if query_devices(devices.len() as i32, devices.as_mut_ptr(), &mut num) != EGL_FALSE
                    && num > 0
                {
                    let dev_count = (num as usize).min(devices.len());
                    for &dev in &devices[..dev_count] {
                        let dpy = Self::get_platform_display(libs, EGL_PLATFORM_DEVICE_EXT, dev);
                        if dpy != EGL_NO_DISPLAY {
                            return Ok(dpy);
                        }
                    }
                }
            }
        }

        Err(DisplayError::Gl(format!(
            "no X11-free surfaceless/device EGL platform available (client extensions: {client_exts})"
        )))
    }

    unsafe fn try_pbuffer_context(
        libs: &SimEglLibs,
        egl_display: EglDisplay,
        config: GlConfig,
    ) -> Result<(EglContext, EglSurface), String> {
        let cfg_attribs: [i32; 17] = [
            EGL_SURFACE_TYPE,
            EGL_PBUFFER_BIT,
            EGL_RENDERABLE_TYPE,
            EGL_OPENGL_ES2_BIT,
            EGL_RED_SIZE,
            8,
            EGL_GREEN_SIZE,
            8,
            EGL_BLUE_SIZE,
            8,
            EGL_ALPHA_SIZE,
            8,
            EGL_DEPTH_SIZE,
            i32::from(config.depth_bits),
            EGL_STENCIL_SIZE,
            i32::from(config.stencil_bits),
            EGL_NONE,
        ];
        let mut cfg: EglConfig = ptr::null_mut();
        let mut num: i32 = 0;
        if (libs.egl_choose_config)(egl_display, cfg_attribs.as_ptr(), &mut cfg, 1, &mut num)
            == EGL_FALSE
            || num <= 0
            || cfg.is_null()
        {
            return Err(format!(
                "eglChooseConfig(PBUFFER) returned 0 configs (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
        }

        let pbuf_attribs: [i32; 5] = [
            EGL_WIDTH,
            DEFAULT_WIDTH as i32,
            EGL_HEIGHT,
            DEFAULT_HEIGHT as i32,
            EGL_NONE,
        ];
        let surf = (libs.egl_create_pbuffer_surface)(egl_display, cfg, pbuf_attribs.as_ptr());
        if surf == EGL_NO_SURFACE {
            return Err(format!(
                "eglCreatePbufferSurface(800x480) failed (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
        }

        let ctx_attribs: [i32; 3] = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
        let ctx = (libs.egl_create_context)(egl_display, cfg, EGL_NO_CONTEXT, ctx_attribs.as_ptr());
        if ctx == EGL_NO_CONTEXT {
            let _ = (libs.egl_destroy_surface)(egl_display, surf);
            return Err(format!(
                "eglCreateContext(GLES2) failed (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
        }

        if (libs.egl_make_current)(egl_display, surf, surf, ctx) == EGL_FALSE {
            let _ = (libs.egl_destroy_context)(egl_display, ctx);
            let _ = (libs.egl_destroy_surface)(egl_display, surf);
            return Err(format!(
                "eglMakeCurrent(pbuffer) failed (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
        }
        Ok((ctx, surf))
    }

    #[allow(clippy::type_complexity)]
    unsafe fn try_surfaceless_fbo_context(
        libs: &SimEglLibs,
        egl_display: EglDisplay,
        config: GlConfig,
    ) -> Result<(EglContext, EglSurface, c_uint, c_uint, c_uint, c_uint), String> {
        let cfg_attribs: [i32; 11] = [
            EGL_RENDERABLE_TYPE,
            EGL_OPENGL_ES2_BIT,
            EGL_RED_SIZE,
            8,
            EGL_GREEN_SIZE,
            8,
            EGL_BLUE_SIZE,
            8,
            EGL_ALPHA_SIZE,
            8,
            EGL_NONE,
        ];
        let mut cfg: EglConfig = ptr::null_mut();
        let mut num: i32 = 0;
        if (libs.egl_choose_config)(egl_display, cfg_attribs.as_ptr(), &mut cfg, 1, &mut num)
            == EGL_FALSE
            || num <= 0
            || cfg.is_null()
        {
            return Err(format!(
                "eglChooseConfig(surfaceless) returned 0 configs (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
        }

        let ctx_attribs: [i32; 3] = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
        let ctx = (libs.egl_create_context)(egl_display, cfg, EGL_NO_CONTEXT, ctx_attribs.as_ptr());
        if ctx == EGL_NO_CONTEXT {
            return Err(format!(
                "eglCreateContext(GLES2 surfaceless) failed (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
        }

        if (libs.egl_make_current)(egl_display, EGL_NO_SURFACE, EGL_NO_SURFACE, ctx) == EGL_FALSE {
            let _ = (libs.egl_destroy_context)(egl_display, ctx);
            return Err(format!(
                "eglMakeCurrent(EGL_NO_SURFACE) failed (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
        }

        let mut color_tex: c_uint = 0;
        let mut fbo: c_uint = 0;
        let mut depth_rbo: c_uint = 0;
        let mut stencil_rbo: c_uint = 0;

        (libs.gl_gen_textures)(1, &mut color_tex);
        (libs.gl_bind_texture)(GL_TEXTURE_2D, color_tex);
        (libs.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
        (libs.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
        (libs.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        (libs.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
        (libs.gl_tex_image_2d)(
            GL_TEXTURE_2D,
            0,
            GL_RGBA as c_int,
            DEFAULT_WIDTH as c_int,
            DEFAULT_HEIGHT as c_int,
            0,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            ptr::null(),
        );
        (libs.gl_bind_texture)(GL_TEXTURE_2D, 0);

        (libs.gl_gen_framebuffers)(1, &mut fbo);
        (libs.gl_bind_framebuffer)(GL_FRAMEBUFFER, fbo);
        (libs.gl_framebuffer_texture_2d)(
            GL_FRAMEBUFFER,
            GL_COLOR_ATTACHMENT0,
            GL_TEXTURE_2D,
            color_tex,
            0,
        );

        let attach_rbo = |fmt: c_uint, attachment: c_uint| -> c_uint {
            let mut rbo: c_uint = 0;
            (libs.gl_gen_renderbuffers)(1, &mut rbo);
            (libs.gl_bind_renderbuffer)(GL_RENDERBUFFER, rbo);
            (libs.gl_renderbuffer_storage)(
                GL_RENDERBUFFER,
                fmt,
                DEFAULT_WIDTH as c_int,
                DEFAULT_HEIGHT as c_int,
            );
            (libs.gl_framebuffer_renderbuffer)(GL_FRAMEBUFFER, attachment, GL_RENDERBUFFER, rbo);
            rbo
        };

        if config.depth_bits > 0 && config.stencil_bits > 0 {
            depth_rbo = attach_rbo(GL_DEPTH24_STENCIL8_OES, GL_DEPTH_ATTACHMENT);
            (libs.gl_framebuffer_renderbuffer)(
                GL_FRAMEBUFFER,
                GL_STENCIL_ATTACHMENT,
                GL_RENDERBUFFER,
                depth_rbo,
            );
            if (libs.gl_check_framebuffer_status)(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE {
                (libs.gl_framebuffer_renderbuffer)(
                    GL_FRAMEBUFFER,
                    GL_DEPTH_ATTACHMENT,
                    GL_RENDERBUFFER,
                    0,
                );
                (libs.gl_framebuffer_renderbuffer)(
                    GL_FRAMEBUFFER,
                    GL_STENCIL_ATTACHMENT,
                    GL_RENDERBUFFER,
                    0,
                );
                (libs.gl_delete_renderbuffers)(1, &depth_rbo);
                let _ = (libs.gl_get_error)();
                depth_rbo = attach_rbo(GL_DEPTH_COMPONENT16, GL_DEPTH_ATTACHMENT);
                stencil_rbo = attach_rbo(GL_STENCIL_INDEX8, GL_STENCIL_ATTACHMENT);
            }
        } else if config.depth_bits > 0 {
            let fmt = if config.depth_bits <= 16 {
                GL_DEPTH_COMPONENT16
            } else {
                GL_DEPTH_COMPONENT24_OES
            };
            depth_rbo = attach_rbo(fmt, GL_DEPTH_ATTACHMENT);
            if fmt != GL_DEPTH_COMPONENT16
                && (libs.gl_check_framebuffer_status)(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE
            {
                (libs.gl_framebuffer_renderbuffer)(
                    GL_FRAMEBUFFER,
                    GL_DEPTH_ATTACHMENT,
                    GL_RENDERBUFFER,
                    0,
                );
                (libs.gl_delete_renderbuffers)(1, &depth_rbo);
                let _ = (libs.gl_get_error)();
                depth_rbo = attach_rbo(GL_DEPTH_COMPONENT16, GL_DEPTH_ATTACHMENT);
            }
        } else if config.stencil_bits > 0 {
            stencil_rbo = attach_rbo(GL_STENCIL_INDEX8, GL_STENCIL_ATTACHMENT);
        }
        (libs.gl_bind_renderbuffer)(GL_RENDERBUFFER, 0);
        let _ = (libs.gl_get_error)();

        let status = (libs.gl_check_framebuffer_status)(GL_FRAMEBUFFER);
        if status != GL_FRAMEBUFFER_COMPLETE {
            if stencil_rbo != 0 {
                (libs.gl_delete_renderbuffers)(1, &stencil_rbo);
            }
            if depth_rbo != 0 {
                (libs.gl_delete_renderbuffers)(1, &depth_rbo);
            }
            (libs.gl_delete_framebuffers)(1, &fbo);
            (libs.gl_delete_textures)(1, &color_tex);
            let _ = (libs.egl_make_current)(
                egl_display,
                EGL_NO_SURFACE,
                EGL_NO_SURFACE,
                EGL_NO_CONTEXT,
            );
            let _ = (libs.egl_destroy_context)(egl_display, ctx);
            return Err(format!(
                "surfaceless 800x480 FBO incomplete (status=0x{status:x})"
            ));
        }

        Ok((ctx, EGL_NO_SURFACE, fbo, color_tex, depth_rbo, stencil_rbo))
    }

    #[inline]
    pub fn device_path(&self) -> &Path {
        &self.shm_path
    }

    #[inline]
    pub fn renderer_info(&self) -> &str {
        &self.renderer_info
    }

    #[inline]
    pub fn default_framebuffer(&self) -> u32 {
        self.default_fbo
    }

    #[inline]
    pub fn egl_display(&self) -> *mut c_void {
        self.egl_display
    }

    #[inline]
    pub fn is_master(&self) -> bool {
        self.master_held
    }

    pub fn get_proc_address(&self, name: &str) -> *const c_void {
        with_c_symbol(name, |cname| unsafe {
            let p = (self.libs.egl_get_proc_address)(cname);
            if !p.is_null() {
                return p;
            }
            libc::dlsym(self.libs.gles2_handle, cname) as *const c_void
        })
    }

    pub fn make_current(&mut self) -> Result<(), DisplayError> {
        let ok = unsafe {
            (self.libs.egl_make_current)(
                self.egl_display,
                self.egl_surface,
                self.egl_surface,
                self.egl_context,
            )
        };
        if ok == EGL_FALSE {
            return Err(DisplayError::Gl(format!(
                "eglMakeCurrent(surfaceless) failed (eglError=0x{:x})",
                unsafe { (self.libs.egl_get_error)() }
            )));
        }
        unsafe {
            (self.libs.gl_bind_framebuffer)(GL_FRAMEBUFFER, self.default_fbo);
        }
        Ok(())
    }

    pub fn present(&mut self) -> Result<SwapTelemetry, DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        let t0 = Instant::now();
        unsafe {
            (self.libs.gl_bind_framebuffer)(GL_FRAMEBUFFER, self.default_fbo);
            let mut prev_pack: c_int = 4;
            (self.libs.gl_get_integerv)(GL_PACK_ALIGNMENT, &mut prev_pack);
            if prev_pack != 4 {
                (self.libs.gl_pixel_storei)(GL_PACK_ALIGNMENT, 4);
            }
            (self.libs.gl_finish)();
            (self.libs.gl_read_pixels)(
                0,
                0,
                DEFAULT_WIDTH as c_int,
                DEFAULT_HEIGHT as c_int,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                self.readback_buf.as_mut_ptr() as *mut c_void,
            );
            if prev_pack != 4 {
                (self.libs.gl_pixel_storei)(GL_PACK_ALIGNMENT, prev_pack);
            }
        }

        flip_rgba_rows_in_place(
            &mut self.readback_buf,
            DEFAULT_WIDTH as usize,
            DEFAULT_HEIGHT as usize,
        );
        self.shm_guest.present_rgba8888(&self.readback_buf)?;

        let now = Instant::now();
        let gpu_wait_us = now.saturating_duration_since(t0).as_micros() as u64;
        let frame_delta_us = self
            .last_swap_instant
            .map(|prev| now.saturating_duration_since(prev).as_micros() as u64)
            .unwrap_or(0);
        self.last_swap_instant = Some(now);
        Ok(compute_swap_telemetry(frame_delta_us, gpu_wait_us))
    }

    pub fn drop_master(&mut self) {
        self.master_held = false;
        self.last_swap_instant = None;
    }

    pub fn reclaim_master(&mut self) {
        self.master_held = true;
        self.last_swap_instant = None;
    }
}

impl Drop for SimLinuxGl {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.libs.egl_make_current)(
                self.egl_display,
                self.egl_surface,
                self.egl_surface,
                self.egl_context,
            );
            if self.stencil_rbo != 0 {
                (self.libs.gl_delete_renderbuffers)(1, &self.stencil_rbo);
                self.stencil_rbo = 0;
            }
            if self.depth_rbo != 0 {
                (self.libs.gl_delete_renderbuffers)(1, &self.depth_rbo);
                self.depth_rbo = 0;
            }
            if self.default_fbo != 0 {
                (self.libs.gl_delete_framebuffers)(1, &self.default_fbo);
                self.default_fbo = 0;
            }
            if self.color_tex != 0 {
                (self.libs.gl_delete_textures)(1, &self.color_tex);
                self.color_tex = 0;
            }
            let _ = (self.libs.egl_make_current)(
                self.egl_display,
                EGL_NO_SURFACE,
                EGL_NO_SURFACE,
                EGL_NO_CONTEXT,
            );
            if self.egl_surface != EGL_NO_SURFACE {
                let _ = (self.libs.egl_destroy_surface)(self.egl_display, self.egl_surface);
                self.egl_surface = EGL_NO_SURFACE;
            }
            let _ = (self.libs.egl_destroy_context)(self.egl_display, self.egl_context);
            release_egl_display(self.libs, self.egl_display);
        }
    }
}
