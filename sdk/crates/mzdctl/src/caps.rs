// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-`libc` Linux `CAP_SYS_TIME` enforcement for `mzdctl exec-guest` (`mzd-kit#22`).
//!
//! Enforces `[permissions] system_time` from `mzd-guest.toml` with zero external dependencies
//! (no `libcap` / `capsh` / `setpriv`):
//! - Default (`allow_sys_time == false`): permanently drops `CAP_SYS_TIME` (cap 25) from the
//!   Linux capability bounding set (`PR_CAPBSET_DROP`), effective/permitted/inheritable sets
//!   (`SYS_capset`), and ambient set (`PR_CAP_AMBIENT_LOWER`), verifying fail-closed before
//!   `execvp()` so Guests without `system_time = true` cannot mutate `CLOCK_REALTIME`.
//! - Opt-in (`allow_sys_time == true`): preserves `CAP_SYS_TIME` so the Guest may call standard
//!   Linux `clock_settime(CLOCK_REALTIME, ...)` / `/dev/rtc0` directly.

use std::ffi::CString;
use std::io;
use std::ptr;

#[cfg(target_os = "linux")]
pub const CAP_SYS_TIME: u32 = 25;
#[cfg(target_os = "linux")]
const CAP_SYS_TIME_MASK: u32 = 1u32 << CAP_SYS_TIME;

#[cfg(target_os = "linux")]
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
#[cfg(target_os = "linux")]
const PR_CAPBSET_READ: libc::c_int = 23;
#[cfg(target_os = "linux")]
const PR_CAPBSET_DROP: libc::c_int = 24;
#[cfg(target_os = "linux")]
const PR_SET_NO_NEW_PRIVS: libc::c_int = 38;
#[cfg(target_os = "linux")]
const PR_CAP_AMBIENT: libc::c_int = 47;
#[cfg(target_os = "linux")]
const PR_CAP_AMBIENT_LOWER: libc::c_ulong = 3;

#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapUserHeader {
    version: u32,
    pid: libc::c_int,
}

#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapUserData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

#[cfg(target_os = "linux")]
fn capget_self() -> io::Result<[CapUserData; 2]> {
    let mut hdr = CapUserHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let mut data = [CapUserData::default(); 2];
    let rc = unsafe { libc::syscall(libc::SYS_capget, &mut hdr, data.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(data)
}

#[cfg(target_os = "linux")]
fn capset_self(data: &[CapUserData; 2]) -> io::Result<()> {
    let mut hdr = CapUserHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let rc = unsafe { libc::syscall(libc::SYS_capset, &mut hdr, data.as_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Permanently drop `CAP_SYS_TIME` from the current Linux process so neither this process nor any
/// `exec()`ed Guest or descendant can call `clock_settime(CLOCK_REALTIME, ...)`.
#[cfg(target_os = "linux")]
pub fn drop_cap_sys_time() -> io::Result<()> {
    // 1. Lower ambient CAP_SYS_TIME if present (best-effort; EINVAL on kernels without ambient caps).
    let _ = unsafe {
        libc::prctl(
            PR_CAP_AMBIENT,
            PR_CAP_AMBIENT_LOWER,
            CAP_SYS_TIME as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    };

    // 2. Permanently drop CAP_SYS_TIME from the capability bounding set (`CapBnd`) so `execve()`
    //    as uid=0 can NEVER re-grant CAP_SYS_TIME to the Guest!
    let bdrop_rc = unsafe {
        libc::prctl(
            PR_CAPBSET_DROP,
            CAP_SYS_TIME as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    };
    let bdrop_err = if bdrop_rc != 0 {
        Some(io::Error::last_os_error())
    } else {
        None
    };

    // 3. Clear CAP_SYS_TIME from effective, permitted, and inheritable sets.
    let mut data = capget_self()?;
    let had_cap = (data[0].effective & CAP_SYS_TIME_MASK) != 0
        || (data[0].permitted & CAP_SYS_TIME_MASK) != 0
        || (data[0].inheritable & CAP_SYS_TIME_MASK) != 0;
    if had_cap {
        data[0].effective &= !CAP_SYS_TIME_MASK;
        data[0].permitted &= !CAP_SYS_TIME_MASK;
        data[0].inheritable &= !CAP_SYS_TIME_MASK;
        capset_self(&data)?;
    }

    // 4. Fail-closed verification: confirm CAP_SYS_TIME is absent from CapEff & CapPrm AND
    //    either dropped from CapBnd OR locked off via PR_SET_NO_NEW_PRIVS for unprivileged callers.
    let verify = capget_self()?;
    if (verify[0].effective & CAP_SYS_TIME_MASK) != 0
        || (verify[0].permitted & CAP_SYS_TIME_MASK) != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "failed to clear CAP_SYS_TIME from effective/permitted capability sets",
        ));
    }

    let still_in_bset = unsafe {
        libc::prctl(
            PR_CAPBSET_READ,
            CAP_SYS_TIME as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    };
    if still_in_bset == 1 {
        // When running as root (uid=0), failing to drop CapBnd would let execve() re-grant
        // CAP_SYS_TIME — fail closed! For unprivileged uid != 0 callers without CAP_SETPCAP,
        // lock NO_NEW_PRIVS so file capabilities cannot elevate CAP_SYS_TIME across execve().
        let is_root = unsafe { libc::geteuid() } == 0;
        if is_root {
            return Err(bdrop_err.unwrap_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "CAP_SYS_TIME remained in bounding set for uid=0",
                )
            }));
        }
        let nnp_rc = unsafe {
            libc::prctl(
                PR_SET_NO_NEW_PRIVS,
                1 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        };
        if nnp_rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }

    Ok(())
}

/// Non-Linux host stub (Linux capability enforcement runs on Linux targets).
#[cfg(not(target_os = "linux"))]
pub fn drop_cap_sys_time() -> io::Result<()> {
    Ok(())
}

/// Enforce `[permissions] system_time` (`CAP_SYS_TIME`) and replace the current process via
/// `execvp()` with `argv[0]` and `argv[1..]`. Never returns `Ok` on success.
pub fn exec_guest(allow_sys_time: bool, argv: &[String]) -> Result<(), String> {
    if argv.is_empty() || argv[0].is_empty() {
        return Err("exec-guest requires a non-empty guest command".to_string());
    }
    if !allow_sys_time {
        drop_cap_sys_time().map_err(|e| format!("failed to drop CAP_SYS_TIME before exec: {e}"))?;
    }

    let c_args: Vec<CString> = argv
        .iter()
        .map(|a| {
            CString::new(a.as_str())
                .map_err(|_| format!("exec-guest argument contains interior NUL: {a}"))
        })
        .collect::<Result<_, _>>()?;
    let mut ptrs: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(ptr::null());

    unsafe {
        libc::execvp(ptrs[0], ptrs.as_ptr());
    }
    let err = io::Error::last_os_error();
    Err(format!("execvp({}) failed: {err}", argv[0]))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn drop_cap_sys_time_strips_capability_and_blocks_clock_settime_in_child() {
        // Fork an isolated child so dropping CAP_SYS_TIME never mutates the test runner process!
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            if drop_cap_sys_time().is_err() {
                unsafe { libc::_exit(11) };
            }
            let Ok(data) = capget_self() else {
                unsafe { libc::_exit(12) };
            };
            if (data[0].effective & CAP_SYS_TIME_MASK) != 0
                || (data[0].permitted & CAP_SYS_TIME_MASK) != 0
            {
                unsafe { libc::_exit(13) };
            }
            // Verify CLOCK_REALTIME clock_settime fails with EPERM once CAP_SYS_TIME is stripped!
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            if unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) } != 0 {
                unsafe { libc::_exit(14) };
            }
            let rc = unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) };
            let err = io::Error::last_os_error().raw_os_error();
            if rc == 0 || err != Some(libc::EPERM) {
                unsafe { libc::_exit(15) };
            }
            unsafe { libc::_exit(0) };
        }

        let mut status: libc::c_int = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "child CAP_SYS_TIME enforcement test failed (status={status}, exit={})",
            libc::WEXITSTATUS(status)
        );
    }
}
