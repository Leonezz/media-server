pub mod builder;
pub mod framed;
pub mod reader;
#[cfg(test)]
mod test;
use std::fmt;

use crate::errors::RtspMessageResult;
use builder::RtspResponseBuilder;
use tokio_util::bytes::Bytes;
use wire_codec::WireSchema;

use crate::{
    consts::{common::CRLF_STR, status::RtspStatus, version::RtspVersion},
    header::RtspHeaders,
};

#[derive(Clone, WireSchema)]
#[wire(name = "rtsp_response")]
#[wire_scope(status_line)]
#[wire_scope(header)]
#[wire_transient(reason_phrase)]
#[wire_transient(header_name)]
#[wire_transient(header_value)]
pub struct RtspResponse {
    status: RtspStatus,
    version: RtspVersion,
    headers: RtspHeaders,
    body: Option<Bytes>,
}

impl fmt::Debug for RtspResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtspResponse")
            .field("status", &self.status)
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
        write!(f, "{} {}{}", self.version, self.status, CRLF_STR)?;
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
