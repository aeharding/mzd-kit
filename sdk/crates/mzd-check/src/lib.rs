// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-check` — Static ABI, GLSL ES 1.00 & live `PROTOCOL_V1` conformance checker.
//!
//! Runs 1:1 identically against BOTH local `mzd-vm` / `mzdd-sim` AND real Mazda Connect Gen-1
//! bench hardware (`/run/mzd` or `$MZD_RUN_DIR`), using canonical `mzd-protocol` binary codecs.

pub mod elf;
pub mod glsl;
pub mod runtime;

pub use elf::{
    ElfCheckOptions, ElfCheckReport, GlibcVersion, check_elf_bytes, check_elf_bytes_with_options,
    check_elf_file, check_elf_file_with_options,
};
pub use glsl::{
    GC2000_MAX_FRAG_SAMPLERS, GC2000_MAX_FRAG_UNIFORM_VECS, GC2000_MAX_VARYINGS,
    GC2000_MAX_VERT_UNIFORM_VECS, GlslCheckReport, check_glsl_file, check_glsl_shader,
};
pub use mzd_protocol;
pub use runtime::{DEFAULT_MAX_SHM_NS, LiveCheckOptions, LiveCheckReport, run_live_checks};
