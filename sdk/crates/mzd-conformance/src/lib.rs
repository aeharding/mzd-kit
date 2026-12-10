// SPDX-License-Identifier: GPL-3.0-or-later
//! Executable `/run/mzd/*` contract conformance suite for `mzd-kit` (`PROTOCOL_V1`).
//!
//! Scenarios in `tests/contract_conformance.rs` speak strictly to `/run/mzd/{state.shm,input.sock,hal.sock,healthy}`
//! and execute identically against BOTH:
//! - real trace-driven `mzdd-core` (`MzdRuntimeServer` + `mzd-hal-mazda-gen1` VIP wire frames), and
//! - `mzd-vm`'s pure API-level mock (`sim_server.rs`).
