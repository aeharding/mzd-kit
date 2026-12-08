// SPDX-License-Identifier: GPL-3.0-or-later
//! GLSL ES 1.00 / Vivante GC2000 static shader conformance checker.
//!
//! Enforces every Vivante GC2000 hardware constraint:
//! - `#version 100` (or omitted); rejects `#version 300 es` / desktop GLSL
//! - Explicit `precision` qualifier in fragment shaders
//! - `#extension GL_OES_EGL_image_external` when using `samplerExternalOES`
//! - Zero `OES_standard_derivatives` / `fwidth` / `dFdx` / `dFdy`
//! - Zero `pow(` (UB on GC2000 for `x <= 0`)
//! - Zero inverted `smoothstep(edge0, edge1, ...)` (`edge0 >= edge1`)
//! - GC2000 resource limits: `<= 8` varyings, `<= 8` fragment samplers,
//!   `<= 128` vertex / `<= 64` fragment uniform vectors.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;

/// Vivante GC2000 hardware resource ceilings.
pub const GC2000_MAX_VARYINGS: usize = 8;
pub const GC2000_MAX_FRAG_SAMPLERS: usize = 8;
pub const GC2000_MAX_VERT_UNIFORM_VECS: usize = 128;
pub const GC2000_MAX_FRAG_UNIFORM_VECS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlslCheckReport {
    pub shaders_checked: usize,
    pub violations: Vec<String>,
}

impl GlslCheckReport {
    pub fn is_ok(&self) -> bool {
        self.violations.is_empty()
    }
}

fn strip_glsl_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut in_block = false;
    let mut in_line = false;
    while i < bytes.len() {
        let ch = bytes[i];
        let nxt = bytes.get(i + 1).copied().unwrap_or(0);
        if in_block {
            if ch == b'*' && nxt == b'/' {
                in_block = false;
                i += 2;
                continue;
            }
            if ch == b'\n' {
                out.push('\n');
            }
            i += 1;
        } else if in_line {
            if ch == b'\n' {
                in_line = false;
                out.push('\n');
            }
            i += 1;
        } else if ch == b'/' && nxt == b'*' {
            in_block = true;
            i += 2;
        } else if ch == b'/' && nxt == b'/' {
            in_line = true;
            i += 2;
        } else {
            out.push(ch as char);
            i += 1;
        }
    }
    out
}

fn contains_ident_call(line: &str, ident: &str) -> bool {
    let mut start = 0usize;
    while let Some(rel) = line[start..].find(ident) {
        let pos = start + rel;
        let prev_ok = pos == 0
            || !line.as_bytes()[pos - 1].is_ascii_alphanumeric()
                && line.as_bytes()[pos - 1] != b'_';
        let after = line[pos + ident.len()..].trim_start();
        if prev_ok && after.starts_with('(') {
            return true;
        }
        start = pos + ident.len();
    }
    false
}

fn uniform_vec_slots(decl_line: &str) -> usize {
    let mut mult = 1usize;
    if let Some(lb) = decl_line.find('[')
        && let Some(rb) = decl_line[lb + 1..].find(']')
        && let Ok(n) = decl_line[lb + 1..lb + 1 + rb].trim().parse::<usize>()
    {
        mult = n.max(1);
    }
    let tokens: Vec<&str> = decl_line.split_whitespace().collect();
    for tok in tokens {
        match tok {
            "mat4" => return 4 * mult,
            "mat3" => return 3 * mult,
            "mat2" => return 2 * mult,
            "float" | "int" | "bool" | "vec2" | "vec3" | "vec4" | "ivec2" | "ivec3" | "ivec4"
            | "bvec2" | "bvec3" | "bvec4" => return mult,
            _ => {}
        }
    }
    0
}

fn check_smoothstep_line(line: &str, label: &str, ln: usize, violations: &mut Vec<String>) {
    let mut rest = line;
    while let Some(idx) = rest.find("smoothstep") {
        let after = rest[idx + "smoothstep".len()..].trim_start();
        if !after.starts_with('(') {
            rest = &rest[idx + "smoothstep".len()..];
            continue;
        }
        let inner = &after[1..];
        let mut parts = inner.split(',');
        if let (Some(a_raw), Some(b_raw)) = (parts.next(), parts.next())
            && let (Ok(a), Ok(b)) = (a_raw.trim().parse::<f64>(), b_raw.trim().parse::<f64>())
            && a >= b
        {
            violations.push(format!(
                "{label}:{ln}: inverted smoothstep({}, {}, ...) violates GLSL ES 1.00 §8.3",
                a_raw.trim(),
                b_raw.trim()
            ));
        }
        rest = inner;
    }
}

/// Validate a single GLSL ES 1.00 shader source body.
pub fn check_glsl_shader(label: &str, raw_src: &str) -> GlslCheckReport {
    let clean = strip_glsl_comments(raw_src);
    let mut violations = Vec::new();
    let is_vert = clean.contains("gl_Position");
    let has_version = clean.lines().any(|l| l.trim().starts_with("#version"));
    let has_main = clean.contains("void main");
    let has_out_vec4 = clean.lines().any(|l| {
        let t = l.trim();
        (t.starts_with("out ") || t.contains(" out ")) && t.contains("vec4")
    });
    let is_frag = clean.contains("gl_FragColor") || (!is_vert && has_out_vec4);
    let looks_like_shader = is_frag
        || is_vert
        || has_version
        || (has_main
            && (clean.contains("precision ")
                || clean.contains("uniform ")
                || clean.contains("varying ")
                || clean.contains("attribute ")
                || clean.contains("layout(")
                || clean.contains("layout (")));
    if !looks_like_shader {
        return GlslCheckReport {
            shaders_checked: 0,
            violations,
        };
    }

    if clean.contains("samplerExternalOES") {
        let has_ext = clean.lines().any(|l| {
            let t = l.trim();
            t.starts_with("#extension")
                && t.contains("GL_OES_EGL_image_external")
                && (t.contains("require") || t.contains("enable"))
        });
        if !has_ext {
            violations.push(format!(
                "{label}: samplerExternalOES used without `#extension GL_OES_EGL_image_external : require`"
            ));
        }
    }

    if is_frag {
        let has_prec = clean.lines().any(|l| {
            let t = l.trim();
            t.starts_with("precision ") && t.contains("float")
        });
        if !has_prec {
            violations.push(format!(
                "{label}: fragment shader missing explicit `precision mediump/highp float;` (required by GLSL ES 1.00)"
            ));
        }
    }

    let mut varyings = 0usize;
    let mut samplers = 0usize;
    let mut uniform_vecs = 0usize;

    for (idx, raw_line) in clean.lines().enumerate() {
        let ln = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#version") {
            let ver = rest.trim();
            if ver != "100" {
                violations.push(format!(
                    "{label}:{ln}: non-GLSL-ES-1.00 `#version {ver}` (GC2000 requires `#version 100` or omitted)"
                ));
            }
        }
        if line.contains("OES_standard_derivatives") {
            violations.push(format!(
                "{label}:{ln}: forbidden OES_standard_derivatives (unsupported on Vivante GC2000)"
            ));
        }
        for deriv in ["fwidth", "dFdx", "dFdy"] {
            if contains_ident_call(line, deriv) {
                violations.push(format!(
                    "{label}:{ln}: forbidden derivative builtin `{deriv}()` (unsupported on GC2000)"
                ));
            }
        }
        if contains_ident_call(line, "layout") {
            violations.push(format!(
                "{label}:{ln}: forbidden GLSL ES 3.00 `layout(...)` qualifier (Vivante GC2000 requires GLSL ES 1.00)"
            ));
        }
        if contains_ident_call(line, "texture") {
            violations.push(format!(
                "{label}:{ln}: forbidden GLSL ES 3.00 `texture()` builtin (use GLSL ES 1.00 `texture2D()`/`textureCube()`)"
            ));
        }
        if contains_ident_call(line, "pow") {
            violations.push(format!(
                "{label}:{ln}: forbidden `pow()` in GLSL ES 1.00 (UB for x<=0 on GC2000; use x*x or exp)"
            ));
        }
        check_smoothstep_line(line, label, ln, &mut violations);

        if line.starts_with("varying ") {
            varyings += 1;
        }
        if line.starts_with("uniform ") {
            if line.contains("sampler2D")
                || line.contains("samplerCube")
                || line.contains("samplerExternalOES")
            {
                samplers += 1;
            } else {
                uniform_vecs += uniform_vec_slots(line);
            }
        }
    }

    if varyings > GC2000_MAX_VARYINGS {
        violations.push(format!(
            "{label}: {varyings} varyings exceed Vivante GC2000 ceiling ({GC2000_MAX_VARYINGS})"
        ));
    }
    if is_frag && samplers > GC2000_MAX_FRAG_SAMPLERS {
        violations.push(format!(
            "{label}: {samplers} fragment samplers exceed Vivante GC2000 ceiling ({GC2000_MAX_FRAG_SAMPLERS})"
        ));
    }
    let max_u = if is_frag {
        GC2000_MAX_FRAG_UNIFORM_VECS
    } else {
        GC2000_MAX_VERT_UNIFORM_VECS
    };
    if uniform_vecs > max_u {
        violations.push(format!(
            "{label}: {uniform_vecs} uniform vectors exceed Vivante GC2000 ceiling ({max_u})"
        ));
    }

    GlslCheckReport {
        shaders_checked: 1,
        violations,
    }
}

/// Extract Rust raw strings (`r#"..."#`) containing GLSL shaders from a `.rs` file and validate them.
pub fn check_glsl_file(path: &Path) -> Result<GlslCheckReport, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "shader target must be a regular non-symlink file: {}",
            path.display()
        ));
    }
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let label = path.display().to_string();
    let is_rs = path.extension().and_then(|s| s.to_str()) == Some("rs");
    if !is_rs {
        return Ok(check_glsl_shader(&label, &text));
    }

    // Minimal Rust raw-string scanner for embedded GLSL shaders (`r#"..."#`).
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut total = GlslCheckReport {
        shaders_checked: 0,
        violations: Vec::new(),
    };
    while i < bytes.len() {
        if bytes[i] == b'r'
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] == b'#' {
                j += 1;
            }
            let hashes = j - (i + 1);
            if j < bytes.len() && bytes[j] == b'"' {
                let start = j + 1;
                let mut k = start;
                while k < bytes.len() {
                    if bytes[k] == b'"' {
                        let mut ok = true;
                        for h in 1..=hashes {
                            if bytes.get(k + h) != Some(&b'#') {
                                ok = false;
                                break;
                            }
                        }
                        if ok {
                            let body = &text[start..k];
                            let sub = check_glsl_shader(&label, body);
                            total.shaders_checked += sub.shaders_checked;
                            total.violations.extend(sub.violations);
                            i = k + 1 + hashes;
                            break;
                        }
                    }
                    k += 1;
                }
                if k >= bytes.len() {
                    break;
                }
                continue;
            }
        }
        i += 1;
    }
    Ok(total)
}
