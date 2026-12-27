//! The driver owns scheduling, limits and delivery. A source only opens a
//! manifest or one media resource. No transport is inferred from a child URI.

use std::{
    future::Future,
    sync::{Arc, Mutex},
};

use client_utils::{
    errors::{ClientUtilsError, ClientUtilsResult},
    http::{CredentialScope, HttpClient, HttpClientBackend, HttpClientConnection, HttpMethod},
    tap::WireTap,
};
use mp4_adapter::live::Fmp4StreamDemuxConfig;
use tokio_util::bytes::Bytes;
use url::Url;

use super::ByteSliceRange;
use crate::{
    engine::HttpFmp4DemuxEngine,
    errors::{HttpFmp4ClientError, HttpFmp4ClientResult},
};

#[derive(Clone, Copy, Debug)]
pub enum ResourceKind {
    Manifest,
    Segment { range: Option<ByteSliceRange> },
}

pub struct ResourceRequest<'a> {
    pub url: &'a Url,
    pub kind: ResourceKind,
    pub(super) accept: &'static str,
    pub(super) extra_headers: &'a [(String, String)],
}

pub enum ResourceResponse<B> {
    Complete { final_url: Url, body: B },
    Range(B),
    Rejected(u16),
}

impl<B> ResourceResponse<B> {
    pub(super) fn into_manifest(self) -> HttpFmp4ClientResult<(Url, B)> {
        let status = match self {
            Self::Complete { final_url, body } => return Ok((final_url, body)),
            Self::Range(_) => 206,
            Self::Rejected(status) => status,
        };
        Err(HttpFmp4ClientError::UnexpectedHttpStatus { status })
    }
}

pub trait ResourceBody: Send {
    fn next_chunk(&mut self) -> impl Future<Output = ClientUtilsResult<Option<Bytes>>> + Send;
}

/// Static HTTP playlists still use CMAF playback rules. Only an explicit
/// recording reader may retain unsupported descriptions for inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentPurpose {
    CmafPlayback,
    RecordingInspection,
}

impl SegmentPurpose {
    pub fn demux(self, config: Fmp4StreamDemuxConfig) -> HttpFmp4DemuxEngine {
        match self {
            Self::CmafPlayback => HttpFmp4DemuxEngine::new_cmaf(config),
            Self::RecordingInspection => HttpFmp4DemuxEngine::new_recording(config),
        }
    }

    /// Demux engine that auto-detects ISO BMFF/CMAF or MPEG-TS segments (used by HLS).
    pub fn hls_demux(self, config: Fmp4StreamDemuxConfig) -> HttpFmp4DemuxEngine {
        match self {
            Self::CmafPlayback => HttpFmp4DemuxEngine::new_hls_auto(config, true),
            Self::RecordingInspection => HttpFmp4DemuxEngine::new_hls_auto(config, false),
        }
    }

    pub const fn requires_static_manifest(self) -> bool {
        matches!(self, Self::RecordingInspection)
    }
}

pub trait SegmentSource<T: WireTap>: Send {
    type Body: ResourceBody;

    fn fetch(
        &mut self,
        request: ResourceRequest<'_>,
        tap: Arc<Mutex<T>>,
    ) -> impl Future<Output = ClientUtilsResult<ResourceResponse<Self::Body>>> + Send;

    fn http_scope(&self) -> Option<&CredentialScope> {
        None
    }

    fn purpose(&self) -> SegmentPurpose {
        SegmentPurpose::CmafPlayback
    }
}

impl<C: HttpClientConnection> ResourceBody for C {
    fn next_chunk(&mut self) -> impl Future<Output = ClientUtilsResult<Option<Bytes>>> + Send {
        self.next_body_chunk()
    }
}

impl<B: HttpClientBackend, T: WireTap> SegmentSource<T> for HttpClient<B> {
    type Body = B::Connection<T>;

    fn http_scope(&self) -> Option<&CredentialScope> {
        Some(self.scope())
    }

    async fn fetch(
        &mut self,
        request: ResourceRequest<'_>,
        tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<ResourceResponse<Self::Body>> {
        let mut headers = Vec::with_capacity(request.extra_headers.len() + 2);
        headers.push(("Accept".to_owned(), request.accept.to_owned()));
        headers.extend(request.extra_headers.iter().cloned());
        if let ResourceKind::Segment { range: Some(br) } = request.kind {
            let end = br
                .length
                .checked_sub(1)
                .and_then(|n| br.offset.checked_add(n))
                .ok_or_else(|| ClientUtilsError::HttpProtocol("invalid byte range".into()))?;
            headers.push(("Range".to_owned(), format!("bytes={}-{end}", br.offset)));
        }
        let (final_url, head, body) = self
            .execute_with_tap(request.url, HttpMethod::Get, headers, Bytes::new(), tap)
            .await?;
        Ok(match head.status {
            200 => ResourceResponse::Complete { final_url, body },
            206 => ResourceResponse::Range(body),
            status => ResourceResponse::Rejected(status),
        })
    }
}
