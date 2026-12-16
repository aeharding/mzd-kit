// SPDX-License-Identifier: GPL-3.0-or-later
//! Removable-only `/dev/sd*` USB OS bundle probe for `mzdd`.
//!
//! Safety & performance invariants:
//! - Strictly scans ONLY `/sys/block/sd*` with `removable == "1"` and `size > 0` — NEVER touches
//!   internal eMMC (`mmcblk*`), SPI-NOR (`mtd*`), `loop*`, `ram*`, or non-removable disks.
//! - Fast `< 1 ms` pre-filter (`cmu-boot.toml` or `boot/cmu-boot.toml`) silently ignores music,
//!   charging, and arbitrary FAT32/ext4 USB sticks with negative caching per device identity.
//! - Delegates cryptographic SHA-256 verification to `/bin/mzd-boot verify-bundle --boot-dir <DIR> --json`
//!   (`< 30 ms` typical) and parses its JSON output with a bounded zero-`serde` RFC-8259 parser.
//! - Rejects any relative path traversal (`..`, absolute paths, NUL) fail-closed.

use mzd_protocol::UsbBundleInfo;
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DEFAULT_SYS_BLOCK_DIR: &str = "/sys/block";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DEFAULT_MZD_BOOT_BIN: &str = "/bin/mzd-boot";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DEFAULT_USB_MOUNT_ROOT: &str = "/run/mzd/usb-bundle";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DEFAULT_P3_BOOTED_FILE: &str = "/run/mzd-boot/p3-booted";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DEFAULT_GUEST_TOML_FILE: &str = "/etc/mzd/guest.toml";

const MAX_VERIFY_JSON_BYTES: usize = 64 * 1024;
const MAX_JSON_DEPTH: usize = 8;

/// Verified removable USB OS bundle metadata combining the wire-facing [`UsbBundleInfo`] with
/// OS identity metadata for booted-OS self-popup suppression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedUsbBundle {
    pub info: UsbBundleInfo,
    /// Optional canonical OS identifier (`id`) reported by `mzd-boot verify-bundle --json`.
    pub id: Option<String>,
    /// Optional `rootfs.tar` SHA-256 hex digest reported by `mzd-boot verify-bundle --json`.
    pub rootfs_tar_sha256: Option<String>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub kernel_rel_path: String,
    #[cfg_attr(not(test), allow(dead_code))]
    pub dtb_rel_path: String,
    #[cfg_attr(not(test), allow(dead_code))]
    pub dtb_sha256: String,
    #[cfg_attr(not(test), allow(dead_code))]
    pub initramfs_rel_path: Option<String>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub initramfs_sha256: Option<String>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub cmdline: Option<String>,
}

/// Cryptographic identity of the currently booted installed OS used to suppress redundant USB
/// prompts when the attached USB stick matches the exact OS already running (`id`, `version`,
/// `rootfs_tar_sha256`). Missing or incomplete metadata always fails open to prompting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootedOsIdentity {
    pub id: Option<String>,
    pub version: Option<String>,
    pub rootfs_tar_sha256: Option<String>,
}

impl BootedOsIdentity {
    pub fn load_default() -> Self {
        Self::load_from_paths(
            Path::new(DEFAULT_P3_BOOTED_FILE),
            Path::new(DEFAULT_GUEST_TOML_FILE),
        )
    }

    pub fn load_from_paths(p3_booted_path: &Path, guest_toml_path: &Path) -> Self {
        let mut out = Self::default();
        if let Ok(raw) = read_regular_text_bounded(p3_booted_path, 8 * 1024) {
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let Some((key, val)) = trimmed.split_once('=') else {
                    continue;
                };
                let key = key.trim();
                let val = unquote_simple(val.trim());
                if val.is_empty() {
                    continue;
                }
                match key {
                    "OS_ID" | "os_id" => out.id = Some(val.to_owned()),
                    "OS_VERSION" | "os_version" => out.version = Some(val.to_owned()),
                    "ROOTFS_TAR_SHA256" | "rootfs_tar_sha256" if is_valid_sha256_hex(val) => {
                        out.rootfs_tar_sha256 = Some(val.to_ascii_lowercase());
                    }
                    _ => {}
                }
            }
        }
        if out.id.is_none() || out.version.is_none() {
            if let Ok(raw) = read_regular_text_bounded(guest_toml_path, 32 * 1024) {
                let (gid, gver) = parse_guest_toml_id_and_version(&raw);
                if out.id.is_none() {
                    out.id = gid;
                }
                if out.version.is_none() {
                    out.version = gver;
                }
            }
        }
        out
    }

    /// Returns `true` ONLY when all three fields (`id`, `version`, `rootfs_tar_sha256`) are
    /// non-empty on both the booted OS and the verified USB bundle and match exactly.
    pub fn matches_bundle(&self, bundle: &VerifiedUsbBundle) -> bool {
        let (Some(boot_id), Some(boot_ver), Some(boot_sha)) = (
            self.id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            self.version
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            self.rootfs_tar_sha256
                .as_deref()
                .map(str::trim)
                .filter(|s| is_valid_sha256_hex(s)),
        ) else {
            return false;
        };
        let (Some(usb_id), Some(usb_ver), Some(usb_sha)) = (
            bundle
                .id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            Some(bundle.info.version.trim()).filter(|s| !s.is_empty()),
            bundle
                .rootfs_tar_sha256
                .as_deref()
                .map(str::trim)
                .filter(|s| is_valid_sha256_hex(s)),
        ) else {
            return false;
        };
        boot_id == usb_id && boot_ver == usb_ver && boot_sha.eq_ignore_ascii_case(usb_sha)
    }
}

fn read_regular_text_bounded(path: &Path, max_bytes: usize) -> Result<String, String> {
    let bytes = read_regular_bounded(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|_| format!("{} is not valid UTF-8", path.display()))
}

fn unquote_simple(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].trim()
    } else {
        trimmed
    }
}

fn parse_guest_toml_id_and_version(raw: &str) -> (Option<String>, Option<String>) {
    let mut in_guest = false;
    let mut id: Option<String> = None;
    let mut version: Option<String> = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            let header = trimmed.split('#').next().unwrap_or("").trim();
            in_guest = header == "[guest]";
            continue;
        }
        if !in_guest {
            continue;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key != "id" && key != "version" {
            continue;
        }
        let val = val.trim();
        let extracted = if let Some(rest) = val.strip_prefix('"') {
            let mut s = String::new();
            let mut esc = false;
            for ch in rest.chars() {
                if esc {
                    s.push(ch);
                    esc = false;
                } else if ch == '\\' {
                    esc = true;
                } else if ch == '"' {
                    break;
                } else {
                    s.push(ch);
                }
            }
            s
        } else if let Some(rest) = val.strip_prefix('\'') {
            rest.split('\'').next().unwrap_or("").to_owned()
        } else {
            val.split('#').next().unwrap_or("").trim().to_owned()
        };
        let clean = extracted.trim();
        if clean.is_empty() {
            continue;
        }
        if key == "id" && id.is_none() {
            id = Some(clean.to_owned());
        } else if key == "version" && version.is_none() {
            version = Some(clean.to_owned());
        }
    }
    (id, version)
}

/// Candidate removable USB block partition discovered under `/sys/block/sd*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbBlockCandidate {
    /// Block device name (e.g. `"sda1"` or whole-disk `"sda"`).
    pub dev_name: String,
    /// Stable per-insertion identity key (`"<dev_name>:<major:minor>:<sectors>"`) for negative caching.
    pub device_key: String,
}

/// Returns `true` iff `name` is a strict SCSI/USB disk name (`sd[a-z]+`, never `mmcblk*`/`mtd*`).
pub fn is_usb_sd_disk_name(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix("sd") else {
        return false;
    };
    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_lowercase())
}

/// Returns `true` iff `part` is a partition name belonging to `disk` (e.g. `"sda1"` for `"sda"`).
pub fn is_usb_sd_partition_of(disk: &str, part: &str) -> bool {
    let Some(suffix) = part.strip_prefix(disk) else {
        return false;
    };
    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
}

/// Validate that a bundle-relative path (e.g. `"boot/zImage"`) cannot escape its bundle directory.
pub fn is_safe_bundle_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.bytes().any(|b| b == 0) {
        return false;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return false;
    }
    let mut saw_normal = false;
    for comp in p.components() {
        match comp {
            Component::Normal(_) => saw_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    saw_normal
}

/// Validate a lowercase/uppercase 64-hex SHA-256 digest string.
pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Discover ONLY removable `/sys/block/sd*` USB partitions (never `mmcblk*`, `mtd*`, `loop*`,
/// or non-removable disks). Sorted deterministically by device name.
pub fn list_removable_usb_partitions(sys_block_dir: &Path) -> Vec<UsbBlockCandidate> {
    let Ok(entries) = fs::read_dir(sys_block_dir) else {
        return Vec::new();
    };
    let mut disks: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| is_usb_sd_disk_name(name))
        .collect();
    disks.sort();

    let mut out = Vec::new();
    for disk in disks {
        let disk_dir = sys_block_dir.join(&disk);
        let removable = fs::read_to_string(disk_dir.join("removable"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        if !removable {
            continue;
        }
        let disk_sectors = fs::read_to_string(disk_dir.join("size"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        if disk_sectors == 0 {
            continue;
        }

        let mut parts: Vec<String> = fs::read_dir(&disk_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| is_usb_sd_partition_of(&disk, name))
            .collect();
        parts.sort();

        if parts.is_empty() {
            let dev_id = fs::read_to_string(disk_dir.join("dev"))
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            out.push(UsbBlockCandidate {
                device_key: format!("{disk}:{dev_id}:{disk_sectors}"),
                dev_name: disk,
            });
        } else {
            for part in parts {
                let part_dir = disk_dir.join(&part);
                let sectors = fs::read_to_string(part_dir.join("size"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                if sectors == 0 {
                    continue;
                }
                let dev_id = fs::read_to_string(part_dir.join("dev"))
                    .map(|s| s.trim().to_owned())
                    .unwrap_or_default();
                out.push(UsbBlockCandidate {
                    device_key: format!("{part}:{dev_id}:{sectors}"),
                    dev_name: part,
                });
            }
        }
    }
    out
}

/// Fast `< 1 ms` pre-filter locating `cmu-boot.toml` at `<mount_dir>` or `<mount_dir>/boot`.
/// Music and non-OS USB drives fail this check immediately without spawning `mzd-boot`.
pub fn find_bundle_manifest_dir(mount_dir: &Path) -> Option<PathBuf> {
    if mount_dir.join("cmu-boot.toml").is_file() {
        return Some(mount_dir.to_path_buf());
    }
    let boot_sub = mount_dir.join("boot");
    if boot_sub.join("cmu-boot.toml").is_file() {
        return Some(boot_sub);
    }
    None
}

/// Invoke `<mzd_boot_bin> verify-bundle --boot-dir <bundle_dir> --json` and parse its output.
pub fn verify_bundle_dir(
    mzd_boot_bin: &Path,
    bundle_dir: &Path,
    can_install: bool,
) -> Option<VerifiedUsbBundle> {
    if !mzd_boot_bin.is_file() || !bundle_dir.join("cmu-boot.toml").is_file() {
        return None;
    }
    let output = Command::new(mzd_boot_bin)
        .args(["verify-bundle", "--boot-dir"])
        .arg(bundle_dir)
        .arg("--json")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.len() > MAX_VERIFY_JSON_BYTES {
        return None;
    }
    let json_text = std::str::from_utf8(&output.stdout).ok()?;
    parse_verify_bundle_json(json_text, bundle_dir, can_install)
}

/// Parse `mzd-boot verify-bundle --boot-dir <DIR> --json` output without `serde`.
pub fn parse_verify_bundle_json(
    json_text: &str,
    bundle_dir: &Path,
    can_install: bool,
) -> Option<VerifiedUsbBundle> {
    let root = parse_json(json_text)?;
    let status = root.get_str("status")?;
    if status != "BUNDLE_VERIFY_OK" {
        return None;
    }
    let schema = u8::try_from(root.get_u64("schema")?).ok()?;
    if schema == 0 {
        return None;
    }
    let name_explicit = root.get("name_explicit").and_then(|v| match v {
        JsonVal::Bool(b) => Some(*b),
        _ => None,
    });
    let name = if name_explicit == Some(false) {
        String::new()
    } else {
        let raw = root
            .get_str("name")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        if raw == "<unnamed>" {
            String::new()
        } else {
            raw
        }
    };
    let id = root
        .get_str("id")
        .or_else(|| root.get_str("os_id"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let version = root
        .get_str("version")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let rootfs_tar_sha256 = root
        .get_str("rootfs_tar_sha256")
        .or_else(|| root.get("rootfs_tar").and_then(|v| v.get_str("sha256")))
        .or_else(|| root.get_str("rootfs_sha256"))
        .map(str::trim)
        .filter(|s| is_valid_sha256_hex(s))
        .map(str::to_ascii_lowercase);
    let board = root.get_str("board")?.trim().to_owned();
    if board.is_empty() {
        return None;
    }

    let kernel = root.get("kernel")?;
    let kernel_rel_path = kernel.get_str("path")?.to_owned();
    if !is_safe_bundle_rel_path(&kernel_rel_path) {
        return None;
    }
    let kernel_bytes = u32::try_from(kernel.get_u64("bytes")?).ok()?;
    let kernel_sha256 = kernel.get_str("sha256")?.to_ascii_lowercase();
    if !is_valid_sha256_hex(&kernel_sha256) {
        return None;
    }

    let dtb = root.get("dtb")?;
    let dtb_rel_path = dtb.get_str("path")?.to_owned();
    if !is_safe_bundle_rel_path(&dtb_rel_path) {
        return None;
    }
    let dtb_bytes = dtb.get_u64("bytes").unwrap_or(0);
    let dtb_sha256 = dtb.get_str("sha256")?.to_ascii_lowercase();
    if !is_valid_sha256_hex(&dtb_sha256) {
        return None;
    }

    let kexec_mod_bytes = root
        .get("kexec_module")
        .and_then(|v| v.get_u64("bytes"))
        .unwrap_or(0);

    let cmdline = root
        .get_str("cmdline")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let (has_initramfs, initramfs_bytes, initramfs_rel_path, initramfs_sha256) =
        match root.get("initramfs") {
            Some(v) if !v.is_null() => {
                let rel = v.get_str("path")?.to_owned();
                if !is_safe_bundle_rel_path(&rel) {
                    return None;
                }
                let bytes = u32::try_from(v.get_u64("bytes")?).ok()?;
                let sha = v.get_str("sha256")?.to_ascii_lowercase();
                if !is_valid_sha256_hex(&sha) {
                    return None;
                }
                (true, bytes, Some(rel), Some(sha))
            }
            _ => (false, 0u32, None, None),
        };

    let total_u64 = u64::from(kernel_bytes)
        .saturating_add(u64::from(initramfs_bytes))
        .saturating_add(dtb_bytes)
        .saturating_add(kexec_mod_bytes);
    let total_bytes = u32::try_from(total_u64).unwrap_or(u32::MAX);

    let info = UsbBundleInfo {
        present: true,
        can_install,
        has_initramfs,
        schema,
        kernel_bytes,
        initramfs_bytes,
        total_bytes,
        name,
        version,
        board,
        sha256: kernel_sha256,
        bundle_dir: bundle_dir.to_string_lossy().into_owned(),
    };
    Some(VerifiedUsbBundle {
        info,
        id,
        rootfs_tar_sha256,
        kernel_rel_path,
        dtb_rel_path,
        dtb_sha256,
        initramfs_rel_path,
        initramfs_sha256,
        cmdline,
    })
}

fn read_regular_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let meta = f
        .metadata()
        .map_err(|e| format!("stat {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "{} exceeds max size ({} > {max_bytes})",
            path.display(),
            meta.len()
        ));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes));
    f.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!("{} grew past max size {max_bytes}", path.display()));
    }
    Ok(buf)
}

/// Parse `/proc/mounts` lines into `dev_path -> mount_point` (unescaping `\040` spaces).
pub fn parse_proc_mounts(contents: &str) -> HashMap<String, PathBuf> {
    let mut map = HashMap::new();
    for line in contents.lines() {
        let mut parts = line.split_ascii_whitespace();
        let Some(dev) = parts.next() else {
            continue;
        };
        let Some(mnt) = parts.next() else {
            continue;
        };
        if dev.starts_with("/dev/sd") {
            map.entry(dev.to_owned())
                .or_insert_with(|| PathBuf::from(unescape_mount_path(mnt)));
        }
    }
    map
}

fn unescape_mount_path(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let d0 = bytes[i + 1];
            let d1 = bytes[i + 2];
            let d2 = bytes[i + 3];
            if (b'0'..=b'7').contains(&d0)
                && (b'0'..=b'7').contains(&d1)
                && (b'0'..=b'7').contains(&d2)
            {
                let v = ((d0 - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0');
                out.push(v as char);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Decide whether `EvtUsbBundleReady.can_install` should be advertised:
/// true on installed Two-Stage cars (`path_a_installed == true`, where factory Mazda Connect is
/// preserved on kernel-RO `p3:/mzd-boot/factory/`) OR when an explicit Split-TOOB backup file
/// verifies cleanly.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn resolve_usb_bundle_can_install(stock_backup: &Path, path_a_installed: bool) -> bool {
    path_a_installed || mzdd_core::power::verify_stock_backup(stock_backup)
}

/// Stateful Linux removable-USB OS bundle monitor with negative caching and read-only mounts.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct UsbBundleProbe {
    sys_block_dir: PathBuf,
    mount_root: PathBuf,
    mzd_boot_bin: PathBuf,
    stock_backup: PathBuf,
    path_a_installed: bool,
    booted_os: BootedOsIdentity,
    negative_cache: HashSet<String>,
    active: Option<ActiveUsbMount>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct ActiveUsbMount {
    dev_name: String,
    device_key: String,
    mount_point: PathBuf,
    owned_mount: bool,
    verified: VerifiedUsbBundle,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl UsbBundleProbe {
    pub fn new(stock_backup: PathBuf, path_a_installed: bool) -> Self {
        Self::with_booted_os(
            stock_backup,
            path_a_installed,
            BootedOsIdentity::load_default(),
        )
    }

    pub fn with_booted_os(
        stock_backup: PathBuf,
        path_a_installed: bool,
        booted_os: BootedOsIdentity,
    ) -> Self {
        Self {
            sys_block_dir: PathBuf::from(DEFAULT_SYS_BLOCK_DIR),
            mount_root: PathBuf::from(DEFAULT_USB_MOUNT_ROOT),
            mzd_boot_bin: PathBuf::from(DEFAULT_MZD_BOOT_BIN),
            stock_backup,
            path_a_installed,
            booted_os,
            negative_cache: HashSet::new(),
            active: None,
        }
    }

    pub fn has_active_bundle(&self) -> bool {
        self.active.is_some()
    }

    /// Perform one non-blocking removable `/dev/sd*` scan. Returns `Some(change)` ONLY when the
    /// verified bundle presence/identity actually changed (`Some(bundle)` or `None` on unplug).
    pub fn poll_once(&mut self) -> Option<Option<VerifiedUsbBundle>> {
        let candidates = list_removable_usb_partitions(&self.sys_block_dir);
        let live_keys: HashSet<&str> = candidates.iter().map(|c| c.device_key.as_str()).collect();

        // Evict unplugged devices from the negative cache so re-inserting re-probes cleanly.
        self.negative_cache
            .retain(|k| live_keys.contains(k.as_str()));

        // Check whether an already-active bundle was unplugged.
        if let Some(ref cur) = self.active {
            if live_keys.contains(cur.device_key.as_str())
                && Path::new(&cur.verified.info.bundle_dir)
                    .join("cmu-boot.toml")
                    .is_file()
            {
                return None;
            }
            self.release_active_mount();
            return Some(None);
        }

        let existing_mounts = fs::read_to_string("/proc/mounts")
            .map(|s| parse_proc_mounts(&s))
            .unwrap_or_default();
        let can_install = resolve_usb_bundle_can_install(&self.stock_backup, self.path_a_installed);

        for cand in candidates {
            if self.negative_cache.contains(&cand.device_key) {
                continue;
            }
            let dev_path = format!("/dev/{}", cand.dev_name);
            let (mount_point, owned_mount) = if let Some(mnt) = existing_mounts.get(&dev_path) {
                (mnt.clone(), false)
            } else {
                #[cfg(target_os = "linux")]
                {
                    let target = self.mount_root.join(&cand.dev_name);
                    if !linux_mount_ro(&dev_path, &target) {
                        self.negative_cache.insert(cand.device_key);
                        continue;
                    }
                    (target, true)
                }
                #[cfg(not(target_os = "linux"))]
                {
                    self.negative_cache.insert(cand.device_key);
                    continue;
                }
            };

            let verified = find_bundle_manifest_dir(&mount_point)
                .and_then(|dir| verify_bundle_dir(&self.mzd_boot_bin, &dir, can_install));

            if let Some(bundle) = verified {
                if self.booted_os.matches_bundle(&bundle) {
                    eprintln!(
                        "mzdd: suppressing USB bundle prompt (matches booted OS id={} version={} rootfs_tar_sha256={})",
                        bundle.id.as_deref().unwrap_or(""),
                        bundle.info.version,
                        bundle.rootfs_tar_sha256.as_deref().unwrap_or(""),
                    );
                    if owned_mount {
                        #[cfg(target_os = "linux")]
                        linux_umount_clean(&mount_point);
                    }
                    self.negative_cache.insert(cand.device_key);
                    continue;
                }
                self.active = Some(ActiveUsbMount {
                    dev_name: cand.dev_name,
                    device_key: cand.device_key,
                    mount_point,
                    owned_mount,
                    verified: bundle.clone(),
                });
                return Some(Some(bundle));
            }

            if owned_mount {
                #[cfg(target_os = "linux")]
                linux_umount_clean(&mount_point);
            }
            self.negative_cache.insert(cand.device_key);
        }

        None
    }

    pub fn release_active_mount(&mut self) {
        if let Some(active) = self.active.take() {
            let _ = &active.dev_name;
            if active.owned_mount {
                #[cfg(target_os = "linux")]
                linux_umount_clean(&active.mount_point);
            }
        }
    }
}

impl Drop for UsbBundleProbe {
    fn drop(&mut self) {
        self.release_active_mount();
    }
}

#[cfg(target_os = "linux")]
fn linux_mount_ro(dev_path: &str, target: &Path) -> bool {
    use std::ffi::CString;

    if fs::create_dir_all(target).is_err() {
        return false;
    }
    let Ok(c_src) = CString::new(dev_path) else {
        return false;
    };
    let Ok(c_dst) = CString::new(target.to_string_lossy().as_bytes()) else {
        return false;
    };
    let flags = libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    for fstype in ["vfat", "ext4", "ext2"] {
        let Ok(c_fs) = CString::new(fstype) else {
            continue;
        };
        let rc = unsafe {
            libc::mount(
                c_src.as_ptr(),
                c_dst.as_ptr(),
                c_fs.as_ptr(),
                flags,
                std::ptr::null(),
            )
        };
        if rc == 0 {
            return true;
        }
    }
    let _ = fs::remove_dir(target);
    false
}

#[cfg(target_os = "linux")]
fn linux_umount_clean(target: &Path) {
    use std::ffi::CString;

    if let Ok(c_dst) = CString::new(target.to_string_lossy().as_bytes()) {
        unsafe {
            let _ = libc::umount2(c_dst.as_ptr(), libc::MNT_DETACH);
        }
    }
    let _ = fs::remove_dir(target);
}

// ── Bounded Zero-`serde` RFC-8259 JSON Subset Parser ─────────────────────────

#[derive(Debug, PartialEq, Eq)]
enum JsonVal {
    Null,
    Bool(bool),
    U64(u64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(Vec<(String, JsonVal)>),
}

impl JsonVal {
    fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    fn get(&self, key: &str) -> Option<&JsonVal> {
        let Self::Obj(entries) = self else {
            return None;
        };
        entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn get_str(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn get_u64(&self, key: &str) -> Option<u64> {
        match self.get(key)? {
            Self::U64(n) => Some(*n),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

fn parse_json(input: &str) -> Option<JsonVal> {
    let mut p = JsonParser {
        bytes: input.as_bytes(),
        pos: 0,
    };
    let val = p.parse_val(0)?;
    p.skip_ws();
    (p.pos == p.bytes.len()).then_some(val)
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_val(&mut self, depth: usize) -> Option<JsonVal> {
        if depth > MAX_JSON_DEPTH {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'{' => self.parse_obj(depth + 1),
            b'[' => self.parse_arr(depth + 1),
            b'"' => self.parse_str().map(JsonVal::Str),
            b't' => self.consume_lit(b"true").then_some(JsonVal::Bool(true)),
            b'f' => self.consume_lit(b"false").then_some(JsonVal::Bool(false)),
            b'n' => self.consume_lit(b"null").then_some(JsonVal::Null),
            b'0'..=b'9' => self.parse_u64().map(JsonVal::U64),
            b'-' => {
                // Consume negative number cleanly even though schema fields are unsigned.
                self.pos += 1;
                let _ = self.parse_u64()?;
                Some(JsonVal::Null)
            }
            _ => None,
        }
    }

    fn consume_lit(&mut self, lit: &[u8]) -> bool {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn parse_obj(&mut self, depth: usize) -> Option<JsonVal> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut out = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(JsonVal::Obj(out));
        }
        loop {
            self.skip_ws();
            let key = self.parse_str()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return None;
            }
            self.pos += 1;
            let val = self.parse_val(depth)?;
            out.push((key, val));
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(JsonVal::Obj(out));
                }
                _ => return None,
            }
        }
    }

    fn parse_arr(&mut self, depth: usize) -> Option<JsonVal> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut out = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(JsonVal::Arr(out));
        }
        loop {
            let val = self.parse_val(depth)?;
            out.push(val);
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Some(JsonVal::Arr(out));
                }
                _ => return None,
            }
        }
    }

    fn parse_str(&mut self) -> Option<String> {
        if self.peek() != Some(b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Some(out),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos)?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = self.bytes.get(self.pos..self.pos + 4)?;
                            let hex_str = std::str::from_utf8(hex).ok()?;
                            let code = u32::from_str_radix(hex_str, 16).ok()?;
                            self.pos += 4;
                            out.push(char::from_u32(code)?);
                        }
                        _ => return None,
                    }
                }
                c if c < 0x20 => return None,
                c if c < 0x80 => out.push(c as char),
                _ => {
                    // Decode multi-byte UTF-8 sequence starting at `self.pos - 1`.
                    let start = self.pos - 1;
                    let rest = std::str::from_utf8(&self.bytes[start..]).ok()?;
                    let ch = rest.chars().next()?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
        None
    }

    fn parse_u64(&mut self) -> Option<u64> {
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos == start {
            return None;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        let val = s.parse::<u64>().ok()?;
        // Skip optional fractional/exponent part cleanly if present.
        if self.peek() == Some(b'.') {
            self.pos += 1;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        Some(val)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn mktemp(tag: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("mzdd-usb-probe-{tag}-{}-{ns}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sysfs_filter_only_accepts_removable_sd_devices_and_rejects_mmcblk_mtd() {
        let root = mktemp("sysblock");

        // Internal eMMC (MUST be ignored even if removable=1!)
        let mmc = root.join("mmcblk0");
        fs::create_dir_all(mmc.join("mmcblk0p1")).unwrap();
        fs::write(mmc.join("removable"), "1\n").unwrap();
        fs::write(mmc.join("size"), "100000\n").unwrap();

        // SPI-NOR mtd0 (MUST be ignored!)
        let mtd = root.join("mtd0");
        fs::create_dir_all(&mtd).unwrap();
        fs::write(mtd.join("removable"), "1\n").unwrap();
        fs::write(mtd.join("size"), "1000\n").unwrap();

        // Non-removable SATA/SCSI sda (removable=0 -> MUST be ignored!)
        let fixed = root.join("sda");
        fs::create_dir_all(fixed.join("sda1")).unwrap();
        fs::write(fixed.join("removable"), "0\n").unwrap();
        fs::write(fixed.join("size"), "500000\n").unwrap();
        fs::write(fixed.join("sda1/size"), "500000\n").unwrap();

        // Empty removable USB reader sdb (size=0 -> MUST be ignored!)
        let empty = root.join("sdb");
        fs::create_dir_all(&empty).unwrap();
        fs::write(empty.join("removable"), "1\n").unwrap();
        fs::write(empty.join("size"), "0\n").unwrap();

        // Valid removable USB stick sdc with sdc1 partition -> ACCEPTED!
        let usb = root.join("sdc");
        fs::create_dir_all(usb.join("sdc1")).unwrap();
        fs::write(usb.join("removable"), "1\n").unwrap();
        fs::write(usb.join("size"), "62521344\n").unwrap();
        fs::write(usb.join("sdc1/size"), "62519296\n").unwrap();
        fs::write(usb.join("sdc1/dev"), "8:33\n").unwrap();

        // Superfloppy removable USB stick sdd (no partitions) -> ACCEPTED!
        let superfloppy = root.join("sdd");
        fs::create_dir_all(&superfloppy).unwrap();
        fs::write(superfloppy.join("removable"), "1\n").unwrap();
        fs::write(superfloppy.join("size"), "15633408\n").unwrap();
        fs::write(superfloppy.join("dev"), "8:48\n").unwrap();

        let found = list_removable_usb_partitions(&root);
        let names: Vec<&str> = found.iter().map(|c| c.dev_name.as_str()).collect();
        assert_eq!(names, vec!["sdc1", "sdd"]);
        assert_eq!(found[0].device_key, "sdc1:8:33:62519296");
        assert_eq!(found[1].device_key, "sdd:8:48:15633408");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_verify_bundle_json_handles_frozen_schema_and_rejects_traversal() {
        let sha_k = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let sha_i = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let sample = format!(
            r#"{{
              "status": "BUNDLE_VERIFY_OK",
              "schema": 1,
              "name": "Greenlight",
              "version": "0.5.0",
              "board": "mazda-gen1-imx6q",
              "kexec_module": null,
              "kernel": {{"path": "boot/zImage", "bytes": 4123456, "sha256": "{sha_k}"}},
              "dtb": {{"path": "boot/imx6q-mazda-cmu.dtb", "bytes": 45678, "sha256": "{sha_k}", "bootargs": null}},
              "initramfs": {{"path": "boot/initramfs.cpio.zst", "bytes": 5123456, "sha256": "{sha_i}"}},
              "cmdline": "console=ttymxc0,115200",
              "safety": {{"max_unsettled_boots": 2, "defer_on_reverse": true, "escape_hatch": "hold-back"}}
            }}"#
        );
        let parsed = parse_verify_bundle_json(&sample, Path::new("/run/mzd/usb-bundle/sda1"), true)
            .expect("valid frozen verify-bundle JSON");
        assert!(parsed.info.present);
        assert!(parsed.info.can_install);
        assert!(parsed.info.has_initramfs);
        assert_eq!(parsed.info.schema, 1);
        assert_eq!(parsed.info.name, "Greenlight");
        assert_eq!(parsed.info.version, "0.5.0");
        assert_eq!(parsed.info.display_label(), "Greenlight 0.5.0");
        assert_eq!(parsed.info.board, "mazda-gen1-imx6q");
        assert_eq!(parsed.info.kernel_bytes, 4_123_456);
        assert_eq!(parsed.info.initramfs_bytes, 5_123_456);
        assert_eq!(parsed.info.total_bytes, 4_123_456 + 5_123_456 + 45_678);
        assert_eq!(parsed.info.sha256, sha_k);
        assert_eq!(parsed.kernel_rel_path, "boot/zImage");
        assert_eq!(parsed.dtb_rel_path, "boot/imx6q-mazda-cmu.dtb");
        assert_eq!(parsed.dtb_sha256, sha_k);
        assert_eq!(parsed.cmdline.as_deref(), Some("console=ttymxc0,115200"));
        assert_eq!(
            parsed.initramfs_rel_path.as_deref(),
            Some("boot/initramfs.cpio.zst")
        );
        assert_eq!(parsed.initramfs_sha256.as_deref(), Some(sha_i));

        // Minimal bundle without explicit name (both `name_explicit: false` AND `"<unnamed>"`
        // emitted by mzd-boot verify-bundle --json) normalizes cleanly to `name == ""`!
        let unnamed = format!(
            r#"{{
              "status": "BUNDLE_VERIFY_OK",
              "schema": 1,
              "name": "<unnamed>",
              "board": "mazda-gen1-imx6q",
              "kernel": {{"path": "boot/zImage", "bytes": 4123456, "sha256": "{sha_k}"}},
              "dtb": {{"path": "boot/imx6q-mazda-cmu.dtb", "bytes": 45678, "sha256": "{sha_k}"}},
              "initramfs": null
            }}"#
        );
        let parsed_unnamed =
            parse_verify_bundle_json(&unnamed, Path::new("/run/mzd/usb-bundle/sdb1"), false)
                .expect("minimal unnamed bundle must parse cleanly");
        assert!(parsed_unnamed.info.name.is_empty());
        assert!(parsed_unnamed.info.version.is_empty());
        assert_eq!(parsed_unnamed.info.display_label(), "<unnamed>");
        assert!(!parsed_unnamed.info.can_install);
        assert!(!parsed_unnamed.info.has_initramfs);
        assert_eq!(parsed_unnamed.cmdline, None);

        // Path traversal in kernel.path MUST be rejected fail-closed!
        let evil = sample.replace("boot/zImage", "../../etc/passwd");
        assert!(parse_verify_bundle_json(&evil, Path::new("/mnt/usb"), true).is_none());

        // Non-OK status MUST be rejected fail-closed!
        let bad_status = sample.replace("BUNDLE_VERIFY_OK", "BUNDLE_VERIFY_FAILED");
        assert!(parse_verify_bundle_json(&bad_status, Path::new("/mnt/usb"), true).is_none());

        // Fast pre-filter ignores music USB stick (no cmu-boot.toml) and finds root or boot/ manifest.
        let music_dir = mktemp("music");
        fs::write(music_dir.join("track01.mp3"), b"mp3").unwrap();
        assert_eq!(find_bundle_manifest_dir(&music_dir), None);
        fs::create_dir_all(music_dir.join("boot")).unwrap();
        fs::write(music_dir.join("boot/cmu-boot.toml"), b"schema = 1\n").unwrap();
        assert_eq!(
            find_bundle_manifest_dir(&music_dir),
            Some(music_dir.join("boot"))
        );
        let _ = fs::remove_dir_all(&music_dir);
    }

    #[test]
    fn proc_mounts_parser_only_maps_sd_devices_and_unescapes_spaces() {
        let mounts = "\
/dev/mmcblk0p2 / ext4 ro 0 0\n\
/dev/sda1 /media/My\\040USB vfat ro 0 0\n\
tmpfs /run tmpfs rw 0 0\n";
        let map = parse_proc_mounts(mounts);
        assert_eq!(map.len(), 1);
        assert_eq!(
            map.get("/dev/sda1").map(|p| p.as_path()),
            Some(Path::new("/media/My USB"))
        );
    }

    #[test]
    fn booted_os_identity_suppresses_only_exact_triple_match_and_fails_open() {
        let root = mktemp("booted-os-match");
        fs::create_dir_all(&root).unwrap();

        let sha = "a1b2c3d4".repeat(8);
        let sha_upper = sha.to_ascii_uppercase();
        let other_sha = "f0e1d2c3".repeat(8);
        let k_sha = "11".repeat(32);
        let d_sha = "22".repeat(32);

        let p3_booted = root.join("p3-booted");
        let guest_toml = root.join("guest.toml");
        fs::write(
            &p3_booted,
            format!(
                "target=os\nOS_ID=greenlight\nOS_VERSION=0.5.0\nROOTFS_TAR_SHA256={sha_upper}\n"
            ),
        )
        .unwrap();
        fs::write(
            &guest_toml,
            "[guest]\nid = \"fallback-id\"\nversion = \"9.9.9\"\n",
        )
        .unwrap();

        let booted = BootedOsIdentity::load_from_paths(&p3_booted, &guest_toml);
        assert_eq!(booted.id.as_deref(), Some("greenlight"));
        assert_eq!(booted.version.as_deref(), Some("0.5.0"));
        assert_eq!(booted.rootfs_tar_sha256.as_deref(), Some(sha.as_str()));

        // Nested `rootfs_tar.sha256` + `id` + `version` exact match -> suppressed.
        let json_nested = format!(
            r#"{{"status":"BUNDLE_VERIFY_OK","schema":1,"id":"greenlight","name":"Greenlight","version":"0.5.0","board":"mazda-gen1-imx6q","kernel":{{"path":"boot/zImage","bytes":100,"sha256":"{k_sha}"}},"dtb":{{"path":"boot/cmu.dtb","bytes":50,"sha256":"{d_sha}"}},"rootfs_tar":{{"path":"rootfs.tar","bytes":2048,"sha256":"{sha}"}}}}"#
        );
        let b_nested = parse_verify_bundle_json(&json_nested, &root, true).expect("parse nested");
        assert!(booted.matches_bundle(&b_nested));

        // Top-level `rootfs_tar_sha256` exact match -> suppressed.
        let json_top = format!(
            r#"{{"status":"BUNDLE_VERIFY_OK","schema":1,"id":"greenlight","name":"Greenlight","version":"0.5.0","board":"mazda-gen1-imx6q","rootfs_tar_sha256":"{sha}","kernel":{{"path":"boot/zImage","bytes":100,"sha256":"{k_sha}"}},"dtb":{{"path":"boot/cmu.dtb","bytes":50,"sha256":"{d_sha}"}}}}"#
        );
        let b_top = parse_verify_bundle_json(&json_top, &root, true).expect("parse top");
        assert!(booted.matches_bundle(&b_top));

        // Differing id, version, or sha256 -> MUST NOT suppress (fail open to prompt).
        let mut b_diff_id = b_nested.clone();
        b_diff_id.id = Some("other-os".to_owned());
        assert!(!booted.matches_bundle(&b_diff_id));

        let mut b_diff_ver = b_nested.clone();
        b_diff_ver.info.version = "0.5.1".to_owned();
        assert!(!booted.matches_bundle(&b_diff_ver));

        let mut b_diff_sha = b_nested.clone();
        b_diff_sha.rootfs_tar_sha256 = Some(other_sha);
        assert!(!booted.matches_bundle(&b_diff_sha));

        // Missing any of the 3 fields on USB bundle or booted OS -> MUST NOT suppress.
        let mut b_no_id = b_nested.clone();
        b_no_id.id = None;
        assert!(!booted.matches_bundle(&b_no_id));

        let mut b_no_sha = b_nested.clone();
        b_no_sha.rootfs_tar_sha256 = None;
        assert!(!booted.matches_bundle(&b_no_sha));

        // Fallback to `/etc/mzd/guest.toml` when `p3-booted` only stamps `ROOTFS_TAR_SHA256`.
        fs::write(&p3_booted, format!("target=os\nROOTFS_TAR_SHA256={sha}\n")).unwrap();
        fs::write(
            &guest_toml,
            "[guest]\nid = \"greenlight\"\nversion = \"0.5.0\"\n",
        )
        .unwrap();
        let booted_fb = BootedOsIdentity::load_from_paths(&p3_booted, &guest_toml);
        assert!(booted_fb.matches_bundle(&b_nested));

        // Symlinked `p3-booted` must be ignored fail-closed -> missing rootfs_tar_sha256 -> fails open to prompt.
        #[cfg(unix)]
        {
            let link_p3 = root.join("p3-booted-link");
            std::os::unix::fs::symlink(&p3_booted, &link_p3).unwrap();
            let booted_sym = BootedOsIdentity::load_from_paths(&link_p3, &guest_toml);
            assert!(booted_sym.rootfs_tar_sha256.is_none());
            assert!(!booted_sym.matches_bundle(&b_nested));
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn usb_bundle_can_install_succeeds_on_installed_two_stage_without_split_toob_backup() {
        let missing = Path::new("/nonexistent/mzd-stock-backup-missing.bin");
        assert!(
            resolve_usb_bundle_can_install(missing, true),
            "installed Two-Stage car must advertise can_install=true even without /lib/stock/ffx00-stock.bin"
        );
        assert!(
            !resolve_usb_bundle_can_install(missing, false),
            "car with neither Two-Stage install nor stock backup must fail closed (can_install=false)"
        );
    }
}
