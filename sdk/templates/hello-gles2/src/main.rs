// SPDX-License-Identifier: GPL-3.0-or-later
//! `hello-gles2` — Minimal 60 fps OpenGL ES 2.0 + zero-copy DMABUF starter for `mzd-kit`.
//!
//! Demonstrates:
//! 1. `mzd_display::GlDisplay::open()` — same renderer on macOS CGL (`mzd-vm`), Linux surfaceless
//!    EGL (`mzd-vm`), and real Mazda Connect Gen-1 (`imx-drm` + GBM + Vivante GC2000 GLES 2.0)
//!    with zero external GL loader crates.
//! 2. Cross-platform `#ifdef GL_ES` GLSL ES 1.00 shaders compliant with `mzd-check glsl`.
//! 3. Zero-alloc cooperative FMVSS 111 Reverse / BootPrompt DRM master yield via
//!    `mzd_display::CooperativeDrmYield`.
//! 4. Linux zero-copy `/run/mzd/video.sock` binding (`mzd-dmabuf-egl` under
//!    `#[cfg(target_os = "linux")]`) with strict teardown ordering before dropping `GlDisplay`.

use core::ffi::{c_char, c_float, c_int, c_uint, c_void};
use mzd_display::{CooperativeDrmYield, DisplayError, DrmMasterControl, GlDisplay};
use mzd_protocol::{
    endpoint_path, runtime_dir, AckStatus, HalClient, HalCommand, HalEvent, HalFrame, InputClient,
    InputKind, MzdStateShm, ProtocolError, RotaryId, StateShmReader, HAL_SOCK_FILE,
    INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use std::ffi::CString;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    STOP.store(false, Ordering::SeqCst);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        let _ = libc::sigaction(libc::SIGINT, &sa, ptr::null_mut());
        let _ = libc::sigaction(libc::SIGTERM, &sa, ptr::null_mut());
    }
}

/// Cross-platform GLSL ES 1.00 / OpenGL 2.1 CGL vertex shader (passes `mzd-check glsl`).
const QUAD_VERT: &str = r#"
attribute vec2 aPos;
attribute vec2 aUv;
varying vec2 vUv;

void main() {
    vUv = aUv;
    gl_Position = vec4(aPos, 0.0, 1.0);
}
"#;

/// Cross-platform GLSL ES 1.00 / OpenGL 2.1 CGL fragment shader (passes `mzd-check glsl`).
/// Guard `precision` qualifiers with `#ifdef GL_ES` so the same source runs on macOS CGL & GC2000.
const DASH_FRAG: &str = r#"
#ifdef GL_ES
precision mediump float;
#endif

varying vec2 vUv;
uniform float uTime;
uniform float uNight;
uniform float uVolFrac;

void main() {
    vec3 dayTop = vec3(0.08, 0.14, 0.24);
    vec3 dayBot = vec3(0.03, 0.06, 0.11);
    vec3 nightTop = vec3(0.02, 0.04, 0.07);
    vec3 nightBot = vec3(0.01, 0.01, 0.02);
    vec3 bg = mix(mix(dayBot, dayTop, vUv.y), mix(nightBot, nightTop, vUv.y), uNight);

    float wave = 0.5 + 0.5 * sin(vUv.x * 6.28318 + uTime * 1.8);
    vec3 accent = mix(vec3(0.95, 0.62, 0.16), vec3(0.24, 0.58, 0.92), uNight);
    float band = smoothstep(0.02, 0.18, 0.18 - abs(vUv.y - (0.38 + 0.12 * wave)));
    float barMask = step(0.10, vUv.x) * step(vUv.x, 0.10 + 0.80 * uVolFrac)
                  * step(0.10, vUv.y) * step(vUv.y, 0.16);
    vec3 col = bg + accent * (0.32 * band) + accent * (0.78 * barMask);
    gl_FragColor = vec4(col, 1.0);
}
"#;

const GL_ARRAY_BUFFER: c_uint = 0x8892;
const GL_STATIC_DRAW: c_uint = 0x88E4;
const GL_FLOAT: c_uint = 0x1406;
const GL_TRIANGLE_STRIP: c_uint = 0x0005;
const GL_FRAGMENT_SHADER: c_uint = 0x8B30;
const GL_VERTEX_SHADER: c_uint = 0x8B31;
const GL_COMPILE_STATUS: c_uint = 0x8B81;
const GL_LINK_STATUS: c_uint = 0x8B82;
const GL_COLOR_BUFFER_BIT: c_uint = 0x4000;
const GL_FRAMEBUFFER: c_uint = 0x8D40;
#[cfg(target_os = "linux")]
const GL_TEXTURE0: c_uint = 0x84C0;

#[derive(Clone, Copy)]
struct GlProcs {
    viewport: unsafe extern "C" fn(c_int, c_int, c_int, c_int),
    bind_framebuffer: unsafe extern "C" fn(c_uint, c_uint),
    clear_color: unsafe extern "C" fn(c_float, c_float, c_float, c_float),
    clear: unsafe extern "C" fn(c_uint),
    create_shader: unsafe extern "C" fn(c_uint) -> c_uint,
    shader_source: unsafe extern "C" fn(c_uint, c_int, *const *const c_char, *const c_int),
    compile_shader: unsafe extern "C" fn(c_uint),
    get_shaderiv: unsafe extern "C" fn(c_uint, c_uint, *mut c_int),
    get_shader_info_log: unsafe extern "C" fn(c_uint, c_int, *mut c_int, *mut c_char),
    delete_shader: unsafe extern "C" fn(c_uint),
    create_program: unsafe extern "C" fn() -> c_uint,
    attach_shader: unsafe extern "C" fn(c_uint, c_uint),
    bind_attrib_location: unsafe extern "C" fn(c_uint, c_uint, *const c_char),
    link_program: unsafe extern "C" fn(c_uint),
    get_programiv: unsafe extern "C" fn(c_uint, c_uint, *mut c_int),
    get_program_info_log: unsafe extern "C" fn(c_uint, c_int, *mut c_int, *mut c_char),
    delete_program: unsafe extern "C" fn(c_uint),
    use_program: unsafe extern "C" fn(c_uint),
    get_uniform_location: unsafe extern "C" fn(c_uint, *const c_char) -> c_int,
    uniform1f: unsafe extern "C" fn(c_int, c_float),
    #[cfg(target_os = "linux")]
    uniform1i: unsafe extern "C" fn(c_int, c_int),
    #[cfg(target_os = "linux")]
    uniform4f: unsafe extern "C" fn(c_int, c_float, c_float, c_float, c_float),
    gen_buffers: unsafe extern "C" fn(c_int, *mut c_uint),
    bind_buffer: unsafe extern "C" fn(c_uint, c_uint),
    buffer_data: unsafe extern "C" fn(c_uint, isize, *const c_void, c_uint),
    delete_buffers: unsafe extern "C" fn(c_int, *const c_uint),
    enable_vertex_attrib_array: unsafe extern "C" fn(c_uint),
    vertex_attrib_pointer: unsafe extern "C" fn(c_uint, c_int, c_uint, u8, c_int, *const c_void),
    draw_arrays: unsafe extern "C" fn(c_uint, c_int, c_int),
    #[cfg(target_os = "linux")]
    gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
    #[cfg(target_os = "linux")]
    delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
    #[cfg(target_os = "linux")]
    active_texture: unsafe extern "C" fn(c_uint),
    #[cfg(target_os = "linux")]
    bind_texture: unsafe extern "C" fn(c_uint, c_uint),
}

unsafe fn load_proc<T: Copy>(display: &GlDisplay, name: &str) -> Result<T, String> {
    let ptr = display.get_proc_address(name);
    if ptr.is_null() {
        return Err(format!("missing required GL symbol: {name}"));
    }
    Ok(std::mem::transmute_copy(&ptr))
}

unsafe fn load_proc_fallback<T: Copy>(
    display: &GlDisplay,
    primary: &str,
    fallback: &str,
) -> Result<T, String> {
    load_proc(display, primary).or_else(|_| load_proc(display, fallback))
}

impl GlProcs {
    fn load(display: &GlDisplay) -> Result<Self, String> {
        unsafe {
            Ok(Self {
                viewport: load_proc(display, "glViewport")?,
                bind_framebuffer: load_proc_fallback(
                    display,
                    "glBindFramebuffer",
                    "glBindFramebufferEXT",
                )?,
                clear_color: load_proc(display, "glClearColor")?,
                clear: load_proc(display, "glClear")?,
                create_shader: load_proc(display, "glCreateShader")?,
                shader_source: load_proc(display, "glShaderSource")?,
                compile_shader: load_proc(display, "glCompileShader")?,
                get_shaderiv: load_proc(display, "glGetShaderiv")?,
                get_shader_info_log: load_proc(display, "glGetShaderInfoLog")?,
                delete_shader: load_proc(display, "glDeleteShader")?,
                create_program: load_proc(display, "glCreateProgram")?,
                attach_shader: load_proc(display, "glAttachShader")?,
                bind_attrib_location: load_proc(display, "glBindAttribLocation")?,
                link_program: load_proc(display, "glLinkProgram")?,
                get_programiv: load_proc(display, "glGetProgramiv")?,
                get_program_info_log: load_proc(display, "glGetProgramInfoLog")?,
                delete_program: load_proc(display, "glDeleteProgram")?,
                use_program: load_proc(display, "glUseProgram")?,
                get_uniform_location: load_proc(display, "glGetUniformLocation")?,
                uniform1f: load_proc(display, "glUniform1f")?,
                #[cfg(target_os = "linux")]
                uniform1i: load_proc(display, "glUniform1i")?,
                #[cfg(target_os = "linux")]
                uniform4f: load_proc(display, "glUniform4f")?,
                gen_buffers: load_proc(display, "glGenBuffers")?,
                bind_buffer: load_proc(display, "glBindBuffer")?,
                buffer_data: load_proc(display, "glBufferData")?,
                delete_buffers: load_proc(display, "glDeleteBuffers")?,
                enable_vertex_attrib_array: load_proc(display, "glEnableVertexAttribArray")?,
                vertex_attrib_pointer: load_proc(display, "glVertexAttribPointer")?,
                draw_arrays: load_proc(display, "glDrawArrays")?,
                #[cfg(target_os = "linux")]
                gen_textures: load_proc(display, "glGenTextures")?,
                #[cfg(target_os = "linux")]
                delete_textures: load_proc(display, "glDeleteTextures")?,
                #[cfg(target_os = "linux")]
                active_texture: load_proc(display, "glActiveTexture")?,
                #[cfg(target_os = "linux")]
                bind_texture: load_proc(display, "glBindTexture")?,
            })
        }
    }

    fn compile_program(&self, vert_src: &str, frag_src: &str) -> Result<c_uint, String> {
        unsafe {
            let vs = self.compile_shader(GL_VERTEX_SHADER, vert_src)?;
            let fs = match self.compile_shader(GL_FRAGMENT_SHADER, frag_src) {
                Ok(s) => s,
                Err(e) => {
                    (self.delete_shader)(vs);
                    return Err(e);
                }
            };
            let prog = (self.create_program)();
            (self.attach_shader)(prog, vs);
            (self.attach_shader)(prog, fs);
            (self.bind_attrib_location)(prog, 0, b"aPos\0".as_ptr() as *const c_char);
            (self.bind_attrib_location)(prog, 1, b"aUv\0".as_ptr() as *const c_char);
            (self.link_program)(prog);
            (self.delete_shader)(vs);
            (self.delete_shader)(fs);

            let mut ok: c_int = 0;
            (self.get_programiv)(prog, GL_LINK_STATUS, &mut ok);
            if ok == 0 {
                let mut log = [0u8; 512];
                let mut len: c_int = 0;
                (self.get_program_info_log)(
                    prog,
                    log.len() as c_int,
                    &mut len,
                    log.as_mut_ptr() as *mut c_char,
                );
                (self.delete_program)(prog);
                let msg = String::from_utf8_lossy(&log[..len.max(0) as usize]).into_owned();
                return Err(format!("GL program link failed: {msg}"));
            }
            Ok(prog)
        }
    }

    unsafe fn compile_shader(&self, stage: c_uint, src: &str) -> Result<c_uint, String> {
        let shader = (self.create_shader)(stage);
        let ptr = src.as_ptr() as *const c_char;
        let len = src.len() as c_int;
        (self.shader_source)(shader, 1, &ptr, &len);
        (self.compile_shader)(shader);
        let mut ok: c_int = 0;
        (self.get_shaderiv)(shader, GL_COMPILE_STATUS, &mut ok);
        if ok == 0 {
            let mut log = [0u8; 512];
            let mut log_len: c_int = 0;
            (self.get_shader_info_log)(
                shader,
                log.len() as c_int,
                &mut log_len,
                log.as_mut_ptr() as *mut c_char,
            );
            (self.delete_shader)(shader);
            let msg = String::from_utf8_lossy(&log[..log_len.max(0) as usize]).into_owned();
            return Err(format!(
                "GL shader compile failed (stage=0x{stage:x}): {msg}"
            ));
        }
        Ok(shader)
    }

    fn uniform_loc(&self, prog: c_uint, name: &str) -> c_int {
        let cname = CString::new(name).expect("uniform name without NUL");
        unsafe { (self.get_uniform_location)(prog, cname.as_ptr()) }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct VideoProgram {
    prog: c_uint,
    u_uv_crop: c_int,
    u_flip_y: c_int,
    u_alpha: c_int,
    u_tex: c_int,
}

#[cfg(target_os = "linux")]
impl VideoProgram {
    fn compile(procs: &GlProcs, vert_src: &str, frag_src: &str) -> Result<Self, String> {
        let prog = procs.compile_program(vert_src, frag_src)?;
        Ok(Self {
            prog,
            u_uv_crop: procs.uniform_loc(prog, "uUvCrop"),
            u_flip_y: procs.uniform_loc(prog, "uFlipY"),
            u_alpha: procs.uniform_loc(prog, "uAlpha"),
            u_tex: procs.uniform_loc(prog, "uTex"),
        })
    }
}

#[cfg(target_os = "linux")]
struct VideoOverlay {
    // Dropped first (field order) so `eglDestroyImageKHR` runs strictly before `glDeleteTextures`
    // and before `GlDisplay` tears down `EGLDisplay`.
    stream: mzd_dmabuf_egl::DmabufTextureStream,
    oes_prog: Option<VideoProgram>,
    tex2d_prog: VideoProgram,
    video_tex: c_uint,
    last_reconnect: Option<Instant>,
}

#[cfg(target_os = "linux")]
impl VideoOverlay {
    fn try_new(display: &GlDisplay, procs: &GlProcs) -> Option<Self> {
        if !display.is_gles() {
            return None;
        }
        let egl_dpy = display.egl_display()?;
        let importer = match unsafe { mzd_dmabuf_egl::EglDmabufImporter::for_display(egl_dpy) } {
            Ok(imp) => imp,
            Err(e) => {
                eprintln!("[hello-gles2] DMABUF video import disabled: {e}");
                return None;
            }
        };
        let mut video_tex: c_uint = 0;
        unsafe { (procs.gen_textures)(1, &mut video_tex) };
        let stream = match mzd_dmabuf_egl::DmabufTextureStream::new_disconnected(
            mzd_dmabuf_egl::resolve_video_sock_path(),
            importer,
            video_tex,
        ) {
            Ok(s) => s,
            Err(e) => {
                unsafe { (procs.delete_textures)(1, &video_tex) };
                eprintln!("[hello-gles2] DMABUF stream setup failed: {e}");
                return None;
            }
        };
        let tex2d_prog = match VideoProgram::compile(
            procs,
            mzd_dmabuf_egl::shaders::FULLSCREEN_QUAD_VERT,
            mzd_dmabuf_egl::shaders::TEXTURE_2D_FRAG,
        ) {
            Ok(p) => p,
            Err(e) => {
                drop(stream);
                unsafe { (procs.delete_textures)(1, &video_tex) };
                eprintln!("[hello-gles2] DMABUF 2D shader failed: {e}");
                return None;
            }
        };
        let oes_prog = VideoProgram::compile(
            procs,
            mzd_dmabuf_egl::shaders::FULLSCREEN_QUAD_VERT,
            mzd_dmabuf_egl::shaders::EXTERNAL_OES_FRAG,
        )
        .ok();
        Some(Self {
            stream,
            oes_prog,
            tex2d_prog,
            video_tex,
            last_reconnect: None,
        })
    }
}

/// Owns all GL programs, VBOs, and optional Linux DMABUF stream.
///
/// **Drop contract:** ALWAYS drop `GlRenderer` strictly BEFORE dropping `GlDisplay`!
struct GlRenderer {
    #[cfg(target_os = "linux")]
    video: Option<VideoOverlay>,
    procs: GlProcs,
    dash_prog: c_uint,
    u_time: c_int,
    u_night: c_int,
    u_vol_frac: c_int,
    vbo: c_uint,
}

impl GlRenderer {
    fn new(display: &GlDisplay) -> Result<Self, String> {
        let procs = GlProcs::load(display)?;
        let dash_prog = procs.compile_program(QUAD_VERT, DASH_FRAG)?;
        let u_time = procs.uniform_loc(dash_prog, "uTime");
        let u_night = procs.uniform_loc(dash_prog, "uNight");
        let u_vol_frac = procs.uniform_loc(dash_prog, "uVolFrac");

        // Interleaved fullscreen triangle-strip quad: [pos_x, pos_y, uv_u, uv_v].
        let quad: [c_float; 16] = [
            -1.0, -1.0, 0.0, 0.0, //
            1.0, -1.0, 1.0, 0.0, //
            -1.0, 1.0, 0.0, 1.0, //
            1.0, 1.0, 1.0, 1.0,
        ];
        let mut vbo: c_uint = 0;
        unsafe {
            (procs.gen_buffers)(1, &mut vbo);
            (procs.bind_buffer)(GL_ARRAY_BUFFER, vbo);
            (procs.buffer_data)(
                GL_ARRAY_BUFFER,
                std::mem::size_of_val(&quad) as isize,
                quad.as_ptr() as *const c_void,
                GL_STATIC_DRAW,
            );
        }

        #[cfg(target_os = "linux")]
        let video = VideoOverlay::try_new(display, &procs);

        Ok(Self {
            #[cfg(target_os = "linux")]
            video,
            procs,
            dash_prog,
            u_time,
            u_night,
            u_vol_frac,
            vbo,
        })
    }

    fn draw_frame(&mut self, display: &mut GlDisplay, snap: &MzdStateShm, elapsed_s: f32) {
        let p = self.procs;
        let stride = (4 * std::mem::size_of::<c_float>()) as c_int;
        let uv_off = (2 * std::mem::size_of::<c_float>()) as *const c_void;
        unsafe {
            (p.bind_framebuffer)(GL_FRAMEBUFFER, display.default_framebuffer());
            (p.viewport)(0, 0, display.width() as c_int, display.height() as c_int);
            (p.clear_color)(0.02, 0.03, 0.05, 1.0);
            (p.clear)(GL_COLOR_BUFFER_BIT);
            (p.bind_buffer)(GL_ARRAY_BUFFER, self.vbo);
            (p.enable_vertex_attrib_array)(0);
            (p.vertex_attrib_pointer)(0, 2, GL_FLOAT, 0, stride, ptr::null());
            (p.enable_vertex_attrib_array)(1);
            (p.vertex_attrib_pointer)(1, 2, GL_FLOAT, 0, stride, uv_off);
        }

        #[cfg(target_os = "linux")]
        let mut drew_video = false;
        #[cfg(target_os = "linux")]
        if let Some(video) = self.video.as_mut() {
            let retry_due = match video.last_reconnect {
                None => true,
                Some(t) => t.elapsed() >= Duration::from_millis(500),
            };
            if !video.stream.is_connected() && retry_due {
                video.last_reconnect = Some(Instant::now());
                let _ = video.stream.reconnect();
            }
            if let Ok(Some(frame)) = video.stream.poll_and_bind() {
                let (prog, target) = match frame.texture_target {
                    mzd_dmabuf_egl::TextureTarget::ExternalOes => {
                        (video.oes_prog, mzd_dmabuf_egl::GL_TEXTURE_EXTERNAL_OES)
                    }
                    mzd_dmabuf_egl::TextureTarget::Texture2d => {
                        (Some(video.tex2d_prog), mzd_dmabuf_egl::GL_TEXTURE_2D)
                    }
                };
                if let Some(vp) = prog {
                    // Top-down DMABUF -> bottom-up GL quad (crop-exact on macroblock-padded NV12).
                    let uv = frame.uv_crop_bottom_up();
                    unsafe {
                        (p.use_program)(vp.prog);
                        (p.uniform4f)(vp.u_uv_crop, uv[0], uv[1], uv[2], uv[3]);
                        (p.uniform1f)(vp.u_flip_y, 0.0);
                        (p.uniform1f)(vp.u_alpha, 1.0);
                        (p.active_texture)(GL_TEXTURE0);
                        (p.bind_texture)(target, frame.texture_id);
                        (p.uniform1i)(vp.u_tex, 0);
                        (p.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
                        (p.bind_texture)(target, 0);
                    }
                    drew_video = true;
                }
            }
        }

        #[cfg(target_os = "linux")]
        let draw_dash = !drew_video;
        #[cfg(not(target_os = "linux"))]
        let draw_dash = true;

        if draw_dash {
            let night = if snap.is_night_mode() { 1.0 } else { 0.0 };
            let vol_frac = f32::from(snap.volume) / f32::from(snap.max_volume.max(1));
            unsafe {
                (p.use_program)(self.dash_prog);
                (p.uniform1f)(self.u_time, elapsed_s);
                (p.uniform1f)(self.u_night, night);
                (p.uniform1f)(self.u_vol_frac, vol_frac.clamp(0.0, 1.0));
                (p.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
            }
        }

        if let Err(e) = display.swap_buffers() {
            eprintln!("[hello-gles2] warn: swap_buffers failed: {e}");
        }

        #[cfg(target_os = "linux")]
        if let Some(video) = self.video.as_mut() {
            video.stream.on_post_vsync_swap();
        }
    }
}

impl Drop for GlRenderer {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(video) = self.video.take() {
            // Destroy EGLImageKHR handles BEFORE deleting GL textures or programs!
            let VideoOverlay {
                stream,
                oes_prog,
                tex2d_prog,
                video_tex,
                ..
            } = video;
            drop(stream);
            unsafe {
                (self.procs.delete_textures)(1, &video_tex);
                if let Some(vp) = oes_prog {
                    (self.procs.delete_program)(vp.prog);
                }
                (self.procs.delete_program)(tex2d_prog.prog);
            }
        }
        unsafe {
            (self.procs.delete_program)(self.dash_prog);
            (self.procs.delete_buffers)(1, &self.vbo);
        }
    }
}

fn send_cmd_checked(
    hal: &mut HalClient,
    next_id: &mut u32,
    cmd: HalCommand,
    timeout: Duration,
    pending_events: &mut Vec<HalEvent>,
) -> Result<AckStatus, String> {
    let id = *next_id;
    *next_id = next_id.wrapping_add(1).max(1);
    hal.send_cmd(id, true, cmd)
        .map_err(|e| format!("send_cmd failed: {e}"))?;

    let deadline = Instant::now() + timeout;
    loop {
        while let Some(frame) = hal
            .try_recv()
            .map_err(|e| format!("hal recv failed: {e}"))?
        {
            match frame {
                HalFrame::Ack { id: ack_id, ack } if ack_id == id => return Ok(ack.status),
                HalFrame::Event(ev) => pending_events.push(ev),
                _ => {}
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!("timed out waiting for HAL ack id={id}"));
        }
        let mut pfd = libc::pollfd {
            fd: hal.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rem_ms = (deadline - now).as_millis().min(100) as libc::c_int;
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(format!("poll failed: {}", io::Error::last_os_error()));
        }
    }
}

/// Holds an active `GlRenderer` + `GlDisplay` with enforced teardown order:
/// `GlRenderer` (DMABUF `EGLImageKHR`s + GL textures/programs/VBO) ALWAYS drops before `GlDisplay`.
struct ActiveGl {
    renderer: Option<GlRenderer>,
    display: Option<GlDisplay>,
}

impl ActiveGl {
    fn new(display: GlDisplay) -> Result<Self, String> {
        let renderer = match GlRenderer::new(&display) {
            Ok(r) => r,
            Err(e) => {
                drop(display);
                return Err(e);
            }
        };
        Ok(Self {
            renderer: Some(renderer),
            display: Some(display),
        })
    }

    fn display(&self) -> &GlDisplay {
        self.display.as_ref().expect("ActiveGl display alive")
    }

    fn display_mut(&mut self) -> &mut GlDisplay {
        self.display.as_mut().expect("ActiveGl display alive")
    }

    fn draw_frame(&mut self, snap: &MzdStateShm, elapsed_s: f32) {
        if let (Some(renderer), Some(display)) = (self.renderer.as_mut(), self.display.as_mut()) {
            renderer.draw_frame(display, snap, elapsed_s);
        }
    }
}

impl Drop for ActiveGl {
    fn drop(&mut self) {
        // Strict drop order: destroy DMABUF EGLImages + GL programs/VBO BEFORE tearing down GlDisplay.
        drop(self.renderer.take());
        drop(self.display.take());
    }
}

impl DrmMasterControl for ActiveGl {
    fn is_master(&self) -> bool {
        self.display().is_master()
    }

    fn drop_master(&mut self) -> Result<(), DisplayError> {
        self.display_mut().drop_master()
    }

    fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        self.display_mut().reclaim_master()
    }
}

fn run_guest_with_display(run_dir: &Path, display: GlDisplay) -> Result<(), String> {
    let shm = StateShmReader::open(&endpoint_path(run_dir, STATE_SHM_FILE))
        .map_err(|e| format!("open state.shm failed: {e}"))?;
    let snap = shm
        .try_read()
        .ok_or_else(|| "state.shm header invalid or uninitialized".to_string())?;
    let mut input = InputClient::connect(&endpoint_path(run_dir, INPUT_SOCK_FILE))
        .map_err(|e| format!("connect input.sock failed: {e}"))?;
    let mut hal = HalClient::connect(&endpoint_path(run_dir, HAL_SOCK_FILE))
        .map_err(|e| format!("connect hal.sock failed: {e}"))?;
    hal.set_nonblocking(true)
        .map_err(|e| format!("hal nonblocking failed: {e}"))?;

    // `GlDisplay::open()` truthfully probes kernel DRM master (`is_master() == false` if `mzdd`
    // currently holds `DRM_FAILOVER`). `CooperativeDrmYield::for_startup()` automatically handles
    // normal boot, cold-boot Reverse, and startup `BootPrompt`/`CrashLoopBanner` takeover!
    let mut gl = ActiveGl::new(display)?;
    let mut drm_yield = CooperativeDrmYield::for_startup(&snap, &gl);
    let mut next_id = 1u32;
    let ack_timeout = Duration::from_secs(2);
    let mut pending_events: Vec<HalEvent> = Vec::new();

    let started = Instant::now();
    let mut brightness = if snap.backlight_pct > 0 {
        snap.backlight_pct
    } else {
        70
    };

    // Render Frame 0 (when DRM master is held) before announcing CmdGuestReady { caps: 0 }.
    if !drm_yield.is_yielded() {
        let cur = shm.try_read().unwrap_or(snap);
        gl.draw_frame(&cur, 0.0);
    }
    let ready = send_cmd_checked(
        &mut hal,
        &mut next_id,
        HalCommand::GuestReady { caps: 0 },
        ack_timeout,
        &mut pending_events,
    )?;
    if ready != AckStatus::Ok {
        return Err(format!("CmdGuestReady rejected: {ready:?}"));
    }

    let mut last_snap = snap;
    let mut result = Ok(());
    'main: while !STOP.load(Ordering::SeqCst) {
        // Process any events buffered during startup ACK waits (never drop YieldDrmMaster / Shutdown).
        for ev in pending_events.drain(..) {
            match ev {
                HalEvent::YieldDrmMaster { .. } => {
                    let id = next_id;
                    next_id = next_id.wrapping_add(1).max(1);
                    let _ = drm_yield.on_yield_requested(&mut gl, &hal, id);
                }
                HalEvent::ShutdownRequested { .. } => {
                    let _ = hal.send_cmd(next_id, true, HalCommand::PowerdownReady);
                    break 'main;
                }
                _ => {}
            }
        }

        if let Some(live) = shm.try_read() {
            last_snap = live;
        }
        match drm_yield.poll_reclaim(&last_snap, &mut gl, &hal, next_id) {
            Ok(true) => next_id = next_id.wrapping_add(1).max(1),
            Ok(false) => {}
            Err(e) => eprintln!("[hello-gles2] warn: drm reclaim tick failed: {e}"),
        }

        loop {
            match input.try_recv() {
                Ok(Some(ev)) => {
                    if InputKind::try_from(ev.kind) == Ok(InputKind::Rotary)
                        && RotaryId::try_from(ev.code) == Ok(RotaryId::Commander)
                        && !last_snap.is_reverse()
                    {
                        brightness =
                            (i32::from(brightness) + i32::from(ev.x) * 5).clamp(10, 100) as u8;
                        let id = next_id;
                        next_id = next_id.wrapping_add(1).max(1);
                        let _ = hal.send_cmd(
                            id,
                            false,
                            HalCommand::SetBrightness {
                                percent: brightness,
                            },
                        );
                    }
                }
                Ok(None) => break,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break 'main,
                Err(e) => {
                    result = Err(format!("input.sock read failed: {e}"));
                    break 'main;
                }
            }
        }

        loop {
            match hal.try_recv() {
                Ok(Some(HalFrame::Ack { id, ack })) => {
                    let _ = drm_yield.on_ack(id, &ack, &mut gl);
                }
                Ok(Some(HalFrame::Event(HalEvent::YieldDrmMaster { .. }))) => {
                    let id = next_id;
                    next_id = next_id.wrapping_add(1).max(1);
                    let _ = drm_yield.on_yield_requested(&mut gl, &hal, id);
                }
                Ok(Some(HalFrame::Event(HalEvent::ShutdownRequested { .. }))) => {
                    let _ = hal.send_cmd(next_id, true, HalCommand::PowerdownReady);
                    break 'main;
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    break 'main;
                }
                Err(e) => {
                    result = Err(format!("hal.sock decode failed: {e}"));
                    break 'main;
                }
            }
        }

        if !drm_yield.is_yielded() && !last_snap.is_drm_failover() {
            gl.draw_frame(&last_snap, started.elapsed().as_secs_f32());
        }

        let mut pfds = [
            libc::pollfd {
                fd: input.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: hal.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, 16) };
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            result = Err(format!("poll failed: {}", io::Error::last_os_error()));
            break 'main;
        }
    }

    drop(gl);
    result
}

fn main() -> ExitCode {
    install_signals();
    let mut run_dir: Option<PathBuf> = None;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run-dir" => {
                if let Some(v) = args.get(i + 1) {
                    run_dir = Some(PathBuf::from(v));
                    i += 2;
                } else {
                    eprintln!("error: missing value for --run-dir");
                    return ExitCode::from(2);
                }
            }
            "-h" | "--help" => {
                println!("Usage: hello-gles2 [--run-dir <DIR>]");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("error: unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let display = match GlDisplay::open() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: GlDisplay::open failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    let dir = run_dir.unwrap_or_else(runtime_dir);
    match run_guest_with_display(&dir, display) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_display::GlConfig;
    use mzd_protocol::{
        DisplayShmHost, DrmYieldReason, HalAck, HalServer, InputServer, MzdFlags, ShutdownReason,
        StateShmWriter, StateSnapshot, DISPLAY_SHM_FILE, DISPLAY_SHM_PIXEL_COUNT,
    };
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("hello-gles2-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Probe offscreen GL availability before spawning mock server threads.
    /// On headless Linux CI / Docker containers without `libEGL.so.1`, `GlDisplay::open_sim_shm`
    /// returns `DisplayError::LibraryLoad`; skip cleanly (matching `mzd-display` tests).
    fn require_sim_gl_or_skip(dir: &Path) -> bool {
        let probe_path = endpoint_path(dir, "probe-display.shm");
        let _host = DisplayShmHost::create(&probe_path).unwrap();
        match GlDisplay::open_sim_shm(&probe_path, GlConfig::default()) {
            Ok(disp) => {
                drop(disp);
                let _ = std::fs::remove_file(&probe_path);
                true
            }
            #[cfg(target_os = "linux")]
            Err(DisplayError::LibraryLoad(msg)) => {
                assert!(!msg.is_empty());
                let _ = std::fs::remove_dir_all(dir);
                false
            }
            Err(e) => panic!("GlDisplay::open_sim_shm failed unexpectedly: {e}"),
        }
    }

    #[test]
    fn send_cmd_checked_buffers_interleaved_yield_and_shutdown_events() {
        let dir = temp_dir("pending-ev");
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let srv = HalServer::bind(&hal_path).unwrap();
        let mut cli = HalClient::connect(&hal_path).unwrap();
        cli.set_nonblocking(true).unwrap();
        let peer = srv.accept_nonblocking().unwrap().expect("accepted peer");

        peer.send_event(HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Reverse,
            deadline_ms: 150,
        })
        .unwrap();
        peer.send_event(HalEvent::ShutdownRequested {
            reason: ShutdownReason::AccOff,
            deadline_ms: 250,
        })
        .unwrap();
        peer.send_ack(
            1,
            HalAck {
                status: AckStatus::Ok,
                detail: String::new(),
                persisted: false,
            },
        )
        .unwrap();

        let mut next_id = 1u32;
        let mut pending = Vec::new();
        let status = send_cmd_checked(
            &mut cli,
            &mut next_id,
            HalCommand::GuestReady { caps: 0 },
            Duration::from_secs(1),
            &mut pending,
        )
        .unwrap();
        assert_eq!(status, AckStatus::Ok);
        assert_eq!(pending.len(), 2);
        assert!(matches!(pending[0], HalEvent::YieldDrmMaster { .. }));
        assert!(matches!(pending[1], HalEvent::ShutdownRequested { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gles2_shaders_compile_and_render_day_and_night_frames() {
        let dir = temp_dir("render");
        if !require_sim_gl_or_skip(&dir) {
            return;
        }
        let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);
        let disp_host = DisplayShmHost::create(&disp_path).unwrap();
        let mut display = GlDisplay::open_sim_shm(&disp_path, GlConfig::default())
            .expect("GlDisplay::open_sim_shm should succeed on macOS/Linux");
        let mut renderer = GlRenderer::new(&display).expect("GL shader compile/link must succeed");

        let day = MzdStateShm {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
            volume: 32,
            max_volume: 63,
            ..MzdStateShm::default()
        };
        renderer.draw_frame(&mut display, &day, 0.5);
        let mut day_px = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        let seq1 = disp_host
            .read_latest_xrgb(&mut day_px)
            .expect("day frame must present");
        assert!(seq1 >= 2);
        assert!(
            day_px.iter().any(|&p| p != 0),
            "day frame must be non-black"
        );

        let night = MzdStateShm {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::NIGHT_MODE,
            volume: 16,
            max_volume: 63,
            ..MzdStateShm::default()
        };
        renderer.draw_frame(&mut display, &night, 1.5);
        let mut night_px = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        let seq2 = disp_host
            .read_latest_xrgb(&mut night_px)
            .expect("night frame must present");
        assert!(seq2 > seq1);
        assert_ne!(day_px, night_px, "day and night shader frames must differ");

        drop(renderer);
        drop(display);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gles2_starter_e2e_yield_reclaim_and_shutdown() {
        let dir = temp_dir("e2e");
        if !require_sim_gl_or_skip(&dir) {
            return;
        }
        let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
        let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);

        let initial = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
            backlight_pct: 70,
            volume: 24,
            max_volume: 63,
            ..StateSnapshot::default()
        };
        let mut shm_writer = StateShmWriter::create(&shm_path, &initial).unwrap();
        let disp_host = DisplayShmHost::create(&disp_path).unwrap();
        let mut inp_srv = InputServer::bind(&inp_path).unwrap();
        let hal_srv = HalServer::bind(&hal_path).unwrap();

        let display = GlDisplay::open_sim_shm(&disp_path, GlConfig::default())
            .expect("GlDisplay::open_sim_shm");

        let srv_handle = thread::spawn(move || {
            while inp_srv.accept_ready() == 0 {
                thread::sleep(Duration::from_millis(2));
            }
            let mut hal_conn = loop {
                if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };

            let ok = HalAck {
                status: AckStatus::Ok,
                detail: String::new(),
                persisted: false,
            };

            // 1. Wait for CmdGuestReady { caps: 0 }.
            let ready = loop {
                if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap()
                {
                    if want_ack {
                        hal_conn.send_ack(id, ok.clone()).unwrap();
                    }
                    break cmd;
                }
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(ready, HalCommand::GuestReady { caps: 0 });

            // 2. Request cooperative Reverse DRM yield -> expect CmdDrmYielded.
            let mut rev = initial;
            rev.flags |= MzdFlags::REVERSE_ACTIVE;
            shm_writer.publish(&rev);
            hal_conn
                .send_event(HalEvent::YieldDrmMaster {
                    reason: DrmYieldReason::Reverse,
                    deadline_ms: 150,
                })
                .unwrap();
            let yielded = loop {
                if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap()
                {
                    rev.flags |= MzdFlags::DRM_FAILOVER;
                    shm_writer.publish(&rev);
                    if want_ack {
                        hal_conn.send_ack(id, ok.clone()).unwrap();
                    }
                    break cmd;
                }
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(yielded, HalCommand::DrmYielded);

            // 3. Exit Reverse -> expect CmdClaimDrmMaster.
            shm_writer.publish(&initial);
            let claimed = loop {
                if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap()
                {
                    if want_ack {
                        hal_conn.send_ack(id, ok.clone()).unwrap();
                    }
                    break cmd;
                }
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(claimed, HalCommand::ClaimDrmMaster);

            // 4. Clean ACC-OFF shutdown -> expect CmdPowerdownReady.
            hal_conn
                .send_event(HalEvent::ShutdownRequested {
                    reason: ShutdownReason::AccOff,
                    deadline_ms: 250,
                })
                .unwrap();
            let powerdown = loop {
                if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                    break cmd;
                }
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(powerdown, HalCommand::PowerdownReady);
        });

        run_guest_with_display(&dir, display).expect("hello-gles2 must exit cleanly");
        srv_handle.join().unwrap();

        let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        assert!(disp_host.read_latest_xrgb(&mut frame).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gles2_cold_boot_reverse_waits_and_reclaims_master_via_for_startup() {
        let dir = temp_dir("cold-boot-rev");
        if !require_sim_gl_or_skip(&dir) {
            return;
        }
        let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
        let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);

        let rev_boot = StateSnapshot {
            flags: MzdFlags::ACC_ON
                | MzdFlags::HAL_READY
                | MzdFlags::REVERSE_ACTIVE
                | MzdFlags::DRM_FAILOVER,
            backlight_pct: 70,
            volume: 20,
            max_volume: 63,
            ..StateSnapshot::default()
        };
        let cleared = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
            backlight_pct: 70,
            volume: 20,
            max_volume: 63,
            ..StateSnapshot::default()
        };
        let mut shm_writer = StateShmWriter::create(&shm_path, &rev_boot).unwrap();
        let disp_host = DisplayShmHost::create(&disp_path).unwrap();
        let mut inp_srv = InputServer::bind(&inp_path).unwrap();
        let hal_srv = HalServer::bind(&hal_path).unwrap();

        // Simulate opening DRM while `mzdd` holds DRM master (`master_held == false`).
        let mut display = GlDisplay::open_sim_shm(&disp_path, GlConfig::default()).unwrap();
        display.drop_master().unwrap();
        assert!(!display.is_master());

        let disp_path_srv = disp_path.clone();
        let srv_handle = thread::spawn(move || {
            let ro_disp = DisplayShmHost::open_readonly(&disp_path_srv).unwrap();
            while inp_srv.accept_ready() == 0 {
                thread::sleep(Duration::from_millis(2));
            }
            let mut hal_conn = loop {
                if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };
            let ok = HalAck {
                status: AckStatus::Ok,
                detail: String::new(),
                persisted: false,
            };

            // 1. Guest sends CmdGuestReady without presenting frames while Reverse failover holds.
            let ready = loop {
                if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap()
                {
                    if want_ack {
                        hal_conn.send_ack(id, ok.clone()).unwrap();
                    }
                    break cmd;
                }
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(ready, HalCommand::GuestReady { caps: 0 });
            thread::sleep(Duration::from_millis(40));
            assert_eq!(
                ro_disp.current_seq(),
                0,
                "hello-gles2 must not present frames while cold-boot Reverse failover holds"
            );

            // 2. Exit Reverse & clear DRM_FAILOVER -> Guest sends CmdClaimDrmMaster & reclaims master!
            shm_writer.publish(&cleared);
            let claimed = loop {
                if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap()
                {
                    if want_ack {
                        hal_conn.send_ack(id, ok.clone()).unwrap();
                    }
                    break cmd;
                }
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(claimed, HalCommand::ClaimDrmMaster);

            // 3. After ACK Ok -> reclaim_master() restores master and presents live GL frames!
            let deadline = Instant::now() + Duration::from_secs(2);
            while ro_disp.current_seq() < 2 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(
                ro_disp.current_seq() >= 2,
                "hello-gles2 must render after reclaiming DRM master"
            );

            // 4. Clean ACC-OFF shutdown.
            hal_conn
                .send_event(HalEvent::ShutdownRequested {
                    reason: ShutdownReason::AccOff,
                    deadline_ms: 250,
                })
                .unwrap();
            let powerdown = loop {
                if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                    break cmd;
                }
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(powerdown, HalCommand::PowerdownReady);
        });

        run_guest_with_display(&dir, display)
            .expect("hello-gles2 cold-boot reverse lifecycle must succeed");
        srv_handle.join().unwrap();

        let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        assert!(disp_host.read_latest_xrgb(&mut frame).is_some());
        assert!(frame.iter().any(|&p| p != 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gles2_startup_non_reverse_failover_claims_and_reclaims_master() {
        let dir = temp_dir("startup-failover");
        if !require_sim_gl_or_skip(&dir) {
            return;
        }
        let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
        let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);

        let failover_boot = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::DRM_FAILOVER,
            backlight_pct: 70,
            volume: 20,
            max_volume: 63,
            ..StateSnapshot::default()
        };
        let cleared = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
            backlight_pct: 70,
            volume: 20,
            max_volume: 63,
            ..StateSnapshot::default()
        };
        let mut shm_writer = StateShmWriter::create(&shm_path, &failover_boot).unwrap();
        let disp_host = DisplayShmHost::create(&disp_path).unwrap();
        let mut inp_srv = InputServer::bind(&inp_path).unwrap();
        let hal_srv = HalServer::bind(&hal_path).unwrap();

        let mut display = GlDisplay::open_sim_shm(&disp_path, GlConfig::default()).unwrap();
        display.drop_master().unwrap();
        assert!(!display.is_master());

        let disp_path_srv = disp_path.clone();
        let srv_handle = thread::spawn(move || {
            let ro_disp = DisplayShmHost::open_readonly(&disp_path_srv).unwrap();
            while inp_srv.accept_ready() == 0 {
                thread::sleep(Duration::from_millis(2));
            }
            let mut hal_conn = loop {
                if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };
            let ok = HalAck {
                status: AckStatus::Ok,
                detail: String::new(),
                persisted: false,
            };

            // 1. Guest sends CmdGuestReady (yielding while BootPrompt/CrashLoop failover holds).
            let ready = loop {
                if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap()
                {
                    if want_ack {
                        hal_conn.send_ack(id, ok.clone()).unwrap();
                    }
                    break cmd;
                }
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(ready, HalCommand::GuestReady { caps: 0 });

            // 2. First poll_reclaim tick immediately sends CmdClaimDrmMaster for non-Reverse failover!
            let claim = loop {
                if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap()
                {
                    shm_writer.publish(&cleared);
                    if want_ack {
                        hal_conn.send_ack(id, ok.clone()).unwrap();
                    }
                    break cmd;
                }
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(claim, HalCommand::ClaimDrmMaster);

            let deadline = Instant::now() + Duration::from_secs(2);
            while ro_disp.current_seq() < 2 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(
                ro_disp.current_seq() >= 2,
                "hello-gles2 must render after reclaiming from non-Reverse failover"
            );

            // 3. Shutdown cleanly.
            hal_conn
                .send_event(HalEvent::ShutdownRequested {
                    reason: ShutdownReason::AccOff,
                    deadline_ms: 250,
                })
                .unwrap();
            let third = loop {
                if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                    break cmd;
                }
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(third, HalCommand::PowerdownReady);
        });

        run_guest_with_display(&dir, display)
            .expect("hello-gles2 non-reverse startup failover claim must succeed");
        srv_handle.join().unwrap();

        let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        assert!(disp_host.read_latest_xrgb(&mut frame).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
