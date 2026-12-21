// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask docs [--check]` — Single-source-of-truth documentation generator, drift checker & hygiene linter.
//!
//! Reads the compiler-enforced capability and wire-ABI metadata from `mzd_protocol::catalog` plus
//! the Renesas VIP SPI catalog from `mzd_hal_mazda_gen1::vip_catalog` and:
//! 1. Verifies every `VerifiedOnCar` / `VerifiedOnBench` claim references a real file & verbatim
//!    symbol in this repository, and every `WireRef` points to an existing doc/site target.
//! 2. Rewrites only the content between `<!-- generated:<region>:start -->` and
//!    `<!-- generated:<region>:end -->` markers in:
//!    - `docs/CAPABILITIES.md`
//!    - `docs/PROTOCOL_V1.md`
//!    - `docs/VIP_SPI_MAP.md`
//!    - `docs/RUST_SDK.md`
//!    - `docs/BUILD_AN_OS.md`
//!    - `docs/site/index.html`
//! 3. Enforces global Markdown relative link & GitHub heading-anchor integrity, retired/wrong
//!    hardware token bans, and inclusive wire-range notation (`..=`) across VIP/bus specs.
//! 4. With `--check`, fails non-zero on any drift or hygiene violation.

#![forbid(unsafe_code)]

mod rust_sdk_doc;

use mzd_check::elf::ELF_CHECK_RULES;
use mzd_hal_mazda_gen1::vip_catalog::{VipDirection, VipDomain, VipProvenance, VIP_MSG_CATALOG};
use mzd_pack::manifest::GUEST_TOML_SCHEMA;
use mzd_protocol::{
    audio_eq_param_meta, capability_entry, hal_opcode_meta, state_shm_field_meta,
    state_shm_flag_meta, vehicle_setting_key_meta, CapabilityDomain, CapabilityEntry,
    VerificationStatus, WireRef, ALL_AUDIO_EQ_PARAMS, ALL_CAPABILITIES, ALL_HAL_OPCODES,
    ALL_STATE_SHM_FIELDS, ALL_STATE_SHM_FLAGS, ALL_VEHICLE_SETTING_KEYS,
};
use mzd_vm::inject::SCRIPT_COMMANDS;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

const REPO_GITHUB_BASE: &str = "https://github.com/aeharding/mzd-kit";
const CONFORMANCE_SUITE_REL: &str = "sdk/crates/mzd-conformance/tests/contract_conformance.rs";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd] if cmd == "docs" => run_docs(false),
        [cmd, flag] if cmd == "docs" && flag == "--check" => run_docs(true),
        [flag] if flag == "-h" || flag == "--help" => {
            print_usage();
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("error: unknown xtask arguments: {args:?}");
            print_usage();
            ExitCode::from(2)
        }
    }
}

fn print_usage() {
    println!(
        "Usage:\n  \
         cargo xtask docs          Regenerate all marked doc tables from mzd-protocol::catalog\n  \
         cargo xtask docs --check  Verify evidence & fail non-zero if generated docs drifted"
    );
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask crate must live directly under repository root")
        .to_path_buf()
}

fn run_docs(check_only: bool) -> ExitCode {
    let root = repo_root();
    if let Err(errs) = verify_all_evidence_and_links(&root) {
        for e in errs {
            eprintln!("xtask docs error: {e}");
        }
        return ExitCode::FAILURE;
    }

    let changed = match sync_generated_docs(&root, check_only) {
        Ok(changed) => changed,
        Err(errs) => {
            for e in errs {
                eprintln!("xtask docs error: {e}");
            }
            if check_only {
                eprintln!("hint: run `cargo xtask docs` to regenerate synced doc regions");
            }
            return ExitCode::FAILURE;
        }
    };

    if let Err(errs) = verify_doc_hygiene(&root) {
        for e in errs {
            eprintln!("xtask docs hygiene error: {e}");
        }
        return ExitCode::FAILURE;
    }

    if check_only {
        println!(
            "xtask docs --check: OK (all evidence, links, anchors & hygiene lints verified; 0 drifted regions across 6 files)"
        );
    } else if changed.is_empty() {
        println!("xtask docs: already up to date (0 files modified)");
    } else {
        for rel in changed {
            println!("xtask docs: updated {rel}");
        }
    }
    ExitCode::SUCCESS
}

fn is_safe_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') {
        return false;
    }
    let p = Path::new(rel);
    p.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

fn strip_heading_markdown(raw: &str) -> String {
    let trimmed = raw.trim();
    // Strip optional ATX closing hash sequence preceded by whitespace.
    let without_closing = {
        let stripped = trimmed.trim_end_matches('#');
        if stripped.len() < trimmed.len()
            && (stripped.is_empty() || stripped.ends_with(char::is_whitespace))
        {
            stripped.trim_end()
        } else {
            trimmed
        }
    };

    // Strip markdown links `[label](url)` -> `label`, inline HTML tags `<...>`, backticks, and
    // emphasis tokens (`**`, `~~`, `*`) while preserving literal contents inside inline code spans
    // (e.g. `` `/var/lib/mzd/guest/<id>/` `` keeps `id`) and underscores inside identifiers.
    let bytes = without_closing.as_bytes();
    let mut out = String::with_capacity(without_closing.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut ticks = 0;
            while i + ticks < bytes.len() && bytes[i + ticks] == b'`' {
                ticks += 1;
            }
            i += ticks;
            let content_start = i;
            let mut found_close = false;
            while i < bytes.len() {
                if bytes[i] == b'`' {
                    let mut close_ticks = 0;
                    while i + close_ticks < bytes.len() && bytes[i + close_ticks] == b'`' {
                        close_ticks += 1;
                    }
                    if close_ticks == ticks {
                        out.push_str(&without_closing[content_start..i]);
                        i += close_ticks;
                        found_close = true;
                        break;
                    }
                    i += close_ticks;
                } else {
                    i += 1;
                }
            }
            if !found_close {
                out.push_str(&without_closing[content_start..]);
            }
            continue;
        }
        if bytes[i] == b'[' {
            if let Some((label, after_link)) = parse_inline_link_label(without_closing, i) {
                out.push_str(&strip_heading_markdown(&label));
                i = after_link;
                continue;
            }
        }
        if bytes[i] == b'<' {
            if let Some(rel_close) = without_closing[i + 1..].find('>') {
                let inner = &without_closing[i + 1..i + 1 + rel_close];
                let looks_like_tag = inner
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '/');
                if looks_like_tag {
                    i += rel_close + 2;
                    continue;
                }
            }
        }
        if i + 1 < bytes.len()
            && ((bytes[i] == b'*' && bytes[i + 1] == b'*')
                || (bytes[i] == b'~' && bytes[i + 1] == b'~'))
        {
            i += 2;
            continue;
        }
        if bytes[i] == b'*' {
            i += 1;
            continue;
        }
        let ch = without_closing[i..]
            .chars()
            .next()
            .expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Advance past a CommonMark §6.1 inline code span starting at `bytes[start] == b'`'`.
/// If no closing backtick run of identical length exists before EOL, treats the opening run as
/// literal text and returns `start + ticks`.
fn advance_inline_code_span(bytes: &[u8], start: usize) -> usize {
    let mut ticks = 0;
    while start + ticks < bytes.len() && bytes[start + ticks] == b'`' {
        ticks += 1;
    }
    let mut j = start + ticks;
    while j < bytes.len() {
        if bytes[j] == b'`' {
            let mut close_ticks = 0;
            while j + close_ticks < bytes.len() && bytes[j + close_ticks] == b'`' {
                close_ticks += 1;
            }
            j += close_ticks;
            if close_ticks == ticks {
                return j;
            }
        } else {
            j += 1;
        }
    }
    start + ticks
}

fn parse_inline_link_label(s: &str, open_bracket: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(open_bracket) != Some(&b'[') {
        return None;
    }
    let mut i = open_bracket + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            i = advance_inline_code_span(bytes, i);
            continue;
        }
        match bytes[i] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    let label = s[open_bracket + 1..i].to_string();
                    if bytes.get(i + 1) != Some(&b'(') {
                        return None;
                    }
                    let mut j = i + 2;
                    let mut paren_depth = 1usize;
                    while j < bytes.len() {
                        match bytes[j] {
                            b'(' => paren_depth += 1,
                            b')' => {
                                paren_depth -= 1;
                                if paren_depth == 0 {
                                    return Some((label, j + 1));
                                }
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                    return None;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn github_slug(heading: &str) -> String {
    let cleaned = strip_heading_markdown(heading);
    let mut slug = String::with_capacity(cleaned.len());
    for ch in cleaned.trim().chars() {
        if ch.is_alphanumeric() || ch == '-' || ch == '_' {
            for lc in ch.to_lowercase() {
                slug.push(lc);
            }
        } else if ch == ' ' {
            slug.push('-');
        }
    }
    slug
}

fn parse_fence_marker(trimmed: &str) -> Option<(u8, usize)> {
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    if count < 3 {
        return None;
    }
    // CommonMark §4.5: backtick code fence info strings cannot contain backticks
    // (otherwise a line starting with an inline triple-backtick code span like
    // ```` ```code``` see [link](...) ```` would be misparsed as an unclosed fence).
    if first == b'`' && trimmed.as_bytes()[count..].contains(&b'`') {
        return None;
    }
    Some((first, count))
}

fn collect_markdown_anchors(md: &str) -> HashSet<String> {
    let mut anchors = HashSet::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut active_fence: Option<(u8, usize)> = None;

    for line in md.lines() {
        let trimmed = line.trim_start();
        if let Some((fch, flen)) = active_fence {
            if let Some((c, n)) = parse_fence_marker(trimmed) {
                if c == fch && n >= flen && trimmed[n..].trim().is_empty() {
                    active_fence = None;
                }
            }
            continue;
        }
        if let Some(fence) = parse_fence_marker(trimmed) {
            active_fence = Some(fence);
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('#') {
            let hashes = 1 + rest.bytes().take_while(|&b| b == b'#').count();
            let after_hashes = &trimmed[hashes..];
            if hashes <= 6 && after_hashes.starts_with(' ') {
                let base = github_slug(after_hashes.trim());
                if !base.is_empty() {
                    let seen = counts.entry(base.clone()).or_insert(0);
                    let final_slug = if *seen == 0 {
                        base
                    } else {
                        format!("{base}-{}", *seen)
                    };
                    *seen += 1;
                    anchors.insert(final_slug);
                }
            }
        }
        // Also collect explicit HTML anchor ids/names if present (e.g. `<a id="foo">`).
        for attr in ["id=\"", "name=\""] {
            let mut search = line;
            while let Some(pos) = search.find(attr) {
                let rest = &search[pos + attr.len()..];
                if let Some(end) = rest.find('"') {
                    let val = &rest[..end];
                    if !val.is_empty() && !val.contains(char::is_whitespace) {
                        anchors.insert(val.to_string());
                    }
                    search = &rest[end + 1..];
                } else {
                    break;
                }
            }
        }
    }
    anchors
}

fn extract_markdown_links(md: &str) -> Vec<(usize, String)> {
    let mut links = Vec::new();
    let mut active_fence: Option<(u8, usize)> = None;

    for (idx, line) in md.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim_start();
        if let Some((fch, flen)) = active_fence {
            if let Some((c, n)) = parse_fence_marker(trimmed) {
                if c == fch && n >= flen && trimmed[n..].trim().is_empty() {
                    active_fence = None;
                }
            }
            continue;
        }
        if let Some(fence) = parse_fence_marker(trimmed) {
            active_fence = Some(fence);
            continue;
        }

        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            // Skip inline code spans (`...`, ``...``, etc.); unclosed backtick runs are literal.
            if bytes[i] == b'`' {
                i = advance_inline_code_span(bytes, i);
                continue;
            }
            if bytes[i] == b'[' {
                // Find matching `]` respecting nested brackets and inline code spans.
                let mut j = i + 1;
                let mut depth = 1usize;
                while j < bytes.len() && depth > 0 {
                    if bytes[j] == b'`' {
                        j = advance_inline_code_span(bytes, j);
                        continue;
                    }
                    match bytes[j] {
                        b'[' => depth += 1,
                        b']' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                if depth == 0 && bytes.get(j) == Some(&b'(') {
                    let target_start = j + 1;
                    let mut k = target_start;
                    let mut paren_depth = 1usize;
                    while k < bytes.len() && paren_depth > 0 {
                        match bytes[k] {
                            b'(' => paren_depth += 1,
                            b')' => paren_depth -= 1,
                            _ => {}
                        }
                        k += 1;
                    }
                    if paren_depth == 0 {
                        let raw_target = line[target_start..k - 1].trim();
                        let cleaned = clean_markdown_link_target(raw_target);
                        if !cleaned.is_empty() && !is_external_link(&cleaned) {
                            links.push((line_no, cleaned));
                        }
                        i = k;
                        continue;
                    }
                }
            }
            i += 1;
        }
    }
    links
}

fn clean_markdown_link_target(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('<') {
        if let Some(end) = inner.find('>') {
            return inner[..end].trim().to_string();
        }
    }
    // Strip optional Markdown link title after whitespace (`path/to/file.md "title"`).
    trimmed.split_whitespace().next().unwrap_or("").to_string()
}

fn is_external_link(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
        || lower.starts_with("data:")
        || lower.starts_with("javascript:")
}

fn resolve_repo_relative_path(
    root: &Path,
    source_rel: &Path,
    target_file: &str,
) -> Result<PathBuf, String> {
    if target_file.starts_with('/') {
        return Err(format!(
            "absolute link path `{target_file}` is not portable"
        ));
    }
    let mut stack: Vec<String> = Vec::new();
    if let Some(parent) = source_rel.parent() {
        for comp in parent.components() {
            if let Component::Normal(seg) = comp {
                stack.push(seg.to_string_lossy().into_owned());
            }
        }
    }
    for seg in target_file.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if stack.pop().is_none() {
                    return Err(format!(
                        "relative link `{target_file}` escapes repository root"
                    ));
                }
            }
            other => stack.push(other.to_string()),
        }
    }
    let mut resolved = root.to_path_buf();
    for seg in stack {
        resolved.push(seg);
    }
    Ok(resolved)
}

fn collect_md_in_dir(root: &Path, rel_dir: &str) -> Result<Vec<PathBuf>, Vec<String>> {
    let dir = root.join(rel_dir);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let entries =
        fs::read_dir(&dir).map_err(|e| vec![format!("failed to read {}: {e}", dir.display())])?;
    let mut found = Vec::new();
    for ent in entries {
        let ent = ent.map_err(|e| vec![format!("failed reading {rel_dir}/ entry: {e}")])?;
        let path = ent.path();
        if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("md") {
            if let Some(name) = path.file_name() {
                found.push(PathBuf::from(rel_dir).join(name));
            }
        }
    }
    found.sort();
    Ok(found)
}

fn collect_nested_readmes(root: &Path, rel_parent: &str) -> Result<Vec<PathBuf>, Vec<String>> {
    let parent = root.join(rel_parent);
    if !parent.is_dir() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(&parent)
        .map_err(|e| vec![format!("failed to read {}: {e}", parent.display())])?;
    let mut found = Vec::new();
    for ent in entries {
        let ent = ent.map_err(|e| vec![format!("failed reading {rel_parent}/ entry: {e}")])?;
        let path = ent.path();
        if path.is_dir() && path.join("README.md").is_file() {
            if let Some(name) = path.file_name() {
                found.push(PathBuf::from(rel_parent).join(name).join("README.md"));
            }
        }
    }
    found.sort();
    Ok(found)
}

fn collect_doc_markdown_files(root: &Path) -> Result<Vec<PathBuf>, Vec<String>> {
    let mut rels = Vec::new();
    for top in ["README.md", "AGENTS.md", "boot/stage1/README.md"] {
        if root.join(top).is_file() {
            rels.push(PathBuf::from(top));
        }
    }
    let docs_dir = root.join("docs");
    if !docs_dir.is_dir() {
        return Err(vec![format!(
            "missing docs directory {}",
            docs_dir.display()
        )]);
    }
    rels.extend(collect_md_in_dir(root, "docs")?);
    rels.extend(collect_md_in_dir(root, "boot/docs")?);
    rels.extend(collect_nested_readmes(root, "boot/crates")?);
    rels.extend(collect_nested_readmes(root, "sdk/crates")?);
    rels.extend(collect_nested_readmes(root, "sdk/templates")?);
    Ok(rels)
}

fn verify_markdown_links_and_anchors(root: &Path, md_files: &[PathBuf]) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    let mut anchor_cache: BTreeMap<PathBuf, HashSet<String>> = BTreeMap::new();
    let mut text_cache: BTreeMap<PathBuf, String> = BTreeMap::new();

    for rel in md_files {
        let full = root.join(rel);
        let content = match fs::read_to_string(&full) {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("failed to read {}: {e}", rel.display()));
                continue;
            }
        };
        anchor_cache
            .entry(full.clone())
            .or_insert_with(|| collect_markdown_anchors(&content));
        text_cache.insert(full, content);
    }

    for rel in md_files {
        let full = root.join(rel);
        let Some(content) = text_cache.get(&full) else {
            continue;
        };
        for (line_no, target) in extract_markdown_links(content) {
            let mut parts = target.splitn(2, '#');
            let file_part = parts.next().unwrap_or("");
            let frag = parts.next();

            let target_path = if file_part.is_empty() {
                full.clone()
            } else {
                match resolve_repo_relative_path(root, rel, file_part) {
                    Ok(p) => p,
                    Err(msg) => {
                        errors.push(format!("{}:{line_no}: {msg}", rel.display()));
                        continue;
                    }
                }
            };

            if !target_path.exists() {
                errors.push(format!(
                    "{}:{line_no}: broken relative link `{target}` (target `{}` does not exist)",
                    rel.display(),
                    target_path
                        .strip_prefix(root)
                        .unwrap_or(&target_path)
                        .display()
                ));
                continue;
            }

            if let Some(anchor) = frag {
                if anchor.is_empty() {
                    continue;
                }
                let is_md = target_path.extension().and_then(|s| s.to_str()) == Some("md");
                if is_md && target_path.is_file() {
                    let anchors = anchor_cache.entry(target_path.clone()).or_insert_with(|| {
                        fs::read_to_string(&target_path)
                            .map(|s| collect_markdown_anchors(&s))
                            .unwrap_or_default()
                    });
                    if !anchors.contains(anchor) {
                        errors.push(format!(
                            "{}:{line_no}: broken heading anchor `#{anchor}` in `{}`",
                            rel.display(),
                            target_path
                                .strip_prefix(root)
                                .unwrap_or(&target_path)
                                .display()
                        ));
                    }
                }
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn contains_exact_token(line: &str, token: &str) -> bool {
    let bytes = line.as_bytes();
    let tlen = token.len();
    for (idx, _) in line.match_indices(token) {
        let before_ok =
            idx == 0 || !(bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_');
        let after_idx = idx + tlen;
        let after_ok = after_idx >= bytes.len()
            || !(bytes[after_idx].is_ascii_alphanumeric() || bytes[after_idx] == b'_');
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

fn check_retired_tokens_in_text(rel_path: &str, text: &str) -> Vec<String> {
    let mut errors = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let lower = line.to_ascii_lowercase();
        if lower.contains("quad-core") {
            errors.push(format!(
                "{rel_path}:{line_no}: retired/wrong hardware token `quad-core` (Mazda Gen-1 i.MX6Q is fused dual-core cpu0/cpu1)"
            ));
        }
        if lower.contains("max9260") {
            errors.push(format!(
                "{rel_path}:{line_no}: retired/wrong silicon token `MAX9260` (Gen-1 GMSL deserializer dev_id=0x06 is `MAX9264`)"
            ));
        }
        if lower.contains("max9265") {
            errors.push(format!(
                "{rel_path}:{line_no}: retired/wrong silicon token `MAX9265` (serializer ID 0x07; Gen-1 deserializer dev_id=0x06 is `MAX9264`)"
            ));
        }
        if lower.contains("5 s escape hatch") || lower.contains("5s escape hatch") {
            errors.push(format!(
                "{rel_path}:{line_no}: retired token `5 s escape hatch` (replaced by `Hold Back while booting`)"
            ));
        }
        if line.contains("VehicleSettingKey") && line.contains("0..=10") {
            errors.push(format!(
                "{rel_path}:{line_no}: stale schema range `VehicleSettingKey` `0..=10` (current schema is `0..=31`)"
            ));
        }
        if !rel_path.starts_with("boot/") && lower.contains("split-toob") {
            errors.push(format!(
                "{rel_path}:{line_no}: retired layout token `Split-TOOB` (replaced by Two-Stage `p3`/`p4` + Live-USB)"
            ));
        }
        for bogus in ["M take", "M untake", "M keyframe"] {
            if contains_exact_token(line, bogus) {
                errors.push(format!(
                    "{rel_path}:{line_no}: retired/bogus hid.sock token `{bogus}` (mode/keyframe commands live on `/run/cprxd/control.sock`)"
                ));
            }
        }
        if lower.contains("--debug-udp") {
            errors.push(format!(
                "{rel_path}:{line_no}: retired cprxd flag `--debug-udp` (removed from `cprxd`)"
            ));
        }
    }
    errors
}

fn check_hello_cmu_readme_dep_honesty(cargo_toml: &str, readme: &str) -> Vec<String> {
    let mut in_deps = false;
    let mut third_party = Vec::new();
    for raw in cargo_toml.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let sec = &line[1..line.len() - 1].trim();
            in_deps = *sec == "dependencies" || sec.ends_with(".dependencies");
            continue;
        }
        if in_deps {
            if let Some((k, _)) = line.split_once('=') {
                let dep = k.trim();
                if dep != "libc" && !dep.starts_with("mzd-") {
                    third_party.push(dep.to_string());
                }
            }
        }
    }
    if third_party.is_empty() {
        return Vec::new();
    }
    let normalized = readme.replace('`', "").to_ascii_lowercase();
    if normalized.contains("zero external crates beyond libc") {
        vec![format!(
            "sdk/templates/hello-cmu/README.md claims `zero external crates beyond libc` while Cargo.toml depends on third-party crate(s): {}",
            third_party.join(", ")
        )]
    } else {
        Vec::new()
    }
}

fn check_ambiguous_wire_ranges_in_text(rel_path: &str, text: &str) -> Vec<String> {
    let mut errors = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            // Pattern 1: `p[<digits>..<digits>]` (must use `..=`, whereas `p[2..]` stays valid).
            if bytes[i] == b'p'
                && bytes.get(i + 1) == Some(&b'[')
                && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
            {
                let mut j = i + 2;
                let start_digits = j;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > start_digits
                    && bytes.get(j) == Some(&b'.')
                    && bytes.get(j + 1) == Some(&b'.')
                    && bytes.get(j + 2) != Some(&b'=')
                    && bytes.get(j + 2) != Some(&b'.')
                {
                    let mut k = j + 2;
                    let end_digits = k;
                    while k < bytes.len() && bytes[k].is_ascii_digit() {
                        k += 1;
                    }
                    if k > end_digits && bytes.get(k) == Some(&b']') {
                        let snippet = &line[i..=k];
                        errors.push(format!(
                            "{rel_path}:{line_no}: ambiguous wire range `{snippet}` (use inclusive `..=` for payload byte spans)"
                        ));
                        i = k + 1;
                        continue;
                    }
                }
            }
            // Pattern 2: `0x<hex>..0x<hex>` (must use inclusive `0xAAAA..=0xBBBB`).
            if bytes[i] == b'0'
                && matches!(bytes.get(i + 1), Some(b'x' | b'X'))
                && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
            {
                let mut j = i + 2;
                let h1 = j;
                while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
                    j += 1;
                }
                if j > h1
                    && bytes.get(j) == Some(&b'.')
                    && bytes.get(j + 1) == Some(&b'.')
                    && bytes.get(j + 2) == Some(&b'0')
                    && matches!(bytes.get(j + 3), Some(b'x' | b'X'))
                {
                    let mut k = j + 4;
                    let h2 = k;
                    while k < bytes.len() && bytes[k].is_ascii_hexdigit() {
                        k += 1;
                    }
                    if k > h2 {
                        let snippet = &line[i..k];
                        errors.push(format!(
                            "{rel_path}:{line_no}: ambiguous hex range `{snippet}` (use inclusive `..=`)"
                        ));
                        i = k;
                        continue;
                    }
                }
            }
            i += 1;
        }
    }
    errors
}

fn verify_doc_hygiene(root: &Path) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    let md_files = collect_doc_markdown_files(root)?;

    if let Err(mut link_errs) = verify_markdown_links_and_anchors(root, &md_files) {
        errors.append(&mut link_errs);
    }

    // Retired / wrong hardware token lint across README.md, docs/*.md, and docs/site/index.html.
    let mut token_targets: Vec<PathBuf> = md_files
        .iter()
        .filter(|p| p.as_path() != Path::new("AGENTS.md"))
        .cloned()
        .collect();
    token_targets.push(PathBuf::from("docs/site/index.html"));
    for rel in &token_targets {
        let full = root.join(rel);
        match fs::read_to_string(&full) {
            Ok(text) => errors.extend(check_retired_tokens_in_text(&rel.to_string_lossy(), &text)),
            Err(e) => errors.push(format!("failed to read {}: {e}", rel.display())),
        }
    }

    // Ambiguous inclusive wire-range lint across VIP/bus specs & machine-readable catalog.
    for rel in [
        "docs/VIP_SPI_MAP.md",
        "docs/BOARD_BUS_MAP.md",
        "mzdd/crates/mzd-hal-mazda-gen1/src/vip_catalog.rs",
    ] {
        let full = root.join(rel);
        match fs::read_to_string(&full) {
            Ok(text) => errors.extend(check_ambiguous_wire_ranges_in_text(rel, &text)),
            Err(e) => errors.push(format!("failed to read {rel}: {e}")),
        }
    }

    // Verify hello-cmu/README.md does not claim "zero external crates beyond libc" when third-party deps exist.
    let hello_cargo = root.join("sdk/templates/hello-cmu/Cargo.toml");
    let hello_readme = root.join("sdk/templates/hello-cmu/README.md");
    if hello_cargo.is_file() && hello_readme.is_file() {
        match (
            fs::read_to_string(&hello_cargo),
            fs::read_to_string(&hello_readme),
        ) {
            (Ok(c), Ok(r)) => errors.extend(check_hello_cmu_readme_dep_honesty(&c, &r)),
            (Err(e), _) => errors.push(format!("failed to read {}: {e}", hello_cargo.display())),
            (_, Err(e)) => errors.push(format!("failed to read {}: {e}", hello_readme.display())),
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn verify_all_evidence_and_links(root: &Path) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    let mut file_cache: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut md_anchor_cache: BTreeMap<PathBuf, HashSet<String>> = BTreeMap::new();

    let site_path = root.join("docs/site/index.html");
    let site_html = match fs::read_to_string(&site_path) {
        Ok(s) => s,
        Err(e) => {
            errors.push(format!("failed to read {}: {e}", site_path.display()));
            return Err(errors);
        }
    };
    let proto_path = root.join("docs/PROTOCOL_V1.md");
    let proto_anchors = match fs::read_to_string(&proto_path) {
        Ok(s) => collect_markdown_anchors(&s),
        Err(e) => {
            errors.push(format!("failed to read {}: {e}", proto_path.display()));
            return Err(errors);
        }
    };
    let conformance_path = root.join(CONFORMANCE_SUITE_REL);
    let conformance_src = match fs::read_to_string(&conformance_path) {
        Ok(s) => s,
        Err(e) => {
            errors.push(format!(
                "failed to read {}: {e}",
                conformance_path.display()
            ));
            return Err(errors);
        }
    };

    for &id in ALL_CAPABILITIES {
        let entry = capability_entry(id);

        // 1. Verify every VerifiedOnCar / VerifiedOnBench claim has real repo file + symbol.
        if entry.status.requires_evidence() {
            match entry.evidence {
                None => errors.push(format!(
                    "{:?} ({}) is missing VerificationEvidence",
                    id,
                    entry.status.label()
                )),
                Some(ev) => {
                    if !is_safe_rel_path(ev.file) {
                        errors.push(format!("{:?} has unsafe evidence path {:?}", id, ev.file));
                    } else {
                        let full = root.join(ev.file);
                        match fs::symlink_metadata(&full) {
                            Ok(meta) if meta.file_type().is_file() => {
                                let text = if let Some(cached) = file_cache.get(&full) {
                                    cached.as_str()
                                } else {
                                    match fs::read_to_string(&full) {
                                        Ok(s) => {
                                            file_cache.insert(full.clone(), s);
                                            file_cache.get(&full).map_or("", String::as_str)
                                        }
                                        Err(e) => {
                                            errors.push(format!(
                                                "{:?}: failed reading evidence file {}: {e}",
                                                id, ev.file
                                            ));
                                            ""
                                        }
                                    }
                                };
                                if !text.is_empty() && !text.contains(ev.symbol) {
                                    errors.push(format!(
                                        "{:?}: evidence symbol {:?} not found in {}",
                                        id, ev.symbol, ev.file
                                    ));
                                }
                            }
                            Ok(_) => errors.push(format!(
                                "{:?}: evidence path {} is not a regular file",
                                id, ev.file
                            )),
                            Err(e) => errors
                                .push(format!("{:?}: evidence file {} missing: {e}", id, ev.file)),
                        }
                    }
                }
            }
        } else if entry.evidence.is_some() {
            errors.push(format!(
                "{:?} ({}) must not attach verified hardware evidence",
                id,
                entry.status.label()
            ));
        }

        // 1b. Verify any referenced mzd-conformance scenario exists verbatim.
        if let Some(scenario) = entry.conformance_scenario {
            if !conformance_src.contains(scenario) {
                errors.push(format!(
                    "{:?}: conformance_scenario {:?} not found in {}",
                    id, scenario, CONFORMANCE_SUITE_REL
                ));
            }
        }

        // 2. Verify every WireRef target exists in the repository / docs site.
        match entry.wire_ref {
            WireRef::Protocol {
                protocol_anchor,
                site_anchor,
                ..
            } => {
                if !proto_anchors.contains(protocol_anchor) {
                    errors.push(format!(
                        "{:?}: protocol_anchor {:?} not found among docs/PROTOCOL_V1.md headings",
                        id, protocol_anchor
                    ));
                }
                let needle = format!("id=\"{site_anchor}\"");
                if !site_html.contains(&needle) {
                    errors.push(format!(
                        "{:?}: site_anchor {:?} ({needle}) not found in docs/site/index.html",
                        id, site_anchor
                    ));
                }
            }
            WireRef::Doc {
                doc_rel_path,
                site_anchor,
                ..
            } => {
                let mut parts = doc_rel_path.splitn(2, '#');
                let file_part = parts.next().unwrap_or(doc_rel_path);
                let frag = parts.next();
                let resolved = root.join("docs").join(file_part);
                if !resolved.is_file() {
                    errors.push(format!(
                        "{:?}: referenced doc {} does not exist (resolved {})",
                        id,
                        doc_rel_path,
                        resolved.display()
                    ));
                } else if let Some(anchor) = frag {
                    let anchors = md_anchor_cache.entry(resolved.clone()).or_insert_with(|| {
                        fs::read_to_string(&resolved)
                            .map(|s| collect_markdown_anchors(&s))
                            .unwrap_or_default()
                    });
                    if !anchors.contains(anchor) {
                        errors.push(format!(
                            "{:?}: doc anchor #{anchor} not found in {}",
                            id, file_part
                        ));
                    }
                }
                if let Some(anchor) = site_anchor {
                    let needle = format!("id=\"{anchor}\"");
                    if !site_html.contains(&needle) {
                        errors.push(format!(
                            "{:?}: doc site_anchor {:?} not found in docs/site/index.html",
                            id, anchor
                        ));
                    }
                }
            }
            WireRef::Issue { number, .. } => {
                if number == 0 {
                    errors.push(format!("{:?}: invalid GitHub issue #0", id));
                }
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn sync_generated_docs(root: &Path, check_only: bool) -> Result<Vec<String>, Vec<String>> {
    let sdk_protocol = rust_sdk_doc::render_rust_sdk_protocol_md(root).map_err(|e| vec![e])?;
    let sdk_display = rust_sdk_doc::render_rust_sdk_display_md(root).map_err(|e| vec![e])?;
    let sdk_dmabuf = rust_sdk_doc::render_rust_sdk_dmabuf_md(root).map_err(|e| vec![e])?;

    let targets: [(&str, Vec<(&str, String)>); 6] = [
        (
            "docs/CAPABILITIES.md",
            vec![
                ("capabilities-summary", render_capabilities_summary_md()),
                ("capabilities-catalog", render_capabilities_catalog_md()),
                ("capabilities-gaps", render_capabilities_gaps_md()),
                ("capabilities-evidence", render_capabilities_evidence_md()),
            ],
        ),
        (
            "docs/PROTOCOL_V1.md",
            vec![
                ("protocol-state-shm-fields", render_protocol_state_shm_md()),
                ("protocol-state-shm-flags", render_protocol_state_flags_md()),
                ("protocol-hal-events", render_protocol_hal_events_md()),
                ("protocol-hal-commands", render_protocol_hal_commands_md()),
                ("protocol-audio-eq", render_protocol_audio_eq_md()),
                (
                    "protocol-vehicle-settings",
                    render_protocol_vehicle_settings_md(),
                ),
            ],
        ),
        (
            "docs/VIP_SPI_MAP.md",
            vec![("vip-catalog-summary", render_vip_catalog_summary_md())],
        ),
        (
            "docs/RUST_SDK.md",
            vec![
                ("rust-sdk-mzd-protocol", sdk_protocol),
                ("rust-sdk-mzd-display", sdk_display),
                ("rust-sdk-mzd-dmabuf-egl", sdk_dmabuf),
            ],
        ),
        (
            "docs/BUILD_AN_OS.md",
            vec![
                ("mzd-vm-script-dsl", render_mzd_vm_script_dsl_md()),
                ("mzd-guest-toml-schema", render_mzd_guest_toml_schema_md()),
                ("mzd-check-elf-rules", render_mzd_check_elf_rules_md()),
            ],
        ),
        (
            "docs/site/index.html",
            vec![
                ("site-capabilities", render_site_capabilities_html()),
                ("site-state-shm-fields", render_site_state_shm_fields_html()),
                ("site-state-shm-flags", render_site_state_shm_flags_html()),
                ("site-hal-events", render_site_hal_events_html()),
                ("site-hal-commands", render_site_hal_commands_html()),
            ],
        ),
    ];

    let mut errors = Vec::new();
    let mut changed = Vec::new();

    for (rel_path, regions) in targets {
        let full = root.join(rel_path);
        let original = match fs::read_to_string(&full) {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("failed to read {rel_path}: {e}"));
                continue;
            }
        };

        let mut updated = original.clone();
        let mut file_ok = true;
        for (region, replacement) in regions {
            match replace_marker_region(&updated, region, &replacement) {
                Ok(next) => updated = next,
                Err(msg) => {
                    errors.push(format!("{rel_path}: {msg}"));
                    file_ok = false;
                }
            }
        }
        if !file_ok {
            continue;
        }

        if updated != original {
            if check_only {
                errors.push(format!(
                    "generated docs drift detected in {rel_path} (run `cargo xtask docs`)"
                ));
            } else if let Err(e) = fs::write(&full, &updated) {
                errors.push(format!("failed to write {rel_path}: {e}"));
            } else {
                changed.push(rel_path.to_string());
            }
        }
    }

    // Verify hello-cmu/README.md does not claim "zero external crates beyond libc" when third-party deps exist.
    let hello_cargo = root.join("sdk/templates/hello-cmu/Cargo.toml");
    let hello_readme = root.join("sdk/templates/hello-cmu/README.md");
    if hello_cargo.is_file() && hello_readme.is_file() {
        match (
            fs::read_to_string(&hello_cargo),
            fs::read_to_string(&hello_readme),
        ) {
            (Ok(c), Ok(r)) => errors.extend(check_hello_cmu_readme_dep_honesty(&c, &r)),
            (Err(e), _) => errors.push(format!("failed to read {}: {e}", hello_cargo.display())),
            (_, Err(e)) => errors.push(format!("failed to read {}: {e}", hello_readme.display())),
        }
    }

    if errors.is_empty() {
        Ok(changed)
    } else {
        Err(errors)
    }
}

fn replace_marker_region(doc: &str, region: &str, body: &str) -> Result<String, String> {
    let start_marker = format!("<!-- generated:{region}:start -->");
    let end_marker = format!("<!-- generated:{region}:end -->");

    let start_hits: Vec<usize> = doc.match_indices(&start_marker).map(|(i, _)| i).collect();
    let end_hits: Vec<usize> = doc.match_indices(&end_marker).map(|(i, _)| i).collect();

    if start_hits.is_empty() {
        return Err(format!("missing start marker `{start_marker}`"));
    }
    if start_hits.len() > 1 {
        return Err(format!("duplicate start marker `{start_marker}`"));
    }
    if end_hits.is_empty() {
        return Err(format!("missing end marker `{end_marker}`"));
    }
    if end_hits.len() > 1 {
        return Err(format!("duplicate end marker `{end_marker}`"));
    }

    let start_idx = start_hits[0];
    let end_idx = end_hits[0];
    let after_start = start_idx + start_marker.len();
    if end_idx < after_start {
        return Err(format!(
            "end marker `{end_marker}` precedes start marker `{start_marker}`"
        ));
    }

    // Preserve indentation prefix on the end marker line if the HTML file indents markers.
    let end_line_start = doc[..end_idx].rfind('\n').map_or(0, |nl| nl + 1);
    let end_indent = &doc[end_line_start..end_idx];
    let keep_indent = if end_indent.chars().all(|c| c == ' ' || c == '\t') {
        end_indent
    } else {
        ""
    };

    let trimmed = body.trim_end_matches('\n');
    let mut out = String::with_capacity(doc.len() + trimmed.len());
    out.push_str(&doc[..after_start]);
    out.push('\n');
    if !trimmed.is_empty() {
        out.push_str(trimmed);
        out.push('\n');
    }
    out.push_str(keep_indent);
    out.push_str(&doc[end_idx..]);
    Ok(out)
}

// ── Markdown Generators (`docs/CAPABILITIES.md` & `docs/PROTOCOL_V1.md`) ────

fn escape_md_cell(s: &str) -> String {
    s.replace('|', "\\|")
}

fn format_wire_ref_md(w: WireRef) -> String {
    match w {
        WireRef::Protocol {
            label,
            protocol_anchor,
            ..
        } => format!(
            "[{}](PROTOCOL_V1.md#{})",
            escape_md_cell(label),
            protocol_anchor
        ),
        WireRef::Doc {
            label,
            doc_rel_path,
            ..
        } => format!("[{}]({})", escape_md_cell(label), doc_rel_path),
        WireRef::Issue { label, number } => format!(
            "[{}]({}/issues/{})",
            escape_md_cell(label),
            REPO_GITHUB_BASE,
            number
        ),
    }
}

fn format_status_md(status: VerificationStatus) -> &'static str {
    match status {
        VerificationStatus::VerifiedOnCar => "**Verified on car**",
        VerificationStatus::VerifiedOnBench => "Verified on bench",
        VerificationStatus::SimulatorOnly => "Simulator only",
        VerificationStatus::KnownInStockNotDecoded => "**Known in stock, not yet decoded**",
        VerificationStatus::NotPossibleOnGen1 => "Not possible on Gen-1",
    }
}

fn render_capabilities_summary_md() -> String {
    let mut out = String::new();
    out.push_str("| Verification Tier | Count | Meaning |\n");
    out.push_str("| --- | ---: | --- |\n");
    for &tier in VerificationStatus::ALL {
        let count = ALL_CAPABILITIES
            .iter()
            .filter(|&&id| capability_entry(id).status == tier)
            .count();
        let meaning = match tier {
            VerificationStatus::VerifiedOnCar => {
                "Proven on real Mazda Connect Gen-1 vehicle hardware with an in-repo trace or test receipt"
            }
            VerificationStatus::VerifiedOnBench => {
                "Proven on real Gen-1 bench CMU silicon (no vehicle CAN/BCM) with an in-repo receipt"
            }
            VerificationStatus::SimulatorOnly => {
                "Implemented in `mzd-vm` / `mzdd-sim`; not yet confirmed on car or bench hardware"
            }
            VerificationStatus::KnownInStockNotDecoded => {
                "Known in Stock Mazda Connect firmware, not yet decoded or wired in `mzd-kit`"
            }
            VerificationStatus::NotPossibleOnGen1 => {
                "Physically limited or permanently blocked by Gen-1 zero-brick safety invariants"
            }
        };
        let _ = writeln!(
            out,
            "| {} | `{}` | {} |",
            format_status_md(tier),
            count,
            meaning
        );
    }
    let _ = writeln!(
        out,
        "| **Total cataloged capabilities** | **`{}`** | Covers 100% of `PROTOCOL_V1` ({} HAL opcodes, {} `state.shm` fields, {} status flags) plus documented Gen-1 gaps |",
        ALL_CAPABILITIES.len(),
        ALL_HAL_OPCODES.len(),
        ALL_STATE_SHM_FIELDS.len(),
        ALL_STATE_SHM_FLAGS.len(),
    );
    out
}

fn render_capabilities_catalog_md() -> String {
    let mut out = String::new();
    let mut first = true;
    for &domain in CapabilityDomain::ALL {
        if domain == CapabilityDomain::StillDecodingAndLimits {
            continue;
        }
        if !first {
            out.push('\n');
        }
        first = false;
        let _ = writeln!(out, "### {}. {}", domain.chapter_num(), domain.title());
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", domain.summary());
        let _ = writeln!(out);
        out.push_str(
            "| Capability | Direction | Status | Plain-English Summary | Wire details |\n",
        );
        out.push_str("| --- | --- | --- | --- | --- |\n");
        let mut entries: Vec<CapabilityEntry> = ALL_CAPABILITIES
            .iter()
            .map(|&id| capability_entry(id))
            .filter(|e| e.domain == domain)
            .collect();
        entries.sort_by_key(|e| status_sort_rank(e.status));
        for e in entries {
            let _ = writeln!(
                out,
                "| **{}** | {} | {} | {} | {} |",
                escape_md_cell(e.title),
                e.direction.markdown_label(),
                format_status_md(e.status),
                escape_md_cell(e.notes),
                format_wire_ref_md(e.wire_ref),
            );
        }
    }
    out
}

fn status_sort_rank(status: VerificationStatus) -> u8 {
    match status {
        VerificationStatus::VerifiedOnCar => 0,
        VerificationStatus::VerifiedOnBench => 1,
        VerificationStatus::SimulatorOnly => 2,
        VerificationStatus::KnownInStockNotDecoded => 3,
        VerificationStatus::NotPossibleOnGen1 => 4,
    }
}

fn render_capabilities_gaps_md() -> String {
    let mut out = String::new();
    out.push_str("### Known in Stock Mazda Connect, Not Yet Decoded\n\n");
    out.push_str("| Capability | Direction | Notes | Tracking |\n");
    out.push_str("| --- | --- | --- | --- |\n");
    for &id in ALL_CAPABILITIES {
        let e = capability_entry(id);
        if e.status != VerificationStatus::KnownInStockNotDecoded {
            continue;
        }
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} |",
            escape_md_cell(e.title),
            e.direction.markdown_label(),
            escape_md_cell(e.notes),
            format_wire_ref_md(e.wire_ref),
        );
    }

    out.push_str("\n### Not Possible / Hardware-Limited on Gen-1\n\n");
    out.push_str("| Limitation | Notes | Reference |\n");
    out.push_str("| --- | --- | --- |\n");
    for &id in ALL_CAPABILITIES {
        let e = capability_entry(id);
        if e.status != VerificationStatus::NotPossibleOnGen1 {
            continue;
        }
        let _ = writeln!(
            out,
            "| {} | {} | {} |",
            escape_md_cell(e.title),
            escape_md_cell(e.notes),
            format_wire_ref_md(e.wire_ref),
        );
    }
    out
}

fn render_capabilities_evidence_md() -> String {
    let mut out = String::new();
    out.push_str(
        "| Capability | Status | Backing Evidence (`cargo xtask docs --check` verified) | Conformance Suite (`mzd-conformance`) |\n",
    );
    out.push_str("| --- | --- | --- | --- |\n");
    for &id in ALL_CAPABILITIES {
        let e = capability_entry(id);
        let Some(ev) = e.evidence else {
            continue;
        };
        let conf_cell = match e.conformance_scenario {
            Some(sym) => {
                let short = sym.strip_prefix("fn ").unwrap_or(sym);
                format!("[`{short}`](../{CONFORMANCE_SUITE_REL})")
            }
            None => "—".to_string(),
        };
        let _ = writeln!(
            out,
            "| {} | {} | [`{}`](../{}) (`{}`) | {} |",
            escape_md_cell(e.title),
            format_status_md(e.status),
            ev.file,
            ev.file,
            escape_md_cell(ev.symbol),
            conf_cell,
        );
    }
    out
}

fn render_protocol_state_shm_md() -> String {
    let mut out = String::new();
    out.push_str("| Offset | Size | Field | Type | Meaning |\n");
    out.push_str("|---:|---:|---|---|---|\n");
    for &f in ALL_STATE_SHM_FIELDS {
        let m = state_shm_field_meta(f);
        let _ = writeln!(
            out,
            "| `{}` | {} | `{}` | `{}` | {} |",
            m.offset,
            m.size,
            m.name,
            m.wire_type,
            escape_md_cell(m.meaning),
        );
    }
    out
}

fn render_protocol_state_flags_md() -> String {
    let mut parts = Vec::with_capacity(ALL_STATE_SHM_FLAGS.len());
    for &flag in ALL_STATE_SHM_FLAGS {
        let m = state_shm_flag_meta(flag);
        if let Some(note) = m.note {
            parts.push(format!("`{}` `{}` ({note})", m.bit, m.name));
        } else {
            parts.push(format!("`{}` `{}`", m.bit, m.name));
        }
    }
    format!("**`flags` (`12..16`):**\n{}.\n", parts.join(" · "))
}

fn render_protocol_hal_events_md() -> String {
    let mut out = String::new();
    out.push_str("| Opcode | Name | Fixed Size | Fixed Fields + Optional TLVs |\n");
    out.push_str("|---|---|---:|---|\n");
    for &op in ALL_HAL_OPCODES {
        let m = hal_opcode_meta(op);
        if m.is_command {
            continue;
        }
        let _ = writeln!(
            out,
            "| `0x{:04X}` | `{}` | {} | {} |",
            op as u16,
            m.wire_name,
            escape_md_cell(m.payload_spec),
            escape_md_cell(m.wire_details),
        );
    }
    out
}

fn render_protocol_hal_commands_md() -> String {
    let mut out = String::new();
    out.push_str("| Opcode | Name | Payload | Semantics & Safety Guards |\n");
    out.push_str("|---|---|---|---|\n");
    for &op in ALL_HAL_OPCODES {
        let m = hal_opcode_meta(op);
        if !m.is_command {
            continue;
        }
        let _ = writeln!(
            out,
            "| `0x{:04X}` | `{}` | {} | {} |",
            op as u16,
            m.wire_name,
            escape_md_cell(m.payload_spec),
            escape_md_cell(m.wire_details),
        );
    }
    out
}

fn render_protocol_audio_eq_md() -> String {
    let mut out = String::new();
    out.push_str("| `AudioEqParam` (`u8`) | Range (`i8`) | Default | Hardware Scope | VIP PID (`0x0189`) |\n");
    out.push_str("|---|---|---|---|---|\n");
    for &p in ALL_AUDIO_EQ_PARAMS {
        let m = audio_eq_param_meta(p);
        let _ = writeln!(
            out,
            "| `{}` `{}` | {} | `{}` | {} | {} |",
            p as u8,
            m.name,
            escape_md_cell(m.range_str),
            m.default_val,
            escape_md_cell(m.hardware_scope),
            escape_md_cell(m.vip_pid),
        );
    }
    out
}

fn render_protocol_vehicle_settings_md() -> String {
    let mut out = String::new();
    out.push_str(
        "| `key_id` (`u16`) | Enum / Canonical Key | `value_kind` | Wire Type & Meaning |\n",
    );
    out.push_str("|---:|---|---|---|\n");
    for &k in ALL_VEHICLE_SETTING_KEYS {
        let m = vehicle_setting_key_meta(k);
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} |",
            k as u16,
            escape_md_cell(m.enum_and_key),
            escape_md_cell(m.value_kind_str),
            escape_md_cell(m.meaning),
        );
    }
    out
}

fn render_vip_catalog_summary_md() -> String {
    let total = VIP_MSG_CATALOG.len();
    let mut rx = 0usize;
    let mut tx = 0usize;
    let mut bidi = 0usize;
    let mut verified = 0usize;
    let mut observed = 0usize;
    let mut decoded_static = 0usize;
    let mut unknown = 0usize;
    let mut car_observed = 0usize;

    for e in VIP_MSG_CATALOG {
        match e.dir {
            VipDirection::Rx => rx += 1,
            VipDirection::Tx => tx += 1,
            VipDirection::BiDi => bidi += 1,
        }
        match e.provenance {
            VipProvenance::VerifiedOnCar => verified += 1,
            VipProvenance::ObservedOnCarUnverified => observed += 1,
            VipProvenance::DecodedStaticUnverified => decoded_static += 1,
            VipProvenance::ObservedUnknown => unknown += 1,
        }
        if e.car_observed {
            car_observed += 1;
        }
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "**Machine-readable catalog totals (`VIP_MSG_CATALOG`, synced via `cargo xtask docs`):** `{total}` entries — Direction: `Rx` `{rx}`, `Tx` `{tx}`, `BiDi` `{bidi}` (`{}` `Rx+BiDi`, `{}` `Tx+BiDi`) · Provenance: `VerifiedOnCar` `{verified}`, `ObservedOnCarUnverified` `{observed}`, `DecodedStaticUnverified` `{decoded_static}`, `ObservedUnknown` `{unknown}` · `car_observed`: `{car_observed}`.\n",
        rx + bidi,
        tx + bidi,
    );

    out.push_str(
        "| Domain (`VipDomain`) | Total | Rx | Tx | BiDi | Verified | Observed | Static | Unknown | Car Observed |\n",
    );
    out.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n");

    let domains = [
        (VipDomain::System, "System"),
        (VipDomain::Input, "Input"),
        (VipDomain::PublicCan, "PublicCan"),
        (VipDomain::PrivateCan, "PrivateCan"),
        (VipDomain::Audio, "Audio"),
        (VipDomain::Diagnostics, "Diagnostics"),
    ];
    for (dom, label) in domains {
        let mut d_total = 0usize;
        let mut d_rx = 0usize;
        let mut d_tx = 0usize;
        let mut d_bidi = 0usize;
        let mut d_ver = 0usize;
        let mut d_obs = 0usize;
        let mut d_sta = 0usize;
        let mut d_unk = 0usize;
        let mut d_car = 0usize;
        for e in VIP_MSG_CATALOG.iter().filter(|e| e.domain == dom) {
            d_total += 1;
            match e.dir {
                VipDirection::Rx => d_rx += 1,
                VipDirection::Tx => d_tx += 1,
                VipDirection::BiDi => d_bidi += 1,
            }
            match e.provenance {
                VipProvenance::VerifiedOnCar => d_ver += 1,
                VipProvenance::ObservedOnCarUnverified => d_obs += 1,
                VipProvenance::DecodedStaticUnverified => d_sta += 1,
                VipProvenance::ObservedUnknown => d_unk += 1,
            }
            if e.car_observed {
                d_car += 1;
            }
        }
        let _ = writeln!(
            out,
            "| `{label}` | `{d_total}` | `{d_rx}` | `{d_tx}` | `{d_bidi}` | `{d_ver}` | `{d_obs}` | `{d_sta}` | `{d_unk}` | `{d_car}` |"
        );
    }
    let _ = writeln!(
        out,
        "| **Total** | **`{total}`** | **`{rx}`** | **`{tx}`** | **`{bidi}`** | **`{verified}`** | **`{observed}`** | **`{decoded_static}`** | **`{unknown}`** | **`{car_observed}`** |"
    );
    out
}

fn render_mzd_vm_script_dsl_md() -> String {
    let mut out = String::new();
    out.push_str("| Command | Syntax | Summary |\n");
    out.push_str("| --- | --- | --- |\n");
    for c in SCRIPT_COMMANDS {
        let _ = writeln!(
            out,
            "| `{}` | `{}` | {} |",
            escape_md_cell(c.command),
            escape_md_cell(c.syntax),
            escape_md_cell(c.summary),
        );
    }
    out
}

fn render_mzd_guest_toml_schema_md() -> String {
    let mut out = String::new();
    out.push_str("| Section | Key | Type | Required | Description |\n");
    out.push_str("| --- | --- | --- | --- | --- |\n");
    for f in GUEST_TOML_SCHEMA {
        let req = if f.required { "Yes" } else { "No" };
        let _ = writeln!(
            out,
            "| `{}` | `{}` | `{}` | {} | {} |",
            escape_md_cell(f.section),
            escape_md_cell(f.key),
            escape_md_cell(f.ty),
            req,
            escape_md_cell(f.description),
        );
    }
    out
}

fn render_mzd_check_elf_rules_md() -> String {
    let mut out = String::new();
    out.push_str("| Rule | Enforced Requirement | Common Pitfall |\n");
    out.push_str("| --- | --- | --- |\n");
    for r in ELF_CHECK_RULES {
        let _ = writeln!(
            out,
            "| **{}** | {} | {} |",
            escape_md_cell(r.rule),
            escape_md_cell(r.requirement),
            escape_md_cell(r.common_pitfall),
        );
    }
    out
}

// ── HTML Generators (`docs/site/index.html`) ────────────────────────────────

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Convert lightweight inline Markdown (`code`, **bold**) to safe HTML.
fn render_inline_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut in_code = false;
    let mut in_bold = false;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            if in_code {
                out.push_str("</code>");
                in_code = false;
            } else {
                out.push_str("<code>");
                in_code = true;
            }
            i += 1;
            continue;
        }
        if !in_code && i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'*' {
            if in_bold {
                out.push_str("</strong>");
                in_bold = false;
            } else {
                out.push_str("<strong>");
                in_bold = true;
            }
            i += 2;
            continue;
        }
        let ch = s[i..].chars().next().expect("valid utf-8 boundary");
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
        i += ch.len_utf8();
    }
    if in_code {
        out.push_str("</code>");
    }
    if in_bold {
        out.push_str("</strong>");
    }
    out
}

fn status_dot_class(status: VerificationStatus) -> &'static str {
    match status {
        VerificationStatus::VerifiedOnCar => "dot-car",
        VerificationStatus::VerifiedOnBench => "dot-bench",
        VerificationStatus::SimulatorOnly => "dot-sim",
        VerificationStatus::KnownInStockNotDecoded => "dot-gap",
        VerificationStatus::NotPossibleOnGen1 => "dot-no",
    }
}

fn format_card_action_html(w: WireRef, chapter_slug: &str) -> String {
    match w {
        WireRef::Protocol {
            label, site_anchor, ..
        } => format!(
            "<a class=\"cap-spec-link\" href=\"#{anchor}\" data-api-anchor=\"#{anchor}\" data-from-cap=\"{slug}\" title=\"{title}\">Wire spec &rarr;</a>",
            anchor = html_escape(site_anchor),
            slug = html_escape(chapter_slug),
            title = html_escape(&format!("Open {label} in API Reference")),
        ),
        WireRef::Doc {
            label,
            doc_rel_path,
            site_anchor,
        } => {
            if let Some(anchor) = site_anchor {
                format!(
                    "<a class=\"cap-spec-link\" href=\"#{anchor}\" data-api-anchor=\"#{anchor}\" data-from-cap=\"{slug}\" title=\"{title}\">Read guide &rarr;</a>",
                    anchor = html_escape(anchor),
                    slug = html_escape(chapter_slug),
                    title = html_escape(label),
                )
            } else {
                let clean = doc_rel_path.trim_start_matches("../");
                let path = if doc_rel_path.starts_with("../") {
                    clean.to_string()
                } else {
                    format!("docs/{clean}")
                };
                format!(
                    "<a class=\"cap-spec-link\" href=\"{REPO_GITHUB_BASE}/blob/main/{path}\" target=\"_blank\" rel=\"noopener\" title=\"{title}\">Read guide &rarr;</a>",
                    title = html_escape(label),
                )
            }
        }
        WireRef::Issue { label, number } => format!(
            "<a class=\"cap-spec-link\" href=\"{REPO_GITHUB_BASE}/issues/{number}\" target=\"_blank\" rel=\"noopener\" title=\"{title}\">Track #{number} &rarr;</a>",
            title = html_escape(label),
        ),
    }
}

fn render_cap_card_html(e: &CapabilityEntry) -> String {
    let search_blob = html_escape(&format!(
        "{} {} {} {} {} {} {}",
        e.domain.title(),
        e.title,
        e.status.label(),
        e.status.short_label(),
        e.notes,
        e.tech_note,
        e.direction.human_arrow(),
    ))
    .to_ascii_lowercase();

    format!(
        "            <article class=\"cap-card\" data-status=\"{status_key}\" data-search=\"{search}\">\n\
         \x20             <div class=\"cap-card-meta\">\n\
         \x20               <span class=\"cap-badge {dot_cls}\" title=\"{full_status}\"><span class=\"cap-dot\" aria-hidden=\"true\"></span>{short_status}</span>\n\
         \x20               <span class=\"cap-dir-chip\" title=\"{dir_tip}\">{dir_arrow}</span>\n\
         \x20             </div>\n\
         \x20             <h3 class=\"cap-card-title\">{title}</h3>\n\
         \x20             <p class=\"cap-card-desc\">{desc}</p>\n\
         \x20             <div class=\"cap-card-foot\">\n\
         \x20               <details class=\"cap-tech\">\n\
         \x20                 <summary>Technical details</summary>\n\
         \x20                 <p class=\"cap-tech-body\">{tech}</p>\n\
         \x20               </details>\n\
         \x20               {action}\n\
         \x20             </div>\n\
         \x20           </article>\n",
        status_key = e.status.filter_key(),
        search = search_blob,
        dot_cls = status_dot_class(e.status),
        full_status = html_escape(e.status.label()),
        short_status = html_escape(e.status.short_label()),
        dir_tip = html_escape(e.direction.direction_tooltip()),
        dir_arrow = html_escape(e.direction.human_arrow()),
        title = html_escape(e.title),
        desc = html_escape(e.notes),
        tech = render_inline_html(e.tech_note),
        action = format_card_action_html(e.wire_ref, e.domain.slug()),
    )
}

fn render_site_capabilities_html() -> String {
    let mut out = String::new();

    out.push_str("  <div class=\"cap-shell\">\n");

    // Sticky Left Chapter Navigation Sidebar
    out.push_str("    <aside class=\"cap-sidebar\" aria-label=\"Capability chapters\">\n");
    out.push_str("      <div class=\"nav-group\">\n");
    out.push_str("        <div class=\"nav-label\">Chapters</div>\n");
    for (idx, &domain) in CapabilityDomain::ALL.iter().enumerate() {
        let count = ALL_CAPABILITIES
            .iter()
            .filter(|&&id| capability_entry(id).domain == domain)
            .count();
        let active_cls = if idx == 0 { " active" } else { "" };
        let _ = writeln!(
            out,
            "        <a class=\"cap-nav-link{active_cls}\" href=\"#cap-{slug}\" data-cap-nav=\"{slug}\"><span class=\"cap-nav-num\">{num}</span><span class=\"cap-nav-text\">{title}</span><span class=\"cap-nav-count\" data-cap-nav-count=\"{slug}\">{count}</span></a>",
            slug = domain.slug(),
            num = domain.chapter_num(),
            title = html_escape(domain.title()),
        );
    }
    out.push_str("      </div>\n");

    out.push_str("      <div class=\"cap-legend\">\n");
    out.push_str("        <div class=\"nav-label\">Verification</div>\n");
    for &tier in VerificationStatus::ALL {
        let _ = writeln!(
            out,
            "        <div class=\"cap-legend-item\"><span class=\"cap-dot {dot}\" aria-hidden=\"true\"></span><span>{lbl}</span></div>",
            dot = status_dot_class(tier),
            lbl = html_escape(tier.short_label()),
        );
    }
    out.push_str("      </div>\n");

    out.push_str("      <div class=\"nav-group cap-side-links\">\n");
    out.push_str("        <div class=\"nav-label\">Go Deeper</div>\n");
    out.push_str("        <a class=\"nav-link\" href=\"#api\" data-goto-view=\"api\">API Reference &rarr;</a>\n");
    out.push_str("        <a class=\"nav-link\" href=\"https://github.com/aeharding/mzd-kit/blob/main/docs/HARDWARE_GUIDANCE.md\" target=\"_blank\" rel=\"noopener\">Hardware Guide &rarr;</a>\n");
    out.push_str("        <a class=\"nav-link\" href=\"https://github.com/aeharding/mzd-kit/blob/main/docs/CAPABILITIES.md\" target=\"_blank\" rel=\"noopener\">Markdown Catalog &rarr;</a>\n");
    out.push_str("      </div>\n");
    out.push_str("    </aside>\n\n");

    // Main Generous Content Column
    out.push_str("    <div class=\"cap-main\">\n");
    out.push_str("      <header class=\"cap-hero\" id=\"capabilities\">\n");
    out.push_str(
        "        <p class=\"cap-eyebrow\">Mazda Connect Gen-1 &middot; Capability Catalog</p>\n",
    );
    out.push_str("        <h1>What your OS and your Mazda can exchange.</h1>\n");
    out.push_str("        <p class=\"cap-hero-sub\">A plain-English tour of everything your car shares with a custom OS&mdash;from the 7-inch screen and backup camera to Bose audio, steering controls, and battery safety. Safe defaults run out of the box, with full Linux root freedom and zero-interference opt-outs whenever you want direct control.</p>\n");
    out.push_str("      </header>\n\n");

    // Compact Filter + Search Toolbar
    out.push_str(
        "      <div class=\"cap-toolbar\" role=\"region\" aria-label=\"Filter capabilities\">\n",
    );
    out.push_str("        <div class=\"cap-filters\" role=\"group\" aria-label=\"Filter by verification status\">\n");
    let _ = writeln!(
        out,
        "          <button class=\"cap-filter-btn active\" type=\"button\" data-cap-filter=\"all\" aria-pressed=\"true\">All <span class=\"cap-count\">{}</span></button>",
        ALL_CAPABILITIES.len()
    );
    for &tier in VerificationStatus::ALL {
        let count = ALL_CAPABILITIES
            .iter()
            .filter(|&&id| capability_entry(id).status == tier)
            .count();
        let _ = writeln!(
            out,
            "          <button class=\"cap-filter-btn\" type=\"button\" data-cap-filter=\"{key}\" aria-pressed=\"false\"><span class=\"cap-dot {dot}\" aria-hidden=\"true\"></span>{lbl} <span class=\"cap-count\">{count}</span></button>",
            key = tier.filter_key(),
            dot = status_dot_class(tier),
            lbl = html_escape(tier.short_label()),
        );
    }
    out.push_str("        </div>\n");
    out.push_str("        <label class=\"cap-search-wrap\">\n");
    out.push_str("          <span class=\"sr-only\">Search capabilities</span>\n");
    out.push_str("          <input id=\"capSearch\" class=\"cap-search\" type=\"search\" placeholder=\"Search (e.g. Bose, camera, GPS, CarPlay)...\" autocomplete=\"off\" />\n");
    out.push_str("        </label>\n");
    out.push_str("      </div>\n");
    out.push_str("      <p id=\"capEmpty\" class=\"cap-empty\" hidden>No capabilities match that filter. Try clearing the search or choosing <strong>All</strong>.</p>\n\n");

    // 7 Generous Themed Chapters
    for &domain in CapabilityDomain::ALL {
        let mut entries: Vec<CapabilityEntry> = ALL_CAPABILITIES
            .iter()
            .map(|&id| capability_entry(id))
            .filter(|e| e.domain == domain)
            .collect();
        entries.sort_by_key(|e| status_sort_rank(e.status));

        let extra_cls = if domain == CapabilityDomain::StillDecodingAndLimits {
            " cap-chapter-limits"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "      <section class=\"cap-chapter{extra_cls}\" id=\"cap-{slug}\" data-cap-domain=\"{slug}\">",
            slug = domain.slug(),
        );
        let _ = writeln!(
            out,
            "        <header class=\"cap-chapter-head\">\n\
             \x20         <span class=\"cap-chapter-num\">Chapter {num}</span>\n\
             \x20         <div class=\"cap-chapter-title-row\">\n\
             \x20           <h2>{title}</h2>\n\
             \x20           <span class=\"cap-domain-count\">{count}</span>\n\
             \x20         </div>\n\
             \x20         <p>{summary}</p>\n\
             \x20       </header>",
            num = domain.chapter_num(),
            title = html_escape(domain.title()),
            count = entries.len(),
            summary = html_escape(domain.summary()),
        );

        if domain == CapabilityDomain::StillDecodingAndLimits {
            out.push_str("        <div class=\"cap-subgroup\" data-cap-subgroup=\"stock-gap\">\n");
            out.push_str("          <h3 class=\"cap-subhead\">Known in Mazda&rsquo;s factory software &mdash; still decoding</h3>\n");
            out.push_str("          <div class=\"cap-grid\">\n");
            for e in entries
                .iter()
                .filter(|e| e.status == VerificationStatus::KnownInStockNotDecoded)
            {
                out.push_str(&render_cap_card_html(e));
            }
            out.push_str("          </div>\n");
            out.push_str("        </div>\n");

            out.push_str(
                "        <div class=\"cap-subgroup\" data-cap-subgroup=\"not-possible\">\n",
            );
            out.push_str("          <h3 class=\"cap-subhead\">Permanent Gen-1 hardware &amp; zero-brick limits</h3>\n");
            out.push_str("          <div class=\"cap-grid\">\n");
            for e in entries
                .iter()
                .filter(|e| e.status == VerificationStatus::NotPossibleOnGen1)
            {
                out.push_str(&render_cap_card_html(e));
            }
            out.push_str("          </div>\n");
            out.push_str("        </div>\n");

            out.push_str("        <p class=\"cap-sim-callout\">Items marked <strong>Simulator only</strong> in earlier chapters (steering wheel angle, gear/parking brake, car customization settings, windshield HUD, live Bluetooth pairing, and door-unlock pre-wake) already work in the laptop simulator while awaiting live in-car verification.</p>\n");
        } else {
            out.push_str("        <div class=\"cap-grid\">\n");
            for e in &entries {
                out.push_str(&render_cap_card_html(e));
            }
            out.push_str("        </div>\n");
        }
        out.push_str("      </section>\n\n");
    }

    out.push_str("    </div>\n");
    out.push_str("  </div>\n");
    out
}

fn render_site_state_shm_fields_html() -> String {
    let mut out = String::new();
    for &f in ALL_STATE_SHM_FIELDS {
        let m = state_shm_field_meta(f);
        let _ = writeln!(
            out,
            "              <tr><td class=\"num\">{}..{}</td><td class=\"num\">{} B</td><td class=\"mono\">{}</td><td class=\"mono\">{}</td><td>{}</td></tr>",
            m.offset,
            m.offset + m.size,
            m.size,
            html_escape(m.name),
            html_escape(m.wire_type),
            render_inline_html(m.meaning),
        );
    }
    out
}

fn render_site_state_shm_flags_html() -> String {
    let mut out = String::new();
    for &flag in ALL_STATE_SHM_FLAGS {
        let m = state_shm_flag_meta(flag);
        let _ = writeln!(
            out,
            "          <span class=\"pill\"><b>{}</b>{}</span>",
            m.bit,
            html_escape(m.name),
        );
    }
    out
}

fn render_site_hal_events_html() -> String {
    let mut out = String::new();
    for &op in ALL_HAL_OPCODES {
        let m = hal_opcode_meta(op);
        if m.is_command {
            continue;
        }
        let _ = writeln!(
            out,
            "                <tr><td class=\"num\">0x{:04X}</td><td><code>{}</code> ({}) &mdash; {}</td></tr>",
            op as u16,
            html_escape(m.wire_name),
            render_inline_html(m.payload_spec),
            render_inline_html(m.site_brief),
        );
    }
    out
}

fn render_site_hal_commands_html() -> String {
    let mut out = String::new();
    for &op in ALL_HAL_OPCODES {
        let m = hal_opcode_meta(op);
        if !m.is_command {
            continue;
        }
        let _ = writeln!(
            out,
            "                <tr><td class=\"num\">0x{:04X}</td><td><code>{}</code> &mdash; {}</td></tr>",
            op as u16,
            html_escape(m.wire_name),
            render_inline_html(m.site_brief),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_capability_evidence_and_wire_links_exist_in_repo() {
        let root = repo_root();
        if let Err(errs) = verify_all_evidence_and_links(&root) {
            panic!("evidence/link verification failed:\n{}", errs.join("\n"));
        }
    }

    #[test]
    fn generated_docs_are_in_sync_with_mzd_protocol() {
        let root = repo_root();
        if let Err(errs) = sync_generated_docs(&root, true) {
            panic!(
                "generated docs drifted from mzd-protocol::catalog (run `cargo xtask docs`):\n{}",
                errs.join("\n")
            );
        }
    }

    #[test]
    fn marker_rewriter_preserves_surrounding_prose_and_fails_closed() {
        let doc =
            "Header\n<!-- generated:demo:start -->\nold\n<!-- generated:demo:end -->\nFooter\n";
        let updated = replace_marker_region(doc, "demo", "new line 1\nnew line 2\n").unwrap();
        assert_eq!(
            updated,
            "Header\n<!-- generated:demo:start -->\nnew line 1\nnew line 2\n<!-- generated:demo:end -->\nFooter\n"
        );

        assert!(replace_marker_region("no markers", "demo", "x").is_err());
        let dup =
            "<!-- generated:demo:start --><!-- generated:demo:start --><!-- generated:demo:end -->";
        assert!(replace_marker_region(dup, "demo", "x").is_err());
        let rev = "<!-- generated:demo:end -->\n<!-- generated:demo:start -->";
        assert!(replace_marker_region(rev, "demo", "x").is_err());
    }

    #[test]
    fn inline_markdown_to_html_escapes_html_safely() {
        assert_eq!(
            render_inline_html("Use `$MZD_DRM_DEVICE` (`< 50 ns`) & **never** `<script>`"),
            "Use <code>$MZD_DRM_DEVICE</code> (<code>&lt; 50 ns</code>) &amp; <strong>never</strong> <code>&lt;script&gt;</code>"
        );
    }

    #[test]
    fn repo_doc_hygiene_passes_cleanly() {
        let root = repo_root();
        if let Err(errs) = verify_doc_hygiene(&root) {
            panic!("doc hygiene verification failed:\n{}", errs.join("\n"));
        }
    }

    #[test]
    fn markdown_anchor_slugger_handles_formatting_and_duplicates() {
        let md = "\
# Intro\n\
## [`Foo` & **Bar**](README.md)\n\
## Intro\n\
## Intro\n\
```markdown\n\
# Not A Heading\n\
```\n";
        let anchors = collect_markdown_anchors(md);
        assert!(anchors.contains("intro"));
        assert!(anchors.contains("intro-1"));
        assert!(anchors.contains("intro-2"));
        assert!(anchors.contains("foo--bar"));
        assert!(!anchors.contains("not-a-heading"));
    }

    #[test]
    fn markdown_link_checker_catches_bad_paths_escapes_and_anchors() {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let tmp = TempDirGuard(
            std::env::temp_dir().join(format!("mzd-xtask-links-test-{}", std::process::id())),
        );
        let _ = fs::remove_dir_all(&tmp.0);
        fs::create_dir_all(tmp.0.join("docs")).unwrap();
        fs::write(
            tmp.0.join("docs/target.md"),
            "# Alpha\n\n## Alpha\n\n## `Beta` Section\n",
        )
        .unwrap();
        fs::write(
            tmp.0.join("docs/good.md"),
            "See [ok](target.md#alpha), [dup](target.md#alpha-1), [fmt](target.md#beta-section), \
             [ext](https://example.com/x), and `[ignored](missing.md#nope)`.\n\
             ```\n[fenced](missing.md#nope)\n```\n",
        )
        .unwrap();
        assert!(verify_markdown_links_and_anchors(
            &tmp.0,
            &[
                PathBuf::from("docs/good.md"),
                PathBuf::from("docs/target.md")
            ]
        )
        .is_ok());

        fs::write(
            tmp.0.join("docs/bad.md"),
            "```inline``` see [after-inline](still-missing.md)\n\
             literal ` then [after-odd-tick](odd-tick.md)\n\
             ``unclosed` [after-mismatch-tick](mismatch-tick.md)\n\
             [missing](nope.md)\n\
             [escape](../../etc/passwd)\n\
             [bad-anchor](target.md#alpha-2)\n",
        )
        .unwrap();
        let errs = verify_markdown_links_and_anchors(
            &tmp.0,
            &[
                PathBuf::from("docs/bad.md"),
                PathBuf::from("docs/target.md"),
            ],
        )
        .unwrap_err();
        assert_eq!(errs.len(), 6, "expected 6 link errors, got: {errs:?}");
        assert!(errs[0].contains("still-missing.md"));
        assert!(errs[1].contains("odd-tick.md"));
        assert!(errs[2].contains("mismatch-tick.md"));
        assert!(errs[3].contains("broken relative link"));
        assert!(errs[4].contains("escapes repository root"));
        assert!(errs[5].contains("broken heading anchor"));
    }

    #[test]
    fn retired_token_lint_catches_banned_tokens_and_passes_clean_text() {
        assert!(check_retired_tokens_in_text(
            "docs/clean.md",
            "i.MX6Q fused dual-core, MAX9259 + MAX9264, Hold Back while booting, VehicleSettingKey 0..=31"
        )
        .is_empty());

        let bad = "\
line1: quad-core Cortex-A9\n\
line2: paired with MAX9260 deserializer\n\
line3: MAX9265 deserializer\n\
line4: legacy 5 s escape hatch\n\
line5: VehicleSettingKey 0..=10\n\
line6: Split-TOOB dual-boot\n\
line7: send `M take` on hid.sock\n\
line8: send M untake and M keyframe\n\
line9: pass --debug-udp to cprxd\n";
        let errs = check_retired_tokens_in_text("docs/bad.md", bad);
        assert_eq!(
            errs.len(),
            10,
            "expected 10 retired-token errors, got: {errs:?}"
        );
        // Ensure `DRM takeover` never false-positives on `M take`.
        assert!(check_retired_tokens_in_text("docs/ok.md", "DRM takeover active").is_empty());

        // hello-cmu dependency honesty lint.
        let cargo_with_ab =
            "[dependencies]\nab_glyph = \"0.2\"\nlibc = \"0.2\"\nmzd-protocol = { path = \"x\" }\n";
        assert!(!check_hello_cmu_readme_dep_honesty(
            cargo_with_ab,
            "Built with **zero external crates beyond `libc`**."
        )
        .is_empty());
        assert!(check_hello_cmu_readme_dep_honesty(
            cargo_with_ab,
            "Uses `ab_glyph` for anti-aliased typography."
        )
        .is_empty());
    }

    #[test]
    fn wire_range_lint_catches_ambiguous_ranges_and_allows_valid_slices() {
        let valid = "\
frame[0..2], payload[0..len], lane[0..8], text[0..5], b[0..10], buf[0..2]\n\
p[1..=5], p[2..], 0x0100..=0x0120, tcp[0..4]\n";
        assert!(check_ambiguous_wire_ranges_in_text("docs/clean.md", valid).is_empty());

        let bad = "\
bad1: p[1..5] payload span\n\
bad2: 0x0100..0x0120 hex span\n";
        let errs = check_ambiguous_wire_ranges_in_text("docs/bad.md", bad);
        assert_eq!(errs.len(), 2, "expected 2 range errors, got: {errs:?}");
        assert!(errs[0].contains("p[1..5]"));
        assert!(errs[1].contains("0x0100..0x0120"));
    }
}
