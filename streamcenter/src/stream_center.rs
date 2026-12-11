use std::{
    backtrace::Backtrace,
    collections::HashMap,
    sync::Arc,
    time::{Duration, SystemTime},
};

use codec_common::{audio::AudioConfig, video::VideoConfig};
use observability::ObservabilityHub;
use tokio::sync::{
    RwLock,
    mpsc::{self, UnboundedSender},
    oneshot,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    control::StreamControl,
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        EndpointInfo, LayerSelectionResult, PublishResponse, StreamCenterEvent, StreamDescription,
        StreamTrackIds, SubscribeResponse, SubscriberInfo,
    },
    gop::MediaFrame,
    obs::StreamCenterObs,
    signal::StreamSignal,
    stream_source::{
        ParsedContext, PlayProtocol, PublishProtocol, StreamIdentifier, StreamSource,
        StreamSourceLimits, SubscribeHandler, SubscriberLayerState,
    },
};

pub const DEFAULT_CONTROL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct StreamCenterConfig {
    pub subscriber_channel_capacity: usize,
    pub control_timeout: Duration,
    pub source_limits: StreamSourceLimits,
}

impl Default for StreamCenterConfig {
    fn default() -> Self {
        Self {
            subscriber_channel_capacity: 4_096,
            control_timeout: DEFAULT_CONTROL_TIMEOUT,
            source_limits: StreamSourceLimits::default(),
        }
    }
}

#[derive(Debug)]
pub struct StreamSourceDynamicInfo {
    pub has_video: bool,
    pub has_audio: bool,
    pub video_config: Option<VideoConfig>,
    pub audio_config: Option<AudioConfig>,
}

#[derive(Debug)]
struct StreamSourceHandles {
    signal_sender: mpsc::Sender<StreamSignal>,
    subscriber_control_sender: mpsc::Sender<StreamControl>,
    _source_sender: mpsc::Sender<MediaFrame>,

    _stream_identifier: StreamIdentifier,

    data_distributer: Arc<RwLock<HashMap<Uuid, SubscribeHandler>>>,
    stream_dynamic_info: Arc<RwLock<StreamSourceDynamicInfo>>,
    publish_protocol: PublishProtocol,
    publisher_endpoint: EndpointInfo,
    track_ids: StreamTrackIds,
    publish_start_time: SystemTime,
    obs: StreamCenterObs,
}

#[derive(Debug)]
pub struct StreamCenter {
    config: StreamCenterConfig,
    streams: HashMap<StreamIdentifier, StreamSourceHandles>,
    event_receiver: mpsc::UnboundedReceiver<StreamCenterEvent>,
    event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    obs_hub: ObservabilityHub,
    shutdown: CancellationToken,
}

impl StreamCenter {
    pub fn new() -> Self {
        Self::with_observability(ObservabilityHub::noop())
    }

    pub fn with_observability(obs_hub: ObservabilityHub) -> Self {
        Self::with_config(StreamCenterConfig::default(), obs_hub)
    }

    pub fn with_config(config: StreamCenterConfig, obs_hub: ObservabilityHub) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            config,
            streams: HashMap::new(),
            event_receiver: rx,
            event_sender: tx,
            obs_hub,
            shutdown: CancellationToken::new(),
        }
    }

    pub fn with_shutdown(mut self, shutdown: CancellationToken) -> Self {
        self.shutdown = shutdown;
        self
    }

    pub fn get_event_sender(&self) -> mpsc::UnboundedSender<StreamCenterEvent> {
        self.event_sender.clone()
    }

    pub async fn run(&mut self) -> StreamCenterResult<()> {
        tracing::info!("stream center is running");
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => {
                    tracing::info!("stream center received shutdown signal");
                    break;
                }
                maybe_event = self.event_receiver.recv() => {
                    let Some(event) = maybe_event else {
                        tracing::info!("stream center event channel closed; stopping");
                        break;
                    };
                    if let Err(err) = self.process_event(event).await {
                        tracing::error!("process stream center event failed, {:?}", err);
                    }
                }
            }
        }
        for (_id, handles) in self.streams.drain() {
            let _ = handles.signal_sender.try_send(StreamSignal::Stop);
            handles.obs.close("shutdown");
        }
        Ok(())
    }

    async fn process_event(&mut self, event: StreamCenterEvent) -> StreamCenterResult<()> {
        tracing::info!("process event: {:?}", event);
        match event {
            StreamCenterEvent::Publish {
                protocol,
                stream_id,
                endpoint,
                track_ids,
                context,
                result_sender,
            } => self.process_publish_event(
                protocol,
                stream_id,
                endpoint,
                *track_ids,
                context,
                result_sender,
            )?,
            StreamCenterEvent::Unpublish {
                stream_id,
                result_sender,
            } => {
                self.process_unpublish_event(stream_id, result_sender)
                    .await?
            }
            StreamCenterEvent::Subscribe {
                stream_id,
                protocol,
                endpoint,
                result_sender,
                context,
            } => {
                self.process_subscribe_event(stream_id, protocol, endpoint, result_sender, context)
                    .await?
            }
            StreamCenterEvent::Unsubscribe {
                stream_id,
                uuid,
                result_sender,
            } => {
                self.process_unsubscribe_event(uuid, stream_id, result_sender)
                    .await?
            }
            StreamCenterEvent::Describe {
                stream_id,
                result_sender,
            } => {
                self.process_describe_event(&stream_id, result_sender)
                    .await?;
            }
            StreamCenterEvent::SelectLayer {
                stream_id,
                subscribe_id,
                target_layer,
                result_sender,
            } => {
                self.process_select_layer_event(
                    &stream_id,
                    subscribe_id,
                    target_layer,
                    result_sender,
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn process_select_layer_event(
        &self,
        stream_id: &StreamIdentifier,
        subscribe_id: Uuid,
        target_layer: Option<String>,
        result_sender: oneshot::Sender<StreamCenterResult<LayerSelectionResult>>,
    ) -> StreamCenterResult<()> {
        let Some(stream) = self.streams.get(stream_id) else {
            let _ = result_sender.send(Err(StreamCenterError::StreamNotFound(stream_id.clone())));
            return Ok(());
        };
        let (tx, rx) = oneshot::channel();
        if stream
            .signal_sender
            .send(StreamSignal::SelectLayer {
                subscribe_id,
                target_layer,
                responder: tx,
            })
            .await
            .is_err()
        {
            let _ = result_sender.send(Err(StreamCenterError::StreamNotFound(stream_id.clone())));
            return Ok(());
        }
        match rx.await {
            Ok(res) => {
                let _ = result_sender.send(res);
            }
            Err(_) => {
                let _ =
                    result_sender.send(Err(StreamCenterError::StreamNotFound(stream_id.clone())));
            }
        }
        Ok(())
    }

    async fn process_describe_event(
        &self,
        stream_id: &StreamIdentifier,
        result_sender: oneshot::Sender<StreamCenterResult<StreamDescription>>,
    ) -> StreamCenterResult<()> {
        if !self.streams.contains_key(stream_id) {
            return result_sender
                .send(Err(StreamCenterError::StreamNotFound(stream_id.clone())))
                .map_err(|err| {
                    tracing::error!("deliver describe fail result to caller failed, {:?}", err);
                    StreamCenterError::ChannelSendFailed {
                        backtrace: Backtrace::capture(),
                    }
                });
        }

        let stream = self.streams.get(stream_id).unwrap();
        let subscribers: HashMap<Uuid, SubscriberInfo> = stream
            .data_distributer
            .read()
            .await
            .iter()
            .map(|(id, v)| (*id, v.into()))
            .collect();
        let dynamic_info = stream.stream_dynamic_info.read().await;
        let description = StreamDescription {
            publish_protocol: stream.publish_protocol.clone(),
            publisher_endpoint: stream.publisher_endpoint.clone(),
            track_ids: stream.track_ids.clone(),
            stream_id: stream._stream_identifier.clone(),
            video_config: dynamic_info.video_config.clone(),
            has_video: dynamic_info.has_video,
            audio_conifg: dynamic_info.audio_config.clone(),
            has_audio: dynamic_info.has_audio,
            publish_start_time: stream.publish_start_time,
            subscribers,
        };
        result_sender.send(Ok(description)).map_err(|err| {
            tracing::error!(
                "deliver describe success result to caller failed, {:?}",
                err
            );
            StreamCenterError::ChannelSendFailed {
                backtrace: Backtrace::capture(),
            }
        })?;
        Ok(())
    }

    fn process_publish_event(
        &mut self,
        protocol: PublishProtocol,
        stream_id: StreamIdentifier,
        endpoint: EndpointInfo,
        track_ids: StreamTrackIds,
        context: HashMap<String, String>,
        result_sender: oneshot::Sender<StreamCenterResult<PublishResponse>>,
    ) -> StreamCenterResult<()> {
        if self.streams.contains_key(&stream_id) {
            return result_sender
                .send(Err(StreamCenterError::DuplicateStream(stream_id.clone())))
                .map_err(|err| {
                    tracing::error!("deliver publish fail result to caller failed, {:?}", err);
                    StreamCenterError::ChannelSendFailed {
                        backtrace: Backtrace::capture(),
                    }
                });
        }

        let (frame_sender, frame_receiver) = mpsc::channel(256);
        let (signal_sender, signal_receiver) = mpsc::channel(64);
        let (subscriber_control_sender, subscriber_control_receiver) = mpsc::channel(64);
        let (publisher_control_sender, publisher_control_receiver) = mpsc::channel(64);
        let data_distributer = Arc::new(RwLock::new(HashMap::new()));
        let stream_source_dynamic_info = Arc::new(RwLock::new(StreamSourceDynamicInfo {
            has_video: true,
            has_audio: true,
            video_config: None,
            audio_config: None,
        }));

        let (center_obs, source_obs) =
            StreamCenterObs::register(&self.obs_hub, &stream_id, &protocol, &endpoint);

        let mut source = StreamSource::new_with_limits(
            &stream_id.stream_name,
            &stream_id.app,
            frame_receiver,
            signal_receiver,
            subscriber_control_receiver,
            publisher_control_sender,
            Arc::clone(&data_distributer),
            Arc::clone(&stream_source_dynamic_info),
            self.config.source_limits.clone(),
            source_obs,
        )
        .with_simulcast_rids(track_ids.simulcast_rids.clone());

        self.streams.insert(
            stream_id.clone(),
            StreamSourceHandles {
                signal_sender,
                subscriber_control_sender,
                _source_sender: frame_sender.clone(),
                _stream_identifier: stream_id.clone(),
                data_distributer,
                stream_dynamic_info: stream_source_dynamic_info,
                publish_protocol: protocol,
                publisher_endpoint: endpoint,
                track_ids,
                publish_start_time: source.publish_start_time,
                obs: center_obs,
            },
        );
        tokio::spawn(async move { source.run().await });

        result_sender
            .send(Ok(PublishResponse {
                frame_sender,
                control_receiver: publisher_control_receiver,
            }))
            .map_err(|err| {
                tracing::error!("deliver publish success result to caller failed, {:?}", err);
                StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                }
            })?;

        tracing::info!(
            "publish new stream success, stream_name: {}, app: {}, context: {:?}. total stream count: {}",
            &stream_id.stream_name,
            &stream_id.app,
            context,
            self.streams.len()
        );

        Ok(())
    }

    async fn process_unpublish_event(
        &mut self,
        stream_id: StreamIdentifier,
        result_sender: oneshot::Sender<StreamCenterResult<()>>,
    ) -> StreamCenterResult<()> {
        let removed = self.streams.remove(&stream_id);
        match removed {
            None => result_sender
                .send(Err(StreamCenterError::StreamNotFound(stream_id.clone())))
                .map_err(|err| {
                    tracing::error!(
                        "deliver unpublish failed result to caller failed, {:?}",
                        err
                    );
                    StreamCenterError::ChannelSendFailed {
                        backtrace: Backtrace::capture(),
                    }
                }),
            Some(handles) => {
                let _ = handles
                    .signal_sender
                    .send(StreamSignal::Stop)
                    .await
                    .map_err(|err| {
                        tracing::error!("send stop signal to stream source failed, {:?}", err);
                        StreamCenterError::ChannelSendFailed {
                            backtrace: Backtrace::capture(),
                        }
                    });
                handles.obs.close("unpublished");

                result_sender.send(Ok(())).map_err(|err| {
                    tracing::error!(
                        "deliver unpublish success result to caller failed, {:?}",
                        err
                    );
                    StreamCenterError::ChannelSendFailed {
                        backtrace: Backtrace::capture(),
                    }
                })?;
                tracing::info!(
                    "ubpublish stream success, stream_name: {}, app: {} total stream count: {}",
                    &stream_id.stream_name,
                    &stream_id.app,
                    self.streams.len()
                );
                Ok(())
            }
        }
    }

    async fn process_subscribe_event(
        &mut self,
        stream_id: StreamIdentifier,
        protocol: PlayProtocol,
        endpoint: EndpointInfo,
        result_sender: oneshot::Sender<StreamCenterResult<SubscribeResponse>>,
        context: HashMap<String, String>,
    ) -> StreamCenterResult<()> {
        if !self.streams.contains_key(&stream_id) {
            return result_sender
                .send(Err(StreamCenterError::StreamNotFound(stream_id.clone())))
                .map_err(|err| {
                    tracing::error!(
                        "deliver subscribe failed result to caller failed, {:?}",
                        err
                    );
                    StreamCenterError::StreamNotFound(stream_id.clone())
                });
        }

        let (tx, rx) = mpsc::channel(self.config.subscriber_channel_capacity.max(1));
        let uuid = Uuid::now_v7();
        let source_has_video;
        let source_has_audio;
        let available_layers;
        let selected_layer;
        let control_sender;
        {
            let parsed_context: ParsedContext = (&context).into();
            let stream = self.streams.get_mut(&stream_id).expect("this must exist");
            if let Some(ref req_layer) = parsed_context.preferred_layer
                && !stream.track_ids.simulcast_rids.is_empty()
                && !stream
                    .track_ids
                    .simulcast_rids
                    .iter()
                    .any(|r| r == req_layer)
            {
                let _ = result_sender.send(Err(StreamCenterError::InvalidLayer(req_layer.clone())));
                return Ok(());
            }
            available_layers = stream.track_ids.simulcast_rids.clone();
            selected_layer = parsed_context
                .preferred_layer
                .clone()
                .or_else(|| available_layers.first().cloned());
            {
                let mut dist = stream.data_distributer.write().await;
                let layer_state = SubscriberLayerState {
                    preferred_layer: parsed_context.preferred_layer.clone(),
                    active_layer: None,
                    pending_layer: None,
                    switch_count: 0,
                };
                dist.insert(
                    uuid,
                    SubscribeHandler {
                        id: uuid,
                        endpoint: endpoint.clone(),
                        context,
                        play_protocol: protocol.clone(),
                        parsed_context,
                        data_sender: tx,
                        stat: Default::default(),
                        layer_state,
                    },
                );
                stream
                    .obs
                    .on_subscriber_joined(uuid, &protocol, &endpoint, &dist);
            }
            let legacy_flv = stream
                .data_distributer
                .read()
                .await
                .get(&uuid)
                .and_then(|h| h.context.get("legacy"))
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            let enhanced_flv_audio = !legacy_flv
                && stream
                    .data_distributer
                    .read()
                    .await
                    .get(&uuid)
                    .is_some_and(|h| {
                        h.context
                            .get("modex")
                            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                            || h.context
                                .get("enhanced")
                                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    });
            let info = stream.stream_dynamic_info.read().await;
            let opus_unsupported_in_flv = matches!(protocol, PlayProtocol::HTTPFLV)
                && !enhanced_flv_audio
                && (matches!(stream.publish_protocol, PublishProtocol::WebRTC)
                    || matches!(info.audio_config.as_ref(), Some(AudioConfig::Opus(_))));
            source_has_video = info.has_video;
            source_has_audio = info.has_audio && !opus_unsupported_in_flv;
            control_sender = stream.subscriber_control_sender.clone();
        }

        result_sender
            .send(Ok(SubscribeResponse {
                subscribe_id: uuid,
                has_video: source_has_video,
                has_audio: source_has_audio,
                available_layers,
                selected_layer,
                media_receiver: rx,
                control_sender,
            }))
            .map_err(|err| {
                tracing::error!(
                    "deliver subscribe success result to caller failed, {:?}",
                    err
                );
                StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                }
            })?;
        tracing::info!(
            "subscribe stream success, stream_name: {}, app: {}, uuid: {}",
            &stream_id.stream_name,
            &stream_id.app,
            uuid,
        );
        Ok(())
    }

    async fn process_unsubscribe_event(
        &mut self,
        uuid: Uuid,
        stream_id: StreamIdentifier,
        result_sender: oneshot::Sender<StreamCenterResult<()>>,
    ) -> StreamCenterResult<()> {
        if !self.streams.contains_key(&stream_id) {
            return result_sender
                .send(Err(StreamCenterError::StreamNotFound(stream_id.clone())))
                .map_err(|err| {
                    tracing::error!(
                        "deliver unsubscribe fail result to caller failed, {:?}",
                        err
                    );
                    StreamCenterError::StreamNotFound(stream_id.clone())
                });
        }
        {
            let stream = self.streams.get_mut(&stream_id).expect("this must exist");
            let mut dist = stream.data_distributer.write().await;
            let removed = dist.remove(&uuid);
            if let Some(handler) = removed {
                tracing::info!("unsubscribe done, stat: {:?}", handler.stat);
            }
            stream.obs.on_subscriber_left(uuid, &dist);
        }

        result_sender.send(Ok(())).map_err(|err| {
            tracing::error!(
                "deliver unsubscribe success result to caller failed, {:?}",
                err
            );
            StreamCenterError::ChannelSendFailed {
                backtrace: Backtrace::capture(),
            }
        })?;
        tracing::info!(
            "unsubscribe stream success, stream_name: {}, app: {}, uuid: {}",
            &stream_id.stream_name,
            &stream_id.app,
            uuid,
        );
        Ok(())
    }

    pub async fn publish(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        protocol: PublishProtocol,
        stream_id: &StreamIdentifier,
        context: &HashMap<String, String>,
    ) -> StreamCenterResult<PublishResponse> {
        Self::publish_with_endpoint(
            stream_center_event_sender,
            protocol,
            stream_id,
            EndpointInfo::from_context(context),
            context,
        )
        .await
    }

    pub async fn publish_with_endpoint(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        protocol: PublishProtocol,
        stream_id: &StreamIdentifier,
        endpoint: EndpointInfo,
        context: &HashMap<String, String>,
    ) -> StreamCenterResult<PublishResponse> {
        let (tx, rx) = oneshot::channel();
        let span = tracing::trace_span!(
            "publish",
            app = stream_id.app,
            stream_name = stream_id.stream_name
        );
        stream_center_event_sender
            .send(StreamCenterEvent::Publish {
                protocol,
                stream_id: stream_id.clone(),
                endpoint,
                track_ids: Box::default(),
                context: context.clone(),
                result_sender: tx,
            })
            .map_err(|err| {
                let _ = span.enter();
                tracing::error!(
                    "send publish event to stream center failed, {:?}. stream_name: {}, app: {}",
                    err,
                    stream_id.stream_name,
                    stream_id.app,
                );
                StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                }
            })?;

        match await_control_reply(rx, DEFAULT_CONTROL_TIMEOUT).await {
            Err(err @ StreamCenterError::ChannelSendFailed { .. }) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying to receive publish result");
                Err(err)
            }
            Err(err) => {
                let _ = span.enter();
                tracing::error!("publish to stream center failed: {}", err);
                Err(err)
            }
            Ok(sender) => {
                let _ = span.enter();
                tracing::info!("publish to stream center success");
                Ok(sender)
            }
        }
    }

    pub async fn unpublish(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        stream_id: &StreamIdentifier,
    ) -> StreamCenterResult<()> {
        let (tx, rx) = oneshot::channel();
        let span = tracing::trace_span!(
            "unpublish",
            app = stream_id.app,
            stream_name = stream_id.stream_name
        );

        stream_center_event_sender
            .send(StreamCenterEvent::Unpublish {
                stream_id: stream_id.clone(),
                result_sender: tx,
            })
            .map_err(|err| {
                let _ = span.enter();
                tracing::error!("send unpublish event to stream center failed: {}", err);
                StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                }
            })?;

        match await_control_reply(rx, DEFAULT_CONTROL_TIMEOUT).await {
            Err(err @ StreamCenterError::ChannelSendFailed { .. }) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying to received unpublish result");
                Err(err)
            }
            Err(err) => {
                let _ = span.enter();
                tracing::error!("stream unpublish from stream center failed: {}", err);
                Err(err)
            }
            Ok(()) => {
                let _ = span.enter();
                tracing::info!("unpublish from stream center success");
                Ok(())
            }
        }
    }

    pub async fn subscribe(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        protocol: PlayProtocol,
        stream_id: &StreamIdentifier,
        context: &HashMap<String, String>,
    ) -> StreamCenterResult<SubscribeResponse> {
        Self::subscribe_with_endpoint(
            stream_center_event_sender,
            protocol,
            stream_id,
            EndpointInfo::from_context(context),
            context,
        )
        .await
    }

    pub async fn subscribe_with_endpoint(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        protocol: PlayProtocol,
        stream_id: &StreamIdentifier,
        endpoint: EndpointInfo,
        context: &HashMap<String, String>,
    ) -> StreamCenterResult<SubscribeResponse> {
        let (tx, rx) = oneshot::channel();
        let span = tracing::trace_span!(
            "subscribe",
            app = stream_id.app,
            stream_name = stream_id.stream_name
        );

        stream_center_event_sender
            .send(StreamCenterEvent::Subscribe {
                stream_id: stream_id.clone(),
                protocol,
                endpoint,
                context: context.clone(),
                result_sender: tx,
            })
            .map_err(|err| {
                let _ = span.enter();
                tracing::error!("send subscribe event to stream center failed: {}", err);
                StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                }
            })?;
        match await_control_reply(rx, DEFAULT_CONTROL_TIMEOUT).await {
            Err(err @ StreamCenterError::ChannelSendFailed { .. }) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying receive subscribe event");
                Err(err)
            }
            Err(err) => {
                let _ = span.enter();
                tracing::error!("subscribe from stream center failed: {}", err);
                Err(err)
            }
            Ok(response) => {
                let _ = span.enter();
                tracing::info!(
                    "subscribe from stream center succeed, reponse: {:?}",
                    response
                );
                Ok(response)
            }
        }
    }

    pub async fn unsubscribe(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        uuid: Uuid,
        stream_id: &StreamIdentifier,
    ) -> StreamCenterResult<()> {
        let (tx, rx) = oneshot::channel();
        let span = tracing::trace_span!(
            "unsubscribe",
            uuid = %uuid,
            app = stream_id.app,
            stream_name = stream_id.stream_name
        );

        stream_center_event_sender
            .send(StreamCenterEvent::Unsubscribe {
                stream_id: stream_id.clone(),
                uuid,
                result_sender: tx,
            })
            .map_err(|err| {
                let _ = span.enter();
                tracing::error!("send unsubscribe event to stream center failed: {}", err);
                StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                }
            })?;
        match await_control_reply(rx, DEFAULT_CONTROL_TIMEOUT).await {
            Err(err @ StreamCenterError::ChannelSendFailed { .. }) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying to receive unsubscribe result");
                Err(err)
            }
            Err(err) => {
                let _ = span.enter();
                tracing::error!("unsubscribe from stream center failed: {}", err);
                Err(err)
            }
            Ok(()) => {
                let _ = span.enter();
                tracing::info!("unsubscribe from stream center success");
                Ok(())
            }
        }
    }

    pub async fn describe(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        stream_id: &StreamIdentifier,
    ) -> StreamCenterResult<StreamDescription> {
        Self::describe_with_timeout(
            stream_center_event_sender,
            stream_id,
            DEFAULT_CONTROL_TIMEOUT,
        )
        .await
    }

    pub async fn describe_with_timeout(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        stream_id: &StreamIdentifier,
        timeout: Duration,
    ) -> StreamCenterResult<StreamDescription> {
        let (tx, rx) = oneshot::channel();
        let span = tracing::trace_span!(
            "describe",
            app = stream_id.app,
            stream_name = stream_id.stream_name
        );

        stream_center_event_sender
            .send(StreamCenterEvent::Describe {
                stream_id: stream_id.clone(),
                result_sender: tx,
            })
            .map_err(|err| {
                let _ = span.enter();
                tracing::error!("send describe event to stream center failed: {}", err);
                StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                }
            })?;
        match await_control_reply(rx, timeout).await {
            Err(err @ StreamCenterError::ChannelSendFailed { .. }) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying to receive describe result");
                Err(err)
            }
            Err(err) => {
                let _ = span.enter();
                tracing::error!("describe from stream center failed: {}", err);
                Err(err)
            }
            Ok(res) => {
                let _ = span.enter();
                tracing::info!("describe from stream center success: {:?}", res);
                Ok(res)
            }
        }
    }
}

async fn await_control_reply<T>(
    rx: oneshot::Receiver<StreamCenterResult<T>>,
    timeout: Duration,
) -> StreamCenterResult<T> {
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(res)) => res,
        Ok(Err(_)) => Err(StreamCenterError::ChannelSendFailed {
            backtrace: Backtrace::capture(),
        }),
        Err(_) => Err(StreamCenterError::ControlTimeout(timeout)),
    }
}

impl Default for StreamCenter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::OpaqueControl;

    #[derive(Debug, PartialEq, Eq)]
    struct CustomProtoFeedback(u32);

    #[tokio::test]
    async fn test_reverse_control_channel_and_throttling() {
        let (hub, _layer) = ObservabilityHub::with_defaults();
        let mut center = StreamCenter::with_observability(hub.clone());
        let tx = center.get_event_sender();
        let handle = tokio::spawn(async move {
            let _ = center.run().await;
        });

        let stream_id = StreamIdentifier {
            app: "live".to_string(),
            stream_name: "test".to_string(),
        };

        let mut pub_res = StreamCenter::publish_with_endpoint(
            &tx,
            PublishProtocol::WebRTC,
            &stream_id,
            EndpointInfo::new(Some("whip-sess-1".into()), None),
            &HashMap::new(),
        )
        .await
        .unwrap();

        let sub_res = StreamCenter::subscribe_with_endpoint(
            &tx,
            PlayProtocol::WebRTC,
            &stream_id,
            EndpointInfo::new(Some("whep-sess-1".into()), None),
            &HashMap::new(),
        )
        .await
        .unwrap();

        // Verify StreamNode topology reflects publisher + subscriber session_ids!
        let stream_report = hub
            .get_node(Some("stream"), "live/test", false)
            .expect("active StreamNode registered");
        assert_eq!(
            stream_report.snapshot["topology"]["publisher"]["session_id"],
            "whip-sess-1"
        );
        assert_eq!(
            stream_report.snapshot["topology"]["subscribers"][0]["session_id"],
            "whep-sess-1"
        );

        // First RequestKeyFrame should be forwarded; immediate duplicate should be throttled
        sub_res
            .control_sender
            .send(StreamControl::RequestKeyFrame)
            .await
            .unwrap();
        sub_res
            .control_sender
            .send(StreamControl::RequestKeyFrame)
            .await
            .unwrap();

        // Opaque protocol-specific control should always pass through untouched
        sub_res
            .control_sender
            .send(StreamControl::Opaque(OpaqueControl::new(
                "webrtc",
                CustomProtoFeedback(42),
            )))
            .await
            .unwrap();

        let first = pub_res.control_receiver.recv().await.unwrap();
        assert!(matches!(first, StreamControl::RequestKeyFrame));

        let second = pub_res.control_receiver.recv().await.unwrap();
        match second {
            StreamControl::Opaque(ctrl) => {
                assert_eq!(ctrl.domain, "webrtc");
                assert_eq!(
                    ctrl.downcast_ref::<CustomProtoFeedback>(),
                    Some(&CustomProtoFeedback(42))
                );
            }
            other => panic!(
                "expected Opaque control (second RequestKeyFrame should be throttled), got {:?}",
                other
            ),
        }

        StreamCenter::unpublish(&tx, &stream_id).await.unwrap();
        assert!(hub.get_node(Some("stream"), "live/test", false).is_none());
        assert!(hub.get_node(Some("stream"), "live/test", true).is_some());
        handle.abort();
    }

    #[tokio::test]
    async fn test_simulcast_multi_layer_gop_and_keyframe_gated_switch() {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            audio::{
                AudioCodecCommon, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
                SampleFormat, SampleRate,
            },
            video::{H264VideoConfig, VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
        };
        use tokio_util::bytes::Bytes;

        let make_vconfig = |ts_ms: u64, layer: &str| MediaFrame::VideoConfig {
            timestamp_nano: ts_ms * 1_000_000,
            config: Box::new(VideoConfig::from(H264VideoConfig {
                sps: None,
                pps: None,
                sps_ext: None,
                avc_decoder_configuration_record: None,
            })),
            layer_id: Some(layer.to_string()),
        };
        let make_vframe = |ts_ms: u64, is_key: bool, layer: &str| MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                if is_key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_ms(ts_ms),
            )
            .with_layer(Some(layer.to_string())),
            payload: VideoFrameUnit::H264 {
                nal_units: Vec::new(),
            },
        };
        let make_aframe = |ts_ms: u64| MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                ts_ms * 1_000_000,
            ),
            payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
        };

        let mut center = StreamCenter::new();
        let tx = center.get_event_sender();
        let handle = tokio::spawn(async move {
            let _ = center.run().await;
        });

        let stream_id = StreamIdentifier {
            app: "live".to_string(),
            stream_name: "sim".to_string(),
        };

        let (pub_tx, pub_rx) = oneshot::channel();
        tx.send(StreamCenterEvent::Publish {
            protocol: PublishProtocol::WebRTC,
            stream_id: stream_id.clone(),
            endpoint: EndpointInfo::new(Some("whip-sim".into()), None),
            track_ids: Box::new(StreamTrackIds {
                simulcast_rids: vec!["h".into(), "m".into(), "l".into()],
                ..Default::default()
            }),
            context: HashMap::new(),
            result_sender: pub_tx,
        })
        .unwrap();
        let mut pub_res = pub_rx.await.unwrap().unwrap();

        // Seed initial configs + keyframes for `h` and `l`, plus audio so MixQueue flushes immediately
        pub_res
            .frame_sender
            .send(MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: AudioFormat {
                    sample_rate: SampleRate::Hz48000,
                    sample_format: SampleFormat::S16,
                    channels: ChannelLayout::Stereo,
                },
                config: Box::new(AudioConfig::Opus(OpusConfig::default())),
            })
            .await
            .unwrap();
        pub_res
            .frame_sender
            .send(make_vconfig(0, "h"))
            .await
            .unwrap();
        pub_res
            .frame_sender
            .send(make_vconfig(0, "l"))
            .await
            .unwrap();
        pub_res
            .frame_sender
            .send(make_vframe(0, true, "h"))
            .await
            .unwrap();
        pub_res
            .frame_sender
            .send(make_vframe(0, true, "l"))
            .await
            .unwrap();
        pub_res.frame_sender.send(make_aframe(0)).await.unwrap();
        pub_res.frame_sender.send(make_aframe(20)).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;

        // 1. Default subscriber (`auto`) gets `h`; explicit `?layer=l` subscriber gets `l`
        let mut sub_auto =
            StreamCenter::subscribe(&tx, PlayProtocol::WebRTC, &stream_id, &HashMap::new())
                .await
                .unwrap();
        assert_eq!(sub_auto.available_layers, vec!["h", "m", "l"]);

        let mut low_ctx = HashMap::new();
        low_ctx.insert("layer".to_string(), "l".to_string());
        let mut sub_low = StreamCenter::subscribe(&tx, PlayProtocol::WebRTC, &stream_id, &low_ctx)
            .await
            .unwrap();
        assert_eq!(sub_low.selected_layer.as_deref(), Some("l"));

        // Trigger live tick so `StreamSource::on_new_consumer` flushes each subscriber's target layer GOP
        pub_res
            .frame_sender
            .send(make_vframe(20, false, "h"))
            .await
            .unwrap();
        pub_res
            .frame_sender
            .send(make_vframe(20, false, "l"))
            .await
            .unwrap();
        pub_res.frame_sender.send(make_aframe(25)).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;

        let mut auto_layers = Vec::new();
        while let Ok(f) = sub_auto.media_receiver.try_recv() {
            if f.is_video() {
                auto_layers.push((
                    f.video_layer().map(str::to_owned),
                    f.is_sequence_header(),
                    f.is_video_key_frame(),
                ));
            }
        }
        assert!(
            auto_layers
                .iter()
                .all(|(l, _, _)| l.as_deref() == Some("h")),
            "auto subscriber must only receive `h` GOP frames, got {:?}",
            auto_layers
        );
        assert!(auto_layers.iter().any(|(_, sh, _)| *sh));
        assert!(auto_layers.iter().any(|(_, _, kf)| *kf));

        let mut low_layers = Vec::new();
        while let Ok(f) = sub_low.media_receiver.try_recv() {
            if f.is_video() {
                low_layers.push(f.video_layer().map(str::to_owned));
            }
        }
        assert!(
            !low_layers.is_empty() && low_layers.iter().all(|l| l.as_deref() == Some("l")),
            "layer=l subscriber must only receive `l` GOP frames, got {:?}",
            low_layers
        );

        // 2. Invalid layer selection must fail with `InvalidLayer`
        let (bad_tx, bad_rx) = oneshot::channel();
        tx.send(StreamCenterEvent::SelectLayer {
            stream_id: stream_id.clone(),
            subscribe_id: sub_auto.subscribe_id,
            target_layer: Some("nonexistent".into()),
            result_sender: bad_tx,
        })
        .unwrap();
        assert!(matches!(
            bad_rx.await.unwrap(),
            Err(StreamCenterError::InvalidLayer(_))
        ));

        // 3. Switch `sub_auto` to `"l"`: must request keyframe for `"l"` and hold `"h"` until `"l"` IDR arrives!
        let (sel_tx, sel_rx) = oneshot::channel();
        tx.send(StreamCenterEvent::SelectLayer {
            stream_id: stream_id.clone(),
            subscribe_id: sub_auto.subscribe_id,
            target_layer: Some("l".into()),
            result_sender: sel_tx,
        })
        .unwrap();
        let sel_info = sel_rx.await.unwrap().unwrap();
        assert_eq!(sel_info.active_layer.as_deref(), Some("h"));
        assert_eq!(sel_info.target_layer.as_deref(), Some("l"));
        assert_eq!(sel_info.switch_count, 0);

        let ctrl = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            pub_res.control_receiver.recv(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(
            ctrl,
            StreamControl::RequestLayerKeyFrame { ref layer_id } if layer_id == "l"
        ));

        // Send non-keyframe P-frame on `"l"` + P-frame on `"h"`: `"l"` P-frame MUST NOT leak before IDR!
        pub_res
            .frame_sender
            .send(make_vframe(40, false, "l"))
            .await
            .unwrap();
        pub_res
            .frame_sender
            .send(make_vframe(40, false, "h"))
            .await
            .unwrap();
        pub_res.frame_sender.send(make_aframe(40)).await.unwrap();
        pub_res.frame_sender.send(make_aframe(50)).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        while let Ok(f) = sub_auto.media_receiver.try_recv() {
            if f.is_video() {
                assert_eq!(
                    f.video_layer(),
                    Some("h"),
                    "pending switch must stay on `h` until `l` keyframe arrives"
                );
            }
        }

        // Now send `"l"` IDR KeyFrame: `sub_auto` must receive `"l"` VideoConfig + `"l"` KeyFrame!
        pub_res
            .frame_sender
            .send(make_vframe(60, true, "l"))
            .await
            .unwrap();
        pub_res
            .frame_sender
            .send(make_vframe(60, false, "h"))
            .await
            .unwrap();
        pub_res.frame_sender.send(make_aframe(60)).await.unwrap();
        pub_res.frame_sender.send(make_aframe(80)).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;

        let mut switched_video = Vec::new();
        while let Ok(f) = sub_auto.media_receiver.try_recv() {
            if f.is_video() {
                switched_video.push((
                    f.video_layer().map(str::to_owned),
                    f.is_sequence_header(),
                    f.is_video_key_frame(),
                ));
            }
        }
        assert!(
            switched_video
                .iter()
                .any(|(l, sh, _)| l.as_deref() == Some("l") && *sh),
            "target layer VideoConfig must precede switched IDR, got {:?}",
            switched_video
        );
        assert!(
            switched_video
                .iter()
                .any(|(l, _, kf)| l.as_deref() == Some("l") && *kf),
            "target layer IDR keyframe must be delivered, got {:?}",
            switched_video
        );

        let (q_tx, q_rx) = oneshot::channel();
        tx.send(StreamCenterEvent::SelectLayer {
            stream_id: stream_id.clone(),
            subscribe_id: sub_auto.subscribe_id,
            target_layer: Some("l".into()),
            result_sender: q_tx,
        })
        .unwrap();
        let after_switch = q_rx.await.unwrap().unwrap();
        assert_eq!(after_switch.active_layer.as_deref(), Some("l"));
        assert_eq!(after_switch.switch_count, 1);

        handle.abort();
    }

    #[tokio::test]
    async fn test_run_stops_cleanly_on_shutdown_or_sender_drop_and_times_out() {
        let shutdown = CancellationToken::new();
        let mut center = StreamCenter::new().with_shutdown(shutdown.clone());
        let handle = tokio::spawn(async move { center.run().await });
        shutdown.cancel();
        let res = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("run must return promptly on cancellation")
            .unwrap();
        assert!(res.is_ok());

        // When external event senders are gone / receiver closes, run() breaks instead of busy-looping.
        let mut center_drop = StreamCenter::new();
        let (closed_tx, closed_rx) = mpsc::unbounded_channel();
        center_drop.event_receiver = closed_rx;
        drop(closed_tx);
        let drop_handle = tokio::spawn(async move { center_drop.run().await });
        let drop_res = tokio::time::timeout(Duration::from_secs(1), drop_handle)
            .await
            .expect("run() must break when event receiver closes")
            .unwrap();
        assert!(drop_res.is_ok());

        // Stalled StreamCenter event receiver triggers ControlTimeout.
        let (stalled_tx, _stalled_rx) = mpsc::unbounded_channel();
        let err = StreamCenter::describe_with_timeout(
            &stalled_tx,
            &StreamIdentifier {
                app: "live".to_owned(),
                stream_name: "stalled".to_owned(),
            },
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, StreamCenterError::ControlTimeout(_)));
    }

    #[tokio::test]
    async fn test_slow_subscriber_is_kicked_with_configured_capacity_while_healthy_continues() {
        use codec_common::audio::{
            AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
        };
        use tokio_util::bytes::Bytes;

        let mut cfg = StreamCenterConfig {
            subscriber_channel_capacity: 2,
            ..Default::default()
        };
        cfg.source_limits.mix_queue_max_audio_only = 1;
        let (hub, _layer) = ObservabilityHub::with_defaults();
        let shutdown = CancellationToken::new();
        let mut center =
            StreamCenter::with_config(cfg, hub.clone()).with_shutdown(shutdown.clone());
        let tx = center.get_event_sender();
        let handle = tokio::spawn(async move { center.run().await });

        let stream_id = StreamIdentifier {
            app: "live".to_owned(),
            stream_name: "slow_sub".to_owned(),
        };
        let pub_res =
            StreamCenter::publish(&tx, PublishProtocol::RTMP, &stream_id, &HashMap::new())
                .await
                .unwrap();
        let mut healthy_sub =
            StreamCenter::subscribe(&tx, PlayProtocol::HTTPFLV, &stream_id, &HashMap::new())
                .await
                .unwrap();
        let slow_sub =
            StreamCenter::subscribe(&tx, PlayProtocol::RTMP, &stream_id, &HashMap::new())
                .await
                .unwrap();

        let make_audio = |ts_ms: u64| MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                codec_common::FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                ts_ms * 1_000_000,
            ),
            payload: Bytes::from_static(&[0x01, 0x02]),
        };

        for ts in 0..8u64 {
            pub_res
                .frame_sender
                .send(make_audio(ts * 20))
                .await
                .unwrap();
            while healthy_sub.media_receiver.try_recv().is_ok() {}
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;

        let desc = StreamCenter::describe(&tx, &stream_id).await.unwrap();
        assert!(
            desc.subscribers.contains_key(&healthy_sub.subscribe_id),
            "healthy subscriber must remain subscribed"
        );
        assert!(
            !desc.subscribers.contains_key(&slow_sub.subscribe_id),
            "slow subscriber should be kicked once capacity=2 overflows"
        );

        shutdown.cancel();
        let _ = handle.await;
    }
}
