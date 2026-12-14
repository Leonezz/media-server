//! Pull-driven HTTP-fMP4 session & body stream wrapping [`Fmp4StreamMuxEngine`].

use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use futures::Stream;
use mp4_adapter::{
    live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, FragmentMode},
    track::{supports_audio_codec, supports_video_codec},
};
use server_utils::auth::{AuthProtocol, AuthorizedRequest, PlayIntent};
use stream_center::{
    events::{SubscribeRequest, Subscription},
    gop::MediaFrame,
    stream_center::StreamCenterHandle,
    stream_source::PlayProtocol,
};
use stream_types::EndpointInfo;
use tokio_util::bytes::Bytes;

use crate::sessions::lookahead::{
    DEFAULT_LOOKAHEAD_MAX_BYTES, DEFAULT_LOOKAHEAD_MAX_FRAMES, LookaheadError,
    resolve_codecs_lookahead,
};

use super::{
    errors::{HttpFmp4SessionError, HttpFmp4SessionResult},
    obs::HttpFmp4SessionObs,
};

#[derive(Debug, Clone)]
pub struct HttpFmp4SessionConfig {
    pub fragment_mode: FragmentMode,
}

impl Default for HttpFmp4SessionConfig {
    fn default() -> Self {
        Self {
            fragment_mode: FragmentMode::LowLatency {
                max_fragment_duration_ns: 200_000_000,
                flush_on_video_frame: true,
            },
        }
    }
}

#[derive(Debug)]
pub struct HttpFmp4Session {
    config: HttpFmp4SessionConfig,
    center: StreamCenterHandle,
    request: AuthorizedRequest<PlayIntent>,
    obs: HttpFmp4SessionObs,
}

impl HttpFmp4Session {
    pub fn new(
        config: HttpFmp4SessionConfig,
        center: StreamCenterHandle,
        request: AuthorizedRequest<PlayIntent>,
    ) -> Self {
        Self {
            config,
            center,
            request,
            obs: HttpFmp4SessionObs::noop(),
        }
    }

    pub fn with_observability(mut self, obs: HttpFmp4SessionObs) -> Self {
        self.obs = obs;
        self
    }

    pub async fn into_body_stream(self) -> HttpFmp4SessionResult<HttpFmp4BodyStream> {
        let (meta, intent, grant) = self.request.into_parts();
        if meta.protocol != AuthProtocol::HttpFmp4 || grant.is_expired() {
            return Err(HttpFmp4SessionError::Forbidden);
        }

        let options = intent.options;
        let mut request =
            SubscribeRequest::current(PlayProtocol::HTTPFMP4, intent.stream, options.clone());
        request.endpoint =
            EndpointInfo::new(Some(self.obs.session_id().to_owned()), meta.peer_addr);
        request.attributes = grant.attributes;

        let mut subscription = self.center.subscribe(request).await?;
        let stream_key = subscription.publication().stream_id.to_string();
        let mut has_audio = options.tracks().audio() && subscription.has_audio();
        let mut has_video = options.tracks().video() && subscription.has_video();
        let mut audio = subscription.snapshot().audio.codec();
        let mut video = subscription.snapshot().video.codec();

        if has_video
            && video.is_none_or(supports_video_codec)
            && let Err(error) = subscription.request_keyframe()
        {
            tracing::debug!(%error, "HTTP-fMP4 keyframe request was not delivered");
        }

        // Resolve initial codec presence before emitting immutable moov/mvex init segment.
        let pending = resolve_codecs_lookahead(
            &mut subscription,
            has_audio,
            has_video,
            &mut audio,
            &mut video,
            Duration::from_millis(200),
            DEFAULT_LOOKAHEAD_MAX_FRAMES,
            DEFAULT_LOOKAHEAD_MAX_BYTES,
            None,
        )
        .await
        .map_err(|err| match err {
            LookaheadError::StreamCenter(e) => HttpFmp4SessionError::from(e),
            LookaheadError::RequestTooLarge | LookaheadError::Cancelled => {
                stream_center::errors::StreamCenterError::RequestTooLarge.into()
            }
        })?;

        has_audio &= audio.is_some_and(supports_audio_codec);
        has_video &= video.is_some_and(supports_video_codec);
        options
            .negotiate(has_audio, has_video)
            .map_err(|_| HttpFmp4SessionError::NoCompatibleTracks)?;

        let engine = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: has_video,
            expect_audio: has_audio,
            fragment_mode: self.config.fragment_mode,
            ..Default::default()
        })?;

        self.obs
            .on_connected(&stream_key, subscription.id(), has_video, has_audio);

        Ok(HttpFmp4BodyStream {
            flush_due: None,
            engine,
            subscription: Some(subscription),
            pending,
            stream_key,
            obs: self.obs,
            last_ingested_at: None,
            pending_has_video: false,
        })
    }
}

pub struct HttpFmp4BodyStream {
    flush_due: Option<Pin<Box<tokio::time::Sleep>>>,
    engine: Fmp4StreamMuxEngine,
    subscription: Option<Subscription>,
    pending: VecDeque<MediaFrame>,
    stream_key: String,
    obs: HttpFmp4SessionObs,
    last_ingested_at: Option<Instant>,
    pending_has_video: bool,
}

impl HttpFmp4BodyStream {
    fn teardown(&mut self, reason: &'static str) {
        if self.subscription.take().is_some() {
            self.obs.close(&self.stream_key, reason);
        }
    }
}

impl Stream for HttpFmp4BodyStream {
    type Item = HttpFmp4SessionResult<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        let Some(subscription) = &mut this.subscription else {
            return Poll::Ready(None);
        };

        for _ in 0..32 {
            if let Some(timer) = &mut this.flush_due
                && timer.as_mut().poll(cx).is_ready()
            {
                this.flush_due = None;
                match this.engine.flush() {
                    Ok(Some(chunk)) => {
                        let has_video = std::mem::take(&mut this.pending_has_video);
                        this.obs.on_chunk_flushed(
                            chunk.len() as u64,
                            this.engine.init_emitted(),
                            this.last_ingested_at,
                            has_video,
                        );
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        this.teardown("mux_error");
                        return Poll::Ready(Some(Err(err.into())));
                    }
                }
            }

            let next = match this.pending.pop_front() {
                Some(frame) => Poll::Ready(Ok(Some(frame))),
                None => subscription.poll_recv(cx),
            };
            match next {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(Some(frame))) => {
                    this.obs.on_frame_observed(&frame);
                    let ingested_at = frame.ingested_at();
                    let is_coded_video = frame.is_video() && !frame.is_sequence_header();
                    this.last_ingested_at = ingested_at;
                    this.pending_has_video |= is_coded_video;

                    match this.engine.push_frame(&frame) {
                        Ok(Some(chunk)) => {
                            this.flush_due = None;
                            let has_video = std::mem::take(&mut this.pending_has_video);
                            this.obs.on_chunk_flushed(
                                chunk.len() as u64,
                                this.engine.init_emitted(),
                                ingested_at,
                                has_video,
                            );
                            return Poll::Ready(Some(Ok(chunk)));
                        }
                        Ok(None) => {
                            if this.flush_due.is_none() && this.engine.pending_samples() > 0 {
                                this.flush_due =
                                    Some(Box::pin(tokio::time::sleep(Duration::from_millis(50))));
                            }
                            continue;
                        }
                        Err(err) => {
                            tracing::error!(
                                stream = %this.stream_key,
                                "http-fmp4 mux engine error: {}",
                                err
                            );
                            this.teardown("mux_error");
                            return Poll::Ready(Some(Err(err.into())));
                        }
                    }
                }
                Poll::Ready(Err(err)) => {
                    this.teardown("subscription_failed");
                    return Poll::Ready(Some(Err(err.into())));
                }
                Poll::Ready(Ok(None)) => {
                    let trailing = match this.engine.flush() {
                        Ok(chunk) => chunk,
                        Err(err) => {
                            this.teardown("mux_error");
                            return Poll::Ready(Some(Err(err.into())));
                        }
                    };
                    if let Some(chunk) = trailing {
                        let has_video = std::mem::take(&mut this.pending_has_video);
                        this.obs.on_chunk_flushed(
                            chunk.len() as u64,
                            this.engine.init_emitted(),
                            this.last_ingested_at,
                            has_video,
                        );
                        this.teardown("stream_closed");
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                    this.teardown("stream_closed");
                    return Poll::Ready(None);
                }
            }
        }

        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl Drop for HttpFmp4BodyStream {
    fn drop(&mut self) {
        if self.subscription.is_some() {
            self.obs.on_channel_closed();
            self.teardown("client_disconnected");
        }
    }
}
