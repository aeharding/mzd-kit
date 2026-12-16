#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Deterministic offline test suite for scripts/verify-consumer-stick.sh.
#
# Runs on both macOS and Linux with zero external fixtures or network access.
# Synthesizes valid ARMv7 ELFs, FDT v17 DTBs, TARs, multi-member CPIO/gzip/zstd
# initramfs images, and Kenatia bootstrapper trees, then verifies that valid
# consumer sticks PASS and every injected footgun FAILS CLOSED.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
VERIFIER="${SCRIPT_DIR}/verify-consumer-stick.sh"

if [ ! -x "${VERIFIER}" ]; then
  echo "FAIL: ${VERIFIER} missing or not executable" >&2
  exit 1
fi

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mzd-stick-verifier-test.XXXXXX")"
trap 'rm -rf "${TMP_ROOT}"' EXIT

PASS_CNT=0
FAIL_CNT=0

pass() {
  PASS_CNT=$((PASS_CNT + 1))
  echo "  [PASS] $1"
}

fail() {
  FAIL_CNT=$((FAIL_CNT + 1))
  echo "  [FAIL] $1" >&2
}

expect_pass() {
  local label="$1"
  shift
  local out
  if out="$("${VERIFIER}" "$@" 2>&1)"; then
    pass "${label}"
  else
    fail "${label} (expected exit 0, got non-zero)"
    printf '%s\n' "${out}" >&2
  fi
}

expect_fail() {
  local label="$1"
  local pattern="$2"
  shift 2
  local out rc=0
  out="$("${VERIFIER}" "$@" 2>&1)" || rc=$?
  if [ "${rc}" -eq 0 ]; then
    fail "${label} (expected FAIL CLOSED, got exit 0)"
    printf '%s\n' "${out}" >&2
    return
  fi
  if printf '%s\n' "${out}" | grep -Fq -- "${pattern}"; then
    pass "${label}"
  else
    fail "${label} (failed closed rc=${rc}, but missing expected diagnostic: ${pattern})"
    printf '%s\n' "${out}" >&2
  fi
}

REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
echo "=== Generating deterministic synthetic consumer USB test fixtures ==="

python3 - "${TMP_ROOT}" "${REPO_DIR}" << 'PYEOF'
import gzip
import hashlib
import io
import os
import shutil
import struct
import subprocess
import sys
import tarfile

root = sys.argv[1]
repo_dir = sys.argv[2]

V74_UP_TRIGGER = (
    "$(S=${HOME%root}; N=0; for D in sda1 sdb1 sdc1 sdd1; do "
    "P=${S}tmp${S}mnt${S}$D; I=$P${S}mzd-bootstrap${S}run.sh; "
    "[ -f $I ] && { N=$((N+1)); F=$I; }; done; [ $N = 1 ] && sh $F).up"
)

EIR_UUID = b"ec884348-cd41-40a2-9727-575d50bf1fd3"
STAGE_MARKER = b"bluez_profiles_ready"


def sha256_bytes(b):
    return hashlib.sha256(b).hexdigest()


def align4(n):
    return (n + 3) & ~3


def build_fdt(bootargs):
    """Synthesize a valid FDT v17 DTB with /chosen/bootargs."""
    strings = b"bootargs\x00"
    struct_buf = bytearray()
    # FDT_BEGIN_NODE ""
    struct_buf += struct.pack(">I", 1) + b"\x00\x00\x00\x00"
    # FDT_BEGIN_NODE "chosen"
    struct_buf += struct.pack(">I", 1) + b"chosen\x00\x00"
    # FDT_PROP "bootargs"
    if bootargs is not None:
        val = bootargs.encode("utf-8") + b"\x00"
        struct_buf += struct.pack(">III", 3, len(val), 0) + val
        if len(val) % 4:
            struct_buf += b"\x00" * (4 - (len(val) % 4))
    # FDT_END_NODE chosen
    struct_buf += struct.pack(">I", 2)
    # FDT_END_NODE root
    struct_buf += struct.pack(">I", 2)
    # FDT_END
    struct_buf += struct.pack(">I", 9)

    rsvmap = struct.pack(">QQ", 0, 0)  # 16 B terminator
    off_mem_rsvmap = 40
    off_dt_struct = off_mem_rsvmap + len(rsvmap)
    off_dt_strings = off_dt_struct + len(struct_buf)
    totalsize = off_dt_strings + len(strings)
    hdr = struct.pack(
        ">10I",
        0xD00DFEED,
        totalsize,
        off_dt_struct,
        off_dt_strings,
        off_mem_rsvmap,
        17,
        16,
        0,
        len(strings),
        len(struct_buf),
    )
    return hdr + rsvmap + bytes(struct_buf) + strings


def build_arm32_elf(
    *,
    pt_interp=False,
    dt_needed=(),
    extra_sections=(),
    trailing_payload=b"",
    e_machine=40,
):
    """Build a valid minimal 32-bit little-endian ARM ELF with exact headers."""
    # Layout:
    # 0x0000: ELF32 header (52 B)
    # 0x0040: Program headers (32 B each)
    # 0x0200: Optional PT_INTERP string
    # 0x0240: Optional .dynstr (DT_STRTAB)
    # 0x0400: Optional .dynamic (PT_DYNAMIC)
    # 0x0600: Trailing payload (.rodata / strings)
    # 0x1000: Optional section header string table & section headers
    base_vaddr = 0x00010000
    phdrs = []
    img = bytearray(0x1000)

    # Compute dynstr & dynamic if dt_needed is non-empty
    dynstr_off = 0x0240
    dyn_off = 0x0400
    dynstr = bytearray(b"\x00")
    needed_offs = []
    for lib in dt_needed:
        needed_offs.append(len(dynstr))
        dynstr += lib.encode("utf-8") + b"\x00"

    dyn_entries = bytearray()
    if dt_needed:
        for noff in needed_offs:
            dyn_entries += struct.pack("<II", 1, noff)  # DT_NEEDED
        dyn_entries += struct.pack("<II", 5, base_vaddr + dynstr_off)  # DT_STRTAB
        dyn_entries += struct.pack("<II", 10, len(dynstr))  # DT_STRSZ
        dyn_entries += struct.pack("<II", 0, 0)  # DT_NULL
        img[dynstr_off : dynstr_off + len(dynstr)] = dynstr
        img[dyn_off : dyn_off + len(dyn_entries)] = dyn_entries

    if pt_interp:
        interp = b"/lib/ld-linux-armhf.so.3\x00"
        img[0x0200 : 0x0200 + len(interp)] = interp

    payload_off = 0x0600
    if payload_off + len(trailing_payload) > len(img):
        img.extend(b"\x00" * (payload_off + len(trailing_payload) - len(img)))
    img[payload_off : payload_off + len(trailing_payload)] = trailing_payload

    load_size = len(img)
    # PT_LOAD covering [0..load_size]
    phdrs.append(struct.pack("<8I", 1, 0, base_vaddr, base_vaddr, load_size, load_size, 5, 0x1000))
    if pt_interp:
        phdrs.append(
            struct.pack("<8I", 3, 0x0200, base_vaddr + 0x0200, base_vaddr + 0x0200, 25, 25, 4, 1)
        )
    if dt_needed:
        phdrs.append(
            struct.pack(
                "<8I",
                2,
                dyn_off,
                base_vaddr + dyn_off,
                base_vaddr + dyn_off,
                len(dyn_entries),
                len(dyn_entries),
                6,
                4,
            )
        )

    phoff = 0x0040
    for i, ph in enumerate(phdrs):
        img[phoff + i * 32 : phoff + (i + 1) * 32] = ph

    shoff = 0
    shnum = 0
    shstrndx = 0
    if extra_sections:
        # Build .shstrtab + null section + extra sections + .shstrtab section
        shstr = bytearray(b"\x00")
        sec_defs = []
        for sname, stype, scontent in extra_sections:
            name_off = len(shstr)
            shstr += sname.encode("utf-8") + b"\x00"
            data_off = len(img)
            img += scontent
            sec_defs.append((name_off, stype, data_off, len(scontent)))
        shstr_name_off = len(shstr)
        shstr += b".shstrtab\x00"
        shstr_off = len(img)
        img += shstr
        while len(img) % 4:
            img += b"\x00"
        shoff = len(img)
        # SHT_NULL
        img += struct.pack("<10I", 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)
        for name_off, stype, data_off, dlen in sec_defs:
            img += struct.pack("<10I", name_off, stype, 0, 0, data_off, dlen, 0, 0, 1, 0)
        # .shstrtab
        img += struct.pack("<10I", shstr_name_off, 3, 0, 0, shstr_off, len(shstr), 0, 0, 1, 0)
        shnum = 2 + len(sec_defs)
        shstrndx = shnum - 1

    ehdr = struct.pack(
        "<16sHHIIIIIHHHHHH",
        b"\x7fELF\x01\x01\x01" + b"\x00" * 9,
        2,  # ET_EXEC
        e_machine,
        1,
        base_vaddr + 0x0600,
        phoff,
        shoff,
        0x05000400,
        52,
        32,
        len(phdrs),
        40,
        shnum,
        shstrndx,
    )
    img[0:52] = ehdr
    return bytes(img)


def build_newc_cpio(entries):
    """Build a Linux newc (070701) CPIO archive from [(path, mode, bytes), ...]."""
    out = bytearray()
    ino = 1
    for path, mode, data in entries:
        name_b = path.encode("utf-8") + b"\x00"
        hdr = (
            f"070701"
            f"{ino:08x}{mode:08x}{0:08x}{0:08x}{1:08x}{0:08x}"
            f"{len(data):08x}{0:08x}{0:08x}{0:08x}{0:08x}{len(name_b):08x}{0:08x}"
        ).encode("ascii")
        out += hdr + name_b
        while len(out) % 4:
            out += b"\x00"
        out += data
        while len(out) % 4:
            out += b"\x00"
        ino += 1
    tname = b"TRAILER!!!\x00"
    thdr = (
        f"070701"
        f"{0:08x}{0:08x}{0:08x}{0:08x}{1:08x}{0:08x}"
        f"{0:08x}{0:08x}{0:08x}{0:08x}{0:08x}{len(tname):08x}{0:08x}"
    ).encode("ascii")
    out += thdr + tname
    while len(out) % 4:
        out += b"\x00"
    return bytes(out)


def build_tar_bytes(entries, symlinks=None):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:") as tf:
        for path, data in entries:
            ti = tarfile.TarInfo(name=path)
            ti.size = len(data)
            ti.mode = 0o755
            tf.addfile(ti, io.BytesIO(data))
        for path, target in (symlinks or []):
            ti = tarfile.TarInfo(name=path)
            ti.type = tarfile.SYMTYPE
            ti.linkname = target
            ti.mode = 0o777
            tf.addfile(ti)
    return buf.getvalue()


def build_zimage(size=8192):
    b = bytearray(size)
    b[0x24:0x28] = struct.pack("<I", 0x016F2818)
    return bytes(b)


GOOD_STATIC_ELF = build_arm32_elf(trailing_payload=b"mzd-static-ok\x00")
GOOD_CPRXD_ELF = build_arm32_elf(
    pt_interp=True,
    dt_needed=("libdbus-1.so.3", "libc.so.6"),
    trailing_payload=b"\x00" + EIR_UUID + b"\x00" + STAGE_MARKER + b"\x00",
)


def write_stick(
    dst,
    *,
    dtb_bootargs="console=ttymxc1,115200 rootwait",
    toml_cmdline="greenlight.direct_ibc=1",
    cprxd_tar=GOOD_CPRXD_ELF,
    cprxd_ir=GOOD_CPRXD_ELF,
    cprxd_hook_tar=None,
    cprxd_hook_ir=None,
    carrier_elf=GOOD_STATIC_ELF,
    option_a2_elf=GOOD_STATIC_ELF,
    include_bootstrap=True,
    zimage_size=8192,
    ir_use_zstd_concat=False,
    omit_rootfs_tar=False,
    omit_cprxd=False,
    extra_tar_entries=None,
    extra_tar_symlinks=None,
    extra_ir_entries=None,
):
    os.makedirs(os.path.join(dst, "boot"), exist_ok=True)
    zimg = build_zimage(zimage_size)
    dtb = build_fdt(dtb_bootargs)

    # Guest initramfs
    base_cpio = build_newc_cpio([("init", 0o100755, b"#!/bin/sh\nexec /bin/mzdd\n")])
    overlay_entries = []
    if omit_cprxd:
        overlay_entries.append(("usr/bin/demo", 0o100755, b"#!/bin/sh\n"))
    else:
        overlay_entries.append(("usr/bin/cprxd", 0o100755, cprxd_ir))
    if cprxd_hook_ir is not None:
        overlay_entries.append(("etc/mzd/services.d/cprxd.sh", 0o100755, cprxd_hook_ir))
    if extra_ir_entries:
        overlay_entries.extend(extra_ir_entries)
    overlay_cpio = build_newc_cpio(overlay_entries)

    if ir_use_zstd_concat:
        zbin = shutil.which("zstd")
        assert zbin is not None
        zbase = subprocess.run([zbin, "-q", "-c"], input=base_cpio, capture_output=True, check=True).stdout
        pad = (4 - (len(zbase) % 4)) % 4
        guest_ir = zbase + (b"\x00" * pad) + overlay_cpio
        guest_ir_rel = "boot/guest-initramfs.cpio.zst"
    else:
        guest_ir = gzip.compress(base_cpio) + overlay_cpio
        guest_ir_rel = "boot/guest-initramfs.cpio.gz"

    files = {
        "boot/zImage": zimg,
        "boot/imx6q-mazda-cmu.dtb": dtb,
        guest_ir_rel: guest_ir,
    }
    if not omit_rootfs_tar:
        tar_entries = [("etc/os-release", b"NAME=Greenlight\n")]
        if not omit_cprxd:
            tar_entries.append(("usr/bin/cprxd", cprxd_tar))
        if cprxd_hook_tar is not None:
            tar_entries.append(("etc/mzd/services.d/cprxd.sh", cprxd_hook_tar))
        if extra_tar_entries:
            tar_entries.extend(extra_tar_entries)
        files["rootfs.tar"] = build_tar_bytes(tar_entries, symlinks=extra_tar_symlinks)

    if carrier_elf is not None:
        files["mzd-carrier"] = carrier_elf
    if option_a2_elf is not None:
        files["option-a2-ffx00"] = option_a2_elf

    for rel, blob in files.items():
        full = os.path.join(dst, rel)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "wb") as fh:
            fh.write(blob)

    toml_lines = [
        "schema = 1",
        'name = "Greenlight"',
        'version = "0.5.0"',
        'mzd_boot_version = "0.5.0"',
        'board = "mazda-gen1-imx6q"',
        'kernel = "boot/zImage"',
        'dtb = "boot/imx6q-mazda-cmu.dtb"',
        f'initramfs = "{guest_ir_rel}"',
    ]
    if toml_cmdline is not None:
        toml_lines.append(f'cmdline = "{toml_cmdline}"')
    toml_lines += [
        "",
        "[sha256]",
        f'kernel = "{sha256_bytes(zimg)}"',
        f'dtb = "{sha256_bytes(dtb)}"',
        f'initramfs = "{sha256_bytes(guest_ir)}"',
        "",
        "[safety]",
        "max_unsettled_boots = 2",
        "defer_on_reverse = true",
        'escape_hatch = "hold-back"',
        "",
    ]
    toml_bytes = "\n".join(toml_lines).encode("utf-8")
    with open(os.path.join(dst, "cmu-boot.toml"), "wb") as fh:
        fh.write(toml_bytes)

    sum_items = [
        ("cmu-boot.toml", sha256_bytes(toml_bytes)),
        ("boot/zImage", sha256_bytes(zimg)),
        ("boot/imx6q-mazda-cmu.dtb", sha256_bytes(dtb)),
        (guest_ir_rel, sha256_bytes(guest_ir)),
    ]
    if not omit_rootfs_tar:
        sum_items.append(("rootfs.tar", sha256_bytes(files["rootfs.tar"])))
    if carrier_elf is not None:
        sum_items.append(("mzd-carrier", sha256_bytes(carrier_elf)))
    if option_a2_elf is not None:
        sum_items.append(("option-a2-ffx00", sha256_bytes(option_a2_elf)))
    sum_items.sort()
    with open(os.path.join(dst, "SHA256SUMS"), "wb") as fh:
        for rel, hex_d in sum_items:
            fh.write(f"{hex_d}  {rel}\n".encode("utf-8"))

    if include_bootstrap:
        bdir = os.path.join(dst, "mzd-bootstrap")
        os.makedirs(bdir, exist_ok=True)
        with open(os.path.join(bdir, "run.sh"), "wb") as fh:
            fh.write(b"#!/bin/sh\necho bootstrap\n")
        bscripts = {
            "mzd-bootstrap.sh": b"#!/bin/sh\necho cli\n",
            "mzd-bootstrap-hook.sh": b"#!/bin/sh\necho hook\n",
            "mzd-oem-prompt.sh": b"#!/bin/sh\necho prompt\n",
            "mzd-oem-prompt.js": b"// oem prompt js\n",
        }
        bsum_lines = []
        for name, data in sorted(bscripts.items()):
            with open(os.path.join(bdir, name), "wb") as fh:
                fh.write(data)
            bsum_lines.append(f"{sha256_bytes(data)}  {name}\n")
        with open(os.path.join(bdir, "SHA256SUMS"), "wb") as fh:
            fh.write("".join(bsum_lines).encode("utf-8"))
        with open(os.path.join(dst, "jci-autoupdate"), "wb"):
            pass
        with open(os.path.join(dst, V74_UP_TRIGGER), "wb"):
            pass


# 1. Baseline valid consumer stick
write_stick(os.path.join(root, "valid-consumer"))

# 2. Valid non-CarPlay 3rd-party OS stick (no cprxd, no bootstrapper)
write_stick(
    os.path.join(root, "valid-non-carplay"),
    include_bootstrap=False,
    carrier_elf=None,
    option_a2_elf=None,
    omit_cprxd=True,
)

# 3. Bench flag leaked in raw DTB /chosen/bootargs
write_stick(
    os.path.join(root, "bad-dtb-bench"),
    dtb_bootargs="console=ttymxc1,115200 mzd.bench=1 rootwait",
)

# 4. Bench flag leaked in cmu-boot.toml cmdline
write_stick(
    os.path.join(root, "bad-toml-bench"),
    toml_cmdline="greenlight.direct_ibc=1 mzd.bench=1",
)

# 5. Telnet flag leaked in raw DTB
write_stick(
    os.path.join(root, "bad-dtb-telnet"),
    dtb_bootargs="console=ttymxc1,115200 greenlight.telnet=1",
)

# 6. Lobotomized cprxd in rootfs.tar missing EIR UUID
bad_cprxd_no_uuid = build_arm32_elf(
    pt_interp=True,
    dt_needed=("libdbus-1.so.3", "libc.so.6"),
    trailing_payload=b"\x00" + STAGE_MARKER + b"\x00",
)
write_stick(os.path.join(root, "bad-cprxd-no-uuid"), cprxd_tar=bad_cprxd_no_uuid)

# 7. Lobotomized cprxd in rootfs.tar missing bluez_profiles_ready
bad_cprxd_no_stage = build_arm32_elf(
    pt_interp=True,
    dt_needed=("libdbus-1.so.3", "libc.so.6"),
    trailing_payload=b"\x00" + EIR_UUID + b"\x00",
)
write_stick(os.path.join(root, "bad-cprxd-no-stage"), cprxd_tar=bad_cprxd_no_stage)

# 8. Lobotomized cprxd missing DT_NEEDED libdbus-1.so.3 (even with spoofed string in .rodata!)
bad_cprxd_no_dbus = build_arm32_elf(
    pt_interp=True,
    dt_needed=("libc.so.6",),
    trailing_payload=b"\x00libdbus-1.so.3\x00" + EIR_UUID + b"\x00" + STAGE_MARKER + b"\x00",
)
write_stick(os.path.join(root, "bad-cprxd-no-dbus"), cprxd_tar=bad_cprxd_no_dbus)

# 9. Lobotomized cprxd inside guest-initramfs (while rootfs.tar is clean!)
write_stick(os.path.join(root, "bad-cprxd-initramfs"), cprxd_ir=bad_cprxd_no_uuid)

# 10. Unstripped option-a2-ffx00 (.symtab present)
unstripped_symtab = build_arm32_elf(
    extra_sections=[(".symtab", 2, b"\x00" * 16)],
    trailing_payload=b"mzd-a2\x00",
)
write_stick(os.path.join(root, "bad-a2-symtab"), option_a2_elf=unstripped_symtab)

# 11. Unstripped option-a2-ffx00 (.debug_info present)
unstripped_debug = build_arm32_elf(
    extra_sections=[(".debug_info", 1, b"\x00" * 16)],
    trailing_payload=b"mzd-a2\x00",
)
write_stick(os.path.join(root, "bad-a2-debug"), option_a2_elf=unstripped_debug)

# 12. Dynamic mzd-carrier (PT_INTERP present)
dyn_carrier_interp = build_arm32_elf(pt_interp=True, trailing_payload=b"carrier\x00")
write_stick(os.path.join(root, "bad-carrier-interp"), carrier_elf=dyn_carrier_interp)

# 13. Dynamic mzd-carrier (DT_NEEDED present, no PT_INTERP)
dyn_carrier_needed = build_arm32_elf(dt_needed=("libc.so.6",), trailing_payload=b"carrier\x00")
write_stick(os.path.join(root, "bad-carrier-needed"), carrier_elf=dyn_carrier_needed)

# 14. option-a2-ffx00 referencing __atomic_load_8
atomic8_a2 = build_arm32_elf(trailing_payload=b"\x00__atomic_load_8\x00")
write_stick(os.path.join(root, "bad-a2-atomic8"), option_a2_elf=atomic8_a2)

# 15. SHA256SUMS mismatch
bad_sums = os.path.join(root, "bad-sha256sums")
write_stick(bad_sums)
with open(os.path.join(bad_sums, "SHA256SUMS"), "r", encoding="utf-8") as fh:
    txt = fh.read()
lines = txt.splitlines()
tampered = []
for ln in lines:
    if ln.endswith("  rootfs.tar"):
        tampered.append("0" * 64 + "  rootfs.tar")
    else:
        tampered.append(ln)
with open(os.path.join(bad_sums, "SHA256SUMS"), "w", encoding="utf-8") as fh:
    fh.write("\n".join(tampered) + "\n")

# 16. rootfs.tar missing from SHA256SUMS
missing_rf_sum = os.path.join(root, "bad-missing-rootfs-sum")
write_stick(missing_rf_sum)
with open(os.path.join(missing_rf_sum, "SHA256SUMS"), "r", encoding="utf-8") as fh:
    kept = [ln for ln in fh.read().splitlines() if not ln.endswith("  rootfs.tar")]
with open(os.path.join(missing_rf_sum, "SHA256SUMS"), "w", encoding="utf-8") as fh:
    fh.write("\n".join(kept) + "\n")

# 17. Symlinked boot/zImage
bad_sym = os.path.join(root, "bad-symlink")
write_stick(bad_sym)
os.remove(os.path.join(bad_sym, "boot", "zImage"))
os.symlink("/etc/hosts", os.path.join(bad_sym, "boot", "zImage"))

# 18. Missing Kenatia 178-char .up trigger
bad_no_up = os.path.join(root, "bad-missing-up")
write_stick(bad_no_up)
os.remove(os.path.join(bad_no_up, V74_UP_TRIGGER))

# 19. Stray extra *.up file
bad_stray_up = os.path.join(root, "bad-stray-up")
write_stick(bad_stray_up)
with open(os.path.join(bad_stray_up, "extra.up"), "wb"):
    pass

# 20. Tampered mzd-bootstrap/mzd-oem-prompt.sh (SHA256SUMS mismatch)
bad_bs_sha = os.path.join(root, "bad-bootstrap-sha")
write_stick(bad_bs_sha)
with open(os.path.join(bad_bs_sha, "mzd-bootstrap", "mzd-oem-prompt.sh"), "ab") as fh:
    fh.write(b"# tampered\n")

# 21. Accidental UNINSTALL_MZD_BOOTSTRAP marker on consumer stick
bad_uninst_marker = os.path.join(root, "bad-uninstall-marker")
write_stick(bad_uninst_marker)
with open(os.path.join(bad_uninst_marker, "UNINSTALL_MZD_BOOTSTRAP"), "wb"):
    pass

# 22. Retired legacy `mzd_boot_initramfs` manifest key MUST fail closed!
bad_retired_key = os.path.join(root, "bad-retired-mzd-boot-ir-key")
write_stick(bad_retired_key)
with open(os.path.join(bad_retired_key, "cmu-boot.toml"), "r", encoding="utf-8") as fh:
    orig_toml = fh.read()
patched_toml = orig_toml.replace(
    'initramfs = "boot/guest-initramfs.cpio.gz"\n',
    'initramfs = "boot/guest-initramfs.cpio.gz"\nmzd_boot_initramfs = "boot/mzd-boot-initramfs.cpio.gz"\n',
    1,
).encode("utf-8")
with open(os.path.join(bad_retired_key, "cmu-boot.toml"), "wb") as fh:
    fh.write(patched_toml)
sums_p = os.path.join(bad_retired_key, "SHA256SUMS")
with open(sums_p, "r", encoding="utf-8") as fh:
    slines = fh.read().splitlines()
with open(sums_p, "w", encoding="utf-8") as fh:
    for ln in slines:
        if ln.endswith("  cmu-boot.toml"):
            fh.write(f"{sha256_bytes(patched_toml)}  cmu-boot.toml\n")
        else:
            fh.write(ln + "\n")

# 23. Retired stray `boot/mzd-boot-initramfs.cpio.zst` bloat file left on stick MUST fail closed!
bad_stray_mb_ir = os.path.join(root, "bad-stray-mzd-boot-ir-file")
write_stick(bad_stray_mb_ir)
with open(os.path.join(bad_stray_mb_ir, "boot", "mzd-boot-initramfs.cpio.zst"), "wb") as fh:
    fh.write(b"stale-8mb-legacy-initramfs")

# 24. Pure-Python RFC 8878 raw Zstd frame helper (works even on hosts without `zstd` CLI!)
def build_raw_zstd_frame(payload):
    """Build a valid RFC 8878 single-segment Raw_Block Zstd frame (payload <= 128 KiB)."""
    assert len(payload) <= 65535
    # Magic + FHD (FCS_Flag=1 -> 2-byte FCS, Single_Segment=1, no dict, no checksum) = 0x60
    # Wait: FCS_Flag=1 with Single_Segment=1 adds 256 to FCS per RFC 8878 Sec 3.1.1.1.4;
    # use FCS_Flag=2 (4-byte exact FCS) + Single_Segment=1 => FHD = (2 << 6) | (1 << 5) = 0xA0.
    hdr = b"\x28\xb5\x2f\xfd" + bytes([0xA0]) + struct.pack("<I", len(payload))
    bh = (len(payload) << 3) | (0 << 1) | 1  # Raw_Block (0), Last_Block (1)
    bh_bytes = bytes([bh & 0xFF, (bh >> 8) & 0xFF, (bh >> 16) & 0xFF])
    return hdr + bh_bytes + payload


# 24-synth: Stick with raw RFC 8878 zstd initramfs (no rootfs.tar, no cprxd in overlay)
# Tests P1-1 fail-closed without zstd on EVERY platform (macOS and zstd-less Docker)!
def write_synth_zstd_stick(dst, overlay_entries):
    write_stick(dst, include_bootstrap=False, carrier_elf=None, option_a2_elf=None, omit_rootfs_tar=True, omit_cprxd=True)
    inner = build_newc_cpio([("init", 0o100755, b"#!/bin/sh\n")])
    zframe = build_raw_zstd_frame(inner)
    pad = (4 - (len(zframe) % 4)) % 4
    ir_bytes = zframe + (b"\x00" * pad) + build_newc_cpio(overlay_entries) if overlay_entries else zframe
    old_ir = os.path.join(dst, "boot", "guest-initramfs.cpio.gz")
    if os.path.exists(old_ir):
        os.remove(old_ir)
    new_rel = "boot/guest-initramfs.cpio.zst"
    with open(os.path.join(dst, new_rel), "wb") as fh:
        fh.write(ir_bytes)
    new_sha = sha256_bytes(ir_bytes)
    toml_p = os.path.join(dst, "cmu-boot.toml")
    in_sha = False
    fixed_toml = []
    with open(toml_p, "r", encoding="utf-8") as fh:
        for ln in fh.read().splitlines():
            if ln.strip() == "[sha256]":
                in_sha = True
            elif ln.strip().startswith("["):
                in_sha = False
            if not in_sha and ln.startswith("initramfs = "):
                fixed_toml.append(f'initramfs = "{new_rel}"')
            elif in_sha and ln.startswith("initramfs = "):
                fixed_toml.append(f'initramfs = "{new_sha}"')
            else:
                fixed_toml.append(ln)
    new_toml = ("\n".join(fixed_toml) + "\n").encode("utf-8")
    with open(toml_p, "wb") as fh:
        fh.write(new_toml)
    sums_p = os.path.join(dst, "SHA256SUMS")
    with open(sums_p, "r", encoding="utf-8") as fh:
        slines = fh.read().splitlines()
    fixed_sums = []
    for ln in slines:
        if ln.endswith("  boot/guest-initramfs.cpio.gz"):
            fixed_sums.append(f"{new_sha}  {new_rel}")
        elif ln.endswith("  cmu-boot.toml"):
            fixed_sums.append(f"{sha256_bytes(new_toml)}  cmu-boot.toml")
        else:
            fixed_sums.append(ln)
    with open(sums_p, "w", encoding="utf-8") as fh:
        fh.write("\n".join(fixed_sums) + "\n")


write_synth_zstd_stick(os.path.join(root, "synth-zstd-only"), [])
write_synth_zstd_stick(
    os.path.join(root, "synth-zstd-bad-overlay"),
    [("usr/bin/cprxd", 0o100755, bad_cprxd_no_uuid)],
)

# 28. P2-1: Truncated gzip member (valid CPIO payload inside, missing last 4 bytes of gzip trailer)
bad_trunc_gz = os.path.join(root, "bad-trunc-gzip")
write_stick(bad_trunc_gz, omit_rootfs_tar=True, omit_cprxd=True)
trunc_cpio = build_newc_cpio([("init", 0o100755, b"#!/bin/sh\n")])
trunc_gz = gzip.compress(trunc_cpio)[:-4]
with open(os.path.join(bad_trunc_gz, "boot", "guest-initramfs.cpio.gz"), "wb") as fh:
    fh.write(trunc_gz)
tsha = sha256_bytes(trunc_gz)
toml_p = os.path.join(bad_trunc_gz, "cmu-boot.toml")
in_sha = False
fixed_toml = []
with open(toml_p, "r", encoding="utf-8") as fh:
    for ln in fh.read().splitlines():
        if ln.strip() == "[sha256]":
            in_sha = True
        elif ln.strip().startswith("["):
            in_sha = False
        if in_sha and ln.startswith("initramfs = "):
            fixed_toml.append(f'initramfs = "{tsha}"')
        else:
            fixed_toml.append(ln)
new_toml = ("\n".join(fixed_toml) + "\n").encode("utf-8")
with open(toml_p, "wb") as fh:
    fh.write(new_toml)
sums_p = os.path.join(bad_trunc_gz, "SHA256SUMS")
with open(sums_p, "r", encoding="utf-8") as fh:
    slines = fh.read().splitlines()
fixed_sums = []
for ln in slines:
    if ln.endswith("  boot/guest-initramfs.cpio.gz"):
        fixed_sums.append(f"{tsha}  boot/guest-initramfs.cpio.gz")
    elif ln.endswith("  cmu-boot.toml"):
        fixed_sums.append(f"{sha256_bytes(new_toml)}  cmu-boot.toml")
    else:
        fixed_sums.append(ln)
with open(sums_p, "w", encoding="utf-8") as fh:
    fh.write("\n".join(fixed_sums) + "\n")

# 29. P2-2: Symlinked rootfs.tar when SHA256SUMS is missing must still report rootfs.tar symlink
bad_sym_rf_nosums = os.path.join(root, "bad-symlink-rootfs-nosums")
write_stick(bad_sym_rf_nosums)
os.remove(os.path.join(bad_sym_rf_nosums, "SHA256SUMS"))
os.remove(os.path.join(bad_sym_rf_nosums, "rootfs.tar"))
os.symlink("/etc/hosts", os.path.join(bad_sym_rf_nosums, "rootfs.tar"))

# 30. cprxd.sh service hook vault + CPRX_NAME + fail-loudly fixtures
real_cprxd_hook_path = os.path.join(
    repo_dir, "bsp", "mazda-gen1", "layers", "cprxd", "etc", "mzd", "services.d", "cprxd.sh"
)
with open(real_cprxd_hook_path, "rb") as fh:
    real_cprxd_hook_bytes = fh.read()

write_stick(
    os.path.join(root, "valid-with-cprxd-hook"),
    cprxd_hook_tar=real_cprxd_hook_bytes,
    cprxd_hook_ir=real_cprxd_hook_bytes,
)

stale_unpersisted_hook = (
    b"#!/bin/sh\n"
    b"mkdir -p /run/cprxd /var/lib/mzd/cprxd\n"
    b"STATE_DIR=/var/lib/mzd/cprxd\n"
    b"export CPRX_HOMEKIT=\"$STATE_DIR/homekit.bin\"\n"
    b"export CPRX_NAME=\"Mazda Greenlight\"\n"
)
write_stick(
    os.path.join(root, "bad-cprxd-hook-unpersisted-tar"),
    cprxd_hook_tar=stale_unpersisted_hook,
    cprxd_hook_ir=real_cprxd_hook_bytes,
)
write_stick(
    os.path.join(root, "bad-cprxd-hook-unpersisted-ir"),
    cprxd_hook_tar=real_cprxd_hook_bytes,
    cprxd_hook_ir=stale_unpersisted_hook,
)

no_name_hook = (
    b"#!/bin/sh\n"
    b"STATE_DIR=/var/lib/greenlight/carplay\n"
    b"export CPRX_HOMEKIT=\"$STATE_DIR/homekit.bin\"\n"
)
write_stick(
    os.path.join(root, "bad-cprxd-hook-no-name"),
    cprxd_hook_tar=no_name_hook,
    cprxd_hook_ir=real_cprxd_hook_bytes,
)

silent_exit0_hook = (
    b"#!/bin/sh\n"
    b"if [ -x /usr/bin/cprxd ]; then CPRXD_BIN=/usr/bin/cprxd\n"
    b"else\n"
    b"    exit 0\n"
    b"fi\n"
    b"STATE_DIR=/var/lib/greenlight/carplay\n"
    b"export CPRX_HOMEKIT=\"$STATE_DIR/homekit.bin\"\n"
    b"export CPRX_NAME=\"Mazda Greenlight\"\n"
)
write_stick(
    os.path.join(root, "bad-cprxd-hook-silent-exit0"),
    cprxd_hook_tar=silent_exit0_hook,
    cprxd_hook_ir=real_cprxd_hook_bytes,
)

# 31: mzd-pack PR-2 identity fields (`id` + `[sha256].rootfs_tar`) validation & cross-check
def rewrite_toml_and_sums(stick_dir, mutate_fn):
    toml_p = os.path.join(stick_dir, "cmu-boot.toml")
    with open(toml_p, "r", encoding="utf-8") as fh:
        new_toml = mutate_fn(fh.read())
    with open(toml_p, "w", encoding="utf-8") as fh:
        fh.write(new_toml)
    new_toml_sha = sha256_bytes(new_toml.encode("utf-8"))
    sums_p = os.path.join(stick_dir, "SHA256SUMS")
    with open(sums_p, "r", encoding="utf-8") as fh:
        sum_lines = fh.read().splitlines()
    out_lines = []
    for ln in sum_lines:
        if ln.endswith("  cmu-boot.toml"):
            out_lines.append(f"{new_toml_sha}  cmu-boot.toml")
        else:
            out_lines.append(ln)
    with open(sums_p, "w", encoding="utf-8") as fh:
        fh.write("\n".join(out_lines) + "\n")

valid_id_stick = os.path.join(root, "valid-with-id-and-rootfs-sha")
write_stick(valid_id_stick)
with open(os.path.join(valid_id_stick, "rootfs.tar"), "rb") as fh:
    rf_actual_sha = sha256_bytes(fh.read())
rewrite_toml_and_sums(
    valid_id_stick,
    lambda t: t.replace("schema = 1\n", 'schema = 1\nid = "greenlight"\n', 1).replace(
        "[safety]\n",
        f'rootfs_tar = "{rf_actual_sha}"\n\n[safety]\n',
        1,
    ),
)

bad_id_stick = os.path.join(root, "bad-manifest-id")
write_stick(bad_id_stick)
rewrite_toml_and_sums(
    bad_id_stick,
    lambda t: t.replace("schema = 1\n", 'schema = 1\nid = "Bad ID"\n', 1),
)

bad_rf_sha_stick = os.path.join(root, "bad-manifest-rootfs-sha")
write_stick(bad_rf_sha_stick)
rewrite_toml_and_sums(
    bad_rf_sha_stick,
    lambda t: t.replace("schema = 1\n", 'schema = 1\nid = "greenlight"\n', 1).replace(
        "[safety]\n",
        f'rootfs_tar = "{"0" * 64}"\n\n[safety]\n',
        1,
    ),
)

dup_rf_sha_stick = os.path.join(root, "bad-manifest-dup-rootfs-sha")
write_stick(dup_rf_sha_stick)
rewrite_toml_and_sums(
    dup_rf_sha_stick,
    lambda t: t.replace(
        "[safety]\n",
        f'rootfs_tar = "{rf_actual_sha}"\nrootfs_tar_sha256 = "{rf_actual_sha}"\n\n[safety]\n',
        1,
    ),
)

# 24-cli: Optional zstd CLI multi-member concatenated initramfs (when zstd CLI is available)
if shutil.which("zstd") is not None:
    write_stick(os.path.join(root, "valid-zstd-concat"), ir_use_zstd_concat=True)
    write_stick(
        os.path.join(root, "bad-zstd-concat-cprxd"),
        ir_use_zstd_concat=True,
        cprxd_ir=bad_cprxd_no_uuid,
    )
    # Also test cprxd inside the zstd-compressed base frame itself
    zbin = shutil.which("zstd")
    bad_zstd_inner = os.path.join(root, "bad-zstd-inner-cprxd")
    write_stick(bad_zstd_inner, ir_use_zstd_concat=True, omit_rootfs_tar=True)
    inner_cpio = build_newc_cpio([("usr/bin/cprxd", 0o100755, bad_cprxd_no_dbus)])
    zframe = subprocess.run([zbin, "-q", "-c"], input=inner_cpio, capture_output=True, check=True).stdout
    ir_path = os.path.join(bad_zstd_inner, "boot", "guest-initramfs.cpio.zst")
    with open(ir_path, "wb") as fh:
        fh.write(zframe)
    # Update cmu-boot.toml ([sha256] only) & SHA256SUMS so only the inner zstd cprxd check fails
    new_sha = sha256_bytes(zframe)
    toml_p = os.path.join(bad_zstd_inner, "cmu-boot.toml")
    in_sha = False
    fixed_toml = []
    with open(toml_p, "r", encoding="utf-8") as fh:
        for ln in fh.read().splitlines():
            if ln.strip() == "[sha256]":
                in_sha = True
            elif ln.strip().startswith("["):
                in_sha = False
            if in_sha and ln.startswith("initramfs = "):
                fixed_toml.append(f'initramfs = "{new_sha}"')
            else:
                fixed_toml.append(ln)
    new_toml = ("\n".join(fixed_toml) + "\n").encode("utf-8")
    with open(toml_p, "wb") as fh:
        fh.write(new_toml)
    sums_p = os.path.join(bad_zstd_inner, "SHA256SUMS")
    with open(sums_p, "r", encoding="utf-8") as fh:
        slines = fh.read().splitlines()
    fixed_sums = []
    for ln in slines:
        if ln.endswith("  boot/guest-initramfs.cpio.zst"):
            fixed_sums.append(f"{new_sha}  boot/guest-initramfs.cpio.zst")
        elif ln.endswith("  cmu-boot.toml"):
            fixed_sums.append(f"{sha256_bytes(new_toml)}  cmu-boot.toml")
        else:
            fixed_sums.append(ln)
    with open(sums_p, "w", encoding="utf-8") as fh:
        fh.write("\n".join(fixed_sums) + "\n")

# 32: Two-Stage (#37 + #38) stage1_bin (MZD1) + stage2_overlay + slot_initramfs fixtures
import zlib

def build_synthetic_mzd1(ver_maj=2, ver_min=0, ver_pat=0, abi_ver=2, payload=b"STAGE1_TEST_PAYLOAD"):
    total = ((0x200 + max(64, len(payload)) + 3) // 4) * 4
    img = bytearray(total)
    # ARM32 zImage header at 0x24..0x30
    struct.pack_into("<III", img, 0x24, 0x016F2818, 0, total)
    # Early PIC stub + payload at 0x80..
    img[0x200 : 0x200 + len(payload)] = payload
    payload_crc = zlib.crc32(bytes(img[0x80:])) & 0xFFFFFFFF
    hdr = bytearray(64)
    hdr[0:4] = b"MZD1"
    struct.pack_into("<HHHHHHIII", hdr, 4, abi_ver, 64, ver_maj, ver_min, ver_pat, 1, 0x3F, total, payload_crc)
    hdr_crc = zlib.crc32(bytes(hdr[:60])) & 0xFFFFFFFF
    struct.pack_into("<I", hdr, 60, hdr_crc)
    img[0x40:0x80] = hdr
    return bytes(img)

def attach_two_stage_files(stick_dir, stage1_bytes, stage2_ov_bytes, slot_ir_bytes=None,
                           omit_stage2_in_toml=False, omit_sums_entry=False):
    s1_rel = "boot/mzd-stage1.bin"
    ov_rel = "boot/stage2-overlay.cpio.gz"
    si_rel = "boot/slot-initramfs.cpio.gz"
    os.makedirs(os.path.join(stick_dir, "boot"), exist_ok=True)
    with open(os.path.join(stick_dir, s1_rel), "wb") as fh:
        fh.write(stage1_bytes)
    with open(os.path.join(stick_dir, ov_rel), "wb") as fh:
        fh.write(stage2_ov_bytes)
    s1_sha = sha256_bytes(stage1_bytes)
    ov_sha = sha256_bytes(stage2_ov_bytes)
    si_sha = None
    if slot_ir_bytes is not None:
        with open(os.path.join(stick_dir, si_rel), "wb") as fh:
            fh.write(slot_ir_bytes)
        si_sha = sha256_bytes(slot_ir_bytes)

    extra_root = f'stage1_bin = "{s1_rel}"\n'
    extra_sha = f'stage1_bin = "{s1_sha}"\n'
    if not omit_stage2_in_toml:
        extra_root += f'stage2_overlay = "{ov_rel}"\n'
        extra_sha += f'stage2_overlay = "{ov_sha}"\n'
    if si_sha is not None:
        extra_root += f'slot_initramfs = "{si_rel}"\n'
        extra_sha += f'slot_initramfs = "{si_sha}"\n'

    toml_p = os.path.join(stick_dir, "cmu-boot.toml")
    with open(toml_p, "r", encoding="utf-8") as fh:
        txt = fh.read()
    txt = txt.replace("\n[sha256]\n", f"\n{extra_root}\n[sha256]\n", 1)
    txt = txt.replace("\n[safety]\n", f"\n{extra_sha}\n[safety]\n", 1)
    new_toml = txt.encode("utf-8")
    with open(toml_p, "wb") as fh:
        fh.write(new_toml)

    sums_p = os.path.join(stick_dir, "SHA256SUMS")
    with open(sums_p, "r", encoding="utf-8") as fh:
        lines = [ln for ln in fh.read().splitlines() if not ln.endswith("  cmu-boot.toml")]
    lines.append(f"{sha256_bytes(new_toml)}  cmu-boot.toml")
    if not omit_sums_entry:
        lines.append(f"{s1_sha}  {s1_rel}")
    if not omit_stage2_in_toml:
        lines.append(f"{ov_sha}  {ov_rel}")
    if si_sha is not None:
        lines.append(f"{si_sha}  {si_rel}")
    with open(sums_p, "w", encoding="utf-8") as fh:
        fh.write("\n".join(sorted(lines)) + "\n")

good_s1 = build_synthetic_mzd1(2, 0, 0, abi_ver=2)
bad_s1_abi1 = build_synthetic_mzd1(1, 0, 0, abi_ver=1)
bad_s1_crc = bytearray(good_s1)
bad_s1_crc[0x210] ^= 0xFF
bad_s1_crc = bytes(bad_s1_crc)

good_s2_static_elf = build_arm32_elf(trailing_payload=b"mzd-boot\x00")
bad_s2_glibc_elf = build_arm32_elf(pt_interp=True, dt_needed=("libc.so.6",), trailing_payload=b"mzd-boot\x00")
good_s2_ov = gzip.compress(
    build_newc_cpio([
        ("mzd-boot", 0o100755, good_s2_static_elf),
        ("bin/mzd-carrier", 0o100755, good_s2_static_elf),
    ]),
    mtime=0,
)
bad_s2_ov_glibc = gzip.compress(
    build_newc_cpio([
        ("mzd-boot", 0o100755, bad_s2_glibc_elf),
    ]),
    mtime=0,
)
bad_s2_ov_no_bin = gzip.compress(
    build_newc_cpio([
        ("etc/readme", 0o100644, b"no mzd-boot here\n"),
    ]),
    mtime=0,
)
good_slot_ir_entries = [
    ("init", 0o100755, b"#!/bin/sh\nexit 0\n"),
    ("etc/mzd/slot-marker", 0o100644, b"ok\n"),
    ("lib/firmware/ti-connectivity/wl1271-nvs.bin", 0o100644, b"NVS_BLOB"),
    ("lib/firmware/ti-connectivity/wl128x-nvs.bin", 0o120777, b"wl1271-nvs.bin"),
    ("lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin", 0o100644, b"WL128X_FW"),
    ("lib/firmware/ti-connectivity/TI128x_INIT.bts", 0o100644, b"BTS_BLOB"),
    ("lib/firmware/ti-connectivity/TIInit_10.6.15.bts", 0o120777, b"TI128x_INIT.bts"),
    ("lib/firmware/vpu_fw_imx6q.bin", 0o100644, b"VPU_FW_BLOB"),
    ("lib/firmware/v4l-coda960-imx6q.bin", 0o120777, b"vpu_fw_imx6q.bin"),
    ("lib/firmware/regulatory.db", 0o100644, b"REGDB_BLOB"),
]
good_slot_ir = gzip.compress(build_newc_cpio(good_slot_ir_entries), mtime=0)

def slot_ir_without(drop_path):
    return gzip.compress(
        build_newc_cpio([e for e in good_slot_ir_entries if e[0] != drop_path]),
        mtime=0,
    )

bad_slot_ir_dangling_nvs = gzip.compress(
    build_newc_cpio([
        e for e in good_slot_ir_entries
        if e[0] != "lib/firmware/ti-connectivity/wl1271-nvs.bin"
    ]),
    mtime=0,
)

valid_ts_stick = os.path.join(root, "valid-two-stage")
write_stick(valid_ts_stick)
attach_two_stage_files(valid_ts_stick, good_s1, good_s2_ov, good_slot_ir)

bad_ts_crc = os.path.join(root, "bad-two-stage-mzd1-crc")
write_stick(bad_ts_crc)
attach_two_stage_files(bad_ts_crc, bad_s1_crc, good_s2_ov)

bad_ts_abi1 = os.path.join(root, "bad-two-stage-mzd1-abi1")
write_stick(bad_ts_abi1)
attach_two_stage_files(bad_ts_abi1, bad_s1_abi1, good_s2_ov)

bad_ts_unpaired = os.path.join(root, "bad-two-stage-unpaired")
write_stick(bad_ts_unpaired)
attach_two_stage_files(bad_ts_unpaired, good_s1, good_s2_ov, omit_stage2_in_toml=True)

bad_ts_glibc = os.path.join(root, "bad-two-stage-glibc-mzd-boot")
write_stick(bad_ts_glibc)
attach_two_stage_files(bad_ts_glibc, good_s1, bad_s2_ov_glibc)

bad_ts_missing_bin = os.path.join(root, "bad-two-stage-missing-mzd-boot")
write_stick(bad_ts_missing_bin)
attach_two_stage_files(bad_ts_missing_bin, good_s1, bad_s2_ov_no_bin)

bad_ts_nosums = os.path.join(root, "bad-two-stage-missing-sums")
write_stick(bad_ts_nosums)
attach_two_stage_files(bad_ts_nosums, good_s1, good_s2_ov, omit_sums_entry=True)

bad_ts_xz_slot = os.path.join(root, "bad-two-stage-xz-slot-ir")
write_stick(bad_ts_xz_slot)
attach_two_stage_files(
    bad_ts_xz_slot,
    good_s1,
    good_s2_ov,
    slot_ir_bytes=b"\xfd7zXZ\x00" + b"\x00" * 32,
)

def encode_lz4_legacy_literal_block(payload):
    """Minimal spec-valid Linux LZ4 legacy frame (`02 21 4c 18`) with pure literal block(s)."""
    out = bytearray(b"\x02\x21\x4c\x18")
    off = 0
    while off < len(payload):
        chunk = payload[off : off + 65536]
        off += len(chunk)
        blk = bytearray()
        n = len(chunk)
        if n < 15:
            blk.append(n << 4)
        else:
            blk.append(15 << 4)
            rem = n - 15
            while rem >= 255:
                blk.append(255)
                rem -= 255
            blk.append(rem)
        blk.extend(chunk)
        out.extend(struct.pack("<I", len(blk)))
        out.extend(blk)
    return bytes(out)

good_slot_ir_lz4_entries = [
    ("init", 0o100755, good_s2_static_elf),
    ("lib/firmware/imx/sdma/sdma-imx6q.bin", 0o100644, b"SDMA_BLOB"),
    ("lib/firmware/ti-connectivity/wl1271-nvs.bin", 0o100644, b"NVS_BLOB"),
    ("lib/firmware/ti-connectivity/wl128x-nvs.bin", 0o120777, b"wl1271-nvs.bin"),
    ("lib/firmware/ti-connectivity/TI128x_INIT.bts", 0o100644, b"BTS_BLOB"),
    ("lib/firmware/ti-connectivity/TIInit_10.6.15.bts", 0o120777, b"TI128x_INIT.bts"),
    ("lib/firmware/vpu_fw_imx6q.bin", 0o100644, b"VPU_FW_BLOB"),
    ("lib/firmware/v4l-coda960-imx6q.bin", 0o120777, b"vpu_fw_imx6q.bin"),
    ("lib/firmware/regulatory.db", 0o100644, b"REGDB_BLOB"),
]
good_slot_ir_lz4 = encode_lz4_legacy_literal_block(build_newc_cpio(good_slot_ir_lz4_entries))
bad_slot_ir_lz4_glibc_init = encode_lz4_legacy_literal_block(
    build_newc_cpio([
        ("init", 0o100755, bad_s2_glibc_elf) if e[0] == "init" else e
        for e in good_slot_ir_lz4_entries
    ])
)
bad_slot_ir_lz4_no_bts = encode_lz4_legacy_literal_block(
    build_newc_cpio([
        e for e in good_slot_ir_lz4_entries
        if e[0] != "lib/firmware/ti-connectivity/TIInit_10.6.15.bts"
    ])
)
bad_slot_ir_lz4_empty_init = encode_lz4_legacy_literal_block(
    build_newc_cpio([
        ("init", 0o100755, b"") if e[0] == "init" else e
        for e in good_slot_ir_lz4_entries
    ])
)
bad_slot_ir_lz4_missing_init = encode_lz4_legacy_literal_block(
    build_newc_cpio([
        e for e in good_slot_ir_lz4_entries
        if e[0] != "init"
    ])
)

for slug, ir_bytes in [
    ("valid-two-stage-lz4-static-init", good_slot_ir_lz4),
    ("bad-two-stage-lz4-glibc-init", bad_slot_ir_lz4_glibc_init),
    ("bad-two-stage-lz4-no-bts", bad_slot_ir_lz4_no_bts),
    ("bad-two-stage-lz4-empty-init", bad_slot_ir_lz4_empty_init),
    ("bad-two-stage-lz4-missing-init", bad_slot_ir_lz4_missing_init),
]:
    d = os.path.join(root, slug)
    write_stick(d)
    attach_two_stage_files(d, good_s1, good_s2_ov, slot_ir_bytes=ir_bytes)

for slug, ir_bytes in [
    ("bad-two-stage-slot-no-wl-nvs", slot_ir_without("lib/firmware/ti-connectivity/wl128x-nvs.bin")),
    ("bad-two-stage-slot-no-bts", slot_ir_without("lib/firmware/ti-connectivity/TIInit_10.6.15.bts")),
    ("bad-two-stage-slot-no-vpu", slot_ir_without("lib/firmware/v4l-coda960-imx6q.bin")),
    ("bad-two-stage-slot-no-regdb", slot_ir_without("lib/firmware/regulatory.db")),
    ("bad-two-stage-slot-dangling-nvs", bad_slot_ir_dangling_nvs),
]:
    d = os.path.join(root, slug)
    write_stick(d)
    attach_two_stage_files(d, good_s1, good_s2_ov, slot_ir_bytes=ir_bytes)

# 33: Fail-loud Mesa shader-cache contract fixtures (etnaviv_dri.so / libgallium-*.so)
good_mesa24_prof = (
    b"profile=bookworm\n"
    b"mesa_ver=24.0.9\n"
    b"layout=dri-megadriver\n"
    b"opengl=false\n"
    b"xmlconfig=disabled\n"
    b"shader_cache=enabled\n"
)
good_mesa25_prof = (
    b"profile=trixie\n"
    b"mesa_ver=25.0.0\n"
    b"layout=direct-gallium\n"
    b"shader_cache=enabled\n"
)
bad_mesa_disabled_prof = (
    b"profile=bookworm\n"
    b"mesa_ver=24.0.9\n"
    b"shader_cache=disabled\n"
)
bad_mesa22_prof = (
    b"profile=bookworm\n"
    b"mesa_ver=22.3.6\n"
    b"shader_cache=enabled\n"
)
ETNA_SO = "usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so"
GALLIUM_SO = "usr/lib/arm-linux-gnueabihf/libgallium-25.0.0.so"

write_stick(
    os.path.join(root, "valid-mesa24-shader-cache"),
    extra_tar_entries=[
        (ETNA_SO, b"FAKE_ETNAVIV_SO"),
        ("usr/share/mzd/mesa-profile.txt", good_mesa24_prof),
    ],
    extra_ir_entries=[
        (ETNA_SO, 0o100755, b"FAKE_ETNAVIV_SO"),
        ("usr/share/mzd/mesa-profile.txt", 0o100644, good_mesa24_prof),
    ],
)
write_stick(
    os.path.join(root, "valid-mesa25-gallium-shader-cache"),
    extra_tar_entries=[
        (GALLIUM_SO, b"FAKE_GALLIUM_SO"),
        ("usr/share/greenlight/mesa-profile.txt", good_mesa25_prof),
    ],
    extra_ir_entries=[
        (GALLIUM_SO, 0o100755, b"FAKE_GALLIUM_SO"),
        ("usr/share/greenlight/mesa-profile.txt", 0o100644, good_mesa25_prof),
    ],
)
write_stick(
    os.path.join(root, "bad-mesa-missing-profile-tar"),
    extra_tar_entries=[(ETNA_SO, b"FAKE_ETNAVIV_SO")],
)
write_stick(
    os.path.join(root, "bad-mesa-missing-profile-ir"),
    extra_ir_entries=[(ETNA_SO, 0o100755, b"FAKE_ETNAVIV_SO")],
)
write_stick(
    os.path.join(root, "bad-mesa-disabled-cache"),
    extra_tar_entries=[
        (ETNA_SO, b"FAKE_ETNAVIV_SO"),
        ("usr/share/mzd/mesa-profile.txt", bad_mesa_disabled_prof),
    ],
)
write_stick(
    os.path.join(root, "bad-mesa-stale-22-3-6"),
    extra_tar_entries=[
        (ETNA_SO, b"FAKE_ETNAVIV_SO"),
        ("usr/share/mzd/mesa-profile.txt", bad_mesa22_prof),
    ],
)
write_stick(
    os.path.join(root, "bad-mesa-symlink-profile"),
    extra_tar_entries=[
        (ETNA_SO, b"FAKE_ETNAVIV_SO"),
        ("etc/fake-mesa.txt", good_mesa24_prof),
    ],
    extra_tar_symlinks=[
        ("usr/share/mzd/mesa-profile.txt", "../../etc/fake-mesa.txt"),
    ],
)

# 34: Optional OS-sourced boot/install-tips.txt listed in root SHA256SUMS
valid_tips = os.path.join(root, "valid-install-tips")
shutil.copytree(os.path.join(root, "valid-consumer"), valid_tips)
tips_bytes = (
    b"Dual-boot anytime: hold Back at boot, or switch in Settings.\n"
    b"Restore to stock removes everything like it was never there.\n"
)
with open(os.path.join(valid_tips, "boot", "install-tips.txt"), "wb") as fh:
    fh.write(tips_bytes)
with open(os.path.join(valid_tips, "SHA256SUMS"), "ab") as fh:
    fh.write(f"{sha256_bytes(tips_bytes)}  boot/install-tips.txt\n".encode("ascii"))

bad_tips = os.path.join(root, "bad-tampered-install-tips")
shutil.copytree(valid_tips, bad_tips)
with open(os.path.join(bad_tips, "boot", "install-tips.txt"), "wb") as fh:
    fh.write(b"Tampered tip content.\n")
PYEOF

echo "=== Running consumer stick verifier test cases ==="

# Read-only guarantee check on valid stick
BEFORE_SNAP="$(python3 - "${TMP_ROOT}/valid-consumer" << 'PYEOF'
import hashlib, os, sys
root = sys.argv[1]
h = hashlib.sha256()
for dp, dns, fns in os.walk(root):
    dns.sort(); fns.sort()
    for fn in fns:
        p = os.path.join(dp, fn)
        rel = os.path.relpath(p, root)
        h.update(rel.encode() + b"\0")
        with open(p, "rb") as f:
            h.update(f.read())
print(h.hexdigest())
PYEOF
)"

expect_pass "1. Valid complete consumer Path A stick passes" "${TMP_ROOT}/valid-consumer"

AFTER_SNAP="$(python3 - "${TMP_ROOT}/valid-consumer" << 'PYEOF'
import hashlib, os, sys
root = sys.argv[1]
h = hashlib.sha256()
for dp, dns, fns in os.walk(root):
    dns.sort(); fns.sort()
    for fn in fns:
        p = os.path.join(dp, fn)
        rel = os.path.relpath(p, root)
        h.update(rel.encode() + b"\0")
        with open(p, "rb") as f:
            h.update(f.read())
print(h.hexdigest())
PYEOF
)"
if [ "${BEFORE_SNAP}" = "${AFTER_SNAP}" ]; then
  pass "1b. Verifier is strictly read-only (0 bytes modified in <USB_DIR>)"
else
  fail "1b. Verifier modified <USB_DIR>!"
fi

expect_pass "2. Valid non-CarPlay 3rd-party OS stick passes (no cprxd, no bootstrapper)" "${TMP_ROOT}/valid-non-carplay"

expect_fail "3a. Leaked mzd.bench=1 in raw DTB /chosen/bootargs FAILS CLOSED" \
  "raw DTB" "${TMP_ROOT}/bad-dtb-bench"
expect_pass "3b. Leaked mzd.bench=1 in raw DTB PASSES with explicit --allow-bench" \
  --allow-bench "${TMP_ROOT}/bad-dtb-bench"

expect_fail "4a. Leaked mzd.bench=1 in cmu-boot.toml cmdline FAILS CLOSED" \
  "cmu-boot.toml cmdline contains forbidden bench/telnet" "${TMP_ROOT}/bad-toml-bench"
expect_pass "4b. Leaked mzd.bench=1 in cmu-boot.toml cmdline PASSES with explicit --allow-bench" \
  --allow-bench "${TMP_ROOT}/bad-toml-bench"

expect_fail "5. Leaked greenlight.telnet=1 in raw DTB FAILS CLOSED" \
  "greenlight.telnet=1" "${TMP_ROOT}/bad-dtb-telnet"

expect_fail "6. Lobotomized cprxd in rootfs.tar missing EIR UUID FAILS CLOSED" \
  "ec884348-cd41-40a2-9727-575d50bf1fd3" "${TMP_ROOT}/bad-cprxd-no-uuid"
expect_fail "7. Lobotomized cprxd in rootfs.tar missing bluez_profiles_ready FAILS CLOSED" \
  "bluez_profiles_ready" "${TMP_ROOT}/bad-cprxd-no-stage"
expect_fail "8. Lobotomized cprxd missing DT_NEEDED libdbus-1.so.3 (even spoofed in .rodata) FAILS CLOSED" \
  "missing DT_NEEDED \`libdbus-1.so.3\`" "${TMP_ROOT}/bad-cprxd-no-dbus"
expect_fail "9. Lobotomized cprxd in guest-initramfs FAILS CLOSED even when rootfs.tar is clean" \
  "boot/guest-initramfs.cpio.gz:/usr/bin/cprxd" "${TMP_ROOT}/bad-cprxd-initramfs"

expect_fail "10. Unstripped option-a2-ffx00 (.symtab) FAILS CLOSED" \
  "unstripped (.symtab present)" "${TMP_ROOT}/bad-a2-symtab"
expect_fail "11. Unstripped option-a2-ffx00 (.debug_info) FAILS CLOSED" \
  ".debug_info" "${TMP_ROOT}/bad-a2-debug"
expect_fail "12. Dynamic mzd-carrier (PT_INTERP) FAILS CLOSED" \
  "PT_INTERP count=1" "${TMP_ROOT}/bad-carrier-interp"
expect_fail "13. Dynamic mzd-carrier (DT_NEEDED) FAILS CLOSED" \
  "DT_NEEDED=['libc.so.6']" "${TMP_ROOT}/bad-carrier-needed"
expect_fail "14. option-a2-ffx00 with __atomic_load_8 FAILS CLOSED" \
  "__atomic_load_8" "${TMP_ROOT}/bad-a2-atomic8"

expect_fail "15. Corrupted SHA256SUMS digest FAILS CLOSED" \
  "SHA256SUMS mismatch for \`rootfs.tar\`" "${TMP_ROOT}/bad-sha256sums"
expect_fail "16. rootfs.tar missing from SHA256SUMS FAILS CLOSED" \
  "rootfs.tar is present on stick but missing from root SHA256SUMS" "${TMP_ROOT}/bad-missing-rootfs-sum"
expect_fail "17. Symlinked payload (boot/zImage) FAILS CLOSED" \
  "symlink forbidden: boot/zImage" "${TMP_ROOT}/bad-symlink"

expect_fail "18. Missing exact 178-char Kenatia .up trigger FAILS CLOSED" \
  "missing exact 178-char Kenatia .up trigger" "${TMP_ROOT}/bad-missing-up"
expect_fail "19. Stray extra *.up file at USB root FAILS CLOSED" \
  "unexpected stray *.up" "${TMP_ROOT}/bad-stray-up"
expect_fail "20. Tampered mzd-bootstrap/mzd-oem-prompt.sh FAILS CLOSED" \
  "mzd-bootstrap/mzd-oem-prompt.sh SHA-256 mismatch" "${TMP_ROOT}/bad-bootstrap-sha"
expect_fail "21. Accidental UNINSTALL_MZD_BOOTSTRAP marker FAILS CLOSED" \
  "UNINSTALL_MZD_BOOTSTRAP" "${TMP_ROOT}/bad-uninstall-marker"

expect_fail "22. Retired legacy mzd_boot_initramfs manifest key FAILS CLOSED" \
  "unknown top-level key \`mzd_boot_initramfs\`" "${TMP_ROOT}/bad-retired-mzd-boot-ir-key"
expect_fail "23. Retired stray boot/mzd-boot-initramfs.cpio.zst bloat file FAILS CLOSED" \
  "retired legacy mzd-boot initramfs file found on stick" "${TMP_ROOT}/bad-stray-mzd-boot-ir-file"

if command -v zstd >/dev/null 2>&1; then
  expect_pass "24a. Valid multi-member zstd+overlay guest-initramfs.cpio.zst PASSES" \
    "${TMP_ROOT}/valid-zstd-concat"
  expect_fail "24b. Lobotomized cprxd in overlay appended after zstd frame FAILS CLOSED" \
    "boot/guest-initramfs.cpio.zst:/usr/bin/cprxd" "${TMP_ROOT}/bad-zstd-concat-cprxd"
  expect_fail "24c. Lobotomized cprxd inside zstd-compressed base frame FAILS CLOSED" \
    "missing DT_NEEDED \`libdbus-1.so.3\`" "${TMP_ROOT}/bad-zstd-inner-cprxd"
  expect_pass "24c2. Backwards-compatible --require-zstd alias PASSES on valid zstd stick" \
    --require-zstd "${TMP_ROOT}/valid-zstd-concat"
else
  echo "  [INFO] zstd CLI not installed in container; skipping zstd-decompression tests (24a-24c2)"
fi

# 24d-24f (P1-1): Verify missing-zstd behavior on EVERY platform (by hiding brew zstd when absent
# from /usr/bin:/bin, or directly in containers without zstd!)
if [ ! -x /usr/bin/zstd ] && [ ! -x /bin/zstd ] && [ ! -x /usr/bin/unzstd ] && [ ! -x /bin/unzstd ]; then
  ZSTD_FAIL_TARGET="${TMP_ROOT}/synth-zstd-only"
  if [ -d "${TMP_ROOT}/bad-zstd-inner-cprxd" ]; then
    ZSTD_FAIL_TARGET="${TMP_ROOT}/bad-zstd-inner-cprxd"
  fi
  OUT_DEFZ=""
  RC_DEFZ=0
  OUT_DEFZ="$(PATH=/usr/bin:/bin "${VERIFIER}" "${ZSTD_FAIL_TARGET}" 2>&1)" || RC_DEFZ=$?
  if [ "${RC_DEFZ}" -ne 0 ] \
     && printf '%s\n' "${OUT_DEFZ}" | grep -Fq -- "zstd decompressor not installed" \
     && ! printf '%s\n' "${OUT_DEFZ}" | grep -Fq -- "[PASS] No cprxd binary present"; then
    pass "24d. P1-1: Default invocation FAILS CLOSED on .cpio.zst when zstd is missing (never false-passes)"
  else
    fail "24d. P1-1: Default invocation failed to fail closed cleanly without zstd (rc=${RC_DEFZ})"
    printf '%s\n' "${OUT_DEFZ}" >&2
  fi

  OUT_ALLOW_BAD=""
  RC_ALLOW_BAD=0
  OUT_ALLOW_BAD="$(PATH=/usr/bin:/bin "${VERIFIER}" --allow-missing-zstd "${TMP_ROOT}/synth-zstd-bad-overlay" 2>&1)" || RC_ALLOW_BAD=$?
  if [ "${RC_ALLOW_BAD}" -ne 0 ] \
     && printf '%s\n' "${OUT_ALLOW_BAD}" | grep -Fq -- "boot/guest-initramfs.cpio.zst:/usr/bin/cprxd"; then
    pass "24e. P1-1: --allow-missing-zstd STILL walks RFC 8878 frame boundary and catches lobotomized appended overlay cprxd"
  else
    fail "24e. P1-1: --allow-missing-zstd failed to catch lobotomized appended overlay cprxd (rc=${RC_ALLOW_BAD})"
    printf '%s\n' "${OUT_ALLOW_BAD}" >&2
  fi

  OUT_ALLOW_OK=""
  RC_ALLOW_OK=0
  OUT_ALLOW_OK="$(PATH=/usr/bin:/bin "${VERIFIER}" --allow-missing-zstd "${TMP_ROOT}/synth-zstd-only" 2>&1)" || RC_ALLOW_OK=$?
  if [ "${RC_ALLOW_OK}" -eq 0 ] \
     && printf '%s\n' "${OUT_ALLOW_OK}" | grep -Fq -- "[WARN] No cprxd binary verified" \
     && ! printf '%s\n' "${OUT_ALLOW_OK}" | grep -Fq -- "[PASS] No cprxd binary present"; then
    pass "24f. P1-1: --allow-missing-zstd emits [WARN] (never [PASS] No cprxd binary present) when zstd frames were skipped"
  else
    fail "24f. P1-1: --allow-missing-zstd did not warn cleanly (rc=${RC_ALLOW_OK})"
    printf '%s\n' "${OUT_ALLOW_OK}" >&2
  fi
fi

# 28 (P2-1): Truncated gzip member fails closed even when inner CPIO reached TRAILER!!!
expect_fail "28. P2-1: Truncated gzip initramfs member (missing EOF/trailer) FAILS CLOSED" \
  "truncated gzip member" "${TMP_ROOT}/bad-trunc-gzip"

# 29 (P2-2): Symlinked rootfs.tar still reported visibly when root SHA256SUMS is missing
expect_fail "29. P2-2: Symlinked rootfs.tar reported visibly even when SHA256SUMS is missing" \
  "rootfs.tar: symlink forbidden: rootfs.tar" "${TMP_ROOT}/bad-symlink-rootfs-nosums"

# 30: cprxd.sh service hook vaulted CarPlay dir + CPRX_NAME + fail-loudly checks
expect_pass "30a. Real repo cprxd.sh hook inside rootfs.tar & guest-initramfs PASSES" \
  "${TMP_ROOT}/valid-with-cprxd-hook"
expect_fail "30b. Stale cprxd.sh with unpersisted /var/lib/mzd/cprxd in rootfs.tar FAILS CLOSED" \
  "unpersisted /var/lib/mzd/cprxd" "${TMP_ROOT}/bad-cprxd-hook-unpersisted-tar"
expect_fail "30c. Stale cprxd.sh with unpersisted /var/lib/mzd/cprxd in guest-initramfs FAILS CLOSED" \
  "boot/guest-initramfs.cpio.gz:/etc/mzd/services.d/cprxd.sh" "${TMP_ROOT}/bad-cprxd-hook-unpersisted-ir"
expect_fail "30d. cprxd.sh missing CPRX_NAME export FAILS CLOSED" \
  "missing \`export CPRX_NAME=...\`" "${TMP_ROOT}/bad-cprxd-hook-no-name"
expect_fail "30e. cprxd.sh silently exiting 0 on missing binary FAILS CLOSED" \
  "silently exits 0" "${TMP_ROOT}/bad-cprxd-hook-silent-exit0"

# 31: mzd-pack PR-2 `id` + `[sha256].rootfs_tar` acceptance & fail-closed checks
expect_pass "31a. cmu-boot.toml with valid id + matching [sha256].rootfs_tar PASSES" \
  "${TMP_ROOT}/valid-with-id-and-rootfs-sha"
expect_fail "31b. cmu-boot.toml with invalid id slug FAILS CLOSED" \
  "invalid id" "${TMP_ROOT}/bad-manifest-id"
expect_fail "31c. cmu-boot.toml [sha256].rootfs_tar disagreeing with SHA256SUMS FAILS CLOSED" \
  "disagrees with rootfs.tar" "${TMP_ROOT}/bad-manifest-rootfs-sha"
expect_fail "31d. cmu-boot.toml duplicate rootfs_tar + rootfs_tar_sha256 FAILS CLOSED" \
  "duplicate [sha256] rootfs_tar" "${TMP_ROOT}/bad-manifest-dup-rootfs-sha"

# 27. Live integration with real boot/usb-bootstrapper/build-usb-bootstrapper.sh
BS_BUILDER="${REPO_DIR}/boot/usb-bootstrapper/build-usb-bootstrapper.sh"
if [ -x "${BS_BUILDER}" ]; then
  REAL_BS_STICK="${TMP_ROOT}/real-bootstrapper-stick"
  cp -R "${TMP_ROOT}/valid-non-carplay" "${REAL_BS_STICK}"
  cp -f "${TMP_ROOT}/valid-consumer/mzd-carrier" "${REAL_BS_STICK}/mzd-carrier"
  "${BS_BUILDER}" --out-dir "${REAL_BS_STICK}" >/dev/null
  expect_pass "27. Real build-usb-bootstrapper.sh output integrated on consumer stick PASSES" "${REAL_BS_STICK}"
fi

# 25. Explicit --mzd-pack / --mzd-boot cross-check flags
MOCK_OK="${TMP_ROOT}/mock-ok.sh"
MOCK_FAIL="${TMP_ROOT}/mock-fail.sh"
cat > "${MOCK_OK}" << 'EOF'
#!/usr/bin/env bash
exit 0
EOF
cat > "${MOCK_FAIL}" << 'EOF'
#!/usr/bin/env bash
echo "simulated verifier error" >&2
exit 1
EOF
chmod +x "${MOCK_OK}" "${MOCK_FAIL}"

expect_pass "25a. Explicit --mzd-pack & --mzd-boot passing hooks PASS" \
  --mzd-pack "${MOCK_OK}" --mzd-boot "${MOCK_OK}" "${TMP_ROOT}/valid-consumer"
expect_fail "25b. Explicit --mzd-pack failing hook FAILS CLOSED" \
  "mzd-pack verify --dir failed" \
  --mzd-pack "${MOCK_FAIL}" "${TMP_ROOT}/valid-consumer"
expect_fail "25c. Explicit --mzd-boot failing hook FAILS CLOSED" \
  "mzd-boot verify-bundle --boot-dir --json failed" \
  --mzd-boot "${MOCK_FAIL}" "${TMP_ROOT}/valid-consumer"
expect_fail "25d. Non-executable --mzd-pack path FAILS CLOSED" \
  "--mzd-pack binary not executable" \
  --mzd-pack "${TMP_ROOT}/does-not-exist" "${TMP_ROOT}/valid-consumer"

# 32: Two-Stage (#37 + #38) Stage 1 MZD1 + Stage 2 overlay + slot_initramfs verification
expect_pass "32a. Valid Two-Stage consumer stick (MZD1 + gzip stage2-overlay + slot_initramfs) PASSES" \
  "${TMP_ROOT}/valid-two-stage"
expect_fail "32b. Tampered MZD1 payload CRC-32 in stage1_bin FAILS CLOSED" \
  "MZD1 payload_crc32 mismatch" "${TMP_ROOT}/bad-two-stage-mzd1-crc"
expect_fail "32c. Unpaired stage1_bin without stage2_overlay FAILS CLOSED" \
  "must declare \`stage1_bin\` and \`stage2_overlay\` together" "${TMP_ROOT}/bad-two-stage-unpaired"
expect_fail "32d. Dynamically-linked /mzd-boot inside stage2_overlay FAILS CLOSED" \
  "failed stripped static ARMv7 musl ELF check" "${TMP_ROOT}/bad-two-stage-glibc-mzd-boot"
expect_fail "32e. stage2_overlay missing /mzd-boot PID-1 binary FAILS CLOSED" \
  "missing required \`/mzd-boot\` PID-1 binary" "${TMP_ROOT}/bad-two-stage-missing-mzd-boot"
expect_fail "32f. stage1_bin missing from root SHA256SUMS FAILS CLOSED" \
  "SHA256SUMS missing manifest \`stage1_bin\` entry" "${TMP_ROOT}/bad-two-stage-missing-sums"
expect_fail "32g. P1-3: xz-compressed slot_initramfs FAILS CLOSED" \
  "xz is unsupported by Stage 1" "${TMP_ROOT}/bad-two-stage-xz-slot-ir"
expect_fail "32h. slot_initramfs missing wl128x-nvs.bin FAILS CLOSED" \
  "/lib/firmware/ti-connectivity/wl128x-nvs.bin (missing)" "${TMP_ROOT}/bad-two-stage-slot-no-wl-nvs"
expect_fail "32i. slot_initramfs missing TIInit_10.6.15.bts FAILS CLOSED" \
  "/lib/firmware/ti-connectivity/TIInit_10.6.15.bts (missing)" "${TMP_ROOT}/bad-two-stage-slot-no-bts"
expect_fail "32j. slot_initramfs missing v4l-coda960-imx6q.bin FAILS CLOSED" \
  "/lib/firmware/v4l-coda960-imx6q.bin (missing)" "${TMP_ROOT}/bad-two-stage-slot-no-vpu"
expect_fail "32k. slot_initramfs missing regulatory.db FAILS CLOSED" \
  "/lib/firmware/regulatory.db (missing)" "${TMP_ROOT}/bad-two-stage-slot-no-regdb"
expect_fail "32l. slot_initramfs dangling wl128x-nvs.bin symlink FAILS CLOSED" \
  "/lib/firmware/ti-connectivity/wl128x-nvs.bin (dangling symlink" "${TMP_ROOT}/bad-two-stage-slot-dangling-nvs"
expect_fail "32m. Legacy abi_ver=1 Stage 1 MZD1 FAILS CLOSED (MZB1 v2 abi_ver>=2 required)" \
  "MZD1 abi_ver=1 < 2" "${TMP_ROOT}/bad-two-stage-mzd1-abi1"
expect_pass "32n. LZ4-legacy slot_initramfs with static ARMv7 ELF /init (no busybox/wl128x-fw) PASSES" \
  "${TMP_ROOT}/valid-two-stage-lz4-static-init"
expect_fail "32o. LZ4-legacy slot_initramfs with dynamically-linked /init FAILS CLOSED" \
  "failed stripped static ARMv7 musl ELF check" "${TMP_ROOT}/bad-two-stage-lz4-glibc-init"
expect_fail "32p. LZ4-legacy slot_initramfs missing TIInit_10.6.15.bts FAILS CLOSED" \
  "/lib/firmware/ti-connectivity/TIInit_10.6.15.bts (missing)" "${TMP_ROOT}/bad-two-stage-lz4-no-bts"
expect_fail "32q. LZ4-legacy slot_initramfs with empty 0-byte /init FAILS CLOSED" \
  "missing or empty /init inside slot_initramfs" "${TMP_ROOT}/bad-two-stage-lz4-empty-init"
expect_fail "32r. LZ4-legacy slot_initramfs missing /init FAILS CLOSED" \
  "missing or empty /init inside slot_initramfs" "${TMP_ROOT}/bad-two-stage-lz4-missing-init"

# 33: Fail-loud Mesa shader-cache contract checks (etnaviv_dri.so / libgallium-*.so)
expect_pass "33a. Mesa 24.0.9 etnaviv_dri.so + usr/share/mzd/mesa-profile.txt (shader_cache=enabled) PASSES" \
  "${TMP_ROOT}/valid-mesa24-shader-cache"
expect_pass "33b. Mesa 25.0.0 libgallium-*.so + usr/share/greenlight/mesa-profile.txt (shader_cache=enabled) PASSES" \
  "${TMP_ROOT}/valid-mesa25-gallium-shader-cache"
expect_fail "33c. etnaviv_dri.so in rootfs.tar missing mesa-profile.txt FAILS CLOSED" \
  "mesa-profile.txt is missing" "${TMP_ROOT}/bad-mesa-missing-profile-tar"
expect_fail "33d. etnaviv_dri.so in guest-initramfs missing mesa-profile.txt FAILS CLOSED" \
  "boot/guest-initramfs.cpio.gz: Mesa driver(s) present" "${TMP_ROOT}/bad-mesa-missing-profile-ir"
expect_fail "33e. etnaviv_dri.so with shader_cache=disabled FAILS CLOSED" \
  "shader_cache=disabled (must be exactly 'enabled')" "${TMP_ROOT}/bad-mesa-disabled-cache"
expect_fail "33f. Stale Mesa 22.3.6 (even with shader_cache=enabled) FAILS CLOSED" \
  "stale mesa_ver=22.3.6" "${TMP_ROOT}/bad-mesa-stale-22-3-6"
expect_fail "33g. Symlinked mesa-profile.txt FAILS CLOSED" \
  "must be a regular file, not a symlink" "${TMP_ROOT}/bad-mesa-symlink-profile"

# 34: Optional OS-sourced boot/install-tips.txt in SHA256SUMS
expect_pass "34a. Valid stick with optional boot/install-tips.txt in SHA256SUMS PASSES" \
  "${TMP_ROOT}/valid-install-tips"
expect_fail "34b. Tampered boot/install-tips.txt FAILS CLOSED via SHA256SUMS" \
  "SHA256SUMS mismatch for \`boot/install-tips.txt\`" "${TMP_ROOT}/bad-tampered-install-tips"

# 26. Symlinked <USB_DIR> itself must fail closed
ln -s "${TMP_ROOT}/valid-consumer" "${TMP_ROOT}/symlink-root"
expect_fail "26. Symlinked <USB_DIR> FAILS CLOSED" \
  "<USB_DIR> must not be a symlink" "${TMP_ROOT}/symlink-root"

echo ""
echo "=== Summary: ${PASS_CNT} passed, ${FAIL_CNT} failed ==="
if [ "${FAIL_CNT}" -ne 0 ]; then
  exit 1
fi
exit 0
