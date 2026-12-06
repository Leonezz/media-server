//! Zero-I/O HTTP/3 Extended CONNECT and WebTransport stream/datagram framing (`draft-ietf-webtrans-http3`).

pub mod qpack;

use tokio_util::bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    varint::QuicVarInt,
    webtransport::qpack::{HeaderField, decode_qpack_headers, encode_qpack_headers},
};

/// Unidirectional HTTP/3 stream types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum H3UniStreamType {
    Control,
    Push,
    QpackEncoder,
    QpackDecoder,
    WebTransport,
    Unknown(u64),
}

impl H3UniStreamType {
    pub const ID_CONTROL: u64 = 0x00;
    pub const ID_PUSH: u64 = 0x01;
    pub const ID_QPACK_ENCODER: u64 = 0x02;
    pub const ID_QPACK_DECODER: u64 = 0x03;
    pub const ID_WEBTRANSPORT_UNI: u64 = 0x54;

    pub const fn from_wire(v: u64) -> Self {
        match v {
            Self::ID_CONTROL => Self::Control,
            Self::ID_PUSH => Self::Push,
            Self::ID_QPACK_ENCODER => Self::QpackEncoder,
            Self::ID_QPACK_DECODER => Self::QpackDecoder,
            Self::ID_WEBTRANSPORT_UNI => Self::WebTransport,
            other => Self::Unknown(other),
        }
    }

    pub const fn to_wire(self) -> u64 {
        match self {
            Self::Control => Self::ID_CONTROL,
            Self::Push => Self::ID_PUSH,
            Self::QpackEncoder => Self::ID_QPACK_ENCODER,
            Self::QpackDecoder => Self::ID_QPACK_DECODER,
            Self::WebTransport => Self::ID_WEBTRANSPORT_UNI,
            Self::Unknown(v) => v,
        }
    }
}

/// Signal value prefixing bidirectional WebTransport streams (`0x41`).
pub const H3_FRAME_WEBTRANSPORT_BI_STREAM: u64 = 0x41;

/// Normative HTTP/3 `SETTINGS` identifiers used for WebTransport negotiation.
pub const H3_SETTING_QPACK_MAX_TABLE_CAPACITY: u64 = 0x01;
pub const H3_SETTING_MAX_FIELD_SECTION_SIZE: u64 = 0x06;
pub const H3_SETTING_QPACK_BLOCKED_STREAMS: u64 = 0x07;
pub const H3_SETTING_ENABLE_CONNECT_PROTOCOL: u64 = 0x08;
pub const H3_SETTING_H3_DATAGRAM: u64 = 0x33;
pub const H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT04: u64 = 0x2b60_3742;
pub const H3_SETTING_WEBTRANSPORT_MAX_SESSIONS: u64 = 0xc671_706a;
pub const H3_SETTING_WT_MAX_SESSIONS_DRAFT14: u64 = 0x14e9_cd29;
pub const H3_SETTING_WT_ENABLED: u64 = 0x2c7c_f000;

/// Strongly-typed HTTP/3 Control / Request stream frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum H3Frame {
    Data(Bytes),
    Headers(Vec<HeaderField>),
    Settings(Vec<(u64, u64)>),
    Goaway(u64),
    Unknown { frame_type: u64, payload: Bytes },
}

impl H3Frame {
    pub const TYPE_DATA: u64 = 0x00;
    pub const TYPE_HEADERS: u64 = 0x01;
    pub const TYPE_SETTINGS: u64 = 0x04;
    pub const TYPE_GOAWAY: u64 = 0x07;

    /// Build the canonical server HTTP/3 Control Stream initial bytes (`StreamType(0x00)` + `SETTINGS`).
    pub fn encode_server_control_stream_init() -> Bytes {
        let mut buf = BytesMut::with_capacity(64);
        QuicVarInt(H3UniStreamType::ID_CONTROL)
            .write_buf(&mut buf)
            .unwrap();
        let settings = Self::Settings(vec![
            (H3_SETTING_QPACK_MAX_TABLE_CAPACITY, 0),
            (H3_SETTING_MAX_FIELD_SECTION_SIZE, 16384),
            (H3_SETTING_QPACK_BLOCKED_STREAMS, 0),
            (H3_SETTING_ENABLE_CONNECT_PROTOCOL, 1),
            (H3_SETTING_H3_DATAGRAM, 1),
            (H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT04, 1),
            (H3_SETTING_WEBTRANSPORT_MAX_SESSIONS, 16),
            (H3_SETTING_WT_MAX_SESSIONS_DRAFT14, 16),
            (H3_SETTING_WT_ENABLED, 1),
        ]);
        settings.encode(&mut buf).unwrap();
        buf.freeze()
    }

    pub fn encode<B: BufMut>(&self, buf: &mut B) -> MoqFormatResult<()> {
        match self {
            Self::Data(b) => {
                QuicVarInt(Self::TYPE_DATA).write_buf(buf)?;
                QuicVarInt::new(b.len() as u64)?.write_buf(buf)?;
                buf.put_slice(b);
            }
            Self::Headers(fields) => {
                let mut qpack_block = BytesMut::with_capacity(64);
                encode_qpack_headers(fields, &mut qpack_block);
                QuicVarInt(Self::TYPE_HEADERS).write_buf(buf)?;
                QuicVarInt::new(qpack_block.len() as u64)?.write_buf(buf)?;
                buf.put_slice(&qpack_block);
            }
            Self::Settings(pairs) => {
                let mut payload = BytesMut::with_capacity(pairs.len() * 8);
                for &(k, v) in pairs {
                    QuicVarInt::new(k)?.write_buf(&mut payload)?;
                    QuicVarInt::new(v)?.write_buf(&mut payload)?;
                }
                QuicVarInt(Self::TYPE_SETTINGS).write_buf(buf)?;
                QuicVarInt::new(payload.len() as u64)?.write_buf(buf)?;
                buf.put_slice(&payload);
            }
            Self::Goaway(id) => {
                let len = QuicVarInt::encoded_len(*id) as u64;
                QuicVarInt(Self::TYPE_GOAWAY).write_buf(buf)?;
                QuicVarInt::new(len)?.write_buf(buf)?;
                QuicVarInt::new(*id)?.write_buf(buf)?;
            }
            Self::Unknown {
                frame_type,
                payload,
            } => {
                QuicVarInt::new(*frame_type)?.write_buf(buf)?;
                QuicVarInt::new(payload.len() as u64)?.write_buf(buf)?;
                buf.put_slice(payload);
            }
        }
        Ok(())
    }

    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        let mut slice = buf.as_ref();
        let start_len = slice.len();

        let Some(ft_vi) = QuicVarInt::try_read_buf(&mut slice) else {
            return Ok(None);
        };
        let Some(len_vi) = QuicVarInt::try_read_buf(&mut slice) else {
            return Ok(None);
        };
        let frame_len = len_vi.0 as usize;
        if slice.len() < frame_len {
            return Ok(None);
        }
        let header_consumed = start_len - slice.len();
        buf.advance(header_consumed);
        let mut payload = buf.split_to(frame_len).freeze();

        match ft_vi.0 {
            Self::TYPE_DATA => Ok(Some(Self::Data(payload))),
            Self::TYPE_HEADERS => {
                let headers = decode_qpack_headers(&payload)?;
                Ok(Some(Self::Headers(headers)))
            }
            Self::TYPE_SETTINGS => {
                let mut settings = Vec::new();
                while payload.has_remaining() {
                    let k = QuicVarInt::read_buf(&mut payload, "h3.settings.id")?.0;
                    if matches!(k, 0x02..=0x05) {
                        return Err(MoqFormatError::WebTransportFraming(format!(
                            "reserved HTTP/2 setting {k:#x} in HTTP/3 SETTINGS"
                        )));
                    }
                    let v = QuicVarInt::read_buf(&mut payload, "h3.settings.val")?.0;
                    settings.push((k, v));
                }
                Ok(Some(Self::Settings(settings)))
            }
            Self::TYPE_GOAWAY => {
                let id = QuicVarInt::read_buf(&mut payload, "h3.goaway.id")?.0;
                Ok(Some(Self::Goaway(id)))
            }
            other => Ok(Some(Self::Unknown {
                frame_type: other,
                payload,
            })),
        }
    }
}

/// Validated WebTransport Extended CONNECT request parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebTransportConnectRequest {
    pub authority: String,
    pub path: String,
    pub available_protocols: Vec<String>,
}

impl WebTransportConnectRequest {
    pub fn from_headers(headers: &[HeaderField]) -> MoqFormatResult<Self> {
        let mut method = None;
        let mut protocol = None;
        let mut scheme = None;
        let mut authority = None;
        let mut path = None;
        let mut available_protocols = Vec::new();

        for h in headers {
            match h.name.as_str() {
                ":method" => method = Some(h.value.as_str()),
                ":protocol" => protocol = Some(h.value.as_str()),
                ":scheme" => scheme = Some(h.value.as_str()),
                ":authority" => authority = Some(h.value.clone()),
                ":path" => path = Some(h.value.clone()),
                "wt-available-protocols" => {
                    for item in h.value.split(',') {
                        let cleaned = item.trim().trim_matches('"');
                        if !cleaned.is_empty() {
                            available_protocols.push(cleaned.to_owned());
                        }
                    }
                }
                _ => {}
            }
        }

        if method != Some("CONNECT") {
            return Err(MoqFormatError::WebTransportFraming(format!(
                "expected :method = CONNECT, got {method:?}"
            )));
        }
        if !matches!(protocol, Some("webtransport" | "webtransport-h3")) {
            return Err(MoqFormatError::WebTransportFraming(format!(
                "expected :protocol = webtransport, got {protocol:?}"
            )));
        }
        if scheme != Some("https") {
            return Err(MoqFormatError::WebTransportFraming(format!(
                "expected :scheme = https, got {scheme:?}"
            )));
        }

        Ok(Self {
            authority: authority.unwrap_or_default(),
            path: path.unwrap_or_else(|| "/".to_owned()),
            available_protocols,
        })
    }

    pub fn encode_accept_response(selected_protocol: Option<&str>) -> MoqFormatResult<Bytes> {
        let mut headers = vec![
            HeaderField::new(":status", "200"),
            HeaderField::new("sec-webtransport-http3-draft", "draft02"),
        ];
        if let Some(proto) = selected_protocol {
            headers.push(HeaderField::new("wt-protocol", format!("\"{proto}\"")));
        }
        let mut buf = BytesMut::with_capacity(64);
        H3Frame::Headers(headers).encode(&mut buf)?;
        Ok(buf.freeze())
    }
}

/// Write WebTransport unidirectional stream prefix (`0x54` + `session_id`).
pub fn write_wt_uni_header<B: BufMut>(session_id: u64, buf: &mut B) -> MoqFormatResult<()> {
    QuicVarInt(H3UniStreamType::ID_WEBTRANSPORT_UNI).write_buf(buf)?;
    QuicVarInt::new(session_id)?.write_buf(buf)
}

/// Write WebTransport bidirectional stream prefix (`0x41` + `session_id`).
pub fn write_wt_bi_header<B: BufMut>(session_id: u64, buf: &mut B) -> MoqFormatResult<()> {
    QuicVarInt(H3_FRAME_WEBTRANSPORT_BI_STREAM).write_buf(buf)?;
    QuicVarInt::new(session_id)?.write_buf(buf)
}

/// Prepend RFC 9297 Quarter Stream ID (`session_id / 4`) to an HTTP/3 WebTransport datagram.
pub fn encode_wt_datagram(session_id: u64, payload: &[u8]) -> MoqFormatResult<Bytes> {
    let qid = session_id / 4;
    let mut buf = BytesMut::with_capacity(QuicVarInt::encoded_len(qid) + payload.len());
    QuicVarInt::new(qid)?.write_buf(&mut buf)?;
    buf.put_slice(payload);
    Ok(buf.freeze())
}

/// Strip RFC 9297 Quarter Stream ID from an incoming HTTP/3 WebTransport datagram, returning `(session_id, payload)`.
pub fn decode_wt_datagram(mut dgram: Bytes) -> MoqFormatResult<(u64, Bytes)> {
    let qid = QuicVarInt::read_buf(&mut dgram, "wt_datagram.quarter_stream_id")?.0;
    Ok((qid * 4, dgram))
}
