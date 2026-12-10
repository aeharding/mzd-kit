// SPDX-License-Identifier: GPL-3.0-or-later
//! macOS offscreen CGL OpenGL 2.1 `800×480` FBO backend for `mzd-vm` (`$MZD_SIM_DISPLAY_SHM`).
//!
//! Zero external crates, zero window-server dependency (works both inside `mzd-vm --gui` and
//! headless `mzd-vm screenshot` / CI), zero hot-loop heap allocations.

use super::{cstr_to_string, flip_rgba_rows_in_place, with_c_symbol, GlConfig};
use crate::drm_common::{
    compute_swap_telemetry, SwapTelemetry, DEFAULT_HEIGHT, DEFAULT_WIDTH, PIXEL_COUNT,
};
use crate::error::DisplayError;
use core::ffi::{c_char, c_int, c_uint, c_void};
use mzd_protocol::DisplayShmGuest;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::OnceLock;
use std::time::Instant;

type CGLPixelFormatObj = *mut c_void;
type CGLContextObj = *mut c_void;
type CGLError = c_int;

const KCGL_PFA_NO_RECOVERY: c_int = 72;
const KCGL_PFA_ACCELERATED: c_int = 73;
const KCGL_PFA_COLOR_SIZE: c_int = 8;
const KCGL_PFA_ALPHA_SIZE: c_int = 11;
const KCGL_PFA_OPENGL_PROFILE: c_int = 99;
const KCGL_OGLP_VERSION_LEGACY: c_int = 0x1000;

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
const GL_PACK_ROW_LENGTH: c_uint = 0x0D02;
const GL_PACK_ALIGNMENT: c_uint = 0x0D05;
const GL_FRAMEBUFFER: c_uint = 0x8D40;
const GL_RENDERBUFFER: c_uint = 0x8D41;
const GL_COLOR_ATTACHMENT0: c_uint = 0x8CE0;
const GL_DEPTH_ATTACHMENT: c_uint = 0x8D00;
const GL_STENCIL_ATTACHMENT: c_uint = 0x8D20;
const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8CD5;
const GL_DEPTH_COMPONENT16: c_uint = 0x81A5;
const GL_DEPTH_COMPONENT24: c_uint = 0x81A6;
const GL_STENCIL_INDEX8: c_uint = 0x8D48;
const GL_DEPTH24_STENCIL8: c_uint = 0x88F0;

struct MacGlLibs {
    lib: *mut c_void,
    choose_pixel_format:
        unsafe extern "C" fn(*const c_int, *mut CGLPixelFormatObj, *mut c_int) -> CGLError,
    destroy_pixel_format: unsafe extern "C" fn(CGLPixelFormatObj) -> CGLError,
    create_context:
        unsafe extern "C" fn(CGLPixelFormatObj, CGLContextObj, *mut CGLContextObj) -> CGLError,
    set_current_context: unsafe extern "C" fn(CGLContextObj) -> CGLError,
    destroy_context: unsafe extern "C" fn(CGLContextObj) -> CGLError,

    get_string: unsafe extern "C" fn(c_uint) -> *const u8,
    get_error: unsafe extern "C" fn() -> c_uint,
    get_integerv: unsafe extern "C" fn(c_uint, *mut c_int),
    pixel_storei: unsafe extern "C" fn(c_uint, c_int),
    read_pixels: unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_uint, c_uint, *mut c_void),
    finish: unsafe extern "C" fn(),
    viewport: unsafe extern "C" fn(c_int, c_int, c_int, c_int),
    gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
    bind_texture: unsafe extern "C" fn(c_uint, c_uint),
    tex_parameteri: unsafe extern "C" fn(c_uint, c_uint, c_int),
    tex_image_2d: unsafe extern "C" fn(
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
    delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
    gen_framebuffers: unsafe extern "C" fn(c_int, *mut c_uint),
    bind_framebuffer: unsafe extern "C" fn(c_uint, c_uint),
    framebuffer_texture_2d: unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint, c_int),
    check_framebuffer_status: unsafe extern "C" fn(c_uint) -> c_uint,
    delete_framebuffers: unsafe extern "C" fn(c_int, *const c_uint),
    gen_renderbuffers: unsafe extern "C" fn(c_int, *mut c_uint),
    bind_renderbuffer: unsafe extern "C" fn(c_uint, c_uint),
    renderbuffer_storage: unsafe extern "C" fn(c_uint, c_uint, c_int, c_int),
    framebuffer_renderbuffer: unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint),
    delete_renderbuffers: unsafe extern "C" fn(c_int, *const c_uint),
}

// SAFETY: Resolved OpenGL.framework handle and symbol pointers are immutable process-wide entries
// kept alive for the lifetime of the process via `OnceLock`.
unsafe impl Send for MacGlLibs {}
unsafe impl Sync for MacGlLibs {}

static MAC_GL_LIBS: OnceLock<Result<MacGlLibs, String>> = OnceLock::new();

unsafe fn dlsym_req<T: Copy>(lib: *mut c_void, sym: &[u8]) -> Result<T, String> {
    let p = libc::dlsym(lib, sym.as_ptr() as *const c_char);
    if p.is_null() {
        let name = core::str::from_utf8(&sym[..sym.len().saturating_sub(1)]).unwrap_or("?");
        return Err(format!("OpenGL.framework missing required symbol: {name}"));
    }
    Ok(core::mem::transmute_copy(&p))
}

unsafe fn dlsym_fallback<T: Copy>(
    lib: *mut c_void,
    core_sym: &[u8],
    ext_sym: &[u8],
) -> Result<T, String> {
    let p = libc::dlsym(lib, core_sym.as_ptr() as *const c_char);
    let p = if p.is_null() {
        libc::dlsym(lib, ext_sym.as_ptr() as *const c_char)
    } else {
        p
    };
    if p.is_null() {
        let name =
            core::str::from_utf8(&core_sym[..core_sym.len().saturating_sub(1)]).unwrap_or("?");
        return Err(format!("OpenGL.framework missing required symbol: {name}"));
    }
    Ok(core::mem::transmute_copy(&p))
}

fn load_mac_gl_libs() -> Result<&'static MacGlLibs, DisplayError> {
    let res = MAC_GL_LIBS.get_or_init(|| unsafe {
        let lib = libc::dlopen(
            b"/System/Library/Frameworks/OpenGL.framework/OpenGL\0".as_ptr() as *const c_char,
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        if lib.is_null() {
            return Err(
                "dlopen(/System/Library/Frameworks/OpenGL.framework/OpenGL) failed".to_string(),
            );
        }

        Ok(MacGlLibs {
            lib,
            choose_pixel_format: dlsym_req(lib, b"CGLChoosePixelFormat\0")?,
            destroy_pixel_format: dlsym_req(lib, b"CGLDestroyPixelFormat\0")?,
            create_context: dlsym_req(lib, b"CGLCreateContext\0")?,
            set_current_context: dlsym_req(lib, b"CGLSetCurrentContext\0")?,
            destroy_context: dlsym_req(lib, b"CGLDestroyContext\0")?,

            get_string: dlsym_req(lib, b"glGetString\0")?,
            get_error: dlsym_req(lib, b"glGetError\0")?,
            get_integerv: dlsym_req(lib, b"glGetIntegerv\0")?,
            pixel_storei: dlsym_req(lib, b"glPixelStorei\0")?,
            read_pixels: dlsym_req(lib, b"glReadPixels\0")?,
            finish: dlsym_req(lib, b"glFinish\0")?,
            viewport: dlsym_req(lib, b"glViewport\0")?,
            gen_textures: dlsym_req(lib, b"glGenTextures\0")?,
            bind_texture: dlsym_req(lib, b"glBindTexture\0")?,
            tex_parameteri: dlsym_req(lib, b"glTexParameteri\0")?,
            tex_image_2d: dlsym_req(lib, b"glTexImage2D\0")?,
            delete_textures: dlsym_req(lib, b"glDeleteTextures\0")?,
            gen_framebuffers: dlsym_fallback(
                lib,
                b"glGenFramebuffers\0",
                b"glGenFramebuffersEXT\0",
            )?,
            bind_framebuffer: dlsym_fallback(
                lib,
                b"glBindFramebuffer\0",
                b"glBindFramebufferEXT\0",
            )?,
            framebuffer_texture_2d: dlsym_fallback(
                lib,
                b"glFramebufferTexture2D\0",
                b"glFramebufferTexture2DEXT\0",
            )?,
            check_framebuffer_status: dlsym_fallback(
                lib,
                b"glCheckFramebufferStatus\0",
                b"glCheckFramebufferStatusEXT\0",
            )?,
            delete_framebuffers: dlsym_fallback(
                lib,
                b"glDeleteFramebuffers\0",
                b"glDeleteFramebuffersEXT\0",
            )?,
            gen_renderbuffers: dlsym_fallback(
                lib,
                b"glGenRenderbuffers\0",
                b"glGenRenderbuffersEXT\0",
            )?,
            bind_renderbuffer: dlsym_fallback(
                lib,
                b"glBindRenderbuffer\0",
                b"glBindRenderbufferEXT\0",
            )?,
            renderbuffer_storage: dlsym_fallback(
                lib,
                b"glRenderbufferStorage\0",
                b"glRenderbufferStorageEXT\0",
            )?,
            framebuffer_renderbuffer: dlsym_fallback(
                lib,
                b"glFramebufferRenderbuffer\0",
                b"glFramebufferRenderbufferEXT\0",
            )?,
            delete_renderbuffers: dlsym_fallback(
                lib,
                b"glDeleteRenderbuffers\0",
                b"glDeleteRenderbuffersEXT\0",
            )?,
        })
    });

    res.as_ref()
        .map_err(|e| DisplayError::LibraryLoad(e.clone()))
}

pub struct SimMacosGl {
    libs: &'static MacGlLibs,
    ctx: CGLContextObj,
    fbo: c_uint,
    color_tex: c_uint,
    depth_stencil_rbo: c_uint,
    shm_guest: DisplayShmGuest,
    shm_path: PathBuf,
    readback_buf: Vec<u8>,
    renderer_info: String,
    last_swap_instant: Option<Instant>,
    master_held: bool,
}

// SAFETY: `SimMacosGl` owns its private CGL context, FBO resources, and `DisplayShmGuest` handle,
// intended to stay pinned to the single UI thread.
unsafe impl Send for SimMacosGl {}

impl SimMacosGl {
    pub fn open(shm_path: &Path, config: GlConfig) -> Result<Self, DisplayError> {
        let shm_guest = DisplayShmGuest::open(shm_path)?;
        let libs = load_mac_gl_libs()?;

        unsafe {
            let attrs_hw: [c_int; 9] = [
                KCGL_PFA_OPENGL_PROFILE,
                KCGL_OGLP_VERSION_LEGACY,
                KCGL_PFA_COLOR_SIZE,
                24,
                KCGL_PFA_ALPHA_SIZE,
                8,
                KCGL_PFA_ACCELERATED,
                KCGL_PFA_NO_RECOVERY,
                0,
            ];
            let attrs_any: [c_int; 7] = [
                KCGL_PFA_OPENGL_PROFILE,
                KCGL_OGLP_VERSION_LEGACY,
                KCGL_PFA_COLOR_SIZE,
                24,
                KCGL_PFA_ALPHA_SIZE,
                8,
                0,
            ];

            let mut pf: CGLPixelFormatObj = ptr::null_mut();
            let mut npix: c_int = 0;
            let mut err = (libs.choose_pixel_format)(attrs_hw.as_ptr(), &mut pf, &mut npix);
            if err != 0 || pf.is_null() {
                err = (libs.choose_pixel_format)(attrs_any.as_ptr(), &mut pf, &mut npix);
            }
            if err != 0 || pf.is_null() {
                return Err(DisplayError::Gl(format!(
                    "CGLChoosePixelFormat failed (err={err})"
                )));
            }

            let mut ctx: CGLContextObj = ptr::null_mut();
            let err = (libs.create_context)(pf, ptr::null_mut(), &mut ctx);
            let _ = (libs.destroy_pixel_format)(pf);
            if err != 0 || ctx.is_null() {
                return Err(DisplayError::Gl(format!(
                    "CGLCreateContext failed (err={err})"
                )));
            }
            let err = (libs.set_current_context)(ctx);
            if err != 0 {
                let _ = (libs.destroy_context)(ctx);
                return Err(DisplayError::Gl(format!(
                    "CGLSetCurrentContext failed (err={err})"
                )));
            }

            let mut color_tex: c_uint = 0;
            let mut fbo: c_uint = 0;
            let mut depth_stencil_rbo: c_uint = 0;

            (libs.gen_textures)(1, &mut color_tex);
            (libs.bind_texture)(GL_TEXTURE_2D, color_tex);
            (libs.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            (libs.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            (libs.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (libs.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            (libs.tex_image_2d)(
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
            (libs.bind_texture)(GL_TEXTURE_2D, 0);

            (libs.gen_framebuffers)(1, &mut fbo);
            (libs.bind_framebuffer)(GL_FRAMEBUFFER, fbo);
            (libs.framebuffer_texture_2d)(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                color_tex,
                0,
            );

            if config.depth_bits > 0 || config.stencil_bits > 0 {
                (libs.gen_renderbuffers)(1, &mut depth_stencil_rbo);
                (libs.bind_renderbuffer)(GL_RENDERBUFFER, depth_stencil_rbo);
                if config.depth_bits > 0 && config.stencil_bits > 0 {
                    (libs.renderbuffer_storage)(
                        GL_RENDERBUFFER,
                        GL_DEPTH24_STENCIL8,
                        DEFAULT_WIDTH as c_int,
                        DEFAULT_HEIGHT as c_int,
                    );
                    (libs.framebuffer_renderbuffer)(
                        GL_FRAMEBUFFER,
                        GL_DEPTH_ATTACHMENT,
                        GL_RENDERBUFFER,
                        depth_stencil_rbo,
                    );
                    (libs.framebuffer_renderbuffer)(
                        GL_FRAMEBUFFER,
                        GL_STENCIL_ATTACHMENT,
                        GL_RENDERBUFFER,
                        depth_stencil_rbo,
                    );
                } else if config.depth_bits > 0 {
                    let fmt = if config.depth_bits <= 16 {
                        GL_DEPTH_COMPONENT16
                    } else {
                        GL_DEPTH_COMPONENT24
                    };
                    (libs.renderbuffer_storage)(
                        GL_RENDERBUFFER,
                        fmt,
                        DEFAULT_WIDTH as c_int,
                        DEFAULT_HEIGHT as c_int,
                    );
                    (libs.framebuffer_renderbuffer)(
                        GL_FRAMEBUFFER,
                        GL_DEPTH_ATTACHMENT,
                        GL_RENDERBUFFER,
                        depth_stencil_rbo,
                    );
                } else {
                    (libs.renderbuffer_storage)(
                        GL_RENDERBUFFER,
                        GL_STENCIL_INDEX8,
                        DEFAULT_WIDTH as c_int,
                        DEFAULT_HEIGHT as c_int,
                    );
                    (libs.framebuffer_renderbuffer)(
                        GL_FRAMEBUFFER,
                        GL_STENCIL_ATTACHMENT,
                        GL_RENDERBUFFER,
                        depth_stencil_rbo,
                    );
                }
                (libs.bind_renderbuffer)(GL_RENDERBUFFER, 0);
            }

            let status = (libs.check_framebuffer_status)(GL_FRAMEBUFFER);
            if status != GL_FRAMEBUFFER_COMPLETE {
                if depth_stencil_rbo != 0 {
                    (libs.delete_renderbuffers)(1, &depth_stencil_rbo);
                }
                (libs.delete_framebuffers)(1, &fbo);
                (libs.delete_textures)(1, &color_tex);
                let _ = (libs.set_current_context)(ptr::null_mut());
                let _ = (libs.destroy_context)(ctx);
                return Err(DisplayError::Gl(format!(
                    "macOS CGL 800x480 offscreen FBO incomplete (status=0x{status:x})"
                )));
            }

            (libs.viewport)(0, 0, DEFAULT_WIDTH as c_int, DEFAULT_HEIGHT as c_int);
            let _ = (libs.get_error)();

            let renderer_info = format!(
                "CGL | {} | {} | {}",
                cstr_to_string((libs.get_string)(GL_VENDOR)),
                cstr_to_string((libs.get_string)(GL_RENDERER)),
                cstr_to_string((libs.get_string)(GL_VERSION)),
            );

            Ok(Self {
                libs,
                ctx,
                fbo,
                color_tex,
                depth_stencil_rbo,
                shm_guest,
                shm_path: shm_path.to_path_buf(),
                readback_buf: vec![0u8; PIXEL_COUNT * 4],
                renderer_info,
                last_swap_instant: None,
                master_held: true,
            })
        }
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
        self.fbo
    }

    #[inline]
    pub fn is_master(&self) -> bool {
        self.master_held
    }

    pub fn get_proc_address(&self, name: &str) -> *const c_void {
        with_c_symbol(name, |cname| unsafe { libc::dlsym(self.libs.lib, cname) })
    }

    pub fn make_current(&mut self) -> Result<(), DisplayError> {
        let err = unsafe { (self.libs.set_current_context)(self.ctx) };
        if err != 0 {
            return Err(DisplayError::Gl(format!(
                "CGLSetCurrentContext failed (err={err})"
            )));
        }
        unsafe {
            (self.libs.bind_framebuffer)(GL_FRAMEBUFFER, self.fbo);
        }
        Ok(())
    }

    pub fn present(&mut self) -> Result<SwapTelemetry, DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        let t0 = Instant::now();
        unsafe {
            (self.libs.bind_framebuffer)(GL_FRAMEBUFFER, self.fbo);
            let mut prev_pack: c_int = 4;
            let mut prev_row_len: c_int = 0;
            (self.libs.get_integerv)(GL_PACK_ALIGNMENT, &mut prev_pack);
            (self.libs.get_integerv)(GL_PACK_ROW_LENGTH, &mut prev_row_len);
            if prev_pack != 4 {
                (self.libs.pixel_storei)(GL_PACK_ALIGNMENT, 4);
            }
            if prev_row_len != 0 {
                (self.libs.pixel_storei)(GL_PACK_ROW_LENGTH, 0);
            }
            (self.libs.finish)();
            (self.libs.read_pixels)(
                0,
                0,
                DEFAULT_WIDTH as c_int,
                DEFAULT_HEIGHT as c_int,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                self.readback_buf.as_mut_ptr() as *mut c_void,
            );
            if prev_pack != 4 {
                (self.libs.pixel_storei)(GL_PACK_ALIGNMENT, prev_pack);
            }
            if prev_row_len != 0 {
                (self.libs.pixel_storei)(GL_PACK_ROW_LENGTH, prev_row_len);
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

impl Drop for SimMacosGl {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.libs.set_current_context)(self.ctx);
            if self.depth_stencil_rbo != 0 {
                (self.libs.delete_renderbuffers)(1, &self.depth_stencil_rbo);
                self.depth_stencil_rbo = 0;
            }
            if self.fbo != 0 {
                (self.libs.delete_framebuffers)(1, &self.fbo);
                self.fbo = 0;
            }
            if self.color_tex != 0 {
                (self.libs.delete_textures)(1, &self.color_tex);
                self.color_tex = 0;
            }
            let _ = (self.libs.set_current_context)(ptr::null_mut());
            let _ = (self.libs.destroy_context)(self.ctx);
        }
    }
}
