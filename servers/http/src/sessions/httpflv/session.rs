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
use tokio_util::bytes::Bytes;

use server_utils::{
    auth::{AuthProtocol, AuthorizedRequest, PlayIntent},
    params::FlvMode,
};
use stream_center::{
    events::{SubscribeRequest, Subscription},
    gop::MediaFrame,
    stream_center::StreamCenterHandle,
    stream_source::PlayProtocol,
};
use stream_types::EndpointInfo;

use crate::sessions::lookahead::{
    DEFAULT_LOOKAHEAD_MAX_BYTES, DEFAULT_LOOKAHEAD_MAX_FRAMES, LookaheadError,
    resolve_codecs_lookahead,
};

use super::{
    engine::{FlvStreamMuxConfig, FlvStreamMuxEngine, supports_audio, supports_video},
    errors::{HttpFlvSessionError, HttpFlvSessionResult},
    obs::HttpFlvSessionObs,
};

#[derive(Debug, Clone)]
pub struct HttpFlvSessionConfig {
    pub chunk_size: u32,
    pub mode: FlvMode,
}

#[derive(Debug)]
pub struct HttpFlvSession {
    config: HttpFlvSessionConfig,
    center: StreamCenterHandle,
    request: AuthorizedRequest<PlayIntent>,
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
            request,
            obs: HttpFlvSessionObs::noop(),
        }
    }

    pub fn with_observability(mut self, obs: HttpFlvSessionObs) -> Self {
        self.obs = obs;
        self
    }

    pub async fn into_body_stream(mut self) -> HttpFlvSessionResult<HttpFlvBodyStream> {
        let (meta, intent, grant) = self.request.into_parts();
        let target_key = intent.stream.to_string();
        if meta.protocol != AuthProtocol::HttpFlv || grant.is_expired() {
            self.obs.close(&target_key, "forbidden");
            return Err(HttpFlvSessionError::Forbidden);
        }
        let options = intent.options;
        let mut request =
            SubscribeRequest::current(PlayProtocol::HTTPFLV, intent.stream, options.clone());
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
        let mode = self.config.mode;
        let mut audio = subscription.snapshot().audio.codec();
        let mut video = subscription.snapshot().video.codec();
        if has_video
            && video.is_none_or(|codec| supports_video(mode, codec))
            && let Err(error) = subscription.request_keyframe()
        {
            tracing::debug!(%error, "HTTP-FLV keyframe request was not delivered");
        }
        let mut pending = VecDeque::new();
        if self.config.mode == FlvMode::Standard {
            // Standard FLV cannot mux enhanced codecs. Resolve unknown codecs
            // before writing its immutable header, preserving every read frame.
            pending = match resolve_codecs_lookahead(
                &mut subscription,
                has_audio,
                has_video,
                &mut audio,
                &mut video,
                Duration::from_millis(150),
                DEFAULT_LOOKAHEAD_MAX_FRAMES,
                DEFAULT_LOOKAHEAD_MAX_BYTES,
                None,
                Some(&grant),
            )
            .await
            {
                Ok(frames) => frames,
                Err(LookaheadError::Forbidden) => {
                    self.obs.close(&stream_key, "grant_expired");
                    return Err(HttpFlvSessionError::Forbidden);
                }
                Err(LookaheadError::StreamCenter(e)) => {
                    self.obs.close(&stream_key, "lookahead_failed");
                    return Err(HttpFlvSessionError::from(e));
                }
                Err(LookaheadError::RequestTooLarge | LookaheadError::Cancelled) => {
                    self.obs.close(&stream_key, "lookahead_overflow");
                    return Err(stream_center::errors::StreamCenterError::Busy.into());
                }
            };
        }
        if grant.is_expired() {
            self.obs.close(&stream_key, "grant_expired");
            return Err(HttpFlvSessionError::Forbidden);
        }
        // Enhanced FLV can start on a quiet stream before the first headers.
        // Standard FLV must first establish a compatible output track.
        let allow_unknown = mode != FlvMode::Standard;
        has_audio &= audio.map_or(allow_unknown, |codec| supports_audio(mode, codec));
        has_video &= video.map_or(allow_unknown, |codec| supports_video(mode, codec));
        if options.negotiate(has_audio, has_video).is_err() {
            self.obs.close(&stream_key, "no_compatible_tracks");
            return Err(HttpFlvSessionError::NoCompatibleTracks);
        }
        let plan = FlvStreamMuxConfig {
            chunk_size: self.config.chunk_size as usize,
            has_video,
            has_audio,
            mode: self.config.mode,
        };
        let engine = match FlvStreamMuxEngine::new(plan) {
            Ok(eng) => eng,
            Err(err) => {
                self.obs.close(&stream_key, "mux_init_failed");
                return Err(err);
            }
        };
        self.obs.on_connected(
            &stream_key,
            subscription.id(),
            plan.has_video,
            plan.has_audio,
            plan.mode == FlvMode::EnhancedModex,
        );

        Ok(HttpFlvBodyStream {
            flush_due: None,
            engine,
            pending,
            subscription: Some(subscription),
            stream_key,
            obs: self.obs,
        })
    }
}

pub struct HttpFlvBodyStream {
    flush_due: Option<Pin<Box<tokio::time::Sleep>>>,
    engine: FlvStreamMuxEngine,
    subscription: Option<Subscription>,
    pending: VecDeque<MediaFrame>,
    stream_key: String,
    obs: HttpFlvSessionObs,
}

impl HttpFlvBodyStream {
    fn teardown(&mut self, reason: &'static str) {
        if self.subscription.take().is_some() {
            self.obs.close(&self.stream_key, reason);
        }
    }
}

impl Stream for HttpFlvBodyStream {
    type Item = HttpFlvSessionResult<Bytes>;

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
                    match this.engine.push_frame(frame, &this.obs, Instant::now()) {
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
                            tracing::error!(
                                stream = %this.stream_key,
                                "http-flv mux engine error: {}",
                                err
                            );
                            this.teardown("mux_error");
                            return Poll::Ready(Some(Err(err)));
                        }
                    }
                }
                Poll::Ready(Err(err)) => {
                    this.teardown("subscription_failed");
                    return Poll::Ready(Some(Err(err.into())));
                }
                Poll::Ready(Ok(None)) => {
                    let trailing = this.engine.flush_trailing(&this.obs, Instant::now());
                    this.teardown("stream_closed");
                    return match trailing {
                        Some(chunk) => Poll::Ready(Some(Ok(chunk))),
                        None => Poll::Ready(None),
                    };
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
            self.obs.on_channel_closed();
            self.teardown("client_disconnected");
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
                            Err(HttpFlvSessionError::NoCompatibleTracks)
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
}
