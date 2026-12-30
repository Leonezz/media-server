pub mod builder;
#[cfg(feature = "framed")]
pub mod framed;
pub mod reader;
#[cfg(test)]
mod test;
use std::fmt;

use crate::errors::RtspMessageResult;
use builder::RtspResponseBuilder;
use bytes::Bytes;
use wire_codec::WireSchema;

use crate::{
    consts::{
        common::CRLF_STR,
        status::{RtspStatus, StatusV1, StatusV2},
        version::RtspVersion,
    },
    header::RtspHeaders,
};

/// RTSP response message supporting both RTSP 1.0 and RTSP 2.0 framing.
#[derive(Clone, WireSchema)]
#[wire(
    name = "rtsp_response",
    spec = media_standards::RFC7826,
    syntax = "8",
    reference(spec = media_standards::RFC2326, clause = "7", role = syntax)
)]
#[wire_scope(
    status_line,
    syntax = "8.1",
    reference(spec = media_standards::RFC2326, clause = "7.1", role = syntax),
    doc = "Response start-line: RTSP-Version SP Status-Code SP Reason-Phrase."
)]
#[wire_scope(
    header,
    syntax = "5.2",
    reference(spec = media_standards::RFC2326, clause = "4.2", role = syntax),
    doc = "Single RTSP header line (name: value)."
)]
#[wire_transient(
    reason_phrase,
    domain = Text,
    syntax = "8.1",
    reference(spec = media_standards::RFC2326, clause = "7.1.1", role = syntax),
    doc = "Human-readable textual description associated with the status code."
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
pub struct RtspResponse {
    /// Three-digit status code interpreted under the version in this status line.
    #[wire(
        contextual_values = StatusV2,
        fallback_values = StatusV1,
        syntax = "8.1",
        reference(spec = media_standards::RFC2326, clause = "7.1.1", role = syntax)
    )]
    status: RtspStatus,
    /// RTSP protocol version token (such as RTSP/1.0 or RTSP/2.0).
    #[wire(
        values = RtspVersion,
        syntax = "8.1",
        reference(spec = media_standards::RFC2326, clause = "7.1", role = syntax)
    )]
    version: RtspVersion,
    /// Parsed RTSP response header collection.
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

impl fmt::Debug for RtspResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtspResponse")
            .field("status", &u16::from(self.status))
            .field("version", &self.version)
            .field("cseq", &self.headers.cseq())
            .field("body_len", &self.body().map_or(0, <[u8]>::len))
            .finish_non_exhaustive()
    }
}

impl RtspResponse {
    pub fn builder(status: RtspStatus) -> RtspResponseBuilder {
        RtspResponseBuilder::new(status)
    }

    pub fn status(&self) -> RtspStatus {
        self.status
    }

    /// The status definition for this response's version, if known. This is
    /// static text and never includes the peer's reason phrase.
    pub fn default_reason_phrase(&self) -> Option<&'static str> {
        self.status.reason_phrase(&self.version)
    }

    pub fn version(&self) -> &RtspVersion {
        &self.version
    }

    pub fn set_version(&mut self, version: RtspVersion) -> RtspMessageResult<()> {
        version.validate()?;
        self.version = version;
        Ok(())
    }

    pub fn headers(&self) -> &RtspHeaders {
        &self.headers
    }

    pub fn set_header(
        &mut self,
        key: crate::header::RtspHeader,
        value: impl Into<String>,
    ) -> RtspMessageResult<()> {
        self.headers.set_header(key, value.into())
    }

    pub fn body(&self) -> Option<&[u8]> {
        self.body.as_deref()
    }

    pub fn body_text(&self) -> RtspMessageResult<Option<&str>> {
        Ok(self.body().map(std::str::from_utf8).transpose()?)
    }

    fn write_head(&self, f: &mut impl fmt::Write) -> fmt::Result {
        let phrase = self.default_reason_phrase().unwrap_or("Unknown Status");
        write!(
            f,
            "{} {} {phrase}{}",
            self.version,
            u16::from(self.status),
            CRLF_STR
        )?;
        write!(f, "{}{}", self.headers, CRLF_STR)
    }
}

impl fmt::Display for RtspResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_head(f)?;
        if let Some(body) = &self.body {
            f.write_str(&String::from_utf8_lossy(body))?;
        }
        Ok(())
    }
}
