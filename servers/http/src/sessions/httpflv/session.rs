//! Pull-driven HTTP-FLV session & body stream (`HttpFlvBodyStream`) wrapping [`FlvStreamMuxEngine`].
//!
//! Eliminates the intermediate `UnboundedSender<BytesMut>` and spawned relay task so Axum/Hyper
//! drives `StreamCenter`'s bounded `mpsc::Receiver<MediaFrame>` directly with natural TCP
//! backpressure and deterministic RAII unsubscribe/observability teardown on client disconnect.

use std::{
    convert::Infallible,
    pin::Pin,
    task::{Context, Poll},
    time::Instant,
};

use futures::Stream;
use server_utils::stream_properities::StreamProperties;
use stream_center::{
    control::StreamControl,
    events::{EndpointInfo, StreamCenterEvent, SubscribeResponse},
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::{PlayProtocol, StreamIdentifier},
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::bytes::Bytes;
use uuid::Uuid;

use crate::routes::params::{AUDIO_ONLY_KEY, LEGACY_KEY, MOD_EX_KEY, VIDEO_ONLY_KEY};

use super::{
    engine::{FlvStreamMuxConfig, FlvStreamMuxEngine},
    errors::HttpFlvSessionResult,
    obs::HttpFlvSessionObs,
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HttpFlvSessionConfig {
    pub chunk_size: u32,
    pub write_timeout_ms: u64,
    pub read_timeout_ms: u64,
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
    pub fn into_body_stream(
        self,
        response: SubscribeResponse,
    ) -> HttpFlvSessionResult<HttpFlvBodyStream> {
        let stream_key = format!(
            "{}/{}",
            self.stream_properties.app, self.stream_properties.stream_name
        );
        let stream_id = StreamIdentifier {
            app: self.stream_properties.app,
            stream_name: self.stream_properties.stream_name,
        };
        let has_video = !self
            .stream_properties
            .stream_context
            .contains_key(AUDIO_ONLY_KEY)
            && response.has_video;
        let has_audio = !self
            .stream_properties
            .stream_context
            .contains_key(VIDEO_ONLY_KEY)
            && response.has_audio;
        let legacy_compat = self
            .stream_properties
            .stream_context
            .get(LEGACY_KEY)
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let emit_mod_ex = !legacy_compat
            && self
                .stream_properties
                .stream_context
                .get(MOD_EX_KEY)
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

        let engine = FlvStreamMuxEngine::new(FlvStreamMuxConfig {
            chunk_size: self.config.chunk_size as usize,
            has_video,
            has_audio,
            emit_mod_ex,
            legacy_compat,
        })?;

        self.obs.on_connected(
            &stream_key,
            response.subscribe_id,
            has_video,
            has_audio,
            emit_mod_ex,
        );

        // Proactively request an IDR keyframe so WebRTC/RTP publishers without a recent cached GOP
        // emit sequence configs + IDR immediately for fast HTTP-FLV startup.
        let _ = response
            .control_sender
            .try_send(StreamControl::RequestKeyFrame);

        Ok(HttpFlvBodyStream {
            engine,
            media_receiver: response.media_receiver,
            stream_center_event_sender: self.stream_center_event_sender,
            stream_id,
            stream_key,
            play_id: response.subscribe_id,
            obs: self.obs,
            closed: false,
        })
    }
}

pub struct HttpFlvBodyStream {
    engine: FlvStreamMuxEngine,
    media_receiver: mpsc::Receiver<MediaFrame>,
    stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    stream_id: StreamIdentifier,
    stream_key: String,
    play_id: Uuid,
    obs: HttpFlvSessionObs,
    closed: bool,
}

impl HttpFlvBodyStream {
    fn teardown(&mut self, reason: &'static str) {
        if self.closed {
            return;
        }
        self.closed = true;
        let (tx, _rx) = oneshot::channel();
        let _ = self
            .stream_center_event_sender
            .send(StreamCenterEvent::Unsubscribe {
                stream_id: self.stream_id.clone(),
                uuid: self.play_id,
                result_sender: tx,
            });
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
            match this.media_receiver.poll_recv(cx) {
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
