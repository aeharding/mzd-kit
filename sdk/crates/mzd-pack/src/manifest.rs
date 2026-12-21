// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict fail-closed parsers for `mzd-guest.toml` and `mzd-kit.lock`.

#![forbid(unsafe_code)]

use mzd_boot_kexec::sha256::Digest;
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// Supported schema version for `mzd-guest.toml` and `mzd-kit.lock`.
pub const SUPPORTED_SCHEMA: u32 = 1;
/// Maximum allowed TOML manifest file size (64 KiB).
pub const MAX_TOML_BYTES: u64 = 64 * 1024;
/// Maximum guest identifier length (`guest-<id>` fits in 48-byte `mzd-persist` vault limit).
pub const MAX_GUEST_ID_LEN: usize = 42;

/// Manifest parsing or validation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackManifestError(pub String);

impl fmt::Display for PackManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PackManifestError {}

/// Declarative sidecar layer requested in `mzd-guest.toml` (`[[layers]]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestLayerSpec {
    pub id: String,
    pub path: Option<PathBuf>,
    pub optional: bool,
}

/// Maximum number of OS-sourced first-time install tips in `mzd-guest.toml` (`install_tips`).
pub const MAX_INSTALL_TIPS: usize = 8;
/// Maximum byte length of each printable-ASCII install tip (fits `INTER_REG_22` 736 px footer).
pub const MAX_INSTALL_TIP_BYTES: usize = 72;

/// Single-source-of-truth schema entry for one supported key in `mzd-guest.toml`.
///
/// Consumed by `xtask docs` to generate the `mzd-guest.toml` schema reference in
/// `docs/BUILD_AN_OS.md` without manual drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestTomlFieldDoc {
    pub section: &'static str,
    pub key: &'static str,
    pub ty: &'static str,
    pub required: bool,
    pub description: &'static str,
}

/// Complete declarative schema of `mzd-guest.toml` (`schema = 1` / `[runtime] protocol_version = 1`).
pub const GUEST_TOML_SCHEMA: &[GuestTomlFieldDoc] = &[
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "schema",
        ty: "u32",
        required: false,
        description: "Manifest schema version (`1`); required unless `[runtime] protocol_version = 1` is set.",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "id",
        ty: "string",
        required: true,
        description: "Unique slug (`[a-z0-9][a-z0-9_-]*`, 1..=42 chars, non-FAT32-reserved); scopes persistent vault & asset directory.",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "name",
        ty: "string",
        required: true,
        description: "Human-readable OS display name (1..=80 chars, shown in USB install/boot UI).",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "version",
        ty: "string",
        required: false,
        description: "Optional Guest release version string (1..=32 non-whitespace ASCII chars).",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "license",
        ty: "string",
        required: false,
        description: "Optional SPDX license identifier (1..=64 printable chars).",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "board",
        ty: "string",
        required: false,
        description: "Target board ID: `mazda-gen1` (default) or `mazda-gen1-imx6q`.",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "entrypoint",
        ty: "path",
        required: true,
        description: "Target executable path inside the Guest image (e.g. `/usr/bin/my-os`).",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "binary",
        ty: "rel-path",
        required: false,
        description: "Host-relative path to the compiled ARMv7 ELF binary (e.g. `target/armv7-unknown-linux-gnueabihf/release/my-os`).",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "rootfs",
        ty: "rel-path",
        required: false,
        description: "Optional host-relative directory tree overlaid onto the Guest rootfs (alternative to single binary).",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "args",
        ty: "string[]",
        required: false,
        description: "Optional command-line arguments passed verbatim to `entrypoint` on boot.",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "assets",
        ty: "rel-path[]",
        required: false,
        description: "Optional host-relative asset files/directories staged under `/usr/share/mzd/guest/<id>/`.",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "install_tips",
        ty: "string[]",
        required: false,
        description: "Up to 8 printable-ASCII tips (<= 72 B each) rotated in the first-time USB installer footer.",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "cmdline_extra",
        ty: "string",
        required: false,
        description: "Optional allowlisted extra kernel cmdline tokens (validated fail-closed by `mzd-pack`).",
    },
    GuestTomlFieldDoc {
        section: "[runtime]",
        key: "protocol_version",
        ty: "u32",
        required: false,
        description: "Wire protocol major version (`1`); satisfies schema check if `[guest] schema` is omitted.",
    },
    GuestTomlFieldDoc {
        section: "[runtime]",
        key: "healthy_timeout_ms",
        ty: "u32",
        required: false,
        description: "Watchdog startup deadline (`100..=60000` ms) before Layer 1 assumes Guest failed to start.",
    },
    GuestTomlFieldDoc {
        section: "[runtime]",
        key: "quiesce_budget_ms",
        ty: "u32",
        required: false,
        description: "ACC-OFF clean-shutdown window (`1..=410` ms, bounded by Mazda VIP power-cut ceiling).",
    },
    GuestTomlFieldDoc {
        section: "[runtime]",
        key: "mzdd",
        ty: "bool",
        required: false,
        description: "Launch Layer-1 `mzdd` supervisor at boot (`true` default; `false` disables `mzdd` for direct hardware OSes).",
    },
    GuestTomlFieldDoc {
        section: "[display]",
        key: "width",
        ty: "u16",
        required: false,
        description: "Declared panel width (`1..=4096`; Mazda Gen-1 native `800`).",
    },
    GuestTomlFieldDoc {
        section: "[display]",
        key: "height",
        ty: "u16",
        required: false,
        description: "Declared panel height (`1..=4096`; Mazda Gen-1 native `480`).",
    },
    GuestTomlFieldDoc {
        section: "[display]",
        key: "refresh_hz",
        ty: "u16",
        required: false,
        description: "Declared panel refresh rate (`1..=120`; Mazda Gen-1 native `60`).",
    },
    GuestTomlFieldDoc {
        section: "[display]",
        key: "drm_required",
        ty: "bool",
        required: false,
        description: "Whether the Guest renders via DRM/KMS (`true` for GUI Guests, `false` for headless services).",
    },
    GuestTomlFieldDoc {
        section: "[storage]",
        key: "quota_mib",
        ty: "u32",
        required: false,
        description: "Requested persistent storage quota (`1..=512` MiB) under `$MZD_GUEST_DIR`.",
    },
    GuestTomlFieldDoc {
        section: "[[layers]]",
        key: "id",
        ty: "string",
        required: true,
        description: "Sidecar layer identifier (e.g. `cprxd`); must be pinned in `mzd-kit.lock` unless `optional = true`.",
    },
    GuestTomlFieldDoc {
        section: "[[layers]]",
        key: "path",
        ty: "rel-path",
        required: false,
        description: "Optional host-relative path to the layer `.tar.zst` archive (overridden by `--layer <id>=<PATH>`).",
    },
    GuestTomlFieldDoc {
        section: "[[layers]]",
        key: "optional",
        ty: "bool",
        required: false,
        description: "If `true`, packing succeeds when the layer is absent from `mzd-kit.lock` (default `false`).",
    },
];

/// Declarative `mzd-guest.toml` guest application manifest (supports both canonical sectioned
/// `[guest]`/`[runtime]`/`[display]`/`[storage]`/`[[layers]]` v1 manifests and flat v1 manifests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestManifest {
    pub schema: u32,
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    pub license: Option<String>,
    pub board: String,
    pub entrypoint: PathBuf,
    pub binary: Option<PathBuf>,
    pub rootfs: Option<PathBuf>,
    pub args: Vec<String>,
    pub assets: Vec<PathBuf>,
    pub install_tips: Vec<String>,
    pub layers: Vec<GuestLayerSpec>,
    pub cmdline_extra: Option<String>,
    pub healthy_timeout_ms: Option<u32>,
    pub quiesce_budget_ms: Option<u32>,
    /// Whether optional Layer-1 `mzdd` is launched at boot (`[runtime] mzdd = true|false`, default `true`).
    /// Setting `false` stages `/etc/mzd/mzdd-disabled` so `/init` skips `/bin/mzdd` and the Guest OS
    /// drives Mazda hardware directly (e.g. via the `libmzd` boundary over `mzd-hal-mazda-gen1` / `mzdd-core`).
    pub mzdd_enabled: bool,
    pub display_width: Option<u16>,
    pub display_height: Option<u16>,
    pub display_refresh_hz: Option<u16>,
    pub drm_required: Option<bool>,
    pub storage_quota_mib: Option<u32>,
}

/// Which configuration source selected the resolved Guest host binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryResolutionSource {
    /// Explicit CLI `--binary <PATH>` override.
    CliOverride,
    /// Explicit `[guest] binary = "..."` path in `mzd-guest.toml`.
    ManifestBinary,
    /// Entrypoint found inside `[guest] rootfs`.
    GuestRootfs,
    /// Flat binary staged next to `mzd-guest.toml` (derived from `[guest] entrypoint`).
    ManifestDirStaged,
}

/// Resolved host binary path plus target execution context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGuestBinary {
    pub host_path: PathBuf,
    pub rootfs_exec_target: Option<String>,
    pub source: BinaryResolutionSource,
    pub tried_paths: Vec<PathBuf>,
}

/// Actionable error returned when the compiled Guest binary cannot be located.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryResolutionError(Box<BinaryResolutionDetail>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct BinaryResolutionDetail {
    guest_id: String,
    entrypoint: PathBuf,
    source_label: &'static str,
    tried_paths: Vec<PathBuf>,
    suggested_bin_name: String,
    expected_staged_path: PathBuf,
    cli_override_used: bool,
    manifest_binary_used: bool,
}

impl BinaryResolutionError {
    /// Exact candidate paths attempted during binary resolution.
    pub fn tried_paths(&self) -> &[PathBuf] {
        &self.0.tried_paths
    }
}

impl fmt::Display for BinaryResolutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d = &self.0;
        writeln!(
            f,
            "guest binary for `{}` (entrypoint `{}`) not found via {}.",
            d.guest_id,
            d.entrypoint.display(),
            d.source_label
        )?;
        writeln!(f, "  Tried:")?;
        for p in &d.tried_paths {
            writeln!(f, "    - {}", p.display())?;
        }
        let target_example = format!(
            "target/armv7-unknown-linux-gnueabihf/release/{}",
            d.suggested_bin_name
        );
        if d.cli_override_used {
            write!(
                f,
                "  How to fix:\n    1. Build the ARMv7 binary first (see `docs/BUILD_AN_OS.md` §3 for the `rust:1-bullseye` Docker one-liner)\n    2. Verify the path passed to `--binary <PATH>`"
            )
        } else if d.manifest_binary_used {
            write!(
                f,
                "  How to fix:\n    1. Build the ARMv7 binary first (see `docs/BUILD_AN_OS.md` §3 for the `rust:1-bullseye` Docker one-liner)\n    2. Update `[guest] binary` in `mzd-guest.toml`, or override with `--binary <PATH>`"
            )
        } else {
            write!(
                f,
                "  How to fix (pick one):\n    1. Pass `--binary {target_example}` to `mzd-check package` / `mzd-pack pack`\n    2. Add `binary = \"{target_example}\"` under `[guest]` in `mzd-guest.toml`\n    3. Stage the compiled ARMv7 binary at `{}`",
                d.expected_staged_path.display()
            )
        }
    }
}

impl std::error::Error for BinaryResolutionError {}

fn normalize_guest_root(guest_root: &Path) -> &Path {
    if guest_root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        guest_root
    }
}

impl GuestManifest {
    /// Resolve `entrypoint` strictly inside `guest_root` (stripping target `/usr/bin/` or `/bin/`
    /// install prefix so host paths never escape `guest_root`).
    pub fn host_entrypoint_path(&self, guest_root: &Path) -> PathBuf {
        let root = normalize_guest_root(guest_root);
        let rel = self
            .entrypoint
            .strip_prefix("/usr/bin")
            .or_else(|_| self.entrypoint.strip_prefix("/bin"))
            .unwrap_or(&self.entrypoint);
        root.join(rel)
    }

    fn suggested_bin_name(&self) -> String {
        self.entrypoint
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.id)
            .to_string()
    }

    /// Resolve the host binary path with explicit precedence and actionable diagnostics:
    ///
    /// 1. CLI `--binary <PATH>` (`binary_override`)
    /// 2. `[guest] binary = "<rel>"` in `mzd-guest.toml` (resolved relative to `guest_root`)
    /// 3. `<guest_root>/<rootfs>/<entrypoint>` (when `[guest] rootfs` is set)
    /// 4. `<guest_root>/<entrypoint basename>` (`host_entrypoint_path`)
    ///
    /// Fails closed when an explicit `--binary` or `[guest] binary` does not exist (never silently
    /// falls back to a stale staged file), listing every exact path tried and how to fix it.
    pub fn resolve_binary(
        &self,
        guest_root: &Path,
        binary_override: Option<&Path>,
    ) -> Result<ResolvedGuestBinary, BinaryResolutionError> {
        let root = normalize_guest_root(guest_root);
        let expected_staged_path = self.host_entrypoint_path(root);
        let suggested_bin_name = self.suggested_bin_name();

        if let Some(cli_bin) = binary_override {
            let cand = cli_bin.to_path_buf();
            match fs::symlink_metadata(&cand) {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Err(BinaryResolutionError(Box::new(BinaryResolutionDetail {
                        guest_id: self.id.clone(),
                        entrypoint: self.entrypoint.clone(),
                        source_label: "CLI `--binary` override",
                        tried_paths: vec![cand],
                        suggested_bin_name,
                        expected_staged_path,
                        cli_override_used: true,
                        manifest_binary_used: false,
                    })));
                }
                _ => {
                    return Ok(ResolvedGuestBinary {
                        host_path: cand.clone(),
                        rootfs_exec_target: None,
                        source: BinaryResolutionSource::CliOverride,
                        tried_paths: vec![cand],
                    });
                }
            }
        }

        if let Some(ref bin_rel) = self.binary {
            let cand = root.join(bin_rel);
            match fs::symlink_metadata(&cand) {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Err(BinaryResolutionError(Box::new(BinaryResolutionDetail {
                        guest_id: self.id.clone(),
                        entrypoint: self.entrypoint.clone(),
                        source_label: "`[guest] binary` in `mzd-guest.toml`",
                        tried_paths: vec![cand],
                        suggested_bin_name,
                        expected_staged_path,
                        cli_override_used: false,
                        manifest_binary_used: true,
                    })));
                }
                _ => {
                    return Ok(ResolvedGuestBinary {
                        host_path: cand.clone(),
                        rootfs_exec_target: None,
                        source: BinaryResolutionSource::ManifestBinary,
                        tried_paths: vec![cand],
                    });
                }
            }
        }

        let mut tried_paths = Vec::with_capacity(2);
        if let Some(ref rf) = self.rootfs {
            let target_rel = self
                .entrypoint
                .strip_prefix("/")
                .unwrap_or(&self.entrypoint);
            let in_rootfs = root.join(rf).join(target_rel);
            tried_paths.push(in_rootfs.clone());
            match fs::symlink_metadata(&in_rootfs) {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                _ => {
                    let abs = format!("/{}", target_rel.to_string_lossy());
                    return Ok(ResolvedGuestBinary {
                        host_path: in_rootfs,
                        rootfs_exec_target: Some(abs),
                        source: BinaryResolutionSource::GuestRootfs,
                        tried_paths,
                    });
                }
            }
        }

        tried_paths.push(expected_staged_path.clone());
        match fs::symlink_metadata(&expected_staged_path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                Err(BinaryResolutionError(Box::new(BinaryResolutionDetail {
                    guest_id: self.id.clone(),
                    entrypoint: self.entrypoint.clone(),
                    source_label: "default staging lookup (neither `--binary` nor `[guest] binary` was set)",
                    tried_paths,
                    suggested_bin_name,
                    expected_staged_path,
                    cli_override_used: false,
                    manifest_binary_used: false,
                })))
            }
            _ => Ok(ResolvedGuestBinary {
                host_path: expected_staged_path,
                rootfs_exec_target: None,
                source: BinaryResolutionSource::ManifestDirStaged,
                tried_paths,
            }),
        }
    }

    /// Resolve the host binary path and optional target rootfs path without failing on missing files.
    ///
    /// Honors `[guest] binary` first, then `<guest_root>/<rootfs>/<target_rel>` when present,
    /// otherwise falls back to `host_entrypoint_path(guest_root)`.
    pub fn resolve_entrypoint_source(&self, guest_root: &Path) -> (PathBuf, Option<String>) {
        let root = normalize_guest_root(guest_root);
        if let Some(ref bin_rel) = self.binary {
            return (root.join(bin_rel), None);
        }
        if let Some(ref rf) = self.rootfs {
            let target_rel = self
                .entrypoint
                .strip_prefix("/")
                .unwrap_or(&self.entrypoint);
            let in_rootfs = root.join(rf).join(target_rel);
            if in_rootfs.exists() {
                let abs = format!("/{}", target_rel.to_string_lossy());
                return (in_rootfs, Some(abs));
            }
        }
        (self.host_entrypoint_path(root), None)
    }
}

/// Pinned optional sidecar layer entry inside `mzd-kit.lock` (`[[layers]]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedLayer {
    pub id: String,
    pub bundle: PathBuf,
    pub sha256: Digest,
}

/// Pinned `mzd-kit.lock` base-image and sidecar-layer lockfile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KitLock {
    pub schema: u32,
    pub kit_version: String,
    pub profile: String,
    pub base_bundle: PathBuf,
    pub base_sha256: Digest,
    pub layers: Vec<LockedLayer>,
}

fn is_fat32_reserved_name(name: &str) -> bool {
    matches!(
        name,
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

/// Validate a guest application identifier (`[a-z0-9][a-z0-9_-]{0,41}`, non-reserved).
pub fn validate_guest_id(id: &str) -> Result<(), PackManifestError> {
    let bytes = id.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_GUEST_ID_LEN
        || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        return Err(PackManifestError(format!(
            "invalid guest id `{id}` (expected 1..={MAX_GUEST_ID_LEN} lowercase [a-z0-9][a-z0-9_-]*)"
        )));
    }
    if is_fat32_reserved_name(id) {
        return Err(PackManifestError(format!(
            "invalid guest id `{id}` (reserved FAT32 device name)"
        )));
    }
    Ok(())
}

/// Validate a clean relative POSIX path (no leading `/`, no `..`, no `\`, no control chars).
pub fn validate_rel_path(raw: &str, key: &str) -> Result<PathBuf, PackManifestError> {
    if raw.is_empty() || raw.len() > 256 {
        return Err(PackManifestError(format!(
            "invalid relative path length for `{key}`"
        )));
    }
    if raw.starts_with('/') || raw.contains('\\') || raw.contains('\0') {
        return Err(PackManifestError(format!(
            "`{key}` must be a clean relative POSIX path: `{raw}`"
        )));
    }
    let path = Path::new(raw);
    let mut comps = 0usize;
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    PackManifestError(format!("non-UTF-8 path segment in `{key}`"))
                })?;
                if s.is_empty() || s == "." || s == ".." {
                    return Err(PackManifestError(format!(
                        "traversal segment forbidden in `{key}`"
                    )));
                }
                comps += 1;
            }
            _ => {
                return Err(PackManifestError(format!(
                    "traversal or root component forbidden in `{key}`"
                )));
            }
        }
    }
    if comps == 0 {
        return Err(PackManifestError(format!("empty path for `{key}`")));
    }
    Ok(path.to_path_buf())
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_quoted(val: &str, line_no: usize, key: &str) -> Result<String, PackManifestError> {
    let t = val.trim();
    if t.len() < 2 || !t.starts_with('"') || !t.ends_with('"') {
        return Err(PackManifestError(format!(
            "line {line_no}: expected quoted string for `{key}`"
        )));
    }
    let inner = &t[1..t.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    return Err(PackManifestError(format!(
                        "line {line_no}: unsupported escape '\\{other}' in `{key}`"
                    )));
                }
                None => {
                    return Err(PackManifestError(format!(
                        "line {line_no}: trailing backslash in `{key}`"
                    )));
                }
            }
        } else if (c as u32) < 0x20 || c as u32 == 0x7f {
            return Err(PackManifestError(format!(
                "line {line_no}: control character forbidden in `{key}`"
            )));
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

fn parse_string_array(
    val: &str,
    line_no: usize,
    key: &str,
) -> Result<Vec<String>, PackManifestError> {
    let t = val.trim();
    if !t.starts_with('[') || !t.ends_with(']') {
        return Err(PackManifestError(format!(
            "line {line_no}: expected array `[...]` for `{key}`"
        )));
    }
    let inner = t[1..t.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => {
                cur.push(ch);
                escaped = true;
            }
            '"' => {
                in_quotes = !in_quotes;
                cur.push(ch);
            }
            ',' if !in_quotes => {
                let s = cur.trim();
                if !s.is_empty() {
                    items.push(parse_quoted(s, line_no, key)?);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    if in_quotes {
        return Err(PackManifestError(format!(
            "line {line_no}: unterminated string in `{key}`"
        )));
    }
    let tail = cur.trim();
    if !tail.is_empty() {
        items.push(parse_quoted(tail, line_no, key)?);
    }
    Ok(items)
}

fn validate_install_tip(raw: &str, line_no: usize) -> Result<String, PackManifestError> {
    let tip = raw.trim();
    if tip.is_empty() {
        return Err(PackManifestError(format!(
            "line {line_no}: `install_tips` entries must be non-empty"
        )));
    }
    if tip.len() > MAX_INSTALL_TIP_BYTES {
        return Err(PackManifestError(format!(
            "line {line_no}: `install_tips` entry exceeds {MAX_INSTALL_TIP_BYTES} bytes ({} bytes): `{tip}`",
            tip.len()
        )));
    }
    if !tip.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return Err(PackManifestError(format!(
            "line {line_no}: `install_tips` entry must be printable ASCII (0x20..=0x7E): `{tip}`"
        )));
    }
    Ok(tip.to_string())
}

/// Join multi-line TOML array assignments (`key = [\n  "a",\n  "b",\n]`) into logical lines while
/// preserving exact starting line numbers and failing loudly on unterminated `[` brackets.
fn collect_toml_logical_lines(text: &str) -> Result<Vec<(usize, String)>, PackManifestError> {
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut pending_start: Option<usize> = None;
    let mut pending_buf = String::new();
    let mut bracket_depth: i32 = 0;

    let update_bracket_depth = |s: &str, depth: &mut i32| {
        let mut in_quotes = false;
        let mut escaped = false;
        for ch in s.chars() {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' if in_quotes => escaped = true,
                '"' => in_quotes = !in_quotes,
                '[' if !in_quotes => *depth += 1,
                ']' if !in_quotes => *depth -= 1,
                _ => {}
            }
        }
    };

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if pending_start.is_some() {
            pending_buf.push(' ');
            pending_buf.push_str(line);
            update_bracket_depth(line, &mut bracket_depth);
            if bracket_depth <= 0 {
                let start = pending_start.take().unwrap_or(line_no);
                out.push((start, std::mem::take(&mut pending_buf)));
                bracket_depth = 0;
            }
            continue;
        }
        if !line.starts_with('[')
            && let Some((_, val)) = line.split_once('=')
            && val.trim_start().starts_with('[')
        {
            let mut depth = 0i32;
            update_bracket_depth(val, &mut depth);
            if depth > 0 {
                pending_start = Some(line_no);
                pending_buf.push_str(line);
                bracket_depth = depth;
                continue;
            }
        }
        out.push((line_no, line.to_string()));
    }

    if let Some(start) = pending_start {
        return Err(PackManifestError(format!(
            "line {start}: unterminated multi-line array `[...]` in mzd-guest.toml"
        )));
    }
    Ok(out)
}

fn validate_arg_token(arg: &str) -> Result<(), PackManifestError> {
    if arg.is_empty() || arg.len() > 256 {
        return Err(PackManifestError(
            "guest arg must be 1..=256 bytes".to_string(),
        ));
    }
    if arg
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b == b'\'' || b == b'\n' || b == b'\r')
    {
        return Err(PackManifestError(format!(
            "guest arg contains forbidden control or quote byte: `{arg}`"
        )));
    }
    Ok(())
}

/// Validate extra kernel cmdline tokens (rejects production bench/telnet/mock-GPS flags by default).
pub fn validate_cmdline_extra(raw: &str, allow_bench: bool) -> Result<(), PackManifestError> {
    if raw.len() > 512 {
        return Err(PackManifestError(
            "cmdline_extra exceeds 512 bytes".to_string(),
        ));
    }
    if raw
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b == b'"' || b == b'\'')
    {
        return Err(PackManifestError(
            "cmdline_extra contains forbidden control or quote characters".to_string(),
        ));
    }
    if !allow_bench {
        for tok in raw.split_whitespace() {
            if matches!(
                tok,
                "mzd.bench=1"
                    | "mzd.telnet=1"
                    | "greenlight.bench=1"
                    | "greenlight.bench_overlay=1"
                    | "greenlight.telnet=1"
            ) {
                return Err(PackManifestError(format!(
                    "production cmdline_extra forbids bench/telnet token `{tok}`"
                )));
            }
        }
    }
    Ok(())
}

/// Validate `entrypoint`: either a clean relative path (`hello-cmu`, `bin/app`) or a canonical
/// target install path under `/usr/bin/` or `/bin/` restricted strictly to POSIX-safe filename
/// characters `[A-Za-z0-9._/-]` (zero whitespace, quotes, control chars, `..`, or shell metachars).
pub fn validate_entrypoint_path(raw: &str) -> Result<PathBuf, PackManifestError> {
    if raw.is_empty()
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
    {
        return Err(PackManifestError(format!(
            "entrypoint `{raw}` contains forbidden characters (allowed: [A-Za-z0-9._/-])"
        )));
    }
    if let Some(rest) = raw.strip_prefix("/usr/bin/") {
        let rel = validate_rel_path(rest, "entrypoint")?;
        return Ok(Path::new("/usr/bin").join(rel));
    }
    if let Some(rest) = raw.strip_prefix("/bin/") {
        let rel = validate_rel_path(rest, "entrypoint")?;
        return Ok(Path::new("/bin").join(rel));
    }
    validate_rel_path(raw, "entrypoint")
}

fn parse_bool(val: &str, line_no: usize, key: &str) -> Result<bool, PackManifestError> {
    match val.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(PackManifestError(format!(
            "line {line_no}: expected boolean `true`/`false` for `{key}`"
        ))),
    }
}

/// Parse and strictly validate `mzd-guest.toml` (production defaults: `allow_bench_cmdline = false`).
pub fn parse_guest_manifest(text: &str) -> Result<GuestManifest, PackManifestError> {
    parse_guest_manifest_with_options(text, false)
}

#[derive(Default)]
struct PendingGuestLayer {
    id: Option<String>,
    path: Option<PathBuf>,
    optional: bool,
    seen: HashSet<String>,
}

#[derive(Default)]
struct PendingLockedLayer {
    id: Option<String>,
    bundle: Option<PathBuf>,
    sha256: Option<Digest>,
    seen: HashSet<String>,
}

/// Parse and strictly validate `mzd-guest.toml` with explicit bench-cmdline policy.
pub fn parse_guest_manifest_with_options(
    text: &str,
    allow_bench_cmdline: bool,
) -> Result<GuestManifest, PackManifestError> {
    if text.len() as u64 > MAX_TOML_BYTES {
        return Err(PackManifestError(format!(
            "mzd-guest.toml exceeds maximum {MAX_TOML_BYTES} bytes"
        )));
    }
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut section = String::from("guest");
    let mut schema: Option<u32> = None;
    let mut protocol_version: Option<u32> = None;
    let mut id: Option<String> = None;
    let mut name: Option<String> = None;
    let mut version: Option<String> = None;
    let mut license: Option<String> = None;
    let mut board: Option<String> = None;
    let mut entrypoint: Option<PathBuf> = None;
    let mut binary: Option<PathBuf> = None;
    let mut rootfs: Option<PathBuf> = None;
    let mut args: Vec<String> = Vec::new();
    let mut assets: Vec<PathBuf> = Vec::new();
    let mut install_tips: Vec<String> = Vec::new();
    let mut layers: Vec<GuestLayerSpec> = Vec::new();
    let mut cur_layer: Option<PendingGuestLayer> = None;
    let mut seen_layer_ids: HashSet<String> = HashSet::new();
    let mut cmdline_extra: Option<String> = None;
    let mut healthy_timeout_ms: Option<u32> = None;
    let mut quiesce_budget_ms: Option<u32> = None;
    let mut mzdd_enabled: bool = true;
    let mut display_width: Option<u16> = None;
    let mut display_height: Option<u16> = None;
    let mut display_refresh_hz: Option<u16> = None;
    let mut drm_required: Option<bool> = None;
    let mut storage_quota_mib: Option<u32> = None;

    let flush_layer = |cur: &mut Option<PendingGuestLayer>,
                       out: &mut Vec<GuestLayerSpec>,
                       ids: &mut HashSet<String>|
     -> Result<(), PackManifestError> {
        if let Some(pending) = cur.take() {
            let id_val = pending.id.ok_or_else(|| {
                PackManifestError("[[layers]] block missing required `id`".to_string())
            })?;
            if !ids.insert(id_val.clone()) {
                return Err(PackManifestError(format!(
                    "duplicate [[layers]] id `{id_val}` in mzd-guest.toml"
                )));
            }
            out.push(GuestLayerSpec {
                id: id_val,
                path: pending.path,
                optional: pending.optional,
            });
        }
        Ok(())
    };

    for (line_no, raw_logical) in collect_toml_logical_lines(text)? {
        let line = raw_logical.as_str();
        if line.starts_with("[[") && line.ends_with("]]") {
            let sec = line[2..line.len() - 2].trim();
            if sec != "layers" {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown array section [[{sec}]] in mzd-guest.toml"
                )));
            }
            flush_layer(&mut cur_layer, &mut layers, &mut seen_layer_ids)?;
            cur_layer = Some(PendingGuestLayer::default());
            section = "layers".to_string();
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            flush_layer(&mut cur_layer, &mut layers, &mut seen_layer_ids)?;
            let sec = line[1..line.len() - 1].trim();
            if !matches!(sec, "guest" | "runtime" | "display" | "storage") {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown section [{sec}] in mzd-guest.toml"
                )));
            }
            section = sec.to_string();
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| PackManifestError(format!("line {line_no}: expected `key = value`")))?;
        let key = k.trim();
        if section == "layers" {
            let Some(ref mut pending) = cur_layer else {
                return Err(PackManifestError(format!(
                    "line {line_no}: internal layer parser state error"
                )));
            };
            if !pending.seen.insert(key.to_string()) {
                return Err(PackManifestError(format!(
                    "line {line_no}: duplicate key `{key}` in [[layers]]"
                )));
            }
            match key {
                "id" => {
                    let s = parse_quoted(v, line_no, key)?;
                    validate_guest_id(&s)?;
                    pending.id = Some(s);
                }
                "path" => {
                    let s = parse_quoted(v, line_no, key)?;
                    pending.path = Some(validate_rel_path(&s, "layers.path")?);
                }
                "optional" => {
                    pending.optional = parse_bool(v, line_no, key)?;
                }
                other => {
                    return Err(PackManifestError(format!(
                        "line {line_no}: unknown key `[[layers]].{other}` in mzd-guest.toml"
                    )));
                }
            }
            continue;
        }
        if !seen.insert((section.clone(), key.to_string())) {
            return Err(PackManifestError(format!(
                "line {line_no}: duplicate key `[{section}].{key}` in mzd-guest.toml"
            )));
        }
        match (section.as_str(), key) {
            ("guest", "schema") => {
                let n = v.trim().parse::<u32>().map_err(|_| {
                    PackManifestError(format!("line {line_no}: invalid integer for `schema`"))
                })?;
                if n != SUPPORTED_SCHEMA {
                    return Err(PackManifestError(format!(
                        "line {line_no}: unsupported schema {n} (expected {SUPPORTED_SCHEMA})"
                    )));
                }
                schema = Some(n);
            }
            ("guest", "id") => {
                let s = parse_quoted(v, line_no, key)?;
                validate_guest_id(&s)?;
                id = Some(s);
            }
            ("guest", "name") => {
                let s = parse_quoted(v, line_no, key)?;
                if s.is_empty() || s.len() > 80 {
                    return Err(PackManifestError(format!(
                        "line {line_no}: `name` must be 1..=80 characters"
                    )));
                }
                name = Some(s);
            }
            ("guest", "version") => {
                let s = parse_quoted(v, line_no, key)?;
                if s.is_empty()
                    || s.len() > 32
                    || s.bytes()
                        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
                {
                    return Err(PackManifestError(format!(
                        "line {line_no}: invalid `version` string `{s}`"
                    )));
                }
                version = Some(s);
            }
            ("guest", "license") => {
                let s = parse_quoted(v, line_no, key)?;
                if s.is_empty() || s.len() > 64 || s.bytes().any(|b| b.is_ascii_control()) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: invalid `license` string `{s}`"
                    )));
                }
                license = Some(s);
            }
            ("guest", "board") => {
                let s = parse_quoted(v, line_no, key)?;
                if s != "mazda-gen1" && s != "mazda-gen1-imx6q" {
                    return Err(PackManifestError(format!(
                        "line {line_no}: unsupported board `{s}` (expected `mazda-gen1` or `mazda-gen1-imx6q`)"
                    )));
                }
                board = Some(s);
            }
            ("guest", "entrypoint") => {
                let s = parse_quoted(v, line_no, key)?;
                entrypoint = Some(validate_entrypoint_path(&s)?);
            }
            ("guest", "binary") => {
                let s = parse_quoted(v, line_no, key)?;
                binary = Some(validate_rel_path(&s, "binary")?);
            }
            ("guest", "rootfs") => {
                let s = parse_quoted(v, line_no, key)?;
                rootfs = Some(validate_rel_path(&s, "rootfs")?);
            }
            ("guest", "args") => {
                let arr = parse_string_array(v, line_no, key)?;
                for a in &arr {
                    validate_arg_token(a)?;
                }
                args = arr;
            }
            ("guest", "assets") => {
                let arr = parse_string_array(v, line_no, key)?;
                let mut parsed = Vec::with_capacity(arr.len());
                for item in arr {
                    parsed.push(validate_rel_path(&item, key)?);
                }
                assets = parsed;
            }
            ("guest", "install_tips") => {
                let arr = parse_string_array(v, line_no, key)?;
                if arr.len() > MAX_INSTALL_TIPS {
                    return Err(PackManifestError(format!(
                        "line {line_no}: `install_tips` has {} entries (max {MAX_INSTALL_TIPS})",
                        arr.len()
                    )));
                }
                let mut parsed = Vec::with_capacity(arr.len());
                for item in arr {
                    parsed.push(validate_install_tip(&item, line_no)?);
                }
                install_tips = parsed;
            }
            ("guest", "cmdline_extra") => {
                let s = parse_quoted(v, line_no, key)?;
                if !s.is_empty() {
                    validate_cmdline_extra(&s, allow_bench_cmdline)?;
                    cmdline_extra = Some(s);
                }
            }
            ("runtime", "protocol_version") => {
                let n = v.trim().parse::<u32>().map_err(|_| {
                    PackManifestError(format!(
                        "line {line_no}: invalid integer for `protocol_version`"
                    ))
                })?;
                if n != SUPPORTED_SCHEMA {
                    return Err(PackManifestError(format!(
                        "line {line_no}: unsupported protocol_version {n} (expected {SUPPORTED_SCHEMA})"
                    )));
                }
                protocol_version = Some(n);
            }
            ("runtime", "healthy_timeout_ms") => {
                let n = v.trim().parse::<u32>().map_err(|_| {
                    PackManifestError(format!(
                        "line {line_no}: invalid integer for `healthy_timeout_ms`"
                    ))
                })?;
                if !(100..=60_000).contains(&n) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: `healthy_timeout_ms` out of range (100..=60000)"
                    )));
                }
                healthy_timeout_ms = Some(n);
            }
            ("runtime", "quiesce_budget_ms") => {
                let n = v.trim().parse::<u32>().map_err(|_| {
                    PackManifestError(format!(
                        "line {line_no}: invalid integer for `quiesce_budget_ms`"
                    ))
                })?;
                if !(1..=410).contains(&n) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: `quiesce_budget_ms` out of range (1..=410 ms ACC cut window)"
                    )));
                }
                quiesce_budget_ms = Some(n);
            }
            ("runtime", "mzdd") => {
                mzdd_enabled = parse_bool(v, line_no, key)?;
            }
            ("display", "width") => {
                let n = v.trim().parse::<u16>().map_err(|_| {
                    PackManifestError(format!("line {line_no}: invalid integer for `width`"))
                })?;
                if !(1..=4096).contains(&n) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: display `width` out of range"
                    )));
                }
                display_width = Some(n);
            }
            ("display", "height") => {
                let n = v.trim().parse::<u16>().map_err(|_| {
                    PackManifestError(format!("line {line_no}: invalid integer for `height`"))
                })?;
                if !(1..=4096).contains(&n) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: display `height` out of range"
                    )));
                }
                display_height = Some(n);
            }
            ("display", "refresh_hz") => {
                let n = v.trim().parse::<u16>().map_err(|_| {
                    PackManifestError(format!("line {line_no}: invalid integer for `refresh_hz`"))
                })?;
                if !(1..=120).contains(&n) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: display `refresh_hz` out of range"
                    )));
                }
                display_refresh_hz = Some(n);
            }
            ("display", "drm_required") => {
                drm_required = Some(parse_bool(v, line_no, key)?);
            }
            ("storage", "quota_mib") => {
                let n = v.trim().parse::<u32>().map_err(|_| {
                    PackManifestError(format!("line {line_no}: invalid integer for `quota_mib`"))
                })?;
                if !(1..=512).contains(&n) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: storage `quota_mib` out of range (1..=512 MiB)"
                    )));
                }
                storage_quota_mib = Some(n);
            }
            (sec, other) => {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown key `[{sec}].{other}` in mzd-guest.toml"
                )));
            }
        }
    }

    flush_layer(&mut cur_layer, &mut layers, &mut seen_layer_ids)?;

    let resolved_schema = schema.or(protocol_version).ok_or_else(|| {
        PackManifestError(
            "missing `schema = 1` or `[runtime] protocol_version = 1` in mzd-guest.toml"
                .to_string(),
        )
    })?;

    Ok(GuestManifest {
        schema: resolved_schema,
        id: id.ok_or_else(|| PackManifestError("missing `id`".to_string()))?,
        name: name.ok_or_else(|| PackManifestError("missing `name`".to_string()))?,
        version,
        license,
        board: board.unwrap_or_else(|| "mazda-gen1".to_string()),
        entrypoint: entrypoint
            .ok_or_else(|| PackManifestError("missing `entrypoint`".to_string()))?,
        binary,
        rootfs,
        args,
        assets,
        install_tips,
        layers,
        cmdline_extra,
        healthy_timeout_ms,
        quiesce_budget_ms,
        mzdd_enabled,
        display_width,
        display_height,
        display_refresh_hz,
        drm_required,
        storage_quota_mib,
    })
}

/// Parse and strictly validate `mzd-kit.lock`.
pub fn parse_kit_lock(text: &str) -> Result<KitLock, PackManifestError> {
    if text.len() as u64 > MAX_TOML_BYTES {
        return Err(PackManifestError(format!(
            "mzd-kit.lock exceeds maximum {MAX_TOML_BYTES} bytes"
        )));
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut in_layers = false;
    let mut schema: Option<u32> = None;
    let mut kit_version: Option<String> = None;
    let mut profile: Option<String> = None;
    let mut base_bundle: Option<PathBuf> = None;
    let mut base_sha256: Option<Digest> = None;
    let mut layers: Vec<LockedLayer> = Vec::new();
    let mut seen_layer_ids: HashSet<String> = HashSet::new();
    let mut cur_layer: Option<PendingLockedLayer> = None;

    let flush_lock_layer = |cur: &mut Option<PendingLockedLayer>,
                            out: &mut Vec<LockedLayer>,
                            ids: &mut HashSet<String>|
     -> Result<(), PackManifestError> {
        if let Some(pending) = cur.take() {
            let id_val = pending.id.ok_or_else(|| {
                PackManifestError("[[layers]] block missing `id` in mzd-kit.lock".to_string())
            })?;
            if !ids.insert(id_val.clone()) {
                return Err(PackManifestError(format!(
                    "duplicate [[layers]] id `{id_val}` in mzd-kit.lock"
                )));
            }
            let bundle_val = pending.bundle.ok_or_else(|| {
                PackManifestError(format!(
                    "[[layers]] `{id_val}` missing `bundle` in mzd-kit.lock"
                ))
            })?;
            let sha_val = pending.sha256.ok_or_else(|| {
                PackManifestError(format!(
                    "[[layers]] `{id_val}` missing `sha256` in mzd-kit.lock"
                ))
            })?;
            out.push(LockedLayer {
                id: id_val,
                bundle: bundle_val,
                sha256: sha_val,
            });
        }
        Ok(())
    };

    for (line_no, raw_logical) in collect_toml_logical_lines(text)? {
        let line = raw_logical.as_str();
        if line.starts_with("[[") && line.ends_with("]]") {
            let sec = line[2..line.len() - 2].trim();
            if sec != "layers" {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown array section [[{sec}]] in mzd-kit.lock"
                )));
            }
            flush_lock_layer(&mut cur_layer, &mut layers, &mut seen_layer_ids)?;
            cur_layer = Some(PendingLockedLayer::default());
            in_layers = true;
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            flush_lock_layer(&mut cur_layer, &mut layers, &mut seen_layer_ids)?;
            let sec = line[1..line.len() - 1].trim();
            if sec != "base" {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown section [{sec}] in mzd-kit.lock"
                )));
            }
            in_layers = false;
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| PackManifestError(format!("line {line_no}: expected `key = value`")))?;
        let key = k.trim();
        if in_layers {
            let Some(ref mut pending) = cur_layer else {
                return Err(PackManifestError(format!(
                    "line {line_no}: internal layer lock state error"
                )));
            };
            if !pending.seen.insert(key.to_string()) {
                return Err(PackManifestError(format!(
                    "line {line_no}: duplicate key `{key}` in [[layers]] of mzd-kit.lock"
                )));
            }
            match key {
                "id" => {
                    let s = parse_quoted(v, line_no, key)?;
                    validate_guest_id(&s)?;
                    pending.id = Some(s);
                }
                "bundle" => {
                    let s = parse_quoted(v, line_no, key)?;
                    pending.bundle = Some(validate_rel_path(&s, "layers.bundle")?);
                }
                "sha256" => {
                    let s = parse_quoted(v, line_no, key)?;
                    let d = Digest::from_hex(&s).map_err(|_| {
                        PackManifestError(format!(
                            "line {line_no}: invalid 64-hex SHA-256 for `layers.sha256`"
                        ))
                    })?;
                    pending.sha256 = Some(d);
                }
                other => {
                    return Err(PackManifestError(format!(
                        "line {line_no}: unknown key `[[layers]].{other}` in mzd-kit.lock"
                    )));
                }
            }
            continue;
        }
        if !seen.insert(key.to_string()) {
            return Err(PackManifestError(format!(
                "line {line_no}: duplicate key `{key}` in mzd-kit.lock"
            )));
        }
        match key {
            "schema" => {
                let n = v.trim().parse::<u32>().map_err(|_| {
                    PackManifestError(format!("line {line_no}: invalid integer for `schema`"))
                })?;
                if n != SUPPORTED_SCHEMA {
                    return Err(PackManifestError(format!(
                        "line {line_no}: unsupported schema {n}"
                    )));
                }
                schema = Some(n);
            }
            "kit_version" => {
                let s = parse_quoted(v, line_no, key)?;
                if s.is_empty()
                    || !s.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+')
                    })
                {
                    return Err(PackManifestError(format!(
                        "line {line_no}: invalid `kit_version`: `{s}`"
                    )));
                }
                kit_version = Some(s);
            }
            "profile" => {
                let s = parse_quoted(v, line_no, key)?;
                if s != "sd-only" && s != "fastboot-emmc-boot1" {
                    return Err(PackManifestError(format!(
                        "line {line_no}: unsupported profile `{s}`"
                    )));
                }
                profile = Some(s);
            }
            "base_bundle" => {
                let s = parse_quoted(v, line_no, key)?;
                base_bundle = Some(validate_rel_path(&s, key)?);
            }
            "base_sha256" => {
                let s = parse_quoted(v, line_no, key)?;
                let d = Digest::from_hex(&s).map_err(|_| {
                    PackManifestError(format!(
                        "line {line_no}: invalid 64-hex SHA-256 for `base_sha256`"
                    ))
                })?;
                base_sha256 = Some(d);
            }
            other => {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown key `{other}` in mzd-kit.lock"
                )));
            }
        }
    }

    flush_lock_layer(&mut cur_layer, &mut layers, &mut seen_layer_ids)?;

    Ok(KitLock {
        schema: schema.ok_or_else(|| PackManifestError("missing `schema = 1`".to_string()))?,
        kit_version: kit_version
            .ok_or_else(|| PackManifestError("missing `kit_version`".to_string()))?,
        profile: profile.unwrap_or_else(|| "fastboot-emmc-boot1".to_string()),
        base_bundle: base_bundle
            .ok_or_else(|| PackManifestError("missing `base_bundle`".to_string()))?,
        base_sha256: base_sha256
            .ok_or_else(|| PackManifestError("missing `base_sha256`".to_string()))?,
        layers,
    })
}

/// Format a deterministic `mzd-kit.lock` document.
pub fn format_kit_lock(lock: &KitLock) -> String {
    let mut out = format!(
        "schema = {}\nkit_version = \"{}\"\nprofile = \"{}\"\nbase_bundle = \"{}\"\nbase_sha256 = \"{}\"\n",
        lock.schema,
        lock.kit_version,
        lock.profile,
        lock.base_bundle.display(),
        lock.base_sha256.to_hex()
    );
    let mut sorted_layers: Vec<&LockedLayer> = lock.layers.iter().collect();
    sorted_layers.sort_by(|a, b| a.id.cmp(&b.id));
    for layer in sorted_layers {
        out.push_str(&format!(
            "\n[[layers]]\nid = \"{}\"\nbundle = \"{}\"\nsha256 = \"{}\"\n",
            layer.id,
            layer.bundle.display(),
            layer.sha256.to_hex()
        ));
    }
    out
}
