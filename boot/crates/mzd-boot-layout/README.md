# `mzd-boot-layout`

Pure safe Rust (`#![forbid(unsafe_code)]`, zero external dependencies) dynamic eMMC RelFS shrink, ext4 A/B slot planner, multi-region factory bootloader SHA-256 allowlist, and bit-exact factory revert verifier for **Gen-1 Mazda Connect** (`aeharding/mzd-kit`).

- Enforces strict immutability of Stock `mmcblk0p2` (`/tmp/mnt/data_persist`) and minimum RelFS safety margins.
- Zero SPI-NOR, raw NAND, or OCOTP eFuse write primitives.
- Licensed under **GPL-3.0-or-later**. See [`aeharding/mzd-kit`](https://github.com/aeharding/mzd-kit) for architecture and safety invariants.
