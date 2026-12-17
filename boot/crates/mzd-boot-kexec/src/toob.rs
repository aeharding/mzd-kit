// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure safe Rust read-only hardware preflight and `"TOOB"` Stock extractor.
//!
//! Strictly read-only (`O_RDONLY | O_NOFOLLOW | O_CLOEXEC`):
//! - Extracts Stock 3.0.35 `zImage`, optional `initrd`, and `cmdline` from a factory
//!   `ffx00` backup image (`"TOOB"` sector-0 header).
//! - Verifies SPI-NOR `mtd0` (64 KiB), `mtd2` (128 KiB), and `mtd3` (128 KiB) against the
//!   multi-region SHA-256 allowlist in `mzd-boot-layout` (read-only!).
//! - Parses `mmcblk0` MBR sector 0 into [`mzd_boot_layout::FactoryMbrLayout`].

#![forbid(unsafe_code)]

use crate::sha256::{Digest, Sha256};
use mzd_boot_layout::{
    is_allowlisted_bootloader_sha256, BootloaderPartition, DiskGeometry, FactoryMbrLayout,
    MbrPartition, MBR_ENTRY_SIZE, MBR_SIGNATURE, MBR_SIG_OFFSET, MBR_TABLE_OFFSET, SECTOR_SIZE,
};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// `"TOOB"` little-endian magic in sector 0 of `/dev/ffx00`.
pub const TOOB_MAGIC: u32 = 0x424f_4f54;
/// Logical sector size in bytes (`512`).
pub const TOOB_SECTOR_SIZE: usize = 512;
const TOOB_ENTRIES_OFF: usize = 0x40;
const TOOB_ENTRY_SIZE: usize = 20;

/// Maximum readable `ffx00` backup image size (`32 MiB`).
pub const MAX_TOOB_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

/// Expected byte lengths of SPI-NOR bootloader partitions (0xFF-padded to full partition size).
pub const MTD0_BOOTSTRAP_BYTES: usize = 64 * 1024;
pub const MTD2_IBC_BYTES: usize = 128 * 1024;
pub const MTD3_IBC_BYTES: usize = 128 * 1024;

/// Architecture-exact `O_NOFOLLOW` constant (zero external crates).
#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
pub(crate) const O_NOFOLLOW_FLAG: i32 = 0o100_000;
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "arm", target_arch = "aarch64"))
))]
pub(crate) const O_NOFOLLOW_FLAG: i32 = 0o400_000;
#[cfg(target_os = "macos")]
pub(crate) const O_NOFOLLOW_FLAG: i32 = 0x0100;

/// Architecture-exact `O_CLOEXEC` constant (zero external crates).
#[cfg(target_os = "linux")]
pub(crate) const O_CLOEXEC_FLAG: i32 = 0o2_000_000;
#[cfg(target_os = "macos")]
pub(crate) const O_CLOEXEC_FLAG: i32 = 0x0100_0000;

/// Architecture-exact `O_NONBLOCK` constant (zero external crates).
#[cfg(target_os = "linux")]
pub(crate) const O_NONBLOCK_FLAG: i32 = 0o4000;

/// Errors from read-only TOOB extraction, MBR parsing, or bootloader preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToobError(pub String);

impl fmt::Display for ToobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToobError {}

/// Extracted Stock 3.0.35 payloads from a factory `ffx00` `"TOOB"` backup image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedToobStock {
    pub factory_sector0: [u8; TOOB_SECTOR_SIZE],
    pub zimage: Vec<u8>,
    pub initrd: Option<Vec<u8>>,
    pub cmdline: String,
}

/// Read-only bootloader allowlist verification report for one SPI-NOR partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootloaderCheckReport {
    pub partition: BootloaderPartition,
    pub bytes_read: usize,
    pub sha256: Digest,
    pub allowlisted: bool,
}

/// Combined read-only preflight result for `mtd0`, `mtd2`, `mtd3`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootloaderPreflightReport {
    pub mtd0: BootloaderCheckReport,
    pub mtd2: BootloaderCheckReport,
    pub mtd3: BootloaderCheckReport,
}

impl BootloaderPreflightReport {
    pub fn all_allowlisted(&self) -> bool {
        self.mtd0.allowlisted && self.mtd2.allowlisted && self.mtd3.allowlisted
    }
}

fn open_regular_bounded_ro(path: &Path, max_bytes: u64) -> Result<(File, u64), ToobError> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG)
            .open(path)
            .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?
    };
    #[cfg(not(unix))]
    let file = OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?;

    let meta = file
        .metadata()
        .map_err(|e| ToobError(format!("fstat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(ToobError(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let len = meta.len();
    if len > max_bytes {
        return Err(ToobError(format!(
            "{} is {len} bytes (exceeds limit {max_bytes})",
            path.display()
        )));
    }
    Ok((file, len))
}

/// Read one chunk from `reader`, retrying on `ErrorKind::Interrupted` (`EINTR`) while checking
/// `cancel` between retries. Returns `Ok(None)` iff cancelled before a chunk completes.
fn read_chunk_retry_eintr<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    cancel: &AtomicBool,
) -> std::io::Result<Option<usize>> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        match reader.read(buf) {
            Ok(n) => return Ok(Some(n)),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Open and read a bounded regular file with `O_RDONLY | O_NOFOLLOW | O_CLOEXEC`, polling
/// `cancel` every 64 KiB so interactive UI cancellation aborts slow USB reads in `< 5 ms`.
/// Returns `Ok(None)` iff cancelled before completion.
pub fn read_regular_bounded_cancellable(
    path: &Path,
    max_bytes: u64,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>, ToobError> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let (mut file, initial_len) = open_regular_bounded_ro(path, max_bytes)?;
    let mut out = Vec::with_capacity(initial_len as usize);
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let Some(n) = read_chunk_retry_eintr(&mut file, &mut chunk, cancel)
            .map_err(|e| ToobError(format!("read {}: {e}", path.display())))?
        else {
            return Ok(None);
        };
        if n == 0 {
            break;
        }
        if (out.len() as u64).saturating_add(n as u64) > max_bytes {
            return Err(ToobError(format!(
                "{} grew past {max_bytes} bytes during read",
                path.display()
            )));
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(Some(out))
}

/// Streaming summary returned by [`stream_hash_regular_bounded_cancellable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamedArtifactHash {
    pub bytes: usize,
    pub digest: Digest,
    pub prefix: [u8; 16],
    pub prefix_len: usize,
}

/// Stream-hash a bounded regular file (`O_RDONLY | O_NOFOLLOW | O_CLOEXEC`) in 64 KiB chunks
/// without buffering multi-MiB payloads in RAM, polling `cancel` between every chunk.
/// Returns `Ok(None)` iff cancelled before completion.
pub fn stream_hash_regular_bounded_cancellable(
    path: &Path,
    max_bytes: u64,
    cancel: &AtomicBool,
) -> Result<Option<StreamedArtifactHash>, ToobError> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let (mut file, _initial_len) = open_regular_bounded_ro(path, max_bytes)?;
    let mut hasher = Sha256::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    let mut prefix = [0u8; 16];
    let mut prefix_len = 0usize;
    loop {
        let Some(n) = read_chunk_retry_eintr(&mut file, &mut chunk, cancel)
            .map_err(|e| ToobError(format!("read {}: {e}", path.display())))?
        else {
            return Ok(None);
        };
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(ToobError(format!(
                "{} grew past {max_bytes} bytes during read",
                path.display()
            )));
        }
        if prefix_len < prefix.len() {
            let take = (prefix.len() - prefix_len).min(n);
            prefix[prefix_len..prefix_len + take].copy_from_slice(&chunk[..take]);
            prefix_len += take;
        }
        hasher.update(&chunk[..n]);
    }
    let bytes = usize::try_from(total)
        .map_err(|_| ToobError(format!("{} exceeds addressable size", path.display())))?;
    Ok(Some(StreamedArtifactHash {
        bytes,
        digest: hasher.finalize(),
        prefix,
        prefix_len,
    }))
}

/// Open and read a bounded regular file with `O_RDONLY | O_NOFOLLOW | O_CLOEXEC`.
pub fn read_regular_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, ToobError> {
    let never_cancel = AtomicBool::new(false);
    read_regular_bounded_cancellable(path, max_bytes, &never_cancel)?
        .ok_or_else(|| ToobError(format!("read {} unexpectedly cancelled", path.display())))
}

/// Open and read a bounded Linux virtual file (`/sys/*` kernfs or `/proc/*` procfs) with
/// `O_RDONLY | O_NOFOLLOW | O_CLOEXEC`.
///
/// Unlike [`read_regular_bounded`], this does NOT reject `stat().st_size > max_bytes`,
/// because Linux kernfs/sysfs attributes report `st_size == PAGE_SIZE (4096)` even for
/// 2-byte GPIO values (`"0\n"`/`"1\n"`). Instead, it enforces the exact byte cap on the
/// actual bytes read via `.take(max_bytes + 1)`.
pub fn read_virtual_file_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, ToobError> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG)
            .open(path)
            .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?
    };
    #[cfg(not(unix))]
    let file = OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?;

    let meta = file
        .metadata()
        .map_err(|e| ToobError(format!("fstat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(ToobError(format!(
            "{} is not a regular file",
            path.display()
        )));
    }

    let mut out = Vec::with_capacity((max_bytes as usize).min(4096));
    let cap = max_bytes
        .checked_add(1)
        .ok_or_else(|| ToobError("virtual file max_bytes overflow".to_string()))?;
    file.take(cap)
        .read_to_end(&mut out)
        .map_err(|e| ToobError(format!("read {}: {e}", path.display())))?;
    if out.len() as u64 > max_bytes {
        return Err(ToobError(format!(
            "{} payload exceeded {max_bytes} bytes",
            path.display()
        )));
    }
    Ok(out)
}

/// Read up to `exact_size` bytes strictly `O_RDONLY | O_NOFOLLOW | O_CLOEXEC` (supports both
/// regular files and character/block device nodes for read-only preflight), `0xFF`-padding
/// any trailing erased flash bytes up to `exact_size`. Rejects inputs larger than `exact_size`.
pub fn read_ro_padded(path: &Path, exact_size: usize) -> Result<(Vec<u8>, usize), ToobError> {
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG)
            .open(path)
            .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?
    };
    #[cfg(not(unix))]
    let mut file = OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?;

    let mut buf = Vec::with_capacity(exact_size + 1);
    let read_n = (&mut file)
        .take(exact_size as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| ToobError(format!("read {} RO: {e}", path.display())))?;
    if read_n == 0 {
        return Err(ToobError(format!("{} returned 0 bytes", path.display())));
    }
    if read_n > exact_size {
        return Err(ToobError(format!(
            "{} exceeds expected size {exact_size} bytes",
            path.display()
        )));
    }
    buf.resize(exact_size, 0xFF);
    Ok((buf, read_n))
}

/// Read an exact fixed-size prefix (e.g., 512-byte MBR sector 0 from `/dev/mmcblk0`) strictly
/// `O_RDONLY | O_NOFOLLOW | O_CLOEXEC`.
pub fn read_ro_prefix_exact(path: &Path, len: usize) -> Result<Vec<u8>, ToobError> {
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG)
            .open(path)
            .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?
    };
    #[cfg(not(unix))]
    let mut file = OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?;

    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).map_err(|e| {
        ToobError(format!(
            "read {len} B prefix from {} RO: {e}",
            path.display()
        ))
    })?;
    Ok(buf)
}

/// Read-only allowlist check for a single SPI-NOR bootloader partition (regular dump or char dev).
pub fn check_bootloader_partition_ro(
    partition: BootloaderPartition,
    path: &Path,
) -> Result<BootloaderCheckReport, ToobError> {
    let expected_len = match partition {
        BootloaderPartition::Mtd0Bootstrap => MTD0_BOOTSTRAP_BYTES,
        BootloaderPartition::Mtd2Ibc1 => MTD2_IBC_BYTES,
        BootloaderPartition::Mtd3Ibc2 => MTD3_IBC_BYTES,
    };
    let (padded, bytes_read) = read_ro_padded(path, expected_len)?;
    let sha256 = Sha256::hash_bytes(&padded);
    let allowlisted = is_allowlisted_bootloader_sha256(partition, &sha256.to_hex());
    Ok(BootloaderCheckReport {
        partition,
        bytes_read,
        sha256,
        allowlisted,
    })
}

/// Run the full read-only SPI-NOR bootloader allowlist check across `mtd0`, `mtd2`, and `mtd3`.
pub fn verify_bootloader_preflight_ro(
    mtd0_path: &Path,
    mtd2_path: &Path,
    mtd3_path: &Path,
) -> Result<BootloaderPreflightReport, ToobError> {
    let mtd0 = check_bootloader_partition_ro(BootloaderPartition::Mtd0Bootstrap, mtd0_path)?;
    let mtd2 = check_bootloader_partition_ro(BootloaderPartition::Mtd2Ibc1, mtd2_path)?;
    let mtd3 = check_bootloader_partition_ro(BootloaderPartition::Mtd3Ibc2, mtd3_path)?;
    Ok(BootloaderPreflightReport { mtd0, mtd2, mtd3 })
}

/// Parse a 512-byte MBR sector 0 into a [`FactoryMbrLayout`] (read-only).
pub fn parse_mbr_sector0(
    sector0: &[u8],
    total_sectors: u64,
) -> Result<FactoryMbrLayout, ToobError> {
    if sector0.len() < TOOB_SECTOR_SIZE {
        return Err(ToobError(format!(
            "MBR sector 0 too short ({} bytes; need {TOOB_SECTOR_SIZE})",
            sector0.len()
        )));
    }
    if sector0[MBR_SIG_OFFSET..MBR_SIG_OFFSET + 2] != MBR_SIGNATURE {
        return Err(ToobError(
            "MBR sector 0 missing 0x55 0xAA signature".to_string(),
        ));
    }

    let mut parts: [Option<MbrPartition>; 4] = [None, None, None, None];
    for (idx, slot) in parts.iter_mut().enumerate() {
        let off = MBR_TABLE_OFFSET + idx * MBR_ENTRY_SIZE;
        let status = sector0[off];
        let ptype = sector0[off + 4];
        let start = u32::from_le_bytes([
            sector0[off + 8],
            sector0[off + 9],
            sector0[off + 10],
            sector0[off + 11],
        ]);
        let count = u32::from_le_bytes([
            sector0[off + 12],
            sector0[off + 13],
            sector0[off + 14],
            sector0[off + 15],
        ]);
        if ptype != 0 || count != 0 {
            *slot = Some(MbrPartition {
                index: (idx + 1) as u8,
                start_sector: u64::from(start),
                sector_count: u64::from(count),
                partition_type: ptype,
                bootable: status == 0x80,
            });
        }
    }

    let p1 = parts[0].ok_or_else(|| ToobError("MBR missing partition 1".to_string()))?;
    let p2 = parts[1].ok_or_else(|| ToobError("MBR missing partition 2".to_string()))?;

    let layout = FactoryMbrLayout {
        disk: DiskGeometry {
            sector_size: SECTOR_SIZE,
            total_sectors,
        },
        p1,
        p2,
        p3: parts[2],
        p4: parts[3],
    };
    layout
        .validate()
        .map_err(|e| ToobError(format!("MBR layout validation failed: {e}")))?;
    Ok(layout)
}

/// Read-only extraction of Stock 3.0.35 payloads from a factory `ffx00` backup image on disk.
pub fn extract_stock_from_toob_image(path: &Path) -> Result<ExtractedToobStock, ToobError> {
    let raw = read_regular_bounded(path, MAX_TOOB_IMAGE_BYTES)?;
    extract_stock_from_toob_bytes(&raw)
}

/// Pure slice variant of [`extract_stock_from_toob_image`].
pub fn extract_stock_from_toob_bytes(image: &[u8]) -> Result<ExtractedToobStock, ToobError> {
    if image.len() < TOOB_SECTOR_SIZE || image.len() % TOOB_SECTOR_SIZE != 0 {
        return Err(ToobError(format!(
            "TOOB image size {} bytes is not a non-empty 512-byte multiple",
            image.len()
        )));
    }
    let magic = u32::from_le_bytes([image[0], image[1], image[2], image[3]]);
    if magic != TOOB_MAGIC {
        return Err(ToobError(format!(
            "sector 0 missing TOOB magic (got 0x{magic:08x}, expected 0x{TOOB_MAGIC:08x})"
        )));
    }
    let count = u32::from_le_bytes([image[4], image[5], image[6], image[7]]) as usize;
    let max_entries = (TOOB_SECTOR_SIZE - TOOB_ENTRIES_OFF) / TOOB_ENTRY_SIZE;
    if count == 0 || count > max_entries {
        return Err(ToobError(format!(
            "invalid TOOB entry count {count} (must be 1..={max_entries})"
        )));
    }

    let total_sectors = image.len() / TOOB_SECTOR_SIZE;
    let mut zimage: Option<Vec<u8>> = None;
    let mut initrd: Option<Vec<u8>> = None;
    let mut cmdline: Option<String> = None;

    for i in 0..count {
        let off = TOOB_ENTRIES_OFF + i * TOOB_ENTRY_SIZE;
        let kind = u32::from_le_bytes([image[off], image[off + 1], image[off + 2], image[off + 3]]);
        let entry_sz = u32::from_le_bytes([
            image[off + 4],
            image[off + 5],
            image[off + 6],
            image[off + 7],
        ]) as usize;
        let payload_bytes = u32::from_le_bytes([
            image[off + 8],
            image[off + 9],
            image[off + 10],
            image[off + 11],
        ]) as usize;
        let start_sector = u32::from_le_bytes([
            image[off + 12],
            image[off + 13],
            image[off + 14],
            image[off + 15],
        ]) as usize;
        let num_sectors = u32::from_le_bytes([
            image[off + 16],
            image[off + 17],
            image[off + 18],
            image[off + 19],
        ]) as usize;

        if entry_sz != TOOB_ENTRY_SIZE {
            return Err(ToobError(format!(
                "TOOB entry[{i}] invalid entry_size {entry_sz} (expected {TOOB_ENTRY_SIZE})"
            )));
        }
        let end_sector = start_sector
            .checked_add(num_sectors)
            .ok_or_else(|| ToobError("TOOB sector overflow".to_string()))?;
        if start_sector == 0 || num_sectors == 0 || end_sector > total_sectors {
            return Err(ToobError(format!(
                "TOOB entry[{i}] sectors [{start_sector}..{end_sector}) outside 1..{total_sectors}"
            )));
        }
        let max_bytes = num_sectors * TOOB_SECTOR_SIZE;
        if payload_bytes == 0 || payload_bytes > max_bytes {
            return Err(ToobError(format!(
                "TOOB entry[{i}] payload_bytes {payload_bytes} outside [1, {max_bytes}]"
            )));
        }
        let byte_start = start_sector * TOOB_SECTOR_SIZE;
        let slice = &image[byte_start..byte_start + payload_bytes];

        match kind {
            0 => {
                if zimage.is_some() {
                    return Err(ToobError("duplicate TOOB type=0 kernel entry".to_string()));
                }
                zimage = Some(slice.to_vec());
            }
            1 => {
                if initrd.is_some() {
                    return Err(ToobError("duplicate TOOB type=1 initrd entry".to_string()));
                }
                initrd = Some(slice.to_vec());
            }
            2 => {
                if cmdline.is_some() {
                    return Err(ToobError("duplicate TOOB type=2 cmdline entry".to_string()));
                }
                let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                let s = std::str::from_utf8(&slice[..end])
                    .map_err(|e| ToobError(format!("non-UTF-8 TOOB cmdline: {e}")))?;
                cmdline = Some(s.trim_end_matches(['\r', '\n']).to_string());
            }
            _ => {}
        }
    }

    let zimage =
        zimage.ok_or_else(|| ToobError("TOOB image missing type=0 kernel entry".to_string()))?;
    let mut factory_sector0 = [0u8; TOOB_SECTOR_SIZE];
    factory_sector0.copy_from_slice(&image[..TOOB_SECTOR_SIZE]);
    Ok(ExtractedToobStock {
        factory_sector0,
        zimage,
        initrd,
        cmdline: cmdline.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zimage::ARM_ZIMAGE_MAGIC_LE;
    use mzd_boot_layout::{
        HARDWARE_EMMC_TOTAL_SECTORS, HARDWARE_FACTORY_P1_SECTORS, HARDWARE_FACTORY_P1_START_SECTOR,
        HARDWARE_FACTORY_P2_SECTORS, HARDWARE_FACTORY_P2_START_SECTOR, MBR_TYPE_LINUX,
    };

    #[test]
    fn extracts_synthetic_toob_stock_image() {
        let mut img = vec![0u8; 4 * TOOB_SECTOR_SIZE];
        img[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
        img[4..8].copy_from_slice(&3u32.to_le_bytes());

        // Entry 0: kernel at sector 1 (64 bytes)
        let mut z = vec![0u8; 64];
        z[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
        img[0x40..0x44].copy_from_slice(&0u32.to_le_bytes());
        img[0x44..0x48].copy_from_slice(&20u32.to_le_bytes());
        img[0x48..0x4c].copy_from_slice(&64u32.to_le_bytes());
        img[0x4c..0x50].copy_from_slice(&1u32.to_le_bytes());
        img[0x50..0x54].copy_from_slice(&1u32.to_le_bytes());
        img[512..512 + 64].copy_from_slice(&z);

        // Entry 1: initrd at sector 2 (32 bytes)
        img[0x54..0x58].copy_from_slice(&1u32.to_le_bytes());
        img[0x58..0x5c].copy_from_slice(&20u32.to_le_bytes());
        img[0x5c..0x60].copy_from_slice(&32u32.to_le_bytes());
        img[0x60..0x64].copy_from_slice(&2u32.to_le_bytes());
        img[0x64..0x68].copy_from_slice(&1u32.to_le_bytes());
        img[1024..1024 + 32].fill(0x5A);

        // Entry 2: cmdline at sector 3
        let cmd = b"console=ttymxc1,115200\0";
        img[0x68..0x6c].copy_from_slice(&2u32.to_le_bytes());
        img[0x6c..0x70].copy_from_slice(&20u32.to_le_bytes());
        img[0x70..0x74].copy_from_slice(&(cmd.len() as u32).to_le_bytes());
        img[0x74..0x78].copy_from_slice(&3u32.to_le_bytes());
        img[0x78..0x7c].copy_from_slice(&1u32.to_le_bytes());
        img[1536..1536 + cmd.len()].copy_from_slice(cmd);

        let extracted = extract_stock_from_toob_bytes(&img).expect("extract ok");
        assert_eq!(extracted.zimage, z);
        assert_eq!(extracted.initrd.as_deref(), Some(&[0x5Au8; 32][..]));
        assert_eq!(extracted.cmdline, "console=ttymxc1,115200");
    }

    #[test]
    fn parses_factory_mbr_sector0_and_rejects_bad_signature() {
        let mut s0 = [0u8; 512];
        // p1
        let p1_off = MBR_TABLE_OFFSET;
        s0[p1_off + 4] = MBR_TYPE_LINUX;
        s0[p1_off + 8..p1_off + 12]
            .copy_from_slice(&(HARDWARE_FACTORY_P1_START_SECTOR as u32).to_le_bytes());
        s0[p1_off + 12..p1_off + 16]
            .copy_from_slice(&(HARDWARE_FACTORY_P1_SECTORS as u32).to_le_bytes());
        // p2
        let p2_off = MBR_TABLE_OFFSET + MBR_ENTRY_SIZE;
        s0[p2_off + 4] = MBR_TYPE_LINUX;
        s0[p2_off + 8..p2_off + 12]
            .copy_from_slice(&(HARDWARE_FACTORY_P2_START_SECTOR as u32).to_le_bytes());
        s0[p2_off + 12..p2_off + 16]
            .copy_from_slice(&(HARDWARE_FACTORY_P2_SECTORS as u32).to_le_bytes());
        s0[MBR_SIG_OFFSET..MBR_SIG_OFFSET + 2].copy_from_slice(&MBR_SIGNATURE);

        let parsed = parse_mbr_sector0(&s0, HARDWARE_EMMC_TOTAL_SECTORS).expect("mbr ok");
        assert_eq!(parsed, FactoryMbrLayout::hardware_factory());

        s0[MBR_SIG_OFFSET] = 0x00;
        assert!(parse_mbr_sector0(&s0, HARDWARE_EMMC_TOTAL_SECTORS).is_err());
    }

    #[test]
    fn read_chunk_retries_eintr_and_respects_cancel() {
        struct FlakyReader {
            eintr_left: usize,
            payload: &'static [u8],
            pos: usize,
        }
        impl Read for FlakyReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.eintr_left > 0 {
                    self.eintr_left -= 1;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "simulated EINTR",
                    ));
                }
                let rem = &self.payload[self.pos..];
                let n = rem.len().min(buf.len());
                buf[..n].copy_from_slice(&rem[..n]);
                self.pos += n;
                Ok(n)
            }
        }

        let cancel = AtomicBool::new(false);
        let mut r = FlakyReader {
            eintr_left: 3,
            payload: b"hello-eintr",
            pos: 0,
        };
        let mut buf = [0u8; 32];
        let n = read_chunk_retry_eintr(&mut r, &mut buf, &cancel)
            .expect("retries EINTR cleanly")
            .expect("not cancelled");
        assert_eq!(&buf[..n], b"hello-eintr");
        assert_eq!(r.eintr_left, 0);

        let cancel_now = AtomicBool::new(true);
        let mut r2 = FlakyReader {
            eintr_left: 5,
            payload: b"ignored",
            pos: 0,
        };
        assert_eq!(
            read_chunk_retry_eintr(&mut r2, &mut buf, &cancel_now).unwrap(),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_linux_kernfs_sysfs_file_despite_4096_st_size() {
        let candidates = ["/sys/class/net/lo/type", "/sys/kernel/uevent_seqnum"];
        let path = candidates
            .iter()
            .map(Path::new)
            .find(|p| p.exists())
            .expect("expected at least one readable Linux sysfs attribute");
        let meta = std::fs::metadata(path).unwrap();
        assert_eq!(meta.len(), 4096, "expected kernfs st_size == 4096");
        let bytes = read_virtual_file_bounded(path, 64)
            .expect("read_virtual_file_bounded must succeed on 4096-byte kernfs file");
        assert!(!bytes.is_empty() && bytes.len() <= 64);
    }
}
