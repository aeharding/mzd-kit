// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask docs [--check]` — Single-source-of-truth documentation generator & drift checker.
//!
//! Reads the compiler-enforced capability and wire-ABI metadata from `mzd_protocol::catalog` and:
//! 1. Verifies every `VerifiedOnCar` / `VerifiedOnBench` claim references a real file & verbatim
//!    symbol in this repository, and every `WireRef` points to an existing doc/site target.
//! 2. Rewrites only the content between `<!-- generated:<region>:start -->` and
//!    `<!-- generated:<region>:end -->` markers in:
//!    - `docs/CAPABILITIES.md`
//!    - `docs/PROTOCOL_V1.md`
//!    - `docs/site/index.html`
//! 3. With `--check`, fails non-zero on any drift with a concise hint to run `cargo xtask docs`.

#![forbid(unsafe_code)]

use mzd_protocol::{
    audio_eq_param_meta, capability_entry, hal_opcode_meta, state_shm_field_meta,
    state_shm_flag_meta, vehicle_setting_key_meta, CapabilityDomain, CapabilityEntry,
    VerificationStatus, WireRef, ALL_AUDIO_EQ_PARAMS, ALL_CAPABILITIES, ALL_HAL_OPCODES,
    ALL_STATE_SHM_FIELDS, ALL_STATE_SHM_FLAGS, ALL_VEHICLE_SETTING_KEYS,
};
use std::collections::{BTreeMap, HashSet};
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

    match sync_generated_docs(&root, check_only) {
        Ok(changed) => {
            if check_only {
                println!(
                    "xtask docs --check: OK (all evidence verified; 0 drifted regions across 3 files)"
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
        Err(errs) => {
            for e in errs {
                eprintln!("xtask docs error: {e}");
            }
            if check_only {
                eprintln!("hint: run `cargo xtask docs` to regenerate synced doc regions");
            }
            ExitCode::FAILURE
        }
    }
}

fn is_safe_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') {
        return false;
    }
    let p = Path::new(rel);
    p.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

fn github_slug(heading: &str) -> String {
    let mut slug = String::with_capacity(heading.len());
    for ch in heading.trim().chars() {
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

fn collect_markdown_anchors(md: &str) -> HashSet<String> {
    let mut anchors = HashSet::new();
    let mut in_fence = false;
    for line in md.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('#') {
            let heading = rest.trim_start_matches('#');
            if heading.starts_with(' ') {
                anchors.insert(github_slug(heading.trim()));
            }
        }
    }
    anchors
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
    let targets: [(&str, Vec<(&str, String)>); 3] = [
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
}
