use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::{GroupId, Location, PublisherPriority, RequestId, SubscriberPriority},
    transport::kvp::{RawKeyValuePair, RawParamValue, decode_counted_kvps, encode_counted_kvps},
    varint::{QuicVarInt, read_varint_u64_cursor, read_vi64_cursor, write_varint_u64},
};

/// Authorization token alias operations.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "auth_token", spec = media_standards::MOQT_23, syntax = "8.9", semantics = "9.1.4")]
#[wire_transient(
    alias_type,
    doc = "Variable-length operation selector for the peer token cache (0x0 DELETE, 0x1 REGISTER, 0x2 USE_ALIAS, 0x3 USE_VALUE)."
)]
#[wire_transient(
    alias,
    doc = "Variable-length cache identifier present in DELETE (0x0), REGISTER (0x1), and USE_ALIAS (0x2) token payloads."
)]
#[wire_transient(
    token_type,
    doc = "Variable-length application-defined token format identifier present in REGISTER (0x1) and USE_VALUE (0x3) payloads."
)]
#[wire_transient(
    token_value,
    doc = "Remaining unframed authorization token bytes present in REGISTER (0x1) and USE_VALUE (0x3) payloads."
)]
pub enum AuthToken {
    /// `DELETE` (`0x0`): Evict `alias` from peer token cache.
    Delete { alias: u64 },
    /// `REGISTER` (`0x1`): Register `(alias, token_type, token_value)` in peer token cache.
    Register {
        alias: u64,
        token_type: u64,
        token_value: Bytes,
    },
    /// `USE_ALIAS` (`0x2`): Reference a previously registered `alias`.
    UseAlias { alias: u64 },
    /// `USE_VALUE` (`0x3`): Inline one-off `(token_type, token_value)`.
    UseValue { token_type: u64, token_value: Bytes },
}

impl std::fmt::Debug for AuthToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuthToken([redacted])")
    }
}

impl AuthToken {
    #[inline]
    pub fn to_bytes(&self) -> MoqFormatResult<Bytes> {
        self.encode_to_bytes()
    }

    #[inline]
    pub fn from_bytes(raw: Bytes) -> MoqFormatResult<Self> {
        Self::decode_exact(raw)
    }
}

impl WireInspect for AuthToken {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let alias_type = read_vi64_cursor(cursor, f.alias_type, "auth_token.alias_type")
            .map_err(|_| MoqFormatError::MalformedAuthToken("missing alias_type".to_owned()))?;
        match alias_type {
            0x0 => {
                let alias = read_vi64_cursor(cursor, f.alias, "auth_token.alias")
                    .map_err(|_| MoqFormatError::MalformedAuthToken("missing alias".to_owned()))?;
                if cursor.has_remaining() {
                    return Err(MoqFormatError::MalformedAuthToken(
                        "trailing bytes in DELETE token".to_owned(),
                    ));
                }
                Ok(Self::Delete { alias })
            }
            0x1 => {
                let alias = read_vi64_cursor(cursor, f.alias, "auth_token.alias")
                    .map_err(|_| MoqFormatError::MalformedAuthToken("missing alias".to_owned()))?;
                let token_type = read_vi64_cursor(cursor, f.token_type, "auth_token.token_type")
                    .map_err(|_| {
                        MoqFormatError::MalformedAuthToken("missing token_type".to_owned())
                    })?;
                Ok(Self::Register {
                    alias,
                    token_type,
                    token_value: cursor.remaining_bytes(f.token_value),
                })
            }
            0x2 => {
                let alias = read_vi64_cursor(cursor, f.alias, "auth_token.alias")
                    .map_err(|_| MoqFormatError::MalformedAuthToken("missing alias".to_owned()))?;
                if cursor.has_remaining() {
                    return Err(MoqFormatError::MalformedAuthToken(
                        "trailing bytes in USE_ALIAS token".to_owned(),
                    ));
                }
                Ok(Self::UseAlias { alias })
            }
            0x3 => {
                let token_type = read_vi64_cursor(cursor, f.token_type, "auth_token.token_type")
                    .map_err(|_| {
                        MoqFormatError::MalformedAuthToken("missing token_type".to_owned())
                    })?;
                Ok(Self::UseValue {
                    token_type,
                    token_value: cursor.remaining_bytes(f.token_value),
                })
            }
            other => Err(MoqFormatError::MalformedAuthToken(format!(
                "unknown alias_type {other:#x}"
            ))),
        }
    }
}

impl WireDecode for AuthToken {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for AuthToken {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::Delete { alias } => {
                writer.write_vi64(0x0);
                writer.write_vi64(*alias);
            }
            Self::Register {
                alias,
                token_type,
                token_value,
            } => {
                writer.write_vi64(0x1);
                writer.write_vi64(*alias);
                writer.write_vi64(*token_type);
                writer.write_slice(token_value);
            }
            Self::UseAlias { alias } => {
                writer.write_vi64(0x2);
                writer.write_vi64(*alias);
            }
            Self::UseValue {
                token_type,
                token_value,
            } => {
                writer.write_vi64(0x3);
                writer.write_vi64(*token_type);
                writer.write_slice(token_value);
            }
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        match self {
            Self::Delete { alias } | Self::UseAlias { alias } => 1 + wire_codec::vi64_len(*alias),
            Self::Register {
                alias,
                token_type,
                token_value,
            } => {
                1 + wire_codec::vi64_len(*alias)
                    + wire_codec::vi64_len(*token_type)
                    + token_value.len()
            }
            Self::UseValue {
                token_type,
                token_value,
            } => 1 + wire_codec::vi64_len(*token_type) + token_value.len(),
        }
    }
}

/// Strongly-typed `SETUP` options (`draft-ietf-moq-transport` §9.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupOption {
    /// `0x01` (odd): URI path when negotiating over raw QUIC.
    Path(String),
    /// `0x02` (even): Initial maximum `RequestId` the peer is allowed to open.
    MaxRequestId(RequestId),
    /// `0x03` (odd): Session-level authorization token.
    AuthorizationToken(AuthToken),
    /// `0x04` (even): Maximum byte capacity of peer auth-token alias cache.
    MaxAuthTokenCacheSize(u64),
    /// `0x05` (odd): URI authority when negotiating over raw QUIC.
    Authority(String),
    /// `0x06` (even): Maximum in-flight `REQUEST_UPDATE` messages per request stream.
    MaxRequestUpdates(u64),
    /// `0x07` (odd): Human-readable implementation identifier string (e.g. `"yams/0.1.0"`).
    MoqtImplementation(String),
    /// Unrecognized extension option preserved verbatim.
    Unknown(RawKeyValuePair),
}

impl SetupOption {
    pub const KEY_PATH: u64 = 0x01;
    pub const KEY_MAX_REQUEST_ID: u64 = 0x02;
    pub const KEY_AUTHORIZATION_TOKEN: u64 = 0x03;
    pub const KEY_MAX_AUTH_TOKEN_CACHE_SIZE: u64 = 0x04;
    pub const KEY_AUTHORITY: u64 = 0x05;
    pub const KEY_MAX_REQUEST_UPDATES: u64 = 0x06;
    pub const KEY_MOQT_IMPLEMENTATION: u64 = 0x07;

    pub fn to_raw(&self) -> MoqFormatResult<RawKeyValuePair> {
        match self {
            Self::Path(s) => {
                RawKeyValuePair::odd(Self::KEY_PATH, Bytes::copy_from_slice(s.as_bytes()))
            }
            Self::MaxRequestId(id) => RawKeyValuePair::even(Self::KEY_MAX_REQUEST_ID, id.0),
            Self::AuthorizationToken(tok) => {
                RawKeyValuePair::odd(Self::KEY_AUTHORIZATION_TOKEN, tok.to_bytes()?)
            }
            Self::MaxAuthTokenCacheSize(sz) => {
                RawKeyValuePair::even(Self::KEY_MAX_AUTH_TOKEN_CACHE_SIZE, *sz)
            }
            Self::Authority(s) => {
                RawKeyValuePair::odd(Self::KEY_AUTHORITY, Bytes::copy_from_slice(s.as_bytes()))
            }
            Self::MaxRequestUpdates(v) => RawKeyValuePair::even(Self::KEY_MAX_REQUEST_UPDATES, *v),
            Self::MoqtImplementation(s) => RawKeyValuePair::odd(
                Self::KEY_MOQT_IMPLEMENTATION,
                Bytes::copy_from_slice(s.as_bytes()),
            ),
            Self::Unknown(raw) => {
                raw.validate()?;
                Ok(raw.clone())
            }
        }
    }

    pub fn from_raw(raw: RawKeyValuePair) -> MoqFormatResult<Self> {
        match (raw.key, raw.value) {
            (Self::KEY_PATH, RawParamValue::Bytes(b)) => {
                let s = String::from_utf8(b.to_vec())
                    .map_err(|e| MoqFormatError::PathEncoding(e.utf8_error()))?;
                if s.is_empty() || s.contains('\0') {
                    return Err(MoqFormatError::MalformedPath(
                        "empty or NUL-containing path".to_owned(),
                    ));
                }
                Ok(Self::Path(s))
            }
            (Self::KEY_MAX_REQUEST_ID, RawParamValue::VarInt(v)) => {
                Ok(Self::MaxRequestId(RequestId(v)))
            }
            (Self::KEY_AUTHORIZATION_TOKEN, RawParamValue::Bytes(b)) => {
                Ok(Self::AuthorizationToken(AuthToken::from_bytes(b)?))
            }
            (Self::KEY_MAX_AUTH_TOKEN_CACHE_SIZE, RawParamValue::VarInt(v)) => {
                Ok(Self::MaxAuthTokenCacheSize(v))
            }
            (Self::KEY_AUTHORITY, RawParamValue::Bytes(b)) => {
                let s = String::from_utf8(b.to_vec())
                    .map_err(|e| MoqFormatError::AuthorityEncoding(e.utf8_error()))?;
                if s.is_empty() || s.contains('\0') {
                    return Err(MoqFormatError::MalformedAuthority(
                        "empty or NUL-containing authority".to_owned(),
                    ));
                }
                Ok(Self::Authority(s))
            }
            (Self::KEY_MAX_REQUEST_UPDATES, RawParamValue::VarInt(v)) => {
                Ok(Self::MaxRequestUpdates(v))
            }
            (Self::KEY_MOQT_IMPLEMENTATION, RawParamValue::Bytes(b)) => {
                let s = String::from_utf8(b.to_vec()).map_err(|source| {
                    MoqFormatError::InvalidUtf8 {
                        field: "moqt_implementation",
                        source: source.utf8_error(),
                    }
                })?;
                Ok(Self::MoqtImplementation(s))
            }
            (key, value) => Ok(Self::Unknown(RawKeyValuePair { key, value })),
        }
    }

    pub fn encode_list(opts: &[Self], writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        let mut raw = Vec::with_capacity(opts.len());
        for opt in opts {
            raw.push(opt.to_raw()?);
        }
        encode_counted_kvps(&raw, writer)
    }

    pub fn decode_list<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MoqFormatResult<Vec<Self>> {
        let raw = decode_counted_kvps(reader, "setup_options")?;
        raw.into_iter().map(Self::from_raw).collect()
    }
}

/// Group delivery order preference (`draft-ietf-moq-transport`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GroupOrder {
    /// `0x0`: Use publisher's default group order.
    #[default]
    Default,
    /// `0x1`: Deliver older groups before newer groups (`group N` before `group N+1`).
    Ascending,
    /// `0x2`: Deliver newer groups before older groups (`group N+1` before `group N`).
    Descending,
}

impl wire_codec::InspectLabel for GroupOrder {}

impl GroupOrder {
    pub(super) fn explicit(self) -> MoqFormatResult<Self> {
        if self == Self::Default {
            return Err(MoqFormatError::ProtocolViolation(
                "group order must be ascending or descending".to_owned(),
            ));
        }
        Ok(self)
    }

    pub const fn to_wire(self) -> u64 {
        match self {
            Self::Default => 0x0,
            Self::Ascending => 0x1,
            Self::Descending => 0x2,
        }
    }

    pub fn from_wire(v: u64) -> MoqFormatResult<Self> {
        match v {
            0x0 => Ok(Self::Default),
            0x1 => Ok(Self::Ascending),
            0x2 => Ok(Self::Descending),
            other => Err(MoqFormatError::ProtocolViolation(format!(
                "invalid group_order value {other:#x}"
            ))),
        }
    }
}

/// Strongly-typed subscription filter (`SUBSCRIPTION_FILTER` parameter `0x21` or inline filter).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, WireSchema)]
#[wire(
    name = "subscription_filter",
    spec = media_standards::MOQT_16,
    syntax = "5.1.2",
    reference(spec = media_standards::MOQT_16, clause = "9.2.2.5", role = informative),
)]
#[wire_transient(
    filter_type,
    doc = "Filter mode discriminator (0x1 Next Group Start, 0x2 Largest Object, 0x3 AbsoluteStart, 0x4 AbsoluteRange)."
)]
#[wire_scope(
    start,
    syntax = "1.4.1",
    doc = "Inclusive start object coordinate for AbsoluteStart and AbsoluteRange filters."
)]
#[wire_transient(
    end_group,
    doc = "Inclusive ending group ID for AbsoluteRange filter.",
    note = "Must be greater than or equal to start.group."
)]
pub enum SubscriptionFilter {
    /// `0x1`: Start at Object 0 of the next Group produced.
    NextGroupStart,
    /// `0x2`: Start at the latest / next available Object of the current Group (or Group 0).
    #[default]
    LatestObject,
    /// `0x3`: Start at an explicit `Location` and continue indefinitely.
    AbsoluteStart { start: Location },
    /// `0x4`: Deliver objects from `start` through the end of `end_group` (inclusive).
    AbsoluteRange { start: Location, end_group: GroupId },
}

impl SubscriptionFilter {
    pub const FILTER_NEXT_GROUP_START: u64 = 0x1;
    pub const FILTER_LATEST_OBJECT: u64 = 0x2;
    pub const FILTER_ABSOLUTE_START: u64 = 0x3;
    pub const FILTER_ABSOLUTE_RANGE: u64 = 0x4;

    #[inline]
    pub fn to_bytes(&self) -> MoqFormatResult<Bytes> {
        self.encode_to_bytes()
    }

    pub fn from_bytes(raw: Bytes) -> MoqFormatResult<Self> {
        let mut reader = ByteReader::from_bytes(raw);
        let filter = Self::decode(&mut reader)?;
        if reader.has_remaining() {
            return Err(MoqFormatError::ProtocolViolation(
                "trailing bytes in SUBSCRIPTION_FILTER parameter".to_owned(),
            ));
        }
        Ok(filter)
    }
}

impl WireInspect for SubscriptionFilter {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let kind = read_varint_u64_cursor(cursor, f.filter_type, "subscription_filter.type")?;
        match kind {
            Self::FILTER_NEXT_GROUP_START => Ok(Self::NextGroupStart),
            Self::FILTER_LATEST_OBJECT => Ok(Self::LatestObject),
            Self::FILTER_ABSOLUTE_START => {
                let start = cursor.scope(f.start, Location::decode_wire)?;
                Ok(Self::AbsoluteStart { start })
            }
            Self::FILTER_ABSOLUTE_RANGE => {
                let start = cursor.scope(f.start, Location::decode_wire)?;
                let end_group = GroupId(read_varint_u64_cursor(
                    cursor,
                    f.end_group,
                    "subscription_filter.end_group",
                )?);
                if end_group < start.group {
                    return Err(MoqFormatError::ProtocolViolation(format!(
                        "AbsoluteRange end_group {} < start.group {}",
                        end_group.0, start.group.0
                    )));
                }
                Ok(Self::AbsoluteRange { start, end_group })
            }
            other => Err(MoqFormatError::ProtocolViolation(format!(
                "unknown subscription filter type {other:#x}"
            ))),
        }
    }
}

impl WireDecode for SubscriptionFilter {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SubscriptionFilter {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::NextGroupStart => write_varint_u64(writer, Self::FILTER_NEXT_GROUP_START),
            Self::LatestObject => write_varint_u64(writer, Self::FILTER_LATEST_OBJECT),
            Self::AbsoluteStart { start } => {
                write_varint_u64(writer, Self::FILTER_ABSOLUTE_START)?;
                start.encode(writer)
            }
            Self::AbsoluteRange { start, end_group } => {
                write_varint_u64(writer, Self::FILTER_ABSOLUTE_RANGE)?;
                start.encode(writer)?;
                write_varint_u64(writer, end_group.0)
            }
        }
    }

    fn encoded_size_hint(&self) -> usize {
        match self {
            Self::NextGroupStart | Self::LatestObject => 1,
            Self::AbsoluteStart { start } => 1 + start.encoded_len(),
            Self::AbsoluteRange { start, end_group } => {
                1 + start.encoded_len() + QuicVarInt::encoded_len(end_group.0)
            }
        }
    }
}

/// Strongly-typed request/response message parameters (`draft-ietf-moq-transport` §9.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageParameter {
    /// `0x02` (even): Per-object delivery timeout in milliseconds.
    DeliveryTimeout(Duration),
    /// `0x03` (odd): Request-scoped authorization token.
    AuthorizationToken(AuthToken),
    /// `0x04` (even): Maximum cache duration in milliseconds.
    MaxCacheDuration(Duration),
    /// `0x0E` (even): Publisher default priority (`0..=255`).
    PublisherPriority(PublisherPriority),
    /// `0x10` (even): Forward media immediately (`0` = false, `1` = true).
    Forward(bool),
    /// `0x20` (even): Subscriber priority (`0..=255`).
    SubscriberPriority(SubscriberPriority),
    /// `0x21` (odd): Structured `SubscriptionFilter`.
    SubscriptionFilter(SubscriptionFilter),
    /// `0x22` (even): `GroupOrder` preference.
    GroupOrder(GroupOrder),
    /// `0x32` (even): Request publisher to start a new group (keyframe request).
    NewGroupRequest(u64),
    /// Unrecognized extension parameter preserved verbatim.
    Unknown(RawKeyValuePair),
}

impl MessageParameter {
    pub const KEY_DELIVERY_TIMEOUT: u64 = 0x02;
    pub const KEY_AUTHORIZATION_TOKEN: u64 = 0x03;
    pub const KEY_MAX_CACHE_DURATION: u64 = 0x04;
    pub const KEY_PUBLISHER_PRIORITY: u64 = 0x0E;
    pub const KEY_FORWARD: u64 = 0x10;
    pub const KEY_SUBSCRIBER_PRIORITY: u64 = 0x20;
    pub const KEY_SUBSCRIPTION_FILTER: u64 = 0x21;
    pub const KEY_GROUP_ORDER: u64 = 0x22;
    pub const KEY_NEW_GROUP_REQUEST: u64 = 0x32;

    pub fn to_raw(&self) -> MoqFormatResult<RawKeyValuePair> {
        match self {
            Self::DeliveryTimeout(d) => {
                RawKeyValuePair::even(Self::KEY_DELIVERY_TIMEOUT, d.as_millis() as u64)
            }
            Self::AuthorizationToken(tok) => {
                RawKeyValuePair::odd(Self::KEY_AUTHORIZATION_TOKEN, tok.to_bytes()?)
            }
            Self::MaxCacheDuration(d) => {
                RawKeyValuePair::even(Self::KEY_MAX_CACHE_DURATION, d.as_millis() as u64)
            }
            Self::PublisherPriority(p) => {
                RawKeyValuePair::even(Self::KEY_PUBLISHER_PRIORITY, u64::from(p.0))
            }
            Self::Forward(fwd) => RawKeyValuePair::even(Self::KEY_FORWARD, u64::from(*fwd)),
            Self::SubscriberPriority(p) => {
                RawKeyValuePair::even(Self::KEY_SUBSCRIBER_PRIORITY, u64::from(p.0))
            }
            Self::SubscriptionFilter(f) => {
                RawKeyValuePair::odd(Self::KEY_SUBSCRIPTION_FILTER, f.to_bytes()?)
            }
            Self::GroupOrder(o) => RawKeyValuePair::even(Self::KEY_GROUP_ORDER, o.to_wire()),
            Self::NewGroupRequest(v) => RawKeyValuePair::even(Self::KEY_NEW_GROUP_REQUEST, *v),
            Self::Unknown(raw) => {
                raw.validate()?;
                Ok(raw.clone())
            }
        }
    }

    pub fn from_raw(raw: RawKeyValuePair) -> MoqFormatResult<Self> {
        match (raw.key, raw.value) {
            (Self::KEY_DELIVERY_TIMEOUT, RawParamValue::VarInt(ms)) => {
                Ok(Self::DeliveryTimeout(Duration::from_millis(ms)))
            }
            (Self::KEY_AUTHORIZATION_TOKEN, RawParamValue::Bytes(b)) => {
                Ok(Self::AuthorizationToken(AuthToken::from_bytes(b)?))
            }
            (Self::KEY_MAX_CACHE_DURATION, RawParamValue::VarInt(ms)) => {
                Ok(Self::MaxCacheDuration(Duration::from_millis(ms)))
            }
            (Self::KEY_PUBLISHER_PRIORITY, RawParamValue::VarInt(p)) => {
                let p8 = u8::try_from(p).map_err(|_| {
                    MoqFormatError::ProtocolViolation(format!("publisher priority {p} > 255"))
                })?;
                Ok(Self::PublisherPriority(PublisherPriority(p8)))
            }
            (Self::KEY_FORWARD, RawParamValue::VarInt(v)) => match v {
                0 => Ok(Self::Forward(false)),
                1 => Ok(Self::Forward(true)),
                other => Err(MoqFormatError::ProtocolViolation(format!(
                    "invalid forward parameter {other} (must be 0 or 1)"
                ))),
            },
            (Self::KEY_SUBSCRIBER_PRIORITY, RawParamValue::VarInt(p)) => {
                let p8 = u8::try_from(p).map_err(|_| {
                    MoqFormatError::ProtocolViolation(format!("subscriber priority {p} > 255"))
                })?;
                Ok(Self::SubscriberPriority(SubscriberPriority(p8)))
            }
            (Self::KEY_SUBSCRIPTION_FILTER, RawParamValue::Bytes(b)) => {
                Ok(Self::SubscriptionFilter(SubscriptionFilter::from_bytes(b)?))
            }
            (Self::KEY_GROUP_ORDER, RawParamValue::VarInt(v)) => {
                Ok(Self::GroupOrder(GroupOrder::from_wire(v)?))
            }
            (Self::KEY_NEW_GROUP_REQUEST, RawParamValue::VarInt(v)) => Ok(Self::NewGroupRequest(v)),
            (key, value) => Ok(Self::Unknown(RawKeyValuePair { key, value })),
        }
    }

    pub fn encode_list(params: &[Self], writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        let mut raw = Vec::with_capacity(params.len());
        for p in params {
            raw.push(p.to_raw()?);
        }
        encode_counted_kvps(&raw, writer)
    }

    pub fn decode_list<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MoqFormatResult<Vec<Self>> {
        let raw = decode_counted_kvps(reader, "message_parameters")?;
        raw.into_iter().map(Self::from_raw).collect()
    }
}
