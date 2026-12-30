pub mod builder;
#[cfg(feature = "framed")]
pub mod framed;
pub mod reader;
#[cfg(test)]
mod test;
use std::fmt;

use crate::errors::RtspMessageResult;
use bytes::Bytes;
use url::Url;
use wire_codec::WireSchema;

use crate::{
    consts::{
        common::CRLF_STR,
        methods::{MethodV1, MethodV2, RtspMethod},
        version::RtspVersion,
    },
    header::RtspHeaders,
};

use builder::RtspRequestBuilder;

/// An absolute RTSP URI, or a server-wide OPTIONS target.
#[derive(Clone, PartialEq, Eq)]
pub enum RtspTarget {
    Url(Url),
    Asterisk,
}

impl wire_codec::InspectLabel for RtspTarget {}

impl From<Url> for RtspTarget {
    fn from(url: Url) -> Self {
        Self::Url(url)
    }
}

impl fmt::Debug for RtspTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Url(_) => "Url(<redacted>)",
            Self::Asterisk => "Asterisk",
        })
    }
}

impl fmt::Display for RtspTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl RtspTarget {
    fn as_str(&self) -> &str {
        match self {
            Self::Url(url) => url.as_str(),
            Self::Asterisk => "*",
        }
    }

    fn validate(&self, method: RtspMethod) -> RtspMessageResult<()> {
        match self {
            Self::Url(url)
                if matches!(url.scheme(), "rtsp" | "rtsps")
                    && url.has_host()
                    && url.fragment().is_none() =>
            {
                Ok(())
            }
            Self::Asterisk if method == RtspMethod::Options => Ok(()),
            _ => Err(crate::errors::RtspMessageError::InvalidTarget),
        }
    }

    fn parse(method: RtspMethod, target: &str) -> RtspMessageResult<Self> {
        let target = if target == "*" {
            Self::Asterisk
        } else {
            Self::Url(target.parse()?)
        };
        target.validate(method)?;
        Ok(target)
    }
}

/// RTSP request message supporting both RTSP 1.0 and RTSP 2.0 framing.
#[derive(Clone, WireSchema)]
#[wire(
    name = "rtsp_request",
    spec = media_standards::RFC7826,
    syntax = "7",
    reference(spec = media_standards::RFC2326, clause = "6", role = syntax)
)]
#[wire_scope(
    request_line,
    syntax = "7.1",
    reference(spec = media_standards::RFC2326, clause = "6.1", role = syntax),
    doc = "Request start-line: Method SP Request-URI SP RTSP-Version."
)]
#[wire_scope(
    header,
    syntax = "5.2",
    reference(spec = media_standards::RFC2326, clause = "4.2", role = syntax),
    doc = "Single RTSP header line (name: value)."
)]
#[wire_transient(
    header_name,
    values = crate::header::RtspHeader,
    syntax = "5.2",
    reference(spec = media_standards::RFC2326, clause = "4.2", role = syntax),
    doc = "Case-insensitive RTSP header field name."
)]
#[wire_transient(
    header_value,
    domain = Contextual,
    syntax = "5.2",
    reference(spec = media_standards::RFC2326, clause = "4.2", role = syntax),
    doc = "Trimmed value interpreted according to the preceding header name."
)]
pub struct RtspRequest {
    /// RTSP request method token (includes RTSP 1.0 ANNOUNCE/RECORD and RTSP 2.0 PLAY_NOTIFY).
    #[wire(
        contextual_values = MethodV2,
        fallback_values = MethodV1,
        syntax = "7.1",
        reference(spec = media_standards::RFC2326, clause = "6.1", role = syntax)
    )]
    method: RtspMethod,
    /// Absolute rtsp/rtsps Request-URI, or '*' for server-wide OPTIONS requests.
    #[wire(
        domain = Text,
        syntax = "7.1",
        reference(spec = media_standards::RFC2326, clause = "6.1", role = syntax),
        note = "Accepts rtsp:// or rtsps:// URIs without fragments, or '*' only for OPTIONS."
    )]
    uri: RtspTarget,
    // The URI parser may normalize the request target used by Digest.
    #[wire(skip)]
    original_target: Option<Box<str>>,
    /// RTSP protocol version token (such as RTSP/1.0 or RTSP/2.0).
    #[wire(
        values = RtspVersion,
        syntax = "7.1",
        reference(spec = media_standards::RFC2326, clause = "6.1", role = syntax)
    )]
    version: RtspVersion,
    /// Parsed RTSP request header collection.
    #[wire(
        domain = Structure,
        syntax = "5.2",
        reference(spec = media_standards::RFC2326, clause = "4.2", role = syntax)
    )]
    headers: RtspHeaders,
    /// Message body interpreted according to Content-Type and bounded by Content-Length.
    #[wire(
        domain = Contextual,
        syntax = "9",
        reference(spec = media_standards::RFC2326, clause = "4.3", role = syntax)
    )]
    body: Option<Bytes>,
}

impl RtspRequest {
    pub fn builder(method: RtspMethod, target: impl Into<RtspTarget>) -> RtspRequestBuilder {
        RtspRequestBuilder::new(method, target.into())
    }

    pub fn method(&self) -> RtspMethod {
        self.method
    }

    pub fn target(&self) -> &RtspTarget {
        &self.uri
    }

    pub fn uri(&self) -> RtspMessageResult<&Url> {
        match &self.uri {
            RtspTarget::Url(url) => Ok(url),
            RtspTarget::Asterisk => Err(crate::errors::RtspMessageError::InvalidTarget),
        }
    }

    /// Exact request-line input for authentication. Never include it in telemetry.
    pub fn request_target(&self) -> &str {
        self.original_target.as_deref().unwrap_or(self.uri.as_str())
    }

    pub fn version(&self) -> &RtspVersion {
        &self.version
    }

    pub fn headers(&self) -> &RtspHeaders {
        &self.headers
    }

    pub fn body(&self) -> Option<&[u8]> {
        self.body.as_deref()
    }

    pub fn body_text(&self) -> RtspMessageResult<Option<&str>> {
        Ok(self.body().map(std::str::from_utf8).transpose()?)
    }

    fn write_head(&self, f: &mut impl fmt::Write) -> fmt::Result {
        write!(
            f,
            "{} {} {}{}",
            self.method,
            self.request_target(),
            self.version,
            CRLF_STR
        )?;
        write!(f, "{}{}", self.headers, CRLF_STR)
    }
}

impl fmt::Debug for RtspRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtspRequest")
            .field("method", &self.method)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for RtspRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_head(f)?;
        if let Some(body) = &self.body {
            f.write_str(&String::from_utf8_lossy(body))?;
        }
        Ok(())
    }
}
