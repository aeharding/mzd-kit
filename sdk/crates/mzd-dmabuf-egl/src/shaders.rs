// SPDX-License-Identifier: GPL-3.0-or-later
//! Vivante GC2000-verified GLSL ES 1.00 reference shaders for zero-copy DMABUF textures.
//!
//! All shaders obey every GC2000 / Etnaviv hardware constraint enforced by `mzd-check glsl` and
//! `scripts/check-safety-invariants.sh`:
//! - Strict GLSL ES 1.00 (`#version 100` omitted / implicit; zero `#version 300 es`)
//! - Explicit `precision` qualifiers in fragment shaders
//! - `#extension GL_OES_EGL_image_external : require` strictly paired with `samplerExternalOES`
//! - Zero `OES_standard_derivatives` (`fwidth`/`dFdx`/`dFdy`), zero `pow()`, zero inverted
//!   `smoothstep()`, and minimal varying/uniform footprint (`1` varying, `1` sampler).

/// Minimal GLSL ES 1.00 vertex shader mapping a quad (`aPos` in clip space, `aUv` in `0..1`)
/// with an optional normalized crop uniform `uUvCrop = vec4(u0, v0, uScale, vScale)`.
///
/// **Orientation note:** CODA960 (`NV12`/`YU12`) and IPU2 (`RG16`) DMABUF frames are top-down
/// (`v = 0.0` is row 0 at the top). Because [`EXTERNAL_OES_FRAG`] and [`TEXTURE_2D_FRAG`] apply
/// `uFlipY` *after* `uUvCrop`, standard bottom-up OpenGL quads (`aUv.y = 1.0` at screen top)
/// MUST pass [`crate::BoundTextureFrame::uv_crop_bottom_up`] as `uUvCrop` with `uFlipY = 0.0` so
/// macroblock-padded buffers (e.g. `800×480` inside `800×496`) never sample bottom padding rows.
pub const FULLSCREEN_QUAD_VERT: &str = r#"
attribute vec2 aPos;
attribute vec2 aUv;
uniform vec4 uUvCrop;
varying vec2 vUv;

void main() {
    vUv = uUvCrop.xy + aUv * uUvCrop.zw;
    gl_Position = vec4(aPos, 0.0, 1.0);
}
"#;

/// GLSL ES 1.00 fragment shader for multi-planar `NV12` / `YU12` DMABUF textures bound to
/// `GL_TEXTURE_EXTERNAL_OES` (e.g. `/run/mzd/video.sock` CODA960 H.264 output).
///
/// Set `uAlpha = 1.0` for opaque presentation. Because `uFlipY` is applied *after* `uUvCrop`,
/// pass [`crate::BoundTextureFrame::uv_crop_bottom_up`] with `uFlipY = 0.0` on standard bottom-up
/// OpenGL quads (only use `uFlipY = 1.0` on uncropped `0..1` full-surface quads).
pub const EXTERNAL_OES_FRAG: &str = r#"
#extension GL_OES_EGL_image_external : require
#ifdef GL_ES
#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif
#endif

varying vec2 vUv;
uniform samplerExternalOES uTex;
uniform float uFlipY;
uniform float uAlpha;

void main() {
    vec2 uv = vec2(vUv.x, mix(vUv.y, 1.0 - vUv.y, uFlipY));
    vec3 rgb = texture2D(uTex, uv).rgb;
    float a = clamp(uAlpha, 0.0, 1.0);
    gl_FragColor = vec4(rgb * a, a);
}
"#;

/// GLSL ES 1.00 fragment shader for 1-plane packed `DRM_FORMAT_RGB565` (`'RG16'`) DMABUF
/// textures bound to `GL_TEXTURE_2D` (e.g. `/run/mzd/camera.sock` IPU2 IC Reverse camera).
///
/// Pass [`crate::BoundTextureFrame::uv_crop_bottom_up`] with `uFlipY = 0.0` on standard bottom-up
/// OpenGL quads so cropped surfaces preserve their exact active window.
pub const TEXTURE_2D_FRAG: &str = r#"
#ifdef GL_ES
#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif
#endif

varying vec2 vUv;
uniform sampler2D uTex;
uniform float uFlipY;
uniform float uAlpha;

void main() {
    vec2 uv = vec2(vUv.x, mix(vUv.y, 1.0 - vUv.y, uFlipY));
    vec3 rgb = texture2D(uTex, uv).rgb;
    float a = clamp(uAlpha, 0.0, 1.0);
    gl_FragColor = vec4(rgb * a, a);
}
"#;
