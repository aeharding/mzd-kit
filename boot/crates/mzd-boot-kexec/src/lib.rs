// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-boot-kexec`: Read-only hardware preflight, pure-Rust SHA-256 + `cmu-boot.toml`
//! verification, FDT `/chosen` patching, Stock `"TOOB"` extraction, and ARMv7 Linux
//! `SYS_kexec_load` orchestration for Fast USB Live-CD Dev Boot and Stock escape.

pub mod fdt;
pub mod kexec;
pub mod manifest;
pub mod sha256;
pub mod toob;
pub mod zimage;
