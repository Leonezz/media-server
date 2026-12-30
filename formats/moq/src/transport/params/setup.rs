//! MOQT §9.1 options are KVPs spanning the SETUP body. They do not use
//! the counted message parameter grammar of §9.19.
use bytes::{Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteWriter, InspectLabel, InspectValues, WireEncode, WireInspect, WireSchema,
};

use super::AuthToken;
use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    transport::{
        kvp::{
            GREASE_START, RawKeyValuePair, RawParamValue, decode_key_value_pairs, decode_value,
            encode_single_stream_kvps,
        },
        messages::DEFAULT_MAX_CONTROL_MESSAGE_SIZE,
    },
};

#[derive(WireSchema)]
#[wire(name = "moqt_control_limit", spec = media_standards::MOQT_23, syntax = "9.1.8")]
struct ControlLimit {
    /// Maximum control message size accepted by the endpoint, in bytes.
    #[wire(domain = Numeric, unit = "bytes")]
    max_control_message_size: u64,
}

#[derive(Clone, PartialEq, Eq, InspectLabel)]
pub enum SetupOption {
    Path(String),
    AuthorizationToken(AuthToken),
    MaxAuthTokenCacheSize(u64),
    Authority(String),
    MaxFilterRanges(u64),
    /// The peer SHOULD use UTF-8, but §9.1.5 does not require it.
    MoqtImplementation(Bytes),
    MaxRequestUpdates(u64),
    MaxControlMessageSize(u64),
    /// Unrecognized options, including repeated grease types, have no semantics.
    Unknown(RawKeyValuePair),
}

wire_codec::value_table! {
    SetupOptionType, "moqt.23.setup_option", media_standards::MOQT_23, "16.4",
    [
        (Exact(SetupOption::KEY_PATH), Assigned, "PATH", "Resource path for a native QUIC session."),
        (Exact(SetupOption::KEY_AUTHORIZATION_TOKEN), Assigned, "AUTHORIZATION_TOKEN", "Carries a session authorization token or token alias."),
        (Exact(SetupOption::KEY_MAX_AUTH_TOKEN_CACHE_SIZE), Assigned, "MAX_AUTH_TOKEN_CACHE_SIZE", "Sets the maximum token cache size."),
        (Exact(SetupOption::KEY_AUTHORITY), Assigned, "AUTHORITY", "Authority for a native QUIC session."),
        (Exact(SetupOption::KEY_MAX_FILTER_RANGES), Assigned, "MAX_FILTER_RANGES", "Limits the number of filter ranges."),
        (Exact(SetupOption::KEY_MOQT_IMPLEMENTATION), Assigned, "MOQT_IMPLEMENTATION", "Identifies the peer implementation."),
        (Exact(SetupOption::KEY_MAX_REQUEST_UPDATES), Assigned, "MAX_REQUEST_UPDATES", "Limits concurrent updates on each request stream."),
        (Exact(SetupOption::KEY_MAX_CONTROL_MESSAGE_SIZE), Assigned, "MAX_CONTROL_MESSAGE_SIZE", "Limits the size of a control message."),
        (Exact(GREASE_START), Reserved, "Reserved", "First reserved grease identifier."),
    ]
}

impl InspectValues for SetupOption {
    const TABLE: &'static wire_codec::ValueTable = SetupOptionType::TABLE;
}

impl std::fmt::Debug for SetupOption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Path(_) => f.write_str("Path([redacted])"),
            Self::Authority(_) => f.write_str("Authority([redacted])"),
            Self::AuthorizationToken(token) => token.fmt(f),
            Self::MaxAuthTokenCacheSize(n) => {
                f.debug_tuple("MaxAuthTokenCacheSize").field(n).finish()
            }
            Self::MaxFilterRanges(n) => f.debug_tuple("MaxFilterRanges").field(n).finish(),
            Self::MoqtImplementation(s) => {
                f.debug_tuple("MoqtImplementation").field(&s.len()).finish()
            }
            Self::MaxRequestUpdates(n) => f.debug_tuple("MaxRequestUpdates").field(n).finish(),
            Self::MaxControlMessageSize(n) => {
                f.debug_tuple("MaxControlMessageSize").field(n).finish()
            }
            Self::Unknown(kv) => f.debug_tuple("Unknown").field(&kv.key).finish(),
        }
    }
}

impl SetupOption {
    pub const KEY_PATH: u64 = 0x01;
    pub const KEY_AUTHORIZATION_TOKEN: u64 = 0x03;
    pub const KEY_MAX_AUTH_TOKEN_CACHE_SIZE: u64 = 0x04;
    pub const KEY_AUTHORITY: u64 = 0x05;
    pub const KEY_MAX_FILTER_RANGES: u64 = 0x06;
    pub const KEY_MOQT_IMPLEMENTATION: u64 = 0x07;
    pub const KEY_MAX_REQUEST_UPDATES: u64 = 0x08;
    // Published -23 §9.1.8, Table 11. An odd key retains the §8.3 length
    // prefix even though its byte string contains a single vi64.
    pub const KEY_MAX_CONTROL_MESSAGE_SIZE: u64 = 0x09;

    fn known(key: u64) -> bool {
        matches!(
            key,
            Self::KEY_PATH
                | Self::KEY_AUTHORIZATION_TOKEN
                | Self::KEY_MAX_AUTH_TOKEN_CACHE_SIZE
                | Self::KEY_AUTHORITY
                | Self::KEY_MAX_FILTER_RANGES
                | Self::KEY_MOQT_IMPLEMENTATION
                | Self::KEY_MAX_REQUEST_UPDATES
                | Self::KEY_MAX_CONTROL_MESSAGE_SIZE
        )
    }

    fn control_limit(size: u64) -> MoqFormatResult<u64> {
        if size < DEFAULT_MAX_CONTROL_MESSAGE_SIZE {
            return Err(MoqFormatError::KeyValueFormatting(
                "MAX_CONTROL_MESSAGE_SIZE below the draft-23 minimum".into(),
            ));
        }
        Ok(size)
    }

    fn to_raw(&self) -> MoqFormatResult<RawKeyValuePair> {
        match self {
            Self::Path(s) => {
                validate_path(s)?;
                RawKeyValuePair::odd(Self::KEY_PATH, Bytes::copy_from_slice(s.as_bytes()))
            }
            Self::AuthorizationToken(token) => {
                RawKeyValuePair::odd(Self::KEY_AUTHORIZATION_TOKEN, token.encode_to_bytes()?)
            }
            Self::MaxAuthTokenCacheSize(size) => {
                RawKeyValuePair::even(Self::KEY_MAX_AUTH_TOKEN_CACHE_SIZE, *size)
            }
            Self::Authority(s) => {
                validate_authority(s)?;
                RawKeyValuePair::odd(Self::KEY_AUTHORITY, Bytes::copy_from_slice(s.as_bytes()))
            }
            Self::MaxFilterRanges(limit) => {
                RawKeyValuePair::even(Self::KEY_MAX_FILTER_RANGES, *limit)
            }
            Self::MoqtImplementation(raw) => {
                RawKeyValuePair::odd(Self::KEY_MOQT_IMPLEMENTATION, raw.clone())
            }
            Self::MaxRequestUpdates(limit) => {
                RawKeyValuePair::even(Self::KEY_MAX_REQUEST_UPDATES, *limit)
            }
            Self::MaxControlMessageSize(limit) => {
                let mut bytes = BytesMut::with_capacity(wire_codec::vi64_len(*limit));
                ByteWriter::new(&mut bytes).write_vi64(Self::control_limit(*limit)?);
                RawKeyValuePair::odd(Self::KEY_MAX_CONTROL_MESSAGE_SIZE, bytes.freeze())
            }
            Self::Unknown(pair) if Self::known(pair.key) => Err(MoqFormatError::InvalidField(
                "known setup option passed as unknown",
            )),
            Self::Unknown(pair) => Ok(pair.clone()),
        }
    }

    fn from_raw(pair: RawKeyValuePair) -> MoqFormatResult<Self> {
        match (pair.key, pair.value) {
            (Self::KEY_PATH, RawParamValue::Bytes(bytes)) => {
                let s = std::str::from_utf8(&bytes).map_err(MoqFormatError::PathEncoding)?;
                validate_path(s)?;
                Ok(Self::Path(s.to_owned()))
            }
            (Self::KEY_MAX_AUTH_TOKEN_CACHE_SIZE, RawParamValue::VarInt(size)) => {
                Ok(Self::MaxAuthTokenCacheSize(size))
            }
            (Self::KEY_AUTHORITY, RawParamValue::Bytes(bytes)) => {
                let s = std::str::from_utf8(&bytes).map_err(MoqFormatError::AuthorityEncoding)?;
                validate_authority(s)?;
                Ok(Self::Authority(s.to_owned()))
            }
            (Self::KEY_MAX_FILTER_RANGES, RawParamValue::VarInt(n)) => Ok(Self::MaxFilterRanges(n)),
            (Self::KEY_MOQT_IMPLEMENTATION, RawParamValue::Bytes(bytes)) => {
                Ok(Self::MoqtImplementation(bytes))
            }
            (Self::KEY_MAX_REQUEST_UPDATES, RawParamValue::VarInt(n)) => {
                Ok(Self::MaxRequestUpdates(n))
            }
            (key, value) => Ok(Self::Unknown(RawKeyValuePair { key, value })),
        }
    }

    pub(crate) fn encode_options(options: &[Self], w: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        let mut keys = std::collections::HashSet::new();
        let mut pairs = Vec::new();
        for option in options {
            let pair = option.to_raw()?;
            if pair.key != Self::KEY_AUTHORIZATION_TOKEN && !keys.insert(pair.key) {
                return Err(MoqFormatError::InvalidField("duplicate SETUP option"));
            }
            pairs.push(pair);
        }
        encode_single_stream_kvps(&pairs, w)
    }

    pub(crate) fn decode_options<C: ByteCursor>(c: &mut C) -> MoqFormatResult<Vec<Self>> {
        let mut previous = None;
        let option_key = RawKeyValuePair::F.setup_key;
        decode_key_value_pairs(c, "setup.options", option_key, |c, key, len| {
            if previous == Some(key) && key != Self::KEY_AUTHORIZATION_TOKEN && Self::known(key) {
                return Err(MoqFormatError::InvalidField("duplicate SETUP option"));
            }
            previous = Some(key);
            match (key, len) {
                (Self::KEY_AUTHORIZATION_TOKEN, Some(len)) => c
                    .sub_bytes(RawKeyValuePair::F.value, len, AuthToken::decode_wire)
                    .map(Self::AuthorizationToken),
                (Self::KEY_MAX_CONTROL_MESSAGE_SIZE, Some(len)) => {
                    c.sub_bytes(RawKeyValuePair::F.value, len, |v| {
                        let limit = ControlLimit {
                            max_control_message_size: v.try_map_vi64(
                                ControlLimit::F.max_control_message_size,
                                Self::control_limit,
                            )?,
                        };
                        if v.has_remaining() {
                            return Err(MoqFormatError::KeyValueFormatting(
                                "trailing bytes in MAX_CONTROL_MESSAGE_SIZE".into(),
                            ));
                        }
                        Ok(Self::MaxControlMessageSize(limit.max_control_message_size))
                    })
                }
                _ => decode_value(c, key, len, Self::from_raw),
            }
        })
    }
}

// RFC 3986 unreserved, sub-delims and properly escaped octets, with only
// the extra delimiters permitted by the particular URI component.
fn component(raw: &str, extra: &[u8]) -> bool {
    let mut bytes = raw.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            if !bytes.next().is_some_and(|b| b.is_ascii_hexdigit())
                || !bytes.next().is_some_and(|b| b.is_ascii_hexdigit())
            {
                return false;
            }
        } else if !byte.is_ascii_alphanumeric()
            && !b"-._~!$&'()*+,;=".contains(&byte)
            && !extra.contains(&byte)
        {
            return false;
        }
    }
    true
}

fn validate_path(path: &str) -> MoqFormatResult<()> {
    if (path.is_empty() || path.starts_with(['/', '?'])) && component(path, b"/?:@") {
        Ok(())
    } else {
        Err(MoqFormatError::MalformedPath(
            "invalid path-abempty or query".into(),
        ))
    }
}

fn validate_authority(authority: &str) -> MoqFormatResult<()> {
    let malformed = || MoqFormatError::MalformedAuthority("invalid URI authority".into());
    let host_port = if let Some((user_info, rest)) = authority.split_once('@') {
        if !component(user_info, b":") {
            return Err(malformed());
        }
        rest
    } else {
        authority
    };
    let port = if let Some(rest) = host_port.strip_prefix('[') {
        let (address, suffix) = rest.split_once(']').ok_or_else(malformed)?;
        let future = address
            .strip_prefix(['v', 'V'])
            .and_then(|s| s.split_once('.'))
            .is_some_and(|(version, address)| {
                !version.is_empty()
                    && version.bytes().all(|b| b.is_ascii_hexdigit())
                    && !address.is_empty()
                    && !address.contains('%')
                    && component(address, b":")
            });
        if address.parse::<std::net::Ipv6Addr>().is_err() && !future {
            return Err(malformed());
        }
        if suffix.is_empty() {
            ""
        } else {
            suffix.strip_prefix(':').ok_or_else(malformed)?
        }
    } else {
        let (host, port) = host_port.split_once(':').unwrap_or((host_port, ""));
        if host.is_empty() || !component(host, b"") {
            return Err(malformed());
        }
        port
    };
    if !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(malformed());
    }
    Ok(())
}
