// SPDX-License-Identifier: GPL-3.0-or-later
//! 6-Layer Fail-Closed Pre-Flight Armor for Phase 2B Option A2 / Split-TOOB installs (`#53`).
//!
//! Strictly **read-only** helpers:
//! - **Layer 1 (`verify_bootloader_allowlist`):** Read-only verification of `mtd0` (IBS) and
//!   `mtd2` (IBC) against explicit SHA-256 allowlists plus `mtd1[0] == 0xff` (normal boot flag).
//!   Never opens SPI NOR writable; `validate_target_path` unconditionally blocks `mtd*` writes.
//! - **Layer 2 (`verify_clean_canvas`):** Read-only verification that `/dev/ffx00` tail sectors
//!   `7,789..44,743` are 100% `0xfe` (fresh install) AND optional `/dev/mmcblk0boot1` is either
//!   100% blank (`0x00` / `0xff`, size `>= 512 KiB`) or carries a known Greenlight magic header
//!   on `--allow-upgrade` (rejecting any unknown third-party content fail-closed!).

use crate::sha256::{Digest, Sha256};
use crate::{FFX_ERASED_FILL_BYTE, OptionA2Error, is_valid_option_a2_toob_for_total};
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::Path;

/// Maximum bounded read size for SPI NOR partitions (`mtd0` 64 KiB, `mtd1` 64 KiB, `mtd2` 128 KiB).
pub const MAX_MTD_PREFLIGHT_BYTES: u64 = 1024 * 1024;
/// Minimum required `/dev/mmcblk0boot1` partition size (`512 KiB`; dynamic — never hardcoded 1 MiB!).
pub const MIN_BOOT1_BYTES: u64 = 512 * 1024;
/// Maximum bounded read size for `/dev/mmcblk0boot1` clean-canvas check (`16 MiB`).
pub const MAX_BOOT1_BYTES: u64 = 16 * 1024 * 1024;

/// Default recognized Greenlight `mmcblk0boot1` offset-0 magic permitted on `--allow-upgrade`
/// (`"GLC1"` control header at offset `0x00000`, aligned with `greenlight-persist` Track 3 #54).
pub const DEFAULT_GREENLIGHT_BOOT1_MAGICS: &[&[u8; 4]] = &[b"GLC1"];

/// Read-only Layer-1 bootloader allowlist check result.
#[derive(Debug, Clone)]
pub struct BootloaderPreflightReport {
    pub mtd0_bytes: u64,
    pub mtd0_sha256: Digest,
    pub mtd1_first_byte: u8,
    pub mtd2_bytes: u64,
    pub mtd2_sha256: Digest,
}

/// Read-only Layer-2 `mmcblk0boot1` clean-canvas check status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boot1CanvasState {
    BlankZero,
    BlankFf,
    ExistingGreenlight([u8; 4]),
}

/// Read-only Layer-2 clean-canvas pre-flight result.
#[derive(Debug, Clone)]
pub struct CleanCanvasReport {
    pub ffx00_tail_erased_fe: bool,
    pub ffx00_is_existing_option_a2: bool,
    pub boot1_bytes: Option<u64>,
    pub boot1_state: Option<Boot1CanvasState>,
}

fn open_ro_nofollow(path: &Path) -> Result<std::fs::File, OptionA2Error> {
    let sym = std::fs::symlink_metadata(path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", path.display())))?;
    if sym.file_type().is_symlink() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink in pre-flight check: {}",
            path.display()
        )));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(path)
        .map_err(|e| OptionA2Error::Io(format!("open {} RO: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| OptionA2Error::Io(format!("fstat {}: {e}", path.display())))?;
    let ft = meta.file_type();
    if !ft.is_file() && !ft.is_char_device() && !ft.is_block_device() {
        return Err(OptionA2Error::InvalidInput(format!(
            "{} is not a readable file/device",
            path.display()
        )));
    }
    Ok(file)
}

fn hash_stream_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<(Digest, u64, Option<u8>), OptionA2Error> {
    let mut file = open_ro_nofollow(path)?;
    let mut hasher = Sha256::new();
    // Heap-allocated to stay well inside Stock Linux 3.0.35's 128 KiB `RLIMIT_STACK`.
    let mut buf = vec![0u8; 65_536];
    let mut total: u64 = 0;
    let mut first_byte: Option<u8> = None;

    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        if first_byte.is_none() {
            first_byte = Some(buf[0]);
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(OptionA2Error::InvalidInput(format!(
                "{} exceeds bounded pre-flight read cap {max_bytes} bytes",
                path.display()
            )));
        }
        hasher.update(&buf[..n]);
    }
    if total == 0 {
        return Err(OptionA2Error::InvalidInput(format!(
            "{} is empty (0 bytes)",
            path.display()
        )));
    }
    Ok((hasher.finalize(), total, first_byte))
}

/// **Layer 1 Fail-Closed Armor:** Verify read-only `mtd0` (IBS) and `mtd2` (IBC) SHA-256 digests
/// against explicit operator allowlists AND confirm `mtd1[0] == 0xff` (factory boot-select flag
/// routing IBS -> `mtd2` IBC1 -> `/dev/ffx00`).
pub fn verify_bootloader_allowlist(
    mtd0_path: &Path,
    mtd1_path: &Path,
    mtd2_path: &Path,
    allowed_mtd0_sha256: &[Digest],
    allowed_mtd2_sha256: &[Digest],
) -> Result<BootloaderPreflightReport, OptionA2Error> {
    if allowed_mtd0_sha256.is_empty() || allowed_mtd2_sha256.is_empty() {
        return Err(OptionA2Error::SafetyInterlock(
            "Layer 1 bootloader pre-flight requires non-empty mtd0 and mtd2 SHA-256 allowlists"
                .to_string(),
        ));
    }

    let (mtd0_sha256, mtd0_bytes, _) = hash_stream_bounded(mtd0_path, MAX_MTD_PREFLIGHT_BYTES)?;
    if !allowed_mtd0_sha256.contains(&mtd0_sha256) {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "Layer 1 REFUSED: {} SHA-256 {mtd0_sha256} is NOT in the verified IBS allowlist",
            mtd0_path.display()
        )));
    }

    let (_, _, mtd1_first) = hash_stream_bounded(mtd1_path, MAX_MTD_PREFLIGHT_BYTES)?;
    let mtd1_first_byte = mtd1_first.ok_or_else(|| {
        OptionA2Error::SafetyInterlock(format!("Layer 1 REFUSED: {} is empty", mtd1_path.display()))
    })?;
    if mtd1_first_byte != 0xff {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "Layer 1 REFUSED: {}[0] = 0x{mtd1_first_byte:02x} (expected 0xff for normal mtd2-ibc1 boot; CMU appears to be in mtd3-ibc2 recovery mode)",
            mtd1_path.display()
        )));
    }

    let (mtd2_sha256, mtd2_bytes, _) = hash_stream_bounded(mtd2_path, MAX_MTD_PREFLIGHT_BYTES)?;
    if !allowed_mtd2_sha256.contains(&mtd2_sha256) {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "Layer 1 REFUSED: {} SHA-256 {mtd2_sha256} is NOT in the verified IBC allowlist",
            mtd2_path.display()
        )));
    }

    Ok(BootloaderPreflightReport {
        mtd0_bytes,
        mtd0_sha256,
        mtd1_first_byte,
        mtd2_bytes,
        mtd2_sha256,
    })
}

/// **Layer 2 (`mmcblk0boot1`) Clean-Canvas Check:** Strictly read-only inspection verifying that
/// `boot1_path` is `>= 512 KiB` and is either 100% `0x00`, 100% `0xff`, or (ONLY when
/// `allow_existing_greenlight == true`) begins with a known Greenlight magic (`GLB1` / `GLP1` or
/// caller-supplied `allowed_magics`). Any other non-blank content fails closed!
pub fn verify_boot1_clean_canvas(
    boot1_path: &Path,
    allow_existing_greenlight: bool,
    allowed_magics: &[&[u8; 4]],
) -> Result<(u64, Boot1CanvasState), OptionA2Error> {
    let mut file = open_ro_nofollow(boot1_path)?;
    // Heap-allocated to stay well inside Stock Linux 3.0.35's 128 KiB `RLIMIT_STACK`.
    let mut buf = vec![0u8; 65_536];
    let mut total: u64 = 0;
    let mut all_zero = true;
    let mut all_ff = true;
    let mut first4 = [0u8; 4];
    let mut have_first4 = 0usize;

    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", boot1_path.display())))?;
        if n == 0 {
            break;
        }
        if have_first4 < 4 {
            let take = (4 - have_first4).min(n);
            first4[have_first4..have_first4 + take].copy_from_slice(&buf[..take]);
            have_first4 += take;
        }
        if all_zero && buf[..n].iter().any(|&b| b != 0x00) {
            all_zero = false;
        }
        if all_ff && buf[..n].iter().any(|&b| b != 0xff) {
            all_ff = false;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_BOOT1_BYTES {
            return Err(OptionA2Error::InvalidInput(format!(
                "{} exceeds bounded boot1 read cap {MAX_BOOT1_BYTES} bytes",
                boot1_path.display()
            )));
        }
    }

    if total < MIN_BOOT1_BYTES {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "Layer 2 REFUSED: {} size {total} bytes < minimum {MIN_BOOT1_BYTES} bytes (512 KiB)",
            boot1_path.display()
        )));
    }
    if all_zero {
        return Ok((total, Boot1CanvasState::BlankZero));
    }
    if all_ff {
        return Ok((total, Boot1CanvasState::BlankFf));
    }
    if allow_existing_greenlight {
        if allowed_magics
            .iter()
            .any(|m| m.as_slice() == first4.as_slice())
        {
            return Ok((total, Boot1CanvasState::ExistingGreenlight(first4)));
        }
        if let Ok(Some(_mzf1)) = crate::mzf1::read_mzf1_anchor(boot1_path) {
            return Ok((
                total,
                Boot1CanvasState::ExistingGreenlight(crate::mzf1::MZF1_MAGIC),
            ));
        }
        if let Ok(Some(_mzb1)) = mzd_boot_layout::mzb1_io::read_mzb1_from_boot1(boot1_path, true) {
            return Ok((
                total,
                Boot1CanvasState::ExistingGreenlight(mzd_boot_layout::mzb1::MZB1_MAGIC),
            ));
        }
        if mzd_boot_layout::mzb1_io::has_legacy_v1_mzb1_on_boot1(boot1_path, true).unwrap_or(false)
        {
            return Ok((
                total,
                Boot1CanvasState::ExistingGreenlight(mzd_boot_layout::mzb1::MZB1_MAGIC),
            ));
        }
    }

    Err(OptionA2Error::SafetyInterlock(format!(
        "Layer 2 REFUSED: {} is NOT blank (first 4 bytes {:02x} {:02x} {:02x} {:02x}); refusing to overwrite unknown eMMC boot1 data",
        boot1_path.display(),
        first4[0],
        first4[1],
        first4[2],
        first4[3]
    )))
}

/// **Layer 2 Clean-Canvas Check (`/dev/ffx00` tail + optional `/dev/mmcblk0boot1`):**
/// - Fresh install (`allow_upgrade == false`): requires `/dev/ffx00` tail `7,789..44,743` to be
///   100% `0xfe` AND (if `boot1_path` is provided) `boot1` to be 100% `0x00` or `0xff`.
/// - Upgrade (`allow_upgrade == true`): permits non-`0xfe` tail ONLY if live sector 0 is a valid
///   existing Option A2 / Split-TOOB table, and permits existing Greenlight magic on `boot1`.
pub fn verify_clean_canvas(
    ffx00_path: &Path,
    boot1_path: Option<&Path>,
    allow_upgrade: bool,
    allowed_boot1_magics: &[&[u8; 4]],
) -> Result<CleanCanvasReport, OptionA2Error> {
    let insp = crate::inspect_target(ffx00_path)?;
    let opened = crate::open_target_ro(ffx00_path)?;
    let mut sec0 = [0u8; crate::SECTOR_SIZE];
    crate::read_exact_at_offset_pub(&opened, &mut sec0, 0)?;
    let ffx00_is_existing_option_a2 = is_valid_option_a2_toob_for_total(&sec0, insp.total_sectors);

    if !insp.tail_is_erased_fe && !(allow_upgrade && ffx00_is_existing_option_a2) {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "Layer 2 REFUSED: {} tail sectors {}..{} contain non-0x{:02x} bytes on non-Option-A2 device (refusing to clobber unknown data)",
            ffx00_path.display(),
            insp.stock_protected_end_excl,
            insp.total_sectors - 1,
            FFX_ERASED_FILL_BYTE
        )));
    }

    let (boot1_bytes, boot1_state) = if let Some(b1) = boot1_path {
        let (sz, st) = verify_boot1_clean_canvas(b1, allow_upgrade, allowed_boot1_magics)?;
        (Some(sz), Some(st))
    } else {
        (None, None)
    };

    Ok(CleanCanvasReport {
        ffx00_tail_erased_fe: insp.tail_is_erased_fe,
        ffx00_is_existing_option_a2,
        boot1_bytes,
        boot1_state,
    })
}
