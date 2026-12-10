# `mzd-boot-kexec`

Zero-dependency ARMv7 kexec handoff library, Flattened Device Tree (FDT) `/chosen` patcher, SHA-256 verifier, `cmu-boot.toml` manifest parser, and read-only preflight verifier for **Gen-1 Mazda Connect** (`aeharding/mzd-kit`).

- Shared by `mzd-boot` (on-car dual-boot chainloader) and `mzd-pack` (host Live-USB & Split-TOOB guest packer) for 1:1 fail-closed manifest verification.
- Zero SPI-NOR, raw NAND, or OCOTP eFuse write primitives.
- Licensed under **GPL-3.0-or-later**. See [`aeharding/mzd-kit`](https://github.com/aeharding/mzd-kit) for full documentation.
