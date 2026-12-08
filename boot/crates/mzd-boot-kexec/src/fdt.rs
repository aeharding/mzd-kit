// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure safe Rust Flattened Device Tree (FDT v17) parser and `/chosen` patcher.
//!
//! Used by `mzd-boot` Fast USB Live-CD Dev Boot to inject `mzd_boot.live_usb=1` (loop guard),
//! optional manifest `cmdline` tokens, and optional `linux,initrd-start` / `linux,initrd-end`
//! properties into the guest kernel's DTB in memory before `SYS_kexec_load`.

#![forbid(unsafe_code)]

use std::fmt;

/// Big-endian Devicetree Blob magic (`0xd00dfeed`).
pub const FDT_MAGIC: [u8; 4] = [0xd0, 0x0d, 0xfe, 0xed];
/// Minimum FDT v17 header size in bytes.
pub const FDT_HEADER_LEN: usize = 40;
/// Maximum FDT size accepted by `mzd-boot` (`2 MiB`).
pub const FDT_MAX_BYTES: usize = 2 * 1024 * 1024;

const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_NOP: u32 = 4;
const FDT_END: u32 = 9;

/// FDT parsing or patching error (fail-closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FdtError(pub String);

impl fmt::Display for FdtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FdtError {}

#[derive(Debug, Clone, Copy)]
struct FdtHeader {
    totalsize: usize,
    off_dt_struct: usize,
    off_dt_strings: usize,
    off_mem_rsvmap: usize,
    boot_cpuid_phys: u32,
    size_dt_strings: usize,
    size_dt_struct: usize,
}

fn checked_add(a: usize, b: usize, ctx: &str) -> Result<usize, FdtError> {
    a.checked_add(b)
        .ok_or_else(|| FdtError(format!("FDT arithmetic overflow in {ctx}")))
}

fn read_be_u32(buf: &[u8], off: usize) -> Result<u32, FdtError> {
    let end = checked_add(off, 4, "read_be_u32")?;
    if end > buf.len() {
        return Err(FdtError(format!(
            "FDT truncated reading u32 at offset {off} (len={})",
            buf.len()
        )));
    }
    Ok(u32::from_be_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
    ]))
}

fn read_be_u64(buf: &[u8], off: usize) -> Result<u64, FdtError> {
    let end = checked_add(off, 8, "read_be_u64")?;
    if end > buf.len() {
        return Err(FdtError(format!(
            "FDT truncated reading u64 at offset {off} (len={})",
            buf.len()
        )));
    }
    Ok(u64::from_be_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ]))
}

fn align4(v: usize) -> Result<usize, FdtError> {
    v.checked_add(3)
        .map(|n| n & !3)
        .ok_or_else(|| FdtError("FDT alignment overflow".to_string()))
}

fn parse_header(dtb: &[u8]) -> Result<FdtHeader, FdtError> {
    if dtb.len() < FDT_HEADER_LEN || dtb.len() > FDT_MAX_BYTES {
        return Err(FdtError(format!(
            "FDT size {} outside [{FDT_HEADER_LEN}, {FDT_MAX_BYTES}]",
            dtb.len()
        )));
    }
    if dtb[..4] != FDT_MAGIC {
        return Err(FdtError("missing FDT magic 0xd00dfeed".to_string()));
    }
    let totalsize = read_be_u32(dtb, 4)? as usize;
    let off_dt_struct = read_be_u32(dtb, 8)? as usize;
    let off_dt_strings = read_be_u32(dtb, 12)? as usize;
    let off_mem_rsvmap = read_be_u32(dtb, 16)? as usize;
    let version = read_be_u32(dtb, 20)?;
    let last_comp_version = read_be_u32(dtb, 24)?;
    let boot_cpuid_phys = read_be_u32(dtb, 28)?;
    let size_dt_strings = read_be_u32(dtb, 32)? as usize;
    let size_dt_struct = read_be_u32(dtb, 36)? as usize;

    if totalsize < FDT_HEADER_LEN || totalsize > dtb.len() {
        return Err(FdtError(format!(
            "invalid FDT totalsize {totalsize} for buffer len {}",
            dtb.len()
        )));
    }
    // Require FDT v17+ since header offset 36 (`size_dt_struct`) is defined in v17.
    if version < 17 || last_comp_version > 17 {
        return Err(FdtError(format!(
            "unsupported FDT version {version} (last_comp={last_comp_version}; require v17+)"
        )));
    }
    if off_dt_struct % 4 != 0 || off_mem_rsvmap % 8 != 0 {
        return Err(FdtError(
            "FDT struct or mem_rsvmap offset is unaligned".to_string(),
        ));
    }
    let struct_end = checked_add(off_dt_struct, size_dt_struct, "struct_end")?;
    let strings_end = checked_add(off_dt_strings, size_dt_strings, "strings_end")?;
    if struct_end > totalsize || strings_end > totalsize || off_mem_rsvmap > totalsize {
        return Err(FdtError("FDT section exceeds totalsize".to_string()));
    }

    Ok(FdtHeader {
        totalsize,
        off_dt_struct,
        off_dt_strings,
        off_mem_rsvmap,
        boot_cpuid_phys,
        size_dt_strings,
        size_dt_struct,
    })
}

fn read_cstr(buf: &[u8], off: usize) -> Result<(&str, usize), FdtError> {
    if off >= buf.len() {
        return Err(FdtError(
            "NUL-terminated string offset out of bounds".to_string(),
        ));
    }
    let tail = &buf[off..];
    let nul = tail
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| FdtError("unterminated FDT string".to_string()))?;
    let s = std::str::from_utf8(&tail[..nul])
        .map_err(|e| FdtError(format!("non-UTF-8 FDT string: {e}")))?;
    let consumed = checked_add(nul, 1, "cstr_len")?;
    Ok((s, consumed))
}

fn parse_mem_rsvmap(dtb: &[u8], hdr: &FdtHeader) -> Result<Vec<(u64, u64)>, FdtError> {
    let mut out = Vec::new();
    let mut off = hdr.off_mem_rsvmap;
    loop {
        let next_off = checked_add(off, 16, "mem_rsvmap")?;
        if next_off > hdr.totalsize {
            return Err(FdtError("unterminated FDT mem_rsvmap".to_string()));
        }
        let addr = read_be_u64(dtb, off)?;
        let size = read_be_u64(dtb, checked_add(off, 8, "mem_rsvmap_size")?)?;
        off = next_off;
        if addr == 0 && size == 0 {
            break;
        }
        out.push((addr, size));
        if out.len() > 256 {
            return Err(FdtError("excessive FDT mem_rsvmap entries".to_string()));
        }
    }
    Ok(out)
}

fn intern_string(strings: &mut Vec<u8>, name: &str) -> Result<u32, FdtError> {
    let needle = name.as_bytes();
    let mut pos = 0usize;
    while pos < strings.len() {
        let end = match strings[pos..].iter().position(|&b| b == 0) {
            Some(rel) => checked_add(pos, rel, "intern_string_end")?,
            None => break,
        };
        if &strings[pos..end] == needle {
            return u32::try_from(pos)
                .map_err(|_| FdtError("strings block offset exceeds u32".to_string()));
        }
        pos = checked_add(end, 1, "intern_string_next")?;
    }
    // Ensure any prior trailing non-NUL garbage cannot concatenate with newly interned name.
    if let Some(&last) = strings.last() {
        if last != 0 {
            strings.push(0);
        }
    }
    let off = strings.len();
    strings.extend_from_slice(needle);
    strings.push(0);
    u32::try_from(off).map_err(|_| FdtError("strings block offset exceeds u32".to_string()))
}

fn push_prop(out: &mut Vec<u8>, nameoff: u32, value: &[u8]) -> Result<(), FdtError> {
    let len_u32 =
        u32::try_from(value.len()).map_err(|_| FdtError("property exceeds u32".to_string()))?;
    out.extend_from_slice(&FDT_PROP.to_be_bytes());
    out.extend_from_slice(&len_u32.to_be_bytes());
    out.extend_from_slice(&nameoff.to_be_bytes());
    out.extend_from_slice(value);
    let pad = (4 - (value.len() % 4)) % 4;
    let new_len = checked_add(out.len(), pad, "prop_pad")?;
    out.resize(new_len, 0);
    Ok(())
}

/// Merge existing `/chosen/bootargs` with whitespace-separated tokens from `append_bootargs`
/// without duplicating any token already present.
pub fn merge_bootargs(
    existing: Option<&str>,
    append_bootargs: &[&str],
) -> Result<String, FdtError> {
    let mut tokens: Vec<String> = Vec::new();
    if let Some(raw) = existing {
        for tok in raw.split_whitespace() {
            tokens.push(tok.to_string());
        }
    }
    for group in append_bootargs {
        if group.bytes().any(|b| !(0x20..0x7f).contains(&b)) {
            return Err(FdtError(
                "bootargs contains non-printable ASCII or control characters".to_string(),
            ));
        }
        for tok in group.split_whitespace() {
            if !tokens.iter().any(|t| t == tok) {
                tokens.push(tok.to_string());
            }
        }
    }
    let joined = tokens.join(" ");
    if joined.len() > 2048 {
        return Err(FdtError(format!(
            "patched bootargs too long ({} bytes > 2048)",
            joined.len()
        )));
    }
    Ok(joined)
}

/// Patch a Devicetree Blob's `/chosen` node in memory:
/// - Appends any non-duplicate tokens from `append_bootargs` to `/chosen/bootargs`.
/// - When `initrd_range` is `Some((start, end))`, sets `/chosen/linux,initrd-start` and
///   `/chosen/linux,initrd-end` as 32-bit big-endian physical addresses.
/// - Strictly obeys Devicetree Spec §5.4.1 by emitting `/chosen` properties BEFORE any
///   child subnodes of `/chosen` (or at `/chosen`'s `FDT_END_NODE` if it has no children).
/// - Creates `/chosen` if absent and preserves all other nodes, properties, and `mem_rsvmap`
///   entries verbatim.
pub fn patch_fdt_chosen(
    dtb: &[u8],
    append_bootargs: &[&str],
    initrd_range: Option<(u32, u32)>,
) -> Result<Vec<u8>, FdtError> {
    if let Some((start, end)) = initrd_range {
        if end <= start {
            return Err(FdtError(format!(
                "invalid initrd range [0x{start:08x}..0x{end:08x})"
            )));
        }
    }

    let hdr = parse_header(dtb)?;
    let rsvmap = parse_mem_rsvmap(dtb, &hdr)?;
    let struct_end = checked_add(hdr.off_dt_struct, hdr.size_dt_struct, "struct_slice")?;
    let strings_end = checked_add(hdr.off_dt_strings, hdr.size_dt_strings, "strings_slice")?;
    let struct_slice = &dtb[hdr.off_dt_struct..struct_end];
    let orig_strings = &dtb[hdr.off_dt_strings..strings_end];

    let mut new_strings = orig_strings.to_vec();
    let mut new_struct = Vec::with_capacity(checked_add(struct_slice.len(), 256, "new_struct")?);

    let mut pos = 0usize;
    let mut depth = 0usize;
    let mut in_chosen = false;
    let mut saw_chosen = false;
    let mut chosen_emitted = false;
    let mut existing_bootargs: Option<String> = None;
    let mut saw_end = false;

    while pos < struct_slice.len() {
        let token = read_be_u32(struct_slice, pos)?;
        pos = checked_add(pos, 4, "token")?;
        match token {
            FDT_BEGIN_NODE => {
                let (name, consumed) = read_cstr(struct_slice, pos)?;
                let padded = align4(consumed)?;
                let name_end = checked_add(pos, padded, "node_name_end")?;
                if name_end > struct_slice.len() {
                    return Err(FdtError("FDT node name exceeds struct block".to_string()));
                }
                // Devicetree Spec §5.4.1: all properties of `/chosen` MUST precede any child
                // subnode under `/chosen`! Emit patched `/chosen` props before the first child.
                if in_chosen && depth == 2 && !chosen_emitted {
                    emit_chosen_updates(
                        &mut new_struct,
                        &mut new_strings,
                        existing_bootargs.as_deref(),
                        append_bootargs,
                        initrd_range,
                    )?;
                    chosen_emitted = true;
                }
                depth = checked_add(depth, 1, "depth_inc")?;
                if depth == 2 && name == "chosen" {
                    in_chosen = true;
                    saw_chosen = true;
                    chosen_emitted = false;
                    existing_bootargs = None;
                }
                new_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
                new_struct.extend_from_slice(&struct_slice[pos..name_end]);
                pos = name_end;
            }
            FDT_END_NODE => {
                if depth == 0 {
                    return Err(FdtError("unbalanced FDT_END_NODE".to_string()));
                }
                if depth == 2 && in_chosen {
                    if !chosen_emitted {
                        emit_chosen_updates(
                            &mut new_struct,
                            &mut new_strings,
                            existing_bootargs.as_deref(),
                            append_bootargs,
                            initrd_range,
                        )?;
                        chosen_emitted = true;
                    }
                    in_chosen = false;
                } else if depth == 1 && !saw_chosen {
                    // Synthesize `/chosen` right before root node closes.
                    new_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
                    new_struct.extend_from_slice(b"chosen\0\0");
                    emit_chosen_updates(
                        &mut new_struct,
                        &mut new_strings,
                        None,
                        append_bootargs,
                        initrd_range,
                    )?;
                    new_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());
                    saw_chosen = true;
                }
                depth -= 1;
                new_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());
            }
            FDT_PROP => {
                let len = read_be_u32(struct_slice, pos)? as usize;
                let nameoff =
                    read_be_u32(struct_slice, checked_add(pos, 4, "prop_nameoff")?)? as usize;
                pos = checked_add(pos, 8, "prop_hdr")?;
                let padded = align4(len)?;
                let prop_end = checked_add(pos, padded, "prop_end")?;
                if prop_end > struct_slice.len() {
                    return Err(FdtError("FDT property exceeds struct block".to_string()));
                }
                let val_end = checked_add(pos, len, "prop_val_end")?;
                let val = &struct_slice[pos..val_end];
                let (prop_name, _) = read_cstr(orig_strings, nameoff)?;
                pos = prop_end;

                if in_chosen && depth == 2 {
                    if prop_name == "bootargs" {
                        let end = val.iter().position(|&b| b == 0).unwrap_or(val.len());
                        let s = std::str::from_utf8(&val[..end]).map_err(|e| {
                            FdtError(format!("non-UTF-8 existing /chosen/bootargs: {e}"))
                        })?;
                        existing_bootargs = Some(s.to_string());
                        continue;
                    }
                    if initrd_range.is_some()
                        && (prop_name == "linux,initrd-start" || prop_name == "linux,initrd-end")
                    {
                        continue;
                    }
                }
                push_prop(&mut new_struct, nameoff as u32, val)?;
            }
            FDT_NOP => {
                new_struct.extend_from_slice(&FDT_NOP.to_be_bytes());
            }
            FDT_END => {
                if depth != 0 {
                    return Err(FdtError("FDT_END reached with unclosed nodes".to_string()));
                }
                new_struct.extend_from_slice(&FDT_END.to_be_bytes());
                saw_end = true;
                break;
            }
            other => {
                return Err(FdtError(format!("unknown FDT token 0x{other:08x}")));
            }
        }
    }

    if !saw_end || depth != 0 {
        return Err(FdtError(
            "FDT missing FDT_END or unbalanced tree".to_string(),
        ));
    }

    // Reassemble canonical 8-byte-aligned FDT v17 blob:
    // [0..40]: header, [40..48]: zero pad, [48..]: mem_rsvmap, struct block, strings block.
    let off_mem_rsvmap = 48usize;
    let rsvmap_bytes = rsvmap
        .len()
        .checked_add(1)
        .and_then(|n| n.checked_mul(16))
        .ok_or_else(|| FdtError("FDT mem_rsvmap size overflow".to_string()))?;
    let off_dt_struct = checked_add(off_mem_rsvmap, rsvmap_bytes, "off_dt_struct")?;
    let size_dt_struct = new_struct.len();
    let off_dt_strings = checked_add(off_dt_struct, size_dt_struct, "off_dt_strings")?;
    let size_dt_strings = new_strings.len();
    let totalsize = align4(checked_add(off_dt_strings, size_dt_strings, "totalsize")?)?;

    if totalsize > FDT_MAX_BYTES {
        return Err(FdtError(format!(
            "patched FDT size {totalsize} exceeds {FDT_MAX_BYTES}"
        )));
    }

    let mut out = Vec::with_capacity(totalsize);
    out.extend_from_slice(&FDT_MAGIC);
    out.extend_from_slice(&(totalsize as u32).to_be_bytes());
    out.extend_from_slice(&(off_dt_struct as u32).to_be_bytes());
    out.extend_from_slice(&(off_dt_strings as u32).to_be_bytes());
    out.extend_from_slice(&(off_mem_rsvmap as u32).to_be_bytes());
    out.extend_from_slice(&17u32.to_be_bytes()); // version
    out.extend_from_slice(&16u32.to_be_bytes()); // last_comp_version
    out.extend_from_slice(&hdr.boot_cpuid_phys.to_be_bytes());
    out.extend_from_slice(&(size_dt_strings as u32).to_be_bytes());
    out.extend_from_slice(&(size_dt_struct as u32).to_be_bytes());
    out.resize(off_mem_rsvmap, 0);

    for (addr, size) in rsvmap {
        out.extend_from_slice(&addr.to_be_bytes());
        out.extend_from_slice(&size.to_be_bytes());
    }
    out.extend_from_slice(&0u64.to_be_bytes());
    out.extend_from_slice(&0u64.to_be_bytes());

    out.extend_from_slice(&new_struct);
    out.extend_from_slice(&new_strings);
    out.resize(totalsize, 0);
    Ok(out)
}

fn emit_chosen_updates(
    new_struct: &mut Vec<u8>,
    new_strings: &mut Vec<u8>,
    existing_bootargs: Option<&str>,
    append_bootargs: &[&str],
    initrd_range: Option<(u32, u32)>,
) -> Result<(), FdtError> {
    if existing_bootargs.is_some() || !append_bootargs.is_empty() {
        let merged = merge_bootargs(existing_bootargs, append_bootargs)?;
        let mut val = merged.into_bytes();
        val.push(0);
        let off = intern_string(new_strings, "bootargs")?;
        push_prop(new_struct, off, &val)?;
    }
    if let Some((start, end)) = initrd_range {
        let start_off = intern_string(new_strings, "linux,initrd-start")?;
        push_prop(new_struct, start_off, &start.to_be_bytes())?;
        let end_off = intern_string(new_strings, "linux,initrd-end")?;
        push_prop(new_struct, end_off, &end.to_be_bytes())?;
    }
    Ok(())
}

/// Read a raw property value directly under `/chosen` (returns `None` if absent).
pub fn read_chosen_property(dtb: &[u8], prop_name: &str) -> Result<Option<Vec<u8>>, FdtError> {
    let hdr = parse_header(dtb)?;
    let struct_end = checked_add(hdr.off_dt_struct, hdr.size_dt_struct, "read_struct")?;
    let strings_end = checked_add(hdr.off_dt_strings, hdr.size_dt_strings, "read_strings")?;
    let struct_slice = &dtb[hdr.off_dt_struct..struct_end];
    let strings = &dtb[hdr.off_dt_strings..strings_end];

    let mut pos = 0usize;
    let mut depth = 0usize;
    let mut in_chosen = false;

    while pos < struct_slice.len() {
        let token = read_be_u32(struct_slice, pos)?;
        pos = checked_add(pos, 4, "read_token")?;
        match token {
            FDT_BEGIN_NODE => {
                let (name, consumed) = read_cstr(struct_slice, pos)?;
                let padded = align4(consumed)?;
                let name_end = checked_add(pos, padded, "read_name_end")?;
                if name_end > struct_slice.len() {
                    return Err(FdtError("FDT node name exceeds struct block".to_string()));
                }
                depth = checked_add(depth, 1, "read_depth")?;
                if depth == 2 && name == "chosen" {
                    in_chosen = true;
                }
                pos = name_end;
            }
            FDT_END_NODE => {
                if depth == 0 {
                    return Err(FdtError("unbalanced FDT_END_NODE".to_string()));
                }
                if depth == 2 && in_chosen {
                    in_chosen = false;
                }
                depth -= 1;
            }
            FDT_PROP => {
                let len = read_be_u32(struct_slice, pos)? as usize;
                let nameoff =
                    read_be_u32(struct_slice, checked_add(pos, 4, "read_nameoff")?)? as usize;
                pos = checked_add(pos, 8, "read_prop_hdr")?;
                let padded = align4(len)?;
                let prop_end = checked_add(pos, padded, "read_prop_end")?;
                if prop_end > struct_slice.len() {
                    return Err(FdtError("FDT property exceeds struct block".to_string()));
                }
                let val_end = checked_add(pos, len, "read_val_end")?;
                let val = &struct_slice[pos..val_end];
                let (name, _) = read_cstr(strings, nameoff)?;
                pos = prop_end;
                if in_chosen && depth == 2 && name == prop_name {
                    return Ok(Some(val.to_vec()));
                }
            }
            FDT_NOP => {}
            FDT_END => break,
            other => return Err(FdtError(format!("unknown FDT token 0x{other:08x}"))),
        }
    }
    Ok(None)
}

/// Read `/chosen/bootargs` as UTF-8 string (stripping trailing NUL).
pub fn read_chosen_bootargs(dtb: &[u8]) -> Result<Option<String>, FdtError> {
    match read_chosen_property(dtb, "bootargs")? {
        Some(raw) => {
            let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let s = std::str::from_utf8(&raw[..end])
                .map_err(|e| FdtError(format!("non-UTF-8 bootargs: {e}")))?;
            Ok(Some(s.to_string()))
        }
        None => Ok(None),
    }
}

/// Read a 32-bit big-endian integer property directly under `/chosen`.
pub fn read_chosen_u32(dtb: &[u8], prop_name: &str) -> Result<Option<u32>, FdtError> {
    match read_chosen_property(dtb, prop_name)? {
        Some(raw) if raw.len() == 4 => {
            Ok(Some(u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]])))
        }
        Some(raw) => Err(FdtError(format!(
            "/chosen/{prop_name} has length {} (expected 4)",
            raw.len()
        ))),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_dtb(include_chosen: bool, bootargs: Option<&str>) -> Vec<u8> {
        let mut strings = Vec::new();
        let mut st = Vec::new();
        // root "/"
        st.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        st.extend_from_slice(&[0u8; 4]);
        let compat_off = intern_string(&mut strings, "compatible").unwrap();
        push_prop(&mut st, compat_off, b"mazda,gen1-cmu\0").unwrap();

        if include_chosen {
            st.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
            st.extend_from_slice(b"chosen\0\0");
            if let Some(args) = bootargs {
                let ba_off = intern_string(&mut strings, "bootargs").unwrap();
                let mut v = args.as_bytes().to_vec();
                v.push(0);
                push_prop(&mut st, ba_off, &v).unwrap();
            }
            // Nested child node under /chosen whose own `bootargs` property must stay untouched
            // AND must appear AFTER all `/chosen` properties (Devicetree Spec §5.4.1).
            st.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
            st.extend_from_slice(b"sub\0");
            let sub_ba_off = intern_string(&mut strings, "bootargs").unwrap();
            push_prop(&mut st, sub_ba_off, b"nested-unchanged\0").unwrap();
            st.extend_from_slice(&FDT_END_NODE.to_be_bytes());

            st.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        }

        // close root
        st.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        st.extend_from_slice(&FDT_END.to_be_bytes());

        let off_mem_rsvmap = 48usize;
        let rsv_len = 32usize; // 1 entry + terminator
        let off_dt_struct = off_mem_rsvmap + rsv_len;
        let off_dt_strings = off_dt_struct + st.len();
        let totalsize = align4(off_dt_strings + strings.len()).unwrap();

        let mut blob = Vec::with_capacity(totalsize);
        blob.extend_from_slice(&FDT_MAGIC);
        blob.extend_from_slice(&(totalsize as u32).to_be_bytes());
        blob.extend_from_slice(&(off_dt_struct as u32).to_be_bytes());
        blob.extend_from_slice(&(off_dt_strings as u32).to_be_bytes());
        blob.extend_from_slice(&(off_mem_rsvmap as u32).to_be_bytes());
        blob.extend_from_slice(&17u32.to_be_bytes());
        blob.extend_from_slice(&16u32.to_be_bytes());
        blob.extend_from_slice(&0u32.to_be_bytes());
        blob.extend_from_slice(&(strings.len() as u32).to_be_bytes());
        blob.extend_from_slice(&(st.len() as u32).to_be_bytes());
        blob.resize(off_mem_rsvmap, 0);
        // 1 reserved region + terminator
        blob.extend_from_slice(&0x1800_0000u64.to_be_bytes());
        blob.extend_from_slice(&0x0030_0000u64.to_be_bytes());
        blob.extend_from_slice(&0u64.to_be_bytes());
        blob.extend_from_slice(&0u64.to_be_bytes());
        blob.extend_from_slice(&st);
        blob.extend_from_slice(&strings);
        blob.resize(totalsize, 0);
        blob
    }

    /// Verify Devicetree Spec §5.4.1: inside every node, NO `FDT_PROP` appears after a child `FDT_BEGIN_NODE`.
    fn assert_props_precede_subnodes(dtb: &[u8]) {
        let hdr = parse_header(dtb).unwrap();
        let st = &dtb[hdr.off_dt_struct..hdr.off_dt_struct + hdr.size_dt_struct];
        let mut pos = 0usize;
        let mut saw_child_stack: Vec<bool> = Vec::new();
        while pos < st.len() {
            let tok = read_be_u32(st, pos).unwrap();
            pos += 4;
            match tok {
                FDT_BEGIN_NODE => {
                    if let Some(parent_saw_child) = saw_child_stack.last_mut() {
                        *parent_saw_child = true;
                    }
                    let (_, consumed) = read_cstr(st, pos).unwrap();
                    pos += align4(consumed).unwrap();
                    saw_child_stack.push(false);
                }
                FDT_END_NODE => {
                    saw_child_stack.pop().unwrap();
                }
                FDT_PROP => {
                    assert!(
                        !*saw_child_stack.last().unwrap(),
                        "Devicetree Spec §5.4.1 violated: FDT_PROP emitted after child subnode"
                    );
                    let len = read_be_u32(st, pos).unwrap() as usize;
                    pos += 8 + align4(len).unwrap();
                }
                FDT_NOP => {}
                FDT_END => break,
                other => panic!("unexpected token {other}"),
            }
        }
    }

    #[test]
    fn patches_existing_chosen_with_subnode_respecting_spec_ordering() {
        let orig = build_synthetic_dtb(true, Some("console=ttymxc1,115200 quiet"));
        let patched = patch_fdt_chosen(
            &orig,
            &["mzd_boot.live_usb=1", "quiet"],
            Some((0x1c00_0000, 0x1c45_0000)),
        )
        .expect("patch ok");

        assert_props_precede_subnodes(&patched);
        assert_eq!(
            read_chosen_bootargs(&patched).unwrap().as_deref(),
            Some("console=ttymxc1,115200 quiet mzd_boot.live_usb=1")
        );
        assert_eq!(
            read_chosen_u32(&patched, "linux,initrd-start").unwrap(),
            Some(0x1c00_0000)
        );
        assert_eq!(
            read_chosen_u32(&patched, "linux,initrd-end").unwrap(),
            Some(0x1c45_0000)
        );

        // Re-patching must remain idempotent and keep valid property ordering.
        let repatched = patch_fdt_chosen(
            &patched,
            &["mzd_boot.live_usb=1"],
            Some((0x1c00_0000, 0x1c50_0000)),
        )
        .expect("repatch ok");
        assert_props_precede_subnodes(&repatched);
        assert_eq!(
            read_chosen_bootargs(&repatched).unwrap().as_deref(),
            Some("console=ttymxc1,115200 quiet mzd_boot.live_usb=1")
        );
        assert_eq!(
            read_chosen_u32(&repatched, "linux,initrd-end").unwrap(),
            Some(0x1c50_0000)
        );
        // Verify mem_rsvmap was preserved!
        let hdr = parse_header(&repatched).unwrap();
        assert_eq!(
            parse_mem_rsvmap(&repatched, &hdr).unwrap(),
            vec![(0x1800_0000, 0x0030_0000)]
        );
    }

    #[test]
    fn synthesizes_chosen_node_when_absent_and_rejects_v16_and_bad_fdt() {
        let orig = build_synthetic_dtb(false, None);
        assert_eq!(read_chosen_bootargs(&orig).unwrap(), None);

        let patched = patch_fdt_chosen(&orig, &["mzd_boot.live_usb=1"], None).expect("patch ok");
        assert_props_precede_subnodes(&patched);
        assert_eq!(
            read_chosen_bootargs(&patched).unwrap().as_deref(),
            Some("mzd_boot.live_usb=1")
        );

        // Reject FDT v16 (header lacks v17 size_dt_struct at offset 36).
        let mut v16 = orig.clone();
        v16[20..24].copy_from_slice(&16u32.to_be_bytes());
        assert!(patch_fdt_chosen(&v16, &["mzd_boot.live_usb=1"], None).is_err());

        assert!(patch_fdt_chosen(b"not-a-dtb", &["mzd_boot.live_usb=1"], None).is_err());
        assert!(patch_fdt_chosen(&orig, &["mzd_boot.live_usb=1"], Some((0x2000, 0x2000))).is_err());
    }
}
