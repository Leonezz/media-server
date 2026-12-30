//! Pure Sans-I/O RFC 9260 / RFC 3758 SCTP packet wire syntax, CRC-32C, and `WireInspect`.

use std::borrow::Cow;

use bytes::{Buf, Bytes, BytesMut};
use thiserror::Error;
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

wire_codec::value_table! {
    SctpChunkType, "sctp.chunk_type", media_standards::IANA_SCTP_PARAMETERS, None,
    [
        (Exact(SCTP_CHUNK_DATA as u64), Assigned, "DATA", "Carries part or all of a user message."),
        (Exact(SCTP_CHUNK_INIT as u64), Assigned, "INIT", "Starts association setup."),
        (Exact(SCTP_CHUNK_INIT_ACK as u64), Assigned, "INIT ACK", "Acknowledges the initiation and supplies a cookie."),
        (Exact(SCTP_CHUNK_SACK as u64), Assigned, "SACK", "Reports received chunks and gaps."),
        (Exact(SCTP_CHUNK_HEARTBEAT as u64), Assigned, "HEARTBEAT", "Checks a path to a peer."),
        (Exact(SCTP_CHUNK_HEARTBEAT_ACK as u64), Assigned, "HEARTBEAT ACK", "Echoes the heartbeat to confirm reachability."),
        (Exact(SCTP_CHUNK_ABORT as u64), Assigned, "ABORT", "Ends an association immediately."),
        (Exact(SCTP_CHUNK_SHUTDOWN as u64), Assigned, "SHUTDOWN", "Starts graceful shutdown."),
        (Exact(SCTP_CHUNK_SHUTDOWN_ACK as u64), Assigned, "SHUTDOWN ACK", "Acknowledges graceful shutdown."),
        (Exact(SCTP_CHUNK_ERROR as u64), Assigned, "ERROR", "Reports operational errors."),
        (Exact(SCTP_CHUNK_COOKIE_ECHO as u64), Assigned, "COOKIE ECHO", "Returns the peer's state cookie."),
        (Exact(SCTP_CHUNK_COOKIE_ACK as u64), Assigned, "COOKIE ACK", "Acknowledges the state cookie."),
        (Exact(12), Reserved, "ECNE", "Reserved for explicit congestion notification echo."),
        (Exact(13), Reserved, "CWR", "Reserved for congestion window reduction."),
        (Exact(14), Assigned, "SHUTDOWN COMPLETE", "Completes the shutdown exchange."),
        (Exact(15), Assigned, "AUTH", "Authenticates chunks in this packet."),
        (Range(16, 62), Unassigned, "Unassigned", "No chunk type is registered for this code space."),
        (Exact(63), Reserved, "Reserved", "Reserved for IETF chunk extensions."),
        (Exact(64), Assigned, "I-DATA", "Carries user data with support for message interleaving."),
        (Exact(65), Assigned, "DTLS", "Temporary DTLS chunk assignment in this registry edition."),
        (Range(66, 126), Unassigned, "Unassigned", "No chunk type is registered for this code space."),
        (Exact(127), Reserved, "Reserved", "Reserved for IETF chunk extensions."),
        (Exact(128), Assigned, "ASCONF-ACK", "Acknowledges an address configuration change."),
        (Exact(129), Unassigned, "Unassigned", "No chunk type is registered for this code space."),
        (Exact(SCTP_CHUNK_RECONFIG as u64), Assigned, "RE-CONFIG", "Reconfigures streams or sequence numbers."),
        (Exact(131), Unassigned, "Unassigned", "No chunk type is registered for this code space."),
        (Exact(132), Assigned, "PAD", "Adds padding to an SCTP packet."),
        (Range(133, 190), Unassigned, "Unassigned", "No chunk type is registered for this code space."),
        (Exact(191), Reserved, "Reserved", "Reserved for IETF chunk extensions."),
        (Exact(SCTP_CHUNK_FORWARD_TSN as u64), Assigned, "FORWARD-TSN", "Advances the receiver beyond abandoned data."),
        (Exact(193), Assigned, "ASCONF", "Requests changes to association addresses."),
        (Exact(194), Assigned, "I-FORWARD-TSN", "Advances beyond abandoned interleaved messages."),
        (Range(195, 254), Unassigned, "Unassigned", "No chunk type is registered for this code space."),
        (Exact(255), Reserved, "Reserved", "Reserved for IETF chunk extensions."),
    ]
}

wire_codec::value_table! {
    SctpParameterType, "sctp.parameter_type", media_standards::IANA_SCTP_PARAMETERS, None,
    [
        (Exact(1), Assigned, "Heartbeat Info", "Information to return in a heartbeat acknowledgement."),
        (Range(2, 4), Unassigned, "Unassigned", "No parameter type is registered for this code space."),
        (Exact(5), Assigned, "IPv4 Address", "IPv4 address of an endpoint."),
        (Exact(6), Assigned, "IPv6 Address", "IPv6 address of an endpoint."),
        (Exact(SCTP_PARAM_STATE_COOKIE as u64), Assigned, "State Cookie", "Association state for the peer to echo."),
        (Exact(8), Assigned, "Unrecognized Parameter", "Copies a parameter that the receiver did not recognize."),
        (Exact(9), Assigned, "Cookie Preservative", "Requests an increase in the valid cookie lifetime."),
        (Exact(10), Unassigned, "Unassigned", "No parameter type is registered for this code space."),
        (Exact(11), Assigned, "Host Name Address", "Host name of an endpoint."),
        (Exact(12), Assigned, "Supported Address Types", "Address types accepted by this endpoint."),
        (Exact(13), Assigned, "Outgoing SSN Reset Request", "Requests an outgoing stream sequence number reset."),
        (Exact(14), Assigned, "Incoming SSN Reset Request", "Requests an incoming stream sequence number reset."),
        (Exact(15), Assigned, "SSN/TSN Reset Request", "Requests a reset of both stream and transport sequence numbers."),
        (Exact(16), Assigned, "Re-configuration Response", "Returns the result of a reconfiguration request."),
        (Exact(17), Assigned, "Add Outgoing Streams Request", "Requests more outbound streams."),
        (Exact(18), Assigned, "Add Incoming Streams Request", "Requests more inbound streams."),
        (Range(19, 0x7fff), Unassigned, "Unassigned", "No parameter type is registered for this code space."),
        (Exact(0x8000), Reserved, "ECN Capable", "Reserved for congestion notification capability."),
        (Exact(0x8001), Assigned, "Zero Checksum Acceptable", "Signals support for a zero SCTP checksum."),
        (Exact(0x8002), Assigned, "Random", "Random value for chunk authentication."),
        (Exact(0x8003), Assigned, "Chunk List", "Identifies chunks requiring authentication."),
        (Exact(0x8004), Assigned, "Requested HMAC Algorithm", "Lists supported message authentication algorithms."),
        (Exact(0x8005), Assigned, "Padding", "Adds parameter padding."),
        (Exact(0x8006), Assigned, "DTLS Key Management", "Temporary DTLS key management assignment in this registry edition."),
        (Exact(0x8007), Unassigned, "Unassigned", "No parameter type is registered for this code space."),
        (Exact(0x8008), Assigned, "Supported Extensions", "Lists extension chunk types supported by the sender."),
        (Range(0x8009, 0xbfff), Unassigned, "Unassigned", "No parameter type is registered for this code space."),
        (Exact(SCTP_PARAM_FORWARD_TSN_SUPPORTED as u64), Assigned, "Forward TSN Supported", "Signals partial reliability support."),
        (Exact(0xc001), Assigned, "Add IP Address", "Adds an address to the association."),
        (Exact(0xc002), Assigned, "Delete IP Address", "Removes an address from the association."),
        (Exact(0xc003), Assigned, "Error Cause Indication", "Identifies a failed address operation and its cause."),
        (Exact(0xc004), Assigned, "Set Primary Address", "Requests a change of primary address."),
        (Exact(0xc005), Assigned, "Success Indication", "Reports a successful address operation."),
        (Exact(0xc006), Assigned, "Adaptation Layer Indication", "Identifies the adaptation layer in use."),
        (Range(0xc007, 0xfffe), Unassigned, "Unassigned", "No parameter type is registered for this code space."),
        (Exact(0xffff), Reserved, "Reserved", "Reserved for IETF chunk extensions."),
    ]
}

wire_codec::value_table! {
    SctpPayloadProtocol, "sctp.ppid", media_standards::IANA_SCTP_PARAMETERS, None,
    [
        (Exact(0), Reserved, "Reserved", "Reserved by SCTP when no upper-layer identifier is specified."),
        (Exact(1), Assigned, "IUA", "ISDN Q.921 user adaptation."),
        (Exact(2), Assigned, "M2UA", "MTP Level 2 user adaptation."),
        (Exact(3), Assigned, "M3UA", "MTP Level 3 user adaptation."),
        (Exact(4), Assigned, "SUA", "SCCP user adaptation."),
        (Exact(5), Assigned, "M2PA", "MTP Level 2 peer-to-peer adaptation."),
        (Exact(6), Assigned, "V5UA", "V5.2 user adaptation."),
        (Exact(7), Assigned, "H.248", "Gateway control using H.248."),
        (Exact(8), Assigned, "BICC/Q.2150.3", "Bearer-independent call control signalling."),
        (Exact(9), Assigned, "TALI", "Transport adapter layer interface."),
        (Exact(10), Assigned, "DUA", "DPNSS/DASS 2 user adaptation."),
        (Exact(11), Assigned, "ASAP", "Aggregate server access."),
        (Exact(12), Assigned, "ENRP", "Endpoint handlespace redundancy."),
        (Exact(13), Assigned, "H.323", "H.323 signalling over SCTP."),
        (Exact(14), Assigned, "Q.IPC/Q.2150.3", "IP connection control signalling."),
        (Exact(15), Assigned, "SIMCO", "Middlebox communication using SIMCO."),
        (Exact(16), Assigned, "DDP Segment Chunk", "Direct data placement segment."),
        (Exact(17), Assigned, "DDP Stream Session Control", "Direct data placement session control."),
        (Exact(18), Assigned, "S1AP", "3GPP S1 application signalling."),
        (Exact(19), Assigned, "RUA", "3GPP RANAP user adaptation."),
        (Exact(20), Assigned, "HNBAP", "3GPP Home Node B application signalling."),
        (Exact(21), Assigned, "ForCES-HP", "High-priority ForCES traffic."),
        (Exact(22), Assigned, "ForCES-MP", "Medium-priority ForCES traffic."),
        (Exact(23), Assigned, "ForCES-LP", "Low-priority ForCES traffic."),
        (Exact(24), Assigned, "SBc-AP", "3GPP SBc application signalling."),
        (Exact(25), Assigned, "NBAP", "3GPP Node B application signalling."),
        (Exact(26), Unassigned, "Unassigned", "No payload protocol is registered for this identifier."),
        (Exact(27), Assigned, "X2AP", "3GPP X2 application signalling."),
        (Exact(28), Assigned, "IRCP", "Inter-router capability signalling."),
        (Exact(29), Assigned, "LCS-AP", "3GPP location services application signalling."),
        (Exact(30), Assigned, "MPICH2", "MPICH2 message passing."),
        (Exact(31), Assigned, "SABP", "Service area broadcast signalling."),
        (Exact(32), Assigned, "FGP", "Fractal generator protocol."),
        (Exact(33), Assigned, "PPP", "Ping pong protocol."),
        (Exact(34), Assigned, "CALCAPP", "CalcApp protocol."),
        (Exact(35), Assigned, "SSP", "Scripting service protocol."),
        (Exact(36), Assigned, "NPMP-CONTROL", "NetPerfMeter control messages."),
        (Exact(37), Assigned, "NPMP-DATA", "NetPerfMeter measurement data."),
        (Exact(38), Assigned, "ECHO", "Echo service."),
        (Exact(39), Assigned, "DISCARD", "Discard service."),
        (Exact(40), Assigned, "DAYTIME", "Daytime service."),
        (Exact(41), Assigned, "CHARGEN", "Character generator service."),
        (Exact(42), Assigned, "3GPP RNA", "3GPP RNA signalling."),
        (Exact(43), Assigned, "3GPP M2AP", "3GPP M2 application signalling."),
        (Exact(44), Assigned, "3GPP M3AP", "3GPP M3 application signalling."),
        (Exact(45), Assigned, "SSH", "Secure Shell over SCTP."),
        (Exact(46), Assigned, "Diameter", "Diameter payload in a DATA chunk."),
        (Exact(47), Assigned, "Diameter over DTLS", "Diameter payload protected by DTLS."),
        (Exact(48), Assigned, "R14P", "BER-encoded ASN.1 R14P messages."),
        (Exact(49), Assigned, "GDT", "Generic data transfer."),
        (Exact(crate::dcep::PPID_DCEP as u64), Assigned, "WebRTC DCEP", "Data channel establishment message."),
        (Exact(crate::dcep::PPID_WEBRTC_STRING as u64), Assigned, "WebRTC String", "UTF-8 text on a data channel."),
        (Exact(52), Deprecated, "WebRTC Binary Partial", "Legacy partial binary message."),
        (Exact(crate::dcep::PPID_WEBRTC_BINARY as u64), Assigned, "WebRTC Binary", "Binary data channel message."),
        (Exact(54), Deprecated, "WebRTC String Partial", "Legacy partial text message."),
        (Exact(55), Assigned, "3GPP PUA", "3GPP PUA signalling."),
        (Exact(crate::dcep::PPID_WEBRTC_STRING_EMPTY as u64), Assigned, "WebRTC String Empty", "Empty text message on a data channel."),
        (Exact(crate::dcep::PPID_WEBRTC_BINARY_EMPTY as u64), Assigned, "WebRTC Binary Empty", "Empty binary message on a data channel."),
        (Exact(58), Assigned, "3GPP XwAP", "Xw application signalling."),
        (Exact(59), Assigned, "3GPP Xw-Control Plane", "Xw control plane messages."),
        (Exact(60), Assigned, "3GPP NGAP", "NG application signalling."),
        (Exact(61), Assigned, "3GPP XnAP", "Xn application signalling."),
        (Exact(62), Assigned, "3GPP F1AP", "F1 application signalling."),
        (Exact(63), Assigned, "HTTP/SCTP", "HTTP over SCTP."),
        (Exact(64), Assigned, "3GPP E1AP", "E1 application signalling."),
        (Exact(65), Assigned, "ELE2", "ELE2 lawful interception messages."),
        (Exact(66), Assigned, "3GPP NGAP over DTLS", "NG signalling protected by DTLS."),
        (Exact(67), Assigned, "3GPP XnAP over DTLS", "Xn signalling protected by DTLS."),
        (Exact(68), Assigned, "3GPP F1AP over DTLS", "F1 signalling protected by DTLS."),
        (Exact(69), Assigned, "3GPP E1AP over DTLS", "E1 signalling protected by DTLS."),
        (Exact(70), Assigned, "E2-CP", "O-RAN E2 control plane."),
        (Exact(71), Assigned, "O-RAN D2", "O-RAN D2 messages."),
        (Exact(72), Assigned, "E2-DU", "O-RAN E2 distributed unit."),
        (Exact(73), Assigned, "3GPP W1AP", "W1 application signalling."),
        (Range(74, 4241), Unassigned, "Unassigned", "No payload protocol is registered for these identifiers."),
        (Exact(4242), Assigned, "DTLS Chunk Key Management", "Carries DTLS chunk key management messages."),
        (Range(4243, u32::MAX as u64), Unassigned, "Unassigned", "No payload protocol is registered for these identifiers."),
    ]
}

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

/// Compute SCTP CRC-32C with the common header checksum treated as zero.
pub fn compute_sctp_crc32c(raw: &[u8]) -> u32 {
    const CHECKSUM_LEN: usize = size_of::<u32>();
    const CHECKSUM_START: usize = SCTP_COMMON_HEADER_LEN - CHECKSUM_LEN;
    let (prefix, remaining) = raw.split_at(raw.len().min(CHECKSUM_START));
    let covered = remaining.len().min(CHECKSUM_LEN);
    wire_codec::crc::crc32c(&[prefix, &[0; CHECKSUM_LEN][..covered], &remaining[covered..]])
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
    domain = Reserved,
    doc = "Zero-byte padding aligning the parameter to a 4-byte boundary."
)]
struct SctpInitParamRaw {
    /// Parameter type identifier.
    #[wire(values = SctpParameterType, hex)]
    param_type: u16,
    /// Total parameter length in bytes including the 4-byte type and length header.
    #[wire(domain = Numeric)]
    length: u16,
    /// Parameter type selects a state cookie, an empty capability indicator, or extension data.
    #[wire(domain = Contextual)]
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
    doc = "Chunk flags byte containing the I, U, B, and E flags and four unassigned bits."
)]
#[wire_transient(
    reserved_flags,
    domain = Bitmask,
    doc = "The low bit of this five-bit field requests an immediate SACK (I), with four unassigned bits above it."
)]
pub struct SctpDataChunk {
    /// Unordered delivery flag allowing delivery without stream sequence ordering.
    #[wire(domain = Flag)]
    pub unordered: bool,
    /// Beginning fragment flag marking the first fragment of a user message.
    #[wire(domain = Flag)]
    pub beginning: bool,
    /// Ending fragment flag marking the last fragment of a user message.
    #[wire(domain = Flag)]
    pub ending: bool,
    /// Transmission sequence number uniquely identifying this DATA chunk.
    #[wire(domain = Numeric)]
    pub tsn: u32,
    /// Stream identifier to which the user data belongs.
    #[wire(domain = Identifier)]
    pub stream_id: u16,
    /// Stream sequence number ordering messages within the stream.
    #[wire(domain = Numeric)]
    pub stream_seq: u16,
    /// Payload protocol identifier passed transparently to upper layers.
    #[wire(values = SctpPayloadProtocol)]
    pub ppid: u32,
    /// User payload bytes carried by this DATA chunk fragment.
    #[wire(domain = Opaque)]
    pub user_data: Bytes,
}

/// SCTP INIT or INIT ACK chunk body establishing an association.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_init_chunk", spec = media_standards::RFC9260, syntax = "3.3.2")]
pub struct SctpInitChunk {
    /// Verification tag value the peer must place in outgoing packets for this association.
    #[wire(domain = Identifier, hex)]
    pub initiate_tag: u32,
    /// Advertised receiver window credit in bytes.
    #[wire(domain = Numeric)]
    pub a_rwnd: u32,
    /// Number of outbound streams requested by the sender.
    #[wire(domain = Numeric)]
    pub num_outbound_streams: u16,
    /// Maximum number of inbound streams the sender supports.
    #[wire(domain = Numeric)]
    pub num_inbound_streams: u16,
    /// Initial transmission sequence number chosen by the sender.
    #[wire(domain = Numeric)]
    pub initial_tsn: u32,
    /// Optional TLV parameters attached to the INIT or INIT ACK chunk.
    #[wire(domain = Structure)]
    pub params: Vec<SctpInitParam>,
}

/// Contiguous acknowledged TSN range encoded as offsets from the cumulative TSN ack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_gap_ack_block", spec = media_standards::RFC9260, syntax = "3.3.4")]
pub struct SctpGapAckBlock {
    /// Starting offset relative to cumulative TSN ack for acknowledged chunks.
    #[wire(domain = Numeric)]
    pub start_offset: u16,
    /// Ending offset relative to cumulative TSN ack for acknowledged chunks.
    #[wire(domain = Numeric)]
    pub end_offset: u16,
}

/// SCTP SACK chunk acknowledging received DATA chunks and reporting gaps or duplicates.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_sack_chunk", spec = media_standards::RFC9260, syntax = "3.3.4")]
#[wire_transient(
    num_gap_blocks,
    domain = Numeric,
    doc = "Number of Gap Ack Block entries following the fixed header."
)]
#[wire_transient(
    num_dup_tsns,
    domain = Numeric,
    doc = "Number of duplicate TSN entries following the Gap Ack Blocks."
)]
pub struct SctpSackChunk {
    /// Highest TSN up to which all preceding chunks have been received.
    #[wire(domain = Numeric)]
    pub cum_tsn_ack: u32,
    /// Updated advertised receiver window credit in bytes.
    #[wire(domain = Numeric)]
    pub a_rwnd: u32,
    /// Out-of-order acknowledged TSN ranges relative to cumulative TSN ack.
    #[wire(domain = Structure)]
    pub gap_ack_blocks: Vec<SctpGapAckBlock>,
    /// TSNs received more than once since the previous SACK.
    #[wire(domain = Numeric)]
    pub dup_tsns: Vec<u32>,
}

/// Per-stream sequence advancement entry inside a FORWARD-TSN chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_forward_tsn_stream", spec = media_standards::RFC3758, syntax = "3.2")]
pub struct SctpForwardTsnStream {
    /// Stream identifier affected by the cumulative TSN advancement.
    #[wire(domain = Identifier)]
    pub stream_id: u16,
    /// New highest stream sequence number for skipped ordered messages.
    #[wire(domain = Numeric)]
    pub stream_seq: u16,
}

/// Partial reliability FORWARD-TSN chunk advancing the receiver cumulative TSN.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_forward_tsn_chunk", spec = media_standards::RFC3758, syntax = "3.2")]
pub struct SctpForwardTsnChunk {
    /// New cumulative TSN replacing abandoned messages.
    #[wire(domain = Numeric)]
    pub new_cum_tsn: u32,
    /// Stream and sequence pairs impacted by abandoned ordered messages.
    #[wire(domain = Structure)]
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
    #[wire(domain = Numeric)]
    cum_tsn_ack: u32,
}

/// Generic SCTP chunk header and body framing.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sctp_chunk_frame", spec = media_standards::RFC9260, syntax = "3.2")]
#[wire_transient(
    padding,
    domain = Reserved,
    doc = "Zero-byte padding aligning the chunk to a 4-byte boundary."
)]
#[wire_opaque(
    raw_body,
    doc = "Uninterpreted bytes of a chunk whose body syntax is not decoded, excluding padding."
)]
struct SctpChunkFrame {
    /// Chunk type identifier.
    #[wire(values = SctpChunkType)]
    chunk_type: u8,
    /// Flags selected by chunk type, including the reflected verification tag bit (T) on ABORT and SHUTDOWN COMPLETE.
    #[wire(domain = Bitmask)]
    flags: u8,
    /// Total chunk length in bytes including the 4-byte header and excluding padding.
    #[wire(domain = Numeric)]
    length: u16,
    /// Parsed chunk fields bounded by the declared length, excluding padding.
    #[wire(domain = Structure)]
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
        let chunk = match chunk_type {
            SCTP_CHUNK_DATA => cursor.sub_bytes(f.body, body_len, |sub| {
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
                Ok(SctpChunk::Data(SctpDataChunk {
                    unordered: flags_snapshot.0,
                    beginning: flags_snapshot.1,
                    ending: flags_snapshot.2,
                    tsn,
                    stream_id,
                    stream_seq,
                    ppid,
                    user_data,
                }))
            })?,
            SCTP_CHUNK_INIT | SCTP_CHUNK_INIT_ACK => cursor.sub_bytes(f.body, body_len, |sub| {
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
                let num_outbound_streams = sub.try_map_u16_be(ic.num_outbound_streams, |v| {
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
                Ok(if chunk_type == SCTP_CHUNK_INIT {
                    SctpChunk::Init(init)
                } else {
                    SctpChunk::InitAck(init)
                })
            })?,
            SCTP_CHUNK_SACK => cursor.sub_bytes(f.body, body_len, |sub| {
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
                Ok(SctpChunk::Sack(SctpSackChunk {
                    cum_tsn_ack,
                    a_rwnd,
                    gap_ack_blocks,
                    dup_tsns,
                }))
            })?,
            SCTP_CHUNK_SHUTDOWN => cursor.sub_bytes(f.body, body_len, |sub| {
                if body_len != 4 {
                    return Err(SctpError::InvalidChunk("SHUTDOWN length must be 8"));
                }
                Ok(SctpChunk::Shutdown {
                    cum_tsn_ack: sub.u32_be(SctpShutdownChunk::F.cum_tsn_ack)?,
                })
            })?,
            SCTP_CHUNK_SHUTDOWN_ACK => cursor.sub_bytes(f.body, body_len, |_| {
                if body_len != 0 {
                    return Err(SctpError::InvalidChunk("SHUTDOWN-ACK length must be 4"));
                }
                Ok(SctpChunk::ShutdownAck)
            })?,
            SCTP_CHUNK_COOKIE_ACK => cursor.sub_bytes(f.body, body_len, |_| {
                if body_len != 0 {
                    return Err(SctpError::InvalidChunk("COOKIE-ACK length must be 4"));
                }
                Ok(SctpChunk::CookieAck)
            })?,
            SCTP_CHUNK_FORWARD_TSN => cursor.sub_bytes(f.body, body_len, |sub| {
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
                Ok(SctpChunk::ForwardTsn(SctpForwardTsnChunk {
                    new_cum_tsn,
                    streams,
                }))
            })?,
            SCTP_CHUNK_HEARTBEAT => Self::Heartbeat(cursor.bytes(f.raw_body, body_len)?),
            SCTP_CHUNK_HEARTBEAT_ACK => Self::HeartbeatAck(cursor.bytes(f.raw_body, body_len)?),
            SCTP_CHUNK_ABORT => Self::Abort(cursor.bytes(f.raw_body, body_len)?),
            SCTP_CHUNK_ERROR => Self::Error(cursor.bytes(f.raw_body, body_len)?),
            SCTP_CHUNK_COOKIE_ECHO => {
                Self::CookieEcho(RedactedCookie(cursor.bytes(f.raw_body, body_len)?))
            }
            SCTP_CHUNK_RECONFIG => Self::Reconfig(cursor.bytes(f.raw_body, body_len)?),
            other => Self::Unknown {
                chunk_type: other,
                flags: raw_flags,
                value: cursor.bytes(f.raw_body, body_len)?,
            },
        };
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
    #[wire(domain = Identifier)]
    pub src_port: u16,
    /// SCTP destination port number identifying the receiving endpoint.
    #[wire(domain = Identifier)]
    pub dst_port: u16,
    /// Association verification tag validating the packet belongs to the session.
    #[wire(domain = Identifier, hex)]
    pub verification_tag: u32,
    /// Little-endian Castagnoli CRC-32C checksum covering the entire SCTP packet.
    #[wire(domain = Bytes, hex)]
    pub checksum: u32,
    /// Sequence of SCTP chunks following the common header.
    #[wire(domain = Structure)]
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
        use wire_codec::{BitHit, NodeStatus, SyntaxValue, ValueDomain, ValueStatus};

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
        assert_eq!(parsed, SctpPacket::decode_exact(raw.clone()).unwrap());
        assert_eq!(parsed.encode_with_checksum().unwrap(), raw);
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
        let kind = rep.tree.find_by_path("chunks[0].chunk_type").unwrap();
        assert_eq!(kind.value_info().unwrap().status, ValueStatus::Unassigned);
        let body = rep.tree.find_by_path("chunks[0].raw_body").unwrap();
        assert_eq!(body.desc.semantics.domain, Some(ValueDomain::Opaque));
        assert_eq!(body.span.byte_range(), 16..19);
        assert_eq!(&raw[body.span.byte_range()], b"xyz");
        assert_eq!(rep.tree.node_at_bit(body.span.start), BitHit::Node(body.id));
        let coverage = rep.tree.coverage_map();
        assert!(coverage.is_opaque(body.id));
        assert_eq!(coverage.summary.opaque_ranges, 1);
        assert_eq!(
            rep.tree
                .find_by_path("chunks[0].padding")
                .unwrap()
                .span
                .byte_range(),
            19..20
        );
        assert!(!rep.tree.find_by_path("chunks[1].body").unwrap().is_opaque());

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

        // A short body is a diagnostic span, not a committed opaque range.
        for end in 16..19 {
            let trunc = raw.slice(..end);
            let mut reader = ByteReader::from_bytes(trunc.clone());
            let plain = SctpPacket::decode(&mut reader).unwrap_err();
            let (short, tail) = SctpPacket::inspect_prefix(trunc);
            assert_eq!(short.parsed.unwrap_err().to_string(), plain.to_string());
            assert_eq!(tail, reader.into_inner());
            assert_eq!(tail, raw.slice(16..end));
            let attempted = short.tree.find_by_path("chunks[0].raw_body").unwrap();
            assert_eq!(attempted.status, NodeStatus::Truncated);
            assert_eq!(attempted.span.byte_range(), 16..end);
            assert_eq!(attempted.value, SyntaxValue::Incomplete);
            assert_eq!(short.tree.diagnostics[0].node_id, attempted.id);
            assert_eq!(short.tree.diagnostics[0].span, attempted.span);
            assert_eq!(short.tree.coverage().opaque_ranges, 0);
        }
    }
}
