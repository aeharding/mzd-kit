// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency, deterministic Rust public-API extractor for `docs/RUST_SDK.md`.
//!
//! Parses `sdk/crates/{mzd-protocol,mzd-display,mzd-dmabuf-egl}/src/*.rs` directly and emits
//! compiler-synced Markdown API reference blocks covering every public `const`, `type`, `struct`
//! (with `#[derive(...)]` and public fields & types), `enum` (with `#[derive(...)]` and all
//! variants & fields), `trait`, free `pub fn`, inherent `impl` methods/consts, and key trait impls
//! (`AsRawFd`, `DrmMasterControl`, `TryFrom<...>`, manual `Default`), while preserving
//! `#[cfg(...)]` attributes and first-line `///` doc comments and skipping `#[cfg(test)]`.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

struct CrateSpec {
    crate_name: &'static str,
    src_root: &'static str,
    modules: &'static [(&'static str, &'static str)],
}

const PROTOCOL_SPEC: CrateSpec = CrateSpec {
    crate_name: "mzd_protocol",
    src_root: "sdk/crates/mzd-protocol/src",
    modules: &[
        ("mzd_protocol (crate root)", "lib.rs"),
        ("mzd_protocol::shm", "shm.rs"),
        ("mzd_protocol::input", "input.rs"),
        ("mzd_protocol::hal", "hal.rs"),
        ("mzd_protocol::dmabuf", "dmabuf.rs"),
        ("mzd_protocol::display_shm", "display_shm.rs"),
        ("mzd_protocol::time_helper", "time_helper.rs"),
        ("mzd_protocol::tlv", "tlv.rs"),
        ("mzd_protocol::catalog", "catalog.rs"),
    ],
};

const DISPLAY_SPEC: CrateSpec = CrateSpec {
    crate_name: "mzd_display",
    src_root: "sdk/crates/mzd-display/src",
    modules: &[
        ("mzd_display::display", "display.rs"),
        ("mzd_display::gl", "gl/mod.rs"),
        ("mzd_display::yield_ctrl", "yield_ctrl.rs"),
        ("mzd_display::drm_common", "drm_common.rs"),
        ("mzd_display::error", "error.rs"),
    ],
};

const DMABUF_SPEC: CrateSpec = CrateSpec {
    crate_name: "mzd_dmabuf_egl",
    src_root: "sdk/crates/mzd-dmabuf-egl/src",
    modules: &[
        ("mzd_dmabuf_egl::stream", "stream.rs"),
        ("mzd_dmabuf_egl::egl", "egl.rs"),
        ("mzd_dmabuf_egl::ipc", "ipc.rs"),
        ("mzd_dmabuf_egl::ring", "ring.rs"),
        ("mzd_dmabuf_egl::attribs", "attribs.rs"),
        ("mzd_dmabuf_egl::shaders", "shaders.rs"),
    ],
};

#[derive(Debug, Clone)]
struct PubConst {
    cfgs: Vec<String>,
    doc: Option<String>,
    sig: String,
}

#[derive(Debug, Clone)]
struct PubTypeAlias {
    cfgs: Vec<String>,
    doc: Option<String>,
    sig: String,
}

#[derive(Debug, Clone)]
struct PubFn {
    cfgs: Vec<String>,
    doc: Option<String>,
    sig: String,
}

#[derive(Debug, Clone)]
struct PubItemBlock {
    name: String,
    kind: &'static str,
    cfgs: Vec<String>,
    derives: Vec<String>,
    doc: Option<String>,
    body: String,
    impl_consts: Vec<PubConst>,
    impl_fns: Vec<PubFn>,
    trait_impls: Vec<String>,
}

#[derive(Debug, Default)]
struct ModuleApi {
    consts: Vec<PubConst>,
    types: Vec<PubTypeAlias>,
    items: Vec<PubItemBlock>,
    free_fns: Vec<PubFn>,
    sub_modules: Vec<(String, ModuleApi)>,
}

pub fn render_rust_sdk_protocol_md(repo_root: &Path) -> Result<String, String> {
    render_crate_md(repo_root, &PROTOCOL_SPEC)
}

pub fn render_rust_sdk_display_md(repo_root: &Path) -> Result<String, String> {
    render_crate_md(repo_root, &DISPLAY_SPEC)
}

pub fn render_rust_sdk_dmabuf_md(repo_root: &Path) -> Result<String, String> {
    render_crate_md(repo_root, &DMABUF_SPEC)
}

fn extract_mod_cfgs(lib_src: &str) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut pending_cfgs: Vec<String> = Vec::new();
    for raw in lib_src.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if line.starts_with("#[cfg(") {
            pending_cfgs.push(line.to_string());
            continue;
        }
        if line.starts_with("#[") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("pub mod ") {
            let name = parse_ident(rest.trim_start());
            if !name.is_empty() && !pending_cfgs.is_empty() {
                map.insert(name.to_string(), std::mem::take(&mut pending_cfgs));
                continue;
            }
        }
        pending_cfgs.clear();
    }
    map
}

fn render_crate_md(repo_root: &Path, spec: &CrateSpec) -> Result<String, String> {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "> Extracted directly from `{}/` by `cargo xtask docs`. All primary types and constants are re-exported at the `{}` crate root unless nested under a submodule.",
        spec.src_root, spec.crate_name
    );

    let lib_path = repo_root.join(spec.src_root).join("lib.rs");
    let mod_cfgs = fs::read_to_string(&lib_path)
        .map(|s| extract_mod_cfgs(&s))
        .unwrap_or_default();

    for &(mod_title, rel_file) in spec.modules {
        let full = repo_root.join(spec.src_root).join(rel_file);
        let src = fs::read_to_string(&full)
            .map_err(|e| format!("failed to read {}: {e}", full.display()))?;
        let api = parse_module_api(&src);
        if api.is_empty() {
            continue;
        }
        let _ = writeln!(
            out,
            "\n### `{mod_title}` (`{}/{rel_file}`)\n",
            spec.src_root
        );
        if let Some(short_mod) = mod_title.strip_prefix(&format!("{}::", spec.crate_name)) {
            if let Some(cfgs) = mod_cfgs.get(short_mod) {
                let _ = writeln!(out, "> Gated by `{}`.\n", cfgs.join(" "));
            }
        }
        render_module_body(&mut out, &api);
    }

    Ok(out)
}

impl ModuleApi {
    fn is_empty(&self) -> bool {
        self.consts.is_empty()
            && self.types.is_empty()
            && self.items.is_empty()
            && self.free_fns.is_empty()
            && self.sub_modules.is_empty()
    }
}

fn render_module_body(out: &mut String, api: &ModuleApi) {
    if !api.consts.is_empty() || !api.types.is_empty() {
        out.push_str("```rust\n");
        for c in &api.consts {
            write_doc_and_cfgs(out, "", c.doc.as_deref(), &c.cfgs);
            let _ = writeln!(out, "{}", c.sig);
        }
        for t in &api.types {
            write_doc_and_cfgs(out, "", t.doc.as_deref(), &t.cfgs);
            let _ = writeln!(out, "{}", t.sig);
        }
        out.push_str("```\n\n");
    }

    for item in &api.items {
        let _ = writeln!(out, "#### `{}` ({})\n", item.name, item.kind);
        out.push_str("```rust\n");
        write_doc_and_cfgs(out, "", item.doc.as_deref(), &item.cfgs);
        for derive_attr in &item.derives {
            let _ = writeln!(out, "{derive_attr}");
        }
        out.push_str(&item.body);
        if !item.body.ends_with('\n') {
            out.push('\n');
        }
        if !item.trait_impls.is_empty() {
            for ti in &item.trait_impls {
                let _ = writeln!(out, "// {ti}");
            }
        }
        if !item.impl_consts.is_empty() || !item.impl_fns.is_empty() {
            let _ = writeln!(out, "\nimpl {} {{", item.name);
            for c in &item.impl_consts {
                write_doc_and_cfgs(out, "    ", c.doc.as_deref(), &c.cfgs);
                let _ = writeln!(out, "    {}", c.sig);
            }
            for f in &item.impl_fns {
                write_doc_and_cfgs(out, "    ", f.doc.as_deref(), &f.cfgs);
                let _ = writeln!(out, "    {};", f.sig);
            }
            out.push_str("}\n");
        }
        out.push_str("```\n\n");
    }

    if !api.free_fns.is_empty() {
        out.push_str("#### Free Functions\n\n```rust\n");
        for f in &api.free_fns {
            write_doc_and_cfgs(out, "", f.doc.as_deref(), &f.cfgs);
            let _ = writeln!(out, "{};", f.sig);
        }
        out.push_str("```\n\n");
    }

    for (sub_name, sub_api) in &api.sub_modules {
        if sub_api.is_empty() {
            continue;
        }
        let _ = writeln!(out, "#### Submodule `pub mod {sub_name}`\n");
        render_module_body(out, sub_api);
    }
}

fn write_doc_and_cfgs(out: &mut String, indent: &str, doc: Option<&str>, cfgs: &[String]) {
    if let Some(d) = doc {
        let _ = writeln!(out, "{indent}/// {d}");
    }
    for cfg in cfgs {
        let _ = writeln!(out, "{indent}{cfg}");
    }
}

// ── Deterministic Lexical Scanner for Rust Items ─────────────────────────────

#[derive(Default)]
struct PendingMeta {
    doc_first_line: Option<String>,
    cfgs: Vec<String>,
    derives: Vec<String>,
    is_cfg_test: bool,
}

impl PendingMeta {
    fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    fn clear(&mut self) {
        self.doc_first_line = None;
        self.cfgs.clear();
        self.derives.clear();
        self.is_cfg_test = false;
    }

    fn push_doc(&mut self, line: &str) {
        if self.doc_first_line.is_some() {
            return;
        }
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            self.doc_first_line = Some(trimmed.to_string());
        }
    }

    fn push_attr(&mut self, attr: &str) {
        let compact = collapse_ws(attr);
        if compact.contains("cfg(test)") {
            self.is_cfg_test = true;
            return;
        }
        if compact.starts_with("#[cfg(") {
            self.cfgs.push(compact);
        } else if compact.starts_with("#[derive(") {
            self.derives.push(compact);
        }
    }
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out.replace("( ", "(")
        .replace(", )", ")")
        .replace(" )", ")")
        .replace(", }", " }")
}

/// Skip whitespace & non-doc comments starting at `pos`, returning new byte offset.
fn skip_ws_and_plain_comments(src: &str, mut pos: usize) -> usize {
    let bytes = src.as_bytes();
    while pos < bytes.len() {
        if bytes[pos].is_ascii_whitespace() {
            pos += 1;
            continue;
        }
        if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'/') {
            // Keep outer doc comments (`///` except `////`) for metadata parser.
            let is_outer_doc =
                bytes.get(pos + 2) == Some(&b'/') && bytes.get(pos + 3) != Some(&b'/');
            if is_outer_doc {
                break;
            }
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'*') {
            pos = skip_block_comment(bytes, pos);
            continue;
        }
        break;
    }
    pos
}

fn skip_block_comment(bytes: &[u8], mut pos: usize) -> usize {
    pos += 2;
    let mut depth = 1usize;
    while pos + 1 < bytes.len() && depth > 0 {
        if bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
            depth += 1;
            pos += 2;
        } else if bytes[pos] == b'*' && bytes[pos + 1] == b'/' {
            depth -= 1;
            pos += 2;
        } else {
            pos += 1;
        }
    }
    pos
}

/// Advance past a Rust string literal (`"..."` or `r#*"..."#*`), char literal, or comment.
/// Returns `Some(next_pos)` if `bytes[pos]` started one of these, otherwise `None`.
fn skip_literal_or_comment(bytes: &[u8], pos: usize) -> Option<usize> {
    if pos >= bytes.len() {
        return None;
    }
    // Line comment
    if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'/') {
        let mut p = pos + 2;
        while p < bytes.len() && bytes[p] != b'\n' {
            p += 1;
        }
        return Some(p);
    }
    // Block comment
    if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'*') {
        return Some(skip_block_comment(bytes, pos));
    }
    // Raw string `r"..."`, `r#"..."#`, `br#"..."#`
    let raw_start = if bytes[pos] == b'r' {
        Some(pos + 1)
    } else if bytes[pos] == b'b' && bytes.get(pos + 1) == Some(&b'r') {
        Some(pos + 2)
    } else {
        None
    };
    if let Some(mut p) = raw_start {
        let mut hashes = 0usize;
        while p < bytes.len() && bytes[p] == b'#' {
            hashes += 1;
            p += 1;
        }
        if bytes.get(p) == Some(&b'"') {
            p += 1;
            while p < bytes.len() {
                if bytes[p] == b'"' {
                    let mut close_h = 0usize;
                    while close_h < hashes && bytes.get(p + 1 + close_h) == Some(&b'#') {
                        close_h += 1;
                    }
                    if close_h == hashes {
                        return Some(p + 1 + hashes);
                    }
                }
                p += 1;
            }
            return Some(bytes.len());
        }
    }
    // Regular string `"..."` or byte string `b"..."`
    let str_start = if bytes[pos] == b'"' {
        Some(pos + 1)
    } else if bytes[pos] == b'b' && bytes.get(pos + 1) == Some(&b'"') {
        Some(pos + 2)
    } else {
        None
    };
    if let Some(mut p) = str_start {
        while p < bytes.len() {
            if bytes[p] == b'\\' {
                p += 2;
                continue;
            }
            if bytes[p] == b'"' {
                return Some(p + 1);
            }
            p += 1;
        }
        return Some(bytes.len());
    }
    // Char literal `'a'`, `'\''`, `'\x7f'`, `b'a'` (avoid confusing Rust lifetimes `'a` / `'static`)
    let char_start = if bytes[pos] == b'\'' {
        Some(pos + 1)
    } else if bytes[pos] == b'b' && bytes.get(pos + 1) == Some(&b'\'') {
        Some(pos + 2)
    } else {
        None
    };
    if let Some(p) = char_start {
        if bytes.get(p) == Some(&b'\\') {
            let mut q = p + 2;
            while q < bytes.len() && q < p + 12 && bytes[q] != b'\n' {
                if bytes[q] == b'\'' {
                    return Some(q + 1);
                }
                q += 1;
            }
        } else if p + 1 < bytes.len() && bytes[p] != b'\'' && bytes[p] != b'\n' {
            // Decode single UTF-8 char and check if immediately followed by `'`
            if let Ok(s) = std::str::from_utf8(&bytes[p..bytes.len().min(p + 4)]) {
                if let Some(ch) = s.chars().next() {
                    let after = p + ch.len_utf8();
                    if bytes.get(after) == Some(&b'\'') {
                        return Some(after + 1);
                    }
                }
            }
        }
    }
    None
}

/// Find matching closing delimiter (`}` for `{`, `]` for `[`, `)` for `(`) given `open_pos`.
fn find_matching_delim(src: &str, open_pos: usize, open: u8, close: u8) -> usize {
    let bytes = src.as_bytes();
    let mut pos = open_pos + 1;
    let mut depth = 1usize;
    while pos < bytes.len() && depth > 0 {
        if let Some(next) = skip_literal_or_comment(bytes, pos) {
            pos = next;
            continue;
        }
        if bytes[pos] == open {
            depth += 1;
        } else if bytes[pos] == close {
            depth -= 1;
            if depth == 0 {
                return pos;
            }
        }
        pos += 1;
    }
    bytes.len()
}

/// Find next top-level `;` or `{` from `start`, respecting nested `(...)`, `[...]`, `<...>` (basic), strings & comments.
fn find_stmt_end_or_brace(src: &str, start: usize) -> (usize, Option<u8>) {
    let bytes = src.as_bytes();
    let mut pos = start;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    while pos < bytes.len() {
        if let Some(next) = skip_literal_or_comment(bytes, pos) {
            pos = next;
            continue;
        }
        match bytes[pos] {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b';' if paren == 0 && bracket == 0 => return (pos, Some(b';')),
            b'{' if paren == 0 && bracket == 0 => return (pos, Some(b'{')),
            _ => {}
        }
        pos += 1;
    }
    (bytes.len(), None)
}

/// Skip a complete item (header + `{ ... }` or `;`) starting at `start`.
fn skip_item(src: &str, start: usize) -> usize {
    let (end, kind) = find_stmt_end_or_brace(src, start);
    match kind {
        Some(b';') => end + 1,
        Some(b'{') => {
            let close = find_matching_delim(src, end, b'{', b'}');
            if close < src.len() {
                close + 1
            } else {
                src.len()
            }
        }
        _ => src.len(),
    }
}

fn parse_ident(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut end = 0;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    &s[..end]
}

fn starts_with_kw(s: &str, kw: &str) -> bool {
    if let Some(rest) = s.strip_prefix(kw) {
        rest.is_empty()
            || !rest
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    } else {
        false
    }
}

fn is_pub_root(s: &str) -> bool {
    if !starts_with_kw(s, "pub") {
        return false;
    }
    let after_pub = s["pub".len()..].trim_start();
    // Exclude `pub(crate)`, `pub(super)`, `pub(in ...)`
    !after_pub.starts_with('(')
}

type DeferredImpl = (String, Vec<PubConst>, Vec<PubFn>, Vec<String>);

fn parse_module_api(src: &str) -> ModuleApi {
    let mut api = ModuleApi::default();
    let mut item_index: BTreeMap<String, usize> = BTreeMap::new();
    let mut deferred_impls: Vec<DeferredImpl> = Vec::new();

    let mut pos = 0usize;
    let mut meta = PendingMeta::default();

    while pos < src.len() {
        pos = skip_ws_and_plain_comments(src, pos);
        if pos >= src.len() {
            break;
        }
        let rest = &src[pos..];

        // Outer doc comment `///`
        if rest.starts_with("///") && !rest.starts_with("////") {
            let line_end = rest.find('\n').map_or(src.len(), |n| pos + n);
            let doc_text = &src[pos + 3..line_end];
            meta.push_doc(doc_text);
            pos = if line_end < src.len() {
                line_end + 1
            } else {
                src.len()
            };
            continue;
        }

        // Attribute `#[...]` or inner `#![...]`
        if rest.starts_with("#![") {
            let close = find_matching_delim(src, pos + 2, b'[', b']');
            pos = (close + 1).min(src.len());
            continue;
        }
        if rest.starts_with("#[") {
            let close = find_matching_delim(src, pos + 1, b'[', b']');
            let end = (close + 1).min(src.len());
            meta.push_attr(&src[pos..end]);
            pos = end;
            continue;
        }

        // Skip entire `#[cfg(test)]` item/module.
        if meta.is_cfg_test {
            meta.clear();
            pos = skip_item(src, pos);
            continue;
        }

        // `impl ...` blocks (inherent methods or notable trait impls)
        if starts_with_kw(rest, "impl")
            || (starts_with_kw(rest, "unsafe")
                && starts_with_kw(rest["unsafe".len()..].trim_start(), "impl"))
        {
            let m = meta.take();
            let (brace_pos, delim) = find_stmt_end_or_brace(src, pos);
            if delim != Some(b'{') {
                pos = skip_item(src, pos);
                continue;
            }
            let close = find_matching_delim(src, brace_pos, b'{', b'}');
            let header = collapse_ws(&src[pos..brace_pos]);
            let body = &src[brace_pos + 1..close];
            if let Some((target_ty, trait_note)) = parse_impl_target(&header) {
                if let Some(note) = trait_note {
                    let full_note = if m.cfgs.is_empty() {
                        note
                    } else {
                        format!("{} {note}", m.cfgs.join(" "))
                    };
                    deferred_impls.push((target_ty, Vec::new(), Vec::new(), vec![full_note]));
                } else {
                    let (consts, fns) = parse_impl_members(body, &m.cfgs);
                    if !consts.is_empty() || !fns.is_empty() {
                        deferred_impls.push((target_ty, consts, fns, Vec::new()));
                    }
                }
            }
            pos = (close + 1).min(src.len());
            continue;
        }

        // Non-public items (including `pub(crate)`, `use`, `fn`, `struct`, `const _: () = ...`, macros)
        if !is_pub_root(rest) {
            meta.clear();
            pos = skip_item(src, pos);
            continue;
        }

        let after_pub = rest["pub".len()..].trim_start();

        // Skip `pub use ...;` re-exports (they're documented in their defining modules).
        if starts_with_kw(after_pub, "use") {
            meta.clear();
            pos = skip_item(src, pos);
            continue;
        }

        // `pub mod foo { ... }` (inline public submodule like `pub mod tlv_tags`)
        if starts_with_kw(after_pub, "mod") {
            let mod_name = parse_ident(after_pub["mod".len()..].trim_start()).to_string();
            let (end, delim) = find_stmt_end_or_brace(src, pos);
            meta.clear();
            if delim == Some(b'{') {
                let close = find_matching_delim(src, end, b'{', b'}');
                let sub = parse_module_api(&src[end + 1..close]);
                if !sub.is_empty() {
                    api.sub_modules.push((mod_name, sub));
                }
                pos = (close + 1).min(src.len());
            } else {
                pos = (end + 1).min(src.len());
            }
            continue;
        }

        let m = meta.take();

        // `pub const ...` (distinguish `pub const fn` from `pub const NAME: Type = ...`)
        if starts_with_kw(after_pub, "const")
            && !starts_with_kw(after_pub["const".len()..].trim_start(), "fn")
            && !starts_with_kw(after_pub["const".len()..].trim_start(), "unsafe")
        {
            let (end, delim) = find_stmt_end_or_brace(src, pos);
            let next_pos = if delim == Some(b';') {
                end + 1
            } else {
                skip_item(src, pos)
            };
            let raw = &src[pos..end.min(src.len())];
            let sig = format_pub_const(raw);
            api.consts.push(PubConst {
                cfgs: m.cfgs,
                doc: m.doc_first_line,
                sig,
            });
            pos = next_pos;
            continue;
        }

        // `pub type ... = ...;`
        if starts_with_kw(after_pub, "type") {
            let (end, _) = find_stmt_end_or_brace(src, pos);
            let sig = format!("{};", collapse_ws(&src[pos..end]));
            api.types.push(PubTypeAlias {
                cfgs: m.cfgs,
                doc: m.doc_first_line,
                sig,
            });
            pos = (end + 1).min(src.len());
            continue;
        }

        // `pub [const] [unsafe] fn ...`
        if is_fn_prefix(after_pub) {
            let (end, delim) = find_stmt_end_or_brace(src, pos);
            let sig = collapse_ws(&src[pos..end]);
            api.free_fns.push(PubFn {
                cfgs: m.cfgs,
                doc: m.doc_first_line,
                sig,
            });
            pos = match delim {
                Some(b'{') => (find_matching_delim(src, end, b'{', b'}') + 1).min(src.len()),
                Some(b';') => (end + 1).min(src.len()),
                _ => src.len(),
            };
            continue;
        }

        // `pub struct ...`
        if starts_with_kw(after_pub, "struct") {
            let name = parse_ident(after_pub["struct".len()..].trim_start()).to_string();
            let (end, delim) = find_stmt_end_or_brace(src, pos);
            let (body, next_pos) = match delim {
                Some(b';') => (format!("{};", collapse_ws(&src[pos..end])), end + 1),
                Some(b'{') => {
                    let close = find_matching_delim(src, end, b'{', b'}');
                    let header = collapse_ws(&src[pos..end]);
                    let fields_str = format_struct_fields(&src[end + 1..close]);
                    let rendered = if fields_str.is_empty() {
                        format!("{header} {{}}")
                    } else {
                        format!("{header} {{\n{fields_str}}}")
                    };
                    (rendered, (close + 1).min(src.len()))
                }
                _ => (collapse_ws(&src[pos..end]), src.len()),
            };
            let idx = api.items.len();
            api.items.push(PubItemBlock {
                name: name.clone(),
                kind: "struct",
                cfgs: m.cfgs,
                derives: m.derives,
                doc: m.doc_first_line,
                body,
                impl_consts: Vec::new(),
                impl_fns: Vec::new(),
                trait_impls: Vec::new(),
            });
            item_index.insert(name, idx);
            pos = next_pos;
            continue;
        }

        // `pub enum ...`
        if starts_with_kw(after_pub, "enum") {
            let name = parse_ident(after_pub["enum".len()..].trim_start()).to_string();
            let (end, delim) = find_stmt_end_or_brace(src, pos);
            let (body, next_pos) = if delim == Some(b'{') {
                let close = find_matching_delim(src, end, b'{', b'}');
                let header = collapse_ws(&src[pos..end]);
                let variants_str = format_enum_variants(&src[end + 1..close]);
                let rendered = format!("{header} {{\n{variants_str}}}");
                (rendered, (close + 1).min(src.len()))
            } else {
                (collapse_ws(&src[pos..end]), skip_item(src, pos))
            };
            let idx = api.items.len();
            api.items.push(PubItemBlock {
                name: name.clone(),
                kind: "enum",
                cfgs: m.cfgs,
                derives: m.derives,
                doc: m.doc_first_line,
                body,
                impl_consts: Vec::new(),
                impl_fns: Vec::new(),
                trait_impls: Vec::new(),
            });
            item_index.insert(name, idx);
            pos = next_pos;
            continue;
        }

        // `pub trait ...`
        if starts_with_kw(after_pub, "trait") {
            let name = parse_ident(after_pub["trait".len()..].trim_start()).to_string();
            let (end, delim) = find_stmt_end_or_brace(src, pos);
            let (body, next_pos) = if delim == Some(b'{') {
                let close = find_matching_delim(src, end, b'{', b'}');
                let header = collapse_ws(&src[pos..end]);
                let methods_str = format_trait_body(&src[end + 1..close]);
                let rendered = format!("{header} {{\n{methods_str}}}");
                (rendered, (close + 1).min(src.len()))
            } else {
                (collapse_ws(&src[pos..end]), skip_item(src, pos))
            };
            let idx = api.items.len();
            api.items.push(PubItemBlock {
                name: name.clone(),
                kind: "trait",
                cfgs: m.cfgs,
                derives: Vec::new(),
                doc: m.doc_first_line,
                body,
                impl_consts: Vec::new(),
                impl_fns: Vec::new(),
                trait_impls: Vec::new(),
            });
            item_index.insert(name, idx);
            pos = next_pos;
            continue;
        }

        // Fallback: skip any other item cleanly.
        pos = skip_item(src, pos);
    }

    for (target_ty, consts, fns, traits) in deferred_impls {
        if let Some(&idx) = item_index.get(&target_ty) {
            api.items[idx].impl_consts.extend(consts);
            api.items[idx].impl_fns.extend(fns);
            api.items[idx].trait_impls.extend(traits);
        }
    }

    api
}

fn is_fn_prefix(s: &str) -> bool {
    let mut cur = s.trim_start();
    for kw in ["const", "async", "unsafe"] {
        if starts_with_kw(cur, kw) {
            cur = cur[kw.len()..].trim_start();
        }
    }
    starts_with_kw(cur, "fn")
}

fn format_pub_const(raw: &str) -> String {
    // Keep concise single-line scalar values (e.g. `= 1 << 2`, `= 64`, `= "MZD_RUN_DIR"`),
    // and elide multi-line arrays / raw shader strings (`pub const NAME: Type;`).
    if let Some((lhs, rhs)) = raw.split_once('=') {
        let lhs_clean = collapse_ws(lhs);
        let rhs_trim = rhs.trim();
        let is_short_scalar = !rhs_trim.contains('\n')
            && !rhs_trim.starts_with("&[")
            && !rhs_trim.starts_with('[')
            && !rhs_trim.starts_with("r#")
            && rhs_trim.len() <= 48;
        if is_short_scalar {
            format!("{lhs_clean} = {rhs_trim};")
        } else {
            format!("{lhs_clean};")
        }
    } else {
        format!("{};", collapse_ws(raw))
    }
}

/// Parse an `impl` header into `(TargetTypeName, Option<NotableTraitSummary>)`.
/// Surfaces high-signal trait impls (`AsRawFd`, `DrmMasterControl`, `TryFrom<...>`, manual `Default`)
/// while omitting noisy internal trait impls (`Display`, `Drop`, `Error`, etc.).
fn parse_impl_target(header: &str) -> Option<(String, Option<String>)> {
    let rest = header.strip_prefix("unsafe ").unwrap_or(header);
    let rest = rest.strip_prefix("impl")?.trim_start();
    // Skip optional generic `<...>` on `impl<...>`
    let after_gen = if rest.starts_with('<') {
        let mut depth = 0usize;
        let mut idx = 0usize;
        for (i, ch) in rest.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        idx = i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        rest[idx..].trim_start()
    } else {
        rest
    };

    if let Some((trait_part, for_part)) = after_gen.split_once(" for ") {
        let trait_clean = trait_part.trim();
        let target_base = extract_type_ident(for_part.trim())?;
        // Strip module prefix only before any `<...>` generic list (e.g. `core::convert::TryFrom<u8>` -> `TryFrom<u8>`).
        let (short_base, short_trait) = match trait_clean.find('<') {
            Some(lt) => {
                let base = trait_clean[..lt].trim();
                let sb = base.rsplit("::").next().unwrap_or(base);
                (sb, format!("{sb}{}", &trait_clean[lt..]))
            }
            None => {
                let sb = trait_clean.rsplit("::").next().unwrap_or(trait_clean);
                (sb, sb.to_string())
            }
        };
        if matches!(
            short_base,
            "AsRawFd" | "DrmMasterControl" | "TryFrom" | "Default"
        ) {
            return Some((
                target_base.to_string(),
                Some(format!("impl {short_trait} for {target_base}")),
            ));
        }
        return None;
    }

    let target_base = extract_type_ident(after_gen)?;
    Some((target_base.to_string(), None))
}

fn extract_type_ident(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    let base = trimmed
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != ':')
        .next()?;
    let ident = base.rsplit("::").next()?;
    if ident.is_empty() {
        None
    } else {
        Some(ident)
    }
}

fn parse_impl_members(body: &str, outer_cfgs: &[String]) -> (Vec<PubConst>, Vec<PubFn>) {
    let mut consts = Vec::new();
    let mut fns = Vec::new();
    let mut pos = 0usize;
    let mut meta = PendingMeta::default();

    while pos < body.len() {
        pos = skip_ws_and_plain_comments(body, pos);
        if pos >= body.len() {
            break;
        }
        let rest = &body[pos..];
        if rest.starts_with("///") && !rest.starts_with("////") {
            let line_end = rest.find('\n').map_or(body.len(), |n| pos + n);
            meta.push_doc(&body[pos + 3..line_end]);
            pos = if line_end < body.len() {
                line_end + 1
            } else {
                body.len()
            };
            continue;
        }
        if rest.starts_with("#[") {
            let close = find_matching_delim(body, pos + 1, b'[', b']');
            let end = (close + 1).min(body.len());
            meta.push_attr(&body[pos..end]);
            pos = end;
            continue;
        }
        if meta.is_cfg_test || !is_pub_root(rest) {
            meta.clear();
            pos = skip_item(body, pos);
            continue;
        }
        let mut m = meta.take();
        let mut combined_cfgs = outer_cfgs.to_vec();
        combined_cfgs.append(&mut m.cfgs);

        let after_pub = rest["pub".len()..].trim_start();
        if starts_with_kw(after_pub, "const")
            && !starts_with_kw(after_pub["const".len()..].trim_start(), "fn")
            && !starts_with_kw(after_pub["const".len()..].trim_start(), "unsafe")
        {
            let (end, delim) = find_stmt_end_or_brace(body, pos);
            let sig = format_pub_const(&body[pos..end.min(body.len())]);
            consts.push(PubConst {
                cfgs: combined_cfgs,
                doc: m.doc_first_line,
                sig,
            });
            pos = if delim == Some(b';') {
                (end + 1).min(body.len())
            } else {
                skip_item(body, pos)
            };
            continue;
        }
        if is_fn_prefix(after_pub) {
            let (end, delim) = find_stmt_end_or_brace(body, pos);
            let sig = collapse_ws(&body[pos..end]);
            fns.push(PubFn {
                cfgs: combined_cfgs,
                doc: m.doc_first_line,
                sig,
            });
            pos = match delim {
                Some(b'{') => (find_matching_delim(body, end, b'{', b'}') + 1).min(body.len()),
                Some(b';') => (end + 1).min(body.len()),
                _ => body.len(),
            };
            continue;
        }
        pos = skip_item(body, pos);
    }

    (consts, fns)
}

fn format_struct_fields(body: &str) -> String {
    let mut out = String::new();
    let mut has_private = false;
    let mut pos = 0usize;
    let mut meta = PendingMeta::default();

    while pos < body.len() {
        pos = skip_ws_and_plain_comments(body, pos);
        if pos >= body.len() {
            break;
        }
        let rest = &body[pos..];
        if rest.starts_with("///") && !rest.starts_with("////") {
            let line_end = rest.find('\n').map_or(body.len(), |n| pos + n);
            meta.push_doc(&body[pos + 3..line_end]);
            pos = if line_end < body.len() {
                line_end + 1
            } else {
                body.len()
            };
            continue;
        }
        if rest.starts_with("#[") {
            let close = find_matching_delim(body, pos + 1, b'[', b']');
            let end = (close + 1).min(body.len());
            meta.push_attr(&body[pos..end]);
            pos = end;
            continue;
        }

        // Scan to next top-level comma.
        let field_end = find_top_level_comma(body, pos);
        let raw_field = body[pos..field_end].trim();
        let m = meta.take();
        if !raw_field.is_empty() {
            if is_pub_root(raw_field) {
                write_doc_and_cfgs(&mut out, "    ", m.doc_first_line.as_deref(), &m.cfgs);
                let _ = writeln!(out, "    {},", collapse_ws(raw_field));
            } else {
                has_private = true;
            }
        }
        pos = if field_end < body.len() {
            field_end + 1
        } else {
            body.len()
        };
    }

    if has_private {
        out.push_str("    /* private fields */\n");
    }
    out
}

fn format_enum_variants(body: &str) -> String {
    let mut out = String::new();
    let mut pos = 0usize;
    let mut meta = PendingMeta::default();

    while pos < body.len() {
        pos = skip_ws_and_plain_comments(body, pos);
        if pos >= body.len() {
            break;
        }
        let rest = &body[pos..];
        if rest.starts_with("///") && !rest.starts_with("////") {
            let line_end = rest.find('\n').map_or(body.len(), |n| pos + n);
            meta.push_doc(&body[pos + 3..line_end]);
            pos = if line_end < body.len() {
                line_end + 1
            } else {
                body.len()
            };
            continue;
        }
        if rest.starts_with("#[") {
            let close = find_matching_delim(body, pos + 1, b'[', b']');
            let end = (close + 1).min(body.len());
            meta.push_attr(&body[pos..end]);
            pos = end;
            continue;
        }

        let var_end = find_top_level_comma(body, pos);
        let raw_var = body[pos..var_end].trim();
        let m = meta.take();
        if !raw_var.is_empty() {
            write_doc_and_cfgs(&mut out, "    ", m.doc_first_line.as_deref(), &m.cfgs);
            let cleaned = strip_comments_in_snippet(raw_var);
            let rendered = collapse_ws(&cleaned)
                .replace(", }", " }")
                .replace("( ", "(")
                .replace(", )", ")");
            let _ = writeln!(out, "    {rendered},");
        }
        pos = if var_end < body.len() {
            var_end + 1
        } else {
            body.len()
        };
    }
    out
}

fn format_trait_body(body: &str) -> String {
    let mut out = String::new();
    let mut pos = 0usize;
    let mut meta = PendingMeta::default();

    while pos < body.len() {
        pos = skip_ws_and_plain_comments(body, pos);
        if pos >= body.len() {
            break;
        }
        let rest = &body[pos..];
        if rest.starts_with("///") && !rest.starts_with("////") {
            let line_end = rest.find('\n').map_or(body.len(), |n| pos + n);
            meta.push_doc(&body[pos + 3..line_end]);
            pos = if line_end < body.len() {
                line_end + 1
            } else {
                body.len()
            };
            continue;
        }
        if rest.starts_with("#[") {
            let close = find_matching_delim(body, pos + 1, b'[', b']');
            let end = (close + 1).min(body.len());
            meta.push_attr(&body[pos..end]);
            pos = end;
            continue;
        }
        let m = meta.take();
        let (end, delim) = find_stmt_end_or_brace(body, pos);
        write_doc_and_cfgs(&mut out, "    ", m.doc_first_line.as_deref(), &m.cfgs);
        let _ = writeln!(out, "    {};", collapse_ws(&body[pos..end]));
        pos = match delim {
            Some(b'{') => (find_matching_delim(body, end, b'{', b'}') + 1).min(body.len()),
            Some(b';') => (end + 1).min(body.len()),
            _ => body.len(),
        };
    }
    out
}

fn find_top_level_comma(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let mut pos = start;
    let mut brace = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    while pos < bytes.len() {
        if let Some(next) = skip_literal_or_comment(bytes, pos) {
            pos = next;
            continue;
        }
        match bytes[pos] {
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b',' if brace == 0 && paren == 0 && bracket == 0 => return pos,
            _ => {}
        }
        pos += 1;
    }
    bytes.len()
}

fn strip_comments_in_snippet(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut pos = 0usize;
    while pos < bytes.len() {
        if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'/') {
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'*') {
            pos = skip_block_comment(bytes, pos);
            continue;
        }
        let ch = s[pos..].chars().next().expect("valid utf-8");
        out.push(ch);
        pos += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extractor_preserves_cfgs_docs_fields_variants_and_skips_tests() {
        let sample = r##"
/// Top scalar constant.
pub const MAGIC: u32 = 0x1234;

/// Multi-line shader elided cleanly.
pub const SHADER: &str = r#"
void main() {}
"#;

/// Sample struct with mixed visibility.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
pub struct Demo {
    /// Visible count.
    pub count: u32,
    secret: u8,
}

impl Default for Demo {
    fn default() -> Self { Self::new() }
}

impl Demo {
    /// Construct demo.
    pub const fn new() -> Self { Self { count: 0, secret: 1 } }

    #[cfg(target_os = "linux")]
    pub fn linux_only(&self) -> bool { true }

    fn private_helper(&self) {}
}

#[cfg(unix)]
impl std::os::unix::io::AsRawFd for Demo {
    fn as_raw_fd(&self) -> i32 { 0 }
}

/// Sample enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Off state.
    Off = 0,
    Active {
        /// Brightness percent.
        pct: u8,
    },
}

impl core::convert::TryFrom<u8> for Mode {
    type Error = ();
    fn try_from(v: u8) -> Result<Self, ()> { if v == 0 { Ok(Self::Off) } else { Err(()) } }
}

/// Sample trait.
pub trait Control {
    /// Drop master.
    fn drop_master(&mut self) -> Result<(), i32>;
}

#[cfg(test)]
mod tests {
    pub const SHOULD_NOT_APPEAR: u32 = 999;
    pub fn test_helper() {}
}
"##;
        let api = parse_module_api(sample);
        let mut rendered = String::new();
        render_module_body(&mut rendered, &api);

        assert!(
            rendered.contains("pub const MAGIC: u32 = 0x1234;"),
            "{rendered}"
        );
        assert!(rendered.contains("pub const SHADER: &str;"), "{rendered}");
        assert!(rendered.contains("#[cfg(unix)]"), "{rendered}");
        assert!(rendered.contains("pub count: u32,"), "{rendered}");
        assert!(rendered.contains("/* private fields */"), "{rendered}");
        assert!(!rendered.contains("secret:"), "{rendered}");
        assert!(
            rendered.contains("pub const fn new() -> Self;"),
            "{rendered}"
        );
        assert!(
            rendered.contains("#[cfg(target_os = \"linux\")]"),
            "{rendered}"
        );
        assert!(
            rendered.contains("pub fn linux_only(&self) -> bool;"),
            "{rendered}"
        );
        assert!(!rendered.contains("private_helper"), "{rendered}");
        assert!(
            rendered.contains("#[derive(Debug, Clone, Copy)]"),
            "{rendered}"
        );
        assert!(rendered.contains("// impl Default for Demo"), "{rendered}");
        assert!(
            rendered.contains("// #[cfg(unix)] impl AsRawFd for Demo"),
            "{rendered}"
        );
        assert!(
            rendered.contains("#[derive(Debug, Clone, Copy, PartialEq, Eq)]"),
            "{rendered}"
        );
        assert!(
            rendered.contains("// impl TryFrom<u8> for Mode"),
            "{rendered}"
        );
        assert!(rendered.contains("Off = 0,"), "{rendered}");
        assert!(rendered.contains("Active { pct: u8 },"), "{rendered}");
        assert!(
            rendered.contains("fn drop_master(&mut self) -> Result<(), i32>;"),
            "{rendered}"
        );
        assert!(!rendered.contains("SHOULD_NOT_APPEAR"), "{rendered}");
        assert!(!rendered.contains("test_helper"), "{rendered}");
    }
}
