pub mod header_names;
pub mod transport;
use std::{fmt, str::FromStr};

use tokio_util::bytes::{Buf, Bytes};
use transport::TransportHeader;
use wire_codec::{ByteReader, WireDecode};

use crate::{
    consts::common::CRLF_STR,
    errors::{RtspMessageError, RtspMessageResult},
    util::try_read_line,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtspHeader {
    Accept,
    AcceptCredentials,
    AcceptEncoding,
    AcceptLanguage,
    AcceptRanges,
    Allow,
    AuthenticationInfo,
    Authorization,

    Bandwidth,
    Blocksize,

    CacheControl,
    Connection,
    ConnectionCredentials,
    ContentBase,
    ContentEncoding,
    ContentLanguage,
    ContentLength,
    ContentLocation,
    ContentType,
    CSeq,

    Date,

    Expires,

    From,

    IfMatch,
    IfModifiedSince,
    IfNoneMatch,

    LastModified,
    Location,

    MediaProperties,
    MediaRange,
    MTag,

    NotifyReason,

    PipelinedRequests,
    ProxyAuthenticate,
    ProxyAuthenticationInfo,
    ProxyAuthorization,
    ProxyRequire,
    ProxySupported,
    Public,

    Range,
    Referrer,
    RequestStatus,
    Require,
    RetryAfter,
    RtpInfo,

    Scale,
    SeekStyle,
    Server,
    Session,
    Speed,
    Supported,

    TerminateReason,
    Timestamp,
    Transport,

    Unsupported,
    UserAgent,

    Via,

    WWWAuthenticate,
}

impl From<&RtspHeader> for &str {
    fn from(value: &RtspHeader) -> Self {
        match value {
            RtspHeader::Accept => header_names::ACCEPT,
            RtspHeader::AcceptCredentials => header_names::ACCEPT_CREDENTIALS,
            RtspHeader::AcceptEncoding => header_names::ACCEPT_ENCODING,
            RtspHeader::AcceptLanguage => header_names::ACCEPT_LANGUAGE,
            RtspHeader::AcceptRanges => header_names::ACCEPT_RANGES,
            RtspHeader::Allow => header_names::ALLOW,
            RtspHeader::AuthenticationInfo => header_names::AUTHENTICATION_INFO,
            RtspHeader::Authorization => header_names::AUTHORIZATION,

            RtspHeader::Bandwidth => header_names::BANDWIDTH,
            RtspHeader::Blocksize => header_names::BLOCKSIZE,

            RtspHeader::CacheControl => header_names::CACHE_CONTROL,
            RtspHeader::Connection => header_names::CONNECTION,
            RtspHeader::ConnectionCredentials => header_names::CONNECTION_CREDENTIALS,
            RtspHeader::ContentBase => header_names::CONTENT_BASE,
            RtspHeader::ContentEncoding => header_names::CONTENT_ENCODING,
            RtspHeader::ContentLanguage => header_names::CONTENT_LANGUAGE,
            RtspHeader::ContentLength => header_names::CONTENT_LENGTH,
            RtspHeader::ContentLocation => header_names::CONTENT_LOCATION,
            RtspHeader::ContentType => header_names::CONTENT_TYPE,
            RtspHeader::CSeq => header_names::C_SEQ,

            RtspHeader::Date => header_names::DATE,

            RtspHeader::Expires => header_names::EXPIRES,

            RtspHeader::From => header_names::FROM,

            RtspHeader::IfMatch => header_names::IF_MATCH,
            RtspHeader::IfModifiedSince => header_names::IF_MODIFIED_SINCE,
            RtspHeader::IfNoneMatch => header_names::IF_NONE_MATCH,

            RtspHeader::LastModified => header_names::LAST_MODIFIED,
            RtspHeader::Location => header_names::LOCATION,

            RtspHeader::MediaProperties => header_names::MEDIA_PROPERTIES,
            RtspHeader::MediaRange => header_names::MEDIA_RANGE,
            RtspHeader::MTag => header_names::M_TAG,

            RtspHeader::NotifyReason => header_names::NOTIFY_REASON,

            RtspHeader::PipelinedRequests => header_names::PIPELINED_REQUESTS,
            RtspHeader::ProxyAuthenticate => header_names::PROXY_AUTHENTICATE,
            RtspHeader::ProxyAuthenticationInfo => header_names::PROXY_AUTHENTICATION_INFO,
            RtspHeader::ProxyAuthorization => header_names::PROXY_AUTHORIZATION,
            RtspHeader::ProxyRequire => header_names::PROXY_REQUIRE,
            RtspHeader::ProxySupported => header_names::PROXY_SUPPORTED,
            RtspHeader::Public => header_names::PUBLIC,

            RtspHeader::Range => header_names::RANGE,
            RtspHeader::Referrer => header_names::REFERRER,
            RtspHeader::RequestStatus => header_names::REQUEST_STATUS,
            RtspHeader::Require => header_names::REQUIRE,
            RtspHeader::RetryAfter => header_names::RETRY_AFTER,
            RtspHeader::RtpInfo => header_names::RTP_INFO,

            RtspHeader::Scale => header_names::SCALE,
            RtspHeader::SeekStyle => header_names::SEEK_STYLE,
            RtspHeader::Server => header_names::SERVER,
            RtspHeader::Session => header_names::SESSION,
            RtspHeader::Speed => header_names::SPEED,
            RtspHeader::Supported => header_names::SUPPORTED,

            RtspHeader::TerminateReason => header_names::TERMINATE_REASON,
            RtspHeader::Timestamp => header_names::TIMESTAMP,
            RtspHeader::Transport => header_names::TRANSPORT,

            RtspHeader::Unsupported => header_names::UNSUPPORTED,
            RtspHeader::UserAgent => header_names::USER_AGENT,

            RtspHeader::Via => header_names::VIA,

            RtspHeader::WWWAuthenticate => header_names::WWW_AUTHENTICATE,
        }
    }
}

impl fmt::Display for RtspHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let str: &str = self.into();
        f.write_str(str)
    }
}

impl FromStr for RtspHeader {
    type Err = RtspMessageError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            header_names::ACCEPT => Ok(Self::Accept),
            header_names::ACCEPT_CREDENTIALS => Ok(Self::AcceptCredentials),
            header_names::ACCEPT_ENCODING => Ok(Self::AcceptEncoding),
            header_names::ACCEPT_LANGUAGE => Ok(Self::AcceptLanguage),
            header_names::ACCEPT_RANGES => Ok(Self::AcceptRanges),
            header_names::ALLOW => Ok(Self::Allow),
            header_names::AUTHENTICATION_INFO => Ok(Self::AuthenticationInfo),
            header_names::AUTHORIZATION => Ok(Self::Authorization),

            header_names::BANDWIDTH => Ok(Self::Bandwidth),
            header_names::BLOCKSIZE => Ok(Self::Blocksize),

            header_names::CACHE_CONTROL => Ok(Self::CacheControl),
            header_names::CONNECTION => Ok(Self::Connection),
            header_names::CONNECTION_CREDENTIALS => Ok(Self::ConnectionCredentials),
            header_names::CONTENT_BASE => Ok(Self::ContentBase),
            header_names::CONTENT_ENCODING => Ok(Self::ContentEncoding),
            header_names::CONTENT_LANGUAGE => Ok(Self::ContentLanguage),
            header_names::CONTENT_LENGTH => Ok(Self::ContentLength),
            header_names::CONTENT_LOCATION => Ok(Self::ContentLocation),
            header_names::CONTENT_TYPE => Ok(Self::ContentType),
            header_names::C_SEQ => Ok(Self::CSeq),

            header_names::DATE => Ok(Self::Date),

            header_names::EXPIRES => Ok(Self::Expires),

            header_names::FROM => Ok(Self::From),

            header_names::IF_MATCH => Ok(Self::IfMatch),
            header_names::IF_MODIFIED_SINCE => Ok(Self::IfModifiedSince),
            header_names::IF_NONE_MATCH => Ok(Self::IfNoneMatch),

            header_names::LAST_MODIFIED => Ok(Self::LastModified),
            header_names::LOCATION => Ok(Self::Location),

            header_names::MEDIA_PROPERTIES => Ok(Self::MediaProperties),
            header_names::MEDIA_RANGE => Ok(Self::MediaRange),
            header_names::M_TAG => Ok(Self::MTag),

            header_names::NOTIFY_REASON => Ok(Self::NotifyReason),

            header_names::PIPELINED_REQUESTS => Ok(Self::PipelinedRequests),
            header_names::PROXY_AUTHENTICATE => Ok(Self::ProxyAuthenticate),
            header_names::PROXY_AUTHENTICATION_INFO => Ok(Self::ProxyAuthenticationInfo),
            header_names::PROXY_AUTHORIZATION => Ok(Self::ProxyAuthorization),
            header_names::PROXY_REQUIRE => Ok(Self::ProxyRequire),
            header_names::PROXY_SUPPORTED => Ok(Self::ProxySupported),
            header_names::PUBLIC => Ok(Self::Public),

            header_names::RANGE => Ok(Self::Range),
            header_names::REFERRER => Ok(Self::Referrer),
            header_names::REQUEST_STATUS => Ok(Self::RequestStatus),
            header_names::REQUIRE => Ok(Self::Require),
            header_names::RETRY_AFTER => Ok(Self::RetryAfter),
            header_names::RTP_INFO => Ok(Self::RtpInfo),

            header_names::SCALE => Ok(Self::Scale),
            header_names::SEEK_STYLE => Ok(Self::SeekStyle),
            header_names::SERVER => Ok(Self::Server),
            header_names::SESSION => Ok(Self::Session),
            header_names::SPEED => Ok(Self::Speed),
            header_names::SUPPORTED => Ok(Self::Supported),

            header_names::TERMINATE_REASON => Ok(Self::TerminateReason),
            header_names::TIMESTAMP => Ok(Self::Timestamp),
            header_names::TRANSPORT => Ok(Self::Transport),

            header_names::UNSUPPORTED => Ok(Self::Unsupported),
            header_names::USER_AGENT => Ok(Self::UserAgent),

            header_names::VIA => Ok(Self::Via),

            header_names::WWW_AUTHENTICATE => Ok(Self::WWWAuthenticate),

            _ => Err(RtspMessageError::UnknownHeader(s.into())),
        }
    }
}

impl wire_codec::InspectLabel for RtspHeader {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentType {
    Sdp,
    Parameters,
    Other(String),
}

fn validate_header(key: RtspHeader, value: &str) -> RtspMessageResult<()> {
    if matches!(key, RtspHeader::ContentLength | RtspHeader::ContentType) {
        return Err(RtspMessageError::ReservedHeader(key));
    }
    if value.contains(['\r', '\n', '\0']) {
        return Err(RtspMessageError::InvalidHeaderValue(key));
    }
    Ok(())
}

#[derive(Debug, Default, Clone)]
pub struct RtspHeaders(Vec<(RtspHeader, String)>);

impl RtspHeaders {
    pub(crate) fn new(items: Vec<(RtspHeader, String)>) -> Self {
        Self(items)
    }

    pub(crate) fn append_header(
        &mut self,
        key: RtspHeader,
        value: String,
    ) -> RtspMessageResult<()> {
        validate_header(key, &value)?;
        self.0.push((key, value));
        Ok(())
    }

    pub(crate) fn set_header(&mut self, key: RtspHeader, value: String) -> RtspMessageResult<()> {
        validate_header(key, &value)?;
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
        if lengths.next().is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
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
            if trimmed_line.is_empty() {
                break;
            }
            let Some((raw_key, raw_value)) = trimmed_line.split_once(':') else {
                return Err(RtspMessageError::InvalidRtspMessageFormat(format!(
                    "invalid header line: {}",
                    line
                )));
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
        Self::try_decode(reader)?.ok_or_else(|| {
            RtspMessageError::InvalidRtspMessageFormat("the message headers are incomplete".into())
        })
    }
}
