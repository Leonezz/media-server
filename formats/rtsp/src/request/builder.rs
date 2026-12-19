use tokio_util::bytes::Bytes;

use crate::{
    consts::{methods::RtspMethod, version::RtspVersion},
    errors::RtspMessageResult,
    header::{ContentType, RtspHeader, RtspHeaders},
};

use super::{RtspRequest, RtspTarget};

#[must_use]
pub struct RtspRequestBuilder {
    method: RtspMethod,
    target: RtspTarget,
    version: RtspVersion,
    headers: RtspHeaders,
    body: Option<(ContentType, Bytes)>,
}

impl std::fmt::Debug for RtspRequestBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspRequestBuilder")
            .field("method", &self.method)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl RtspRequestBuilder {
    pub(super) fn new(method: RtspMethod, target: RtspTarget) -> Self {
        Self {
            method,
            target,
            version: RtspVersion::default(),
            headers: RtspHeaders::default(),
            body: None,
        }
    }

    pub fn version(mut self, version: RtspVersion) -> Self {
        self.version = version;
        self
    }

    pub fn header(mut self, key: RtspHeader, value: impl Into<String>) -> RtspMessageResult<Self> {
        self.headers.append_header(key, value.into())?;
        Ok(self)
    }

    pub fn headers(
        mut self,
        headers: impl IntoIterator<Item = (RtspHeader, String)>,
    ) -> RtspMessageResult<Self> {
        for (key, value) in headers {
            self.headers.append_header(key, value)?;
        }
        Ok(self)
    }

    pub fn body(mut self, content_type: ContentType, body: impl Into<Bytes>) -> Self {
        self.body = Some((content_type, body.into()));
        self
    }

    pub fn build(mut self) -> RtspMessageResult<RtspRequest> {
        self.target.validate(self.method)?;
        self.version.validate()?;
        let body = self.headers.finish_body(self.body)?;
        Ok(RtspRequest {
            method: self.method,
            uri: self.target,
            original_target: None,
            version: self.version,
            headers: self.headers,
            body,
        })
    }
}
