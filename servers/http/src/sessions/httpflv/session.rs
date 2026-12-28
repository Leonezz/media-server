//! Pull-driven HTTP-FLV session & body stream (`HttpFlvBodyStream`) wrapping [`FlvStreamMuxEngine`].
//!
//! Axum polls the subscription directly. Its HTTP body owns the registration and
//! releases it on EOF, mux failure or disconnect, even if never polled.

use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use futures::Stream;
use observability::ObservabilityHub;
use tokio_util::bytes::Bytes;
use uuid::Uuid;
use yams_diagnostics::{ContextError, frame, reason};

use server_utils::playback::{FLV_COMPANION_WAIT, LiveSubscription, Playback};
use server_utils::{
    auth::{AuthProtocol, AuthorizedRequest, Grant, PlayIntent},
    params::FlvMode,
};
use stream_center::{
    gop::MediaFrame, stream_center::StreamCenterHandle, stream_source::PlayProtocol,
};
use stream_types::EndpointInfo;

use crate::sessions::{
    BoundedControl, STREAM_CENTER_CONTROL_TIMEOUT,
    lookahead::{CodecLookahead, LookaheadError},
};

use super::{
    engine::{FlvAudioPlan, FlvStreamMuxConfig, FlvStreamMuxEngine, mux_options},
    errors::{HttpFlvSessionError, HttpFlvSessionResult},
    obs::HttpFlvSessionObs,
};

pub const DEFAULT_HTTPFLV_CHUNK_SIZE: std::num::NonZeroU32 =
    std::num::NonZeroU32::new(4096).unwrap();

#[derive(Debug, Clone)]
pub struct HttpFlvSessionConfig {
    pub chunk_size: u32,
    pub mode: FlvMode,
}

#[derive(Debug)]
pub struct HttpFlvSession {
    config: HttpFlvSessionConfig,
    center: StreamCenterHandle,
    playback: Playback,
    request: AuthorizedRequest<PlayIntent>,
    session_id: String,
    obs: HttpFlvSessionObs,
}

impl HttpFlvSession {
    pub fn new(
        config: HttpFlvSessionConfig,
        center: StreamCenterHandle,
        request: AuthorizedRequest<PlayIntent>,
    ) -> Self {
        Self {
            config,
            center,
            playback: Playback::default(),
            request,
            session_id: Uuid::now_v7().to_string(),
            obs: HttpFlvSessionObs::default(),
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
        self.obs = HttpFlvSessionObs::register(
            hub,
            &self.session_id,
            shutdown,
            &self.request.payload().stream,
            self.config.chunk_size,
        );
        self
    }

    pub async fn into_body_stream(mut self) -> HttpFlvSessionResult<HttpFlvBodyStream> {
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
        if meta.protocol != AuthProtocol::HttpFlv {
            self.obs.close("forbidden");
            return Err(HttpFlvSessionError::Forbidden);
        }
        let options = intent.options.clone();
        let subscribe = self.playback.subscribe(
            &self.center,
            PlayProtocol::HTTPFLV,
            intent,
            EndpointInfo::new(Some(self.session_id), meta.peer_addr),
            attributes,
        );
        let mut subscription = match expiry.run_control(subscribe).await {
            BoundedControl::GrantExpired => {
                self.obs.close("grant_expired");
                return Err(HttpFlvSessionError::Forbidden);
            }
            BoundedControl::Timeout(elapsed) => {
                self.obs.close("subscribe_timeout");
                return Err(ContextError::with_frame(
                    elapsed,
                    frame!(
                        "http.flv.subscribe",
                        timeout_s = STREAM_CENTER_CONTROL_TIMEOUT.as_secs()
                    )
                    .with_reason(reason!("http.flv.subscribe_timeout")),
                )
                .into_variant(HttpFlvSessionError::ControlTimeout));
            }
            BoundedControl::Ready(Ok(sub)) => sub,
            BoundedControl::Ready(Err(err)) => {
                self.obs.close("subscribe_failed");
                return Err(err.into());
            }
        };
        let mode = self.config.mode;
        let mux = mux_options(mode);
        let mut probe = CodecLookahead::new(&subscription, &options);
        if probe.want_video
            && probe.video.is_none_or(|codec| mux.supports_video(codec))
            && let Err(error) = subscription.request_keyframe()
        {
            yams_diagnostics::log_failure!(
                DEBUG,
                "http.flv.keyframe",
                &error,
                error.reason(),
                "HTTP-FLV keyframe request was not delivered",
                subscription_id = tracing::field::display(subscription.id())
            );
        }
        // An unknown companion is not evidence that we can fall back to
        // audio. Give it the same bounded discovery window as standard FLV.
        let awaiting_fallback = probe.want_video
            && probe.video.is_some_and(|codec| !mux.supports_video(codec))
            && probe.want_audio
            && probe.audio.is_none()
            && options.preferred_layer().is_none();
        if mode == FlvMode::Standard || awaiting_fallback {
            let deadline = tokio::time::Instant::now() + FLV_COMPANION_WAIT;
            match probe
                .complete(&mut subscription, Some(deadline), &mut expiry)
                .await
            {
                Ok(()) => {}
                Err(LookaheadError::Interrupted) => {
                    self.obs.close("grant_expired");
                    return Err(HttpFlvSessionError::Forbidden);
                }
                Err(LookaheadError::StreamCenter(e)) => {
                    self.obs.close("lookahead_failed");
                    return Err(HttpFlvSessionError::from(e));
                }
                Err(LookaheadError::Overflow(limit)) => {
                    self.obs.close("lookahead_overflow");
                    return Err(HttpFlvSessionError::from(limit));
                }
            }
        }
        if expiry.is_expired() {
            self.obs.close("grant_expired");
            return Err(HttpFlvSessionError::Forbidden);
        }
        // Enhanced FLV can start on a quiet stream before the first headers.
        let allow_unknown = mode != FlvMode::Standard;
        let has_video = probe.want_video
            && probe
                .video
                .map_or(allow_unknown, |codec| mux.supports_video(codec));
        let audio = FlvAudioPlan::select(
            mode,
            probe.want_audio && (probe.audio.is_some() || !probe.want_video || has_video),
            probe.audio,
        )
        .inspect_err(|_| self.obs.close("unsupported_audio_codec"))?;
        let has_audio = audio.announced();
        let pending = probe.pending;
        let Ok(selected) = options.negotiate(has_audio, has_video) else {
            self.obs.close("no_compatible_tracks");
            return Err(HttpFlvSessionError::NoCompatibleTracks);
        };
        let plan = FlvStreamMuxConfig {
            chunk_size: self.config.chunk_size as usize,
            playback: selected.options(),
            known_audio: probe.audio.is_some(),
            mode: self.config.mode,
        };
        let confirmed_pair =
            has_video && has_audio && probe.audio.is_some() && probe.video.is_some();
        let engine = match FlvStreamMuxEngine::for_selection(plan, audio, confirmed_pair) {
            Ok(eng) => eng,
            Err(err) => {
                self.obs.close("mux_init_failed");
                return Err(err);
            }
        };
        // An unresolved, requested audio track must still reach the engine
        // so a late declaration cannot silently disappear from standard FLV.
        subscription.restrict_tracks(audio != FlvAudioPlan::Excluded, has_video);
        self.obs.on_connected(
            subscription.publication(),
            subscription.id(),
            has_video,
            has_audio,
            mode == FlvMode::EnhancedModex,
        );

        Ok(HttpFlvBodyStream {
            expiry,
            lifetime: crate::sessions::PlaybackLifetime {
                expires_at,
                shutdown: None,
            },
            flush_due: None,
            fallback_due: None,
            startup_due: None,
            engine,
            pending,
            subscription: Some(subscription),
            obs: self.obs,
        })
    }
}

pub struct HttpFlvBodyStream {
    pub(crate) lifetime: crate::sessions::PlaybackLifetime,
    expiry: crate::sessions::GrantDeadline,
    flush_due: Option<Pin<Box<tokio::time::Sleep>>>,
    fallback_due: Option<Pin<Box<tokio::time::Sleep>>>,
    startup_due: Option<Pin<Box<tokio::time::Sleep>>>,
    engine: FlvStreamMuxEngine,
    subscription: Option<LiveSubscription>,
    pending: VecDeque<MediaFrame>,
    obs: HttpFlvSessionObs,
}

impl HttpFlvBodyStream {
    fn teardown(&mut self, reason: &'static str) {
        if self.subscription.take().is_some() {
            self.obs.close(reason);
        }
    }
}

impl Stream for HttpFlvBodyStream {
    type Item = HttpFlvSessionResult<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        if Pin::new(&mut this.expiry).poll(cx).is_ready() {
            this.teardown("grant_expired");
            return Poll::Ready(None);
        }
        let Some(subscription) = &mut this.subscription else {
            return Poll::Ready(None);
        };

        for _ in 0..32 {
            let fallback = this.engine.audio_deadline();
            if let Some(until) = fallback {
                let timer = this
                    .fallback_due
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(until.into())));
                if timer.as_mut().poll(cx).is_ready() {
                    this.teardown("no_compatible_tracks");
                    return Poll::Ready(Some(Err(HttpFlvSessionError::NoCompatibleTracks)));
                }
            } else if let Some(timer) = &mut this.startup_due
                && timer.as_mut().poll(cx).is_ready()
            {
                this.startup_due = None;
                match this.engine.flush_media(&mut this.obs, Instant::now()) {
                    Ok(Some(bytes)) => {
                        this.flush_due = None;
                        return Poll::Ready(Some(Ok(bytes)));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        this.teardown("mux_error");
                        return Poll::Ready(Some(Err(err)));
                    }
                }
            }
            if fallback.is_none()
                && let Some(timer) = &mut this.flush_due
                && timer.as_mut().poll(cx).is_ready()
            {
                this.flush_due = None;
                if let Some(bytes) = this.engine.flush_trailing(&this.obs, Instant::now()) {
                    return Poll::Ready(Some(Ok(bytes)));
                }
            }
            let next = match this.pending.pop_front() {
                Some(frame) => Poll::Ready(Ok(Some(frame))),
                None => subscription.poll_recv(cx),
            };
            match next {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(Some(frame))) => {
                    let now = tokio::time::Instant::now().into_std();
                    let chunk = this.engine.push_frame(frame, &mut this.obs, now);
                    if this.engine.audio_deadline().is_none() {
                        this.fallback_due = None;
                    }
                    // The 50 ms chunk timer can deliver sequence headers before
                    // the other track arrives. It never commits a media origin.
                    if this.engine.has_pending_media() {
                        this.startup_due.get_or_insert_with(|| {
                            Box::pin(tokio::time::sleep(flv_adapter::FlvOutput::COMPANION_WAIT))
                        });
                    } else {
                        this.startup_due = None;
                    }
                    match chunk {
                        Ok(Some(chunk)) => {
                            this.flush_due = None;
                            return Poll::Ready(Some(Ok(chunk)));
                        }
                        Ok(None) => {
                            if this.flush_due.is_none() && this.engine.pending_len() > 0 {
                                this.flush_due =
                                    Some(Box::pin(tokio::time::sleep(Duration::from_millis(50))));
                            }
                            continue;
                        }
                        Err(err) => {
                            this.teardown(match &err {
                                HttpFlvSessionError::UnsupportedStandardAudio(_) => {
                                    "unsupported_audio_codec"
                                }
                                HttpFlvSessionError::LateAudioTrack(_) => "late_audio_track",
                                _ => "mux_error",
                            });
                            return Poll::Ready(Some(Err(err)));
                        }
                    }
                }
                Poll::Ready(Err(err)) => {
                    this.teardown("subscription_failed");
                    return Poll::Ready(Some(Err(err.into())));
                }
                Poll::Ready(Ok(None)) => {
                    let trailing = this.engine.finish(&mut this.obs, Instant::now());
                    this.teardown(if trailing.is_err() {
                        "mux_error"
                    } else {
                        "stream_closed"
                    });
                    return Poll::Ready(trailing.transpose());
                }
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl Drop for HttpFlvBodyStream {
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

#[cfg(test)]
mod tests {
    use super::*;
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::{
        audio::{AudioConfig, OpusConfig},
        video::{VideoCodecCommon, VideoConfig, Vp8VideoConfig},
    };
    use flv_formats::{
        header::FLVHeader,
        tag::{FLVTag, flv_tag_header::FLVTagType},
    };
    use futures::{FutureExt, StreamExt};
    use server_utils::{
        auth::{AuthCredential, RequestMeta, authorize},
        params::parse_flv,
    };
    use stream_center::control::StreamControl;
    use stream_center::{
        events::PublishRequest, metadata::StreamMetadata, stream_center::StreamCenter,
        stream_source::PublishProtocol,
    };
    use stream_types::StreamIdentifier;
    use wire_codec::{WireDecode, WireFrame};

    fn session(
        handle: &StreamCenterHandle,
        id: &StreamIdentifier,
        option: Option<&str>,
    ) -> HttpFlvSession {
        let (options, mode) = parse_flv(option).unwrap();
        let request = authorize(
            &server_utils::auth::AdmissionService::local_development(),
            RequestMeta::new(
                AuthProtocol::HttpFlv,
                Some("127.0.0.1:1234".parse().unwrap()),
                None,
            ),
            PlayIntent {
                stream: id.clone(),
                options,
            },
            &AuthCredential::None,
        )
        .now_or_never()
        .unwrap()
        .unwrap();
        HttpFlvSession::new(
            HttpFlvSessionConfig {
                chunk_size: 4096,
                mode,
            },
            handle.clone(),
            request,
        )
    }

    #[tokio::test]
    async fn whep_admission_does_not_grant_flv_access() {
        let center = StreamCenter::new();
        let request = authorize(
            &server_utils::auth::AdmissionService::local_development(),
            RequestMeta::new(
                AuthProtocol::Whep,
                Some("127.0.0.1:1234".parse().unwrap()),
                None,
            ),
            PlayIntent {
                stream: StreamIdentifier::new("live".into(), "cam".into()).unwrap(),
                options: Default::default(),
            },
            &AuthCredential::None,
        )
        .await
        .unwrap();
        let session = HttpFlvSession::new(
            HttpFlvSessionConfig {
                chunk_size: 4096,
                mode: FlvMode::Enhanced,
            },
            center.handle(),
            request,
        );
        assert!(matches!(
            session.into_body_stream().await,
            Err(HttpFlvSessionError::Forbidden)
        ));
    }

    #[tokio::test]
    async fn dropping_an_unpolled_http_body_unregisters_only_its_own_subscription() {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        let id = StreamIdentifier::new("live".into(), "quiet".into()).unwrap();
        let open = || handle.publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()));
        let body = || session(&handle, &id, None).into_body_stream();

        let original = open().await.unwrap();
        let old_body = axum::body::Body::from_stream(body().await.unwrap());
        assert_eq!(handle.describe(&id).await.unwrap().subscribers.len(), 1);
        original.close().await.unwrap();
        let replacement = open().await.unwrap();
        let current_body = axum::body::Body::from_stream(body().await.unwrap());
        drop(old_body);
        let description = handle.describe(&id).await.unwrap();
        assert_eq!(description.snapshot.publication_id, replacement.id());
        assert_eq!(description.subscribers.len(), 1);
        drop(current_body);
        assert!(handle.describe(&id).await.unwrap().subscribers.is_empty());
        replacement.close().await.unwrap();
        task.abort();
    }

    #[tokio::test]
    async fn cancelling_standard_codec_lookahead_releases_the_quiet_subscription() {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        let id = StreamIdentifier::new("live".into(), "standard".into()).unwrap();
        let mut publisher = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
            .await
            .unwrap();

        // The stream is silent. Cancel immediately after the subscription asks for a keyframe.
        tokio::select! {
            biased;
            Some(StreamControl::RequestKeyFrame) = publisher.recv_control() => {}
            _ = session(&handle, &id, Some("flv=standard")).into_body_stream() => {
                panic!("standard body should still be waiting for codecs");
            }
        }
        assert!(handle.describe(&id).await.unwrap().subscribers.is_empty());
        publisher.close().await.unwrap();
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn standard_flv_never_silently_discards_audio_arriving_after_a_video_only_header() {
        use crate::errors::HttpServerError;
        use codec_common::audio::AudioCodecCommon;

        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        let id = StreamIdentifier::new("live".into(), "late".into()).unwrap();
        for (config, expected) in [
            (
                AudioConfig::Opus(OpusConfig::default()),
                "http.flv.standard_audio_unsupported",
            ),
            (
                AudioConfig::from(AudioSpecificConfig::parse(&[0x12, 0x08]).unwrap()),
                "http.flv.late_audio_track",
            ),
        ] {
            let mut request = PublishRequest::new(PublishProtocol::RTMP, id.clone());
            request.track_ids.announced_video_codec = Some(VideoCodecCommon::AVC);
            let publisher = handle.publish(request).await.unwrap();
            let mut auto = session(&handle, &id, Some("flv=standard&tracks=auto"))
                .into_body_stream()
                .await
                .unwrap();
            let mut video = session(&handle, &id, Some("flv=standard&tracks=video"))
                .into_body_stream()
                .await
                .unwrap();
            // Trigger the coalescing timer while coded samples are still quiet.
            publisher
                .send(MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(StreamMetadata {
                        video_codec: Some(VideoCodecCommon::AVC),
                        ..Default::default()
                    }),
                })
                .await
                .unwrap();
            for body in [&mut auto, &mut video] {
                let first = tokio::time::timeout(Duration::from_secs(1), body.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                let header = FLVHeader::decode_exact(&first[..FLVHeader::LEN]).unwrap();
                assert!(header.has_video() && !header.has_audio());
            }
            let codec = AudioCodecCommon::from(&config);
            publisher
                .send(MediaFrame::audio_config(0, config).unwrap())
                .await
                .unwrap();
            let error = tokio::time::timeout(Duration::from_secs(1), auto.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert!(
                matches!(error, HttpFlvSessionError::UnsupportedStandardAudio(id)
                | HttpFlvSessionError::LateAudioTrack(id) if id == codec)
            );
            assert_eq!(HttpServerError::from(error).reason().code(), expected);
            assert!(auto.next().await.is_none());
            assert_eq!(handle.describe(&id).await.unwrap().subscribers.len(), 1);
            publisher.close().await.unwrap();
            while let Some(chunk) = video.next().await {
                let mut tags = chunk.unwrap();
                while !tags.is_empty() {
                    let len = FLVTag::peek_frame_len(&tags).unwrap().unwrap();
                    let tag = FLVTag::decode_exact(tags.split_to(len)).unwrap();
                    assert_ne!(tag.tag_header.tag_type, FLVTagType::Audio);
                    assert_eq!(tags.split_to(4).as_ref(), &(len as u32).to_be_bytes());
                }
            }
        }
        task.abort();
    }

    #[tokio::test]
    async fn quiet_audio_configuration_flushes_without_another_frame() {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await });
        let id = StreamIdentifier::new("live".into(), "sparse".into()).unwrap();
        let publisher = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
            .await
            .unwrap();
        let mut body = session(&handle, &id, Some("tracks=audio"))
            .into_body_stream()
            .await
            .unwrap();
        let config = AudioConfig::Opus(OpusConfig::default());
        publisher
            .send(MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: config.audio_format().unwrap(),
                config: Box::new(config),
            })
            .await
            .unwrap();
        let chunk = tokio::time::timeout(Duration::from_secs(1), body.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(&chunk[..3], b"FLV");
        assert!(chunk.len() > 13);
        publisher.close().await.unwrap();
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn incompatible_video_needs_real_audio_before_committing_an_audio_only_header() {
        use codec_common::FrameType;
        use codec_common::audio::{AudioCodecCommon, AudioFrameInfo};

        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        for codec in [VideoCodecCommon::VVC, VideoCodecCommon::AV2] {
            let id = StreamIdentifier::new("live".into(), "mixed".into()).unwrap();
            let mut request = PublishRequest::new(PublishProtocol::RTSP, id.clone());
            request.track_ids.announced_video_codec = Some(codec);
            let publisher = handle.publish(request).await.unwrap();
            let source = handle.describe(&id).await.unwrap();
            assert!(source.has_audio);
            assert_eq!(source.snapshot.audio, stream_types::TrackState::Unknown);
            for query in [None, Some("flv=enhanced-modex"), Some("tracks=video")] {
                let Err(error) = session(&handle, &id, query).into_body_stream().await else {
                    panic!("accepted {codec:?} without a fallback");
                };
                assert_eq!(
                    crate::errors::HttpServerError::from(error).status(),
                    axum::http::StatusCode::NOT_ACCEPTABLE,
                );
                assert_eq!(handle.describe(&id).await.unwrap().subscriber_count, 0);
            }

            // A request which did not select video can start while audio
            // is unknown. Auto can discover the companion during lookahead.
            let audio_only = session(&handle, &id, Some("tracks=audio"))
                .into_body_stream()
                .await
                .unwrap();
            let config = AudioConfig::from(AudioSpecificConfig::parse(&[0x12, 0x08]).unwrap());
            let format = config.audio_format().unwrap();
            let (early, ()) = tokio::join!(session(&handle, &id, None).into_body_stream(), async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                assert_eq!(handle.describe(&id).await.unwrap().subscriber_count, 2);
                publisher
                    .send(MediaFrame::audio_config(0, config).unwrap())
                    .await
                    .unwrap();
            },);
            let known = session(&handle, &id, None)
                .into_body_stream()
                .await
                .unwrap();
            assert!(matches!(
                session(&handle, &id, Some("tracks=video"))
                    .into_body_stream()
                    .await,
                Err(HttpFlvSessionError::NoCompatibleTracks)
            ));
            publisher
                .send(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::AAC,
                        FrameType::CodedFrames,
                        format.sample_rate,
                        format.sample_format,
                        format.channels,
                        0,
                    ),
                    payload: Bytes::from_static(b"\x21\x10"),
                })
                .await
                .unwrap();
            publisher.close().await.unwrap();
            for mut body in [audio_only, early.unwrap(), known] {
                let mut bytes = tokio_util::bytes::BytesMut::new();
                while let Some(chunk) = body.next().await {
                    bytes.extend_from_slice(&chunk.unwrap());
                }
                let header = FLVHeader::decode_exact(&bytes[..FLVHeader::LEN]).unwrap();
                assert!(header.has_audio() && !header.has_video());
                let mut tags = bytes.freeze().slice(FLVHeader::LEN + 4..);
                let mut demux = flv_adapter::FlvDemuxState::default();
                let mut frames = Vec::new();
                while !tags.is_empty() {
                    let (tag, rest) = FLVTag::decode_prefix(tags).unwrap();
                    assert_eq!(tag.tag_header.tag_type, FLVTagType::Audio);
                    frames.extend(flv_adapter::flv_tag_to_media_frames(tag, &mut demux).unwrap());
                    tags = rest.slice(4..);
                }
                assert!(matches!(frames.as_slice(),
                    [MediaFrame::AudioConfig { .. }, MediaFrame::Audio { payload, .. }]
                    if payload.as_ref() == b"\x21\x10"));
            }
        }
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn confirmed_pair_can_deliver_audio_after_a_video_sample_and_before_its_origin() {
        use codec_common::audio::AudioCodecCommon;
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        let id = StreamIdentifier::new("live".into(), "out-of-order".into()).unwrap();
        let mut request = PublishRequest::new(PublishProtocol::RTMP, id.clone());
        request.track_ids.announced_video_codec = Some(VideoCodecCommon::AVC);
        request.track_ids.announced_audio_codec = Some(AudioCodecCommon::AAC);
        let publisher = handle.publish(request).await.unwrap();
        for query in ["flv=standard", "flv=enhanced"] {
            let mut body = session(&handle, &id, Some(query))
                .into_body_stream()
                .await
                .unwrap();
            let mut input = flv_adapter::FlvDemuxState::default();
            for (kind, time, bytes) in [
                (
                    FLVTagType::Video,
                    0,
                    b"\x17\0\0\0\0\x01\x42\0\x1e\xff\xe0\0".as_slice(),
                ),
                (FLVTagType::Video, 9233, b"\x17\x01\0\0\0\0\0\0\x02\x65\x88"),
                (FLVTagType::Audio, 0, b"\xaf\0\x11\x90"),
                (FLVTagType::Audio, 9194, b"\xaf\x01\x01"),
            ] {
                body.pending.extend(
                    input
                        .demux_body(kind, time, Bytes::from_static(bytes))
                        .unwrap(),
                );
            }
            let bytes = body.next().now_or_never().unwrap().unwrap().unwrap();
            let mut tags = bytes.slice(FLVHeader::LEN + 4..);
            let mut times = Vec::new();
            while !tags.is_empty() {
                let (tag, rest) = FLVTag::decode_prefix(tags).unwrap();
                times.push((tag.tag_header.tag_type, tag.tag_header.timestamp));
                tags = rest.slice(4..);
            }
            use FLVTagType::{Audio, Video};
            assert_eq!(times, [(Video, 0), (Video, 39), (Audio, 0), (Audio, 0)]);
            assert!(body.startup_due.is_none());
        }
        publisher.close().await.unwrap();
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn late_incompatible_video_ends_a_required_track_instead_of_flushing_only_a_header() {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoFrameInfo, VideoFrameUnit, reader::parse_to_nal_units},
        };
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        let vtm = include_bytes!("../../../../../analyzer/inputs/tests/vtm.vvc");
        let ivf = include_bytes!("../../../../../analyzer/inputs/tests/svt-av2.ivf");
        for (codec, bytes) in [
            (VideoCodecCommon::VVC, &vtm[..364]),
            (VideoCodecCommon::AV2, &ivf[44..286]),
        ] {
            let id = StreamIdentifier::new("live".into(), "late".into()).unwrap();
            let publisher = handle
                .publish(PublishRequest::new(PublishProtocol::RTSP, id.clone()))
                .await
                .unwrap();
            let mut body = session(&handle, &id, Some("tracks=video"))
                .into_body_stream()
                .await
                .unwrap();
            let auto = || session(&handle, &id, None).into_body_stream();
            let mut at_eof = auto().await.unwrap();
            let payload = parse_to_nal_units(bytes, codec, None).unwrap();
            let config = match &payload {
                VideoFrameUnit::Vvc { unit } => VideoConfig::from(unit.config().clone()),
                VideoFrameUnit::Av2 { unit } => VideoConfig::from(unit.config().unwrap().clone()),
                _ => unreachable!(),
            };
            publisher
                .send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        codec,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(0),
                    ),
                    payload,
                })
                .await
                .unwrap();
            publisher.close().await.unwrap();
            for body in [&mut body, &mut at_eof] {
                assert!(matches!(
                    body.next().await,
                    Some(Err(HttpFlvSessionError::NoCompatibleTracks))
                ));
                assert!(body.next().await.is_none());
            }

            // Start quiet again. A late decoder without any companion must
            // time out even if the publisher stays open and sends no samples.
            let publisher = handle
                .publish(PublishRequest::new(PublishProtocol::RTSP, id.clone()))
                .await
                .unwrap();
            let mut silent = auto().await.unwrap();
            let mut late = auto().await.unwrap();
            let queued = auto().await.unwrap();
            let video = MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(config),
                layer_id: None,
            };
            publisher.send(video.clone()).await.unwrap();
            let start = tokio::time::Instant::now();
            let (result, ()) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(1), silent.next()),
                async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    publisher.send(video).await.unwrap();
                }
            );
            assert!(matches!(
                result,
                Ok(Some(Err(HttpFlvSessionError::NoCompatibleTracks)))
            ));
            assert!((FLV_COMPANION_WAIT..Duration::from_millis(200)).contains(&start.elapsed()));
            assert!(silent.next().await.is_none());

            // One client has entered the fallback wait. Another will drain
            // only after EOF. Neither should lose the queued AAC header.
            assert!(
                tokio::time::timeout(Duration::from_millis(20), late.next())
                    .await
                    .is_err()
            );
            assert!(late.engine.audio_deadline().is_some());
            let audio = AudioConfig::from(AudioSpecificConfig::parse(&[0x12, 0x08]).unwrap());
            publisher
                .send(MediaFrame::audio_config(0, audio).unwrap())
                .await
                .unwrap();
            publisher.close().await.unwrap();
            for mut body in [late, queued] {
                let bytes = body.next().await.unwrap().unwrap();
                let (tag, _) = FLVTag::decode_prefix(&bytes[FLVHeader::LEN + 4..]).unwrap();
                assert_eq!(tag.tag_header.tag_type, FLVTagType::Audio);
                assert!(body.next().await.is_none());
            }
        }
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn companion_deadline_is_independent_of_chunk_flush_and_more_video() {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        let id = StreamIdentifier::new("live".into(), "quiet-audio".into()).unwrap();
        let publisher = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
            .await
            .unwrap();
        let mut body = session(&handle, &id, None)
            .into_body_stream()
            .await
            .unwrap();
        // Use the real replay queue so that the source's own interleaver
        // cannot change the order or advance the paused clock.
        let mut input = flv_adapter::FlvDemuxState::default();
        for (kind, time, bytes) in [
            (
                FLVTagType::Video,
                0,
                b"\x17\0\0\0\0\x01\x42\0\x1e\xff\xe0\0".as_slice(),
            ),
            (FLVTagType::Audio, 0, b"\xaf\0\x11\x90"),
            (FLVTagType::Video, 9233, b"\x17\x01\0\0\0\0\0\0\x02\x65\x88"),
        ] {
            body.pending.extend(
                input
                    .demux_body(kind, time, Bytes::from_static(bytes))
                    .unwrap(),
            );
        }
        let start = tokio::time::Instant::now();
        assert!(body.next().now_or_never().is_none());
        let due = start + flv_adapter::FlvOutput::COMPANION_WAIT;
        assert_eq!(body.startup_due.as_ref().unwrap().deadline(), due);
        tokio::time::advance(Duration::from_millis(51)).await;
        let headers = body.next().now_or_never().unwrap().unwrap().unwrap();
        let (video, rest) = FLVTag::decode_prefix(headers.slice(FLVHeader::LEN + 4..)).unwrap();
        assert_eq!(video.tag_header.tag_type, FLVTagType::Video);
        let (audio, rest) = FLVTag::decode_prefix(rest.slice(4..)).unwrap();
        assert_eq!(audio.tag_header.tag_type, FLVTagType::Audio);
        assert_eq!(rest.len(), 4);
        body.pending.extend(
            input
                .demux_body(
                    FLVTagType::Video,
                    9266,
                    Bytes::from_static(b"\x27\x01\0\0\0\0\0\0\x02\x41\x80"),
                )
                .unwrap(),
        );
        assert!(body.next().now_or_never().is_none());
        assert_eq!(body.startup_due.as_ref().unwrap().deadline(), due);
        tokio::time::sleep_until(due).await;
        let media = body.next().now_or_never().unwrap().unwrap().unwrap();
        let (first, rest) = FLVTag::decode_prefix(media).unwrap();
        let (second, rest) = FLVTag::decode_prefix(rest.slice(4..)).unwrap();
        assert_eq!(
            (first.tag_header.timestamp, second.tag_header.timestamp),
            (0, 33)
        );
        assert_eq!(rest.len(), 4);
        assert!(body.startup_due.is_none());
        assert!(body.next().now_or_never().is_none());
        publisher.close().await.unwrap();
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn replayed_metadata_does_not_date_the_cached_gop_but_live_updates_keep_their_time() {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        let id = StreamIdentifier::new("live".into(), "metadata".into()).unwrap();
        let publisher = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
            .await
            .unwrap();
        let subscribe = || session(&handle, &id, Some("tracks=video")).into_body_stream();
        let mut early = subscribe().await.unwrap();
        let mut source = flv_adapter::FlvDemuxState::default();
        for (time, data) in [
            (0, b"\x17\0\0\0\0\x01\x42\0\x1e\xff\xe0\0".as_slice()),
            (1000, b"\x17\x01\0\0\0\0\0\0\x02\x65\x88"),
        ] {
            let mut frames = source
                .demux_body(FLVTagType::Video, time, Bytes::from_static(data))
                .unwrap();
            publisher.send(frames.pop().unwrap()).await.unwrap();
        }
        // Live script delivery can overtake the keyframe, which is still
        // waiting for a possible audio track in the source's interleave queue.
        let update = |ms: u64| MediaFrame::Metadata {
            timestamp_nano: ms * 1_000_000,
            metadata: Box::new(StreamMetadata {
                video_codec: Some(VideoCodecCommon::AVC),
                ..Default::default()
            }),
        };
        publisher.send(update(1200)).await.unwrap();
        let next_tags = |mut data: Bytes| {
            let mut tags = Vec::new();
            while !data.is_empty() {
                let (tag, rest) = FLVTag::decode_prefix(data).unwrap();
                tags.push((tag.tag_header.tag_type, tag.tag_header.timestamp));
                data = rest.slice(4..);
            }
            tags
        };
        async fn next(body: &mut HttpFlvBodyStream) -> Bytes {
            tokio::time::timeout(Duration::from_secs(1), body.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        }
        use FLVTagType::{Script, Video};
        let header_len = FLVHeader::LEN + 4;
        // The HTTP coalescing timer can flush the configuration separately.
        let mut live = next_tags(next(&mut early).await.slice(header_len..));
        while live.len() < 3 {
            live.extend(next_tags(next(&mut early).await));
        }
        assert_eq!(live, [(Video, 0), (Video, 0), (Script, 200)]);
        publisher.send(update(1300)).await.unwrap();
        // The live subscriber also acts as a barrier for the metadata update.
        assert_eq!(next_tags(next(&mut early).await), [(Script, 300)]);
        let mut late = subscribe().await.unwrap();
        let replay = next(&mut late).await;
        assert_eq!(
            next_tags(replay.slice(header_len..)),
            [(Script, 0), (Video, 0), (Video, 0)]
        );
        publisher.close().await.unwrap();
        task.abort();
    }

    #[tokio::test]
    async fn announced_flv_tracks_match_config_tags_for_early_and_late_joins() {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        for aac in [true, false] {
            for option in [
                None,
                Some("flv=standard"),
                Some("tracks=video"),
                Some("tracks=audio"),
                Some("flv=enhanced-modex"),
            ] {
                let standard = option == Some("flv=standard");
                let video_only = option == Some("tracks=video");
                let audio_only = option == Some("tracks=audio");
                let id = StreamIdentifier::new("live".into(), "test".into()).unwrap();
                let publisher = handle
                    .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
                    .await
                    .unwrap();
                let make_session = || session(&handle, &id, option);
                let early = tokio::spawn(make_session().into_body_stream());
                tokio::time::timeout(Duration::from_secs(1), async {
                    while handle.describe(&id).await.unwrap().subscribers.is_empty() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                let config = if aac {
                    AudioConfig::from(AudioSpecificConfig::parse(&[0x12, 0x08]).unwrap())
                } else {
                    AudioConfig::Opus(OpusConfig::default())
                };
                let format = config.audio_format().unwrap();
                publisher
                    .send(MediaFrame::Metadata {
                        timestamp_nano: 0,
                        metadata: Box::new(StreamMetadata {
                            width: Some(320),
                            height: Some(240),
                            video_codec: Some(VideoCodecCommon::VP8),
                            audio_codec: Some((&config).into()),
                            audio_sample_rate: Some(format.sample_rate.as_hz()),
                            audio_channels: Some(format.channels.count()),
                            ..Default::default()
                        }),
                    })
                    .await
                    .unwrap();
                publisher
                    .send(MediaFrame::VideoConfig {
                        timestamp_nano: 0,
                        layer_id: None,
                        config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
                            width: Some(320),
                            height: Some(240),
                            ..Default::default()
                        })),
                    })
                    .await
                    .unwrap();
                publisher
                    .send(MediaFrame::AudioConfig {
                        timestamp_nano: 0,
                        audio_format: format,
                        config: Box::new(config),
                    })
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(1), async {
                    while handle.describe(&id).await.unwrap().audio_config.is_none() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                let early = early.await.unwrap();
                let late = make_session().into_body_stream().await;
                publisher.close().await.unwrap();
                if standard && !aac {
                    for result in [early, late] {
                        assert!(matches!(
                            result,
                            Err(HttpFlvSessionError::UnsupportedStandardAudio(
                                codec_common::audio::AudioCodecCommon::OPUS
                            ))
                        ));
                    }
                    continue;
                }
                for mut body in [early.unwrap(), late.unwrap()] {
                    let data = body.next().await.unwrap().unwrap();
                    let header = FLVHeader::decode_exact(&data[..FLVHeader::LEN]).unwrap();
                    let expected_audio = !video_only && (!standard || aac);
                    let expected_video = !audio_only && !standard;
                    assert_eq!(header.has_audio(), expected_audio);
                    assert_eq!(header.has_video(), expected_video);
                    let mut tags = data.slice(FLVHeader::LEN + 4..);
                    let mut audio_count = 0;
                    let mut video_count = 0;
                    let mut meta = None;
                    while !tags.is_empty() {
                        let len = FLVTag::peek_frame_len(&tags).unwrap().unwrap();
                        let tag = FLVTag::decode_exact(tags.split_to(len)).unwrap();
                        assert_eq!(tags.split_to(4).as_ref(), &(len as u32).to_be_bytes());
                        match tag.tag_header.tag_type {
                            FLVTagType::Audio => audio_count += 1,
                            FLVTagType::Video => video_count += 1,
                            FLVTagType::Script => {
                                let mut frames = flv_adapter::flv_tag_to_media_frames(
                                    tag,
                                    &mut Default::default(),
                                )
                                .unwrap();
                                let Some(MediaFrame::Metadata { metadata, .. }) = frames.pop()
                                else {
                                    panic!("expected metadata")
                                };
                                meta = Some(metadata);
                            }
                        }
                    }
                    assert_eq!(audio_count, usize::from(expected_audio));
                    assert_eq!(video_count, usize::from(expected_video));
                    let meta = meta.unwrap();
                    assert_eq!(meta.width, expected_video.then_some(320));
                    assert_eq!(
                        meta.audio_sample_rate,
                        expected_audio.then_some(format.sample_rate.as_hz())
                    );
                    assert_eq!(
                        meta.audio_channels,
                        expected_audio.then_some(format.channels.count())
                    );
                }
            }
        }
        task.abort();
    }

    #[derive(Debug)]
    struct ExpiringGrant(Duration);
    impl server_utils::auth::Authenticator for ExpiringGrant {
        fn authenticate<'a>(
            &'a self,
            _: &'a server_utils::auth::AuthRequest<'_>,
        ) -> server_utils::auth::AuthFuture<'a> {
            let ttl = self.0;
            Box::pin(async move {
                Ok(server_utils::auth::Identity {
                    subject: server_utils::auth::Subject::Authenticated {
                        issuer: "test".into(),
                        id: "u".into(),
                    },
                    expires_at: Some(tokio::time::Instant::now() + ttl),
                })
            })
        }
    }
    impl server_utils::auth::AccessPolicy for ExpiringGrant {
        fn evaluate(
            &self,
            _: server_utils::auth::PolicyInput<'_>,
        ) -> Result<server_utils::auth::Decision, server_utils::auth::AuthError> {
            Ok(server_utils::auth::Decision::Allow(Default::default()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_center_times_out_with_503_and_respects_shorter_grant() {
        use axum::response::IntoResponse;
        use std::sync::Arc;
        use yams_diagnostics::find_source;

        let _center = StreamCenter::new();
        let id = StreamIdentifier::new("live".into(), "stalled".into()).unwrap();

        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);

        let err = session(&_center.handle(), &id, None)
            .into_body_stream()
            .await
            .err()
            .unwrap();
        assert!(matches!(err, HttpFlvSessionError::ControlTimeout(_)));
        assert!(find_source::<tokio::time::error::Elapsed>(&err).is_some());
        let http = crate::errors::HttpServerError::from(err);
        assert_eq!(http.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(http.reason().code(), "http.flv.subscribe_timeout");
        assert_eq!(
            http.into_response().status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        let output = logs.contents();
        assert_eq!(output.lines().count(), 1, "{output}");
        assert!(
            output.contains("WARN") && output.contains("http.flv.subscribe_timeout"),
            "{output}"
        );

        let short_auth = server_utils::auth::AdmissionService::new(
            Arc::new(ExpiringGrant(Duration::from_secs(1))),
            Arc::new(ExpiringGrant(Duration::from_secs(1))),
        );
        let auth = authorize(
            &short_auth,
            RequestMeta::new(AuthProtocol::HttpFlv, None, None),
            PlayIntent {
                stream: id,
                options: Default::default(),
            },
            &AuthCredential::None,
        )
        .await
        .unwrap();
        let err = HttpFlvSession::new(
            HttpFlvSessionConfig {
                chunk_size: 4096,
                mode: FlvMode::Enhanced,
            },
            _center.handle(),
            auth,
        )
        .into_body_stream()
        .await
        .err()
        .unwrap();
        assert!(matches!(err, HttpFlvSessionError::Forbidden));
    }
}
