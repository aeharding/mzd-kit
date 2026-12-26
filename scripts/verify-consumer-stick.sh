#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Fail-closed consumer USB stick verifier for mzd-kit / Mazda Connect Gen-1.
#
# Strictly READ-ONLY: never creates, modifies, or deletes anything inside <USB_DIR>.
# Exits 0 ONLY when every consumer-readiness, integrity, ELF ABI, payload cap,
# bootstrapper, and cprxd BlueZ-DBus invariant passes!
#
# Usage:
#   scripts/verify-consumer-stick.sh <USB_DIR> [--allow-bench] [--allow-missing-zstd]
#                                    [--mzd-pack <BIN>] [--mzd-boot <BIN>]
#
# Checks enforced (fail-closed):
#   1. cmu-boot.toml (schema = 1) + [sha256] + root SHA256SUMS (all files regular,
#      non-symlink, no path traversal, exact SHA-256 match, rootfs.tar covered).
#   2. Zero bench/telnet cmdline flags (mzd.bench=1, greenlight.bench=1, etc.) in BOTH
#      cmu-boot.toml AND the raw DTB (/chosen/bootargs FDT parse + raw strings scan),
#      unless --allow-bench is explicitly passed.
#   3. mzd-carrier and option-a2-ffx00 (when present) are stripped static ARMv7 LE ELFs:
#      0 PT_INTERP, 0 DT_NEEDED, 0 .symtab/.debug_*, 0 __atomic_*_8 (pure Python ELF32).
#   4. mzd-bootstrap/ (when present): valid mzd-bootstrap/SHA256SUMS covering all 4 OEM
#      scripts, non-empty run.sh, 0-byte jci-autoupdate, exact 178-char Kenatia .up
#      trigger, zero stray *.up files, and no UNINSTALL_MZD_BOOTSTRAP marker.
#   5. cprxd BlueZ-DBus footgun killer: inspects rootfs.tar (and boot/rootfs.tar) and
#      initramfs / guest-initramfs*.cpio* (supporting multi-member concatenated CPIO +
#      gzip + xz + RFC 8878 zstd frames; fails closed if a zstd frame is encountered
#      and zstd is not installed, unless --allow-missing-zstd is passed). If cprxd is
#      present, FAILS CLOSED unless it is an ARMv7 LE ELF with DT_NEEDED libdbus-1.so.3
#      AND embeds BOTH ec884348-cd41-40a2-9727-575d50bf1fd3 AND bluez_profiles_ready.
#      Check the resolved WL128x NVS length in radio images and the early slot archive.
#   6. Payload caps & retired-bloat guard: Two-Stage Stage 1 MZD1 <= 256 KiB +
#      stage2-overlay <= 12 MiB (or Live-USB kernel+DTB <= 16 MiB, initramfs <= 64 MiB),
#      and ZERO retired `mzd_boot_initramfs` manifest keys or `mzd-boot-*.cpio*` files.
#   7. Cross-checks via `mzd-pack verify --dir` and `mzd-boot verify-bundle --boot-dir --json`
#      when explicitly provided or discovered on PATH.

set -euo pipefail

usage() {
  cat << 'EOF'
Usage:
  scripts/verify-consumer-stick.sh <USB_DIR> [OPTIONS]

Options:
  --allow-bench          Allow bench/telnet kernel cmdline tokens (mzd.bench=1, etc.)
  --allow-missing-zstd   Bypass fail-closed check when zstd is missing for .cpio.zst frames
  --require-zstd         Backwards-compatible alias for the default fail-closed zstd check
  --mzd-pack <BIN>       Explicit mzd-pack binary to run `mzd-pack verify --dir <USB_DIR>`
  --mzd-boot <BIN>       Explicit mzd-boot binary to run `mzd-boot verify-bundle --boot-dir <USB_DIR> --json`
  -h, --help             Show this help text
EOF
}

USB_DIR=""
ALLOW_BENCH=0
ALLOW_MISSING_ZSTD=0
MZD_PACK_BIN=""
MZD_PACK_EXPLICIT=0
MZD_BOOT_BIN=""
MZD_BOOT_EXPLICIT=0

while [ $# -gt 0 ]; do
  case "$1" in
    --allow-bench)
      ALLOW_BENCH=1
      shift
      ;;
    --allow-missing-zstd)
      ALLOW_MISSING_ZSTD=1
      shift
      ;;
    --require-zstd)
      ALLOW_MISSING_ZSTD=0
      shift
      ;;
    --mzd-pack)
      if [ $# -lt 2 ] || [ -z "$2" ]; then
        echo "[FAIL] --mzd-pack requires a binary path" >&2
        exit 2
      fi
      MZD_PACK_BIN="$2"
      MZD_PACK_EXPLICIT=1
      shift 2
      ;;
    --mzd-boot)
      if [ $# -lt 2 ] || [ -z "$2" ]; then
        echo "[FAIL] --mzd-boot requires a binary path" >&2
        exit 2
      fi
      MZD_BOOT_BIN="$2"
      MZD_BOOT_EXPLICIT=1
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    --)
      shift
      break
      ;;
    -*)
      echo "[FAIL] Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
    *)
      if [ -n "${USB_DIR}" ]; then
        echo "[FAIL] Unexpected extra positional argument: $1" >&2
        usage >&2
        exit 2
      fi
      USB_DIR="$1"
      shift
      ;;
  esac
done

while [ $# -gt 0 ]; do
  if [ -n "${USB_DIR}" ]; then
    echo "[FAIL] Unexpected extra positional argument: $1" >&2
    usage >&2
    exit 2
  fi
  USB_DIR="$1"
  shift
done

if [ -z "${USB_DIR}" ]; then
  echo "[FAIL] Missing required <USB_DIR> argument" >&2
  usage >&2
  exit 2
fi

if ! command -v python3 >/dev/null 2>&1; then
  echo "[FAIL] python3 is required to run verify-consumer-stick.sh" >&2
  exit 1
fi

echo "=== mzd-kit Consumer USB Stick Verifier (read-only) ==="
echo "Target: ${USB_DIR}"

PY_RC=0
python3 - "${USB_DIR}" "${ALLOW_BENCH}" "${ALLOW_MISSING_ZSTD}" << 'PYEOF' || PY_RC=$?
import hashlib
import lzma
import os
import posixpath
import re
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import zlib

# Exact payload & Two-Stage /dev/ffx00 constants (boot/crates/mzd-carrier + mzd-option-a2-ffx00).
SECTOR_SIZE = 512
MAX_LIVE_KERNEL_BYTES = 16 * 1024 * 1024
MAX_LIVE_INITRAMFS_BYTES = 64 * 1024 * 1024
MAX_MANIFEST_BYTES = 64 * 1024
MAX_SUMS_BYTES = 1024 * 1024
MAX_ARCHIVE_MEMBER_BYTES = 64 * 1024 * 1024
MAX_DECOMPRESSED_BYTES = 512 * 1024 * 1024
MAX_INITRAMFS_DEPTH = 4
MZD1_MIN_BYTES = 0x200 + 64
MZD1_MAX_BYTES = 256 * 1024
MZD1_HDR_OFF = 0x40
MZD1_HDR_LEN = 64
MZD1_STUB_OFF = 0x80
MZD1_ZIMAGE_MAGIC = 0x016F2818
MZD1_MIN_ABI_VER = 2
MAX_STAGE2_OVERLAY_BYTES = 12 * 1024 * 1024
MAX_SLOT_INITRAMFS_BYTES = 64 * 1024 * 1024

# Exact 178-char Kenatia zero-serial 74.00.324A+ jci-autoupdate trigger filename.
V74_UP_TRIGGER = (
    "$(S=${HOME%root}; N=0; for D in sda1 sdb1 sdc1 sdd1; do "
    "P=${S}tmp${S}mnt${S}$D; I=$P${S}mzd-bootstrap${S}run.sh; "
    "[ -f $I ] && { N=$((N+1)); F=$I; }; done; [ $N = 1 ] && sh $F).up"
)

REQUIRED_BOOTSTRAP_FILES = (
    "mzd-bootstrap.sh",
    "mzd-bootstrap-hook.sh",
    "mzd-oem-prompt.sh",
    "mzd-oem-prompt.js",
)

FORBIDDEN_BENCH_EXACT = frozenset((
    "mzd.bench=1",
    "mzd.telnet=1",
    "greenlight.bench=1",
    "greenlight.bench_overlay=1",
    "greenlight.telnet=1",
    "greenlight.bench_gps=1",
))
FORBIDDEN_BENCH_PREFIXES = (
    "mzd.bench_ip=",
    "mzd.bench_gw=",
    "greenlight.bench_ip=",
    "greenlight.bench_gw=",
)
FORBIDDEN_BENCH_RAW_RE = re.compile(
    rb"(?<![A-Za-z0-9_.-])("
    rb"(?:mzd\.bench=1|mzd\.telnet=1|greenlight\.bench=1|greenlight\.bench_overlay=1|"
    rb"greenlight\.telnet=1|greenlight\.bench_gps=1)(?![A-Za-z0-9_.-])"
    rb"|(?:mzd\.bench_ip=|mzd\.bench_gw=|greenlight\.bench_ip=|greenlight\.bench_gw=)"
    rb")"
)

CPRXD_REQUIRED_UUID = b"ec884348-cd41-40a2-9727-575d50bf1fd3"
CPRXD_REQUIRED_STAGE = b"bluez_profiles_ready"
CPRXD_REQUIRED_NEEDED = "libdbus-1.so.3"
CPRXD_HOOK_PATH = "etc/mzd/services.d/cprxd.sh"
MESA_PROFILE_PATHS = (
    "usr/share/mzd/mesa-profile.txt",
    "usr/share/greenlight/mesa-profile.txt",
)
MESA_PROFILE_PATH_SET = frozenset(MESA_PROFILE_PATHS)
MAX_MESA_PROFILE_BYTES = 64 * 1024
CPRXD_CANONICAL_PATHS = frozenset((
    "usr/bin/cprxd",
    "bin/cprxd",
    "usr/local/bin/cprxd",
    "usr/sbin/cprxd",
    "sbin/cprxd",
))

ATOMIC8_RE = re.compile(rb"__atomic_[A-Za-z0-9_]+_8(?![A-Za-z0-9_])")
HEX64_RE = re.compile(r"^[0-9a-fA-F]{64}$")

failures = []
warnings = []
passes = []


def ok(msg):
    passes.append(msg)
    print(f"  [PASS] {msg}")


def warn(msg):
    warnings.append(msg)
    print(f"  [WARN] {msg}")


def fail(msg):
    failures.append(msg)
    print(f"  [FAIL] {msg}", file=sys.stderr)


def validate_rel_path(rel):
    """Exact parity with boot/crates/mzd-carrier/src/manifest.rs::SafeRelPath::parse."""
    if not rel:
        return "empty relative path"
    if rel.startswith("/") or rel.startswith("\\"):
        return f"absolute path forbidden: {rel!r}"
    if rel.endswith("/") or rel.endswith("\\"):
        return f"trailing slash forbidden: {rel!r}"
    if "\\" in rel:
        return f"backslash forbidden: {rel!r}"
    if ":" in rel:
        return f"colon / drive prefix forbidden: {rel!r}"
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in rel):
        return f"control character forbidden in path: {rel!r}"
    segs = rel.split("/")
    for seg in segs:
        if not seg:
            return f"empty path segment ('//') forbidden: {rel!r}"
        if seg in (".", ".."):
            return f"path traversal segment ({seg!r}) forbidden: {rel!r}"
    return None


def resolve_no_symlink(root_dir, rel, expect_dir=False):
    """Walk rel under root_dir component-by-component with lstat; refuse any symlink."""
    err = validate_rel_path(rel)
    if err is not None:
        return None, None, err
    cur = root_dir
    segs = rel.split("/")
    for idx, seg in enumerate(segs):
        cur = os.path.join(cur, seg)
        try:
            st = os.lstat(cur)
        except FileNotFoundError:
            return None, None, f"missing path: {rel}"
        except OSError as exc:
            return None, None, f"cannot stat {rel}: {exc}"
        if stat.S_ISLNK(st.st_mode):
            return None, None, f"symlink forbidden: {'/'.join(segs[: idx + 1])}"
        is_last = idx == len(segs) - 1
        if not is_last:
            if not stat.S_ISDIR(st.st_mode):
                return None, None, f"non-directory parent component: {'/'.join(segs[: idx + 1])}"
        else:
            if expect_dir:
                if not stat.S_ISDIR(st.st_mode):
                    return None, None, f"expected directory, got non-directory: {rel}"
            else:
                if not stat.S_ISREG(st.st_mode):
                    return None, None, f"expected regular file, got non-regular file: {rel}"
            return cur, st, None
    return None, None, f"empty path: {rel}"


def sha256_file(path):
    h = hashlib.sha256()
    total = 0
    with open(path, "rb") as fh:
        while True:
            chunk = fh.read(65536)
            if not chunk:
                break
            total += len(chunk)
            h.update(chunk)
    return total, h.hexdigest()


def strip_toml_comment(line):
    in_dq = False
    in_sq = False
    escaped = False
    for idx, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if in_dq:
            if ch == "\\":
                escaped = True
            elif ch == '"':
                in_dq = False
        elif in_sq:
            if ch == "'":
                in_sq = False
        else:
            if ch == '"':
                in_dq = True
            elif ch == "'":
                in_sq = True
            elif ch == "#":
                return line[:idx]
    return line


def parse_toml_string(val, line_no, key):
    t = val.strip()
    if len(t) >= 2 and t[0] == "'" and t[-1] == "'":
        inner = t[1:-1]
        if "'" in inner:
            raise ValueError(f"line {line_no}: invalid literal string for `{key}`")
        return inner
    if len(t) < 2 or t[0] != '"' or t[-1] != '"':
        raise ValueError(f"line {line_no}: expected quoted string for `{key}`")
    inner = t[1:-1]
    out = []
    i = 0
    n = len(inner)
    while i < n:
        ch = inner[i]
        if ch == "\\":
            i += 1
            if i >= n:
                raise ValueError(f"line {line_no}: trailing escape in `{key}`")
            esc = inner[i]
            esc_map = {
                "n": "\n",
                "r": "\r",
                "t": "\t",
                '"': '"',
                "\\": "\\",
            }
            if esc not in esc_map:
                raise ValueError(f"line {line_no}: unsupported escape \\{esc} in `{key}`")
            out.append(esc_map[esc])
        elif ch == '"':
            raise ValueError(f"line {line_no}: unescaped quote in `{key}`")
        else:
            out.append(ch)
        i += 1
    return "".join(out)


def parse_cmu_boot_toml(text):
    section = "root"
    seen_sections = set()
    seen_keys = set()
    root_kv = {}
    sha_kv = {}
    safety_kv = {}

    allowed_root = frozenset((
        "schema",
        "id",
        "name",
        "version",
        "mzd_boot_version",
        "board",
        "kexec_mode",
        "kexec_module",
        "kernel",
        "dtb",
        "initramfs",
        "stage1_bin",
        "stage2_overlay",
        "slot_initramfs",
        "cmdline",
    ))
    allowed_sha = frozenset((
        "kexec_module",
        "kernel",
        "dtb",
        "initramfs",
        "stage1_bin",
        "stage2_overlay",
        "slot_initramfs",
        "rootfs_tar",
        "rootfs_tar_sha256",
    ))
    allowed_safety = frozenset((
        "max_unsettled_boots",
        "defer_on_reverse",
        "escape_hatch",
    ))

    for line_no, raw_line in enumerate(text.splitlines(), 1):
        line = strip_toml_comment(raw_line).strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]"):
            sec = line[1:-1].strip()
            if sec not in ("sha256", "safety"):
                raise ValueError(f"line {line_no}: unknown section [{sec}]")
            if sec in seen_sections:
                raise ValueError(f"line {line_no}: duplicate section [{sec}]")
            seen_sections.add(sec)
            section = sec
            continue
        if "=" not in line:
            raise ValueError(f"line {line_no}: expected `key = value`")
        key_raw, val_raw = line.split("=", 1)
        key = key_raw.strip()
        val = val_raw.strip()
        if (section, key) in seen_keys:
            raise ValueError(f"line {line_no}: duplicate key `{key}` in [{section}]")
        seen_keys.add((section, key))

        if section == "root":
            if key not in allowed_root:
                raise ValueError(f"line {line_no}: unknown top-level key `{key}`")
            if key == "schema":
                try:
                    n = int(val, 10)
                except ValueError:
                    raise ValueError(f"line {line_no}: invalid integer for schema")
                if n != 1:
                    raise ValueError(f"line {line_no}: unsupported schema {n} (expected 1)")
                root_kv[key] = n
            else:
                s = parse_toml_string(val, line_no, key)
                if key == "id":
                    trimmed_id = s.strip()
                    if trimmed_id and not re.fullmatch(r"[a-z0-9][a-z0-9_-]{0,47}", trimmed_id):
                        raise ValueError(
                            f"line {line_no}: invalid id {s!r} (must match [a-z0-9][a-z0-9_-]{{0,47}})"
                        )
                    s = trimmed_id
                if key == "kexec_mode" and s not in ("staged", "direct"):
                    raise ValueError(f"line {line_no}: unsupported kexec_mode {s!r}")
                if key in (
                    "kernel",
                    "dtb",
                    "initramfs",
                    "kexec_module",
                    "stage1_bin",
                    "stage2_overlay",
                    "slot_initramfs",
                ):
                    perr = validate_rel_path(s)
                    if perr is not None:
                        raise ValueError(f"line {line_no}: invalid path for `{key}`: {perr}")
                if key == "cmdline" and len(s.encode("utf-8")) > 512:
                    raise ValueError(f"line {line_no}: cmdline exceeds 512 bytes")
                root_kv[key] = s
        elif section == "sha256":
            if key not in allowed_sha:
                raise ValueError(f"line {line_no}: unknown [sha256] key `{key}`")
            s = parse_toml_string(val, line_no, key)
            if not HEX64_RE.match(s):
                raise ValueError(f"line {line_no}: invalid SHA-256 hex for sha256.{key}")
            norm_key = "rootfs_tar" if key in ("rootfs_tar", "rootfs_tar_sha256") else key
            if norm_key in sha_kv:
                raise ValueError(
                    f"line {line_no}: duplicate [sha256] rootfs_tar / rootfs_tar_sha256 key"
                )
            sha_kv[norm_key] = s.lower()
        elif section == "safety":
            if key not in allowed_safety:
                raise ValueError(f"line {line_no}: unknown [safety] key `{key}`")
            if key == "max_unsettled_boots":
                try:
                    n = int(val, 10)
                except ValueError:
                    raise ValueError(f"line {line_no}: invalid integer for max_unsettled_boots")
                if n < 1 or n > 64:
                    raise ValueError(f"line {line_no}: max_unsettled_boots out of range 1..64")
                safety_kv[key] = n
            elif key == "defer_on_reverse":
                if val == "true":
                    safety_kv[key] = True
                elif val == "false":
                    safety_kv[key] = False
                else:
                    raise ValueError(f"line {line_no}: defer_on_reverse must be true/false")
            elif key == "escape_hatch":
                s = parse_toml_string(val, line_no, key)
                if s not in ("hold-back", "none"):
                    raise ValueError(f"line {line_no}: unsupported escape_hatch {s!r}")
                safety_kv[key] = s

    if root_kv.get("schema") != 1:
        raise ValueError("missing required `schema = 1`")
    for req in ("name", "board", "kernel", "dtb"):
        if not root_kv.get(req) or not str(root_kv.get(req)).strip():
            raise ValueError(f"missing required non-empty top-level key `{req}`")

    # Enforce 1:1 pairing between declared payload keys and [sha256] keys.
    payload_keys = (
        "kernel",
        "dtb",
        "kexec_module",
        "initramfs",
        "stage1_bin",
        "stage2_overlay",
        "slot_initramfs",
    )
    for pk in payload_keys:
        has_path = pk in root_kv
        has_sha = pk in sha_kv
        if has_path and not has_sha:
            raise ValueError(f"declared payload `{pk}` missing [sha256].{pk} digest")
        if has_sha and not has_path:
            raise ValueError(f"orphan [sha256].{pk} digest with no top-level `{pk}` path")
    if ("stage1_bin" in root_kv) != ("stage2_overlay" in root_kv):
        raise ValueError(
            "cmu-boot.toml must declare `stage1_bin` and `stage2_overlay` together"
        )

    return root_kv, sha_kv, safety_kv


def parse_sha256sums_file(path, label):
    st = os.lstat(path)
    if st.st_size == 0 or st.st_size > MAX_SUMS_BYTES:
        raise ValueError(f"{label} invalid size ({st.st_size} bytes)")
    with open(path, "rb") as fh:
        raw = fh.read()
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise ValueError(f"{label} is not valid UTF-8: {exc}")

    entries = {}
    for line_no, raw_line in enumerate(text.splitlines(), 1):
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        m = re.match(r"^([0-9a-fA-F]{64})[ \t]+(\*?)(.+)$", line)
        if not m:
            raise ValueError(f"{label}:{line_no}: malformed SHA256SUMS entry")
        digest = m.group(1).lower()
        rel = m.group(3)
        if rel.startswith("./"):
            rel = rel[2:]
        perr = validate_rel_path(rel)
        if perr is not None:
            raise ValueError(f"{label}:{line_no}: invalid path `{rel}` ({perr})")
        if rel in entries:
            raise ValueError(f"{label}:{line_no}: duplicate entry `{rel}`")
        entries[rel] = digest
    if not entries:
        raise ValueError(f"{label} contains zero entries")
    return entries


def find_forbidden_bench_tokens_in_text(cmdline):
    hits = []
    for tok in cmdline.split():
        if tok in FORBIDDEN_BENCH_EXACT or any(tok.startswith(p) for p in FORBIDDEN_BENCH_PREFIXES):
            if tok not in hits:
                hits.append(tok)
    return hits


def parse_fdt_chosen_bootargs(data):
    """Parse FDT v16/v17 blob and extract /chosen/bootargs (fail closed on malformed FDT)."""
    if len(data) < 40:
        raise ValueError(f"DTB truncated ({len(data)} bytes < 40)")
    (
        magic,
        totalsize,
        off_dt_struct,
        off_dt_strings,
        _off_mem_rsvmap,
        version,
        last_comp_version,
        _boot_cpuid_phys,
        size_dt_strings,
        size_dt_struct,
    ) = struct.unpack_from(">10I", data, 0)
    if magic != 0xD00DFEED:
        raise ValueError(f"invalid DTB magic 0x{magic:08x} (expected 0xd00dfeed)")
    if totalsize > len(data) or totalsize < 40:
        raise ValueError(f"invalid DTB totalsize {totalsize} (file len {len(data)})")
    if version < 16 or last_comp_version > 17:
        raise ValueError(f"unsupported FDT version {version} (last_comp {last_comp_version})")
    if off_dt_struct + size_dt_struct > totalsize or off_dt_strings + size_dt_strings > totalsize:
        raise ValueError("DTB struct/strings blocks exceed totalsize")

    struct_end = off_dt_struct + size_dt_struct
    strings_end = off_dt_strings + size_dt_strings
    off = off_dt_struct
    stack = []
    bootargs = None
    saw_end = False

    while off + 4 <= struct_end:
        token = struct.unpack_from(">I", data, off)[0]
        off += 4
        if token == 1:  # FDT_BEGIN_NODE
            nul = data.find(b"\x00", off, struct_end)
            if nul == -1:
                raise ValueError("unterminated FDT_BEGIN_NODE name")
            node_name = data[off:nul].decode("latin-1")
            off = ((nul + 1) + 3) & ~3
            stack.append(node_name)
        elif token == 2:  # FDT_END_NODE
            if not stack:
                raise ValueError("unbalanced FDT_END_NODE")
            stack.pop()
        elif token == 3:  # FDT_PROP
            if off + 8 > struct_end:
                raise ValueError("truncated FDT_PROP header")
            prop_len, nameoff = struct.unpack_from(">II", data, off)
            off += 8
            if off + prop_len > struct_end:
                raise ValueError("truncated FDT_PROP payload")
            prop_val = data[off : off + prop_len]
            off = ((off + prop_len) + 3) & ~3
            if off_dt_strings + nameoff >= strings_end:
                raise ValueError("FDT_PROP nameoff out of bounds")
            snul = data.find(b"\x00", off_dt_strings + nameoff, strings_end)
            if snul == -1:
                raise ValueError("unterminated FDT property name")
            prop_name = data[off_dt_strings + nameoff : snul].decode("latin-1")
            if stack == ["", "chosen"] and prop_name == "bootargs":
                raw_s = prop_val.split(b"\x00", 1)[0]
                bootargs = raw_s.decode("utf-8", errors="replace")
        elif token == 4:  # FDT_NOP
            continue
        elif token == 9:  # FDT_END
            saw_end = True
            break
        else:
            raise ValueError(f"unknown FDT token 0x{token:08x} at offset {off - 4}")

    if not saw_end:
        raise ValueError("missing FDT_END token")
    return bootargs


def read_cstr(buf, offset, end_limit):
    if offset < 0 or offset >= end_limit:
        return None
    nul = buf.find(b"\x00", offset, end_limit)
    if nul == -1:
        return None
    return buf[offset:nul].decode("utf-8", errors="replace")


def parse_elf32_arm(data, label):
    """Pure-Python ELF32 ARMv7 parser (PT_INTERP, PT_DYNAMIC/DT_NEEDED, sections, symbols)."""
    n = len(data)
    if n < 52:
        raise ValueError(f"{label}: file too small for ELF32 header ({n} bytes)")
    if data[:4] != b"\x7fELF":
        raise ValueError(f"{label}: not an ELF binary (bad magic {data[:4]!r})")
    ei_class = data[4]
    ei_data = data[5]
    if ei_class != 1:
        raise ValueError(f"{label}: expected 32-bit ELF (EI_CLASS=1), got {ei_class}")
    if ei_data != 1:
        raise ValueError(f"{label}: expected little-endian ELF (EI_DATA=1), got {ei_data}")

    (
        e_type,
        e_machine,
        _e_version,
        _e_entry,
        e_phoff,
        e_shoff,
        _e_flags,
        _e_ehsize,
        e_phentsize,
        e_phnum,
        e_shentsize,
        e_shnum,
        e_shstrndx,
    ) = struct.unpack_from("<HHIIIIIHHHHHH", data, 16)

    if e_type not in (2, 3):  # ET_EXEC or ET_DYN (PIE / shared)
        raise ValueError(f"{label}: expected executable/PIE ELF (e_type=2 or 3), got {e_type}")
    if e_machine != 40:  # EM_ARM
        raise ValueError(f"{label}: expected ARMv7 ELF (e_machine=40), got {e_machine}")
    if e_phnum == 0xFFFF or e_shnum == 0xFFFF or e_shstrndx == 0xFFFF:
        raise ValueError(f"{label}: extended ELF numbering (0xFFFF) unsupported")

    pt_interp_count = 0
    pt_loads = []
    pt_dynamics = []

    if e_phnum > 0:
        if e_phentsize < 32:
            raise ValueError(f"{label}: invalid e_phentsize {e_phentsize}")
        if e_phoff + e_phnum * e_phentsize > n:
            raise ValueError(f"{label}: program header table out of bounds")
        for i in range(e_phnum):
            poff = e_phoff + i * e_phentsize
            p_type, p_offset, p_vaddr, _p_paddr, p_filesz, _p_memsz, _p_flags, _p_align = (
                struct.unpack_from("<8I", data, poff)
            )
            if p_type == 1:  # PT_LOAD
                pt_loads.append((p_vaddr, p_offset, p_filesz))
            elif p_type == 2:  # PT_DYNAMIC
                if p_offset + p_filesz > n:
                    raise ValueError(f"{label}: PT_DYNAMIC segment out of bounds")
                pt_dynamics.append((p_offset, p_filesz))
            elif p_type == 3:  # PT_INTERP
                pt_interp_count += 1

    sections = []
    if e_shnum > 0:
        if e_shentsize < 40:
            raise ValueError(f"{label}: invalid e_shentsize {e_shentsize}")
        if e_shoff + e_shnum * e_shentsize > n:
            raise ValueError(f"{label}: section header table out of bounds")
        for i in range(e_shnum):
            soff = e_shoff + i * e_shentsize
            sh = struct.unpack_from("<10I", data, soff)
            sections.append(sh)

    shstr_bounds = None
    if e_shnum > 0 and e_shstrndx < e_shnum:
        shstr = sections[e_shstrndx]
        if shstr[4] + shstr[5] <= n:
            shstr_bounds = (shstr[4], shstr[4] + shstr[5])

    has_symtab = False
    debug_sections = []
    sym_names = []
    sht_dynamics = []

    for sh in sections:
        sh_name, sh_type, _sh_flags, _sh_addr, sh_offset, sh_size, sh_link, _sh_info, _sh_align, sh_entsize = sh
        sname = ""
        if shstr_bounds is not None:
            resolved = read_cstr(data, shstr_bounds[0] + sh_name, shstr_bounds[1])
            if resolved is not None:
                sname = resolved
        if sh_type == 2 or sname == ".symtab":  # SHT_SYMTAB
            has_symtab = True
        if sname.startswith(".debug_") or sname.startswith(".zdebug_"):
            debug_sections.append(sname)
        if sh_type == 6:  # SHT_DYNAMIC
            if sh_offset + sh_size > n:
                raise ValueError(f"{label}: SHT_DYNAMIC section out of bounds")
            sht_dynamics.append((sh_offset, sh_size, sh_link))
        if sh_type in (2, 11) and sh_entsize >= 16 and sh_link < len(sections):  # SYMTAB / DYNSYM
            if sh_offset + sh_size <= n:
                str_sh = sections[sh_link]
                str_off, str_sz = str_sh[4], str_sh[5]
                if str_off + str_sz <= n:
                    cnt = sh_size // sh_entsize
                    for j in range(cnt):
                        st_name = struct.unpack_from("<I", data, sh_offset + j * sh_entsize)[0]
                        if st_name != 0:
                            nm = read_cstr(data, str_off + st_name, str_off + str_sz)
                            if nm:
                                sym_names.append(nm)

    def vaddr_to_offset(vaddr):
        for p_vaddr, p_offset, p_filesz in pt_loads:
            if p_vaddr <= vaddr < p_vaddr + p_filesz:
                return p_offset + (vaddr - p_vaddr)
        return None

    def extract_dt_needed(dyn_off, dyn_sz, fallback_sh_link=None):
        needed_offsets = []
        strtab_vaddr = None
        strtab_sz = None
        pos = dyn_off
        end = dyn_off + dyn_sz
        while pos + 8 <= end:
            d_tag, d_val = struct.unpack_from("<II", data, pos)
            pos += 8
            if d_tag == 0:  # DT_NULL
                break
            elif d_tag == 1:  # DT_NEEDED
                needed_offsets.append(d_val)
            elif d_tag == 5:  # DT_STRTAB
                strtab_vaddr = d_val
            elif d_tag == 10:  # DT_STRSZ
                strtab_sz = d_val
        if not needed_offsets:
            return []
        str_off = None
        str_end = None
        if strtab_vaddr is not None:
            mapped = vaddr_to_offset(strtab_vaddr)
            if mapped is not None and mapped < n:
                str_off = mapped
                if strtab_sz is not None and mapped + strtab_sz <= n:
                    str_end = mapped + strtab_sz
                else:
                    str_end = n
        if str_off is None and fallback_sh_link is not None and fallback_sh_link < len(sections):
            lsh = sections[fallback_sh_link]
            if lsh[4] + lsh[5] <= n:
                str_off = lsh[4]
                str_end = lsh[4] + lsh[5]
        if str_off is None and sht_dynamics:
            lidx = sht_dynamics[0][2]
            if lidx < len(sections):
                lsh = sections[lidx]
                if lsh[4] + lsh[5] <= n:
                    str_off = lsh[4]
                    str_end = lsh[4] + lsh[5]
        if str_off is None:
            raise ValueError(
                f"{label}: ELF has {len(needed_offsets)} DT_NEEDED entries but DT_STRTAB could not be resolved"
            )
        out = []
        for noff in needed_offsets:
            s = read_cstr(data, str_off + noff, str_end)
            if s is None:
                raise ValueError(f"{label}: invalid DT_NEEDED string offset {noff}")
            out.append(s)
        return out

    dt_needed = []
    if pt_dynamics:
        for doff, dsz in pt_dynamics:
            dt_needed.extend(extract_dt_needed(doff, dsz))
    elif sht_dynamics:
        for doff, dsz, slink in sht_dynamics:
            dt_needed.extend(extract_dt_needed(doff, dsz, slink))

    atomic8_hits = set()
    for sym in sym_names:
        if sym.startswith("__atomic_") and sym.endswith("_8"):
            atomic8_hits.add(sym)
    for m in ATOMIC8_RE.finditer(data):
        atomic8_hits.add(m.group(0).decode("ascii", errors="replace"))

    return {
        "e_type": e_type,
        "e_machine": e_machine,
        "pt_interp_count": pt_interp_count,
        "dt_needed": dt_needed,
        "has_symtab": has_symtab,
        "debug_sections": debug_sections,
        "atomic8_hits": sorted(atomic8_hits),
        "has_dynamic": bool(pt_dynamics or sht_dynamics),
    }


def verify_static_musl_arm_elf_bytes(data, label):
    try:
        info = parse_elf32_arm(data, label)
    except ValueError as exc:
        fail(str(exc))
        return False
    errs = []
    if info["pt_interp_count"] != 0:
        errs.append(f"PT_INTERP count={info['pt_interp_count']} (must be 0)")
    if info["dt_needed"]:
        errs.append(f"DT_NEEDED={info['dt_needed']} (must be empty)")
    if info["has_symtab"]:
        errs.append("unstripped (.symtab present)")
    if info["debug_sections"]:
        errs.append(f"unstripped debug sections present: {info['debug_sections']}")
    if info["atomic8_hits"]:
        errs.append(f"forbidden 64-bit software atomic symbols: {info['atomic8_hits']}")
    if errs:
        fail(f"{label} failed stripped static ARMv7 musl ELF check: {'; '.join(errs)}")
        return False
    ok(
        f"{label}: stripped static ARMv7 LE ELF verified "
        f"({len(data)} B, 0 PT_INTERP, 0 DT_NEEDED, 0 .symtab/.debug_*, 0 __atomic_*_8)"
    )
    return True


def verify_static_musl_arm_elf(path, label):
    with open(path, "rb") as fh:
        data = fh.read()
    return verify_static_musl_arm_elf_bytes(data, label)


def normalize_archive_path(raw_name):
    p = raw_name.replace("\\", "/")
    while p.startswith("/"):
        p = p[1:]
    while p.startswith("./"):
        p = p[2:]
    if not p or p == ".":
        return ""
    norm = posixpath.normpath(p)
    if norm in (".", "..") or norm.startswith("../"):
        return ""
    return norm


def is_cprxd_path(norm_path, data_prefix=b""):
    if norm_path in CPRXD_CANONICAL_PATHS:
        return True
    if posixpath.basename(norm_path) == "cprxd" and data_prefix.startswith(b"\x7fELF"):
        return True
    return False


def validate_cprxd_binary(data, source_desc):
    try:
        info = parse_elf32_arm(data, source_desc)
    except ValueError as exc:
        fail(f"{source_desc}: invalid ARMv7 ELF ({exc})")
        return

    errs = []
    if CPRXD_REQUIRED_NEEDED not in info["dt_needed"]:
        errs.append(
            f"missing DT_NEEDED `{CPRXD_REQUIRED_NEEDED}` (found: {info['dt_needed']})"
        )
    if CPRXD_REQUIRED_UUID not in data:
        errs.append(
            f"missing Wireless CarPlay EIR UUID `{CPRXD_REQUIRED_UUID.decode('ascii')}`"
        )
    if CPRXD_REQUIRED_STAGE not in data:
        errs.append(f"missing `{CPRXD_REQUIRED_STAGE.decode('ascii')}` stage marker")

    if errs:
        fail(
            f"{source_desc}: lobotomized cprxd rejected (rebuild via "
            f"`cprxd/scripts/build-armhf-repro.sh` with `--features bluez-dbus`): "
            f"{'; '.join(errs)}"
        )
    else:
        ok(
            f"{source_desc}: verified BlueZ-DBus CarPlay cprxd "
            f"(ARMv7 LE ELF, DT_NEEDED {CPRXD_REQUIRED_NEEDED}, EIR UUID + {CPRXD_REQUIRED_STAGE.decode('ascii')})"
        )


def find_zstd_frame_end(data, start):
    """Return exact end offset of one RFC 8878 Zstandard frame starting at `start`."""
    n = len(data)
    if start + 5 > n:
        raise ValueError(f"truncated zstd frame header at offset {start}")
    if data[start : start + 4] != b"\x28\xb5\x2f\xfd":
        raise ValueError(f"invalid zstd magic at offset {start}")
    pos = start + 4
    fhd = data[pos]
    pos += 1
    fcs_flag = (fhd >> 6) & 0x3
    single_seg = (fhd >> 5) & 0x1
    reserved = (fhd >> 3) & 0x1
    checksum_flag = (fhd >> 2) & 0x1
    dict_id_flag = fhd & 0x3
    if reserved != 0:
        raise ValueError(f"zstd frame at offset {start} has non-zero reserved bit")
    if not single_seg:
        pos += 1  # Window_Descriptor
    pos += (0, 1, 2, 4)[dict_id_flag]  # Dictionary_ID
    if fcs_flag == 0:
        pos += 1 if single_seg else 0
    elif fcs_flag == 1:
        pos += 2
    elif fcs_flag == 2:
        pos += 4
    else:
        pos += 8
    if pos > n:
        raise ValueError(f"truncated zstd frame descriptor at offset {start}")

    while True:
        if pos + 3 > n:
            raise ValueError(f"truncated zstd block header at offset {pos}")
        bh = data[pos] | (data[pos + 1] << 8) | (data[pos + 2] << 16)
        pos += 3
        last_block = bh & 0x1
        block_type = (bh >> 1) & 0x3
        block_size = bh >> 3
        if block_type == 3:
            raise ValueError(f"invalid reserved zstd block_type=3 at offset {pos - 3}")
        elif block_type == 1:  # RLE_Block: 1-byte payload in stream
            pos += 1
        else:  # Raw_Block (0) or Compressed_Block (2)
            pos += block_size
        if pos > n:
            raise ValueError(f"truncated zstd block payload at offset {pos}")
        if last_block:
            break

    if checksum_flag:
        pos += 4
        if pos > n:
            raise ValueError(f"truncated zstd content checksum at offset {start}")
    return pos


def find_zstd_cli():
    z = shutil.which("zstd")
    if z:
        return [z, "-dc"]
    u = shutil.which("unzstd")
    if u:
        return [u, "-c"]
    return None


def is_mesa_driver_path(norm):
    base = posixpath.basename(norm)
    return base == "etnaviv_dri.so" or (base.startswith("libgallium-") and base.endswith(".so"))


WL128X_NVS = "lib/firmware/ti-connectivity/wl128x-nvs.bin"
WL128X_FW = "lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin"


def parse_newc_cpio_member(
    data,
    start,
    files_map,
    symlinks_map,
    label,
    extra_targets=None,
    extra_prefixes=None,
    mesa_drivers=None,
):
    """Parse one newc/crc CPIO archive starting at `start` until TRAILER!!!."""
    n = len(data)
    pos = start
    saw_trailer = False
    while pos + 110 <= n:
        magic = data[pos : pos + 6]
        if magic not in (b"070701", b"070702"):
            raise ValueError(f"{label}: expected CPIO newc magic at offset {pos}, got {magic!r}")
        hdr = data[pos : pos + 110]
        try:
            mode = int(hdr[14:22], 16)
            filesize = int(hdr[54:62], 16)
            namesize = int(hdr[94:102], 16)
        except ValueError as exc:
            raise ValueError(f"{label}: malformed CPIO hex header at offset {pos}: {exc}")
        if namesize == 0 or namesize > 4096:
            raise ValueError(f"{label}: invalid CPIO namesize {namesize} at offset {pos}")
        name_start = pos + 110
        name_end = name_start + namesize
        if name_end > n:
            raise ValueError(f"{label}: truncated CPIO filename at offset {pos}")
        raw_name = data[name_start:name_end].rstrip(b"\x00").decode("utf-8", errors="replace")
        data_start = start + (((name_end - start) + 3) & ~3)
        data_end = data_start + filesize
        if data_end > n:
            raise ValueError(f"{label}: truncated CPIO entry `{raw_name}` payload at offset {pos}")
        next_pos = start + (((data_end - start) + 3) & ~3)
        pos = next_pos

        if raw_name == "TRAILER!!!":
            saw_trailer = True
            break

        norm = normalize_archive_path(raw_name)
        if not norm:
            continue
        ftype = mode & 0o170000
        if mesa_drivers is not None and ftype in (0o100000, 0o120000) and is_mesa_driver_path(norm):
            mesa_drivers.add(norm)
        if extra_targets is not None or extra_prefixes is not None:
            wanted = (extra_targets is not None and norm in extra_targets) or (
                extra_prefixes is not None and any(norm.startswith(p) for p in extra_prefixes)
            )
        else:
            wanted = (
                norm in CPRXD_CANONICAL_PATHS
                or norm in (WL128X_NVS, WL128X_FW)
                or norm == CPRXD_HOOK_PATH
                or norm in MESA_PROFILE_PATH_SET
                or posixpath.basename(norm) == "cprxd"
            )
        if ftype == 0o100000:  # regular file
            if wanted:
                cap = MAX_MESA_PROFILE_BYTES if norm in MESA_PROFILE_PATH_SET else MAX_ARCHIVE_MEMBER_BYTES
                if filesize > cap:
                    raise ValueError(f"{label}: archive entry `{norm}` exceeds max size")
                files_map[norm] = data[data_start:data_end]
                symlinks_map.pop(norm, None)
        elif ftype == 0o120000:  # symlink
            if wanted and filesize <= 4096:
                target = data[data_start:data_end].decode("utf-8", errors="replace")
                symlinks_map[norm] = target
                files_map.pop(norm, None)

    if not saw_trailer:
        raise ValueError(f"{label}: CPIO member starting at offset {start} missing TRAILER!!!")
    return pos


LZ4_LEGACY_MAGIC = b"\x02\x21\x4c\x18"
MAX_LZ4_BLOCK_BYTES = 8 * 1024 * 1024


def decompress_lz4_legacy(data, start, label):
    """Pure-Python Linux CONFIG_RD_LZ4 legacy frame decompressor (magic 02 21 4c 18)."""
    n = len(data)
    if start + 4 > n or data[start : start + 4] != LZ4_LEGACY_MAGIC:
        raise ValueError(f"{label}: invalid LZ4 legacy magic at offset {start}")
    pos = start + 4
    out = bytearray()
    blocks = 0
    while pos + 4 <= n:
        chunk_sz = struct.unpack_from("<I", data, pos)[0]
        if chunk_sz == 0:
            pos += 4
            break
        if chunk_sz == 0x184C2102:
            # Next concatenated LZ4 legacy member
            break
        if chunk_sz > MAX_LZ4_BLOCK_BYTES or pos + 4 + chunk_sz > n:
            raise ValueError(
                f"{label}: truncated/oversized LZ4 legacy block ({chunk_sz} B) at offset {pos}"
            )
        pos += 4
        block = data[pos : pos + chunk_sz]
        pos += chunk_sz
        blocks += 1
        bp = 0
        blen = len(block)
        block_out = bytearray()
        while bp < blen:
            tok = block[bp]
            bp += 1
            lit_len = tok >> 4
            if lit_len == 15:
                while True:
                    if bp >= blen:
                        raise ValueError(f"{label}: truncated LZ4 literal length")
                    extra = block[bp]
                    bp += 1
                    lit_len += extra
                    if extra != 255:
                        break
            if bp + lit_len > blen:
                raise ValueError(f"{label}: truncated LZ4 literal payload")
            if len(out) + len(block_out) + lit_len > MAX_DECOMPRESSED_BYTES:
                raise ValueError(f"{label}: LZ4 member exceeds {MAX_DECOMPRESSED_BYTES} B cap")
            block_out.extend(block[bp : bp + lit_len])
            bp += lit_len
            if bp == blen:
                break
            if bp + 2 > blen:
                raise ValueError(f"{label}: truncated LZ4 match offset")
            off = block[bp] | (block[bp + 1] << 8)
            bp += 2
            if off == 0 or off > len(block_out):
                raise ValueError(f"{label}: invalid LZ4 match offset {off}")
            match_len = (tok & 0x0F) + 4
            if (tok & 0x0F) == 15:
                while True:
                    if bp >= blen:
                        raise ValueError(f"{label}: truncated LZ4 match length")
                    extra = block[bp]
                    bp += 1
                    match_len += extra
                    if extra != 255:
                        break
            if len(out) + len(block_out) + match_len > MAX_DECOMPRESSED_BYTES:
                raise ValueError(f"{label}: LZ4 member exceeds {MAX_DECOMPRESSED_BYTES} B cap")
            # Copy byte-by-byte when overlapping (RLE), slice-copy otherwise
            if off >= match_len:
                src_pos = len(block_out) - off
                block_out.extend(block_out[src_pos : src_pos + match_len])
            else:
                for _ in range(match_len):
                    block_out.append(block_out[-off])
        out.extend(block_out)
    if blocks == 0:
        raise ValueError(f"{label}: empty LZ4 legacy stream at offset {start}")
    return bytes(out), pos


def walk_initramfs_stream(
    data,
    files_map,
    symlinks_map,
    label,
    zstd_cmd,
    state,
    depth=0,
    extra_targets=None,
    extra_prefixes=None,
    forbid_xz=False,
    mesa_drivers=None,
):
    if depth > MAX_INITRAMFS_DEPTH:
        raise ValueError(f"{label}: initramfs nesting exceeded depth {MAX_INITRAMFS_DEPTH}")
    n = len(data)
    pos = 0
    while pos < n:
        while pos < n and data[pos] == 0:
            pos += 1
        if pos >= n:
            break
        if data[pos : pos + 6] in (b"070701", b"070702"):
            pos = parse_newc_cpio_member(
                data,
                pos,
                files_map,
                symlinks_map,
                label,
                extra_targets=extra_targets,
                extra_prefixes=extra_prefixes,
                mesa_drivers=mesa_drivers,
            )
        elif data[pos : pos + 2] == b"\x1f\x8b":
            decomp = zlib.decompressobj(16 + zlib.MAX_WBITS)
            try:
                out = decomp.decompress(data[pos:], MAX_DECOMPRESSED_BYTES + 1)
                if len(out) > MAX_DECOMPRESSED_BYTES:
                    raise ValueError(f"{label}: gzip member exceeds {MAX_DECOMPRESSED_BYTES} B cap")
                out += decomp.flush()
            except zlib.error as exc:
                raise ValueError(f"{label}: corrupt gzip member at offset {pos}: {exc}")
            if not decomp.eof:
                raise ValueError(
                    f"{label}: truncated gzip member at offset {pos} (missing EOF/trailer)"
                )
            consumed = (n - pos) - len(decomp.unused_data)
            if consumed <= 0:
                raise ValueError(f"{label}: gzip member at offset {pos} made zero progress")
            pos += consumed
            walk_initramfs_stream(
                out,
                files_map,
                symlinks_map,
                f"{label}[gzip]",
                zstd_cmd,
                state,
                depth + 1,
                extra_targets=extra_targets,
                extra_prefixes=extra_prefixes,
                forbid_xz=forbid_xz,
                mesa_drivers=mesa_drivers,
            )
        elif data[pos : pos + 6] == b"\xfd7zXZ\x00":
            if forbid_xz:
                raise ValueError(
                    f"{label}: xz segment at offset {pos} is unsupported by Stage 1"
                )
            decomp = lzma.LZMADecompressor(format=lzma.FORMAT_XZ)
            try:
                out = decomp.decompress(data[pos:], max_length=MAX_DECOMPRESSED_BYTES + 1)
                if len(out) > MAX_DECOMPRESSED_BYTES:
                    raise ValueError(f"{label}: xz member exceeds {MAX_DECOMPRESSED_BYTES} B cap")
            except lzma.LZMAError as exc:
                raise ValueError(f"{label}: corrupt xz member at offset {pos}: {exc}")
            if not decomp.eof:
                raise ValueError(
                    f"{label}: truncated xz member at offset {pos} (missing EOF/trailer)"
                )
            consumed = (n - pos) - len(decomp.unused_data)
            if consumed <= 0:
                raise ValueError(f"{label}: xz member at offset {pos} made zero progress")
            pos += consumed
            walk_initramfs_stream(
                out,
                files_map,
                symlinks_map,
                f"{label}[xz]",
                zstd_cmd,
                state,
                depth + 1,
                extra_targets=extra_targets,
                extra_prefixes=extra_prefixes,
                forbid_xz=forbid_xz,
                mesa_drivers=mesa_drivers,
            )
        elif data[pos : pos + 4] == LZ4_LEGACY_MAGIC:
            out, pos = decompress_lz4_legacy(data, pos, label)
            walk_initramfs_stream(
                out,
                files_map,
                symlinks_map,
                f"{label}[lz4]",
                zstd_cmd,
                state,
                depth + 1,
                extra_targets=extra_targets,
                extra_prefixes=extra_prefixes,
                forbid_xz=forbid_xz,
                mesa_drivers=mesa_drivers,
            )
        elif data[pos : pos + 4] == b"\x28\xb5\x2f\xfd":
            frame_end = find_zstd_frame_end(data, pos)
            frame = data[pos:frame_end]
            pos = frame_end
            if zstd_cmd is not None:
                proc = subprocess.run(zstd_cmd, input=frame, capture_output=True)
                if proc.returncode != 0:
                    err_txt = proc.stderr.decode("utf-8", errors="replace").strip()
                    raise ValueError(f"{label}: zstd decompression failed: {err_txt}")
                if len(proc.stdout) > MAX_DECOMPRESSED_BYTES:
                    raise ValueError(f"{label}: zstd member exceeds {MAX_DECOMPRESSED_BYTES} B cap")
                walk_initramfs_stream(
                    proc.stdout,
                    files_map,
                    symlinks_map,
                    f"{label}[zstd]",
                    zstd_cmd,
                    state,
                    depth + 1,
                    extra_targets=extra_targets,
                    extra_prefixes=extra_prefixes,
                    forbid_xz=forbid_xz,
                    mesa_drivers=mesa_drivers,
                )
            else:
                state["skipped_zstd_frames"] += 1
        elif pos + 8 <= n and (struct.unpack_from("<I", data, pos)[0] & 0xFFFFFFF0) == 0x184D2A50:
            skip_len = struct.unpack_from("<I", data, pos + 4)[0]
            if pos + 8 + skip_len > n:
                raise ValueError(f"{label}: truncated zstd skippable frame at offset {pos}")
            pos += 8 + skip_len
        else:
            raise ValueError(
                f"{label}: unrecognized initramfs segment header at offset {pos}: {data[pos : pos + 8]!r}"
            )


def resolve_link_target(src_path, raw_target):
    if raw_target.startswith("/"):
        return normalize_archive_path(raw_target)
    return normalize_archive_path(posixpath.join(posixpath.dirname(src_path), raw_target))


def resolve_archive_cprxd_candidates(files_map, symlinks_map, archive_label):
    """Yield (source_desc, bytes) for every cprxd binary found in an archive."""
    resolved = []
    seen_paths = set()
    for cpath in sorted(CPRXD_CANONICAL_PATHS):
        if cpath in files_map:
            resolved.append((f"{archive_label}:/{cpath}", files_map[cpath]))
            seen_paths.add(cpath)
        elif cpath in symlinks_map:
            cur = cpath
            hops = 0
            while cur in symlinks_map and hops < 8:
                cur = resolve_link_target(cur, symlinks_map[cur])
                hops += 1
            if cur in files_map:
                resolved.append((f"{archive_label}:/{cpath} -> /{cur}", files_map[cur]))
                seen_paths.add(cur)
            else:
                fail(f"{archive_label}:/{cpath} is a dangling symlink -> {symlinks_map[cpath]!r}")
    for path, blob in sorted(files_map.items()):
        if path not in seen_paths and is_cprxd_path(path, blob[:4]):
            resolved.append((f"{archive_label}:/{path}", blob))
    return resolved


def validate_cprxd_hook_script(files_map, symlinks_map, archive_label):
    """Fail-closed validation of `/etc/mzd/services.d/cprxd.sh` when present in an archive."""
    if CPRXD_HOOK_PATH in symlinks_map:
        fail(
            f"{archive_label}:/{CPRXD_HOOK_PATH} must be a regular file, not a symlink "
            f"(init launch_mzd_services skips symlinked hooks)"
        )
        return
    if CPRXD_HOOK_PATH not in files_map:
        return
    src = f"{archive_label}:/{CPRXD_HOOK_PATH}"
    try:
        text = files_map[CPRXD_HOOK_PATH].decode("utf-8")
    except UnicodeDecodeError as exc:
        fail(f"{src}: invalid UTF-8 ({exc})")
        return

    active_lines = [
        ln for ln in text.splitlines() if not ln.lstrip().startswith("#")
    ]
    active = "\n".join(active_lines)
    errs = []

    if re.search(
        r'(?:^|[;\s])STATE_DIR\s*=\s*["\']?(?:\$\{?CPRX_ROOT\}?)?/var/lib/mzd/cprxd\b',
        active,
        re.M,
    ):
        errs.append(
            "assigns STATE_DIR to unpersisted /var/lib/mzd/cprxd "
            "(wipes CarPlay HAP pairings on cold reboot)"
        )
    if re.search(r'\bCPRX_(?:HOMEKIT|BT_CACHE)\s*=[^\n]*/var/lib/mzd/cprxd\b', active):
        errs.append("points CPRX_HOMEKIT or CPRX_BT_CACHE into unpersisted /var/lib/mzd/cprxd")
    if re.search(r'\bmkdir\b[^\n]*/var/lib/mzd/cprxd\b', active):
        errs.append("creates unpersisted /var/lib/mzd/cprxd directory")

    direct_vault_hk = re.search(
        r'\bexport\s+CPRX_HOMEKIT\s*=\s*["\']?(?:\$\{?CPRX_ROOT\}?)?/var/lib/greenlight/carplay/homekit\.bin["\']?',
        active,
    )
    state_dir_vault = re.search(
        r'(?:^|[;\s])STATE_DIR\s*=\s*["\']?(?:\$\{?CPRX_ROOT\}?)?/var/lib/greenlight/carplay["\']?(?:$|[;\s])',
        active,
        re.M,
    )
    state_dir_hk = re.search(
        r'\bexport\s+CPRX_HOMEKIT\s*=\s*["\']?\$\{?STATE_DIR\}?/homekit\.bin["\']?',
        active,
    )
    if not (direct_vault_hk or (state_dir_vault and state_dir_hk)):
        errs.append(
            "CPRX_HOMEKIT must point inside vaulted /var/lib/greenlight/carplay "
            "(matching init and mzd-persist)"
        )

    if not re.search(r'\bexport\s+CPRX_NAME\s*=', active):
        errs.append("missing `export CPRX_NAME=...` to sync AirPlay /info & BlueZ alias with mzdd")

    if re.search(r'\belse\s*\n\s*exit\s+0\b', active):
        errs.append("silently exits 0 on missing/symlinked cprxd binary (must fail loudly)")

    if errs:
        fail(f"{src}: invalid cprxd service hook: {'; '.join(errs)}")
    else:
        ok(
            f"{src}: verified vaulted CarPlay state dir (/var/lib/greenlight/carplay), "
            f"CPRX_NAME sync & fail-loudly binary check"
        )


def validate_mesa_shader_cache(files_map, symlinks_map, mesa_drivers, archive_label):
    """Fail-closed Mesa shader-cache contract gate whenever etnaviv_dri.so or libgallium-*.so is present."""
    if not mesa_drivers:
        return
    drv_desc = ", ".join(sorted(mesa_drivers))
    symlink_hits = [p for p in MESA_PROFILE_PATHS if p in symlinks_map]
    if symlink_hits:
        fail(
            f"{archive_label}: Mesa profile {', '.join('/' + p for p in symlink_hits)} must be a "
            f"regular file, not a symlink (drivers: {drv_desc})"
        )
        return
    present = [p for p in MESA_PROFILE_PATHS if p in files_map]
    if not present:
        fail(
            f"{archive_label}: Mesa driver(s) present ({drv_desc}) but "
            f"/usr/share/{{mzd,greenlight}}/mesa-profile.txt is missing — refuses stale/unverified "
            f"Mesa without shader_cache=enabled"
        )
        return
    for prof_path in present:
        src = f"{archive_label}:/{prof_path}"
        try:
            text = files_map[prof_path].decode("utf-8")
        except UnicodeDecodeError as exc:
            fail(f"{src}: invalid UTF-8 in mesa-profile.txt ({exc})")
            continue
        sc_vals = []
        ver_vals = []
        for raw_ln in text.splitlines():
            ln = raw_ln.rstrip("\r")
            if ln.startswith("shader_cache="):
                sc_vals.append(ln[len("shader_cache=") :])
            elif ln.startswith("mesa_ver="):
                ver_vals.append(ln[len("mesa_ver=") :])
        errs = []
        if len(sc_vals) != 1 or sc_vals[0] != "enabled":
            got = sc_vals[0] if len(sc_vals) == 1 else (repr(sc_vals) if sc_vals else "<missing>")
            errs.append(f"shader_cache={got} (must be exactly 'enabled')")
        ver_str = ver_vals[-1] if ver_vals else "unknown"
        for v in ver_vals:
            if v == "22.3" or v.startswith("22.3."):
                errs.append(
                    f"stale mesa_ver={v} (Mesa 22.3.x lacks verified etnaviv disk shader cache; require 24.0.9+)"
                )
        if errs:
            fail(f"{src}: failed Mesa shader-cache gate ({'; '.join(errs)}; drivers: {drv_desc})")
        else:
            ok(f"{src}: verified Mesa {ver_str} shader_cache=enabled (drivers: {drv_desc})")


def inspect_rootfs_tar(tar_path, rel_label):
    files_map = {}
    symlinks_map = {}
    hardlinks_map = {}
    mesa_drivers = set()

    def scan_tar(extra_targets=None):
        with tarfile.open(tar_path, "r:") as tf:
            for member in tf:
                norm = normalize_archive_path(member.name)
                if not norm:
                    continue
                if extra_targets is None and (member.isfile() or member.islnk() or member.issym()):
                    if is_mesa_driver_path(norm):
                        mesa_drivers.add(norm)
                if extra_targets is not None:
                    wanted = norm in extra_targets
                else:
                    wanted = (
                        norm in CPRXD_CANONICAL_PATHS
                        or norm in (WL128X_NVS, WL128X_FW)
                        or norm == CPRXD_HOOK_PATH
                        or norm in MESA_PROFILE_PATH_SET
                        or posixpath.basename(norm) == "cprxd"
                    )
                if not wanted:
                    continue
                if member.isfile():
                    cap = MAX_MESA_PROFILE_BYTES if norm in MESA_PROFILE_PATH_SET else MAX_ARCHIVE_MEMBER_BYTES
                    if member.size > cap:
                        raise tarfile.TarError(f"/{norm} exceeds max archive member size cap")
                    fobj = tf.extractfile(member)
                    if fobj is not None:
                        files_map[norm] = fobj.read()
                        symlinks_map.pop(norm, None)
                elif member.issym():
                    symlinks_map[norm] = member.linkname
                    files_map.pop(norm, None)
                elif member.islnk():
                    hardlinks_map[norm] = normalize_archive_path(member.linkname)

    try:
        scan_tar()
        # Only re-scan if a canonical cprxd path was a symlink/hardlink to another archive path.
        tried = set()
        for _hop in range(4):
            needed = set()
            for sp, raw_tgt in symlinks_map.items():
                if sp == CPRXD_HOOK_PATH or sp in MESA_PROFILE_PATH_SET:
                    continue
                tgt = resolve_link_target(sp, raw_tgt)
                if tgt and tgt not in files_map and tgt not in symlinks_map and tgt not in tried:
                    needed.add(tgt)
            for hp, tgt in hardlinks_map.items():
                if tgt and tgt not in files_map and tgt not in tried:
                    needed.add(tgt)
            if not needed:
                break
            tried.update(needed)
            scan_tar(extra_targets=needed)
    except (tarfile.TarError, OSError) as exc:
        fail(f"{rel_label}: failed to parse tar archive: {exc}")
        return 0

    for hpath, tgt in hardlinks_map.items():
        if tgt in files_map:
            files_map[hpath] = files_map[tgt]
        else:
            fail(f"{rel_label}:/{hpath} hardlink target `/{tgt}` missing in archive")

    verify_radio_nvs(files_map, symlinks_map, rel_label)
    validate_cprxd_hook_script(files_map, symlinks_map, rel_label)
    validate_mesa_shader_cache(files_map, symlinks_map, mesa_drivers, rel_label)
    candidates = resolve_archive_cprxd_candidates(files_map, symlinks_map, rel_label)
    for desc, blob in candidates:
        validate_cprxd_binary(blob, desc)
    return len(candidates)


def inspect_initramfs_file(ir_path, rel_label, zstd_cmd, allow_missing_zstd, *, is_slot):
    try:
        with open(ir_path, "rb") as fh:
            raw = fh.read()
    except OSError as exc:
        fail(f"{rel_label}: unreadable initramfs: {exc}")
        return 0, 0

    files_map = {}
    symlinks_map = {}
    mesa_drivers = set()
    state = {"skipped_zstd_frames": 0}
    try:
        walk_initramfs_stream(
            raw, files_map, symlinks_map, rel_label, zstd_cmd, state, 0, mesa_drivers=mesa_drivers
        )
        tried = set()
        for _hop in range(4):
            needed = set()
            for sp, raw_tgt in symlinks_map.items():
                if sp == CPRXD_HOOK_PATH or sp in MESA_PROFILE_PATH_SET:
                    continue
                tgt = resolve_link_target(sp, raw_tgt)
                if tgt and tgt not in files_map and tgt not in symlinks_map and tgt not in tried:
                    needed.add(tgt)
            if not needed:
                break
            tried.update(needed)
            hop_state = {"skipped_zstd_frames": 0}
            walk_initramfs_stream(
                raw, files_map, symlinks_map, rel_label, zstd_cmd, hop_state, 0, extra_targets=needed
            )
    except ValueError as exc:
        fail(str(exc))
        return 0, state["skipped_zstd_frames"]

    skipped = state["skipped_zstd_frames"]
    if skipped > 0:
        if allow_missing_zstd:
            warn(
                f"{rel_label}: --allow-missing-zstd enabled; skipped {skipped} zstd frame(s) "
                f"without decompression (uncompressed overlays still inspected)"
            )
        else:
            fail(
                f"{rel_label}: zstd decompressor not installed on host; cannot inspect "
                f"{skipped} zstd frame(s) (install zstd or pass --allow-missing-zstd)"
            )

    if not is_slot and not skipped:  # slot firmware was checked during manifest verification
        verify_radio_nvs(files_map, symlinks_map, rel_label)
    validate_cprxd_hook_script(files_map, symlinks_map, rel_label)
    validate_mesa_shader_cache(files_map, symlinks_map, mesa_drivers, rel_label)
    candidates = resolve_archive_cprxd_candidates(files_map, symlinks_map, rel_label)
    for desc, blob in candidates:
        validate_cprxd_binary(blob, desc)
    return len(candidates), skipped


def verify_mzd1_stage1_file(path, label):
    """Exact 1:1 pure-Python verifier matching boot/crates/mzd-boot-layout/src/mzd1.rs."""
    try:
        with open(path, "rb") as fh:
            data = fh.read(MZD1_MAX_BYTES + 1)
    except OSError as exc:
        fail(f"{label}: unreadable MZD1 image: {exc}")
        return
    n = len(data)
    if n < MZD1_MIN_BYTES or n > MZD1_MAX_BYTES:
        fail(f"{label}: MZD1 size {n} B outside [{MZD1_MIN_BYTES}, {MZD1_MAX_BYTES}]")
        return
    if (n % 4) != 0:
        fail(f"{label}: MZD1 length {n} is not 4-byte aligned")
        return
    zmagic, zstart, zend = struct.unpack_from("<III", data, 0x24)
    if zmagic != MZD1_ZIMAGE_MAGIC:
        fail(f"{label}: bad ARM32 zImage magic 0x{zmagic:08x} at 0x24")
        return
    if zstart != 0 or zend != n:
        fail(f"{label}: ARM32 zImage bounds [{zstart}..{zend}) do not match file length {n}")
        return
    hdr = data[MZD1_HDR_OFF : MZD1_HDR_OFF + MZD1_HDR_LEN]
    if hdr[:4] != b"MZD1":
        fail(f"{label}: bad MZD1 magic at 0x40: {hdr[:4]!r}")
        return
    abi_ver, hdr_len, ver_maj, ver_min, ver_pat, _backend, _caps, payload_len, payload_crc = (
        struct.unpack_from("<HHHHHHIII", hdr, 4)
    )
    hdr_crc = struct.unpack_from("<I", hdr, 60)[0]
    if hdr_len != MZD1_HDR_LEN:
        fail(f"{label}: MZD1 bad hdr_len={hdr_len} (expected {MZD1_HDR_LEN})")
        return
    if abi_ver < MZD1_MIN_ABI_VER:
        fail(
            f"{label}: MZD1 abi_ver={abi_ver} < {MZD1_MIN_ABI_VER} "
            f"(Single-Slot MZB1 v2 Stage 1 required)"
        )
        return
    if payload_len != n:
        fail(f"{label}: MZD1 payload_len={payload_len} != image length {n}")
        return
    calc_hdr_crc = zlib.crc32(hdr[:60]) & 0xFFFFFFFF
    if calc_hdr_crc != hdr_crc:
        fail(f"{label}: MZD1 hdr_crc32 mismatch (expected 0x{calc_hdr_crc:08x}, got 0x{hdr_crc:08x})")
        return
    calc_payload_crc = zlib.crc32(data[MZD1_STUB_OFF:]) & 0xFFFFFFFF
    if calc_payload_crc != payload_crc:
        fail(
            f"{label}: MZD1 payload_crc32 mismatch "
            f"(expected 0x{calc_payload_crc:08x}, got 0x{payload_crc:08x})"
        )
        return
    ok(
        f"{label}: valid MZD1 Stage 1 v{ver_maj}.{ver_min}.{ver_pat} "
        f"(abi={abi_ver}, {n} B, header+payload CRC-32 verified)"
    )


def verify_stage2_overlay_file(path, label):
    try:
        with open(path, "rb") as fh:
            raw = fh.read(MAX_STAGE2_OVERLAY_BYTES + 1)
    except OSError as exc:
        fail(f"{label}: unreadable stage2_overlay: {exc}")
        return
    sz = len(raw)
    if sz < 16 or sz > MAX_STAGE2_OVERLAY_BYTES:
        fail(f"{label}: stage2_overlay size {sz} B outside [16, {MAX_STAGE2_OVERLAY_BYTES}]")
        return
    if raw[:2] == b"\x1f\x8b":
        try:
            decomp = zlib.decompressobj(16 + zlib.MAX_WBITS)
            cpio_bytes = decomp.decompress(raw, MAX_DECOMPRESSED_BYTES + 1)
            cpio_bytes += decomp.flush()
            if not decomp.eof:
                raise ValueError("truncated gzip member")
            if len(cpio_bytes) > MAX_DECOMPRESSED_BYTES:
                raise ValueError("decompressed stage2_overlay exceeds cap")
        except (zlib.error, ValueError) as exc:
            fail(f"{label}: stage2_overlay gzip decompression failed: {exc}")
            return
    elif raw[:6] in (b"070701", b"070702"):
        cpio_bytes = raw
    else:
        fail(f"{label}: stage2_overlay must be gzip or SVR4 newc CPIO (bad magic {raw[:6]!r})")
        return

    files_map = {}
    symlinks_map = {}
    try:
        parse_newc_cpio_member(
            cpio_bytes,
            0,
            files_map,
            symlinks_map,
            label,
            extra_targets=frozenset(("mzd-boot", "bin/mzd-carrier")),
        )
    except ValueError as exc:
        fail(str(exc))
        return

    if "mzd-boot" in symlinks_map:
        fail(f"{label}:/mzd-boot must be a regular static ARMv7 musl ELF, not a symlink")
        return
    if "mzd-boot" not in files_map:
        fail(f"{label}: stage2_overlay missing required `/mzd-boot` PID-1 binary")
        return
    if not verify_static_musl_arm_elf_bytes(files_map["mzd-boot"], f"{label}:/mzd-boot"):
        return
    if "bin/mzd-carrier" in symlinks_map:
        fail(f"{label}:/bin/mzd-carrier must be a regular static ARMv7 musl ELF, not a symlink")
        return
    if "bin/mzd-carrier" in files_map:
        if not verify_static_musl_arm_elf_bytes(
            files_map["bin/mzd-carrier"], f"{label}:/bin/mzd-carrier"
        ):
            return
    ok(f"{label}: verified Stage 2 overlay ({sz} B <= 12 MiB, /mzd-boot static musl verified)")


SLOT_INITRAMFS_REQUIRED_FIRMWARE = (
    WL128X_NVS,
    "lib/firmware/ti-connectivity/TIInit_10.6.15.bts",
    "lib/firmware/v4l-coda960-imx6q.bin",
    "lib/firmware/regulatory.db",
)


def verify_slot_initramfs_file(path, label, zstd_cmd, allow_missing_zstd):
    try:
        with open(path, "rb") as fh:
            raw = fh.read(MAX_SLOT_INITRAMFS_BYTES + 1)
    except OSError as exc:
        fail(f"{label}: unreadable slot_initramfs: {exc}")
        return
    sz = len(raw)
    if sz < 16 or sz > MAX_SLOT_INITRAMFS_BYTES:
        fail(f"{label}: slot_initramfs size {sz} B outside [16, {MAX_SLOT_INITRAMFS_BYTES}]")
        return
    valid_magic = (
        raw[:4] == LZ4_LEGACY_MAGIC
        or raw[:4] == b"\x28\xb5\x2f\xfd"
        or raw[:2] == b"\x1f\x8b"
        or raw[:6] in (b"070701", b"070702")
    )
    if not valid_magic:
        fail(
            f"{label}: slot_initramfs bad archive magic {raw[:6]!r} "
            f"(expected lz4-legacy, zstd, gzip, or uncompressed newc CPIO; xz is unsupported by Stage 1)"
        )
        return

    files_map = {}
    symlinks_map = {}
    state = {"skipped_zstd_frames": 0}
    try:
        walk_initramfs_stream(
            raw,
            files_map,
            symlinks_map,
            label,
            zstd_cmd,
            state,
            0,
            extra_targets=frozenset(("init",)),
            extra_prefixes=("lib/firmware/",),
            forbid_xz=True,
        )
    except ValueError as exc:
        fail(str(exc))
        return

    if state["skipped_zstd_frames"] > 0:
        if allow_missing_zstd:
            warn(
                f"{label}: skipped {state['skipped_zstd_frames']} zstd frame(s) because `zstd` "
                f"is unavailable (--allow-missing-zstd); /lib/firmware/ blobs NOT verified"
            )
        else:
            fail(
                f"{label}: zstd decompressor not installed; cannot verify required early-probe "
                f"/lib/firmware/ blobs inside slot_initramfs (install `zstd` or pass --allow-missing-zstd)"
            )
        return

    if "init" in symlinks_map:
        fail(f"{label}:/init must not be a symlink")
        return
    if "init" not in files_map or len(files_map["init"]) == 0:
        fail(f"{label}: missing or empty /init inside slot_initramfs")
        return
    if files_map["init"].startswith(b"\x7fELF"):
        if not verify_static_musl_arm_elf_bytes(files_map["init"], f"{label}:/init"):
            return

    missing_or_bad = firmware_errors(files_map, symlinks_map, SLOT_INITRAMFS_REQUIRED_FIRMWARE)
    if missing_or_bad:
        fail(
            f"{label}: slot_initramfs missing/invalid required early-probe firmware "
            + ", ".join(missing_or_bad)
        )
        return

    ok(
        f"{label}: verified Stage 1 slot_initramfs ({sz} B, valid archive + "
        f"{len(SLOT_INITRAMFS_REQUIRED_FIRMWARE)}/{len(SLOT_INITRAMFS_REQUIRED_FIRMWARE)} "
        f"required early-probe /lib/firmware/ blobs)"
    )


def verify_radio_nvs(files_map, symlinks_map, label):
    # Minimal guests without Wi-Fi are valid. Check layout, not calibration.
    if any(p in files_map or p in symlinks_map for p in (WL128X_NVS, WL128X_FW)):
        for error in firmware_errors(files_map, symlinks_map, (WL128X_NVS,)):
            fail(f"{label}: {error}")


def firmware_errors(files_map, symlinks_map, required):
    missing_or_bad = []
    for req in required:
        cur = req
        hops = 0
        seen = set()
        while cur in symlinks_map and hops < 8:
            if cur in seen:
                missing_or_bad.append(f"/{req} (symlink cycle)")
                cur = None
                break
            seen.add(cur)
            nxt = resolve_link_target(cur, symlinks_map[cur])
            if not nxt or not nxt.startswith("lib/firmware/"):
                missing_or_bad.append(
                    f"/{req} (symlink escapes /lib/firmware/: {symlinks_map[cur]!r})"
                )
                cur = None
                break
            cur = nxt
            hops += 1
        if cur is None:
            continue
        if cur in symlinks_map:
            missing_or_bad.append(f"/{req} (symlink chain > 8 hops)")
        elif cur not in files_map:
            if req in symlinks_map:
                missing_or_bad.append(f"/{req} (dangling symlink -> {symlinks_map[req]!r})")
            else:
                missing_or_bad.append(f"/{req} (missing)")
        elif len(files_map[cur]) == 0:
            missing_or_bad.append(f"/{req} (empty 0-byte firmware blob)")
        elif req == WL128X_NVS and len(files_map[cur]) != 1113:
            missing_or_bad.append(
                f"/{req} resolves to /{cur} ({len(files_map[cur])} bytes, expected 1113)"
            )
    return missing_or_bad


def main():
    usb_dir = sys.argv[1]
    allow_bench = sys.argv[2] == "1"
    allow_missing_zstd = sys.argv[3] == "1"
    zstd_cmd = find_zstd_cli()

    # 0. Root directory must exist, be a real directory, and not a symlink.
    try:
        root_st = os.lstat(usb_dir)
    except OSError as exc:
        fail(f"cannot access <USB_DIR> {usb_dir!r}: {exc}")
        sys.exit(1)
    if stat.S_ISLNK(root_st.st_mode):
        fail(f"<USB_DIR> must not be a symlink: {usb_dir!r}")
        sys.exit(1)
    if not stat.S_ISDIR(root_st.st_mode):
        fail(f"<USB_DIR> is not a directory: {usb_dir!r}")
        sys.exit(1)

    # ------------------------------------------------------------------
    # 1. cmu-boot.toml + [sha256] + root SHA256SUMS
    # ------------------------------------------------------------------
    print("\n[1/6] cmu-boot.toml & SHA256SUMS integrity")
    toml_path, toml_st, toml_err = resolve_no_symlink(usb_dir, "cmu-boot.toml")
    root_kv, sha_kv, safety_kv = {}, {}, {}
    payload_sizes = {}
    dtb_full_path = None

    if toml_err is not None:
        fail(f"cmu-boot.toml: {toml_err}")
    elif toml_st.st_size == 0 or toml_st.st_size > MAX_MANIFEST_BYTES:
        fail(f"cmu-boot.toml invalid size ({toml_st.st_size} bytes)")
    else:
        with open(toml_path, "rb") as fh:
            toml_raw = fh.read()
        try:
            toml_text = toml_raw.decode("utf-8")
            root_kv, sha_kv, safety_kv = parse_cmu_boot_toml(toml_text)
        except (UnicodeDecodeError, ValueError) as exc:
            fail(f"cmu-boot.toml parse failed: {exc}")
        else:
            if safety_kv.get("defer_on_reverse") is False:
                fail("cmu-boot.toml: [safety].defer_on_reverse = false violates FMVSS 111 default")
            ok(
                f"cmu-boot.toml schema=1 valid "
                f"(name={root_kv.get('name', '<unnamed>')!r}, board={root_kv['board']!r})"
            )
            for pkey in (
                "kernel",
                "dtb",
                "kexec_module",
                "initramfs",
                "stage1_bin",
                "stage2_overlay",
                "slot_initramfs",
            ):
                if pkey not in root_kv:
                    continue
                prel = root_kv[pkey]
                pfull, _pst, perr = resolve_no_symlink(usb_dir, prel)
                if perr is not None:
                    fail(f"cmu-boot.toml `{pkey}` ({prel}): {perr}")
                    continue
                psz, actual_sha = sha256_file(pfull)
                if actual_sha != sha_kv[pkey]:
                    fail(
                        f"cmu-boot.toml `{pkey}` ({prel}) SHA-256 mismatch: "
                        f"expected {sha_kv[pkey]}, got {actual_sha}"
                    )
                else:
                    payload_sizes[pkey] = psz
                    if pkey == "dtb":
                        dtb_full_path = pfull
                    ok(f"manifest `{pkey}` ({prel}): {psz} B, SHA-256 verified")
                    if pkey == "stage1_bin":
                        verify_mzd1_stage1_file(pfull, prel)
                    elif pkey == "stage2_overlay":
                        verify_stage2_overlay_file(pfull, prel)
                    elif pkey == "slot_initramfs":
                        verify_slot_initramfs_file(pfull, prel, zstd_cmd, allow_missing_zstd)

    sums_path, _sums_st, sums_err = resolve_no_symlink(usb_dir, "SHA256SUMS")
    root_sums = {}
    reported_rootfs_errors = set()
    if sums_err is not None:
        fail(f"SHA256SUMS: {sums_err}")
    else:
        try:
            root_sums = parse_sha256sums_file(sums_path, "SHA256SUMS")
        except ValueError as exc:
            fail(str(exc))
        else:
            verified_count = 0
            for rel, expected_hex in sorted(root_sums.items()):
                fpath, _fst, ferr = resolve_no_symlink(usb_dir, rel)
                if ferr is not None:
                    fail(f"SHA256SUMS entry `{rel}`: {ferr}")
                    continue
                _sz, actual_hex = sha256_file(fpath)
                if actual_hex != expected_hex:
                    fail(
                        f"SHA256SUMS mismatch for `{rel}`: "
                        f"expected {expected_hex}, got {actual_hex}"
                    )
                else:
                    verified_count += 1
            if verified_count == len(root_sums):
                ok(f"SHA256SUMS: all {verified_count}/{len(root_sums)} entries verified")

            # Cross-check that every declared manifest payload is also covered by SHA256SUMS.
            for pkey in (
                "kernel",
                "dtb",
                "kexec_module",
                "initramfs",
                "stage1_bin",
                "stage2_overlay",
                "slot_initramfs",
            ):
                if pkey in root_kv:
                    prel = root_kv[pkey]
                    if prel not in root_sums:
                        fail(f"SHA256SUMS missing manifest `{pkey}` entry `{prel}`")
                    elif root_sums[prel] != sha_kv.get(pkey):
                        fail(f"SHA256SUMS digest for `{prel}` disagrees with cmu-boot.toml [sha256].{pkey}")

            # If rootfs.tar (or boot/rootfs.tar) exists on the stick, require SHA256SUMS coverage
            # and cross-check optional `[sha256].rootfs_tar` from `cmu-boot.toml`.
            found_rootfs_rels = []
            for rf_rel in ("rootfs.tar", "boot/rootfs.tar"):
                rf_probe = os.path.join(usb_dir, rf_rel)
                if os.path.lexists(rf_probe):
                    found_rootfs_rels.append(rf_rel)
                    _rfp, _rfst, rferr = resolve_no_symlink(usb_dir, rf_rel)
                    if rferr is not None:
                        fail(f"{rf_rel}: {rferr}")
                        reported_rootfs_errors.add(rf_rel)
                    elif rf_rel not in root_sums:
                        fail(f"{rf_rel} is present on stick but missing from root SHA256SUMS")
                    elif "rootfs_tar" in sha_kv and root_sums[rf_rel] != sha_kv["rootfs_tar"]:
                        fail(
                            f"cmu-boot.toml [sha256].rootfs_tar ({sha_kv['rootfs_tar']}) "
                            f"disagrees with {rf_rel} in SHA256SUMS ({root_sums[rf_rel]})"
                        )
            if "rootfs_tar" in sha_kv and not found_rootfs_rels:
                fail(
                    "cmu-boot.toml declares [sha256].rootfs_tar but neither rootfs.tar nor "
                    "boot/rootfs.tar exists on stick"
                )

    # ------------------------------------------------------------------
    # 2. Zero bench/telnet flags in cmu-boot.toml AND raw DTB
    # ------------------------------------------------------------------
    print("\n[2/6] Bench/telnet cmdline flag guard (cmu-boot.toml + raw DTB)")
    toml_cmdline = root_kv.get("cmdline", "")
    toml_bench_hits = find_forbidden_bench_tokens_in_text(toml_cmdline)
    if toml_bench_hits:
        if allow_bench:
            warn(f"--allow-bench: permitting cmu-boot.toml cmdline bench token(s): {toml_bench_hits}")
        else:
            fail(
                f"cmu-boot.toml cmdline contains forbidden bench/telnet token(s): "
                f"{toml_bench_hits} (repack without bench flags or pass --allow-bench)"
            )
    else:
        ok("cmu-boot.toml cmdline: zero bench/telnet tokens")

    if dtb_full_path is not None:
        with open(dtb_full_path, "rb") as fh:
            dtb_bytes = fh.read()
        try:
            dtb_bootargs = parse_fdt_chosen_bootargs(dtb_bytes)
        except ValueError as exc:
            fail(f"DTB ({root_kv['dtb']}): {exc}")
        else:
            dtb_hits = []
            if dtb_bootargs:
                for tok in find_forbidden_bench_tokens_in_text(dtb_bootargs):
                    if tok not in dtb_hits:
                        dtb_hits.append(tok)
            for m in FORBIDDEN_BENCH_RAW_RE.finditer(dtb_bytes):
                tok = m.group(1).decode("ascii", errors="replace")
                if tok not in dtb_hits:
                    dtb_hits.append(tok)
            if dtb_hits:
                if allow_bench:
                    warn(
                        f"--allow-bench: permitting raw DTB ({root_kv['dtb']}) bench token(s): {dtb_hits}"
                    )
                else:
                    fail(
                        f"raw DTB ({root_kv['dtb']}) contains forbidden bench/telnet token(s): "
                        f"{dtb_hits} (rebuild consumer DTB without --bench or pass --allow-bench)"
                    )
            else:
                ok(f"raw DTB ({root_kv['dtb']}): valid FDT, zero bench/telnet tokens in /chosen/bootargs or strings")
    else:
        fail("DTB bench-flag audit skipped because DTB payload is missing or failed verification")

    # ------------------------------------------------------------------
    # 3. mzd-carrier & option-a2-ffx00 stripped static ARMv7 musl ELF check
    # ------------------------------------------------------------------
    print("\n[3/6] Static stripped ARMv7 musl ELF audit (mzd-carrier / option-a2-ffx00)")
    elf_candidates = ("mzd-carrier", "boot/mzd-carrier", "option-a2-ffx00", "boot/option-a2-ffx00")
    checked_static = 0
    for rel in elf_candidates:
        probe = os.path.join(usb_dir, rel)
        if not os.path.lexists(probe):
            continue
        full, _st, err = resolve_no_symlink(usb_dir, rel)
        if err is not None:
            fail(f"{rel}: {err}")
            continue
        verify_static_musl_arm_elf(full, rel)
        checked_static += 1
    if checked_static == 0:
        ok("No mzd-carrier or option-a2-ffx00 binaries present on stick")

    # ------------------------------------------------------------------
    # 4. mzd-bootstrap/ + jci-autoupdate + exact 178-char Kenatia .up trigger
    # ------------------------------------------------------------------
    print("\n[4/6] Stock USB bootstrapper & Kenatia .up trigger audit")
    has_bootstrap_dir = os.path.lexists(os.path.join(usb_dir, "mzd-bootstrap"))
    has_jci_marker = os.path.lexists(os.path.join(usb_dir, "jci-autoupdate"))
    root_up_files = sorted(
        name for name in os.listdir(usb_dir) if name.endswith(".up")
    )
    if has_bootstrap_dir or has_jci_marker or root_up_files:
        _bdir, _bst, berr = resolve_no_symlink(usb_dir, "mzd-bootstrap", expect_dir=True)
        if berr is not None:
            fail(f"mzd-bootstrap: {berr}")
        else:
            # Verify mzd-bootstrap/run.sh
            _rpath, rst, rerr = resolve_no_symlink(usb_dir, "mzd-bootstrap/run.sh")
            if rerr is not None:
                fail(f"mzd-bootstrap/run.sh: {rerr}")
            elif rst.st_size == 0:
                fail("mzd-bootstrap/run.sh is empty (0 bytes)")
            else:
                ok(f"mzd-bootstrap/run.sh present ({rst.st_size} B)")

            # Verify mzd-bootstrap/SHA256SUMS + all required scripts
            bsums_path, _bsst, bserr = resolve_no_symlink(usb_dir, "mzd-bootstrap/SHA256SUMS")
            if bserr is not None:
                fail(f"mzd-bootstrap/SHA256SUMS: {bserr}")
            else:
                try:
                    bsums = parse_sha256sums_file(bsums_path, "mzd-bootstrap/SHA256SUMS")
                except ValueError as exc:
                    fail(str(exc))
                else:
                    for req_script in REQUIRED_BOOTSTRAP_FILES:
                        if req_script not in bsums:
                            fail(f"mzd-bootstrap/SHA256SUMS missing required entry `{req_script}`")
                    unexpected_bs = sorted(set(bsums.keys()) - set(REQUIRED_BOOTSTRAP_FILES))
                    if unexpected_bs:
                        fail(
                            f"mzd-bootstrap/SHA256SUMS contains unexpected entry/entries "
                            f"(Stock run.sh rejects unknown entries): {unexpected_bs}"
                        )
                    b_ok = 0
                    for brel, bhex in sorted(bsums.items()):
                        bfull, _bfst, bferr = resolve_no_symlink(usb_dir, f"mzd-bootstrap/{brel}")
                        if bferr is not None:
                            fail(f"mzd-bootstrap/{brel}: {bferr}")
                            continue
                        _bsz, bactual = sha256_file(bfull)
                        if bactual != bhex:
                            fail(
                                f"mzd-bootstrap/{brel} SHA-256 mismatch: "
                                f"expected {bhex}, got {bactual}"
                            )
                        else:
                            b_ok += 1
                    if (
                        b_ok == len(bsums)
                        and not unexpected_bs
                        and all(r in bsums for r in REQUIRED_BOOTSTRAP_FILES)
                    ):
                        ok(f"mzd-bootstrap/SHA256SUMS: all {b_ok}/{len(bsums)} entries verified")

        # Verify jci-autoupdate (regular non-symlink 0-byte marker)
        _jpath, jst, jerr = resolve_no_symlink(usb_dir, "jci-autoupdate")
        if jerr is not None:
            fail(f"jci-autoupdate: {jerr}")
        elif jst.st_size != 0:
            fail(f"jci-autoupdate must be a 0-byte marker file (got {jst.st_size} B)")
        else:
            ok("jci-autoupdate 0-byte marker verified")

        # Verify exact 178-char Kenatia .up trigger and reject any stray *.up files
        _upath, ust, uerr = resolve_no_symlink(usb_dir, V74_UP_TRIGGER)
        if uerr is not None:
            fail(f"missing exact 178-char Kenatia .up trigger file ({uerr})")
        elif ust.st_size != 0:
            fail(f"Kenatia .up trigger must be 0 bytes (got {ust.st_size} B)")
        else:
            ok(f"exact {len(V74_UP_TRIGGER)}-char Kenatia .up trigger verified (0 B)")

        stray_ups = [u for u in root_up_files if u != V74_UP_TRIGGER]
        if stray_ups:
            fail(f"unexpected stray *.up file(s) at USB root: {stray_ups}")

        # Refuse accidental UNINSTALL_MZD_BOOTSTRAP marker on consumer OS stick
        if os.path.lexists(os.path.join(usb_dir, "UNINSTALL_MZD_BOOTSTRAP")):
            fail("UNINSTALL_MZD_BOOTSTRAP marker found on consumer OS stick")

        # When mzd-bootstrap/ is present on an OS stick, root mzd-carrier is required by mzd-oem-prompt.sh
        if not os.path.lexists(os.path.join(usb_dir, "mzd-carrier")):
            fail("mzd-bootstrap/ is present alongside cmu-boot.toml, but root `mzd-carrier` is missing")
    else:
        ok("No mzd-bootstrap/ directory present on stick (bootstrapper checks N/A)")

    # ------------------------------------------------------------------
    # 5. cprxd BlueZ-DBus footgun killer (rootfs.tar + initramfs CPIO)
    # ------------------------------------------------------------------
    print("\n[5/6] cprxd BlueZ-DBus & CarPlay EIR UUID inspection")
    cprxd_checked = 0
    total_skipped_zstd_frames = 0

    for rf_rel in ("rootfs.tar", "boot/rootfs.tar"):
        if os.path.lexists(os.path.join(usb_dir, rf_rel)):
            rf_path, _rfst, rferr = resolve_no_symlink(usb_dir, rf_rel)
            if rferr is None:
                cprxd_checked += inspect_rootfs_tar(rf_path, rf_rel)
            elif rf_rel not in reported_rootfs_errors:
                fail(f"{rf_rel}: {rferr}")
                reported_rootfs_errors.add(rf_rel)

    # Collect declared initramfs / slot_initramfs plus any guest-initramfs*.cpio* at root or boot/
    ir_rels = []
    if "initramfs" in root_kv:
        ir_rels.append(root_kv["initramfs"])
    if "slot_initramfs" in root_kv and root_kv["slot_initramfs"] not in ir_rels:
        ir_rels.append(root_kv["slot_initramfs"])
    for base_sub in ("", "boot"):
        scan_dir = usb_dir if not base_sub else os.path.join(usb_dir, base_sub)
        if os.path.isdir(scan_dir) and not os.path.islink(scan_dir):
            for name in sorted(os.listdir(scan_dir)):
                if name.startswith("guest-initramfs") and ".cpio" in name:
                    rel = name if not base_sub else f"{base_sub}/{name}"
                    if rel not in ir_rels:
                        ir_rels.append(rel)

    for ir_rel in ir_rels:
        ir_path, _irst, irerr = resolve_no_symlink(usb_dir, ir_rel)
        if irerr is not None:
            fail(f"initramfs `{ir_rel}`: {irerr}")
            continue
        checked_n, skipped_n = inspect_initramfs_file(
            ir_path, ir_rel, zstd_cmd, allow_missing_zstd, is_slot=ir_rel == root_kv.get("slot_initramfs")
        )
        cprxd_checked += checked_n
        total_skipped_zstd_frames += skipped_n

    if cprxd_checked == 0:
        if total_skipped_zstd_frames > 0:
            warn(
                f"No cprxd binary verified, and {total_skipped_zstd_frames} zstd frame(s) "
                f"were not decompressed (install zstd for full cprxd coverage)"
            )
        else:
            ok("No cprxd binary present in rootfs.tar or initramfs archives (non-CarPlay OS; N/A)")

    # ------------------------------------------------------------------
    # 6. Payload size caps & retired legacy initramfs bloat guard
    # ------------------------------------------------------------------
    print("\n[6/6] Payload size caps & Two-Stage /dev/ffx00 contract")
    for base_sub in ("", "boot"):
        scan_dir = usb_dir if not base_sub else os.path.join(usb_dir, base_sub)
        if os.path.isdir(scan_dir) and not os.path.islink(scan_dir):
            for name in sorted(os.listdir(scan_dir)):
                if name.startswith("mzd-boot-") and ".cpio" in name:
                    rel = name if not base_sub else f"{base_sub}/{name}"
                    fail(
                        f"retired legacy mzd-boot initramfs file found on stick: `{rel}` "
                        f"(Two-Stage uses stage1_bin + stage2_overlay)"
                    )

    if "stage1_bin" in payload_sizes and "stage2_overlay" in payload_sizes:
        s1_sz = payload_sizes["stage1_bin"]
        ov_sz = payload_sizes["stage2_overlay"]
        ok(
            f"Two-Stage #37/#38 active: Stage 1 ({s1_sz} B <= {MZD1_MAX_BYTES} B in /dev/ffx00) + "
            f"Stage 2 overlay ({ov_sz} B <= {MAX_STAGE2_OVERLAY_BYTES} B on 16 MiB p3)"
        )
    elif "kernel" in payload_sizes and "dtb" in payload_sizes:
        k_plus_dtb = payload_sizes["kernel"] + payload_sizes["dtb"]
        ir_bytes = payload_sizes.get("initramfs", 0)
        cap_ok = True
        if k_plus_dtb > MAX_LIVE_KERNEL_BYTES:
            fail(
                f"Live-USB zImage+DTB ({k_plus_dtb} B) exceeds Live-USB carrier ceiling "
                f"({MAX_LIVE_KERNEL_BYTES} B = 16 MiB)"
            )
            cap_ok = False
        if ir_bytes > MAX_LIVE_INITRAMFS_BYTES:
            fail(
                f"Live-USB initramfs ({ir_bytes} B) exceeds Live-USB carrier ceiling "
                f"({MAX_LIVE_INITRAMFS_BYTES} B = 64 MiB)"
            )
            cap_ok = False
        if cap_ok:
            ok(
                f"Live-USB payload caps verified (zImage+DTB = {k_plus_dtb} B <= 16 MiB, "
                f"initramfs = {ir_bytes} B <= 64 MiB)"
            )
    else:
        fail("Payload size check skipped because kernel or dtb payload is missing")

    if failures:
        print(
            f"\nRESULT: FAIL ({len(failures)} failure(s), {len(warnings)} warning(s), {len(passes)} check(s) passed)",
            file=sys.stderr,
        )
        sys.exit(1)

    print(
        f"\nCore stick checks passed ({len(passes)} check(s) passed, {len(warnings)} warning(s))."
    )
    sys.exit(0)


if __name__ == "__main__":
    main()
PYEOF

EXT_FAIL=0
if [ -d "${USB_DIR}" ] && [ ! -L "${USB_DIR}" ]; then
  echo ""
  echo "[7/7] Optional CLI cross-checks (mzd-pack / mzd-boot)"

  if [ "${MZD_PACK_EXPLICIT}" -eq 1 ]; then
    if [ ! -x "${MZD_PACK_BIN}" ]; then
      echo "  [FAIL] --mzd-pack binary not executable: ${MZD_PACK_BIN}" >&2
      EXT_FAIL=1
    else
      if PACK_OUT="$("${MZD_PACK_BIN}" verify --dir "${USB_DIR}" 2>&1)"; then
        echo "  [PASS] mzd-pack verify --dir succeeded (${MZD_PACK_BIN})"
      else
        echo "  [FAIL] mzd-pack verify --dir failed (${MZD_PACK_BIN}): ${PACK_OUT}" >&2
        EXT_FAIL=1
      fi
    fi
  elif command -v mzd-pack >/dev/null 2>&1; then
    MZD_PACK_AUTO="$(command -v mzd-pack)"
    if PACK_OUT="$("${MZD_PACK_AUTO}" verify --dir "${USB_DIR}" 2>&1)"; then
      echo "  [PASS] mzd-pack verify --dir succeeded (${MZD_PACK_AUTO})"
    else
      echo "  [FAIL] mzd-pack verify --dir failed (${MZD_PACK_AUTO}): ${PACK_OUT}" >&2
      EXT_FAIL=1
    fi
  else
    echo "  [INFO] mzd-pack not on PATH (pass --mzd-pack <BIN> to enable)"
  fi

  if [ "${MZD_BOOT_EXPLICIT}" -eq 1 ]; then
    if [ ! -x "${MZD_BOOT_BIN}" ]; then
      echo "  [FAIL] --mzd-boot binary not executable: ${MZD_BOOT_BIN}" >&2
      EXT_FAIL=1
    else
      if BOOT_OUT="$("${MZD_BOOT_BIN}" verify-bundle --boot-dir "${USB_DIR}" --json 2>&1)"; then
        echo "  [PASS] mzd-boot verify-bundle --boot-dir --json succeeded (${MZD_BOOT_BIN})"
      else
        echo "  [FAIL] mzd-boot verify-bundle --boot-dir --json failed (${MZD_BOOT_BIN}): ${BOOT_OUT}" >&2
        EXT_FAIL=1
      fi
    fi
  elif command -v mzd-boot >/dev/null 2>&1; then
    MZD_BOOT_AUTO="$(command -v mzd-boot)"
    if BOOT_OUT="$("${MZD_BOOT_AUTO}" verify-bundle --boot-dir "${USB_DIR}" --json 2>&1)"; then
      echo "  [PASS] mzd-boot verify-bundle --boot-dir --json succeeded (${MZD_BOOT_AUTO})"
    else
      echo "  [FAIL] mzd-boot verify-bundle --boot-dir --json failed (${MZD_BOOT_AUTO}): ${BOOT_OUT}" >&2
      EXT_FAIL=1
    fi
  else
    echo "  [INFO] mzd-boot not on PATH (pass --mzd-boot <BIN> to enable)"
  fi
fi

if [ "${PY_RC}" -ne 0 ] || [ "${EXT_FAIL}" -ne 0 ]; then
  echo "OVERALL: FAIL (consumer stick NOT ready)" >&2
  exit 1
fi

echo "OVERALL: PASS (consumer stick 100% verified)"
exit 0
