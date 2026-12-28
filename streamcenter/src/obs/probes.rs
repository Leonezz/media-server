use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use media_core::delivery::DeliveryError;
use observability::{NodeGuard, ObservabilityHub, VideoProgress};
use stream_types::{EndpointInfo, StreamIdentifier, SubscriptionId};
use yams_diagnostics::FailureCount;

use crate::{
    gop::{GopQueue, MediaFrame},
    metadata::StreamMetadata,
    mix_queue::MixQueue,
    stream_source::{FrameDrop, PlayProtocol, PublishProtocol, SubscribeHandler},
};

use super::{
    models::{
        AudioConfigSnapshot, GopSyncSnapshot, MetadataSnapshot, StreamTopologySnapshot,
        VideoConfigSnapshot, play_protocol_label, publish_protocol_label,
    },
    node::StreamNode,
};

const OBS_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

fn eviction_reason(error: DeliveryError) -> &'static str {
    match error {
        DeliveryError::FrameTooLarge => "frame_too_large",
        DeliveryError::RecoveryTimeout => "recovery_timeout",
        DeliveryError::Overloaded => "overloaded",
        DeliveryError::MissingVideoDependency => "missing_video_dependency",
    }
}

/// Domain probe owned by `StreamCenter` for a published stream's lifecycle.
#[derive(Debug)]
pub struct StreamCenterObs {
    stream_key: String,
    publish_protocol: PublishProtocol,
    session_id: Option<String>,
    guard: Option<NodeGuard<StreamNode>>,
}

impl StreamCenterObs {
    pub fn register(
        hub: &ObservabilityHub,
        stream_id: &StreamIdentifier,
        protocol: &PublishProtocol,
        endpoint: &EndpointInfo,
    ) -> (Self, StreamSourceObs) {
        let stream_key = stream_id.to_string();
        let proto_label = publish_protocol_label(protocol).into_owned();
        let initial_topology = StreamTopologySnapshot::build(protocol, endpoint, &HashMap::new());
        let mut labels = BTreeMap::new();
        labels.insert("app".to_owned(), stream_id.app().to_owned());
        labels.insert("stream".to_owned(), stream_id.stream_name().to_owned());
        labels.insert("protocol".to_owned(), proto_label.clone());

        let guard = hub.register(
            &stream_key,
            labels,
            StreamNode::new(
                stream_id.app().to_owned(),
                stream_id.stream_name().to_owned(),
                initial_topology,
            ),
        );
        let node = guard.arc();

        let mut source_obs =
            StreamSourceObs::new(node, stream_key.clone(), protocol.clone(), endpoint.clone());
        source_obs.events = guard.events();
        let center_obs = Self {
            stream_key,
            publish_protocol: protocol.clone(),
            session_id: endpoint.session_id.clone(),
            guard: Some(guard),
        };
        (center_obs, source_obs)
    }

    pub(crate) fn on_published(&self, id: stream_types::PublicationId) {
        let Some(guard) = self.guard.as_ref().filter(|g| g.events().enabled()) else {
            return;
        };
        guard.publication_id.set(id.to_string());
        let protocol = publish_protocol_label(&self.publish_protocol).into_owned();
        observability::obs_on_close!(
            guard,
            "streamcenter",
            "stream.unpublished",
            publication_id = id.to_string(),
            stream = self.stream_key,
            protocol = protocol
        );
        observability::gauge!("yams_streams_active","protocol"=>protocol.clone()).increment(1.0);
        observability::obs_event!(
            guard.events(),
            Info,
            "streamcenter",
            "stream.published",
            stream = self.stream_key,
            protocol = protocol,
            publication_id = id.to_string(),
            session_id = self.session_id
        );
    }

    pub fn close(mut self, reason: &str) {
        self.finish(reason);
    }

    fn finish(&mut self, reason: &str) {
        let Some(guard) = self.guard.take() else {
            return;
        };
        if guard.publication_id.get_cloned().is_none() {
            return;
        };
        let proto_label = publish_protocol_label(&self.publish_protocol).into_owned();
        observability::gauge!("yams_streams_active", "protocol" => proto_label.clone())
            .decrement(1.0);
        if reason != "center_dropped" {
            guard.close_with(reason);
        }
    }
}

impl Drop for StreamCenterObs {
    fn drop(&mut self) {
        self.finish("center_dropped");
    }
}

/// Domain probe owned by `StreamSource` for frame ingestion, codec config updates,
/// GOP/A-V sync sampling, and fan-out telemetry.
#[derive(Debug)]
pub struct StreamSourceObs {
    pub(crate) publication_trace: observability::PublicationTrace,
    pub(crate) events: observability::EventSink,
    node: Arc<StreamNode>,
    stream_key: String,
    publish_protocol: PublishProtocol,
    publisher_endpoint: EndpointInfo,
    started_at: Instant,
    first_video_seen: bool,
    first_keyframe_seen: bool,
    first_audio_seen: bool,
    video_config_updates: u64,
    audio_config_updates: u64,
    last_keyframe_at: Option<Instant>,
    video_progress: VideoProgress,
    non_keyframe_drops: FailureCount,
    invalid_layer_drops: FailureCount,
    layer_limit_drops: FailureCount,
    prev_sync_adj_total: u64,
    kf_requests_forwarded: u64,
    kf_requests_throttled: u64,
    ingest_queue_peak: usize,
    mix_queue_peak: usize,
    last_topology_sample: Instant,
}

impl StreamSourceObs {
    pub(crate) fn on_subscriber_joined(
        &self,
        uuid: SubscriptionId,
        protocol: &PlayProtocol,
        endpoint: &EndpointInfo,
        subs: &HashMap<SubscriptionId, SubscribeHandler>,
    ) {
        self.refresh_topology(subs);
        let sub_proto_label = play_protocol_label(protocol);
        observability::obs_event!(
            self.events,
            Info,
            "streamcenter",
            "stream.subscriber_joined",
            node = (self.stream_key).to_string(),
            stream = (self.stream_key).to_string(),
            subscribe_id = (uuid).to_string(),
            protocol = (sub_proto_label).into_owned(),
            session_id = endpoint.session_id,
        );
    }

    pub(crate) fn on_subscriber_left(
        &self,
        uuid: SubscriptionId,
        subs: &HashMap<SubscriptionId, SubscribeHandler>,
    ) {
        self.refresh_topology(subs);
        self.emit_subscriber_left(uuid);
    }

    pub(crate) fn emit_subscriber_left(&self, uuid: SubscriptionId) {
        observability::obs_event!(
            self.events,
            Info,
            "streamcenter",
            "stream.subscriber_left",
            node = (self.stream_key).to_string(),
            stream = (self.stream_key).to_string(),
            subscribe_id = (uuid).to_string(),
        );
    }

    pub(crate) fn on_subscriber_kicked(
        &self,
        uuid: SubscriptionId,
        protocol: &PlayProtocol,
        session_id: Option<&str>,
        error: DeliveryError,
    ) {
        let reason = eviction_reason(error);
        observability::counter!(
            "yams.streamcenter.subscribers_kicked_total",
            "reason" => reason
        )
        .increment(1);
        let sub_proto_label = play_protocol_label(protocol);
        observability::obs_event!(
            self.events,
            Warn,
            "streamcenter",
            "stream.subscriber_kicked",
            node = (self.stream_key).to_string(),
            stream = (self.stream_key).to_string(),
            subscribe_id = (uuid).to_string(),
            protocol = sub_proto_label,
            session_id = session_id,
            reason = reason,
        );
    }

    pub fn new(
        node: Arc<StreamNode>,
        stream_key: String,
        publish_protocol: PublishProtocol,
        publisher_endpoint: EndpointInfo,
    ) -> Self {
        let now = tokio::time::Instant::now().into_std();
        Self {
            publication_trace: Default::default(),
            events: Default::default(),
            node,
            stream_key,
            publish_protocol,
            publisher_endpoint,
            started_at: now,
            first_video_seen: false,
            first_keyframe_seen: false,
            first_audio_seen: false,
            video_config_updates: 0,
            audio_config_updates: 0,
            last_keyframe_at: None,
            video_progress: VideoProgress::default(),
            non_keyframe_drops: FailureCount::default(),
            invalid_layer_drops: FailureCount::default(),
            layer_limit_drops: FailureCount::default(),
            prev_sync_adj_total: 0,
            kf_requests_forwarded: 0,
            kf_requests_throttled: 0,
            ingest_queue_peak: 0,
            mix_queue_peak: 0,
            last_topology_sample: now,
        }
    }

    pub fn on_mix_queue_dump(&mut self, mix_queue: &MixQueue) {
        let (adj_v, adj_a) = mix_queue.sync_adjustments();
        let total = adj_v + adj_a;
        if total > self.prev_sync_adj_total {
            let delta = total - self.prev_sync_adj_total;
            self.prev_sync_adj_total = total;
            observability::counter!("yams.streamcenter.av_sync_releases_total").increment(delta);
            observability::obs_event!(
                self.events,
                Warn,
                "streamcenter",
                "stream.av_sync_adjusted",
                node = (self.stream_key).to_string(),
                stream = (self.stream_key).to_string(),
                video_adjustments = adj_v,
                audio_adjustments = adj_a,
            );
        }
    }

    pub fn on_keyframe_request(&mut self, throttled: bool) {
        if throttled {
            self.kf_requests_throttled += 1;
        } else {
            self.kf_requests_forwarded += 1;
        }
        observability::obs_event!(
            self.events,
            Info,
            "streamcenter",
            "stream.keyframe_requested",
            node = (self.stream_key).to_string(),
            stream = (self.stream_key).to_string(),
            throttled = throttled,
        );
    }

    pub fn on_frame_arrived(&mut self, frame: &MediaFrame, now: Instant) {
        match frame {
            MediaFrame::AudioConfig { config, .. } => {
                self.audio_config_updates += 1;
                let snap =
                    AudioConfigSnapshot::from_audio_config(config, self.audio_config_updates);
                observability::obs_event!(
                    self.events,
                    Info,
                    "streamcenter",
                    "stream.audio_config_updated",
                    node = (self.stream_key).to_string(),
                    stream = (self.stream_key).to_string(),
                    codec = (snap.codec).to_string(),
                    sample_rate = snap.sample_rate as u64,
                    channels = snap.channels as u64,
                    updates = self.audio_config_updates,
                );
                self.node.audio_config.set(snap);
            }
            MediaFrame::VideoConfig { config, .. } => {
                self.video_config_updates += 1;
                let snap =
                    VideoConfigSnapshot::from_video_config(config, self.video_config_updates);
                observability::obs_event!(
                    self.events,
                    Info,
                    "streamcenter",
                    "stream.video_config_updated",
                    node = (self.stream_key).to_string(),
                    stream = (self.stream_key).to_string(),
                    codec = (snap.codec).to_string(),
                    profile = (snap.profile_name).to_string(),
                    width = snap.width,
                    height = snap.height,
                    updates = self.video_config_updates,
                );
                self.node.video_config.set(snap);
            }
            MediaFrame::Metadata { metadata, .. } => {
                self.node
                    .metadata
                    .set(MetadataSnapshot::from(metadata.as_ref()));
            }
            MediaFrame::Video { .. } => {
                let Some(sample) = frame.coded_video_timing() else {
                    return;
                };
                self.node.video_fps.add_at(1, now);
                self.node
                    .video_bytes
                    .add_at(frame.payload_bytes_len() as u64, now);
                let is_kf = sample.keyframe;
                self.video_progress
                    .observe_at(now, sample.dts_ns, is_kf, &self.node.ingest_stall);
                let elapsed_ms =
                    (now.saturating_duration_since(self.started_at).as_secs_f64() * 1000.0 * 10.0)
                        .round()
                        / 10.0;
                if !self.first_video_seen {
                    self.first_video_seen = true;
                    self.node.first_video_frame_ms.set(elapsed_ms);
                    observability::obs_event!(
                        self.events,
                        Info,
                        "streamcenter",
                        "stream.first_video_frame",
                        node = (self.stream_key).to_string(),
                        stream = (self.stream_key).to_string(),
                        elapsed_ms = elapsed_ms,
                        keyframe = is_kf,
                    );
                    if let Some(ref sid) = self.publisher_endpoint.session_id {
                        observability::obs_event!(
                            self.events,
                            Info,
                            "media",
                            "session.first_video_frame",
                            session_id = (sid).to_string(),
                            stream = (self.stream_key).to_string(),
                            role = "publish",
                            elapsed_ms = elapsed_ms,
                            keyframe = is_kf,
                        );
                    }
                }
                if is_kf {
                    if !self.first_keyframe_seen {
                        self.first_keyframe_seen = true;
                        self.node.first_keyframe_ms.set(elapsed_ms);
                    }
                    self.last_keyframe_at = Some(now);
                }
            }
            MediaFrame::Audio { .. } => {
                self.node.audio_fps.add_at(1, now);
                self.node
                    .audio_bytes
                    .add_at(frame.payload_bytes_len() as u64, now);
                if !self.first_audio_seen {
                    self.first_audio_seen = true;
                    let elapsed_ms = (now.saturating_duration_since(self.started_at).as_secs_f64()
                        * 1000.0
                        * 10.0)
                        .round()
                        / 10.0;
                    self.node.first_audio_frame_ms.set(elapsed_ms);
                    observability::obs_event!(
                        self.events,
                        Info,
                        "streamcenter",
                        "stream.first_audio_frame",
                        node = (self.stream_key).to_string(),
                        stream = (self.stream_key).to_string(),
                        elapsed_ms = elapsed_ms,
                    );
                    if let Some(ref sid) = self.publisher_endpoint.session_id {
                        observability::obs_event!(
                            self.events,
                            Info,
                            "media",
                            "session.first_audio_frame",
                            session_id = (sid).to_string(),
                            stream = (self.stream_key).to_string(),
                            role = "publish",
                            elapsed_ms = elapsed_ms,
                        );
                    }
                }
            }
        }
    }

    /// Count every rejection, sampling each cause independently per publication.
    /// Cache eviction alone does not interrupt decoding or count as packet loss.
    pub(crate) fn on_frame_dropped(&mut self, drop: FrameDrop, sequence: u64) {
        let (reason, count) = match drop {
            FrameDrop::BeforeKeyframe => ("not_keyframe", self.non_keyframe_drops.record()),
            FrameDrop::InvalidLayer { .. } => ("invalid_layer", self.invalid_layer_drops.record()),
            FrameDrop::LayerLimit { .. } => ("layer_limit", self.layer_limit_drops.record()),
        };
        observability::counter!(
            "yams.streamcenter.frames_dropped_total",
            "reason" => reason
        )
        .increment(1);
        let Some(total) = count else { return };
        match drop {
            FrameDrop::BeforeKeyframe => observability::obs_event!(
                self.events,
                Warn,
                "streamcenter",
                "stream.non_keyframe_dropped",
                stream = self.stream_key,
                sequence = sequence,
                dropped_total = total,
            ),
            FrameDrop::InvalidLayer { bytes, .. } => observability::obs_event!(
                self.events,
                Warn,
                "streamcenter",
                "stream.invalid_layer_dropped",
                stream = self.stream_key,
                sequence = sequence,
                dropped_total = total,
                rid_bytes = bytes,
            ),
            FrameDrop::LayerLimit { limit } => observability::obs_event!(
                self.events,
                Warn,
                "streamcenter",
                "stream.layer_limit_dropped",
                stream = self.stream_key,
                sequence = sequence,
                dropped_total = total,
                limit = limit,
            ),
        }
    }

    pub fn on_gop_cache_updated(
        &mut self,
        gop_cache: &GopQueue,
        mix_queue: &MixQueue,
        ingest_queue_len: usize,
        ingest_queue_capacity: usize,
        sub_max_backlog: impl FnOnce() -> usize,
        now: Instant,
    ) {
        if !self.events.enabled() {
            return;
        }
        if ingest_queue_len > self.ingest_queue_peak {
            self.ingest_queue_peak = ingest_queue_len;
        }
        let cur_mix_len = mix_queue.len();
        if cur_mix_len > self.mix_queue_peak {
            self.mix_queue_peak = cur_mix_len;
        }
        let last_kf = self.last_keyframe_at;
        let kf_fwd = self.kf_requests_forwarded;
        let kf_thr = self.kf_requests_throttled;
        let in_peak = self.ingest_queue_peak;
        let mix_peak = self.mix_queue_peak;
        self.node
            .gop_and_sync
            .sample_at(now, OBS_SAMPLE_INTERVAL, || {
                let (adj_v, adj_a) = mix_queue.sync_adjustments();
                GopSyncSnapshot {
                    cached_gops: gop_cache.get_gops_cnt(),
                    buffered_video_frames: gop_cache.get_video_frame_cnt(),
                    buffered_audio_frames: gop_cache.get_audio_frame_cnt(),
                    current_gop_duration_ms: gop_cache.current_gop_duration_ms(),
                    last_keyframe_ms_ago: last_kf
                        .map(|t| now.saturating_duration_since(t).as_millis() as u64),
                    av_skew_ms: mix_queue.current_av_skew_ms(),
                    mix_queue_len: cur_mix_len,
                    mix_queue_peak: mix_peak,
                    ingest_queue_len,
                    ingest_queue_capacity,
                    ingest_queue_peak: in_peak,
                    subscriber_queue_max_backlog: sub_max_backlog(),
                    av_sync_adjustments_video: adj_v,
                    av_sync_adjustments_audio: adj_a,
                    non_keyframe_drops: self.non_keyframe_drops.total(),
                    keyframe_requests_forwarded: kf_fwd,
                    keyframe_requests_throttled: kf_thr,
                }
            });
    }

    pub fn on_synthesized_metadata(&self, metadata: &StreamMetadata) {
        self.node.metadata.set(MetadataSnapshot::from(metadata));
    }

    #[inline]
    pub fn on_subscriber_send_fail() {
        observability::counter!(
            "yams.streamcenter.frames_dropped_total",
            "reason" => "send_fail"
        )
        .increment(1);
    }

    #[inline]
    pub fn should_refresh_topology(&mut self, now: Instant, force: bool) -> bool {
        if !self.events.enabled() {
            return false;
        }
        if force || now.saturating_duration_since(self.last_topology_sample) >= OBS_SAMPLE_INTERVAL
        {
            self.last_topology_sample = now;
            true
        } else {
            false
        }
    }

    pub(crate) fn refresh_topology(&self, subs: &HashMap<SubscriptionId, SubscribeHandler>) {
        self.node.topology.set(StreamTopologySnapshot::build(
            &self.publish_protocol,
            &self.publisher_endpoint,
            subs,
        ));
    }
}
