//! Streaming CMAF / fMP4 HTTP ingest push session (`POST` / `PUT`).

use std::time::Duration;

use axum::body::Body;
use futures::StreamExt;
use mp4_adapter::live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine};
use server_utils::auth::{AuthProtocol, AuthorizedRequest, PublishIntent};
use stream_center::{
    events::{PublishRequest, StreamTrackIds},
    stream_center::StreamCenterHandle,
    stream_source::PublishProtocol,
};
use stream_types::EndpointInfo;

use super::{
    errors::{CmafIngestSessionError, CmafIngestSessionResult},
    obs::CmafIngestSessionObs,
};

const MAX_PRE_INIT_BYTES: usize = 1024 * 1024;
const INIT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub struct CmafIngestSession {
    center: StreamCenterHandle,
    request: AuthorizedRequest<PublishIntent>,
    obs: CmafIngestSessionObs,
}

impl CmafIngestSession {
    pub fn new(center: StreamCenterHandle, request: AuthorizedRequest<PublishIntent>) -> Self {
        Self {
            center,
            request,
            obs: CmafIngestSessionObs::noop(),
        }
    }

    pub fn with_observability(mut self, obs: CmafIngestSessionObs) -> Self {
        self.obs = obs;
        self
    }

    pub async fn run(self, body: Body) -> CmafIngestSessionResult<()> {
        let mut obs = self.obs;
        let (meta, intent, grant) = self.request.into_parts();
        if meta.protocol != AuthProtocol::CmafIngest || grant.is_expired() {
            obs.close(&intent.stream.to_string(), "forbidden");
            return Err(CmafIngestSessionError::Forbidden);
        }

        let stream_key = intent.stream.to_string();
        let mut data_stream = body.into_data_stream();
        let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut pending_frames = Vec::new();
        let mut pre_init_bytes = 0usize;

        // Phase 1: Prepare & parse initialization segment (`ftyp` + `moov`/`mvex`) before
        // claiming stream ownership in `StreamCenter`.
        let init_deadline = tokio::time::sleep(INIT_TIMEOUT);
        tokio::pin!(init_deadline);

        while demux.file_info().is_none() {
            tokio::select! {
                biased;
                _ = grant.expired() => {
                    obs.close(&stream_key, "grant_expired");
                    return Err(CmafIngestSessionError::Forbidden);
                }
                _ = &mut init_deadline => {
                    obs.close(&stream_key, "init_timeout");
                    return Err(CmafIngestSessionError::InitTimeout);
                }
                next = data_stream.next() => {
                    match next {
                        Some(Ok(chunk)) => {
                            pre_init_bytes = pre_init_bytes.saturating_add(chunk.len());
                            obs.on_bytes_received(chunk.len() as u64);
                            if pre_init_bytes > MAX_PRE_INIT_BYTES {
                                obs.close(&stream_key, "init_too_large");
                                return Err(CmafIngestSessionError::InvalidStream(
                                    "CMAF initialization header exceeded 1 MiB limit".into(),
                                ));
                            }
                            if let Err(err) = demux.push_bytes(&chunk, &mut pending_frames) {
                                obs.close(&stream_key, "invalid_init");
                                return Err(err.into());
                            }
                        }
                        Some(Err(err)) => {
                            obs.close(&stream_key, "body_error");
                            return Err(CmafIngestSessionError::BodyRead(err.to_string()));
                        }
                        None => {
                            obs.close(&stream_key, "eof_before_moov");
                            return Err(CmafIngestSessionError::InvalidStream(
                                "CMAF ingest ended before receiving moov init segment".into(),
                            ));
                        }
                    }
                }
            }
        }

        let Some(info) = demux.file_info().cloned() else {
            obs.close(&stream_key, "missing_moov");
            return Err(CmafIngestSessionError::InvalidStream("missing moov".into()));
        };
        if info.video_codec.is_none() && info.audio_codec.is_none() {
            obs.close(&stream_key, "no_tracks");
            return Err(CmafIngestSessionError::InvalidStream(
                "CMAF stream contains neither video nor audio tracks".into(),
            ));
        }

        // Phase 2: Commit ownership in StreamCenter.
        let mut req = PublishRequest::new(PublishProtocol::CmafIngest, intent.stream);
        req.endpoint = EndpointInfo::new(Some(obs.session_id().to_owned()), meta.peer_addr);
        req.attributes = grant.attributes.clone();
        req.track_ids = StreamTrackIds {
            announced_video_codec: info.video_codec,
            announced_audio_codec: info.audio_codec,
            complete: true,
            ..Default::default()
        };

        let mut publication = match self.center.publish(req).await {
            Ok(pub_handle) => pub_handle,
            Err(err) => {
                obs.close(&stream_key, "publish_rejected");
                return Err(err.into());
            }
        };
        publication.ignore_control();
        obs.on_connected(&stream_key, publication.key());

        for frame in pending_frames.drain(..) {
            obs.on_frame_published(&frame);
            tokio::select! {
                biased;
                _ = grant.expired() => {
                    obs.close(&stream_key, "grant_expired");
                    return Err(CmafIngestSessionError::Forbidden);
                }
                res = publication.send(frame) => {
                    if let Err(err) = res {
                        obs.close(&stream_key, "stream_closed");
                        return Err(CmafIngestSessionError::PublishClosed(err.to_string()));
                    }
                }
            }
        }

        // Phase 3: Stream subsequent `[moof][mdat]` fragments until clean EOF, error, or expiry.
        let mut idle_deadline = Box::pin(tokio::time::sleep(READ_IDLE_TIMEOUT));
        loop {
            tokio::select! {
                biased;
                _ = grant.expired() => {
                    obs.close(&stream_key, "grant_expired");
                    return Err(CmafIngestSessionError::Forbidden);
                }
                _ = &mut idle_deadline => {
                    obs.close(&stream_key, "read_idle_timeout");
                    return Err(CmafIngestSessionError::ReadIdleTimeout);
                }
                next = data_stream.next() => {
                    match next {
                        Some(Ok(chunk)) => {
                            if !chunk.is_empty() {
                                idle_deadline = Box::pin(tokio::time::sleep(READ_IDLE_TIMEOUT));
                                obs.on_bytes_received(chunk.len() as u64);
                                if let Err(err) = demux.push_bytes(&chunk, &mut pending_frames) {
                                    obs.close(&stream_key, "demux_error");
                                    return Err(err.into());
                                }
                                for frame in pending_frames.drain(..) {
                                    obs.on_frame_published(&frame);
                                    tokio::select! {
                                        biased;
                                        _ = grant.expired() => {
                                            obs.close(&stream_key, "grant_expired");
                                            return Err(CmafIngestSessionError::Forbidden);
                                        }
                                        res = publication.send(frame) => {
                                            if let Err(err) = res {
                                                obs.close(&stream_key, "stream_closed");
                                                return Err(CmafIngestSessionError::PublishClosed(err.to_string()));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Some(Err(err)) => {
                            obs.close(&stream_key, "body_error");
                            return Err(CmafIngestSessionError::BodyRead(err.to_string()));
                        }
                        None => {
                            if let Err(err) = demux.finish_eof() {
                                obs.close(&stream_key, "truncated_eof");
                                return Err(err.into());
                            }
                            if let Err(err) = publication.close().await {
                                obs.close(&stream_key, "close_error");
                                return Err(err.into());
                            }
                            obs.close(&stream_key, "eos");
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}
