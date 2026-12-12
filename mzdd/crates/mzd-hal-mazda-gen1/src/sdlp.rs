// SPDX-License-Identifier: GPL-3.0-or-later
//! Clean-room Mazda Connect Gen-1 UART5 RS-485 **SDLP** (Serial Data Link Protocol) wire codec.
//!
//! Decodes the receive-only `500,000 bps` 8N1 RS-485 stream on `/dev/ttymxc4` (`&uart5`,
//! `DO_RS485_BUF_EN` `GPIO102` driven LOW) carrying TAU Tuner Data Services (`jciTds`):
//! - `0x01`: RDS-TMC (`5 B` sub-header + `group_count: u8` + `N × 8 B` standard IEC 62106 4-block
//!   `[Block A, Block B, Block C, Block D]` big-endian groups)
//! - `0x02` / `0x03`: HD Radio Main / Sub Tuner (`LOT` header/body, `AAS`, `ServiceInfo`,
//!   `BasicSIS` TLV stream, `TuneGetStatus`)
//! - `0x04`: Japan FM VICS traffic payload
//! - `0x05`: HD Radio Digital Signal Quality Metric (`DSQM`)
//!
//! ## Wire Framing Summary (see `docs/UART5_SDLP_RDS.md`)
//! - **Delimiter:** `0x7E` (`SDLP_FRAME_SEP`), zero-length runs between consecutive `0x7E` are idle flags.
//! - **Literal non-XOR byte stuffing:** `0x7D 0x7D -> 0x7D`, `0x7D 0x7E -> 0x7E`.
//!   Unlike PPP/HDLC (RFC 1662), SDLP does **NOT** XOR escaped bytes with `0x20`; any byte other
//!   than `0x7D` or `0x7E` following `0x7D` taints and drops the current frame until the next `0x7E`.
//! - **Unescaped frame (`7..=1024 B`):**
//!   `[msg_id: u8][total_len: u16 BE][flags: u8][seq: u8][payload: 0..=1017 B][crc16: u16 BE]`
//!   where `total_len == 7 + payload.len()` and `crc16` is **CRC-16/KERMIT** (reflected polynomial
//!   `0x8408`, init `0x0000`, xorout `0x0000`) over bytes `0..total_len-2`, transmitted big-endian.
//!
//! Designed strictly `#![forbid(unsafe_code)]`, zero external crates, zero heap allocations in the
//! streaming RX hot path.

#![forbid(unsafe_code)]

use mzdd_core::rds::RdsRawGroup;

/// UART5 RS-485 baud rate (`B500000`, 8N1, receive-only).
pub const SDLP_BAUD_RATE: u32 = 500_000;
/// Frame delimiter (`<SEP>`).
pub const SDLP_FRAME_SEP: u8 = 0x7E;
/// Literal escape prefix (`<ESC>`): only `7D 7D -> 7D` and `7D 7E -> 7E` are valid.
pub const SDLP_FRAME_ESC: u8 = 0x7D;
/// Unescaped header length: `[msg_id:u8, total_len:u16 BE, flags:u8, seq:u8]`.
pub const SDLP_HEADER_LEN: usize = 5;
/// Trailing CRC-16/KERMIT length (big-endian on wire).
pub const SDLP_CRC_LEN: usize = 2;
/// Minimum valid unescaped frame length (`5 B` header + `0 B` payload + `2 B` CRC).
pub const SDLP_MIN_FRAME_LEN: usize = SDLP_HEADER_LEN + SDLP_CRC_LEN;
/// Maximum valid unescaped frame length (`1024 B`).
pub const SDLP_MAX_FRAME_LEN: usize = 1024;
/// Maximum valid payload length (`1017 B`).
pub const SDLP_MAX_PAYLOAD_LEN: usize = SDLP_MAX_FRAME_LEN - SDLP_MIN_FRAME_LEN;

/// SDLP `msg_id` for RDS-TMC raw 4-block groups.
pub const SDLP_MSG_RDS_TMC: u8 = 0x01;
/// SDLP `msg_id` for HD Radio Main Tuner data services.
pub const SDLP_MSG_HD_MAIN_TUNER: u8 = 0x02;
/// SDLP `msg_id` for HD Radio Sub-Tuner data services.
pub const SDLP_MSG_HD_SUB_TUNER: u8 = 0x03;
/// SDLP `msg_id` for Japan FM VICS traffic data.
pub const SDLP_MSG_JAPAN_VICS: u8 = 0x04;
/// SDLP `msg_id` for HD Radio DSQM telemetry.
pub const SDLP_MSG_HD_DSQM: u8 = 0x05;

/// Compile-time CRC-16/KERMIT lookup table (reflected CCITT poly `0x8408`, init `0x0000`).
const CRC16_KERMIT_TABLE: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = 0u16;
        let mut b = i as u16;
        let mut bit = 0u8;
        while bit < 8 {
            if ((crc ^ b) & 1) != 0 {
                crc = (crc >> 1) ^ 0x8408;
            } else {
                crc >>= 1;
            }
            b >>= 1;
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Compute CRC-16/KERMIT (reflected polynomial `0x8408`, init `0x0000`, xorout `0x0000`).
///
/// Check vector: `sdlp_crc16(b"123456789") == 0x2189`.
#[inline]
pub const fn sdlp_crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    let mut i = 0usize;
    while i < data.len() {
        let idx = ((crc ^ (data[i] as u16)) & 0x00FF) as usize;
        crc = (crc >> 8) ^ CRC16_KERMIT_TABLE[idx];
        i += 1;
    }
    crc
}

/// Link-layer framing / validation errors reported by [`SdlpDecoder`] or [`encode_sdlp_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdlpError {
    /// Byte following `0x7D` was neither `0x7D` nor `0x7E` (frame tainted until next `0x7E`).
    InvalidEscape(u8),
    /// Unescaped frame exceeded [`SDLP_MAX_FRAME_LEN`] (`1024 B`).
    FrameOverflow,
    /// Unescaped frame was shorter than `7 B`, longer than `1024 B`, or header `total_len` did
    /// not match the actual unescaped frame length.
    InvalidLength {
        actual: usize,
        declared: Option<usize>,
    },
    /// Trailing big-endian CRC-16/KERMIT did not match the computed value.
    CrcMismatch { expected: u16, computed: u16 },
    /// Payload passed to encoder exceeded [`SDLP_MAX_PAYLOAD_LEN`] (`1017 B`).
    PayloadTooLarge(usize),
}

/// Diagnostic counters maintained by [`SdlpDecoder`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SdlpStats {
    pub frames_ok: u64,
    pub crc_errors: u64,
    pub length_errors: u64,
    pub escape_errors: u64,
    pub overflow_errors: u64,
}

/// Zero-copy view of one CRC-verified unescaped SDLP frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdlpFrameRef<'a> {
    pub msg_id: u8,
    pub flags: u8,
    pub seq: u8,
    pub payload: &'a [u8],
}

impl<'a> SdlpFrameRef<'a> {
    pub fn to_owned(self) -> SdlpFrame {
        SdlpFrame {
            msg_id: self.msg_id,
            flags: self.flags,
            seq: self.seq,
            payload: self.payload.to_vec(),
        }
    }
}

/// Owned copy of one CRC-verified unescaped SDLP frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdlpFrame {
    pub msg_id: u8,
    pub flags: u8,
    pub seq: u8,
    pub payload: Vec<u8>,
}

impl SdlpFrame {
    pub fn as_ref(&self) -> SdlpFrameRef<'_> {
        SdlpFrameRef {
            msg_id: self.msg_id,
            flags: self.flags,
            seq: self.seq,
            payload: &self.payload,
        }
    }
}

/// Zero-allocation streaming RX state machine for Mazda SDLP over UART5 RS-485.
#[derive(Debug, Clone)]
pub struct SdlpDecoder {
    buf: [u8; SDLP_MAX_FRAME_LEN],
    len: usize,
    in_escape: bool,
    tainted: bool,
    stats: SdlpStats,
}

impl Default for SdlpDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl SdlpDecoder {
    pub const fn new() -> Self {
        Self {
            buf: [0u8; SDLP_MAX_FRAME_LEN],
            len: 0,
            in_escape: false,
            tainted: false,
            stats: SdlpStats {
                frames_ok: 0,
                crc_errors: 0,
                length_errors: 0,
                escape_errors: 0,
                overflow_errors: 0,
            },
        }
    }

    #[inline]
    pub const fn stats(&self) -> SdlpStats {
        self.stats
    }

    /// Reset in-flight framing state (preserves cumulative diagnostic counters).
    pub fn reset_frame(&mut self) {
        self.len = 0;
        self.in_escape = false;
        self.tainted = false;
    }

    fn append_unescaped(&mut self, byte: u8) -> Option<SdlpError> {
        if self.tainted {
            return None;
        }
        if self.len >= SDLP_MAX_FRAME_LEN {
            self.tainted = true;
            self.stats.overflow_errors += 1;
            return Some(SdlpError::FrameOverflow);
        }
        self.buf[self.len] = byte;
        self.len += 1;
        None
    }

    /// Feed a single wire byte into the streaming decoder with zero heap allocations.
    ///
    /// Invokes `on_event` whenever a complete frame passes validation or a link-layer error occurs.
    pub fn feed_byte_ref<F>(&mut self, byte: u8, mut on_event: F)
    where
        F: FnMut(Result<SdlpFrameRef<'_>, SdlpError>),
    {
        if self.in_escape {
            self.in_escape = false;
            if byte == SDLP_FRAME_ESC || byte == SDLP_FRAME_SEP {
                if let Some(err) = self.append_unescaped(byte) {
                    on_event(Err(err));
                }
            } else if !self.tainted {
                self.tainted = true;
                self.stats.escape_errors += 1;
                on_event(Err(SdlpError::InvalidEscape(byte)));
            }
            return;
        }

        match byte {
            SDLP_FRAME_ESC => {
                self.in_escape = true;
            }
            SDLP_FRAME_SEP => {
                let n = self.len;
                let was_tainted = self.tainted;
                self.len = 0;
                self.tainted = false;

                if was_tainted || n == 0 {
                    return;
                }
                if !(SDLP_MIN_FRAME_LEN..=SDLP_MAX_FRAME_LEN).contains(&n) {
                    self.stats.length_errors += 1;
                    on_event(Err(SdlpError::InvalidLength {
                        actual: n,
                        declared: None,
                    }));
                    return;
                }

                let wire_crc = u16::from_be_bytes([self.buf[n - 2], self.buf[n - 1]]);
                let calc_crc = sdlp_crc16(&self.buf[..n - 2]);
                if wire_crc != calc_crc {
                    self.stats.crc_errors += 1;
                    on_event(Err(SdlpError::CrcMismatch {
                        expected: wire_crc,
                        computed: calc_crc,
                    }));
                    return;
                }

                let declared = u16::from_be_bytes([self.buf[1], self.buf[2]]) as usize;
                if declared != n {
                    self.stats.length_errors += 1;
                    on_event(Err(SdlpError::InvalidLength {
                        actual: n,
                        declared: Some(declared),
                    }));
                    return;
                }

                self.stats.frames_ok += 1;
                let frame = SdlpFrameRef {
                    msg_id: self.buf[0],
                    flags: self.buf[3],
                    seq: self.buf[4],
                    payload: &self.buf[SDLP_HEADER_LEN..n - SDLP_CRC_LEN],
                };
                on_event(Ok(frame));
            }
            other => {
                if let Some(err) = self.append_unescaped(other) {
                    on_event(Err(err));
                }
            }
        }
    }

    /// Stream an arbitrary slice of UART5 bytes into the decoder with zero heap allocations.
    pub fn feed_bytes_ref<F>(&mut self, bytes: &[u8], mut on_event: F)
    where
        F: FnMut(Result<SdlpFrameRef<'_>, SdlpError>),
    {
        for &b in bytes {
            self.feed_byte_ref(b, &mut on_event);
        }
    }

    /// Feed a single byte, returning an owned [`SdlpFrame`] or [`SdlpError`] when produced.
    pub fn push_byte(&mut self, byte: u8) -> Option<Result<SdlpFrame, SdlpError>> {
        let mut out = None;
        self.feed_byte_ref(byte, |res| {
            out = Some(res.map(SdlpFrameRef::to_owned));
        });
        out
    }

    /// Feed a slice of bytes, collecting all CRC-verified frames (malformed frames are counted
    /// in [`Self::stats`] and discarded cleanly).
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<SdlpFrame> {
        let mut frames = Vec::new();
        self.feed_bytes_ref(bytes, |res| {
            if let Ok(frame) = res {
                frames.push(frame.to_owned());
            }
        });
        frames
    }
}

/// Encode an SDLP frame onto the wire with leading & trailing `0x7E` delimiters, literal `0x7D`
/// byte stuffing, and big-endian CRC-16/KERMIT.
pub fn encode_sdlp_frame(
    msg_id: u8,
    flags: u8,
    seq: u8,
    payload: &[u8],
) -> Result<Vec<u8>, SdlpError> {
    if payload.len() > SDLP_MAX_PAYLOAD_LEN {
        return Err(SdlpError::PayloadTooLarge(payload.len()));
    }
    let total_len = SDLP_MIN_FRAME_LEN + payload.len();
    let mut raw = Vec::with_capacity(total_len);
    raw.push(msg_id);
    raw.extend_from_slice(&(total_len as u16).to_be_bytes());
    raw.push(flags);
    raw.push(seq);
    raw.extend_from_slice(payload);
    let crc = sdlp_crc16(&raw);
    raw.extend_from_slice(&crc.to_be_bytes());

    let mut wire = Vec::with_capacity(total_len + 4);
    wire.push(SDLP_FRAME_SEP);
    for b in raw {
        if b == SDLP_FRAME_ESC || b == SDLP_FRAME_SEP {
            wire.push(SDLP_FRAME_ESC);
        }
        wire.push(b);
    }
    wire.push(SDLP_FRAME_SEP);
    Ok(wire)
}

/// Encode an SDLP `msg_id = 0x01` RDS-TMC payload (`5 B` sub-header + `group_count` + `N × 8 B`).
pub fn encode_rds_tmc_payload(
    header: [u8; 5],
    groups: &[RdsRawGroup],
) -> Result<Vec<u8>, SdlpError> {
    let payload_len = 6 + groups.len().saturating_mul(8);
    if groups.len() > usize::from(u8::MAX) || payload_len > SDLP_MAX_PAYLOAD_LEN {
        return Err(SdlpError::PayloadTooLarge(payload_len));
    }
    let mut out = Vec::with_capacity(payload_len);
    out.extend_from_slice(&header);
    out.push(groups.len() as u8);
    for g in groups {
        out.extend_from_slice(&g.block_a.to_be_bytes());
        out.extend_from_slice(&g.block_b.to_be_bytes());
        out.extend_from_slice(&g.block_c.to_be_bytes());
        out.extend_from_slice(&g.block_d.to_be_bytes());
    }
    Ok(out)
}

/// Payload-level structural errors (all checked fail-closed after CRC-16 verification).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdlpPayloadError {
    /// Payload was shorter than the minimum fixed sub-header for its `msg_id`.
    Truncated {
        msg_id: u8,
        needed: usize,
        actual: usize,
    },
    /// Declared sub-field length/count did not match the surrounding SDLP payload bounds.
    LengthMismatch {
        msg_id: u8,
        expected: usize,
        actual: usize,
    },
}

/// Decoded SDLP `msg_id = 0x01` RDS-TMC payload containing `0..=N` standard 4-block RDS groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdlpRdsTmcMessage<'a> {
    /// 5-byte TAU sub-header preceding `group_count` (preserved verbatim for diagnostics).
    pub header: [u8; 5],
    /// Declared 4-block group count (`payload[5]`).
    pub group_count: u8,
    groups_raw: &'a [u8],
}

impl<'a> SdlpRdsTmcMessage<'a> {
    /// Zero-allocation iterator over every 4-block (`[Block A, B, C, D]`, BE16) RDS/RBDS group.
    pub fn groups(&self) -> impl Iterator<Item = RdsRawGroup> + 'a {
        self.groups_raw.chunks_exact(8).map(|chunk| RdsRawGroup {
            block_a: u16::from_be_bytes([chunk[0], chunk[1]]),
            block_b: u16::from_be_bytes([chunk[2], chunk[3]]),
            block_c: u16::from_be_bytes([chunk[4], chunk[5]]),
            block_d: u16::from_be_bytes([chunk[6], chunk[7]]),
        })
    }
}

/// Identifies which HD Radio tuner originated an SDLP `0x02`/`0x03` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdTunerId {
    /// Main tuner (`msg_id = 0x02`).
    Main,
    /// Background sub-tuner (`msg_id = 0x03`).
    Sub,
}

/// HD Radio SDLP sub-message dispatch kind (`payload[0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdSubKind {
    LotBody,
    LotHeader,
    AasData,
    ServiceInfo,
    BasicSis,
    TuneGetStatus,
    DummyOrReserved(u8),
}

impl HdSubKind {
    pub const fn from_u8(id: u8) -> Self {
        match id {
            2 => Self::LotBody,
            3 => Self::LotHeader,
            4 => Self::AasData,
            6 => Self::ServiceInfo,
            8 => Self::BasicSis,
            9 => Self::TuneGetStatus,
            other => Self::DummyOrReserved(other),
        }
    }
}

/// Single bounds-checked parameter TLV inside an HD Radio `BasicSIS` (`hd_msg_id == 8`) stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HdBasicSisTlv<'a> {
    pub param_type: u8,
    pub status: u8,
    pub value: &'a [u8],
}

/// Parsed HD Radio `BasicSIS` (`hd_msg_id == 8`) TLV container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HdBasicSis<'a> {
    pub param_count: u8,
    /// 32-bit big-endian HD Radio Station ID (`param_type == 0`, `value.len() >= 4`), when present.
    pub station_id: Option<u32>,
    tlvs_raw: &'a [u8],
}

impl<'a> HdBasicSis<'a> {
    /// Iterate over all validated `[param_type:u8, status:u8, len:u8, val:len B]` TLVs.
    pub fn tlvs(&self) -> HdBasicSisTlvIter<'a> {
        HdBasicSisTlvIter {
            remaining: self.tlvs_raw,
            left: self.param_count,
        }
    }
}

/// Zero-allocation iterator over [`HdBasicSisTlv`] entries.
#[derive(Debug, Clone)]
pub struct HdBasicSisTlvIter<'a> {
    remaining: &'a [u8],
    left: u8,
}

impl<'a> Iterator for HdBasicSisTlvIter<'a> {
    type Item = HdBasicSisTlv<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 || self.remaining.len() < 3 {
            return None;
        }
        let param_type = self.remaining[0];
        let status = self.remaining[1];
        let vlen = usize::from(self.remaining[2]);
        let end = 3usize.checked_add(vlen)?;
        if end > self.remaining.len() {
            self.left = 0;
            return None;
        }
        let value = &self.remaining[3..end];
        self.remaining = &self.remaining[end..];
        self.left -= 1;
        Some(HdBasicSisTlv {
            param_type,
            status,
            value,
        })
    }
}

/// Parsed HD Radio `TuneGetStatus` (`hd_msg_id == 9`) status snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HdTuneStatus {
    pub mode: u8,
    pub sub_status: Option<u8>,
}

/// Decoded SDLP `msg_id = 0x02` / `0x03` HD Radio message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdlpHdMessage<'a> {
    pub tuner: HdTunerId,
    pub hd_msg_id: u8,
    pub sub_kind: HdSubKind,
    pub reserved: u8,
    pub param_a: u8,
    pub param_b: u8,
    pub data_len: u16,
    pub data: &'a [u8],
}

impl<'a> SdlpHdMessage<'a> {
    /// Parse `BasicSIS` (`hd_msg_id == 8`) TLV list (`param_count = data[9]`, TLVs at `data[10..]`).
    ///
    /// Fails closed (`None`) if any TLV length exceeds `data` bounds.
    pub fn parse_basic_sis(&self) -> Option<HdBasicSis<'a>> {
        if self.sub_kind != HdSubKind::BasicSis || self.data.len() < 10 {
            return None;
        }
        let param_count = self.data[9];
        let tlvs_raw = &self.data[10..];

        let mut cursor = tlvs_raw;
        let mut station_id = None;
        for _ in 0..param_count {
            if cursor.len() < 3 {
                return None;
            }
            let ptype = cursor[0];
            let vlen = usize::from(cursor[2]);
            let end = 3usize.checked_add(vlen)?;
            if end > cursor.len() {
                return None;
            }
            let val = &cursor[3..end];
            if ptype == 0 && station_id.is_none() && val.len() >= 4 {
                station_id = Some(u32::from_be_bytes([val[0], val[1], val[2], val[3]]));
            }
            cursor = &cursor[end..];
        }

        Some(HdBasicSis {
            param_count,
            station_id,
            tlvs_raw,
        })
    }

    /// Parse `TuneGetStatus` (`hd_msg_id == 9`): mode `0` reads `data[19]`, mode `2` reads `data[6]`.
    pub fn parse_tune_get_status(&self) -> Option<HdTuneStatus> {
        if self.sub_kind != HdSubKind::TuneGetStatus || self.data.len() < 2 {
            return None;
        }
        let mode = self.data[1];
        let sub_status = match mode {
            0 => self.data.get(19).copied(),
            2 => self.data.get(6).copied(),
            _ => None,
        };
        Some(HdTuneStatus { mode, sub_status })
    }
}

/// Decoded SDLP `msg_id = 0x04` Japan FM VICS payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdlpVicsMessage<'a> {
    pub header_b0: u8,
    pub header_b1: u8,
    pub declared_len: u16,
    pub body: &'a [u8],
}

/// Decoded SDLP `msg_id = 0x05` HD Radio DSQM telemetry message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdlpDsqmMessage {
    pub status: u8,
    pub channel: u8,
    pub flag_msb: bool,
    pub dsqm: u16,
}

/// Typed dispatch over all known Mazda Gen-1 UART5 SDLP `msg_id`s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdlpMessage<'a> {
    RdsTmc(SdlpRdsTmcMessage<'a>),
    HdRadio(SdlpHdMessage<'a>),
    JapanVics(SdlpVicsMessage<'a>),
    HdDsqm(SdlpDsqmMessage),
    Unknown { msg_id: u8, payload: &'a [u8] },
}

/// Decode a CRC-verified [`SdlpFrameRef`] into its typed [`SdlpMessage`], validating every length
/// and offset fail-closed.
pub fn decode_sdlp_payload(frame: SdlpFrameRef<'_>) -> Result<SdlpMessage<'_>, SdlpPayloadError> {
    let p = frame.payload;
    match frame.msg_id {
        SDLP_MSG_RDS_TMC => {
            if p.len() < 6 {
                return Err(SdlpPayloadError::Truncated {
                    msg_id: frame.msg_id,
                    needed: 6,
                    actual: p.len(),
                });
            }
            let group_count = p[5];
            let expected = 6usize + usize::from(group_count) * 8;
            if p.len() != expected {
                return Err(SdlpPayloadError::LengthMismatch {
                    msg_id: frame.msg_id,
                    expected,
                    actual: p.len(),
                });
            }
            Ok(SdlpMessage::RdsTmc(SdlpRdsTmcMessage {
                header: [p[0], p[1], p[2], p[3], p[4]],
                group_count,
                groups_raw: &p[6..],
            }))
        }
        SDLP_MSG_HD_MAIN_TUNER | SDLP_MSG_HD_SUB_TUNER => {
            if p.len() < 6 {
                return Err(SdlpPayloadError::Truncated {
                    msg_id: frame.msg_id,
                    needed: 6,
                    actual: p.len(),
                });
            }
            let data_len = u16::from_be_bytes([p[4], p[5]]);
            let end = 6usize + usize::from(data_len);
            if end > p.len() {
                return Err(SdlpPayloadError::LengthMismatch {
                    msg_id: frame.msg_id,
                    expected: end,
                    actual: p.len(),
                });
            }
            let hd_msg_id = p[0];
            Ok(SdlpMessage::HdRadio(SdlpHdMessage {
                tuner: if frame.msg_id == SDLP_MSG_HD_MAIN_TUNER {
                    HdTunerId::Main
                } else {
                    HdTunerId::Sub
                },
                hd_msg_id,
                sub_kind: HdSubKind::from_u8(hd_msg_id),
                reserved: p[1],
                param_a: p[2],
                param_b: p[3],
                data_len,
                data: &p[6..end],
            }))
        }
        SDLP_MSG_JAPAN_VICS => {
            if p.len() < 4 {
                return Err(SdlpPayloadError::Truncated {
                    msg_id: frame.msg_id,
                    needed: 4,
                    actual: p.len(),
                });
            }
            let declared_len = u16::from_be_bytes([p[2], p[3]]);
            Ok(SdlpMessage::JapanVics(SdlpVicsMessage {
                header_b0: p[0],
                header_b1: p[1],
                declared_len,
                body: &p[4..],
            }))
        }
        SDLP_MSG_HD_DSQM => {
            if p.len() < 4 {
                return Err(SdlpPayloadError::Truncated {
                    msg_id: frame.msg_id,
                    needed: 4,
                    actual: p.len(),
                });
            }
            Ok(SdlpMessage::HdDsqm(SdlpDsqmMessage {
                status: p[0],
                channel: p[1] & 0x7F,
                flag_msb: (p[1] & 0x80) != 0,
                dsqm: u16::from_be_bytes([p[2], p[3]]),
            }))
        }
        other => Ok(SdlpMessage::Unknown {
            msg_id: other,
            payload: p,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_protocol::{HalEvent, VehicleRegion};
    use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
    use mzdd_core::reverse::DualSourceReverse;
    use std::sync::Arc;

    #[test]
    fn crc16_kermit_matches_standard_check_vector_and_bitwise_reference() {
        assert_eq!(sdlp_crc16(&[]), 0x0000);
        // Canonical CRC-16/KERMIT check value for ASCII "123456789" is 0x2189.
        assert_eq!(sdlp_crc16(b"123456789"), 0x2189);

        // Verify table implementation matches direct bit-by-bit poly 0x8408 over arbitrary bytes.
        let sample = [0x01u8, 0x00, 0x15, 0x00, 0x7E, 0x7D, 0xAA, 0x55, 0xFF, 0x00];
        let mut bit_crc = 0u16;
        for &b in &sample {
            bit_crc ^= b as u16;
            for _ in 0..8 {
                if (bit_crc & 1) != 0 {
                    bit_crc = (bit_crc >> 1) ^ 0x8408;
                } else {
                    bit_crc >>= 1;
                }
            }
        }
        assert_eq!(sdlp_crc16(&sample), bit_crc);
    }

    #[test]
    fn literal_escape_roundtrip_handles_7d_7e_without_ppp_xor() {
        // Payload deliberately embeds both 0x7D and 0x7E, and seq=0x7E / flags=0x7D.
        let payload = [0x7Du8, 0x7E, 0x7D, 0x7D, 0x7E, 0x7E, 0x00, 0xFF];
        let wire = encode_sdlp_frame(0x04, 0x7D, 0x7E, &payload).expect("encode");

        // Verify literal escaping on the wire (7D 7D and 7D 7E — never PPP 7D 5D / 7D 5E).
        assert_eq!(wire[0], SDLP_FRAME_SEP);
        assert_eq!(*wire.last().unwrap(), SDLP_FRAME_SEP);
        assert!(wire[1..wire.len() - 1]
            .windows(2)
            .any(|w| w == [0x7D, 0x7D]));
        assert!(wire[1..wire.len() - 1]
            .windows(2)
            .any(|w| w == [0x7D, 0x7E]));
        assert!(!wire[1..wire.len() - 1]
            .windows(2)
            .any(|w| w == [0x7D, 0x5D]));
        assert!(!wire[1..wire.len() - 1]
            .windows(2)
            .any(|w| w == [0x7D, 0x5E]));

        // Feed byte-by-byte into streaming decoder.
        let mut dec = SdlpDecoder::new();
        let frames = dec.push_bytes(&wire);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].msg_id, 0x04);
        assert_eq!(frames[0].flags, 0x7D);
        assert_eq!(frames[0].seq, 0x7E);
        assert_eq!(frames[0].payload, payload);
        assert_eq!(dec.stats().frames_ok, 1);
        assert_eq!(dec.stats().escape_errors, 0);

        // Verify a PPP-style XOR escape (0x7D 0x5E) is rejected as InvalidEscape, NOT decoded as 0x7E!
        let mut ppp_corrupt = vec![0x7E, 0x04, 0x00, 0x07, 0x00, 0x7D, 0x5E, 0x00, 0x00, 0x7E];
        let mut got_err = None;
        for b in ppp_corrupt.drain(..) {
            if let Some(Err(e)) = dec.push_byte(b) {
                got_err = Some(e);
            }
        }
        assert_eq!(got_err, Some(SdlpError::InvalidEscape(0x5E)));
        assert_eq!(dec.stats().escape_errors, 1);
    }

    #[test]
    fn malformed_frames_crc_length_overflow_and_clean_recovery() {
        let mut dec = SdlpDecoder::new();

        // 1. Consecutive 0x7E idle delimiters produce nothing and record zero errors.
        assert!(dec.push_bytes(&[0x7E, 0x7E, 0x7E]).is_empty());
        assert_eq!(dec.stats(), SdlpStats::default());

        // 2. Too-short frame (< 7 bytes) -> InvalidLength.
        let mut events = Vec::new();
        dec.feed_bytes_ref(&[0x7E, 0x01, 0x02, 0x03, 0x7E], |r| {
            events.push(r.map(SdlpFrameRef::to_owned));
        });
        assert_eq!(
            events,
            vec![Err(SdlpError::InvalidLength {
                actual: 3,
                declared: None
            })]
        );
        assert_eq!(dec.stats().length_errors, 1);

        // 3. Corrupted CRC -> CrcMismatch.
        let mut bad_crc = encode_sdlp_frame(0x05, 0, 1, &[1, 2, 3, 4]).unwrap();
        let crc_idx = bad_crc.len() - 2;
        bad_crc[crc_idx] ^= 0x01;
        events.clear();
        dec.feed_bytes_ref(&bad_crc, |r| events.push(r.map(SdlpFrameRef::to_owned)));
        assert!(matches!(
            events.as_slice(),
            [Err(SdlpError::CrcMismatch { .. })]
        ));
        assert_eq!(dec.stats().crc_errors, 1);

        // 4. Valid CRC over mismatched header total_len -> InvalidLength { actual, declared: Some(...) }.
        let mut bad_len_raw = vec![0x05, 0x00, 0x99, 0x00, 0x02, 1, 2, 3, 4];
        let crc = sdlp_crc16(&bad_len_raw);
        bad_len_raw.extend_from_slice(&crc.to_be_bytes());
        let mut bad_len_wire = vec![0x7E];
        bad_len_wire.extend_from_slice(&bad_len_raw);
        bad_len_wire.push(0x7E);
        events.clear();
        dec.feed_bytes_ref(&bad_len_wire, |r| {
            events.push(r.map(SdlpFrameRef::to_owned))
        });
        assert_eq!(
            events,
            vec![Err(SdlpError::InvalidLength {
                actual: 11,
                declared: Some(0x99),
            })]
        );
        assert_eq!(dec.stats().length_errors, 2);

        // 5. Overflow (> 1024 B) taints frame once and recovers cleanly on next 0x7E.
        let mut overflow = vec![0x7E];
        overflow.extend(std::iter::repeat(0x41u8).take(SDLP_MAX_FRAME_LEN + 25));
        overflow.push(0x7E);
        events.clear();
        dec.feed_bytes_ref(&overflow, |r| events.push(r.map(SdlpFrameRef::to_owned)));
        assert_eq!(events, vec![Err(SdlpError::FrameOverflow)]);
        assert_eq!(dec.stats().overflow_errors, 1);

        // 6. Immediately following valid frame decodes cleanly after all error conditions.
        let good = encode_sdlp_frame(0x05, 0, 9, &[0x01, 0x82, 0x03, 0xE8]).unwrap();
        let decoded = dec.push_bytes(&good);
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].seq, 9);
        assert_eq!(dec.stats().frames_ok, 1);
    }

    #[test]
    fn max_1024_byte_frame_boundary_roundtrips_cleanly() {
        let max_payload = vec![0x7Eu8; SDLP_MAX_PAYLOAD_LEN];
        assert!(matches!(
            encode_sdlp_frame(0x02, 0, 0, &vec![0u8; SDLP_MAX_PAYLOAD_LEN + 1]),
            Err(SdlpError::PayloadTooLarge(1018))
        ));

        let wire = encode_sdlp_frame(0x02, 0, 42, &max_payload).expect("1017 B payload fits");
        let mut dec = SdlpDecoder::new();
        let frames = dec.push_bytes(&wire);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].payload.len(), SDLP_MAX_PAYLOAD_LEN);
        assert_eq!(frames[0].payload, max_payload);
    }

    #[test]
    fn rds_tmc_0x01_end_to_end_through_sdlp_decoder_and_core_engine() {
        let mk_ps = |pi: u16, pty: u8, seg: u8, c0: u8, c1: u8| RdsRawGroup {
            block_a: pi,
            block_b: ((pty as u16 & 0x1F) << 5) | (seg as u16 & 0x03),
            block_c: 0,
            block_d: u16::from_be_bytes([c0, c1]),
        };
        let mk_rt_2a = |pi: u16, pty: u8, seg: u8, chunk: [u8; 4]| RdsRawGroup {
            block_a: pi,
            block_b: (2u16 << 12) | ((pty as u16 & 0x1F) << 5) | (seg as u16 & 0x0F),
            block_c: u16::from_be_bytes([chunk[0], chunk[1]]),
            block_d: u16::from_be_bytes([chunk[2], chunk[3]]),
        };
        let tmc_8a = RdsRawGroup {
            block_a: 0x54A1,
            block_b: (8u16 << 12) | (5u16 << 5) | 0x0001,
            block_c: 0x2010,
            block_d: 0x0408,
        };

        let groups = vec![
            mk_ps(0x54A1, 5, 0, b'K', b'E'),
            mk_ps(0x54A1, 5, 1, b'X', b'P'),
            mk_ps(0x54A1, 5, 2, b' ', b'F'),
            mk_ps(0x54A1, 5, 3, b'M', b' '),
            mk_rt_2a(0x54A1, 5, 0, *b"Seat"),
            mk_rt_2a(0x54A1, 5, 1, *b"tle "),
            mk_rt_2a(0x54A1, 5, 2, *b"90.3"),
            mk_rt_2a(0x54A1, 5, 3, [0x0D, b' ', b' ', b' ']),
            tmc_8a,
        ];
        let payload = encode_rds_tmc_payload([0x10, 0x20, 0x30, 0x40, 0x50], &groups).unwrap();
        let wire = encode_sdlp_frame(SDLP_MSG_RDS_TMC, 0x00, 0x11, &payload).unwrap();

        let mut dec = SdlpDecoder::new();
        let mut engine = MzdCoreEngine::new(
            EngineConfig {
                region: VehicleRegion::NorthAmerica,
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        let mut emitted = Vec::new();
        dec.feed_bytes_ref(&wire, |res| {
            let frame = res.expect("valid SDLP frame");
            match decode_sdlp_payload(frame).expect("valid 0x01 payload") {
                SdlpMessage::RdsTmc(tmc) => {
                    assert_eq!(tmc.header, [0x10, 0x20, 0x30, 0x40, 0x50]);
                    assert_eq!(tmc.group_count, 9);
                    let decoded_groups: Vec<RdsRawGroup> = tmc.groups().collect();
                    assert_eq!(decoded_groups, groups);
                    if let Some(evt) = engine.on_rds_groups(&decoded_groups) {
                        emitted.push(evt);
                    }
                }
                other => panic!("expected RdsTmc, got {other:?}"),
            }
        });

        assert_eq!(emitted.len(), 1, "burst should coalesce into one EvtTuner");
        match &emitted[0] {
            HalEvent::Tuner {
                station,
                radio_text,
                pty,
                ..
            } => {
                assert_eq!(station.as_deref(), Some("KEXP FM"));
                assert_eq!(radio_text.as_deref(), Some("Seattle 90.3"));
                assert_eq!(pty.as_deref(), Some("Rock"));
            }
            other => panic!("expected HalEvent::Tuner, got {other:?}"),
        }

        // Truncated 0x01 frame (group_count says 2, only 1 group present) MUST fail closed!
        let bad_payload = [0, 0, 0, 0, 0, 2, 0x12, 0x34, 0x00, 0x00, 0, 0, 0, 0];
        let bad_frame = SdlpFrameRef {
            msg_id: SDLP_MSG_RDS_TMC,
            flags: 0,
            seq: 1,
            payload: &bad_payload,
        };
        assert_eq!(
            decode_sdlp_payload(bad_frame),
            Err(SdlpPayloadError::LengthMismatch {
                msg_id: SDLP_MSG_RDS_TMC,
                expected: 22,
                actual: 14,
            })
        );
    }

    #[test]
    fn hd_radio_basic_sis_tune_status_vics_and_dsqm_decode_cleanly() {
        // 1. HD Main Tuner (0x02) BasicSIS (hd_msg_id = 8) with 2 TLVs: Type 1 + Type 0 (Station ID).
        let mut sis_data = vec![0u8; 10];
        sis_data[9] = 2; // param_count = 2
                         // TLV 0: param_type = 1, status = 0, len = 4, value = b"KEXP"
        sis_data.extend_from_slice(&[1, 0, 4, b'K', b'E', b'X', b'P']);
        // TLV 1: param_type = 0 (Station ID), status = 0, len = 4, value = 0x01020304
        sis_data.extend_from_slice(&[0, 0, 4, 0x01, 0x02, 0x03, 0x04]);

        let mut hd_payload = vec![8u8, 0x00, 0x01, 0x02];
        hd_payload.extend_from_slice(&(sis_data.len() as u16).to_be_bytes());
        hd_payload.extend_from_slice(&sis_data);

        let wire = encode_sdlp_frame(SDLP_MSG_HD_MAIN_TUNER, 0, 3, &hd_payload).unwrap();
        let mut dec = SdlpDecoder::new();
        let frames = dec.push_bytes(&wire);
        let SdlpMessage::HdRadio(hd) = decode_sdlp_payload(frames[0].as_ref()).unwrap() else {
            panic!("expected HdRadio");
        };
        assert_eq!(hd.tuner, HdTunerId::Main);
        assert_eq!(hd.sub_kind, HdSubKind::BasicSis);
        let sis = hd.parse_basic_sis().expect("valid BasicSIS");
        assert_eq!(sis.param_count, 2);
        assert_eq!(sis.station_id, Some(0x0102_0304));
        let tlvs: Vec<_> = sis.tlvs().collect();
        assert_eq!(tlvs.len(), 2);
        assert_eq!(tlvs[0].param_type, 1);
        assert_eq!(tlvs[0].value, b"KEXP");
        assert_eq!(tlvs[1].param_type, 0);

        // Malformed BasicSIS TLV length exceeding slice fails closed (None).
        let mut bad_sis = vec![0u8; 10];
        bad_sis[9] = 1;
        bad_sis.extend_from_slice(&[0, 0, 20, 0x01, 0x02]);
        let mut bad_hd_payload = vec![8u8, 0, 0, 0];
        bad_hd_payload.extend_from_slice(&(bad_sis.len() as u16).to_be_bytes());
        bad_hd_payload.extend_from_slice(&bad_sis);
        let bad_hd_ref = SdlpFrameRef {
            msg_id: SDLP_MSG_HD_SUB_TUNER,
            flags: 0,
            seq: 4,
            payload: &bad_hd_payload,
        };
        let SdlpMessage::HdRadio(bad_hd) = decode_sdlp_payload(bad_hd_ref).unwrap() else {
            panic!("expected HdRadio");
        };
        assert_eq!(bad_hd.tuner, HdTunerId::Sub);
        assert_eq!(bad_hd.parse_basic_sis(), None);

        // 2. HD Sub-Tuner (0x03) TuneGetStatus (hd_msg_id = 9) mode 0 (offset 19) & mode 2 (offset 6).
        let mut tgs_data = vec![0u8; 20];
        tgs_data[1] = 0;
        tgs_data[19] = 0x5A;
        let mut tgs_payload = vec![9u8, 0, 0, 0];
        tgs_payload.extend_from_slice(&(tgs_data.len() as u16).to_be_bytes());
        tgs_payload.extend_from_slice(&tgs_data);
        let tgs_ref = SdlpFrameRef {
            msg_id: SDLP_MSG_HD_SUB_TUNER,
            flags: 0,
            seq: 5,
            payload: &tgs_payload,
        };
        let SdlpMessage::HdRadio(tgs) = decode_sdlp_payload(tgs_ref).unwrap() else {
            panic!("expected HdRadio");
        };
        assert_eq!(
            tgs.parse_tune_get_status(),
            Some(HdTuneStatus {
                mode: 0,
                sub_status: Some(0x5A)
            })
        );

        // 3. Japan FM VICS (0x04).
        let vics_wire = encode_sdlp_frame(
            SDLP_MSG_JAPAN_VICS,
            0,
            6,
            &[0x01, 0x02, 0x00, 0x03, 0xAA, 0xBB, 0xCC],
        )
        .unwrap();
        let vics_frames = dec.push_bytes(&vics_wire);
        assert_eq!(
            decode_sdlp_payload(vics_frames[0].as_ref()).unwrap(),
            SdlpMessage::JapanVics(SdlpVicsMessage {
                header_b0: 0x01,
                header_b1: 0x02,
                declared_len: 3,
                body: &[0xAA, 0xBB, 0xCC],
            })
        );

        // 4. HD Radio DSQM (0x05): channel = bits [6:0], flag_msb = bit [7], dsqm = BE16.
        let dsqm_wire =
            encode_sdlp_frame(SDLP_MSG_HD_DSQM, 0, 7, &[0x01, 0x83, 0x12, 0x34]).unwrap();
        let dsqm_frames = dec.push_bytes(&dsqm_wire);
        assert_eq!(
            decode_sdlp_payload(dsqm_frames[0].as_ref()).unwrap(),
            SdlpMessage::HdDsqm(SdlpDsqmMessage {
                status: 0x01,
                channel: 3,
                flag_msb: true,
                dsqm: 0x1234,
            })
        );
    }

    #[test]
    fn deterministic_fuzz_stream_never_panics_and_resyncs_cleanly() {
        let mut dec = SdlpDecoder::new();
        let mut state: u32 = 0x5EED_1234;
        for _ in 0..8192 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let b = match (state >> 24) as u8 {
                0..=25 => SDLP_FRAME_SEP,
                26..=51 => SDLP_FRAME_ESC,
                other => other,
            };
            dec.feed_byte_ref(b, |res| {
                if let Ok(frame) = res {
                    let _ = decode_sdlp_payload(frame);
                }
            });
        }

        // Send a separator followed by a valid frame; decoder must resync immediately.
        let mut recovery = vec![SDLP_FRAME_SEP];
        recovery.extend(
            encode_sdlp_frame(SDLP_MSG_HD_DSQM, 0, 0xFE, &[0x00, 0x01, 0x00, 0x2A]).unwrap(),
        );
        let frames = dec.push_bytes(&recovery);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].msg_id, SDLP_MSG_HD_DSQM);
        assert_eq!(frames[0].seq, 0xFE);
    }
}
