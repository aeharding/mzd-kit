// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded 64 KiB in-memory flight recorder ring for `mzdd` milestones, faults,
//! VIP bus transitions, DRM failover watchdogs, and radio coex arbitration.
//!
//! Zero external dependencies; dumpable cleanly over `/run/mzd/hal.sock` via
//! `CmdDumpFlightRecorder` -> chunked `EvtFlightRecorder` (`<= 12 KiB` per chunk).

use std::collections::VecDeque;

/// Hard memory ceiling for the `mzdd` flight recorder ring (`64 KiB`).
pub const FLIGHT_RECORDER_CAP_BYTES: usize = 64 * 1024;
/// Maximum payload text bytes per `EvtFlightRecorder` chunk (fits well inside 16 KiB frame cap).
pub const FLIGHT_RECORDER_CHUNK_BYTES: usize = 12 * 1024;
/// Maximum length of a single formatted flight-recorder line (prevents oversized entries).
const MAX_ENTRY_BYTES: usize = 220;

/// Bounded 64 KiB FIFO ring of formatted diagnostic lines.
#[derive(Debug, Clone)]
pub struct FlightRecorder {
    entries: VecDeque<String>,
    total_bytes: usize,
    cap_bytes: usize,
    total_entries: u32,
    dropped_entries: u32,
}

impl Default for FlightRecorder {
    fn default() -> Self {
        Self::with_capacity_bytes(FLIGHT_RECORDER_CAP_BYTES)
    }
}

impl FlightRecorder {
    pub fn with_capacity_bytes(cap_bytes: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(256),
            total_bytes: 0,
            cap_bytes: cap_bytes.max(MAX_ENTRY_BYTES),
            total_entries: 0,
            dropped_entries: 0,
        }
    }

    /// Record a timestamped milestone or fault line, evicting oldest entries once `cap_bytes` is reached.
    pub fn record(&mut self, mono_ms: u64, category: &str, message: &str) {
        let mut line = format!("[{mono_ms:>8}ms] [{category}] ");
        let budget = MAX_ENTRY_BYTES.saturating_sub(line.len() + 1);
        for ch in message.chars() {
            let safe = match ch {
                '\n' | '\r' | '\t' => ' ',
                c if c.is_control() => '?',
                c => c,
            };
            if line.len() + safe.len_utf8() + 1 > MAX_ENTRY_BYTES || budget == 0 {
                break;
            }
            line.push(safe);
        }
        line.push('\n');

        let line_len = line.len();
        while self.total_bytes.saturating_add(line_len) > self.cap_bytes {
            let Some(old) = self.entries.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
            self.dropped_entries = self.dropped_entries.saturating_add(1);
        }
        self.total_bytes = self.total_bytes.saturating_add(line_len);
        self.entries.push_back(line);
        self.total_entries = self.total_entries.saturating_add(1);
    }

    pub const fn bytes_used(&self) -> usize {
        self.total_bytes
    }

    pub const fn capacity_bytes(&self) -> usize {
        self.cap_bytes
    }

    pub const fn total_entries(&self) -> u32 {
        self.total_entries
    }

    pub const fn dropped_entries(&self) -> u32 {
        self.dropped_entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Concatenate all retained lines in chronological order.
    pub fn dump_text(&self) -> String {
        let mut out = String::with_capacity(self.total_bytes);
        for line in &self.entries {
            out.push_str(line);
        }
        out
    }

    /// Split retained lines on line boundaries into chunks of at most `max_chunk_bytes`
    /// (always returning at least 1 chunk so `mzdctl diag` sees metadata even when empty).
    pub fn dump_chunks(&self, max_chunk_bytes: usize) -> Vec<String> {
        let limit = max_chunk_bytes.max(MAX_ENTRY_BYTES);
        let mut chunks = Vec::new();
        let mut cur = String::new();
        for line in &self.entries {
            if !cur.is_empty() && cur.len() + line.len() > limit {
                chunks.push(std::mem::take(&mut cur));
            }
            cur.push_str(line);
        }
        if chunks.is_empty() || !cur.is_empty() {
            chunks.push(cur);
        }
        chunks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flight_recorder_enforces_64k_cap_and_chunks_cleanly() {
        let mut fr = FlightRecorder::default();
        assert_eq!(fr.capacity_bytes(), 65_536);
        assert_eq!(fr.dump_chunks(FLIGHT_RECORDER_CHUNK_BYTES).len(), 1);

        // Push ~96 KiB of entries and prove resident memory never exceeds 64 KiB.
        for i in 0..1_800u64 {
            fr.record(
                i * 10,
                "vip",
                &format!("frame_seq={i:05} state=normal payload=0x0081_battery_13820mv"),
            );
            assert!(fr.bytes_used() <= FLIGHT_RECORDER_CAP_BYTES);
        }
        assert_eq!(fr.total_entries(), 1_800);
        assert!(fr.dropped_entries() > 0);
        assert!(fr.bytes_used() <= FLIGHT_RECORDER_CAP_BYTES);

        let chunks = fr.dump_chunks(FLIGHT_RECORDER_CHUNK_BYTES);
        assert!(chunks.len() >= 2);
        for c in &chunks {
            assert!(c.len() <= FLIGHT_RECORDER_CHUNK_BYTES);
        }
        let rejoined: String = chunks.concat();
        assert_eq!(rejoined, fr.dump_text());
        assert!(rejoined.contains("frame_seq=01799"));
        assert!(!rejoined.contains("frame_seq=00000"));
    }
}
