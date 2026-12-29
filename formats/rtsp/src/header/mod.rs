pub mod header_names;
pub mod transport;
use std::{fmt, str::FromStr};

use bytes::{Buf, Bytes};
use transport::TransportHeader;
use wire_codec::{ByteReader, FieldSpec, TextCursor, TextInspectWith, WireDecode};

use crate::{
    consts::{common::CRLF_STR, version::RtspVersion},
    errors::{RtspMessageError, RtspMessageResult},
    util::try_read_line,
};

// RFC 7826 §20.1. Applies to header names and Transport extension modes.
fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_\x60|~".contains(&b))
}

// The canonical wire spelling and case-insensitive lookup share one table.
macro_rules! header_names {
    ($($variant:ident => $name:ident),+ $(,)?) => {
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum RtspHeader {
            $($variant,)+
            Extension(String),
        }

        impl wire_codec::InspectValues for RtspHeader {
            const TABLE: &'static wire_codec::ValueTable = {
                use wire_codec::{RefRole, ValueInfo, ValueKey, ValueStatus, ValueTable};

                static TABLE: ValueTable = ValueTable::new_ascii_case_insensitive(
                    "rtsp.header_name",
                    &[
                        media_standards::RFC7826.reference(RefRole::ValueTable, Some("18")),
                        media_standards::RFC2326.reference(RefRole::ValueTable, Some("12")),
                    ],
                    &ValueTable::sorted_ascii_case_insensitive([$(ValueInfo {
                        key: ValueKey::Text(header_names::$name),
                        label: header_names::$name,
                        summary: None,
                        status: ValueStatus::Assigned,
                        refs: &[],
                    },)+]),
                );
                &TABLE
            };
        }

        impl<'a> From<&'a RtspHeader> for &'a str {
            fn from(header: &'a RtspHeader) -> Self {
                match header {
                    $(RtspHeader::$variant => header_names::$name,)+
                    RtspHeader::Extension(name) => name,
                }
            }
        }

        impl FromStr for RtspHeader {
            type Err = RtspMessageError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                $(if s.eq_ignore_ascii_case(header_names::$name) {
                    return Ok(Self::$variant);
                })+
                if !is_token(s) {
                    return Err(RtspMessageError::UnknownHeader);
                }
                Ok(Self::Extension(s.to_ascii_lowercase()))
            }
        }
    };
}

header_names! {
    Accept => ACCEPT,
    AcceptCredentials => ACCEPT_CREDENTIALS,
    AcceptEncoding => ACCEPT_ENCODING,
    AcceptLanguage => ACCEPT_LANGUAGE,
    AcceptRanges => ACCEPT_RANGES,
    Allow => ALLOW,
    AuthenticationInfo => AUTHENTICATION_INFO,
    Authorization => AUTHORIZATION,
    Bandwidth => BANDWIDTH,
    Blocksize => BLOCKSIZE,
    CacheControl => CACHE_CONTROL,
    Connection => CONNECTION,
    ConnectionCredentials => CONNECTION_CREDENTIALS,
    ContentBase => CONTENT_BASE,
    ContentEncoding => CONTENT_ENCODING,
    ContentLanguage => CONTENT_LANGUAGE,
    ContentLength => CONTENT_LENGTH,
    ContentLocation => CONTENT_LOCATION,
    ContentType => CONTENT_TYPE,
    CSeq => C_SEQ,
    Date => DATE,
    Expires => EXPIRES,
    From => FROM,
    IfMatch => IF_MATCH,
    IfModifiedSince => IF_MODIFIED_SINCE,
    IfNoneMatch => IF_NONE_MATCH,
    LastModified => LAST_MODIFIED,
    Location => LOCATION,
    MediaProperties => MEDIA_PROPERTIES,
    MediaRange => MEDIA_RANGE,
    MTag => M_TAG,
    NotifyReason => NOTIFY_REASON,
    PipelinedRequests => PIPELINED_REQUESTS,
    ProxyAuthenticate => PROXY_AUTHENTICATE,
    ProxyAuthenticationInfo => PROXY_AUTHENTICATION_INFO,
    ProxyAuthorization => PROXY_AUTHORIZATION,
    ProxyRequire => PROXY_REQUIRE,
    ProxySupported => PROXY_SUPPORTED,
    Public => PUBLIC,
    Range => RANGE,
    Referrer => REFERRER,
    RequestStatus => REQUEST_STATUS,
    Require => REQUIRE,
    RetryAfter => RETRY_AFTER,
    RtpInfo => RTP_INFO,
    Scale => SCALE,
    SeekStyle => SEEK_STYLE,
    Server => SERVER,
    Session => SESSION,
    Speed => SPEED,
    Supported => SUPPORTED,
    TerminateReason => TERMINATE_REASON,
    Timestamp => TIMESTAMP,
    Transport => TRANSPORT,
    Unsupported => UNSUPPORTED,
    UserAgent => USER_AGENT,
    Via => VIA,
    WWWAuthenticate => WWW_AUTHENTICATE,
}

impl fmt::Display for RtspHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.into())
    }
}

impl wire_codec::InspectLabel for RtspHeader {}

impl RtspHeader {
    pub(crate) fn inspect_value<'a, C: TextCursor<'a>>(
        &self,
        cursor: &mut C,
        field: FieldSpec,
        value: &'a str,
        version: &RtspVersion,
    ) {
        if C::TRACING && *self == Self::Transport {
            // Transport validation belongs to SETUP. Retain child diagnostics
            // without changing whether the enclosing message can be framed.
            let _ = cursor.scope_str(field, value, |c| {
                TransportHeader::decode_text_with(c, version)
            });
        } else {
            cursor.record_str(field, value);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentType {
    Sdp,
    Parameters,
    Other(String),
}

fn validate_header(key: &RtspHeader, value: &str) -> RtspMessageResult<()> {
    if let RtspHeader::Extension(name) = key
        && !matches!(name.parse::<RtspHeader>()?, RtspHeader::Extension(_))
    {
        return Err(RtspMessageError::InvalidHeaderValue(key.clone()));
    }
    if matches!(key, RtspHeader::ContentLength | RtspHeader::ContentType) {
        return Err(RtspMessageError::ReservedHeader(key.clone()));
    }
    if value.contains(['\r', '\n', '\0']) {
        return Err(RtspMessageError::InvalidHeaderValue(key.clone()));
    }
    Ok(())
}

#[derive(Default, Clone)]
pub struct RtspHeaders(Vec<(RtspHeader, String)>);

impl fmt::Debug for RtspHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtspHeaders")
            .field("count", &self.0.len())
            .finish_non_exhaustive()
    }
}

impl RtspHeaders {
    pub(crate) fn new(items: Vec<(RtspHeader, String)>) -> Self {
        Self(items)
    }

    pub(crate) fn append_header(
        &mut self,
        key: RtspHeader,
        value: String,
    ) -> RtspMessageResult<()> {
        validate_header(&key, &value)?;
        self.0.push((key, value));
        Ok(())
    }

    pub(crate) fn set_header(&mut self, key: RtspHeader, value: String) -> RtspMessageResult<()> {
        validate_header(&key, &value)?;
        self.0.retain(|(k, _)| *k != key);
        self.0.push((key, value));
        Ok(())
    }

    /// Generate the two entity headers together. An empty entity has no wire body.
    pub(crate) fn finish_body(
        &mut self,
        body: Option<(ContentType, Bytes)>,
    ) -> RtspMessageResult<Option<Bytes>> {
        let Some((kind, bytes)) = body.filter(|(_, bytes)| !bytes.is_empty()) else {
            return Ok(None);
        };
        let value = match kind {
            ContentType::Sdp => "application/sdp".to_owned(),
            ContentType::Parameters => "text/parameters".to_owned(),
            ContentType::Other(value) => value,
        };
        if value.trim().is_empty() || value.contains(['\r', '\n', '\0']) {
            return Err(RtspMessageError::InvalidHeaderValue(
                RtspHeader::ContentType,
            ));
        }
        self.0.push((RtspHeader::ContentType, value));
        self.0
            .push((RtspHeader::ContentLength, bytes.len().to_string()));
        Ok(Some(bytes))
    }

    pub(crate) fn content_length(&self) -> RtspMessageResult<usize> {
        let mut lengths = self
            .0
            .iter()
            .filter(|(k, _)| *k == RtspHeader::ContentLength);
        let Some((_, value)) = lengths.next() else {
            return Ok(0);
        };
        if lengths.next().is_some() {
            return Err(RtspMessageError::InvalidHeaderValue(
                RtspHeader::ContentLength,
            ));
        }
        parse_content_length(value)
    }

    pub fn get(&self, key: RtspHeader) -> Vec<&String> {
        self.0
            .iter()
            .filter(|(k, _)| k.eq(&key))
            .map(|(_, value)| value)
            .collect()
    }

    pub fn get_unique(&self, key: RtspHeader) -> Option<&String> {
        self.get(key).first().copied()
    }

    pub fn contains(&self, key: RtspHeader) -> bool {
        self.0.iter().any(|(k, _)| k.eq(&key))
    }

    pub fn entries(&self) -> &[(RtspHeader, String)] {
        &self.0
    }

    pub fn cseq(&self) -> Option<u32> {
        self.get_unique(RtspHeader::CSeq)
            .and_then(|cseq| cseq.parse().ok())
    }

    pub fn transport(&self) -> Option<TransportHeader> {
        self.get_unique(RtspHeader::Transport)
            .and_then(|trans| trans.parse().ok())
    }
}

impl fmt::Display for RtspHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.entries().iter().try_for_each(|(key, value)| {
            f.write_fmt(format_args!("{}: {}{}", key, value, CRLF_STR))
        })
    }
}

impl RtspHeaders {
    /// Non-destructively attempt to decode an RTSP header block terminated by an empty line (`\r\n` / `\n`).
    pub fn try_decode<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
    ) -> Result<Option<Self>, RtspMessageError> {
        if !reader.has_remaining() {
            return Ok(None);
        }
        let mut forked = reader.fork();
        let mut headers = Vec::new();
        loop {
            let Some(line) = try_read_line(&mut forked)? else {
                return Ok(None);
            };

            if reader.remaining() - forked.remaining() > crate::util::MAX_HEADER_BYTES
                || headers.len() > 128
            {
                return Err(RtspMessageError::LimitExceeded("headers"));
            }
            let trimmed_line = line.trim();
            if matches!(line.as_str(), "\r\n" | "\n") {
                break;
            }
            let Some((raw_key, raw_value)) = trimmed_line.split_once(':') else {
                return Err(RtspMessageError::InvalidRtspMessageFormat(
                    "invalid header line",
                ));
            };

            let key = raw_key.parse()?;
            headers.push((key, raw_value.trim().to_owned()));
        }

        *reader = forked;
        Ok(Some(Self(headers)))
    }
}

impl WireDecode for RtspHeaders {
    type Error = RtspMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::try_decode(reader)?.ok_or(RtspMessageError::InvalidRtspMessageFormat(
            "the message headers are incomplete",
        ))
    }
}

pub(crate) fn parse_content_length(value: &str) -> RtspMessageResult<usize> {
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RtspMessageError::InvalidHeaderValue(
            RtspHeader::ContentLength,
        ));
    }
    let length = value
        .parse::<usize>()
        .map_err(|_| RtspMessageError::InvalidHeaderValue(RtspHeader::ContentLength))?;
    if length > crate::util::MAX_BODY_BYTES {
        return Err(RtspMessageError::LimitExceeded("body"));
    }
    Ok(length)
}
