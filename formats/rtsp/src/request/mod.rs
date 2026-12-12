pub mod builder;
pub mod framed;
pub mod reader;
#[cfg(test)]
mod test;
use std::fmt;

use crate::errors::RtspMessageResult;
use tokio_util::bytes::Bytes;
use url::Url;
use wire_codec::WireSchema;

use crate::{
    consts::{common::CRLF_STR, methods::RtspMethod, version::RtspVersion},
    header::RtspHeaders,
};

use builder::RtspRequestBuilder;

/// An absolute RTSP URI, or a server-wide OPTIONS target.
#[derive(Debug, Clone, PartialEq, Eq)]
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

impl fmt::Display for RtspTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(url) => url.fmt(f),
            Self::Asterisk => f.write_str("*"),
        }
    }
}

impl RtspTarget {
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

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "rtsp_request")]
#[wire_scope(request_line)]
#[wire_scope(header)]
#[wire_transient(header_name)]
#[wire_transient(header_value)]
pub struct RtspRequest {
    method: RtspMethod,
    uri: RtspTarget,
    version: RtspVersion,
    headers: RtspHeaders,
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
            self.method, self.uri, self.version, CRLF_STR
        )?;
        write!(f, "{}{}", self.headers, CRLF_STR)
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
