//! Pull-driven HTTP-fMP4 session & body stream wrapping [`Fmp4StreamMuxEngine`].

use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use futures::Stream;
use thiserror::Error;
use tokio_util::bytes::Bytes;

use mp4_adapter::{
    live::{
        Fmp4EmittedChunk, Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, FragmentMode,
        combine_emitted_chunks,
    },
    track::{supports_audio_codec, supports_video_codec},
};
use server_utils::auth::{AuthProtocol, AuthorizedRequest, PlayIntent};
use stream_center::{
    errors::StreamCenterError,
    events::{SubscribeRequest, Subscription},
    gop::MediaFrame,
    stream_center::StreamCenterHandle,
    stream_source::PlayProtocol,
};
use stream_types::EndpointInfo;

use crate::sessions::{
    cmaf_packager::MAX_CMAF_INIT_TIMEOUT,
    lookahead::{
        COMPANION_LOOKAHEAD_TIMEOUT, DEFAULT_LOOKAHEAD_MAX_BYTES, DEFAULT_LOOKAHEAD_MAX_FRAMES,
        InitialCodecLookaheadError, resolve_initial_and_companion_codecs,
    },
};

use super::{
    errors::{HttpFmp4SessionError, HttpFmp4SessionResult},
    obs::HttpFmp4SessionObs,
};

const DEFAULT_FMP4_INIT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum HttpFmp4SessionConfigError {
    #[error("expected duration between 1ms and 60000ms")]
    InvalidMaxFragmentDuration,
    #[error("expected init_timeout > 0 and <= 3600000ms")]
    InvalidInitTimeout,
}

impl HttpFmp4SessionConfigError {
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::InvalidMaxFragmentDuration => "expected duration between 1ms and 60000ms",
            Self::InvalidInitTimeout => "expected init_timeout > 0 and <= 3600000ms",
        }
    }
}

/// Validated HTTP-fMP4 pull session configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpFmp4SessionConfig {
    fragment_mode: FragmentMode,
    init_timeout: Duration,
}

impl Default for HttpFmp4SessionConfig {
    fn default() -> Self {
        Self {
            fragment_mode: FragmentMode::LowLatency {
                max_fragment_duration_ns: 200_000_000,
                flush_on_video_frame: true,
            },
            init_timeout: DEFAULT_FMP4_INIT_TIMEOUT,
        }
    }
}

impl HttpFmp4SessionConfig {
    pub fn try_new(fragment_mode: FragmentMode) -> Result<Self, HttpFmp4SessionConfigError> {
        match fragment_mode {
            FragmentMode::EveryKeyframe => {}
            FragmentMode::LowLatency {
                max_fragment_duration_ns,
                ..
            } => {
                if !(1_000_000..=60_000_000_000).contains(&max_fragment_duration_ns) {
                    return Err(HttpFmp4SessionConfigError::InvalidMaxFragmentDuration);
                }
            }
        }
        Ok(Self {
            fragment_mode,
            init_timeout: DEFAULT_FMP4_INIT_TIMEOUT,
        })
    }

    pub fn with_init_timeout(
        mut self,
        init_timeout: Duration,
    ) -> Result<Self, HttpFmp4SessionConfigError> {
        if init_timeout.is_zero() || init_timeout > MAX_CMAF_INIT_TIMEOUT {
            return Err(HttpFmp4SessionConfigError::InvalidInitTimeout);
        }
        self.init_timeout = init_timeout;
        Ok(self)
    }

    #[inline]
    pub const fn fragment_mode(&self) -> FragmentMode {
        self.fragment_mode
    }

    #[inline]
    pub const fn init_timeout(&self) -> Duration {
        self.init_timeout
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

    pub async fn into_body_stream(mut self) -> HttpFmp4SessionResult<HttpFmp4BodyStream> {
        let (meta, intent, grant) = self.request.into_parts();
        let target_key = intent.stream.to_string();
        if meta.protocol != AuthProtocol::HttpFmp4 || grant.is_expired() {
            self.obs.close(&target_key, "forbidden");
            return Err(HttpFmp4SessionError::Forbidden);
        }

        let options = intent.options;
        let mut request =
            SubscribeRequest::current(PlayProtocol::HTTPFMP4, intent.stream, options.clone());
        request.endpoint =
            EndpointInfo::new(Some(self.obs.session_id().to_owned()), meta.peer_addr);
        request.attributes = grant.attributes.clone();

        let mut subscription = match self.center.subscribe(request).await {
            Ok(sub) => sub,
            Err(err) => {
                self.obs.close(&target_key, "subscribe_failed");
                return Err(err.into());
            }
        };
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
        let pending = match resolve_initial_and_companion_codecs(
            &mut subscription,
            has_audio,
            has_video,
            options.preferred_layer().is_some(),
            &mut audio,
            &mut video,
            self.config.init_timeout(),
            COMPANION_LOOKAHEAD_TIMEOUT,
            DEFAULT_LOOKAHEAD_MAX_FRAMES,
            DEFAULT_LOOKAHEAD_MAX_BYTES,
            None,
            Some(&grant),
        )
        .await
        {
            Ok(frames) => frames,
            Err(InitialCodecLookaheadError::Forbidden) => {
                self.obs.close(&stream_key, "grant_expired");
                return Err(HttpFmp4SessionError::Forbidden);
            }
            Err(InitialCodecLookaheadError::EmptyEof) => {
                let sid = subscription.publication().stream_id.clone();
                self.obs.close(&stream_key, "stream_not_found");
                return Err(StreamCenterError::StreamNotFound(sid).into());
            }
            Err(InitialCodecLookaheadError::InitTimeout) => {
                self.obs.close(&stream_key, "init_timeout");
                return Err(HttpFmp4SessionError::InitTimeout);
            }
            Err(InitialCodecLookaheadError::StreamCenter(e)) => {
                self.obs.close(&stream_key, "lookahead_failed");
                return Err(HttpFmp4SessionError::from(e));
            }
            Err(
                InitialCodecLookaheadError::RequestTooLarge | InitialCodecLookaheadError::Cancelled,
            ) => {
                self.obs.close(&stream_key, "lookahead_overflow");
                return Err(HttpFmp4SessionError::LookaheadOverflow);
            }
        };

        if grant.is_expired() {
            self.obs.close(&stream_key, "grant_expired");
            return Err(HttpFmp4SessionError::Forbidden);
        }

        has_audio &= audio.is_some_and(supports_audio_codec);
        has_video &= video.is_some_and(supports_video_codec);
        if options.negotiate(has_audio, has_video).is_err() {
            self.obs.close(&stream_key, "no_compatible_tracks");
            return Err(HttpFmp4SessionError::NoCompatibleTracks);
        }

        let engine = match Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: has_video,
            expect_audio: has_audio,
            fragment_mode: self.config.fragment_mode(),
            ..Default::default()
        }) {
            Ok(eng) => eng,
            Err(err) => {
                self.obs.close(&stream_key, "mux_init_failed");
                return Err(err.into());
            }
        };

        self.obs
            .on_connected(&stream_key, subscription.id(), has_video, has_audio);

        Ok(HttpFmp4BodyStream {
            flush_due: None,
            first_buffered_at: None,
            engine,
            subscription: Some(subscription),
            pending,
            stream_key,
            obs: self.obs,
        })
    }
}

pub struct HttpFmp4BodyStream {
    flush_due: Option<Pin<Box<tokio::time::Sleep>>>,
    first_buffered_at: Option<tokio::time::Instant>,
    engine: Fmp4StreamMuxEngine,
    subscription: Option<Subscription>,
    pending: VecDeque<MediaFrame>,
    stream_key: String,
    obs: HttpFmp4SessionObs,
}

impl HttpFmp4BodyStream {
    fn teardown(&mut self, reason: &'static str) {
        self.flush_due = None;
        self.first_buffered_at = None;
        if self.subscription.take().is_some() {
            self.obs.close(&self.stream_key, reason);
        }
    }

    /// Read the samples the mux actually emitted. The frame that caused
    /// a cut can already belong to a different fragment.
    fn emit<'a>(&self, chunks: impl IntoIterator<Item = &'a Fmp4EmittedChunk>) -> Option<Bytes> {
        let mut video = false;
        let mut last = None;
        let bytes = combine_emitted_chunks(chunks.into_iter().inspect(|chunk| {
            video |= chunk.video_samples > 0;
            last = last.max(chunk.last_ingested_at);
        }))?;
        self.obs
            .on_chunk_flushed(bytes.len() as u64, self.engine.init_emitted(), last, video);
        Some(bytes)
    }

    fn sync_flush_timer(&mut self) {
        let desired = self
            .first_buffered_at
            .and_then(|t0| self.engine.poll_flush_delay().map(|delay| t0 + delay));
        match desired {
            Some(deadline) => match &mut self.flush_due {
                Some(timer) => {
                    if timer.deadline() != deadline {
                        timer.as_mut().reset(deadline);
                    }
                }
                None => {
                    self.flush_due = Some(Box::pin(tokio::time::sleep_until(deadline)));
                }
            },
            None => {
                self.flush_due = None;
            }
        }
    }
}

impl Stream for HttpFmp4BodyStream {
    type Item = HttpFmp4SessionResult<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        if this.subscription.is_none() {
            return Poll::Ready(None);
        }

        for _ in 0..32 {
            this.sync_flush_timer();
            if let Some(timer) = &mut this.flush_due
                && timer.as_mut().poll(cx).is_ready()
            {
                this.flush_due = None;
                match this
                    .engine
                    .poll_timeout_traced()
                    .map(|chunks| this.emit(&chunks))
                {
                    Ok(Some(chunk)) => {
                        this.first_buffered_at =
                            (this.engine.pending_samples() > 0).then(tokio::time::Instant::now);
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                    Ok(None) => {
                        if this.engine.pending_samples() == 0 {
                            this.first_buffered_at = None;
                        }
                    }
                    Err(err) => {
                        this.teardown("mux_error");
                        return Poll::Ready(Some(Err(err.into())));
                    }
                }
            }

            let next = match this.pending.pop_front() {
                Some(frame) => Poll::Ready(Ok(Some(frame))),
                None => {
                    let Some(subscription) = &mut this.subscription else {
                        return Poll::Ready(None);
                    };
                    subscription.poll_recv(cx)
                }
            };
            match next {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(Some(frame))) => match this.engine.push_frame_traced(&frame) {
                    Ok(trace) => {
                        if trace.accepted {
                            this.obs.on_frame_observed(&frame);
                        }
                        if let Some(chunk) = this.emit(trace.all_chunks()) {
                            this.flush_due = None;
                            this.first_buffered_at =
                                (this.engine.pending_samples() > 0).then(tokio::time::Instant::now);
                            return Poll::Ready(Some(Ok(chunk)));
                        }
                        if this.engine.pending_samples() > 0 {
                            this.first_buffered_at
                                .get_or_insert_with(tokio::time::Instant::now);
                        } else {
                            this.first_buffered_at = None;
                            this.flush_due = None;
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
                },
                Poll::Ready(Err(err)) => {
                    this.teardown("subscription_failed");
                    return Poll::Ready(Some(Err(err.into())));
                }
                Poll::Ready(Ok(None)) => {
                    this.flush_due = None;
                    this.first_buffered_at = None;
                    let trailing = match this.engine.finish_eof_traced() {
                        Ok(chunks) => this.emit(&chunks),
                        Err(err) => {
                            this.teardown("mux_error");
                            return Poll::Ready(Some(Err(err.into())));
                        }
                    };
                    if let Some(chunk) = trailing {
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
