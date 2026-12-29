//! WebTransport stream association and RFC 9297 §2.1 datagram framing.
//! These identifiers always use QUIC varints, even when carrying MOQT vi64 data.

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    varint::{QUIC_VARINT_MAX, QuicVarInt, write_varint_u64},
};

use super::{H3_FRAME_WEBTRANSPORT_BI_STREAM, H3UniStreamType, framing};

/// A session is identified by a client-initiated bidirectional CONNECT stream.
fn validate_session_id(id: u64) -> MoqFormatResult<u64> {
    QuicVarInt::new(id)?;
    if !id.is_multiple_of(4) {
        return Err(framing("invalid WebTransport CONNECT stream ID"));
    }
    Ok(id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "webtransport.stream_kind", spec = media_standards::WEBTRANSPORT_HTTP3_17, clause = "4")]
pub enum WebTransportStreamKind {
    #[inspect(value = 0x54)]
    Uni,
    #[inspect(value = 0x41)]
    Bi,
}

impl TryFrom<u64> for WebTransportStreamKind {
    type Error = MoqFormatError;

    fn try_from(value: u64) -> MoqFormatResult<Self> {
        match value {
            H3UniStreamType::ID_WEBTRANSPORT_UNI => Ok(Self::Uni),
            H3_FRAME_WEBTRANSPORT_BI_STREAM => Ok(Self::Bi),
            _ => Err(framing("invalid WebTransport stream prefix")),
        }
    }
}

impl From<WebTransportStreamKind> for u64 {
    fn from(kind: WebTransportStreamKind) -> Self {
        match kind {
            WebTransportStreamKind::Uni => H3UniStreamType::ID_WEBTRANSPORT_UNI,
            WebTransportStreamKind::Bi => H3_FRAME_WEBTRANSPORT_BI_STREAM,
        }
    }
}

/// Only the initiating direction has a prefix. WT_STREAM has no frame length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "webtransport_stream_header", spec = media_standards::WEBTRANSPORT_HTTP3_17, syntax = "4")]
pub struct WebTransportStreamHeader {
    /// HTTP/3 stream type on a uni stream or initial signal value on a bidi stream.
    #[wire(values = WebTransportStreamKind)]
    pub kind: WebTransportStreamKind,
    /// The associated CONNECT stream ID, in full.
    #[wire(domain = Identifier)]
    pub session_id: u64,
}

impl WireInspect for WebTransportStreamHeader {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> MoqFormatResult<Self> {
        Ok(Self {
            kind: cursor.try_map_quic_varint(Self::F.kind, WebTransportStreamKind::try_from)?,
            session_id: cursor.try_map_quic_varint(Self::F.session_id, validate_session_id)?,
        })
    }
}

impl WireDecode for WebTransportStreamHeader {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MoqFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for WebTransportStreamHeader {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        validate_session_id(self.session_id)?;
        writer.transaction(|writer| {
            write_varint_u64(writer, self.kind.into())?;
            write_varint_u64(writer, self.session_id)
        })
    }
}

pub fn write_wt_uni_header(session_id: u64, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
    WebTransportStreamHeader {
        kind: WebTransportStreamKind::Uni,
        session_id,
    }
    .encode(writer)
}

pub fn write_wt_bi_header(session_id: u64, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
    WebTransportStreamHeader {
        kind: WebTransportStreamKind::Bi,
        session_id,
    }
    .encode(writer)
}

/// A session datagram prefixed by its Quarter Stream ID, at most 2^60 - 1.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "webtransport_datagram",
    spec = media_standards::RFC9297,
    syntax = "2.1",
    reference(spec = media_standards::WEBTRANSPORT_HTTP3_17, clause = "4.5", role = semantics)
)]
pub struct WebTransportDatagram {
    /// Stream ID of the CONNECT request that established this session, divided by four.
    #[wire(domain = Identifier)]
    pub quarter_stream_id: u64,
    /// Unmodified WebTransport datagram bytes following the Quarter Stream ID.
    #[wire(domain = Opaque)]
    pub payload: Bytes,
}

impl std::fmt::Debug for WebTransportDatagram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebTransportDatagram")
            .field("quarter_stream_id", &self.quarter_stream_id)
            .field("payload_bytes", &self.payload.len())
            .finish()
    }
}

impl WireInspect for WebTransportDatagram {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> MoqFormatResult<Self> {
        let quarter_stream_id = cursor.try_map_quic_varint(Self::F.quarter_stream_id, |qid| {
            if qid > QUIC_VARINT_MAX / 4 {
                return Err(framing("Quarter Stream ID exceeds a QUIC stream ID"));
            }
            Ok(qid)
        })?;
        Ok(Self {
            quarter_stream_id,
            payload: cursor.remaining_bytes(Self::F.payload),
        })
    }
}

impl WireDecode for WebTransportDatagram {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MoqFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

pub fn encode_wt_datagram(session_id: u64, payload: &[u8]) -> MoqFormatResult<Bytes> {
    let qid = validate_session_id(session_id)? / 4;
    let mut buf = BytesMut::with_capacity(QuicVarInt::encoded_len(qid) + payload.len());
    let mut writer = ByteWriter::new(&mut buf);
    write_varint_u64(&mut writer, qid)?;
    writer.write_slice(payload);
    Ok(buf.freeze())
}

pub fn decode_wt_datagram(dgram: Bytes) -> MoqFormatResult<(u64, Bytes)> {
    let datagram = WebTransportDatagram::decode_exact(dgram)?;
    Ok((datagram.quarter_stream_id * 4, datagram.payload))
}
