//! Pull-driven HTTP-FLV session & body stream (`HttpFlvBodyStream`) wrapping [`FlvStreamMuxEngine`].
//!
//! Eliminates the intermediate `UnboundedSender<BytesMut>` and spawned relay task so Axum/Hyper
//! drives `StreamCenter`'s bounded `mpsc::Receiver<MediaFrame>` directly with natural TCP
//! backpressure and deterministic RAII unsubscribe/observability teardown on client disconnect.

use std::{
    collections::VecDeque,
    convert::Infallible,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use codec_common::audio::AudioCodecCommon;
use futures::Stream;
use server_utils::stream_properities::StreamProperties;
use stream_center::{
    control::StreamControl,
    events::{EndpointInfo, MediaReceiver, StreamCenterEvent, SubscribeResponse, TrackState},
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::{PlayProtocol, StreamIdentifier},
};
use tokio::sync::mpsc;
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
    stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    stream_properties: StreamProperties,
    obs: HttpFlvSessionObs,
}

impl HttpFlvSession {
    pub fn new(
        config: HttpFlvSessionConfig,
        stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
        stream_properties: StreamProperties,
    ) -> Self {
        Self {
            config,
            stream_center_event_sender,
            stream_properties,
            obs: HttpFlvSessionObs::noop(),
        }
    }

    pub fn with_observability(mut self, obs: HttpFlvSessionObs) -> Self {
        self.obs = obs;
        self
    }

    pub fn session_id(&self) -> &str {
        self.obs.session_id()
    }

    pub async fn subscribe_from_stream_center(&self) -> HttpFlvSessionResult<SubscribeResponse> {
        StreamCenter::subscribe_with_endpoint(
            &self.stream_center_event_sender,
            PlayProtocol::HTTPFLV,
            &StreamIdentifier {
                stream_name: self.stream_properties.stream_name.clone(),
                app: self.stream_properties.app.clone(),
            },
            EndpointInfo::new(Some(self.obs.session_id().to_owned()), None),
            &self.stream_properties.stream_context,
        )
        .await
        .map_err(|err| err.into())
    }

    /// Convert this subscribed HTTP-FLV session into a pull-driven HTTP response body `Stream`.
    pub async fn into_body_stream(
        self,
        mut response: SubscribeResponse,
    ) -> HttpFlvSessionResult<HttpFlvBodyStream> {
        let stream_key = format!(
            "{}/{}",
            self.stream_properties.app, self.stream_properties.stream_name
        );
        let _ = response
            .control_sender
            .try_send(StreamControl::RequestKeyFrame);
        let query = &self.stream_properties.stream_context;
        let enabled = |key| {
            query
                .get(key)
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        };
        let legacy_compat = enabled(LEGACY_KEY);
        let allow_audio = !query.contains_key(VIDEO_ONLY_KEY) && response.has_audio;
        let mut audio_codec = response.snapshot.audio.codec();
        let mut pending = VecDeque::new();

        // A legacy FLV header is immutable. Wait briefly for the first audio declaration
        // when a publisher has just connected. Preserve ordering and bound the lookahead.
        if legacy_compat && allow_audio && response.snapshot.audio == TrackState::Unknown {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(150);
            while pending.len() < 32 && audio_codec.is_none() {
                let Ok(Some(frame)) =
                    tokio::time::timeout_at(deadline, response.media_receiver.recv()).await
                else {
                    break;
                };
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
            has_video: !query.contains_key(AUDIO_ONLY_KEY) && response.has_video,
            has_audio: allow_audio
                && (!legacy_compat || audio_codec == Some(AudioCodecCommon::AAC)),
            emit_mod_ex: !legacy_compat && enabled(MOD_EX_KEY),
            legacy_compat,
        };
        let engine = FlvStreamMuxEngine::new(plan)?;
        self.obs.on_connected(
            &stream_key,
            response.subscribe_id,
            plan.has_video,
            plan.has_audio,
            plan.emit_mod_ex,
        );

        Ok(HttpFlvBodyStream {
            engine,
            pending,
            media_receiver: response.media_receiver,
            stream_key,
            obs: self.obs,
            closed: false,
        })
    }
}

pub struct HttpFlvBodyStream {
    engine: FlvStreamMuxEngine,
    media_receiver: MediaReceiver,
    pending: VecDeque<MediaFrame>,
    stream_key: String,
    obs: HttpFlvSessionObs,
    closed: bool,
}

impl HttpFlvBodyStream {
    fn teardown(&mut self, reason: &'static str) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.obs.close(&self.stream_key, reason);
    }
}

impl Stream for HttpFlvBodyStream {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        if this.closed {
            return Poll::Ready(None);
        }

        loop {
            let next = match this.pending.pop_front() {
                Some(frame) => Poll::Ready(Some(frame)),
                None => this.media_receiver.poll_recv(cx),
            };
            match next {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(frame)) => {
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
                            return Poll::Ready(None);
                        }
                    }
                }
                Poll::Ready(None) => {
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
        if !self.closed {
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
    use stream_center::metadata::StreamMetadata;
    use stream_center::stream_source::PublishProtocol;
    use wire_codec::{WireDecode, WireFrame};

    #[tokio::test]
    async fn announced_flv_tracks_match_config_tags_for_early_and_late_joins() {
        let mut center = StreamCenter::new();
        let tx = center.get_event_sender();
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
                let publisher =
                    StreamCenter::publish(&tx, PublishProtocol::RTMP, &id, &Default::default())
                        .await
                        .unwrap();
                let make_session = || {
                    let mut stream_context = std::collections::HashMap::new();
                    if let Some(key) = option {
                        stream_context.insert(key.into(), "1".into());
                    }
                    HttpFlvSession::new(
                        HttpFlvSessionConfig { chunk_size: 4096 },
                        tx.clone(),
                        StreamProperties {
                            app: id.app.clone(),
                            stream_name: id.stream_name.clone(),
                            stream_context,
                        },
                    )
                };
                let early = make_session();
                let early_sub = early.subscribe_from_stream_center().await.unwrap();
                let config = if aac {
                    AudioConfig::from(AudioSpecificConfig::parse(&[0x12, 0x08]).unwrap())
                } else {
                    AudioConfig::Opus(OpusConfig::default())
                };
                let format = config.audio_format().unwrap();
                publisher
                    .frame_sender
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
                    .frame_sender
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
                    .frame_sender
                    .send(MediaFrame::AudioConfig {
                        timestamp_nano: 0,
                        audio_format: format,
                        config: Box::new(config),
                    })
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(1), async {
                    while StreamCenter::describe(&tx, &id)
                        .await
                        .unwrap()
                        .audio_config
                        .is_none()
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                let late = make_session();
                let late_sub = late.subscribe_from_stream_center().await.unwrap();
                let early = early.into_body_stream(early_sub).await.unwrap();
                let late = late.into_body_stream(late_sub).await.unwrap();
                StreamCenter::unpublish(&tx, &id).await.unwrap();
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
