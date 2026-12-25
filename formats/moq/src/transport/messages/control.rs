//! Session-level control stream messages.
use std::time::Duration;

use tokio_util::{
    bytes::{Buf, Bytes, BytesMut},
    codec::Decoder,
};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, FramedWireCodec, StructSchema, WireDecode, WireEncode,
    WireFrame, WireInspect,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::RequestId,
    transport::{
        kvp::{decode_single_stream_kvps, encode_single_stream_kvps},
        params::SetupOption,
    },
    varint::{read_varint_u64_cursor, write_varint_u64},
};

use super::{
    ControlStreamMessage, MSG_GOAWAY, MSG_MAX_REQUEST_ID, MSG_REQUESTS_BLOCKED, MSG_SETUP,
    framing::{decode_framed_message, encode_framed_message, peek_framed_len},
};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SetupMessage {
    pub options: Vec<SetupOption>,
}

impl SetupMessage {
    pub fn path(&self) -> Option<&str> {
        self.options.iter().find_map(|o| match o {
            SetupOption::Path(p) => Some(p.as_str()),
            _ => None,
        })
    }

    pub fn max_request_id(&self) -> Option<RequestId> {
        self.options.iter().find_map(|o| match o {
            SetupOption::MaxRequestId(id) => Some(*id),
            _ => None,
        })
    }

    pub fn implementation(&self) -> Option<&str> {
        self.options.iter().find_map(|o| match o {
            SetupOption::MoqtImplementation(s) => Some(s.as_str()),
            _ => None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoawayMessage {
    pub new_session_uri: String,
    pub timeout: Option<Duration>,
}

impl GoawayMessage {
    fn check_uri_len(length: u64) -> MoqFormatResult<usize> {
        if length > 8192 {
            return Err(MoqFormatError::FieldLengthExceeded {
                field: "goaway.new_session_uri",
                length,
                max: 8192,
            });
        }
        Ok(length as usize)
    }
}

impl ControlStreamMessage {
    #[inline]
    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        FramedWireCodec::<Self>::new().decode(buf)
    }

    fn decode_payload<C: ByteCursor>(msg_type: u64, payload: &mut C) -> MoqFormatResult<Self> {
        let f = &Self::F;
        Ok(match msg_type {
            MSG_SETUP => {
                let bytes = payload.remaining_bytes(f.message_payload);
                let mut r = ByteReader::new(bytes);
                let raw_kvps = decode_single_stream_kvps(&mut r, "setup.options")?;
                let options = raw_kvps
                    .into_iter()
                    .map(SetupOption::from_raw)
                    .collect::<MoqFormatResult<Vec<_>>>()?;
                Self::Setup(SetupMessage { options })
            }
            MSG_GOAWAY => {
                let len =
                    payload.try_map_vi64(f.new_session_uri_len, GoawayMessage::check_uri_len)?;
                let raw = payload
                    .bytes(f.new_session_uri, len)
                    .map_err(|e| MoqFormatError::wire_field("goaway.new_session_uri", e))?;
                let new_session_uri = std::str::from_utf8(&raw)
                    .map_err(|source| MoqFormatError::InvalidUtf8 {
                        field: "goaway.new_session_uri",
                        source,
                    })?
                    .to_owned();
                let ms = payload
                    .vi64(f.timeout)
                    .map_err(|e| MoqFormatError::wire_field("goaway.timeout", e))?;
                let timeout = (ms != 0).then(|| Duration::from_millis(ms));
                Self::Goaway(GoawayMessage {
                    new_session_uri,
                    timeout,
                })
            }
            MSG_MAX_REQUEST_ID => {
                let id = RequestId(read_varint_u64_cursor(
                    payload,
                    f.request_id,
                    "max_request_id",
                )?);
                Self::MaxRequestId(id)
            }
            MSG_REQUESTS_BLOCKED => {
                let id = RequestId(read_varint_u64_cursor(
                    payload,
                    f.request_id,
                    "requests_blocked",
                )?);
                Self::RequestsBlocked(id)
            }
            other => {
                return Err(MoqFormatError::ProtocolViolation(format!(
                    "unexpected message type {other:#x} on MOQT control stream"
                )));
            }
        })
    }
}

impl WireEncode for ControlStreamMessage {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::Setup(setup) => encode_framed_message(MSG_SETUP, writer, |body| {
                let mut raw = Vec::with_capacity(setup.options.len());
                for opt in &setup.options {
                    raw.push(opt.to_raw()?);
                }
                encode_single_stream_kvps(&raw, body)
            }),
            Self::Goaway(goaway) => encode_framed_message(MSG_GOAWAY, writer, |body| {
                let length = goaway.new_session_uri.len() as u64;
                GoawayMessage::check_uri_len(length)?;
                // Zero denotes no requested timeout. Do not turn a positive fractional millisecond into zero.
                let ms = u64::try_from(
                    goaway
                        .timeout
                        .unwrap_or_default()
                        .as_nanos()
                        .div_ceil(1_000_000),
                )
                .map_err(|_| {
                    MoqFormatError::ProtocolViolation("GOAWAY timeout exceeds 64 bits".to_owned())
                })?;
                body.write_vi64(length);
                body.write_slice(goaway.new_session_uri.as_bytes());
                body.write_vi64(ms);
                Ok(())
            }),
            Self::MaxRequestId(id) => encode_framed_message(MSG_MAX_REQUEST_ID, writer, |body| {
                write_varint_u64(body, id.0)
            }),
            Self::RequestsBlocked(id) => {
                encode_framed_message(MSG_REQUESTS_BLOCKED, writer, |body| {
                    write_varint_u64(body, id.0)
                })
            }
        }
    }
}

impl WireInspect for ControlStreamMessage {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        decode_framed_message(
            cursor,
            "control",
            (f.message_type, "control.message_type"),
            (f.message_length, "control.message_length"),
            (f.message_payload, "control.message_payload"),
            Self::decode_payload,
        )
    }
}

impl WireDecode for ControlStreamMessage {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireFrame for ControlStreamMessage {
    #[inline]
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        Ok(peek_framed_len(buf))
    }
}

/// Helper used by `SETUP` where options span the entire payload without a leading count varint.
pub fn encode_setup_for_test(opts: &[SetupOption]) -> MoqFormatResult<Bytes> {
    ControlStreamMessage::Setup(SetupMessage {
        options: opts.to_vec(),
    })
    .encode_to_bytes()
}
