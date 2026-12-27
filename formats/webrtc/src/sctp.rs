//! Pure Sans-I/O RFC 9260 / RFC 3758 SCTP packet wire syntax, CRC-32C, and `WireInspect`.

use std::borrow::Cow;

use thiserror::Error;
use tokio_util::bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireCodecError,
    WireDecode, WireEncode, WireInspect, WireSchema,
};

pub const SCTP_COMMON_HEADER_LEN: usize = 12;
pub const MAX_SCTP_CHUNKS: usize = 32;
pub const MAX_SCTP_INIT_PARAMS: usize = 16;
pub const MAX_SCTP_GAP_BLOCKS: usize = 64;
pub const MAX_SCTP_DUP_TSNS: usize = 64;
pub const MAX_SCTP_FWD_STREAMS: usize = 64;

pub const SCTP_CHUNK_DATA: u8 = 0;
pub const SCTP_CHUNK_INIT: u8 = 1;
pub const SCTP_CHUNK_INIT_ACK: u8 = 2;
pub const SCTP_CHUNK_SACK: u8 = 3;
pub const SCTP_CHUNK_HEARTBEAT: u8 = 4;
pub const SCTP_CHUNK_HEARTBEAT_ACK: u8 = 5;
pub const SCTP_CHUNK_ABORT: u8 = 6;
pub const SCTP_CHUNK_SHUTDOWN: u8 = 7;
pub const SCTP_CHUNK_SHUTDOWN_ACK: u8 = 8;
pub const SCTP_CHUNK_ERROR: u8 = 9;
pub const SCTP_CHUNK_COOKIE_ECHO: u8 = 10;
pub const SCTP_CHUNK_COOKIE_ACK: u8 = 11;
pub const SCTP_CHUNK_RECONFIG: u8 = 130;
pub const SCTP_CHUNK_FORWARD_TSN: u8 = 192;

pub const SCTP_PARAM_STATE_COOKIE: u16 = 0x0007;
pub const SCTP_PARAM_FORWARD_TSN_SUPPORTED: u16 = 0xC000;

pub type SctpResult<T> = Result<T, SctpError>;

#[derive(Debug, Error)]
pub enum SctpError {
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid SCTP chunk: {0}")]
    InvalidChunk(&'static str),
    #[error("invalid SCTP parameter: {0}")]
    InvalidParam(&'static str),
    #[error("SCTP chunk count exceeds limit ({limit})")]
    TooManyChunks { limit: usize },
    #[error("SCTP parameter/block count exceeds limit ({limit})")]
    CountLimit { limit: usize },
    #[error("SCTP initiate tag must be non-zero")]
    ZeroInitiateTag,
    #[error("SCTP stream count must be non-zero")]
    ZeroStreamCount,
    #[error("SCTP chunk length {actual} is smaller than minimum {min}")]
    ChunkTooShort { actual: usize, min: usize },
}

/// Pure-Rust Castagnoli CRC-32C (RFC 9260 Appendix B, reflected polynomial `0x82F63B78`).
pub fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0x82F6_3B78 & mask);
        }
    }
    !crc
}

/// Compute SCTP packet CRC-32C over `raw` with checksum bytes `8..12` treated as zero.
pub fn compute_sctp_crc32c(raw: &[u8]) -> u32 {
    let mut crc = !0u32;
    for (i, &b) in raw.iter().enumerate() {
        let byte = if (8..12).contains(&i) { 0 } else { b };
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0x82F6_3B78 & mask);
        }
    }
    !crc
}

/// Redacted wrapper for SCTP state cookies so raw secret MAC bytes never leak in logs or Inspect trees.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedCookie(pub Bytes);

impl std::fmt::Debug for RedactedCookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<cookie {} bytes>", self.0.len())
    }
}

impl InspectLabel for RedactedCookie {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(format!("<cookie {}B>", self.0.len())))
    }
}

/// Optional TLV parameter carried within an INIT or INIT ACK chunk.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_init_param", variant_scopes, spec = media_standards::RFC9260, syntax = "3.3.2")]
pub enum SctpInitParam {
    /// State cookie parameter echoing association state for verification.
    StateCookie(RedactedCookie),
    /// Parameter advertising support for partial reliability FORWARD-TSN chunks.
    #[wire(reference(spec = media_standards::RFC3758, role = syntax, clause = "3.3.1"))]
    ForwardTsnSupported,
    /// Unrecognized optional TLV parameter retained with its type code and value bytes.
    Unknown {
        #[wire(hex)]
        param_type: u16,
        value: Bytes,
    },
}

/// Raw TLV envelope for an SCTP optional parameter.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_init_param_raw", spec = media_standards::RFC9260, syntax = "3.2.1")]
#[wire_transient(
    padding,
    doc = "Zero-byte padding aligning the parameter to a 4-byte boundary."
)]
struct SctpInitParamRaw {
    /// Parameter type identifier.
    #[wire(hex)]
    param_type: u16,
    /// Total parameter length in bytes including the 4-byte type and length header.
    length: u16,
    /// Parameter value bytes excluding trailing alignment padding.
    value: Bytes,
}

impl SctpInitParam {
    fn param_type(&self) -> u16 {
        match self {
            Self::StateCookie(_) => SCTP_PARAM_STATE_COOKIE,
            Self::ForwardTsnSupported => SCTP_PARAM_FORWARD_TSN_SUPPORTED,
            Self::Unknown { param_type, .. } => *param_type,
        }
    }

    fn value_bytes(&self) -> &[u8] {
        match self {
            Self::StateCookie(c) => &c.0,
            Self::ForwardTsnSupported => &[],
            Self::Unknown { value, .. } => value,
        }
    }

    fn encode_to(&self, w: &mut ByteWriter<'_>) -> SctpResult<()> {
        let val = self.value_bytes();
        let len = 4usize
            .checked_add(val.len())
            .filter(|&l| l <= usize::from(u16::MAX))
            .ok_or(SctpError::InvalidParam("parameter exceeds 65535 bytes"))?;
        w.write_u16_be(self.param_type());
        w.write_u16_be(len as u16);
        w.write_slice(val);
        let pad = (4 - (len % 4)) % 4;
        for _ in 0..pad {
            w.write_u8(0);
        }
        Ok(())
    }

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SctpResult<Self> {
        let f = SctpInitParamRaw::F;
        let param_type = cursor.u16_be(f.param_type)?;
        let length = cursor.try_map_u16_be(f.length, |l| {
            if l < 4 {
                Err(SctpError::InvalidParam("parameter length < 4"))
            } else {
                Ok(l)
            }
        })?;
        let val_len = usize::from(length) - 4;
        let value = cursor.bytes(f.value, val_len)?;
        let pad = (4 - (usize::from(length) % 4)) % 4;
        if pad > 0 && cursor.remaining() > 0 {
            let take = pad.min(cursor.remaining());
            let _ = cursor.bytes(f.padding, take)?;
        }
        Ok(match param_type {
            SCTP_PARAM_STATE_COOKIE => Self::StateCookie(RedactedCookie(value)),
            SCTP_PARAM_FORWARD_TSN_SUPPORTED => Self::ForwardTsnSupported,
            other => Self::Unknown {
                param_type: other,
                value,
            },
        })
    }
}

/// SCTP DATA chunk carrying user payload bytes for one stream.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_data_chunk", spec = media_standards::RFC9260, syntax = "3.3.1")]
#[wire_scope(
    flags_byte,
    doc = "Chunk flags byte containing reserved bits and U, B, and E flags."
)]
#[wire_transient(
    reserved_flags,
    doc = "Reserved upper five flag bits in the DATA chunk header."
)]
pub struct SctpDataChunk {
    /// Unordered delivery flag allowing delivery without stream sequence ordering.
    pub unordered: bool,
    /// Beginning fragment flag marking the first fragment of a user message.
    pub beginning: bool,
    /// Ending fragment flag marking the last fragment of a user message.
    pub ending: bool,
    /// Transmission sequence number uniquely identifying this DATA chunk.
    pub tsn: u32,
    /// Stream identifier to which the user data belongs.
    pub stream_id: u16,
    /// Stream sequence number ordering messages within the stream.
    pub stream_seq: u16,
    /// Payload protocol identifier passed transparently to upper layers.
    pub ppid: u32,
    /// User payload bytes carried by this DATA chunk fragment.
    pub user_data: Bytes,
}

/// SCTP INIT or INIT ACK chunk body establishing an association.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_init_chunk", spec = media_standards::RFC9260, syntax = "3.3.2")]
pub struct SctpInitChunk {
    /// Verification tag value the peer must place in outgoing packets for this association.
    #[wire(hex)]
    pub initiate_tag: u32,
    /// Advertised receiver window credit in bytes.
    pub a_rwnd: u32,
    /// Number of outbound streams requested by the sender.
    pub num_outbound_streams: u16,
    /// Maximum number of inbound streams the sender supports.
    pub num_inbound_streams: u16,
    /// Initial transmission sequence number chosen by the sender.
    pub initial_tsn: u32,
    /// Optional TLV parameters attached to the INIT or INIT ACK chunk.
    pub params: Vec<SctpInitParam>,
}

/// Contiguous acknowledged TSN range encoded as offsets from the cumulative TSN ack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_gap_ack_block", spec = media_standards::RFC9260, syntax = "3.3.4")]
pub struct SctpGapAckBlock {
    /// Starting offset relative to cumulative TSN ack for acknowledged chunks.
    pub start_offset: u16,
    /// Ending offset relative to cumulative TSN ack for acknowledged chunks.
    pub end_offset: u16,
}

/// SCTP SACK chunk acknowledging received DATA chunks and reporting gaps or duplicates.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_sack_chunk", spec = media_standards::RFC9260, syntax = "3.3.4")]
#[wire_transient(
    num_gap_blocks,
    doc = "Number of Gap Ack Block entries following the fixed header."
)]
#[wire_transient(
    num_dup_tsns,
    doc = "Number of duplicate TSN entries following the Gap Ack Blocks."
)]
pub struct SctpSackChunk {
    /// Highest TSN up to which all preceding chunks have been received.
    pub cum_tsn_ack: u32,
    /// Updated advertised receiver window credit in bytes.
    pub a_rwnd: u32,
    /// Out-of-order acknowledged TSN ranges relative to cumulative TSN ack.
    pub gap_ack_blocks: Vec<SctpGapAckBlock>,
    /// TSNs received more than once since the previous SACK.
    pub dup_tsns: Vec<u32>,
}

/// Per-stream sequence advancement entry inside a FORWARD-TSN chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_forward_tsn_stream", spec = media_standards::RFC3758, syntax = "3.2")]
pub struct SctpForwardTsnStream {
    /// Stream identifier affected by the cumulative TSN advancement.
    pub stream_id: u16,
    /// New highest stream sequence number for skipped ordered messages.
    pub stream_seq: u16,
}

/// Partial reliability FORWARD-TSN chunk advancing the receiver cumulative TSN.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_forward_tsn_chunk", spec = media_standards::RFC3758, syntax = "3.2")]
pub struct SctpForwardTsnChunk {
    /// New cumulative TSN replacing abandoned messages.
    pub new_cum_tsn: u32,
    /// Stream and sequence pairs impacted by abandoned ordered messages.
    pub streams: Vec<SctpForwardTsnStream>,
}

/// SCTP chunk discriminated by chunk type.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_chunk", variant_scopes, spec = media_standards::RFC9260, syntax = "3.2")]
pub enum SctpChunk {
    /// Payload data chunk carrying upper-layer message bytes.
    #[wire(reference(spec = media_standards::RFC9260, role = syntax, clause = "3.3.1"))]
    Data(SctpDataChunk),
    /// Initiation chunk starting an SCTP association.
    #[wire(reference(spec = media_standards::RFC9260, role = syntax, clause = "3.3.2"))]
    Init(SctpInitChunk),
    /// Initiation acknowledgement chunk completing the second handshake step.
    #[wire(reference(spec = media_standards::RFC9260, role = syntax, clause = "3.3.3"))]
    InitAck(SctpInitChunk),
    /// Selective acknowledgement chunk confirming received TSNs.
    #[wire(reference(spec = media_standards::RFC9260, role = syntax, clause = "3.3.4"))]
    Sack(SctpSackChunk),
    /// Heartbeat probe chunk checking peer reachability.
    #[wire(reference(spec = media_standards::RFC9260, role = syntax, clause = "3.3.5"))]
    Heartbeat(Bytes),
    /// Heartbeat acknowledgement chunk echoing probe information.
    #[wire(reference(spec = media_standards::RFC9260, role = syntax, clause = "3.3.6"))]
    HeartbeatAck(Bytes),
    /// Abort chunk terminating the association immediately.
    #[wire(reference(spec = media_standards::RFC9260, role = syntax, clause = "3.3.7"))]
    Abort(Bytes),
    /// Shutdown chunk initiating graceful association termination.
    #[wire(reference(spec = media_standards::RFC9260, role = syntax, clause = "3.3.8"))]
    Shutdown { cum_tsn_ack: u32 },
    /// Shutdown acknowledgement chunk confirming graceful termination.
    #[wire(reference(spec = media_standards::RFC9260, role = syntax, clause = "3.3.9"))]
    ShutdownAck,
    /// Operational error chunk carrying error cause parameters.
    #[wire(reference(spec = media_standards::RFC9260, role = syntax, clause = "3.3.10"))]
    Error(Bytes),
    /// Cookie echo chunk returning the state cookie to the peer.
    #[wire(reference(spec = media_standards::RFC9260, role = syntax, clause = "3.3.11"))]
    CookieEcho(RedactedCookie),
    /// Cookie acknowledgement chunk confirming association establishment.
    #[wire(reference(spec = media_standards::RFC9260, role = syntax, clause = "3.3.12"))]
    CookieAck,
    /// Stream reconfiguration chunk payload.
    Reconfig(Bytes),
    /// Partial reliability forward cumulative TSN chunk.
    #[wire(reference(spec = media_standards::RFC3758, role = syntax, clause = "3.2"))]
    ForwardTsn(SctpForwardTsnChunk),
    /// Unrecognized chunk type preserved with raw flags and body bytes.
    Unknown {
        chunk_type: u8,
        flags: u8,
        value: Bytes,
    },
}

/// SCTP SHUTDOWN chunk payload carrying cumulative TSN acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_shutdown_chunk", spec = media_standards::RFC9260, syntax = "3.3.8")]
struct SctpShutdownChunk {
    /// Highest TSN up to which all preceding chunks have been received.
    cum_tsn_ack: u32,
}

/// Generic SCTP chunk header and body framing.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_chunk_frame", spec = media_standards::RFC9260, syntax = "3.2")]
#[wire_transient(
    padding,
    doc = "Zero-byte padding aligning the chunk to a 4-byte boundary."
)]
struct SctpChunkFrame {
    /// Chunk type identifier.
    chunk_type: u8,
    /// Chunk-specific flag bits.
    flags: u8,
    /// Total chunk length in bytes including the 4-byte header and excluding padding.
    length: u16,
    /// Chunk value bytes bounded by the declared chunk length.
    body: Bytes,
}

impl SctpChunk {
    /// RFC 9260 §§3.3.10.1, 6.5. The cause value is the SID followed by 16 reserved bits.
    pub fn invalid_stream_error(stream_id: u16) -> Self {
        const INVALID_STREAM_IDENTIFIER: u16 = 1;
        Self::Error(Self::fixed_cause(
            INVALID_STREAM_IDENTIFIER,
            u32::from(stream_id) << 16,
        ))
    }

    /// RFC 9260 §§3.3.10.9, 6.2. A DATA without user bytes aborts the association.
    pub fn no_user_data_abort(tsn: u32) -> Self {
        const NO_USER_DATA: u16 = 9;
        Self::Abort(Self::fixed_cause(NO_USER_DATA, tsn))
    }

    fn fixed_cause(code: u16, value: u32) -> Bytes {
        const CAUSE_LENGTH: u16 = 8;
        let mut buf = BytesMut::with_capacity(usize::from(CAUSE_LENGTH));
        let mut writer = ByteWriter::new(&mut buf);
        writer.write_u16_be(code);
        writer.write_u16_be(CAUSE_LENGTH);
        writer.write_u32_be(value);
        buf.freeze()
    }

    fn type_and_flags(&self) -> (u8, u8) {
        match self {
            Self::Data(d) => {
                let flags = (u8::from(d.unordered) << 2)
                    | (u8::from(d.beginning) << 1)
                    | u8::from(d.ending);
                (SCTP_CHUNK_DATA, flags)
            }
            Self::Init(_) => (SCTP_CHUNK_INIT, 0),
            Self::InitAck(_) => (SCTP_CHUNK_INIT_ACK, 0),
            Self::Sack(_) => (SCTP_CHUNK_SACK, 0),
            Self::Heartbeat(_) => (SCTP_CHUNK_HEARTBEAT, 0),
            Self::HeartbeatAck(_) => (SCTP_CHUNK_HEARTBEAT_ACK, 0),
            Self::Abort(_) => (SCTP_CHUNK_ABORT, 0),
            Self::Shutdown { .. } => (SCTP_CHUNK_SHUTDOWN, 0),
            Self::ShutdownAck => (SCTP_CHUNK_SHUTDOWN_ACK, 0),
            Self::Error(_) => (SCTP_CHUNK_ERROR, 0),
            Self::CookieEcho(_) => (SCTP_CHUNK_COOKIE_ECHO, 0),
            Self::CookieAck => (SCTP_CHUNK_COOKIE_ACK, 0),
            Self::Reconfig(_) => (SCTP_CHUNK_RECONFIG, 0),
            Self::ForwardTsn(_) => (SCTP_CHUNK_FORWARD_TSN, 0),
            Self::Unknown {
                chunk_type, flags, ..
            } => (*chunk_type, *flags),
        }
    }

    fn encode_to(&self, w: &mut ByteWriter<'_>) -> SctpResult<()> {
        let mut body = BytesMut::new();
        let mut bw = ByteWriter::new(&mut body);
        match self {
            Self::Data(d) => {
                bw.write_u32_be(d.tsn);
                bw.write_u16_be(d.stream_id);
                bw.write_u16_be(d.stream_seq);
                bw.write_u32_be(d.ppid);
                bw.write_slice(&d.user_data);
            }
            Self::Init(i) | Self::InitAck(i) => {
                if i.initiate_tag == 0 {
                    return Err(SctpError::ZeroInitiateTag);
                }
                if i.num_outbound_streams == 0 || i.num_inbound_streams == 0 {
                    return Err(SctpError::ZeroStreamCount);
                }
                bw.write_u32_be(i.initiate_tag);
                bw.write_u32_be(i.a_rwnd);
                bw.write_u16_be(i.num_outbound_streams);
                bw.write_u16_be(i.num_inbound_streams);
                bw.write_u32_be(i.initial_tsn);
                for p in &i.params {
                    p.encode_to(&mut bw)?;
                }
            }
            Self::Sack(s) => {
                if s.gap_ack_blocks.len() > MAX_SCTP_GAP_BLOCKS {
                    return Err(SctpError::CountLimit {
                        limit: MAX_SCTP_GAP_BLOCKS,
                    });
                }
                if s.dup_tsns.len() > MAX_SCTP_DUP_TSNS {
                    return Err(SctpError::CountLimit {
                        limit: MAX_SCTP_DUP_TSNS,
                    });
                }
                bw.write_u32_be(s.cum_tsn_ack);
                bw.write_u32_be(s.a_rwnd);
                bw.write_u16_be(s.gap_ack_blocks.len() as u16);
                bw.write_u16_be(s.dup_tsns.len() as u16);
                for g in &s.gap_ack_blocks {
                    bw.write_u16_be(g.start_offset);
                    bw.write_u16_be(g.end_offset);
                }
                for d in &s.dup_tsns {
                    bw.write_u32_be(*d);
                }
            }
            Self::Heartbeat(b)
            | Self::HeartbeatAck(b)
            | Self::Abort(b)
            | Self::Error(b)
            | Self::Reconfig(b)
            | Self::Unknown { value: b, .. } => {
                bw.write_slice(b);
            }
            Self::Shutdown { cum_tsn_ack } => bw.write_u32_be(*cum_tsn_ack),
            Self::ShutdownAck | Self::CookieAck => {}
            Self::CookieEcho(c) => bw.write_slice(&c.0),
            Self::ForwardTsn(f) => {
                if f.streams.len() > MAX_SCTP_FWD_STREAMS {
                    return Err(SctpError::CountLimit {
                        limit: MAX_SCTP_FWD_STREAMS,
                    });
                }
                bw.write_u32_be(f.new_cum_tsn);
                for s in &f.streams {
                    bw.write_u16_be(s.stream_id);
                    bw.write_u16_be(s.stream_seq);
                }
            }
        }
        let total_len = 4usize
            .checked_add(body.len())
            .filter(|&l| l <= usize::from(u16::MAX))
            .ok_or(SctpError::InvalidChunk("chunk exceeds 65535 bytes"))?;
        let (chunk_type, flags) = self.type_and_flags();
        w.write_u8(chunk_type);
        w.write_u8(flags);
        w.write_u16_be(total_len as u16);
        w.write_slice(&body);
        let pad = (4 - (total_len % 4)) % 4;
        for _ in 0..pad {
            w.write_u8(0);
        }
        Ok(())
    }

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SctpResult<Self> {
        let f = SctpChunkFrame::F;
        let chunk_type = cursor.u8(f.chunk_type)?;
        let (raw_flags, flags_snapshot) = if chunk_type == SCTP_CHUNK_DATA {
            let snap = cursor.msb_fields::<1, _, _, _, _>(SctpDataChunk::F.flags_byte, |bc| {
                let r = bc.u8_bits(SctpDataChunk::F.reserved_flags, 5)?;
                let u = bc.bit(SctpDataChunk::F.unordered)?;
                let b = bc.bit(SctpDataChunk::F.beginning)?;
                let e = bc.bit(SctpDataChunk::F.ending)?;
                Ok::<_, SctpError>((r, u, b, e))
            })?;
            let byte = (snap.0 << 3)
                | (u8::from(snap.1) << 2)
                | (u8::from(snap.2) << 1)
                | u8::from(snap.3);
            (byte, (snap.1, snap.2, snap.3))
        } else {
            let byte = cursor.u8(f.flags)?;
            (byte, (false, false, false))
        };
        let length = cursor.try_map_u16_be(f.length, |l| {
            if l < 4 {
                Err(SctpError::ChunkTooShort {
                    actual: usize::from(l),
                    min: 4,
                })
            } else {
                Ok(l)
            }
        })?;
        let body_len = usize::from(length) - 4;
        let chunk = cursor.sub_bytes(f.body, body_len, |sub| {
            let res = match chunk_type {
                SCTP_CHUNK_DATA => {
                    if body_len < 12 {
                        return Err(SctpError::ChunkTooShort {
                            actual: usize::from(length),
                            min: 16,
                        });
                    }
                    let df = SctpDataChunk::F;
                    let tsn = sub.u32_be(df.tsn)?;
                    let stream_id = sub.u16_be(df.stream_id)?;
                    let stream_seq = sub.u16_be(df.stream_seq)?;
                    let ppid = sub.u32_be(df.ppid)?;
                    let data_len = sub.remaining();
                    let user_data = sub.bytes(df.user_data, data_len)?;
                    SctpChunk::Data(SctpDataChunk {
                        unordered: flags_snapshot.0,
                        beginning: flags_snapshot.1,
                        ending: flags_snapshot.2,
                        tsn,
                        stream_id,
                        stream_seq,
                        ppid,
                        user_data,
                    })
                }
                SCTP_CHUNK_INIT | SCTP_CHUNK_INIT_ACK => {
                    if body_len < 16 {
                        return Err(SctpError::ChunkTooShort {
                            actual: usize::from(length),
                            min: 20,
                        });
                    }
                    let ic = SctpInitChunk::F;
                    let initiate_tag = sub.try_map_u32_be(ic.initiate_tag, |v| {
                        if v == 0 {
                            Err(SctpError::ZeroInitiateTag)
                        } else {
                            Ok(v)
                        }
                    })?;
                    let a_rwnd = sub.u32_be(ic.a_rwnd)?;
                    let num_outbound_streams =
                        sub.try_map_u16_be(ic.num_outbound_streams, |v| {
                            if v == 0 {
                                Err(SctpError::ZeroStreamCount)
                            } else {
                                Ok(v)
                            }
                        })?;
                    let num_inbound_streams = sub.try_map_u16_be(ic.num_inbound_streams, |v| {
                        if v == 0 {
                            Err(SctpError::ZeroStreamCount)
                        } else {
                            Ok(v)
                        }
                    })?;
                    let initial_tsn = sub.u32_be(ic.initial_tsn)?;
                    let mut params = Vec::new();
                    let mut idx = 0u32;
                    while sub.remaining() > 0 {
                        if idx as usize >= MAX_SCTP_INIT_PARAMS {
                            return Err(SctpError::CountLimit {
                                limit: MAX_SCTP_INIT_PARAMS,
                            });
                        }
                        let p = sub.scope_indexed(ic.params, idx, SctpInitParam::decode_wire)?;
                        params.push(p);
                        idx += 1;
                    }
                    let init = SctpInitChunk {
                        initiate_tag,
                        a_rwnd,
                        num_outbound_streams,
                        num_inbound_streams,
                        initial_tsn,
                        params,
                    };
                    if chunk_type == SCTP_CHUNK_INIT {
                        SctpChunk::Init(init)
                    } else {
                        SctpChunk::InitAck(init)
                    }
                }
                SCTP_CHUNK_SACK => {
                    if body_len < 12 {
                        return Err(SctpError::ChunkTooShort {
                            actual: usize::from(length),
                            min: 16,
                        });
                    }
                    let sf = SctpSackChunk::F;
                    let cum_tsn_ack = sub.u32_be(sf.cum_tsn_ack)?;
                    let a_rwnd = sub.u32_be(sf.a_rwnd)?;
                    let num_gap = sub.try_map_u16_be(sf.num_gap_blocks, |n| {
                        if usize::from(n) > MAX_SCTP_GAP_BLOCKS {
                            Err(SctpError::CountLimit {
                                limit: MAX_SCTP_GAP_BLOCKS,
                            })
                        } else {
                            Ok(usize::from(n))
                        }
                    })?;
                    let num_dup = sub.try_map_u16_be(sf.num_dup_tsns, |n| {
                        if usize::from(n) > MAX_SCTP_DUP_TSNS {
                            Err(SctpError::CountLimit {
                                limit: MAX_SCTP_DUP_TSNS,
                            })
                        } else {
                            Ok(usize::from(n))
                        }
                    })?;
                    let needed = num_gap
                        .saturating_mul(4)
                        .saturating_add(num_dup.saturating_mul(4));
                    if sub.remaining() < needed {
                        return Err(SctpError::ChunkTooShort {
                            actual: usize::from(length),
                            min: 16 + needed,
                        });
                    }
                    let mut gap_ack_blocks = Vec::with_capacity(num_gap);
                    for i in 0..num_gap {
                        let g = sub.scope_indexed(sf.gap_ack_blocks, i as u32, |gc| {
                            Ok::<_, SctpError>(SctpGapAckBlock {
                                start_offset: gc.u16_be(SctpGapAckBlock::F.start_offset)?,
                                end_offset: gc.u16_be(SctpGapAckBlock::F.end_offset)?,
                            })
                        })?;
                        gap_ack_blocks.push(g);
                    }
                    let mut dup_tsns = Vec::with_capacity(num_dup);
                    for i in 0..num_dup {
                        let tsn =
                            sub.scope_indexed(sf.dup_tsns, i as u32, |dc| dc.u32_be(sf.dup_tsns))?;
                        dup_tsns.push(tsn);
                    }
                    if sub.remaining() != 0 {
                        return Err(SctpError::InvalidChunk(
                            "SACK chunk contains unexpected trailing bytes",
                        ));
                    }
                    SctpChunk::Sack(SctpSackChunk {
                        cum_tsn_ack,
                        a_rwnd,
                        gap_ack_blocks,
                        dup_tsns,
                    })
                }
                SCTP_CHUNK_HEARTBEAT => {
                    let n = sub.remaining();
                    SctpChunk::Heartbeat(sub.bytes(f.body, n)?)
                }
                SCTP_CHUNK_HEARTBEAT_ACK => {
                    let n = sub.remaining();
                    SctpChunk::HeartbeatAck(sub.bytes(f.body, n)?)
                }
                SCTP_CHUNK_ABORT => {
                    let n = sub.remaining();
                    SctpChunk::Abort(sub.bytes(f.body, n)?)
                }
                SCTP_CHUNK_SHUTDOWN => {
                    if body_len != 4 {
                        return Err(SctpError::InvalidChunk("SHUTDOWN length must be 8"));
                    }
                    SctpChunk::Shutdown {
                        cum_tsn_ack: sub.u32_be(SctpShutdownChunk::F.cum_tsn_ack)?,
                    }
                }
                SCTP_CHUNK_SHUTDOWN_ACK => {
                    if body_len != 0 {
                        return Err(SctpError::InvalidChunk("SHUTDOWN-ACK length must be 4"));
                    }
                    SctpChunk::ShutdownAck
                }
                SCTP_CHUNK_ERROR => {
                    let n = sub.remaining();
                    SctpChunk::Error(sub.bytes(f.body, n)?)
                }
                SCTP_CHUNK_COOKIE_ECHO => {
                    let n = sub.remaining();
                    SctpChunk::CookieEcho(RedactedCookie(sub.bytes(f.body, n)?))
                }
                SCTP_CHUNK_COOKIE_ACK => {
                    if body_len != 0 {
                        return Err(SctpError::InvalidChunk("COOKIE-ACK length must be 4"));
                    }
                    SctpChunk::CookieAck
                }
                SCTP_CHUNK_RECONFIG => {
                    let n = sub.remaining();
                    SctpChunk::Reconfig(sub.bytes(f.body, n)?)
                }
                SCTP_CHUNK_FORWARD_TSN => {
                    if body_len < 4 || !(body_len - 4).is_multiple_of(4) {
                        return Err(SctpError::InvalidChunk("invalid FORWARD-TSN length"));
                    }
                    let count = (body_len - 4) / 4;
                    if count > MAX_SCTP_FWD_STREAMS {
                        return Err(SctpError::CountLimit {
                            limit: MAX_SCTP_FWD_STREAMS,
                        });
                    }
                    let ff = SctpForwardTsnChunk::F;
                    let new_cum_tsn = sub.u32_be(ff.new_cum_tsn)?;
                    let mut streams = Vec::with_capacity(count);
                    for i in 0..count {
                        let s = sub.scope_indexed(ff.streams, i as u32, |sc| {
                            Ok::<_, SctpError>(SctpForwardTsnStream {
                                stream_id: sc.u16_be(SctpForwardTsnStream::F.stream_id)?,
                                stream_seq: sc.u16_be(SctpForwardTsnStream::F.stream_seq)?,
                            })
                        })?;
                        streams.push(s);
                    }
                    SctpChunk::ForwardTsn(SctpForwardTsnChunk {
                        new_cum_tsn,
                        streams,
                    })
                }
                other => {
                    let n = sub.remaining();
                    SctpChunk::Unknown {
                        chunk_type: other,
                        flags: raw_flags,
                        value: sub.bytes(f.body, n)?,
                    }
                }
            };
            Ok::<_, SctpError>(res)
        })?;
        let pad = (4 - (usize::from(length) % 4)) % 4;
        if pad > 0 && cursor.remaining() > 0 {
            let take = pad.min(cursor.remaining());
            let _ = cursor.bytes(f.padding, take)?;
        }
        Ok(chunk)
    }
}

/// SCTP packet consisting of the 12-byte common header and zero or more chunks.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_packet", spec = media_standards::RFC9260, syntax = "3.1")]
pub struct SctpPacket {
    /// SCTP source port number identifying the sending endpoint.
    pub src_port: u16,
    /// SCTP destination port number identifying the receiving endpoint.
    pub dst_port: u16,
    /// Association verification tag validating the packet belongs to the session.
    #[wire(hex)]
    pub verification_tag: u32,
    /// Little-endian Castagnoli CRC-32C checksum covering the entire SCTP packet.
    #[wire(hex)]
    pub checksum: u32,
    /// Sequence of SCTP chunks following the common header.
    pub chunks: Vec<SctpChunk>,
}

impl SctpPacket {
    pub fn verify_checksum(raw: &[u8]) -> bool {
        if raw.len() < SCTP_COMMON_HEADER_LEN {
            return false;
        }
        let wire_crc = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        compute_sctp_crc32c(raw) == wire_crc
    }

    pub fn encode_with_checksum(&self) -> SctpResult<Bytes> {
        let mut buf = BytesMut::with_capacity(64);
        self.encode(&mut ByteWriter::new(&mut buf))?;
        let crc = compute_sctp_crc32c(&buf);
        buf[8..12].copy_from_slice(&crc.to_le_bytes());
        Ok(buf.freeze())
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SctpResult<Self> {
        let f = Self::F;
        let src_port = cursor.u16_be(f.src_port)?;
        let dst_port = cursor.u16_be(f.dst_port)?;
        let verification_tag = cursor.u32_be(f.verification_tag)?;
        let checksum = cursor.u32_le(f.checksum)?;
        let mut chunks = Vec::new();
        let mut idx = 0u32;
        while cursor.remaining() > 0 {
            if idx as usize >= MAX_SCTP_CHUNKS {
                return Err(SctpError::TooManyChunks {
                    limit: MAX_SCTP_CHUNKS,
                });
            }
            let chunk = cursor.scope_indexed(f.chunks, idx, SctpChunk::decode_wire)?;
            chunks.push(chunk);
            idx += 1;
        }
        Ok(Self {
            src_port,
            dst_port,
            verification_tag,
            checksum,
            chunks,
        })
    }
}

impl WireInspect for SctpPacket {
    type Error = SctpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SctpResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for SctpPacket {
    type Error = SctpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> SctpResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SctpPacket {
    type Error = SctpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SctpResult<()> {
        writer.write_u16_be(self.src_port);
        writer.write_u16_be(self.dst_port);
        writer.write_u32_be(self.verification_tag);
        writer.write_u32_le(self.checksum);
        for chunk in &self.chunks {
            chunk.encode_to(writer)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sctp_inspect_preserves_unknown_flags_sack_dup_handle_shutdown_and_rejects_sack_tail() {
        let pkt = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: 0xAABB_CCDD,
            checksum: 0,
            chunks: vec![
                SctpChunk::Unknown {
                    chunk_type: 0x42,
                    flags: 0x5A,
                    value: Bytes::from_static(b"xyz"),
                },
                SctpChunk::Sack(SctpSackChunk {
                    cum_tsn_ack: 10,
                    a_rwnd: 65536,
                    gap_ack_blocks: vec![SctpGapAckBlock {
                        start_offset: 2,
                        end_offset: 3,
                    }],
                    dup_tsns: vec![12],
                }),
                SctpChunk::Shutdown { cum_tsn_ack: 9 },
            ],
        };
        let raw = pkt.encode_with_checksum().unwrap();
        let rep = SctpPacket::inspect_bytes(raw.clone());
        let parsed = rep.parsed.unwrap();
        assert_eq!(
            parsed.chunks[0],
            SctpChunk::Unknown {
                chunk_type: 0x42,
                flags: 0x5A,
                value: Bytes::from_static(b"xyz"),
            }
        );
        assert!(
            rep.tree
                .find_by_path("chunks[1].body.dup_tsns[0]")
                .is_some()
        );
        assert!(
            rep.tree
                .find_by_path("chunks[2].body.cum_tsn_ack")
                .is_some()
        );

        // SACK with unexpected trailing bytes inside declared length must be rejected.
        let mut bad_sack = vec![
            0x13,
            0x88,
            0x13,
            0x88,
            0x00,
            0x00,
            0x00,
            0x01,
            0x00,
            0x00,
            0x00,
            0x00,
            SCTP_CHUNK_SACK,
            0,
            0,
            20, // declares 16B body (4B extra!)
            0,
            0,
            0,
            1, // cum_tsn_ack
            0,
            1,
            0,
            0, // a_rwnd
            0,
            0,
            0,
            0, // num_gap=0, num_dup=0
            0xDE,
            0xAD,
            0xBE,
            0xEF, // trailing garbage
        ];
        let crc = compute_sctp_crc32c(&bad_sack);
        bad_sack[8..12].copy_from_slice(&crc.to_le_bytes());
        assert!(SctpPacket::decode_exact(Bytes::from(bad_sack.clone())).is_err());
        assert!(
            SctpPacket::inspect_bytes(Bytes::from(bad_sack))
                .parsed
                .is_err()
        );

        // Truncation parity on header/chunk prefix.
        let trunc = raw.slice(..16);
        assert!(SctpPacket::decode_exact(trunc.clone()).is_err());
        assert!(SctpPacket::inspect_bytes(trunc).parsed.is_err());
    }
}
