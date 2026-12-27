//! SRT HSv4/HSv5 Handshake CIF and extension block wire syntax (`libsrt` byte-exact layout).

use std::{
    borrow::Cow,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, InspectValues, RefRole, SpecRef,
    StructSchema, TextInspect, ValueInfo, ValueKey, ValueStatus, ValueTable, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use crate::{
    errors::{SrtFormatError, SrtFormatResult},
    km::KmPayload,
};

pub const SRT_MAGIC_CODE: u16 = 0x4A17;
pub const HS_BASE_CIF_LEN: usize = 48;
pub const MAX_HS_EXTENSIONS: usize = 16;
pub const MAX_STREAM_ID_BYTES: usize = 512;

/// HSv5 `extension_field` bit flags.
pub mod hs_ext_flags {
    pub const HSREQ: u16 = 0x0001;
    pub const KMREQ: u16 = 0x0002;
    pub const CONFIG: u16 = 0x0004;
}

/// HSv5 `SRT_CMD_HSREQ` / `HSRSP` capability flags.
pub mod srt_flags {
    pub const TSBPDSND: u32 = 0x0000_0001;
    pub const TSBPDRCV: u32 = 0x0000_0002;
    pub const HAICRYPT: u32 = 0x0000_0004;
    pub const TLPKTDROP: u32 = 0x0000_0008;
    pub const NAKREPORT: u32 = 0x0000_0010;
    pub const REXMITFLG: u32 = 0x0000_0020;
    pub const STREAM: u32 = 0x0000_0040;
    pub const PACKET_FILTER: u32 = 0x0000_0080;

    pub const DEFAULT_LIVE: u32 =
        TSBPDSND | TSBPDRCV | HAICRYPT | TLPKTDROP | NAKREPORT | REXMITFLG;
}

// The draft assigns both phases and rejection reasons to a single 32-bit
// field. Library extensions retain their wire mappings without borrowing a
// citation from either of the draft's tables.
macro_rules! handshake_codes {
    (
        phases { $($phase_code:literal => $phase:ident, $phase_label:literal, $phase_doc:literal;)+ }
        rejections { $($code:literal => $reason:ident, $label:literal, $doc:literal;)+ }
        extensions { $($extra_code:literal => $extra:ident;)+ }
    ) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum SrtRejectReason {
            $(#[doc = $doc] $reason,)+
            $($extra,)+
            Custom(u32),
        }

        impl SrtRejectReason {
            pub const fn from_wire(raw: u32) -> Self {
                match raw {
                    $($code => Self::$reason,)+
                    $($extra_code => Self::$extra,)+
                    other => Self::Custom(other),
                }
            }

            pub const fn to_wire(self) -> u32 {
                match self {
                    $(Self::$reason => $code,)+
                    $(Self::$extra => $extra_code,)+
                    Self::Custom(v) => v,
                }
            }
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum HandshakeType {
            $(#[doc = $phase_doc] $phase,)+
            Rejection(SrtRejectReason),
            Unknown(u32),
        }

        impl HandshakeType {
            pub const fn from_wire(raw: u32) -> Self {
                match raw {
                    $($phase_code => Self::$phase,)+
                    v if v >= SrtRejectReason::Unknown.to_wire() && v <= i32::MAX as u32 =>
                        Self::Rejection(SrtRejectReason::from_wire(v)),
                    other => Self::Unknown(other),
                }
            }

            pub const fn to_wire(self) -> u32 {
                match self {
                    $(Self::$phase => $phase_code,)+
                    Self::Rejection(r) => r.to_wire(),
                    Self::Unknown(v) => v,
                }
            }
        }

        impl InspectValues for HandshakeType {
            const TABLE: &'static ValueTable = {
                const PHASES: &[SpecRef] = &[media_standards::SRT_DRAFT_01
                    .reference(RefRole::ValueTable, Some("Table 4"))];
                const REJECTIONS: &[SpecRef] = &[media_standards::SRT_DRAFT_01
                    .reference(RefRole::ValueTable, Some("Table 7"))];
                static TABLE: ValueTable = ValueTable::new(
                    "srt.handshake_type", &[], &ValueTable::sorted([
                        $(handshake_row($phase_code, $phase_label, $phase_doc, PHASES),)+
                        $(handshake_row($code, $label, $doc, REJECTIONS),)+
                    ]),
                );
                &TABLE
            };
        }
    };
}

const fn handshake_row(
    code: u64,
    label: &'static str,
    summary: &'static str,
    refs: &'static [SpecRef],
) -> ValueInfo {
    ValueInfo {
        key: ValueKey::Exact(code),
        label,
        summary: Some(summary),
        status: ValueStatus::Assigned,
        refs,
    }
}

handshake_codes! {
    phases {
        0xffff_fffd => Done, "DONE", "Handshake completion.";
        0xffff_fffe => Agreement, "AGREEMENT", "Acknowledges a rendezvous conclusion.";
        0xffff_ffff => Conclusion, "CONCLUSION", "Marks the conclusion phase, which can include requests, responses and retransmissions.";
        0x0000_0000 => WaveAHand, "WAVEHAND", "Opens a rendezvous handshake.";
        0x0000_0001 => Induction, "INDUCTION", "Exchanges a cookie in the caller-listener handshake.";
    }
    rejections {
        1000 => Unknown, "REJ_UNKNOWN", "The rejection reason is unknown.";
        1001 => System, "REJ_SYSTEM", "A system function failed.";
        1002 => Peer, "REJ_PEER", "The peer rejected the connection.";
        1003 => Resource, "REJ_RESOURCE", "A required resource could not be allocated.";
        1004 => Rogue, "REJ_ROGUE", "The handshake contains invalid data.";
        1005 => Backlog, "REJ_BACKLOG", "The listener's connection backlog is full.";
        1006 => Ipe, "REJ_IPE", "The implementation encountered an internal error.";
        1007 => Close, "REJ_CLOSE", "The socket is closing.";
        1008 => Version, "REJ_VERSION", "The peer version is below the required minimum.";
        1009 => RdvCookie, "REJ_RDVCOOKIE", "The rendezvous cookies collided.";
        1010 => BadSecret, "REJ_BADSECRET", "The supplied password was incorrect.";
        1011 => Unsecure, "REJ_UNSECURE", "A required password was absent or an unexpected password was supplied.";
        1012 => MessageApi, "REJ_MESSAGEAPI", "The stream flags disagree.";
        1013 => Congestion, "REJ_CONGESTION", "The congestion controllers are incompatible.";
        1014 => Filter, "REJ_FILTER", "The packet filters are incompatible.";
        1015 => Group, "REJ_GROUP", "The connection groups are incompatible.";
    }
    extensions {
        1016 => Timeout;
        1017 => Crypto;
    }
}

impl InspectLabel for SrtRejectReason {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        self.value_info().map(|row| row.label.into())
    }

    fn value_info(&self) -> Option<&'static ValueInfo> {
        match self {
            Self::Custom(_) => None,
            _ => HandshakeType::TABLE.lookup(self.to_wire().into()),
        }
    }
}

impl InspectLabel for HandshakeType {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        self.value_info().map(|row| row.label.into())
    }

    fn value_info(&self) -> Option<&'static ValueInfo> {
        match self {
            Self::Unknown(_) => None,
            Self::Rejection(reason) => reason.value_info(),
            _ => Self::TABLE.lookup(self.to_wire().into()),
        }
    }
}

/// Convert an `IpAddr` into the 16-byte SRT handshake address field (`libsrt` LE-word layout).
pub fn encode_hs_peer_ip(ip: IpAddr) -> [u8; 16] {
    let mut out = [0u8; 16];
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            out[0] = o[3];
            out[1] = o[2];
            out[2] = o[1];
            out[3] = o[0];
        }
        IpAddr::V6(v6) => {
            let o = v6.octets();
            for chunk in 0..4 {
                let i = chunk * 4;
                out[i] = o[i + 3];
                out[i + 1] = o[i + 2];
                out[i + 2] = o[i + 1];
                out[i + 3] = o[i];
            }
        }
    }
    out
}

/// Decode an SRT handshake 16-byte address field back to an `IpAddr`.
pub fn decode_hs_peer_ip(raw: [u8; 16]) -> IpAddr {
    if raw[4..16].iter().all(|&b| b == 0) {
        IpAddr::V4(Ipv4Addr::new(raw[3], raw[2], raw[1], raw[0]))
    } else {
        let mut o = [0u8; 16];
        for chunk in 0..4 {
            let i = chunk * 4;
            o[i] = raw[i + 3];
            o[i + 1] = raw[i + 2];
            o[i + 2] = raw[i + 1];
            o[i + 3] = raw[i];
        }
        IpAddr::V6(Ipv6Addr::from(o))
    }
}

/// Reverse each 4-byte word in-place (`libsrt` wire encoding for `SID`/`CONGESTION`/`FILTER`).
pub fn encode_hs_string_words(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let padded_len = bytes.len().div_ceil(4) * 4;
    let mut out = vec![0u8; padded_len];
    out[..bytes.len()].copy_from_slice(bytes);
    for chunk in out.as_chunks_mut::<4>().0 {
        chunk.reverse();
    }
    out
}

/// Decode word-reversed NUL-padded UTF-8 string from an HSv5 extension payload.
pub fn decode_hs_string_words(raw: &[u8]) -> SrtFormatResult<String> {
    if !raw.len().is_multiple_of(4) {
        return Err(SrtFormatError::InvalidHandshake(
            "string extension length must be a multiple of 4 bytes",
        ));
    }
    let mut out = Vec::with_capacity(raw.len());
    for chunk in raw.as_chunks::<4>().0 {
        out.extend_from_slice(&[chunk[3], chunk[2], chunk[1], chunk[0]]);
    }
    while out.last() == Some(&0) {
        out.pop();
    }
    String::from_utf8(out).map_err(|_| SrtFormatError::InvalidUtf8)
}

/// HSv5 handshake capability extension (`HSREQ` or `HSRSP`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_hsv5_capabilities", spec = media_standards::SRT_DRAFT_01)]
pub struct HsV5Capabilities {
    /// SRT protocol version encoded as `0x00XXYYZZ`.
    #[wire(hex)]
    pub srt_version: u32,
    /// Bitmask of negotiated SRT capability flags.
    #[wire(hex)]
    pub srt_flags: u32,
    /// Requested or negotiated receiver TSBPD latency in milliseconds.
    #[wire(unit = "ms")]
    pub recv_tsbpd_delay_ms: u16,
    /// Requested or negotiated sender TSBPD latency in milliseconds.
    #[wire(unit = "ms")]
    pub send_tsbpd_delay_ms: u16,
}

impl HsV5Capabilities {
    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        let srt_version = cursor.u32_be(Self::F.srt_version)?;
        let srt_flags = cursor.u32_be(Self::F.srt_flags)?;
        let recv_tsbpd_delay_ms = cursor.u16_be(Self::F.recv_tsbpd_delay_ms)?;
        let send_tsbpd_delay_ms = cursor.u16_be(Self::F.send_tsbpd_delay_ms)?;
        Ok(Self {
            srt_version,
            srt_flags,
            recv_tsbpd_delay_ms,
            send_tsbpd_delay_ms,
        })
    }

    fn encode_to(&self, w: &mut ByteWriter<'_>) {
        w.write_u32_be(self.srt_version);
        w.write_u32_be(self.srt_flags);
        w.write_u16_be(self.recv_tsbpd_delay_ms);
        w.write_u16_be(self.send_tsbpd_delay_ms);
    }
}

/// Redacted wrapper for raw `SID` string in `WireInspect` trees (may contain `s=...` tokens).
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedStreamId(pub String);

impl std::fmt::Debug for RedactedStreamId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<streamid>")
    }
}

impl InspectLabel for RedactedStreamId {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(format!("<streamid {}B>", self.0.len())))
    }
}

/// HSv5 handshake extension TLV block.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_hs_extension", variant_scopes, spec = media_standards::SRT_DRAFT_01)]
#[wire_transient(ext_type, hex, doc = "16-bit handshake extension type identifier.")]
#[wire_transient(
    ext_len_words,
    unit = "words",
    doc = "Extension payload length in 32-bit words."
)]
#[wire_transient(
    value,
    doc = "Raw or word-reversed payload bytes of a handshake extension block."
)]
#[wire_scope(ext_body, doc = "Extension payload bounded by `ext_len_words`.")]
pub enum HsExtension {
    /// Initiator handshake capabilities extension (`HSREQ`, type 1).
    HsReq(HsV5Capabilities),
    /// Responder handshake capabilities extension (`HSRSP`, type 2).
    HsRsp(HsV5Capabilities),
    /// Initiator keying material request extension (`KMREQ`, type 3).
    KmReq(KmPayload),
    /// Responder keying material response extension (`KMRSP`, type 4).
    KmRsp(KmPayload),
    /// Word-reversed UTF-8 stream identifier extension (`SID`, type 5).
    StreamId(RedactedStreamId),
    /// Word-reversed UTF-8 congestion control type extension (type 6).
    Congestion(String),
    /// Word-reversed UTF-8 packet filter configuration extension (type 7).
    Filter(String),
    /// Connection bonding group extension payload (type 8).
    Group(Bytes),
    /// Unrecognized handshake extension preserving its type identifier and raw bytes.
    Unknown { ext_type: u16, payload: Bytes },
}

impl HsExtension {
    pub fn ext_type(&self) -> u16 {
        match self {
            Self::HsReq(_) => 1,
            Self::HsRsp(_) => 2,
            Self::KmReq(_) => 3,
            Self::KmRsp(_) => 4,
            Self::StreamId(_) => 5,
            Self::Congestion(_) => 6,
            Self::Filter(_) => 7,
            Self::Group(_) => 8,
            Self::Unknown { ext_type, .. } => *ext_type,
        }
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        let ext_type = cursor.u16_be(Self::F.ext_type)?;
        let len_words = cursor.u16_be(Self::F.ext_len_words)?;
        let byte_len = usize::from(len_words) * 4;
        cursor.sub_bytes(Self::F.ext_body, byte_len, |sub| {
            let ext = match ext_type {
                1 => {
                    if sub.remaining() != 12 {
                        return Err(SrtFormatError::InvalidExtension {
                            ext_type,
                            detail: "HSREQ must be 12 bytes",
                        });
                    }
                    Self::HsReq(sub.scope(Self::F.hs_req, HsV5Capabilities::decode_wire)?)
                }
                2 => {
                    if sub.remaining() != 12 {
                        return Err(SrtFormatError::InvalidExtension {
                            ext_type,
                            detail: "HSRSP must be 12 bytes",
                        });
                    }
                    Self::HsRsp(sub.scope(Self::F.hs_rsp, HsV5Capabilities::decode_wire)?)
                }
                3 => Self::KmReq(sub.scope(Self::F.km_req, KmPayload::decode_wire)?),
                4 => Self::KmRsp(sub.scope(Self::F.km_rsp, KmPayload::decode_wire)?),
                5 => {
                    let s = sub.scope(Self::F.stream_id, |c| {
                        c.try_map_bytes(Self::F.value, byte_len, |raw| {
                            let s = decode_hs_string_words(&raw)?;
                            if s.len() > MAX_STREAM_ID_BYTES {
                                return Err(SrtFormatError::StreamIdTooLong {
                                    len: s.len(),
                                    limit: MAX_STREAM_ID_BYTES,
                                });
                            }
                            Ok::<_, SrtFormatError>(RedactedStreamId(s))
                        })
                    })?;
                    if C::TRACING {
                        // Word reversal and zero padding change the coordinate space.
                        // Attach a redacted byte view of the same length, never credentials.
                        let report = crate::SrtStreamId::inspect_text(&s.0);
                        let mut visible = vec![b'*'; s.0.len()];
                        for node in &report.tree.nodes {
                            if let wire_codec::SyntaxValue::Text(value) = &node.value
                                && value.as_ref() != "[redacted]"
                                && value.len() == node.span.byte_range().len()
                            {
                                visible[node.span.byte_range()].copy_from_slice(value.as_bytes());
                            }
                        }
                        sub.attach_decoded_to_last(
                            "redacted_stream_id",
                            Bytes::from(visible),
                            report.tree,
                        );
                    }
                    Self::StreamId(s)
                }
                6 => {
                    let s = sub.scope(Self::F.congestion, |c| {
                        c.try_map_bytes(Self::F.value, byte_len, |raw| decode_hs_string_words(&raw))
                    })?;
                    Self::Congestion(s)
                }
                7 => {
                    let s = sub.scope(Self::F.filter, |c| {
                        c.try_map_bytes(Self::F.value, byte_len, |raw| decode_hs_string_words(&raw))
                    })?;
                    Self::Filter(s)
                }
                8 => {
                    let raw = sub.scope(Self::F.group, |c| c.bytes(Self::F.value, byte_len))?;
                    Self::Group(raw)
                }
                _ => {
                    let raw = sub.scope(Self::F.unknown, |c| c.bytes(Self::F.value, byte_len))?;
                    Self::Unknown {
                        ext_type,
                        payload: raw,
                    }
                }
            };
            if sub.remaining() != 0 {
                return Err(SrtFormatError::InvalidExtension {
                    ext_type,
                    detail: "unconsumed trailing bytes",
                });
            }
            Ok(ext)
        })
    }

    pub fn encode(&self, writer: &mut ByteWriter<'_>) -> SrtFormatResult<()> {
        let mut body = BytesMut::new();
        {
            let mut bw = ByteWriter::new(&mut body);
            match self {
                Self::HsReq(cap) | Self::HsRsp(cap) => cap.encode_to(&mut bw),
                Self::KmReq(km) | Self::KmRsp(km) => km.encode(&mut bw)?,
                Self::StreamId(sid) => {
                    if sid.0.len() > MAX_STREAM_ID_BYTES {
                        return Err(SrtFormatError::StreamIdTooLong {
                            len: sid.0.len(),
                            limit: MAX_STREAM_ID_BYTES,
                        });
                    }
                    bw.write_slice(&encode_hs_string_words(&sid.0));
                }
                Self::Congestion(s) | Self::Filter(s) => {
                    bw.write_slice(&encode_hs_string_words(s));
                }
                Self::Group(b) | Self::Unknown { payload: b, .. } => {
                    if !b.len().is_multiple_of(4) {
                        return Err(SrtFormatError::InvalidExtension {
                            ext_type: self.ext_type(),
                            detail: "extension payload must be 4-byte aligned",
                        });
                    }
                    bw.write_slice(b);
                }
            }
        }
        let body_len = body.len();
        if !body_len.is_multiple_of(4) || body_len / 4 > usize::from(u16::MAX) {
            return Err(SrtFormatError::InvalidExtension {
                ext_type: self.ext_type(),
                detail: "extension payload length invalid",
            });
        }
        writer.write_u16_be(self.ext_type());
        writer.write_u16_be((body_len / 4) as u16);
        writer.write_slice(&body);
        Ok(())
    }
}

/// Base SRT HSv4/HSv5 handshake Control Information Field and trailing HSv5 extensions.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_handshake_cif", spec = media_standards::SRT_DRAFT_01)]
pub struct HandshakeCif {
    /// Handshake format version (4 or 5).
    pub version: u32,
    /// Advertised or negotiated encryption key-length indicator.
    #[wire(hex)]
    pub encryption_field: u16,
    /// Bitmask of present HSv5 extensions or magic code `0x4A17` in induction responses.
    #[wire(hex)]
    pub extension_field: u16,
    /// Initial data packet sequence number chosen by the sender.
    pub initial_packet_seq: u32,
    /// Maximum transmission unit size in bytes.
    #[wire(unit = "bytes")]
    pub max_transmission_unit: u32,
    /// Maximum flow-control window size in packets.
    #[wire(unit = "packets")]
    pub max_flow_window_size: u32,
    /// Handshake phase or rejection code.
    #[wire(values = HandshakeType, syntax = "3.2.1", semantics = "4.3")]
    pub handshake_type: HandshakeType,
    /// Sender's SRT socket identifier.
    #[wire(hex)]
    pub srt_socket_id: u32,
    /// Stateless cookie value used during induction and conclusion.
    #[wire(hex)]
    pub syn_cookie: u32,
    /// 16-byte peer IP address field encoded in 32-bit reversed word order.
    pub peer_ip_raw: [u8; 16],
    /// Trailing HSv5 extension TLV blocks present in conclusion/agreement messages.
    pub extensions: Vec<HsExtension>,
}

impl HandshakeCif {
    pub fn peer_ip(&self) -> IpAddr {
        decode_hs_peer_ip(self.peer_ip_raw)
    }

    pub fn hs_req(&self) -> Option<&HsV5Capabilities> {
        self.extensions.iter().find_map(|e| match e {
            HsExtension::HsReq(c) => Some(c),
            _ => None,
        })
    }

    pub fn hs_rsp(&self) -> Option<&HsV5Capabilities> {
        self.extensions.iter().find_map(|e| match e {
            HsExtension::HsRsp(c) => Some(c),
            _ => None,
        })
    }

    pub fn km_req(&self) -> Option<&KmPayload> {
        self.extensions.iter().find_map(|e| match e {
            HsExtension::KmReq(k) => Some(k),
            _ => None,
        })
    }

    pub fn km_rsp(&self) -> Option<&KmPayload> {
        self.extensions.iter().find_map(|e| match e {
            HsExtension::KmRsp(k) => Some(k),
            _ => None,
        })
    }

    pub fn stream_id(&self) -> Option<&str> {
        self.extensions.iter().find_map(|e| match e {
            HsExtension::StreamId(s) => Some(s.0.as_str()),
            _ => None,
        })
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        let version = cursor.u32_be(Self::F.version)?;
        let encryption_field = cursor.u16_be(Self::F.encryption_field)?;
        let extension_field = cursor.u16_be(Self::F.extension_field)?;
        let initial_packet_seq = cursor.u32_be(Self::F.initial_packet_seq)?;
        let max_transmission_unit = cursor.u32_be(Self::F.max_transmission_unit)?;
        let max_flow_window_size = cursor.u32_be(Self::F.max_flow_window_size)?;
        let hs_type_raw = cursor.u32_be(Self::F.handshake_type)?;
        let handshake_type = HandshakeType::from_wire(hs_type_raw);
        let srt_socket_id = cursor.u32_be(Self::F.srt_socket_id)?;
        let syn_cookie = cursor.u32_be(Self::F.syn_cookie)?;
        let peer_ip_raw = cursor.try_map_bytes(Self::F.peer_ip_raw, 16, |b| {
            let mut arr = [0u8; 16];
            arr.copy_from_slice(&b);
            Ok::<_, SrtFormatError>(arr)
        })?;
        let mut extensions = Vec::new();
        if version == 5
            && extension_field != 0
            && extension_field != SRT_MAGIC_CODE
            && !matches!(handshake_type, HandshakeType::Induction)
        {
            let mut seen_types = std::collections::HashSet::new();
            let mut idx = 0u32;
            while cursor.remaining() > 0 {
                if idx as usize >= MAX_HS_EXTENSIONS {
                    return Err(SrtFormatError::TooManyExtensions {
                        count: idx as usize + 1,
                        limit: MAX_HS_EXTENSIONS,
                    });
                }
                let ext =
                    cursor.scope_indexed(Self::F.extensions, idx, HsExtension::decode_wire)?;
                let ext_type = ext.ext_type();
                if !seen_types.insert(ext_type) {
                    return Err(SrtFormatError::InvalidExtension {
                        ext_type,
                        detail: "duplicate extension block",
                    });
                }
                extensions.push(ext);
                idx += 1;
            }
        } else if cursor.remaining() != 0 {
            return Err(SrtFormatError::InvalidHandshake(
                "unexpected trailing bytes after base handshake CIF",
            ));
        }
        Ok(Self {
            version,
            encryption_field,
            extension_field,
            initial_packet_seq,
            max_transmission_unit,
            max_flow_window_size,
            handshake_type,
            srt_socket_id,
            syn_cookie,
            peer_ip_raw,
            extensions,
        })
    }
}

impl WireInspect for HandshakeCif {
    type Error = SrtFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for HandshakeCif {
    type Error = SrtFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for HandshakeCif {
    type Error = SrtFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SrtFormatResult<()> {
        writer.transaction(|w| {
            w.write_u32_be(self.version);
            w.write_u16_be(self.encryption_field);
            w.write_u16_be(self.extension_field);
            w.write_u32_be(self.initial_packet_seq);
            w.write_u32_be(self.max_transmission_unit);
            w.write_u32_be(self.max_flow_window_size);
            w.write_u32_be(self.handshake_type.to_wire());
            w.write_u32_be(self.srt_socket_id);
            w.write_u32_be(self.syn_cookie);
            w.write_slice(&self.peer_ip_raw);
            for ext in &self.extensions {
                ext.encode(w)?;
            }
            Ok(())
        })
    }
}
