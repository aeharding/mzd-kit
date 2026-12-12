// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded, zero-`serde` Renesas VIP SPI JSONL frame capture with per-MsgID throttling
//! and targeted or full unthrottled bypass (for short ignition-start / single-shot capture).

use crate::vip::VipMessage;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

/// Default per-`(dir, msg_id)` rate-limit window (`1000 ms` = 1 row/s per MsgID).
pub const DEFAULT_VIP_CAPTURE_THROTTLE_MS: u64 = 1_000;
/// Default hard file-size cap (`4 MiB`) so captures can never exhaust `/tmp` or USB storage.
pub const DEFAULT_VIP_CAPTURE_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Upper safety ceiling (`64 MiB`) applied even if a caller passes a larger `--vip-capture-max-bytes`.
pub const MAX_VIP_CAPTURE_BYTES_CEILING: u64 = 64 * 1024 * 1024;

/// Direction of a captured 20-byte VIP SPI data frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VipCaptureDir {
    Rx,
    Tx,
}

impl VipCaptureDir {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rx => "RX",
            Self::Tx => "TX",
        }
    }
}

/// Target selection for unthrottled VIP frame capture.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VipUnthrottledFilter {
    /// When `true`, every `(dir, msg_id)` bypasses the rate limiter until `max_bytes` is hit.
    pub all: bool,
    /// Sorted, deduplicated list of MsgIDs (`0x0000..=0x03FF`) that always bypass rate-limiting.
    pub ids: Vec<u16>,
}

impl VipUnthrottledFilter {
    /// Parse a CLI/env specification such as `"all"`, `"*"`, or `"0x0176,0x0131,0x0123"`.
    ///
    /// Accepts `0x`/`0X`-prefixed hex, bare hex digits containing `a-f`/`A-F`, or decimal IDs
    /// in the valid 10-bit VIP MsgID range (`0x0000..=0x03FF`). Ignores empty items and rejects
    /// out-of-range or malformed tokens fail-closed (`Err`).
    pub fn parse(spec: &str) -> Result<Self, String> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Ok(Self::default());
        }
        if trimmed.eq_ignore_ascii_case("all") || trimmed == "*" {
            return Ok(Self {
                all: true,
                ids: Vec::new(),
            });
        }
        let mut ids = Vec::new();
        for raw_tok in trimmed.split(',') {
            let tok = raw_tok.trim();
            if tok.is_empty() {
                continue;
            }
            if tok.eq_ignore_ascii_case("all") || tok == "*" {
                return Ok(Self {
                    all: true,
                    ids: Vec::new(),
                });
            }
            let val = if let Some(hex) = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")) {
                u16::from_str_radix(hex, 16)
                    .map_err(|_| format!("invalid hex VIP MsgID '{tok}'"))?
            } else if tok
                .bytes()
                .any(|b| b.is_ascii_hexdigit() && !b.is_ascii_digit())
            {
                u16::from_str_radix(tok, 16)
                    .map_err(|_| format!("invalid hex VIP MsgID '{tok}'"))?
            } else {
                tok.parse::<u16>()
                    .map_err(|_| format!("invalid VIP MsgID '{tok}'"))?
            };
            if val > 0x03ff {
                return Err(format!(
                    "VIP MsgID 0x{val:04x} exceeds 10-bit range (0x03ff)"
                ));
            }
            ids.push(val);
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(Self { all: false, ids })
    }

    #[inline]
    pub fn is_unthrottled(&self, msg_id: u16) -> bool {
        self.all || self.ids.binary_search(&msg_id).is_ok()
    }
}

/// Configuration for [`VipCaptureWriter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VipCaptureConfig {
    pub path: PathBuf,
    pub throttle_ms: u64,
    pub unthrottled: VipUnthrottledFilter,
    pub max_bytes: u64,
}

impl VipCaptureConfig {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            throttle_ms: DEFAULT_VIP_CAPTURE_THROTTLE_MS,
            unthrottled: VipUnthrottledFilter::default(),
            max_bytes: DEFAULT_VIP_CAPTURE_MAX_BYTES,
        }
    }

    pub fn effective_max_bytes(&self) -> u64 {
        self.max_bytes.min(MAX_VIP_CAPTURE_BYTES_CEILING)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ThrottleSlot {
    last_emit_ms: u64,
    suppressed: u32,
}

/// Bounded JSONL capture writer for Renesas VIP SPI frames (`O_NOFOLLOW | O_CLOEXEC`, zero `serde`).
pub struct VipCaptureWriter {
    writer: BufWriter<File>,
    throttle_ms: u64,
    unthrottled: VipUnthrottledFilter,
    max_bytes: u64,
    bytes_written: u64,
    lines_written: u64,
    dropped_after_cap: u64,
    cap_reached: bool,
    slots: BTreeMap<(VipCaptureDir, u16), ThrottleSlot>,
    line_buf: String,
}

impl VipCaptureWriter {
    /// Open or create the capture file with `O_NOFOLLOW | O_CLOEXEC` and seed `bytes_written`
    /// from the existing file size so repeated restarts stay strictly within `max_bytes`.
    pub fn open(cfg: &VipCaptureConfig) -> io::Result<Self> {
        #[cfg(not(target_os = "linux"))]
        if let Ok(meta) = std::fs::symlink_metadata(&cfg.path) {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to write VIP capture through symlink",
                ));
            }
        }
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(target_os = "linux")]
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let file = opts.open(&cfg.path)?;
        let existing_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let max_bytes = cfg.effective_max_bytes();
        Ok(Self {
            writer: BufWriter::with_capacity(4096, file),
            throttle_ms: cfg.throttle_ms,
            unthrottled: cfg.unthrottled.clone(),
            max_bytes,
            bytes_written: existing_len,
            lines_written: 0,
            dropped_after_cap: 0,
            cap_reached: existing_len >= max_bytes,
            slots: BTreeMap::new(),
            line_buf: String::with_capacity(128),
        })
    }

    /// Record a VIP frame if allowed by the throttle policy and hard byte ceiling.
    /// Returns `true` if a JSONL line was written.
    pub fn record(&mut self, ts_ms: u64, dir: VipCaptureDir, msg: &VipMessage) -> bool {
        if self.cap_reached {
            self.dropped_after_cap = self.dropped_after_cap.saturating_add(1);
            return false;
        }

        let bypass = self.throttle_ms == 0 || self.unthrottled.is_unthrottled(msg.msg_id);
        let suppressed = if bypass {
            0
        } else {
            let key = (dir, msg.msg_id);
            match self.slots.get_mut(&key) {
                Some(slot) if ts_ms.saturating_sub(slot.last_emit_ms) < self.throttle_ms => {
                    slot.suppressed = slot.suppressed.saturating_add(1);
                    return false;
                }
                Some(slot) => {
                    let prev = slot.suppressed;
                    slot.last_emit_ms = ts_ms;
                    slot.suppressed = 0;
                    prev
                }
                None => {
                    self.slots.insert(
                        key,
                        ThrottleSlot {
                            last_emit_ms: ts_ms,
                            suppressed: 0,
                        },
                    );
                    0
                }
            }
        };

        self.line_buf.clear();
        let payload = msg.payload_slice();
        let _ = write!(
            self.line_buf,
            "{{\"ts_ms\":{ts_ms},\"dir\":\"{}\",\"msg_id\":\"0x{:04x}\",\"len\":{},\"hex\":\"",
            dir.as_str(),
            msg.msg_id,
            payload.len()
        );
        for &b in payload {
            let _ = write!(self.line_buf, "{b:02x}");
        }
        self.line_buf.push('"');
        if suppressed > 0 {
            let _ = write!(self.line_buf, ",\"suppressed\":{suppressed}");
        }
        self.line_buf.push_str("}\n");

        let line_len = self.line_buf.len() as u64;
        if self.bytes_written.saturating_add(line_len) > self.max_bytes {
            self.cap_reached = true;
            self.dropped_after_cap = self.dropped_after_cap.saturating_add(1);
            let _ = self.writer.flush();
            return false;
        }

        if self.writer.write_all(self.line_buf.as_bytes()).is_err() {
            self.cap_reached = true;
            return false;
        }
        self.bytes_written = self.bytes_written.saturating_add(line_len);
        self.lines_written = self.lines_written.saturating_add(1);
        // Flush promptly for unthrottled targeted captures and every 16 lines otherwise so
        // short ignition-start captures survive abrupt ACC power-off.
        if bypass || (self.lines_written & 0x0f) == 0 {
            let _ = self.writer.flush();
        }
        true
    }

    pub fn flush(&mut self) {
        let _ = self.writer.flush();
    }

    pub const fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub const fn lines_written(&self) -> u64 {
        self.lines_written
    }

    pub const fn dropped_after_cap(&self) -> u64 {
        self.dropped_after_cap
    }

    pub const fn is_cap_reached(&self) -> bool {
        self.cap_reached
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    static TEST_SEQ: AtomicU32 = AtomicU32::new(1);

    fn temp_capture_path(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "mzd-vip-cap-{tag}-{}-{seq}.jsonl",
            std::process::id()
        ))
    }

    #[test]
    fn filter_parser_handles_all_hex_decimal_dedup_and_rejects_invalid() {
        assert_eq!(
            VipUnthrottledFilter::parse("").unwrap(),
            VipUnthrottledFilter::default()
        );
        let all = VipUnthrottledFilter::parse("all").unwrap();
        assert!(all.all);
        assert!(all.is_unthrottled(0x0176));
        assert!(all.is_unthrottled(0x0100));

        let star = VipUnthrottledFilter::parse(" * ").unwrap();
        assert!(star.all);

        let targeted = VipUnthrottledFilter::parse("0x0176, 0x131, 0x0176, 291, 1ab").unwrap();
        assert!(!targeted.all);
        assert_eq!(targeted.ids, vec![0x0123, 0x0131, 0x0176, 0x01ab]);
        assert!(targeted.is_unthrottled(0x0176));
        assert!(targeted.is_unthrottled(0x0123));
        assert!(!targeted.is_unthrottled(0x0100));

        assert!(VipUnthrottledFilter::parse("0x0400").is_err());
        assert!(VipUnthrottledFilter::parse("not_an_id").is_err());
    }

    #[test]
    fn targeted_unthrottled_bypasses_1hz_throttle_while_other_ids_stay_throttled() {
        let path = temp_capture_path("targeted");
        let _ = fs::remove_file(&path);

        let mut cfg = VipCaptureConfig::new(path.clone());
        cfg.unthrottled = VipUnthrottledFilter::parse("0x0176,0x0131").unwrap();
        let mut cap = VipCaptureWriter::open(&cfg).expect("open capture");

        let ws = VipMessage::new(
            0x0100,
            &[0x0f, 0x10, 0x27, 0x10, 0x27, 0x10, 0x27, 0x10, 0x27],
        );
        let key = VipMessage::new(0x0176, &[0x01, 0x02]);
        let cmd = VipMessage::new(0x0131, &[0xdd, 0x49, 0x01, 0xff, 0xff, 0xff]);

        // 0x0100 is throttled to 1 row/s; frames at 100/200/500 ms after t=0 are suppressed.
        assert!(cap.record(100, VipCaptureDir::Rx, &ws));
        assert!(!cap.record(200, VipCaptureDir::Rx, &ws));
        assert!(!cap.record(500, VipCaptureDir::Rx, &ws));
        assert!(cap.record(1_100, VipCaptureDir::Rx, &ws));

        // 0x0176 RX and 0x0131 TX are targeted -> every burst frame is written immediately.
        assert!(cap.record(110, VipCaptureDir::Rx, &key));
        assert!(cap.record(120, VipCaptureDir::Rx, &key));
        assert!(cap.record(125, VipCaptureDir::Tx, &cmd));
        cap.flush();

        assert_eq!(cap.lines_written(), 5);
        let body = fs::read_to_string(&path).expect("read jsonl");
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(
            lines[0],
            r#"{"ts_ms":100,"dir":"RX","msg_id":"0x0100","len":9,"hex":"0f1027102710271027"}"#
        );
        assert_eq!(
            lines[1],
            r#"{"ts_ms":1100,"dir":"RX","msg_id":"0x0100","len":9,"hex":"0f1027102710271027","suppressed":2}"#
        );
        assert_eq!(
            lines[2],
            r#"{"ts_ms":110,"dir":"RX","msg_id":"0x0176","len":2,"hex":"0102"}"#
        );
        assert_eq!(
            lines[4],
            r#"{"ts_ms":125,"dir":"TX","msg_id":"0x0131","len":6,"hex":"dd4901ffffff"}"#
        );

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn unthrottled_all_and_max_bytes_hard_cap_and_symlink_rejection() {
        let path = temp_capture_path("cap");
        let _ = fs::remove_file(&path);

        let mut cfg = VipCaptureConfig::new(path.clone());
        cfg.unthrottled = VipUnthrottledFilter::parse("all").unwrap();
        cfg.max_bytes = 150; // enough for 2 short lines (~65 B each), must block line 3
        let mut cap = VipCaptureWriter::open(&cfg).expect("open capture");

        let msg = VipMessage::new(0x0176, &[0x01, 0x02]);
        assert!(cap.record(10, VipCaptureDir::Rx, &msg));
        assert!(cap.record(11, VipCaptureDir::Rx, &msg));
        assert!(!cap.record(12, VipCaptureDir::Rx, &msg));
        assert!(cap.is_cap_reached());
        assert_eq!(cap.lines_written(), 2);
        assert_eq!(cap.dropped_after_cap(), 1);
        assert!(cap.bytes_written() <= 150);
        cap.flush();

        // Re-opening the same path inherits existing file size so cap still holds across restarts!
        let mut cap2 = VipCaptureWriter::open(&cfg).expect("reopen capture");
        assert!(!cap2.record(20, VipCaptureDir::Rx, &msg));
        assert!(cap2.is_cap_reached());

        // Symlink target MUST be rejected via O_NOFOLLOW.
        let link = temp_capture_path("symlink");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let sym_cfg = VipCaptureConfig::new(link.clone());
        assert!(VipCaptureWriter::open(&sym_cfg).is_err());

        let _ = fs::remove_file(&link);
        let _ = fs::remove_file(&path);
    }
}
