//! Streaming CMAF / fMP4 HTTP ingest push session (`POST` / `PUT`).

use std::time::Duration;

use axum::body::Body;
use codec_common::video::VideoCodecCommon;
use futures::StreamExt;
use observability::ObservabilityHub;
use uuid::Uuid;
use yams_diagnostics::{ContextError, Diagnostic, ResultExt, frame, reason};

use mp4_adapter::live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine};
use server_utils::auth::{AuthProtocol, AuthorizedRequest, Grant, PublishIntent};
use stream_center::{
    events::{Publication, PublishError, PublishRequest, StreamTrackIds},
    gop::MediaFrame,
    stream_center::StreamCenterHandle,
    stream_source::PublishProtocol,
};
use stream_types::EndpointInfo;

use crate::sessions::{BoundedControl, STREAM_CENTER_CONTROL_TIMEOUT};

use super::{
    errors::{CmafIngestSessionError, CmafIngestSessionResult},
    obs::{CmafIngestSessionObs, PublishedFrameMeta},
};

const MAX_PRE_INIT_BYTES: usize = 1024 * 1024;
const MAX_INGEST_BOX_BYTES: usize = 8 * 1024 * 1024;
const MAX_INGEST_BUFFER_BYTES: usize = 16 * 1024 * 1024;
const MAX_INGEST_SAMPLES_PER_FRAGMENT: usize = 4096;
const MAX_UNPRODUCTIVE_BYTES: usize = 16 * 1024 * 1024;
const INIT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub struct CmafIngestSession {
    center: StreamCenterHandle,
    request: AuthorizedRequest<PublishIntent>,
    session_id: String,
    obs: CmafIngestSessionObs,
}

impl CmafIngestSession {
    pub fn new(center: StreamCenterHandle, request: AuthorizedRequest<PublishIntent>) -> Self {
        Self {
            center,
            request,
            session_id: Uuid::now_v7().to_string(),
            obs: CmafIngestSessionObs::default(),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn with_observability(
        mut self,
        hub: &ObservabilityHub,
        shutdown: Option<&tokio_util::sync::CancellationToken>,
    ) -> Self {
        self.obs = CmafIngestSessionObs::register(
            hub,
            &self.session_id,
            shutdown,
            &self.request.payload().stream,
        );
        self
    }

    pub async fn run(self, body: Body) -> CmafIngestSessionResult<()> {
        let mut obs = self.obs;
        let (
            meta,
            intent,
            Grant {
                expires_at,
                attributes,
                ..
            },
        ) = self.request.into_parts();
        let mut expiry = crate::sessions::GrantDeadline::new(expires_at);
        if meta.protocol != AuthProtocol::CmafIngest {
            obs.close("forbidden");
            return Err(CmafIngestSessionError::Forbidden);
        }

        let mut data_stream = body.into_data_stream();
        let mut demux = Fmp4StreamDemuxEngine::new_cmaf(Fmp4StreamDemuxConfig {
            max_box_size: MAX_INGEST_BOX_BYTES,
            max_buffer_bytes: MAX_INGEST_BUFFER_BYTES,
            max_samples_per_fragment: MAX_INGEST_SAMPLES_PER_FRAGMENT,
            allow_reinit_moov: false,
            ..Fmp4StreamDemuxConfig::default()
        });
        let mut pending_frames = Vec::new();
        let mut pre_init_bytes = 0usize;

        // Phase 1: Prepare & parse initialization segment (`ftyp` + `moov`/`mvex`) before
        // claiming stream ownership in `StreamCenter`.
        let init_deadline = tokio::time::sleep(INIT_TIMEOUT);
        tokio::pin!(init_deadline);

        // au2C only carries capability maxima and av2C can supply several
        // candidates. Wait for activation before claiming this publication.
        while demux.file_info().is_none_or(|info| {
            info.video_codec == Some(VideoCodecCommon::AV2) && info.total_video_samples == 0
        }) {
            tokio::select! {
                biased;
                _ = &mut expiry => {
                    obs.close("grant_expired");
                    return Err(CmafIngestSessionError::Forbidden);
                }
                _ = &mut init_deadline => {
                    obs.close("init_timeout");
                    return Err(CmafIngestSessionError::InitTimeout);
                }
                next = data_stream.next() => {
                    match next {
                        Some(Ok(chunk)) => {
                            obs.on_bytes_received(chunk.len() as u64);
                            // A transport chunk may cross from moov into a large
                            // first mdat. Enforce the moov budget at the actual
                            // byte boundary, independently of HTTP chunking.
                            let mut remaining = chunk.as_ref();
                            while !remaining.is_empty() {
                                let limit = if demux.file_info().is_some() {
                                    MAX_PRE_INIT_BYTES + MAX_INGEST_BUFFER_BYTES
                                } else {
                                    MAX_PRE_INIT_BYTES
                                };
                                let n = remaining.len().min(limit.saturating_sub(pre_init_bytes));
                                if n == 0 {
                                    obs.close("init_too_large");
                                    return Err(CmafIngestSessionError::InvalidStream(
                                        "CMAF initialization exceeded its byte limit",
                                    ));
                                }
                                let (part, rest) = remaining.split_at(n);
                                remaining = rest;
                                pre_init_bytes += n;
                                let result = demux.push_bytes(part, &mut pending_frames);
                                yams_diagnostics::log_samples!(demux.take_diagnostics());
                                if let Err(err) = result.ctx(CmafIngestSessionError::Mp4AdapterError, |error| {
                                    frame!("cmaf.demux", stage = "init", pre_init_bytes).with_reason(error.diagnostic())
                                }) {
                                    obs.close("invalid_init");
                                    return Err(err);
                                }
                            }
                            if pending_frames.len() > MAX_INGEST_SAMPLES_PER_FRAGMENT
                                && demux.file_info().is_some_and(|info| {
                                    info.video_codec == Some(VideoCodecCommon::AV2) && info.total_video_samples == 0
                                })
                            {
                                obs.close("init_too_large");
                                return Err(CmafIngestSessionError::InvalidStream(
                                    "too many frames before AV2 activation",
                                ));
                            }
                        }
                        Some(Err(err)) => {
                            obs.close("body_error");
                            return Err(ContextError::with_frame(err, frame!("cmaf.read_body", stage = "init", pre_init_bytes).with_reason(reason!("cmaf.body_read"))).into_variant(CmafIngestSessionError::BodyRead));
                        }
                        None => {
                            obs.close("eof_before_moov");
                            return Err(CmafIngestSessionError::InvalidStream(
                                "CMAF ingest ended before initialization completed",
                            ));
                        }
                    }
                }
            }
        }

        let Some(info) = demux.file_info().cloned() else {
            obs.close("missing_moov");
            return Err(CmafIngestSessionError::InvalidStream("missing moov"));
        };
        if info.video_codec.is_none() && info.audio_codec.is_none() {
            obs.close("no_tracks");
            return Err(CmafIngestSessionError::InvalidStream(
                "CMAF stream contains neither video nor audio tracks",
            ));
        }

        // Phase 2: Commit ownership in StreamCenter.
        let mut req = PublishRequest::new(PublishProtocol::CmafIngest, intent.stream);
        req.endpoint = EndpointInfo::new(Some(self.session_id), meta.peer_addr);
        req.attributes = attributes;
        req.track_ids = StreamTrackIds {
            announced_video_codec: info.video_codec,
            announced_audio_codec: info.audio_codec,
            complete: true,
            ..Default::default()
        };

        let mut publication = match expiry.run_control(self.center.publish(req)).await {
            BoundedControl::GrantExpired => {
                obs.close("grant_expired");
                return Err(CmafIngestSessionError::Forbidden);
            }
            BoundedControl::Timeout(elapsed) => {
                obs.close("publish_timeout");
                return Err(ContextError::with_frame(
                    elapsed,
                    frame!(
                        "cmaf.publish",
                        timeout_s = STREAM_CENTER_CONTROL_TIMEOUT.as_secs()
                    )
                    .with_reason(reason!("cmaf.publish_timeout")),
                )
                .into_variant(CmafIngestSessionError::ControlTimeout));
            }
            BoundedControl::Ready(Ok(pub_handle)) => pub_handle,
            BoundedControl::Ready(Err(err)) => {
                obs.close("publish_rejected");
                return Err(err.into());
            }
        };
        publication.ignore_control();
        obs.on_connected(publication.key());

        for frame in pending_frames.drain(..) {
            publish_one_frame(&publication, &mut expiry, &mut obs, frame).await?;
        }

        // Phase 3: Stream subsequent `[moof][mdat]` fragments until clean EOF, error, or expiry.
        let mut idle_deadline = Box::pin(tokio::time::sleep(READ_IDLE_TIMEOUT));
        let mut bytes_since_last_frame = 0usize;
        loop {
            tokio::select! {
                biased;
                _ = &mut expiry => {
                    obs.close("grant_expired");
                    return Err(CmafIngestSessionError::Forbidden);
                }
                _ = &mut idle_deadline => {
                    obs.close("read_idle_timeout");
                    return Err(CmafIngestSessionError::ReadIdleTimeout);
                }
                next = data_stream.next() => {
                    match next {
                        Some(Ok(chunk)) => {
                            if !chunk.is_empty() {
                                obs.on_bytes_received(chunk.len() as u64);
                                bytes_since_last_frame =
                                    bytes_since_last_frame.saturating_add(chunk.len());
                                let result = demux.push_bytes(&chunk, &mut pending_frames);
                                yams_diagnostics::log_samples!(demux.take_diagnostics());
                                if let Err(err) = result.ctx(CmafIngestSessionError::Mp4AdapterError, |error| {
                    frame!("cmaf.demux", stage = "media", bytes_since_last_frame).with_reason(error.diagnostic())
                }) {
                                    obs.close("demux_error");
                                    return Err(err);
                                }
                                if !pending_frames.is_empty() {
                                    bytes_since_last_frame = 0;
                                    idle_deadline =
                                        Box::pin(tokio::time::sleep(READ_IDLE_TIMEOUT));
                                    for frame in pending_frames.drain(..) {
                                        publish_one_frame(
                                            &publication,
                                            &mut expiry,
                                            &mut obs,
                                            frame,
                                        )
                                        .await?;
                                    }
                                } else if bytes_since_last_frame > MAX_UNPRODUCTIVE_BYTES {
                                    obs.close("unproductive_bytes_limit");
                                    return Err(CmafIngestSessionError::InvalidStream(
                                        "CMAF ingest exceeded 16 MiB without producing a media frame",
                                    ));
                                }
                            }
                        }
                        Some(Err(err)) => {
                            obs.close("body_error");
                            return Err(ContextError::with_frame(err, frame!("cmaf.read_body", stage = "media", bytes_since_last_frame).with_reason(reason!("cmaf.body_read"))).into_variant(CmafIngestSessionError::BodyRead));
                        }
                        None => {
                            if let Err(err) = demux.finish_eof().ctx(CmafIngestSessionError::Mp4AdapterError, |error| {
                    frame!("cmaf.demux", stage = "eof", bytes_since_last_frame).with_reason(error.diagnostic())
                }) {
                                obs.close("truncated_eof");
                                return Err(err);
                            }
                            if let Err(err) = publication.close().await {
                                obs.close("close_error");
                                return Err(err.into());
                            }
                            obs.close("eos");
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}

async fn publish_one_frame(
    publication: &Publication,
    expiry: &mut crate::sessions::GrantDeadline,
    obs: &mut CmafIngestSessionObs,
    frame: MediaFrame,
) -> CmafIngestSessionResult<()> {
    let frame_meta = PublishedFrameMeta::from_frame(&frame);
    tokio::select! {
        biased;
        _ = expiry => {
            obs.close("grant_expired");
            Err(CmafIngestSessionError::Forbidden)
        }
        res = publication.send(frame) => {
            match res {
                Ok(()) => {
                    obs.on_frame_published_meta(frame_meta);
                    Ok(())
                }
                Err(PublishError::FrameTooLarge(rejected)) => {
                    obs.close("frame_too_large");
                    Err(CmafIngestSessionError::FrameTooLarge(rejected.retained_bytes()))
                }
                // Release the rejected frame here. Propagating PublishError would keep
                // its encoded media alive for as long as the response error.
                Err(PublishError::Closed(_)) => {
                    obs.close("stream_closed");
                    Err(CmafIngestSessionError::PublishClosed)
                }
                Err(PublishError::Full(_)) => {
                    obs.close("publish_full");
                    Err(CmafIngestSessionError::PublishFull)
                }
            }
        }
    }
}
