// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Linux `BLKPG` (`0x1269`) partition table synchronizer for `mmcblk0p1` and `mmcblk0p3`.
//!
//! Updates ONLY partitions `1` (`mmcblk0p1`) and `3` (`mmcblk0p3`) in the live kernel without
//! disturbing mounted `/dev/mmcblk0p2` (`/tmp/mnt/data_persist`), working identically on both
//! Stock Linux `3.0.35` and Linux `7.3.7` with zero external crate dependencies.

use crate::OptionA2Error;
use std::ffi::{c_int, c_void};
use std::fs::File;
use std::os::unix::io::AsRawFd;

const BLKPG: usize = 0x1269;
const BLKPG_ADD_PARTITION: c_int = 1;
const BLKPG_DEL_PARTITION: c_int = 2;
const ENXIO_ERRNO: i32 = 6;

unsafe extern "C" {
    fn ioctl(fd: c_int, request: usize, ...) -> c_int;
}

#[repr(C)]
struct BlkpgIoctlArg {
    op: c_int,
    flags: c_int,
    datalen: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct BlkpgPartition {
    start: i64,
    length: i64,
    pno: c_int,
    devname: [u8; 64],
    volname: [u8; 64],
}

#[cfg(target_pointer_width = "32")]
const _: () = assert!(std::mem::size_of::<BlkpgIoctlArg>() == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<BlkpgIoctlArg>() == 24);
const _: () = assert!(std::mem::size_of::<BlkpgPartition>() == 152);

fn blkpg_op(file: &File, op: c_int, pno: i32, start_b: i64, len_b: i64) -> i32 {
    let mut part = BlkpgPartition {
        start: start_b,
        length: len_b,
        pno,
        devname: [0u8; 64],
        volname: [0u8; 64],
    };
    let mut arg = BlkpgIoctlArg {
        op,
        flags: 0,
        datalen: std::mem::size_of::<BlkpgPartition>() as c_int,
        data: (&mut part as *mut BlkpgPartition).cast::<c_void>(),
    };
    // SAFETY: Valid open block device fd and repr(C) BLKPG structs matching Linux UAPI.
    unsafe { ioctl(file.as_raw_fd(), BLKPG, &mut arg) }
}

fn decode_mbr_lba(entry: &[u8]) -> (u64, u64) {
    let start = u64::from(u32::from_le_bytes([
        entry[8], entry[9], entry[10], entry[11],
    ]));
    let count = u64::from(u32::from_le_bytes([
        entry[12], entry[13], entry[14], entry[15],
    ]));
    (start, count)
}

/// Update ONLY `mmcblk0p1`, `mmcblk0p3`, and `mmcblk0p4` partition geometry in the live kernel
/// via `BLKPG_DEL_PARTITION` + `BLKPG_ADD_PARTITION` without disturbing mounted `/dev/mmcblk0p2`.
/// Returns `(p1_sectors, p3_sectors, p4_sectors)` synced to the kernel.
pub fn sync_p1_p3_p4_from_mbr(
    file: &File,
    mbr: &[u8; 512],
) -> Result<(u64, u64, u64), OptionA2Error> {
    let (p1_start, p1_count) = decode_mbr_lba(&mbr[446..462]);
    let (p3_start, p3_count) = decode_mbr_lba(&mbr[478..494]);
    let (p4_start, p4_count) = decode_mbr_lba(&mbr[494..510]);
    if p1_count == 0 {
        return Err(OptionA2Error::SafetyInterlock(
            "refusing BLKPG sync with empty MBR p1".to_string(),
        ));
    }

    // Remove stale p4 and p3 (ignore ONLY ENXIO when absent; fail closed on EBUSY/etc.)
    for pno in [4i32, 3i32] {
        if blkpg_op(file, BLKPG_DEL_PARTITION, pno, 0, 0) != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(ENXIO_ERRNO) {
                return Err(OptionA2Error::Io(format!(
                    "BLKPG_DEL_PARTITION(p{pno}): {err}"
                )));
            }
        }
    }

    // Recreate p1 with new size (p1 must already be unmounted!)
    if blkpg_op(file, BLKPG_DEL_PARTITION, 1, 0, 0) != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(ENXIO_ERRNO) {
            return Err(OptionA2Error::Io(format!("BLKPG_DEL_PARTITION(p1): {err}")));
        }
    }
    let p1_start_b = i64::try_from(p1_start.saturating_mul(512))
        .map_err(|_| OptionA2Error::InvalidInput("p1 start overflow".to_string()))?;
    let p1_len_b = i64::try_from(p1_count.saturating_mul(512))
        .map_err(|_| OptionA2Error::InvalidInput("p1 len overflow".to_string()))?;
    if blkpg_op(file, BLKPG_ADD_PARTITION, 1, p1_start_b, p1_len_b) != 0 {
        return Err(OptionA2Error::Io(format!(
            "BLKPG_ADD_PARTITION(p1): {}",
            std::io::Error::last_os_error()
        )));
    }

    if p3_count > 0 {
        let p3_start_b = i64::try_from(p3_start.saturating_mul(512))
            .map_err(|_| OptionA2Error::InvalidInput("p3 start overflow".to_string()))?;
        let p3_len_b = i64::try_from(p3_count.saturating_mul(512))
            .map_err(|_| OptionA2Error::InvalidInput("p3 len overflow".to_string()))?;
        if blkpg_op(file, BLKPG_ADD_PARTITION, 3, p3_start_b, p3_len_b) != 0 {
            return Err(OptionA2Error::Io(format!(
                "BLKPG_ADD_PARTITION(p3): {}",
                std::io::Error::last_os_error()
            )));
        }
    }

    if p4_count > 0 {
        let p4_start_b = i64::try_from(p4_start.saturating_mul(512))
            .map_err(|_| OptionA2Error::InvalidInput("p4 start overflow".to_string()))?;
        let p4_len_b = i64::try_from(p4_count.saturating_mul(512))
            .map_err(|_| OptionA2Error::InvalidInput("p4 len overflow".to_string()))?;
        if blkpg_op(file, BLKPG_ADD_PARTITION, 4, p4_start_b, p4_len_b) != 0 {
            return Err(OptionA2Error::Io(format!(
                "BLKPG_ADD_PARTITION(p4): {}",
                std::io::Error::last_os_error()
            )));
        }
    }
    Ok((p1_count, p3_count, p4_count))
}

/// Backwards-compatible wrapper over [`sync_p1_p3_p4_from_mbr`] returning `(p1_sectors, p3_sectors)`.
pub fn sync_p1_p3_from_mbr(file: &File, mbr: &[u8; 512]) -> Result<(u64, u64), OptionA2Error> {
    let (p1, p3, _p4) = sync_p1_p3_p4_from_mbr(file, mbr)?;
    Ok((p1, p3))
}
