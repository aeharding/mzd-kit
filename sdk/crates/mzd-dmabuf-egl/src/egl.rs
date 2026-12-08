// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-copy Vivante GC2000 `EGLImageKHR` + GLES 2.0 texture importer (zero build-time EGL/GL
//! link dependencies; runtime `dlopen` on Linux or caller-supplied function table).
//!
//! Hard-won Vivante GC2000 / Etnaviv lessons preserved verbatim:
//! - `NV12` / `YU12` (CODA960 H.264) -> `GL_TEXTURE_EXTERNAL_OES` with BT.709 limited-range hints.
//! - `RG16` (`DRM_FORMAT_RGB565`, IPU2 IC Reverse camera) -> `GL_TEXTURE_2D` with
//!   `DRM_FORMAT_MOD_LINEAR` (`0`) when `EGL_EXT_image_dma_buf_import_modifiers` is advertised,
//!   plus automatic fallback retry without modifier attributes if the driver rejects `mod=0`.
//! - Generation + FD + geometry cache key prevents recycled FD aliasing across stream restarts.
//! - Saves and restores `GL_ACTIVE_TEXTURE` around `glEGLImageTargetTexture2DOES` so caller GL
//!   state is never silently clobbered.

use crate::attribs::{
    build_dmabuf_egl_attribs_with_modifier, AttribError, DmabufFrameDesc, TextureTarget,
    DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_RGB565, EGL_EXTENSIONS, EGL_LINUX_DMA_BUF_EXT,
    GL_ACTIVE_TEXTURE, GL_CLAMP_TO_EDGE, GL_LINEAR, GL_TEXTURE0, GL_TEXTURE_MAG_FILTER,
    GL_TEXTURE_MIN_FILTER, GL_TEXTURE_WRAP_S, GL_TEXTURE_WRAP_T,
};
use mzd_protocol::MAX_DMABUF_FDS;
use std::ffi::{c_char, c_void, CStr};
use std::fmt;
use std::ptr;

pub type EglDisplay = *mut c_void;
pub type EglContext = *mut c_void;
pub type EglClientBuffer = *mut c_void;
pub type EglImageKhr = *mut c_void;

pub const EGL_NO_DISPLAY: EglDisplay = ptr::null_mut();
pub const EGL_NO_CONTEXT: EglContext = ptr::null_mut();
pub const EGL_NO_IMAGE_KHR: EglImageKhr = ptr::null_mut();

pub type EglQueryStringFn = unsafe extern "C" fn(EglDisplay, i32) -> *const c_char;
pub type EglGetErrorFn = unsafe extern "C" fn() -> i32;
pub type EglCreateImageKhrFn =
    unsafe extern "C" fn(EglDisplay, EglContext, u32, EglClientBuffer, *const i32) -> EglImageKhr;
pub type EglDestroyImageKhrFn = unsafe extern "C" fn(EglDisplay, EglImageKhr) -> u32;
pub type GlEglImageTargetTexture2DOesFn = unsafe extern "C" fn(u32, EglImageKhr);
pub type GlGetIntegervFn = unsafe extern "C" fn(u32, *mut i32);
pub type GlActiveTextureFn = unsafe extern "C" fn(u32);
pub type GlBindTextureFn = unsafe extern "C" fn(u32, u32);
pub type GlTexParameteriFn = unsafe extern "C" fn(u32, u32, i32);

/// Minimal EGL + GLES 2.0 function pointer table required for zero-copy DMABUF texture import.
///
/// Callers with an existing EGL/GLES loader (e.g. `DRM+GBM+EGL`, `glutin`, `SDL2`) can pass their
/// already-resolved pointers via [`EglDmabufImporter::from_procs`], or on Linux call
/// [`EglDmabufImporter::for_display`] / [`EglDmabufImporter::from_current_egl`] to resolve via
/// `dlopen("libEGL.so.1")` + `dlopen("libGLESv2.so.2")`.
#[derive(Clone, Copy)]
pub struct EglGlesProcs {
    pub egl_query_string: EglQueryStringFn,
    pub egl_get_error: EglGetErrorFn,
    pub egl_create_image_khr: EglCreateImageKhrFn,
    pub egl_destroy_image_khr: EglDestroyImageKhrFn,
    pub gl_egl_image_target_texture2d_oes: GlEglImageTargetTexture2DOesFn,
    pub gl_get_integerv: GlGetIntegervFn,
    pub gl_active_texture: GlActiveTextureFn,
    pub gl_bind_texture: GlBindTextureFn,
    pub gl_tex_parameteri: GlTexParameteriFn,
}

/// Errors produced during EGL DMABUF importer setup or frame binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EglImportError {
    NoDisplay,
    MissingExtension(&'static str),
    SymbolLoad(String),
    InvalidTextureId,
    InvalidAttribs(AttribError),
    CreateImageFailed {
        dmabuf_fd: i32,
        width: u32,
        height: u32,
        fourcc: u32,
        egl_error: i32,
    },
}

impl From<AttribError> for EglImportError {
    fn from(e: AttribError) -> Self {
        Self::InvalidAttribs(e)
    }
}

impl fmt::Display for EglImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDisplay => write!(f, "no active EGLDisplay"),
            Self::MissingExtension(ext) => write!(f, "required EGL extension missing: {ext}"),
            Self::SymbolLoad(msg) => write!(f, "EGL/GLES symbol resolution failed: {msg}"),
            Self::InvalidTextureId => write!(f, "invalid GL texture_id 0"),
            Self::InvalidAttribs(e) => write!(f, "{e}"),
            Self::CreateImageFailed {
                dmabuf_fd,
                width,
                height,
                fourcc,
                egl_error,
            } => write!(
                f,
                "eglCreateImageKHR(DMA_BUF fd={dmabuf_fd} {width}x{height} fourcc=0x{fourcc:08x}) failed (eglError=0x{egl_error:x})"
            ),
        }
    }
}

impl std::error::Error for EglImportError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DmabufCacheKey {
    generation: u64,
    dmabuf_fd: i32,
    width: u32,
    height: u32,
    fourcc: u32,
    y_stride: u32,
    u_offset: u32,
    v_offset: u32,
    uv_stride: u32,
}

/// Vivante GC2000-tuned zero-copy `EGLImageKHR` cache and GLES 2.0 texture binder.
///
/// **Drop safety:** ensure `EglDmabufImporter` is dropped (or [`Self::clear`] called) BEFORE the
/// owning `EGLDisplay` is terminated and BEFORE underlying DMABUF file descriptors are closed.
pub struct EglDmabufImporter {
    display: EglDisplay,
    procs: EglGlesProcs,
    has_dmabuf_modifiers: bool,
    cache: Vec<(DmabufCacheKey, EglImageKhr)>,
}

// SAFETY: `EglDmabufImporter` is owned by the single EGL compositor thread; callers uphold
// EGLDisplay lifetime outliving the importer.
unsafe impl Send for EglDmabufImporter {}

impl EglDmabufImporter {
    /// Construct from an existing `EGLDisplay` and pre-resolved EGL/GLES2 function pointers.
    ///
    /// # Safety
    /// `display` must be a valid initialized `EGLDisplay` that remains alive until after this
    /// importer is dropped, and every function pointer in `procs` must be valid for `display`.
    pub unsafe fn from_procs(
        display: EglDisplay,
        procs: EglGlesProcs,
    ) -> Result<Self, EglImportError> {
        if display.is_null() {
            return Err(EglImportError::NoDisplay);
        }
        let ext_ptr = (procs.egl_query_string)(display, EGL_EXTENSIONS);
        let exts = if ext_ptr.is_null() {
            String::new()
        } else {
            CStr::from_ptr(ext_ptr).to_string_lossy().into_owned()
        };
        if !exts
            .split_whitespace()
            .any(|e| e == "EGL_EXT_image_dma_buf_import")
        {
            return Err(EglImportError::MissingExtension(
                "EGL_EXT_image_dma_buf_import",
            ));
        }
        let has_dmabuf_modifiers = exts
            .split_whitespace()
            .any(|e| e == "EGL_EXT_image_dma_buf_import_modifiers");
        Ok(Self {
            display,
            procs,
            has_dmabuf_modifiers,
            cache: Vec::with_capacity(MAX_DMABUF_FDS),
        })
    }

    /// Construct on Linux for an explicit `EGLDisplay` by dynamically loading `libEGL.so.1` and
    /// `libGLESv2.so.2` (zero compile-time shared-library linkage).
    ///
    /// # Safety
    /// `display` must be a valid initialized `EGLDisplay` that outlives this importer.
    #[cfg(target_os = "linux")]
    pub unsafe fn for_display(display: EglDisplay) -> Result<Self, EglImportError> {
        let procs = linux_dl::load_egl_gles_procs()?;
        Self::from_procs(display, procs)
    }

    /// Construct on Linux using the thread's current `EGLDisplay` (`eglGetCurrentDisplay()`).
    ///
    /// # Safety
    /// A valid EGL context/display must be current on the calling thread and outlive this importer.
    #[cfg(target_os = "linux")]
    pub unsafe fn from_current_egl() -> Result<Self, EglImportError> {
        let (display, procs) = linux_dl::load_current_display_and_procs()?;
        Self::from_procs(display, procs)
    }

    /// True if `EGL_EXT_image_dma_buf_import_modifiers` was advertised by `display`.
    #[inline]
    pub fn has_dmabuf_modifiers(&self) -> bool {
        self.has_dmabuf_modifiers
    }

    /// Number of currently cached `EGLImageKHR` handles.
    #[inline]
    pub fn cached_image_count(&self) -> usize {
        self.cache.len()
    }

    /// Bind `frame` to GLES 2.0 `texture_id` with zero CPU copies and return the [`TextureTarget`]
    /// (`TextureTarget::Texture2d` for `RG16`, `TextureTarget::ExternalOes` for `NV12`/`YU12`).
    ///
    /// Imported `EGLImageKHR` handles are cached per `(generation, dmabuf_fd, geometry)`.
    /// Callers MUST invoke [`Self::evict_generation`] or [`Self::clear`] before closing old DMABUF
    /// FDs so recycled fd numbers are never aliased.
    pub fn bind_frame(
        &mut self,
        generation: u64,
        frame: &DmabufFrameDesc,
        texture_id: u32,
    ) -> Result<TextureTarget, EglImportError> {
        if texture_id == 0 {
            return Err(EglImportError::InvalidTextureId);
        }

        let g = frame.geometry;
        let fourcc = g.resolved_fourcc();
        let key = DmabufCacheKey {
            generation,
            dmabuf_fd: frame.dmabuf_fd,
            width: g.width,
            height: g.height,
            fourcc,
            y_stride: g.y_stride,
            u_offset: g.u_offset,
            v_offset: g.v_offset,
            uv_stride: g.uv_stride,
        };

        let image = if let Some(&(_, img)) = self.cache.iter().find(|(k, _)| *k == key) {
            img
        } else {
            // Evict any stale image previously bound to a recycled fd with different gen/geometry.
            self.evict_fd(frame.dmabuf_fd);
            let plane0_mod = if fourcc == DRM_FORMAT_RGB565 && self.has_dmabuf_modifiers {
                Some(DRM_FORMAT_MOD_LINEAR)
            } else {
                None
            };
            let (attribs, _len) = build_dmabuf_egl_attribs_with_modifier(frame, plane0_mod)?;
            let mut img = unsafe {
                (self.procs.egl_create_image_khr)(
                    self.display,
                    EGL_NO_CONTEXT,
                    EGL_LINUX_DMA_BUF_EXT,
                    ptr::null_mut(),
                    attribs.as_ptr(),
                )
            };
            // Defensive fallback: if driver advertised modifiers ext but rejected explicit mod=0,
            // retry once without modifier attributes.
            if img == EGL_NO_IMAGE_KHR && plane0_mod.is_some() {
                let (fallback_attribs, _) = build_dmabuf_egl_attribs_with_modifier(frame, None)?;
                img = unsafe {
                    (self.procs.egl_create_image_khr)(
                        self.display,
                        EGL_NO_CONTEXT,
                        EGL_LINUX_DMA_BUF_EXT,
                        ptr::null_mut(),
                        fallback_attribs.as_ptr(),
                    )
                };
            }
            if img == EGL_NO_IMAGE_KHR {
                return Err(EglImportError::CreateImageFailed {
                    dmabuf_fd: frame.dmabuf_fd,
                    width: g.width,
                    height: g.height,
                    fourcc,
                    egl_error: unsafe { (self.procs.egl_get_error)() },
                });
            }
            if self.cache.len() >= MAX_DMABUF_FDS {
                let (_, evicted) = self.cache.remove(0);
                unsafe {
                    let _ = (self.procs.egl_destroy_image_khr)(self.display, evicted);
                }
            }
            self.cache.push((key, img));
            img
        };

        let target = g.texture_target();
        let gl_target = target.gl_enum();
        unsafe {
            // Save and restore GL_ACTIVE_TEXTURE so binding never clobbers caller texture units.
            let mut prev_unit: i32 = GL_TEXTURE0 as i32;
            (self.procs.gl_get_integerv)(GL_ACTIVE_TEXTURE, &mut prev_unit);
            (self.procs.gl_active_texture)(GL_TEXTURE0);
            (self.procs.gl_bind_texture)(gl_target, texture_id);
            (self.procs.gl_tex_parameteri)(gl_target, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            (self.procs.gl_tex_parameteri)(gl_target, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            (self.procs.gl_tex_parameteri)(gl_target, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (self.procs.gl_tex_parameteri)(gl_target, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            (self.procs.gl_egl_image_target_texture2d_oes)(gl_target, image);
            (self.procs.gl_bind_texture)(gl_target, 0);
            (self.procs.gl_active_texture)(prev_unit as u32);
        }
        Ok(target)
    }

    /// Destroy all cached `EGLImageKHR` handles belonging to `generation`.
    pub fn evict_generation(&mut self, generation: u64) {
        let mut idx = 0;
        while idx < self.cache.len() {
            if self.cache[idx].0.generation == generation {
                let (_, img) = self.cache.swap_remove(idx);
                unsafe {
                    let _ = (self.procs.egl_destroy_image_khr)(self.display, img);
                }
            } else {
                idx += 1;
            }
        }
    }

    /// Destroy any cached `EGLImageKHR` bound to `dmabuf_fd`.
    pub fn evict_fd(&mut self, dmabuf_fd: i32) {
        let mut idx = 0;
        while idx < self.cache.len() {
            if self.cache[idx].0.dmabuf_fd == dmabuf_fd {
                let (_, img) = self.cache.swap_remove(idx);
                unsafe {
                    let _ = (self.procs.egl_destroy_image_khr)(self.display, img);
                }
            } else {
                idx += 1;
            }
        }
    }

    /// Destroy all cached `EGLImageKHR` handles.
    pub fn clear(&mut self) {
        for (_, img) in self.cache.drain(..) {
            unsafe {
                let _ = (self.procs.egl_destroy_image_khr)(self.display, img);
            }
        }
    }
}

impl Drop for EglDmabufImporter {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(target_os = "linux")]
mod linux_dl {
    use super::*;
    use std::ffi::CString;
    use std::sync::OnceLock;

    type EglGetCurrentDisplayFn = unsafe extern "C" fn() -> EglDisplay;
    type EglGetProcAddressFn = unsafe extern "C" fn(*const c_char) -> *const c_void;

    struct LoadedLibs {
        get_current_display: EglGetCurrentDisplayFn,
        procs: EglGlesProcs,
    }

    static LOADED: OnceLock<Result<LoadedLibs, String>> = OnceLock::new();

    unsafe fn dlopen_any(names: &[&str]) -> Result<*mut c_void, String> {
        for &name in names {
            if let Ok(c) = CString::new(name) {
                let h = libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
                if !h.is_null() {
                    return Ok(h);
                }
            }
        }
        Err(format!("dlopen failed for {:?}", names))
    }

    unsafe fn dlsym_req<T: Copy>(handle: *mut c_void, sym: &str) -> Result<T, String> {
        let c = CString::new(sym).map_err(|_| format!("invalid symbol {sym}"))?;
        let p = libc::dlsym(handle, c.as_ptr());
        if p.is_null() {
            Err(format!("dlsym({sym}) returned NULL"))
        } else {
            Ok(core::mem::transmute_copy(&p))
        }
    }

    unsafe fn egl_proc_req<T: Copy>(get_proc: EglGetProcAddressFn, sym: &str) -> Result<T, String> {
        let c = CString::new(sym).map_err(|_| format!("invalid proc {sym}"))?;
        let p = get_proc(c.as_ptr());
        if p.is_null() {
            Err(format!("eglGetProcAddress({sym}) returned NULL"))
        } else {
            Ok(core::mem::transmute_copy(&p))
        }
    }

    fn get_loaded() -> Result<&'static LoadedLibs, EglImportError> {
        let res = LOADED.get_or_init(|| unsafe {
            let egl_h = dlopen_any(&["libEGL.so.1", "libEGL.so"])?;
            let gles2_h = dlopen_any(&["libGLESv2.so.2", "libGLESv2.so"])?;

            let get_current_display: EglGetCurrentDisplayFn =
                dlsym_req(egl_h, "eglGetCurrentDisplay")?;
            let get_proc: EglGetProcAddressFn = dlsym_req(egl_h, "eglGetProcAddress")?;

            let procs = EglGlesProcs {
                egl_query_string: dlsym_req(egl_h, "eglQueryString")?,
                egl_get_error: dlsym_req(egl_h, "eglGetError")?,
                egl_create_image_khr: egl_proc_req(get_proc, "eglCreateImageKHR")?,
                egl_destroy_image_khr: egl_proc_req(get_proc, "eglDestroyImageKHR")?,
                gl_egl_image_target_texture2d_oes: egl_proc_req(
                    get_proc,
                    "glEGLImageTargetTexture2DOES",
                )?,
                gl_get_integerv: dlsym_req(gles2_h, "glGetIntegerv")?,
                gl_active_texture: dlsym_req(gles2_h, "glActiveTexture")?,
                gl_bind_texture: dlsym_req(gles2_h, "glBindTexture")?,
                gl_tex_parameteri: dlsym_req(gles2_h, "glTexParameteri")?,
            };
            Ok(LoadedLibs {
                get_current_display,
                procs,
            })
        });
        res.as_ref()
            .map_err(|e| EglImportError::SymbolLoad(e.clone()))
    }

    pub unsafe fn load_egl_gles_procs() -> Result<EglGlesProcs, EglImportError> {
        Ok(get_loaded()?.procs)
    }

    pub unsafe fn load_current_display_and_procs(
    ) -> Result<(EglDisplay, EglGlesProcs), EglImportError> {
        let loaded = get_loaded()?;
        let disp = (loaded.get_current_display)();
        if disp.is_null() {
            return Err(EglImportError::NoDisplay);
        }
        Ok((disp, loaded.procs))
    }
}
