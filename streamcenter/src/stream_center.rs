use std::{
    backtrace::Backtrace,
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::SystemTime,
};

use codec_common::{audio::AudioConfig, video::VideoConfig};
use observability::{NodeGuard, ObservabilityHub};
use tokio::sync::{
    RwLock,
    mpsc::{self, UnboundedSender},
    oneshot,
};
use uuid::Uuid;

use crate::{
    control::StreamControl,
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        EndpointInfo, PublishResponse, StreamCenterEvent, StreamDescription, SubscribeResponse,
        SubscriberInfo,
    },
    gop::MediaFrame,
    obs::{StreamNode, StreamTopologySnapshot, play_protocol_label, publish_protocol_label},
    signal::StreamSignal,
    stream_source::{
        ParsedContext, PlayProtocol, PublishProtocol, StreamIdentifier, StreamSource,
        SubscribeHandler,
    },
};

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
    publish_start_time: SystemTime,
    obs_node: Arc<StreamNode>,
    obs_guard: NodeGuard<StreamNode>,
}

#[derive(Debug)]
pub struct StreamCenter {
    streams: HashMap<StreamIdentifier, StreamSourceHandles>,
    event_receiver: mpsc::UnboundedReceiver<StreamCenterEvent>,
    event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    obs_hub: ObservabilityHub,
}

impl StreamCenter {
    pub fn new() -> Self {
        Self::with_observability(ObservabilityHub::noop())
    }

    pub fn with_observability(obs_hub: ObservabilityHub) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            streams: HashMap::new(),
            event_receiver: rx,
            event_sender: tx,
            obs_hub,
        }
    }

    pub fn get_event_sender(&self) -> mpsc::UnboundedSender<StreamCenterEvent> {
        self.event_sender.clone()
    }

    pub async fn run(&mut self) -> StreamCenterResult<()> {
        tracing::info!("stream center is running");
        loop {
            match self.event_receiver.recv().await {
                None => {}
                Some(event) => {
                    if let Err(err) = self.process_event(event).await {
                        tracing::error!("process stream center event failed, {:?}", err);
                    }
                }
            }
        }
    }

    async fn process_event(&mut self, event: StreamCenterEvent) -> StreamCenterResult<()> {
        tracing::info!("process event: {:?}", event);
        match event {
            StreamCenterEvent::Publish {
                protocol,
                stream_id,
                endpoint,
                context,
                result_sender,
            } => {
                self.process_publish_event(protocol, stream_id, endpoint, context, result_sender)?
            }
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

        let (frame_sender, frame_receiver) = mpsc::channel(128);
        let (signal_sender, signal_receiver) = mpsc::channel(1);
        let (subscriber_control_sender, subscriber_control_receiver) = mpsc::channel(64);
        let (publisher_control_sender, publisher_control_receiver) = mpsc::channel(64);
        let data_distributer = Arc::new(RwLock::new(HashMap::new()));
        let stream_source_dynamic_info = Arc::new(RwLock::new(StreamSourceDynamicInfo {
            has_video: true,
            has_audio: true,
            video_config: None,
            audio_config: None,
        }));

        let stream_key = stream_id.to_string();
        let proto_label = publish_protocol_label(&protocol).to_owned();
        let initial_topology = StreamTopologySnapshot::build(&protocol, &endpoint, &HashMap::new());
        let mut labels = BTreeMap::new();
        labels.insert("app".to_owned(), stream_id.app.clone());
        labels.insert("stream".to_owned(), stream_id.stream_name.clone());
        labels.insert("protocol".to_owned(), proto_label.clone());

        let obs_guard = self.obs_hub.register(
            &stream_key,
            labels,
            StreamNode::new(
                stream_id.app.clone(),
                stream_id.stream_name.clone(),
                initial_topology,
            ),
        );
        let obs_node = obs_guard.arc();

        observability::gauge!("yams.streams.active", "protocol" => proto_label.clone())
            .increment(1.0);
        observability::obs_event!(
            info,
            node = %stream_key,
            stream = %stream_key,
            domain = "streamcenter",
            kind = "stream.published",
            protocol = %proto_label,
            session_id = ?endpoint.session_id,
        );

        let mut source = StreamSource::new(
            &stream_id.stream_name,
            &stream_id.app,
            protocol.clone(),
            endpoint.clone(),
            frame_receiver,
            signal_receiver,
            subscriber_control_receiver,
            publisher_control_sender,
            Arc::clone(&data_distributer),
            Arc::clone(&stream_source_dynamic_info),
            Arc::clone(&obs_node),
        );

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
                publish_start_time: source.publish_start_time,
                obs_node,
                obs_guard,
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
                let stream_key = stream_id.to_string();
                let proto_label = publish_protocol_label(&handles.publish_protocol).to_owned();
                observability::gauge!("yams.streams.active", "protocol" => proto_label.clone())
                    .decrement(1.0);
                observability::obs_event!(
                    info,
                    node = %stream_key,
                    stream = %stream_key,
                    domain = "streamcenter",
                    kind = "stream.unpublished",
                    protocol = %proto_label,
                );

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
                handles.obs_guard.close_with("unpublished");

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

        let (tx, rx) = mpsc::channel(100_000);
        let uuid = Uuid::now_v7();
        let source_has_video;
        let source_has_audio;
        let control_sender;
        let stream_key = stream_id.to_string();
        let sub_proto_label = play_protocol_label(&protocol).to_owned();
        {
            let parsed_context: ParsedContext = (&context).into();
            let stream = self.streams.get_mut(&stream_id).expect("this must exist");
            {
                let mut dist = stream.data_distributer.write().await;
                dist.insert(
                    uuid,
                    SubscribeHandler {
                        id: uuid,
                        endpoint: endpoint.clone(),
                        context,
                        play_protocol: protocol,
                        parsed_context,
                        data_sender: tx,
                        stat: Default::default(),
                    },
                );
                stream.obs_node.topology.set(StreamTopologySnapshot::build(
                    &stream.publish_protocol,
                    &stream.publisher_endpoint,
                    &dist,
                ));
            }
            let info = stream.stream_dynamic_info.read().await;
            source_has_video = info.has_video;
            source_has_audio = info.has_audio;
            control_sender = stream.subscriber_control_sender.clone();
        }

        observability::obs_event!(
            info,
            node = %stream_key,
            stream = %stream_key,
            domain = "streamcenter",
            kind = "stream.subscriber_joined",
            subscribe_id = %uuid,
            protocol = %sub_proto_label,
            session_id = ?endpoint.session_id,
        );

        result_sender
            .send(Ok(SubscribeResponse {
                subscribe_id: uuid,
                has_video: source_has_video,
                has_audio: source_has_audio,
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
        let stream_key = stream_id.to_string();
        {
            let stream = self.streams.get_mut(&stream_id).expect("this must exist");
            let mut dist = stream.data_distributer.write().await;
            let removed = dist.remove(&uuid);
            if let Some(handler) = removed {
                tracing::info!("unsubscribe done, stat: {:?}", handler.stat);
            }
            stream.obs_node.topology.set(StreamTopologySnapshot::build(
                &stream.publish_protocol,
                &stream.publisher_endpoint,
                &dist,
            ));
        }

        observability::obs_event!(
            info,
            node = %stream_key,
            stream = %stream_key,
            domain = "streamcenter",
            kind = "stream.subscriber_left",
            subscribe_id = %uuid,
        );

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

        match rx.await {
            Err(_err) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying to receive publish result");
                Err(StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                })
            }
            Ok(Err(err)) => {
                let _ = span.enter();
                tracing::error!("publish to stream center failed: {}", err);
                Err(err)
            }
            Ok(Ok(sender)) => {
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

        match rx.await {
            Err(_err) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying to received unpublish result");
                Err(StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                })
            }
            Ok(Err(err)) => {
                let _ = span.enter();
                tracing::error!("stream unpublish from stream center failed: {}", err);
                Err(err)
            }
            Ok(Ok(())) => {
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
        match rx.await {
            Err(_err) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying receive subscribe event");
                Err(StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                })
            }
            Ok(Err(err)) => {
                let _ = span.enter();
                tracing::error!("subscribe from stream center failed: {}", err);
                Err(err)
            }
            Ok(Ok(response)) => {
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
        match rx.await {
            Err(_err) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying to receive unsubscribe result");
                Err(StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                })
            }
            Ok(Err(err)) => {
                let _ = span.enter();
                tracing::error!("unsubscribe from stream center failed: {}", err);
                Err(err)
            }
            Ok(Ok(())) => {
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
        match rx.await {
            Err(_err) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying to receive describe result");
                Err(StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                })
            }
            Ok(Err(err)) => {
                let _ = span.enter();
                tracing::error!("describe from stream center failed: {}", err);
                Err(err)
            }
            Ok(Ok(res)) => {
                let _ = span.enter();
                tracing::info!("describe from stream center success: {:?}", res);
                Ok(res)
            }
        }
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
}
