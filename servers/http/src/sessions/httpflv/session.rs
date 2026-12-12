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

use codec_common::audio::AudioCodecCommon;
use futures::Stream;
use server_utils::stream_properities::StreamProperties;
use stream_center::{
    events::{EndpointInfo, SubscribeRequest, Subscription, TrackState},
    gop::MediaFrame,
    stream_center::StreamCenterHandle,
    stream_source::{PlayProtocol, StreamIdentifier},
};
use tokio_util::bytes::Bytes;

use crate::routes::params::{AUDIO_ONLY_KEY, LEGACY_KEY, MOD_EX_KEY, VIDEO_ONLY_KEY};

use super::{
    engine::{FlvStreamMuxConfig, FlvStreamMuxEngine},
    errors::HttpFlvSessionResult,
    obs::HttpFlvSessionObs,
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HttpFlvSessionConfig {
    pub chunk_size: u32,
}

#[derive(Debug)]
pub struct HttpFlvSession {
    config: HttpFlvSessionConfig,
    center: StreamCenterHandle,
    stream_properties: StreamProperties,
    obs: HttpFlvSessionObs,
}

impl HttpFlvSession {
    pub fn new(
        config: HttpFlvSessionConfig,
        center: StreamCenterHandle,
        stream_properties: StreamProperties,
    ) -> Self {
        Self {
            config,
            center,
            stream_properties,
            obs: HttpFlvSessionObs::noop(),
        }
    }

    pub fn with_observability(mut self, obs: HttpFlvSessionObs) -> Self {
        self.obs = obs;
        self
    }

    pub async fn into_body_stream(self) -> HttpFlvSessionResult<HttpFlvBodyStream> {
        let id = StreamIdentifier {
            stream_name: self.stream_properties.stream_name,
            app: self.stream_properties.app,
        };
        let query = self.stream_properties.stream_context;
        let enabled = |key| {
            query
                .get(key)
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        };
        let legacy_compat = enabled(LEGACY_KEY);
        let emit_mod_ex = !legacy_compat && enabled(MOD_EX_KEY);
        let video_requested = !query.contains_key(AUDIO_ONLY_KEY);
        let audio_requested = !query.contains_key(VIDEO_ONLY_KEY);
        let mut subscription = self
            .center
            .subscribe(SubscribeRequest {
                endpoint: EndpointInfo::new(Some(self.obs.session_id().to_owned()), None),
                context: query,
                ..SubscribeRequest::new(PlayProtocol::HTTPFLV, id)
            })
            .await?;
        let stream_key = subscription.publication().stream_id.to_string();
        if let Err(error) = subscription.request_keyframe() {
            tracing::debug!(%error, "HTTP-FLV keyframe request was not delivered");
        }
        let allow_audio = audio_requested && subscription.has_audio();
        let mut audio_codec = subscription.snapshot().audio.codec();
        let mut pending = VecDeque::new();

        // A legacy FLV header is immutable. Wait briefly for the first audio declaration
        // when a publisher has just connected. Preserve ordering and bound the lookahead.
        if legacy_compat && allow_audio && subscription.snapshot().audio == TrackState::Unknown {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(150);
            while pending.len() < 32 && audio_codec.is_none() {
                let Ok(next) = tokio::time::timeout_at(deadline, subscription.recv()).await else {
                    break;
                };
                let Some(frame) = next? else { break };
                audio_codec = match &frame {
                    MediaFrame::AudioConfig { config, .. } => Some(config.as_ref().into()),
                    MediaFrame::Audio { frame_info, .. } => Some(frame_info.codec_id),
                    _ => None,
                };
                pending.push_back(frame);
            }
        }
        let plan = FlvStreamMuxConfig {
            chunk_size: self.config.chunk_size as usize,
            has_video: video_requested && subscription.has_video(),
            has_audio: allow_audio
                && (!legacy_compat || audio_codec == Some(AudioCodecCommon::AAC)),
            emit_mod_ex,
            legacy_compat,
        };
        let engine = FlvStreamMuxEngine::new(plan)?;
        self.obs.on_connected(
            &stream_key,
            subscription.id(),
            plan.has_video,
            plan.has_audio,
            plan.emit_mod_ex,
        );

        Ok(HttpFlvBodyStream {
            engine,
            pending,
            subscription: Some(subscription),
            stream_key,
            obs: self.obs,
        })
    }
}

pub struct HttpFlvBodyStream {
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

        loop {
            let next = match this.pending.pop_front() {
                Some(frame) => Poll::Ready(Ok(Some(frame))),
                None => subscription.poll_recv(cx),
            };
            match next {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(Some(frame))) => {
                    match this.engine.push_frame(frame, &this.obs, Instant::now()) {
                        Ok(Some(chunk)) => return Poll::Ready(Some(Ok(chunk))),
                        Ok(None) => continue,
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
    use futures::StreamExt;
    use stream_center::control::StreamControl;
    use stream_center::{
        events::PublishRequest, metadata::StreamMetadata, stream_center::StreamCenter,
        stream_source::PublishProtocol,
    };
    use wire_codec::{WireDecode, WireFrame};

    fn session(
        handle: &StreamCenterHandle,
        id: &StreamIdentifier,
        option: Option<&str>,
    ) -> HttpFlvSession {
        HttpFlvSession::new(
            HttpFlvSessionConfig { chunk_size: 4096 },
            handle.clone(),
            StreamProperties {
                app: id.app.clone(),
                stream_name: id.stream_name.clone(),
                stream_context: option
                    .into_iter()
                    .map(|key| (key.into(), "1".into()))
                    .collect(),
            },
        )
    }

    #[tokio::test]
    async fn dropping_an_unpolled_http_body_unregisters_only_its_own_subscription() {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        let id = StreamIdentifier {
            app: "live".into(),
            stream_name: "quiet".into(),
        };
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
    async fn cancelling_legacy_audio_lookahead_releases_the_quiet_subscription() {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        let id = StreamIdentifier {
            app: "live".into(),
            stream_name: "legacy".into(),
        };
        let mut publisher = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
            .await
            .unwrap();

        // The stream is silent. Cancel immediately after the subscription asks for a keyframe.
        tokio::select! {
            biased;
            Some(StreamControl::RequestKeyFrame) = publisher.recv_control() => {}
            _ = session(&handle, &id, Some(LEGACY_KEY)).into_body_stream() => {
                panic!("legacy body should still be waiting for audio");
            }
        }
        assert!(handle.describe(&id).await.unwrap().subscribers.is_empty());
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
                Some(LEGACY_KEY),
                Some(VIDEO_ONLY_KEY),
                Some(AUDIO_ONLY_KEY),
                Some(MOD_EX_KEY),
            ] {
                let legacy = option == Some(LEGACY_KEY);
                let video_only = option == Some(VIDEO_ONLY_KEY);
                let audio_only = option == Some(AUDIO_ONLY_KEY);
                let id = StreamIdentifier {
                    app: "live".into(),
                    stream_name: "test".into(),
                };
                let mut publisher = handle
                    .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
                    .await
                    .unwrap();
                let make_session = || session(&handle, &id, option);
                let early = tokio::spawn(make_session().into_body_stream());
                // The keyframe request is emitted only once the early view is registered.
                let control =
                    tokio::time::timeout(Duration::from_secs(1), publisher.recv_control())
                        .await
                        .unwrap();
                assert!(matches!(control, Some(StreamControl::RequestKeyFrame)));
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
                let early = early.await.unwrap().unwrap();
                let late = make_session().into_body_stream().await.unwrap();
                publisher.close().await.unwrap();
                for mut body in [early, late] {
                    let data = body.next().await.unwrap().unwrap();
                    let header = FLVHeader::decode_from_slice(&data[..FLVHeader::LEN]).unwrap();
                    let expected_audio = !video_only && (!legacy || aac);
                    assert_eq!(header.has_audio(), expected_audio);
                    assert_eq!(header.has_video(), !audio_only);
                    let mut tags = data.slice(FLVHeader::LEN + 4..);
                    let mut audio_count = 0;
                    let mut video_count = 0;
                    let mut meta = None;
                    while !tags.is_empty() {
                        let len = FLVTag::peek_frame_len(&tags).unwrap().unwrap();
                        let tag = FLVTag::decode_from_bytes(tags.split_to(len)).unwrap();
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
                    assert_eq!(video_count, usize::from(!audio_only));
                    let meta = meta.unwrap();
                    assert_eq!(meta.width, (!audio_only).then_some(320));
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
