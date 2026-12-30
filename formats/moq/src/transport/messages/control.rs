//! The first control frame is SETUP. GOAWAY also has a request-stream form.
use std::time::Duration;

use bytes::{Buf, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, FramedWireCodec, StructSchema, WireDecode, WireEncode,
    WireFrame, WireInspect, WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    transport::params::{SetupOption, duration_ms},
};

use super::{
    ControlStreamMessage, DEFAULT_MAX_CONTROL_MESSAGE_SIZE, MSG_GOAWAY, MSG_SETUP,
    framing::{decode_framed_message, encode_framed_message, peek_framed_len},
};

#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "setup", spec = media_standards::MOQT_23, syntax = "9.1")]
pub struct SetupMessage {
    /// Sender options for this session, ending at the SETUP message boundary.
    #[wire(domain = Structure)]
    pub options: Vec<SetupOption>,
}

impl SetupMessage {
    pub fn path(&self) -> Option<&str> {
        self.options.iter().find_map(|o| match o {
            SetupOption::Path(s) => Some(s.as_str()),
            _ => None,
        })
    }

    pub fn authority(&self) -> Option<&str> {
        self.options.iter().find_map(|o| match o {
            SetupOption::Authority(s) => Some(s.as_str()),
            _ => None,
        })
    }

    pub fn implementation(&self) -> Option<&str> {
        self.options.iter().find_map(|o| match o {
            SetupOption::MoqtImplementation(s) => std::str::from_utf8(s).ok(),
            _ => None,
        })
    }

    pub fn max_auth_token_cache_size(&self) -> u64 {
        self.options
            .iter()
            .find_map(|o| match o {
                SetupOption::MaxAuthTokenCacheSize(n) => Some(*n),
                _ => None,
            })
            .unwrap_or(0)
    }

    pub fn max_filter_ranges(&self) -> u64 {
        self.options
            .iter()
            .find_map(|o| match o {
                SetupOption::MaxFilterRanges(n) => Some(*n),
                _ => None,
            })
            .unwrap_or(0)
    }

    pub fn max_request_updates(&self) -> u64 {
        self.options
            .iter()
            .find_map(|o| match o {
                SetupOption::MaxRequestUpdates(n) => Some(*n),
                _ => None,
            })
            .unwrap_or(0)
    }

    pub fn max_control_message_size(&self) -> u64 {
        self.options
            .iter()
            .find_map(|o| match o {
                SetupOption::MaxControlMessageSize(n) => Some(*n),
                _ => None,
            })
            .unwrap_or(DEFAULT_MAX_CONTROL_MESSAGE_SIZE)
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "goaway", spec = media_standards::MOQT_23, syntax = "9.2")]
#[wire_transient(
    new_session_uri_len,
    domain = Numeric,
    doc = "Byte length of the optional replacement session URI.",
    unit = "bytes"
)]
pub struct GoawayMessage {
    /// Replacement session URI, or an empty string when no replacement is offered.
    #[wire(domain = Text)]
    pub new_session_uri: String,
    /// A zero on the wire means the sender requests no specific timeout.
    #[wire(domain = Numeric, unit = "ms")]
    pub timeout: Option<Duration>,
}

impl std::fmt::Debug for GoawayMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoawayMessage")
            .field("uri_length", &self.new_session_uri.len())
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl GoawayMessage {
    const MAX_URI_BYTES: u64 = 8192;

    fn check_uri_len(length: u64) -> MoqFormatResult<usize> {
        if length > Self::MAX_URI_BYTES {
            return Err(MoqFormatError::FieldLengthExceeded {
                field: "goaway.new_session_uri",
                length,
                max: Self::MAX_URI_BYTES,
            });
        }
        Ok(length as usize)
    }

    pub(super) fn decode_body<C: ByteCursor>(c: &mut C) -> MoqFormatResult<Self> {
        let f = Self::F;
        let len = c.try_map_vi64(f.new_session_uri_len, Self::check_uri_len)?;
        let new_session_uri = c.try_map_bytes(f.new_session_uri, len, |raw| {
            std::str::from_utf8(&raw)
                .map(str::to_owned)
                .map_err(|source| MoqFormatError::InvalidUtf8 {
                    field: "goaway.new_session_uri",
                    source,
                })
        })?;
        let ms = c
            .vi64(f.timeout)
            .map_err(|e| MoqFormatError::wire_field("goaway.timeout", e))?;
        Ok(Self {
            new_session_uri,
            timeout: (ms != 0).then(|| Duration::from_millis(ms)),
        })
    }

    pub(super) fn encode_body(&self, w: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        let length = self.new_session_uri.len() as u64;
        Self::check_uri_len(length)?;
        let timeout = duration_ms(self.timeout.unwrap_or_default(), "goaway.timeout")?;
        w.write_vi64(length);
        w.write_slice(self.new_session_uri.as_bytes());
        w.write_vi64(timeout);
        Ok(())
    }
}

impl ControlStreamMessage {
    const fn descriptor(&self) -> (u64, &'static str) {
        match self {
            Self::Setup(_) => (MSG_SETUP, "SETUP"),
            Self::Goaway(_) => (MSG_GOAWAY, "GOAWAY"),
        }
    }

    pub const fn message_type(&self) -> u64 {
        self.descriptor().0
    }

    /// Stable MOQT name for control traces and the analyzer.
    pub const fn message_name(&self) -> &'static str {
        self.descriptor().1
    }

    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        FramedWireCodec::<Self>::new().decode_frame(buf)
    }

    fn decode_payload<C: ByteCursor>(kind: u64, body: &mut C) -> MoqFormatResult<Self> {
        match kind {
            MSG_SETUP => Ok(Self::Setup(SetupMessage {
                options: body.scope(SetupMessage::F.options, SetupOption::decode_options)?,
            })),
            MSG_GOAWAY => GoawayMessage::decode_body(body).map(Self::Goaway),
            other => Err(MoqFormatError::UnexpectedMessage(other)),
        }
    }
}

impl WireEncode for ControlStreamMessage {
    type Error = MoqFormatError;
    fn encode(&self, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        encode_framed_message(self.message_type(), writer, |body| match self {
            Self::Setup(setup) => SetupOption::encode_options(&setup.options, body),
            Self::Goaway(goaway) => goaway.encode_body(body),
        })
    }
}

impl WireInspect for ControlStreamMessage {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> MoqFormatResult<Self> {
        let f = Self::F;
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
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MoqFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireFrame for ControlStreamMessage {
    fn peek_frame_len(buf: &[u8]) -> MoqFormatResult<Option<usize>> {
        peek_framed_len(buf)
    }
}
