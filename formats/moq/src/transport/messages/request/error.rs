//! Shared reason phrases (§8.5) and REQUEST_ERROR detail KVPs (§9.4.2).
use bytes::{Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteWriter, FieldSpec, InspectLabel, InspectValues, WireEncode, WireInspect,
    WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::TrackNamespace,
    transport::{
        error_codes::RequestErrorCode,
        kvp::{
            GREASE_START, RawKeyValuePair, RawParamValue, decode_key_value_pairs, decode_value,
            encode_single_stream_kvps,
        },
        messages::{
            MSG_FETCH, MSG_PUBLISH, MSG_PUBLISH_NAMESPACE, MSG_SUBSCRIBE, MSG_SUBSCRIBE_NAMESPACE,
            MSG_SUBSCRIBE_TRACKS, MSG_TRACK_STATUS,
        },
    },
};

const MAX_REASON_BYTES: u64 = 1024;

fn check_reason_len(length: u64) -> MoqFormatResult<usize> {
    if length > MAX_REASON_BYTES {
        return Err(MoqFormatError::FieldLengthExceeded {
            field: "reason_phrase",
            length,
            max: MAX_REASON_BYTES,
        });
    }
    Ok(length as usize)
}

pub(super) fn write_reason(w: &mut ByteWriter<'_>, reason: &str) -> MoqFormatResult<()> {
    let len = check_reason_len(reason.len() as u64)?;
    w.write_vi64(len as u64);
    w.write_slice(reason.as_bytes());
    Ok(())
}

pub(super) fn read_reason<C: ByteCursor>(
    c: &mut C,
    length: FieldSpec,
    reason: FieldSpec,
) -> MoqFormatResult<String> {
    let len = c.try_map_vi64(length, check_reason_len)?;
    c.try_map_bytes(reason, len, |bytes| {
        std::str::from_utf8(&bytes)
            .map(str::to_owned)
            .map_err(|source| MoqFormatError::InvalidUtf8 {
                field: "reason_phrase",
                source,
            })
    })
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "moqt_redirect", spec = media_standards::MOQT_23, syntax = "9.4.2.1")]
#[wire_transient(
    connect_uri_len,
    domain = Numeric,
    doc = "Byte length of the redirect URI. Zero reuses the current URI.",
    unit = "bytes"
)]
#[wire_transient(
    track_name_len,
    domain = Numeric,
    doc = "Byte length of the redirect track name, zero for a namespace redirect.",
    unit = "bytes"
)]
pub struct Redirect {
    /// Empty means reuse the current session URI.
    #[wire(domain = Text)]
    pub connect_uri: String,
    /// Replacement namespace or namespace prefix for the redirected request.
    #[wire(domain = Structure, syntax = "8.7")]
    pub namespace: TrackNamespace,
    /// Empty, and only empty, for a namespace-scoped redirect.
    #[wire(domain = Identifier)]
    pub track_name: Bytes,
}

impl std::fmt::Debug for Redirect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redirect")
            .field("has_uri", &!self.connect_uri.is_empty())
            .field("namespace_fields", &self.namespace.0.len())
            .field("track_name_length", &self.track_name.len())
            .finish()
    }
}

impl Redirect {
    fn check_name_len(namespace: &TrackNamespace, name_len: u64) -> MoqFormatResult<usize> {
        let length = namespace
            .0
            .iter()
            .fold(name_len, |n, field| n.saturating_add(field.len() as u64));
        if length > TrackNamespace::MAX_NAME_BYTES {
            return Err(MoqFormatError::FieldLengthExceeded {
                field: "redirect.full_track_name",
                length,
                max: TrackNamespace::MAX_NAME_BYTES,
            });
        }
        Ok(name_len as usize)
    }

    fn decode<C: ByteCursor>(c: &mut C) -> MoqFormatResult<Self> {
        let f = Self::F;
        let len = c.try_map_vi64(f.connect_uri_len, |length| {
            usize::try_from(length).map_err(|_| MoqFormatError::FieldLengthExceeded {
                field: "redirect.connect_uri",
                length,
                max: usize::MAX as u64,
            })
        })?;
        let connect_uri = c.try_map_bytes(f.connect_uri, len, |bytes| {
            std::str::from_utf8(&bytes)
                .map(str::to_owned)
                .map_err(|source| MoqFormatError::InvalidUtf8 {
                    field: "redirect.connect_uri",
                    source,
                })
        })?;
        let namespace = c.scope(f.namespace, TrackNamespace::decode_wire)?;
        let len = c.try_map_vi64(f.track_name_len, |n| Self::check_name_len(&namespace, n))?;
        let track_name = c.bytes(f.track_name, len)?;
        if c.has_remaining() {
            return Err(MoqFormatError::KeyValueFormatting(
                "trailing REDIRECT data".into(),
            ));
        }
        Ok(Self {
            connect_uri,
            namespace,
            track_name,
        })
    }

    fn encode(&self) -> MoqFormatResult<Bytes> {
        let mut buf = BytesMut::new();
        let mut w = ByteWriter::new(&mut buf);
        w.write_vi64(self.connect_uri.len() as u64);
        w.write_slice(self.connect_uri.as_bytes());
        self.namespace.encode(&mut w)?;
        let len = Self::check_name_len(&self.namespace, self.track_name.len() as u64)?;
        w.write_vi64(len as u64);
        w.write_slice(&self.track_name);
        Ok(buf.freeze())
    }
}

#[derive(Clone, PartialEq, Eq, InspectLabel)]
pub enum ErrorDetail {
    Redirect(Redirect),
    UnsupportedProperty(u64),
    /// Unknown and non-applicable details are ignored semantically.
    Ignored(RawKeyValuePair),
}

wire_codec::value_table! {
    ErrorDetailType, "moqt.23.error_detail", media_standards::MOQT_23, "16.11",
    [
        (Exact(ErrorDetail::REDIRECT), Assigned, "REDIRECT", "Alternative location for a redirected request."),
        (Exact(ErrorDetail::UNSUPPORTED_PROPERTY), Assigned, "UNSUPPORTED_PROPERTY", "Property type causing an unsupported extension error."),
        (Exact(GREASE_START), Reserved, "Reserved", "First reserved grease identifier."),
    ]
}

impl InspectValues for ErrorDetail {
    const TABLE: &'static wire_codec::ValueTable = ErrorDetailType::TABLE;
}

impl std::fmt::Debug for ErrorDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Redirect(target) => target.fmt(f),
            Self::UnsupportedProperty(key) => {
                f.debug_tuple("UnsupportedProperty").field(key).finish()
            }
            Self::Ignored(pair) => f.debug_tuple("Ignored").field(&pair.key).finish(),
        }
    }
}

impl ErrorDetail {
    const REDIRECT: u64 = 0x01;
    const UNSUPPORTED_PROPERTY: u64 = 0x02;

    fn decode<C: ByteCursor>(
        c: &mut C,
        code: RequestErrorCode,
        key: u64,
        length: Option<usize>,
    ) -> MoqFormatResult<Self> {
        if let (RequestErrorCode::Redirect, Self::REDIRECT, Some(len)) = (code, key, length) {
            return c
                .sub_bytes(RawKeyValuePair::F.value, len, Redirect::decode)
                .map(Self::Redirect);
        }
        decode_value(c, key, length, |pair| match (code, key, &pair.value) {
            (
                RequestErrorCode::UnsupportedExtension,
                Self::UNSUPPORTED_PROPERTY,
                RawParamValue::VarInt(n),
            ) => Ok(Self::UnsupportedProperty(*n)),
            _ => Ok(Self::Ignored(pair)),
        })
    }

    fn to_raw(&self, code: RequestErrorCode) -> MoqFormatResult<RawKeyValuePair> {
        match (code, self) {
            (RequestErrorCode::Redirect, Self::Redirect(target)) => {
                RawKeyValuePair::odd(Self::REDIRECT, target.encode()?)
            }
            (RequestErrorCode::UnsupportedExtension, Self::UnsupportedProperty(n)) => {
                RawKeyValuePair::even(Self::UNSUPPORTED_PROPERTY, *n)
            }
            (_, Self::Ignored(pair))
                if !matches!(pair.key, Self::REDIRECT | Self::UNSUPPORTED_PROPERTY) =>
            {
                Ok(pair.clone())
            }
            _ => Err(MoqFormatError::InvalidField("request_error.details")),
        }
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "request_error", spec = media_standards::MOQT_23, syntax = "9.4.1")]
#[wire_transient(
    reason_len,
    domain = Numeric,
    doc = "Number of UTF-8 bytes in the following reason phrase.",
    unit = "bytes",
    syntax = "8.5"
)]
pub struct RequestErrorMessage {
    /// Machine-readable reason the request was rejected.
    #[wire(values = RequestErrorCode, syntax = "12.3")]
    pub error_code: RequestErrorCode,
    /// Encoded as milliseconds plus one. Zero on the wire discourages retry.
    #[wire(domain = Numeric, name = "retry_interval", unit = "ms")]
    pub retry_interval_ms: Option<u64>,
    /// UTF-8 text explaining the rejection to a human reader.
    #[wire(domain = Text, name = "reason", syntax = "8.5")]
    pub reason_phrase: String,
    /// Additional error information permitted for this code, in key order.
    #[wire(domain = Structure, syntax = "9.4.2")]
    pub details: Vec<ErrorDetail>,
}

impl std::fmt::Debug for RequestErrorMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestErrorMessage")
            .field("error_code", &self.error_code)
            .field("retry_interval_ms", &self.retry_interval_ms)
            .field("reason_length", &self.reason_phrase.len())
            .field("detail_count", &self.details.len())
            .finish()
    }
}

impl RequestErrorMessage {
    pub fn redirect(&self) -> Option<&Redirect> {
        self.details.iter().find_map(|d| match d {
            ErrorDetail::Redirect(target) => Some(target),
            _ => None,
        })
    }

    fn check_redirect(&self) -> MoqFormatResult<()> {
        if self.error_code == RequestErrorCode::Redirect {
            let count = self
                .details
                .iter()
                .filter(|d| matches!(d, ErrorDetail::Redirect(_)))
                .count();
            if count != 1 {
                return Err(MoqFormatError::MalformedMessage(
                    "REDIRECT requires one redirect detail",
                ));
            }
        }
        Ok(())
    }

    pub fn validate_for(&self, request_type: u64) -> MoqFormatResult<()> {
        self.check_redirect()?;
        match self.error_code {
            RequestErrorCode::NamespaceTooLarge
                if !matches!(request_type, MSG_SUBSCRIBE_NAMESPACE | MSG_SUBSCRIBE_TRACKS) =>
            {
                return Err(MoqFormatError::InvalidField(
                    "request_error.namespace_too_large",
                ));
            }
            RequestErrorCode::ConflictingFilters if request_type != MSG_SUBSCRIBE_TRACKS => {
                return Err(MoqFormatError::InvalidField(
                    "request_error.conflicting_filters",
                ));
            }
            _ => {}
        }
        if let Some(redirect) = self.redirect() {
            let namespace_only = matches!(
                request_type,
                MSG_SUBSCRIBE_NAMESPACE | MSG_PUBLISH_NAMESPACE | MSG_SUBSCRIBE_TRACKS
            );
            let track_scoped = matches!(
                request_type,
                MSG_SUBSCRIBE | MSG_FETCH | MSG_TRACK_STATUS | MSG_PUBLISH
            );
            if (!namespace_only && !track_scoped)
                || namespace_only != redirect.track_name.is_empty()
            {
                return Err(MoqFormatError::InvalidField("redirect.track_name"));
            }
        }
        Ok(())
    }

    pub(super) fn encode_body(&self, w: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        self.check_redirect()?;
        w.write_vi64(self.error_code.to_code());
        let retry = match self.retry_interval_ms {
            None => 0,
            Some(ms) => ms
                .checked_add(1)
                .ok_or(MoqFormatError::InvalidField("request_error.retry_interval"))?,
        };
        w.write_vi64(retry);
        write_reason(w, &self.reason_phrase)?;
        let mut seen = std::collections::HashSet::new();
        let mut pairs = Vec::new();
        for detail in &self.details {
            let pair = detail.to_raw(self.error_code)?;
            if pair.key != ErrorDetail::UNSUPPORTED_PROPERTY && !seen.insert(pair.key) {
                return Err(MoqFormatError::InvalidField("duplicate error detail"));
            }
            pairs.push(pair);
        }
        encode_single_stream_kvps(&pairs, w)
    }

    pub(super) fn decode_body<C: ByteCursor>(c: &mut C) -> MoqFormatResult<Self> {
        let f = Self::F;
        let error_code = c.try_map_vi64(f.error_code, |code| {
            Ok::<_, MoqFormatError>(RequestErrorCode::from_code(code))
        })?;
        let retry_interval_ms = c.vi64(f.retry_interval_ms)?.checked_sub(1);
        let reason_phrase = read_reason(c, f.reason_len, f.reason_phrase)?;
        let details = c.scope(f.details, |c| {
            decode_key_value_pairs(
                c,
                "request_error.details",
                RawKeyValuePair::F.error_detail_key,
                |c, key, len| ErrorDetail::decode(c, error_code, key, len),
            )
        })?;
        let msg = Self {
            error_code,
            retry_interval_ms,
            reason_phrase,
            details,
        };
        msg.check_redirect()?;
        Ok(msg)
    }
}
