#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Pack and verify the 512-byte ARM32 zImage + MZD1 + early stub preamble with u-boot.bin."""

import argparse
import hashlib
import os
import struct
import sys
import zlib
from pathlib import Path

PREAMBLE_LEN = 0x200
ZIMAGE_MAGIC_OFF = 0x24
ZIMAGE_MAGIC = 0x016F2818
ZIMAGE_START_OFF = 0x28
ZIMAGE_END_OFF = 0x2C
MZD1_OFF = 0x40
MZD1_LEN = 64
STUB_OFF = 0x80

# Stage 1 capability bitmap (must match MZD_STAGE1_CAPS in cmu_gen1.c):
#   bit0: DDR52 8-bit 3.3V eMMC
#   bit1: ext4 RO slot loader
#   bit2: ECSPI2 VIP Back-key probe
#   bit3: MZB1 v2 dual-sector atomic single-slot + 3-strike Stage 2 recovery
#   bit4: PMCCNTR + 3MHz GPT1 telemetry
#   bit5: 512 KiB chunked DDR52 eMMC read + ATAGS Stock/Stage2 handoff
MZD1_CAPS_DEFAULT = 0x0000003F
MZD1_BACKEND_UBOOT = 0x0001


def parse_semver(s: str) -> tuple[int, int, int]:
    parts = s.strip().split(".")
    if len(parts) != 3:
        raise ValueError(f"invalid semver {s!r}; expected MAJOR.MINOR.PATCH")
    nums = tuple(int(p) for p in parts)
    if any(n < 0 or n > 0xFFFF for n in nums):
        raise ValueError(f"semver component out of u16 range: {s!r}")
    return nums  # type: ignore[return-value]


def verify_image(image: bytes, max_bytes: int | None = None) -> dict:
    if len(image) < PREAMBLE_LEN + 64:
        raise SystemExit(f"ERROR: image too small ({len(image)} bytes)")
    if len(image) % 4 != 0:
        raise SystemExit(f"ERROR: image length {len(image)} is not 4-byte aligned")
    if max_bytes is not None and len(image) > max_bytes:
        raise SystemExit(f"ERROR: image size {len(image)} exceeds ceiling {max_bytes}")

    zmagic, zstart, zend = struct.unpack_from("<III", image, ZIMAGE_MAGIC_OFF)
    if zmagic != ZIMAGE_MAGIC:
        raise SystemExit(f"ERROR: bad ARM32 zImage magic 0x{zmagic:08x} at 0x24")
    if zstart != 0 or zend != len(image):
        raise SystemExit(
            f"ERROR: zImage _start={zstart}, _end={zend} mismatch total len {len(image)}"
        )

    hdr_bytes = image[MZD1_OFF : MZD1_OFF + MZD1_LEN]
    (
        magic,
        abi_ver,
        hdr_len,
        ver_maj,
        ver_min,
        ver_pat,
        backend_flags,
        caps_bitmap,
        payload_len,
        payload_crc,
        build_sha,
        epoch_s,
        reserved,
        hdr_crc,
    ) = struct.unpack("<4sHHHHHHIII16sQ8sI", hdr_bytes)

    if magic != b"MZD1":
        raise SystemExit(f"ERROR: bad MZD1 magic {magic!r} at 0x40")
    if hdr_len != MZD1_LEN:
        raise SystemExit(f"ERROR: bad MZD1 hdr_len={hdr_len}")
    if payload_len != len(image):
        raise SystemExit(f"ERROR: MZD1 payload_len={payload_len} != {len(image)}")

    calc_hdr_crc = zlib.crc32(hdr_bytes[:60]) & 0xFFFFFFFF
    if calc_hdr_crc != hdr_crc:
        raise SystemExit(
            f"ERROR: MZD1 hdr_crc32 mismatch: expected 0x{calc_hdr_crc:08x}, got 0x{hdr_crc:08x}"
        )

    calc_payload_crc = zlib.crc32(image[STUB_OFF:]) & 0xFFFFFFFF
    if calc_payload_crc != payload_crc:
        raise SystemExit(
            f"ERROR: MZD1 payload_crc32 mismatch: expected 0x{calc_payload_crc:08x}, got 0x{payload_crc:08x}"
        )

    return {
        "total_bytes": len(image),
        "abi_ver": abi_ver,
        "semver": f"{ver_maj}.{ver_min}.{ver_pat}",
        "backend_flags": backend_flags,
        "caps_bitmap": caps_bitmap,
        "payload_crc32": payload_crc,
        "hdr_crc32": hdr_crc,
        "build_sha_hex": build_sha.hex(),
        "epoch_s": epoch_s,
        "sha256": hashlib.sha256(image).hexdigest(),
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--verify", metavar="BIN", help="Verify an existing packed mzd-stage1.bin")
    ap.add_argument("--semver", default="2.0.0", help="Stage 1 semver (default: 2.0.0)")
    ap.add_argument("--abi", type=int, default=2, help="Stage 1 ABI version (default: 2)")
    ap.add_argument(
        "--caps",
        type=lambda x: int(x, 0),
        default=MZD1_CAPS_DEFAULT,
        help="Stage 1 caps bitmap (default: 0x3f)",
    )
    ap.add_argument("--max-bytes", type=int, default=98304, help="Max size ceiling in bytes")
    ap.add_argument("stub", nargs="?", help="Assembled 512-byte stage1_stub.bin")
    ap.add_argument("uboot", nargs="?", help="Built u-boot.bin (nodtb + dtb)")
    ap.add_argument("out", nargs="?", help="Output mzd-stage1.bin path")
    args = ap.parse_args()

    if args.verify:
        info = verify_image(Path(args.verify).read_bytes(), max_bytes=args.max_bytes)
        print(
            f"MZD1_VERIFY_OK: bytes={info['total_bytes']} semver={info['semver']} "
            f"abi={info['abi_ver']} caps=0x{info['caps_bitmap']:x} "
            f"hdr_crc=0x{info['hdr_crc32']:08x} pay_crc=0x{info['payload_crc32']:08x} "
            f"sha256={info['sha256']}"
        )
        return 0

    if not (args.stub and args.uboot and args.out):
        ap.error("pack mode requires <stub> <uboot> <out>")

    ver_maj, ver_min, ver_pat = parse_semver(args.semver)
    stub = bytearray(Path(args.stub).read_bytes())
    if len(stub) != PREAMBLE_LEN:
        raise SystemExit(f"ERROR: preamble must be exactly {PREAMBLE_LEN} bytes, got {len(stub)}")

    uboot = bytearray(Path(args.uboot).read_bytes())
    pad = (-len(uboot)) & 3
    if pad:
        uboot.extend(b"\x00" * pad)

    total_len = PREAMBLE_LEN + len(uboot)
    struct.pack_into("<II", stub, ZIMAGE_START_OFF, 0, total_len)

    image = bytearray(stub) + uboot
    payload_crc = zlib.crc32(image[STUB_OFF:]) & 0xFFFFFFFF
    uboot_sha = hashlib.sha256(uboot).digest()[:16]
    epoch_s = int(os.environ.get("SOURCE_DATE_EPOCH", "0"))

    hdr_body = struct.pack(
        "<4sHHHHHHIII16sQ8s",
        b"MZD1",
        args.abi,
        MZD1_LEN,
        ver_maj,
        ver_min,
        ver_pat,
        MZD1_BACKEND_UBOOT,
        args.caps,
        total_len,
        payload_crc,
        uboot_sha,
        epoch_s,
        b"\x00" * 8,
    )
    assert len(hdr_body) == 60
    hdr_crc = zlib.crc32(hdr_body) & 0xFFFFFFFF
    image[MZD1_OFF : MZD1_OFF + MZD1_LEN] = hdr_body + struct.pack("<I", hdr_crc)

    info = verify_image(bytes(image), max_bytes=args.max_bytes)
    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(image)
    print(f"MZD1_PACKED_OK: {out_path}")
    print(f"  total_bytes   = {info['total_bytes']} ({info['total_bytes'] / 1024:.2f} KiB)")
    print(f"  semver / abi  = {info['semver']} / abi={info['abi_ver']} caps=0x{info['caps_bitmap']:x}")
    print(f"  payload_crc32 = 0x{info['payload_crc32']:08x}")
    print(f"  hdr_crc32     = 0x{info['hdr_crc32']:08x}")
    print(f"  sha256        = {info['sha256']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
