//! Pull-driven HTTP-fMP4 session & body stream wrapping [`Fmp4StreamMuxEngine`].

use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use codec_common::video::VideoCodecCommon;
use futures::Stream;
use thiserror::Error;
use tokio_util::bytes::Bytes;
use uuid::Uuid;
use yams_diagnostics::{ContextError, Diagnostic, ResultExt, frame, reason};

use mp4_adapter::live::{
    Fmp4EmittedChunk, Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, FragmentMode,
    combine_emitted_chunks,
};
use observability::ObservabilityHub;
use server_utils::auth::{AuthProtocol, AuthorizedRequest, Grant, PlayIntent};
use server_utils::playback::{LiveSubscription, Playback};
use stream_center::{
    errors::StreamCenterError, events::TryRecvError, gop::MediaFrame,
    stream_center::StreamCenterHandle, stream_source::PlayProtocol,
};
use stream_types::EndpointInfo;

use crate::sessions::{
    BoundedControl, STREAM_CENTER_CONTROL_TIMEOUT,
    cmaf_packager::MAX_CMAF_INIT_TIMEOUT,
    lookahead::{
        InitialCodecError, InitialTracks, LookaheadError, MAX_FRAMES, MuxProfile,
        resolve_mux_tracks,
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
    playback: Playback,
    request: AuthorizedRequest<PlayIntent>,
    session_id: String,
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
            playback: Playback::default(),
            request,
            session_id: Uuid::now_v7().to_string(),
            obs: HttpFmp4SessionObs::default(),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn with_playback(mut self, playback: Playback) -> Self {
        self.playback = playback;
        self
    }

    pub fn with_observability(
        mut self,
        hub: &ObservabilityHub,
        shutdown: Option<&tokio_util::sync::CancellationToken>,
    ) -> Self {
        self.obs = HttpFmp4SessionObs::register(
            hub,
            &self.session_id,
            shutdown,
            &self.request.payload().stream,
        );
        self
    }

    pub async fn into_body_stream(mut self) -> HttpFmp4SessionResult<HttpFmp4BodyStream> {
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
        if meta.protocol != AuthProtocol::HttpFmp4 {
            self.obs.close("forbidden");
            return Err(HttpFmp4SessionError::Forbidden);
        }

        let options = intent.options.clone();
        let subscribe = self.playback.subscribe(
            &self.center,
            PlayProtocol::HTTPFMP4,
            intent,
            EndpointInfo::new(Some(self.session_id), meta.peer_addr),
            attributes,
        );
        let mut subscription = match expiry.run_control(subscribe).await {
            BoundedControl::GrantExpired => {
                self.obs.close("grant_expired");
                return Err(HttpFmp4SessionError::Forbidden);
            }
            BoundedControl::Timeout(elapsed) => {
                self.obs.close("subscribe_timeout");
                return Err(ContextError::with_frame(
                    elapsed,
                    frame!(
                        "http.fmp4.subscribe",
                        timeout_s = STREAM_CENTER_CONTROL_TIMEOUT.as_secs()
                    )
                    .with_reason(reason!("http.fmp4.subscribe_timeout")),
                )
                .into_variant(HttpFmp4SessionError::ControlTimeout));
            }
            BoundedControl::Ready(Ok(sub)) => sub,
            BoundedControl::Ready(Err(err)) => {
                self.obs.close("subscribe_failed");
                return Err(err.into());
            }
        };
        let InitialTracks {
            has_audio,
            has_video,
            check_late_video,
            mut pending,
        } = match resolve_mux_tracks(
            &mut subscription,
            &options,
            MuxProfile::Continuous,
            tokio::time::Instant::now() + self.config.init_timeout(),
            &mut expiry,
        )
        .await
        {
            Ok(tracks) if !expiry.is_expired() => tracks,
            Ok(_) | Err(InitialCodecError::Probe(LookaheadError::Interrupted)) => {
                self.obs.close("grant_expired");
                return Err(HttpFmp4SessionError::Forbidden);
            }
            Err(InitialCodecError::EmptyEof) => {
                let sid = subscription.publication().stream_id.clone();
                self.obs.close("stream_not_found");
                return Err(StreamCenterError::StreamNotFound(sid).into());
            }
            Err(InitialCodecError::InitTimeout) => {
                self.obs.close("init_timeout");
                return Err(HttpFmp4SessionError::InitTimeout);
            }
            Err(InitialCodecError::Probe(LookaheadError::StreamCenter(e))) => {
                self.obs.close("lookahead_failed");
                return Err(HttpFmp4SessionError::from(e));
            }
            Err(InitialCodecError::Probe(LookaheadError::Overflow(limit))) => {
                self.obs.close("lookahead_overflow");
                return Err(HttpFmp4SessionError::from(limit));
            }
            Err(InitialCodecError::NoCompatibleTracks | InitialCodecError::UnsupportedAudio(_)) => {
                self.obs.close("no_compatible_tracks");
                return Err(HttpFmp4SessionError::NoCompatibleTracks);
            }
        };

        let mut engine = match Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: has_video,
            expect_audio: has_audio,
            fragment_mode: self.config.fragment_mode(),
            ..Default::default()
        }) {
            Ok(eng) => eng,
            Err(err) => {
                self.obs.close("mux_init_failed");
                return Err(err.into());
            }
        };

        let mut primed = Vec::new();
        let mut accepted = Vec::new();
        if has_video
            && let Some(start) = pending
                .iter()
                .position(|frame| frame.video_codec_id() == Some(VideoCodecCommon::AV2))
        {
            for frame in pending.drain(..=start) {
                match engine.push_frame_traced(&frame) {
                    Ok(trace) if trace.accepted || frame.video_codec_id().is_none() => {
                        if trace.accepted {
                            accepted.push(frame);
                        }
                        primed.extend(trace.into_chunks());
                    }
                    _ => {
                        self.obs.close("no_compatible_tracks");
                        return Err(HttpFmp4SessionError::NoCompatibleTracks);
                    }
                }
            }
        } else {
            // A snapshot can name the codec before we have seen its sample entry.
            // Prepare the available header prefix on the very muxer the body will
            // own. Do not wait for late configuration or consume the first sample.
            for _ in 0..MAX_FRAMES {
                let frame = match pending.pop_front() {
                    Some(frame) => frame,
                    None => match subscription.try_recv() {
                        Ok(Some(frame)) => frame,
                        Ok(None) | Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Failed(error)) => {
                            self.obs.close("lookahead_failed");
                            return Err(error.into());
                        }
                    },
                };
                if check_late_video && MuxProfile::Continuous.rejects_late_video(&frame) {
                    self.obs.close("no_compatible_tracks");
                    return Err(HttpFmp4SessionError::NoCompatibleTracks);
                }
                if !frame.is_sequence_header() && !frame.is_metadata() {
                    pending.push_front(frame);
                    break;
                }
                match engine.push_frame_traced(&frame) {
                    Ok(trace) => {
                        // Without samples neither init nor buffered emsgs can flush.
                        debug_assert!(trace.all_chunks().next().is_none());
                        if trace.accepted {
                            accepted.push(frame);
                        }
                    }
                    Err(error) => {
                        self.obs.close("mux_init_failed");
                        return Err(error.into());
                    }
                }
            }
        }
        if expiry.is_expired() {
            self.obs.close("grant_expired");
            return Err(HttpFmp4SessionError::Forbidden);
        }
        self.obs.on_connected(
            subscription.publication(),
            subscription.id(),
            has_video,
            has_audio,
        );
        for frame in &accepted {
            self.obs.on_frame_observed(frame);
        }

        Ok(HttpFmp4BodyStream {
            expiry,
            lifetime: crate::sessions::PlaybackLifetime {
                expires_at,
                shutdown: None,
            },
            flush_due: None,
            first_buffered_at: (engine.pending_samples() > 0).then(tokio::time::Instant::now),
            primed,
            engine,
            subscription: Some(subscription),
            check_late_video,
            pending,
            obs: self.obs,
        })
    }
}

pub struct HttpFmp4BodyStream {
    pub(crate) lifetime: crate::sessions::PlaybackLifetime,
    expiry: crate::sessions::GrantDeadline,
    flush_due: Option<Pin<Box<tokio::time::Sleep>>>,
    first_buffered_at: Option<tokio::time::Instant>,
    engine: Fmp4StreamMuxEngine,
    primed: Vec<Fmp4EmittedChunk>,
    subscription: Option<LiveSubscription>,
    check_late_video: bool,
    pending: VecDeque<MediaFrame>,
    obs: HttpFmp4SessionObs,
}

impl HttpFmp4BodyStream {
    fn teardown(&mut self, reason: &'static str) {
        self.flush_due = None;
        self.first_buffered_at = None;
        if self.subscription.take().is_some() {
            self.obs.close(reason);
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
        if Pin::new(&mut this.expiry).poll(cx).is_ready() {
            this.teardown("grant_expired");
            return Poll::Ready(None);
        }
        if this.subscription.is_none() {
            return Poll::Ready(None);
        }
        if !this.primed.is_empty() {
            let chunks = std::mem::take(&mut this.primed);
            if let Some(bytes) = this.emit(&chunks) {
                return Poll::Ready(Some(Ok(bytes)));
            }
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
                    .ctx(HttpFmp4SessionError::Mux, |error| {
                        frame!(
                            "http.fmp4_flush",
                            pending_samples = this.engine.pending_samples()
                        )
                        .with_reason(error.diagnostic())
                    })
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
                        return Poll::Ready(Some(Err(err)));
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
                Poll::Ready(Ok(Some(frame)))
                    if this.check_late_video
                        && MuxProfile::Continuous.rejects_late_video(&frame) =>
                {
                    this.teardown("no_compatible_tracks");
                    return Poll::Ready(Some(Err(HttpFmp4SessionError::NoCompatibleTracks)));
                }
                Poll::Ready(Ok(Some(frame))) => match this.engine.push_frame_traced(&frame).ctx(
                    HttpFmp4SessionError::Mux,
                    |error| {
                        frame!(
                            "http.fmp4_mux",
                            dts_ns = frame.get_decode_timestamp_ns(),
                            payload_bytes = frame.payload_bytes_len()
                        )
                        .with_reason(error.diagnostic())
                    },
                ) {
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
                        this.teardown("mux_error");
                        return Poll::Ready(Some(Err(err)));
                    }
                },
                Poll::Ready(Err(err)) => {
                    this.teardown("subscription_failed");
                    return Poll::Ready(Some(Err(err.into())));
                }
                Poll::Ready(Ok(None)) => {
                    this.flush_due = None;
                    this.first_buffered_at = None;
                    let trailing = match this.engine.finish_eof_traced().ctx(
                        HttpFmp4SessionError::Mux,
                        |error| {
                            frame!(
                                "http.fmp4_eof",
                                pending_samples = this.engine.pending_samples()
                            )
                            .with_reason(error.diagnostic())
                        },
                    ) {
                        Ok(chunks) => this.emit(&chunks),
                        Err(err) => {
                            this.teardown("mux_error");
                            return Poll::Ready(Some(Err(err)));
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
            if let Some(reason) = self.lifetime.interrupted() {
                self.teardown(reason);
            } else {
                self.obs.on_channel_closed();
                self.teardown("client_disconnected");
            }
        }
    }
}
