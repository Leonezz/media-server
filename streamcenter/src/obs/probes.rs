use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use observability::{NodeGuard, ObservabilityHub};
use uuid::Uuid;

use crate::{
    events::EndpointInfo,
    gop::{GopQueue, MediaFrame},
    metadata::StreamMetadata,
    mix_queue::MixQueue,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier, SubscribeHandler},
};

use super::{
    models::{
        AudioConfigSnapshot, GopSyncSnapshot, MetadataSnapshot, StreamTopologySnapshot,
        VideoConfigSnapshot, play_protocol_label, publish_protocol_label,
    },
    node::StreamNode,
};

const OBS_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

/// Domain probe owned by `StreamCenter` for a published stream's lifecycle and subscriber topology.
#[derive(Debug)]
pub struct StreamCenterObs {
    stream_key: String,
    publish_protocol: PublishProtocol,
    publisher_endpoint: EndpointInfo,
    node: Arc<StreamNode>,
    guard: NodeGuard<StreamNode>,
}

impl StreamCenterObs {
    pub fn register(
        hub: &ObservabilityHub,
        stream_id: &StreamIdentifier,
        protocol: &PublishProtocol,
        endpoint: &EndpointInfo,
    ) -> (Self, StreamSourceObs) {
        let stream_key = stream_id.to_string();
        let proto_label = publish_protocol_label(protocol).to_owned();
        let initial_topology = StreamTopologySnapshot::build(protocol, endpoint, &HashMap::new());
        let mut labels = BTreeMap::new();
        labels.insert("app".to_owned(), stream_id.app.clone());
        labels.insert("stream".to_owned(), stream_id.stream_name.clone());
        labels.insert("protocol".to_owned(), proto_label.clone());

        let guard = hub.register(
            &stream_key,
            labels,
            StreamNode::new(
                stream_id.app.clone(),
                stream_id.stream_name.clone(),
                initial_topology,
            ),
        );
        let node = guard.arc();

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

        let source_obs = StreamSourceObs::new(
            Arc::clone(&node),
            stream_key.clone(),
            protocol.clone(),
            endpoint.clone(),
        );
        let center_obs = Self {
            stream_key,
            publish_protocol: protocol.clone(),
            publisher_endpoint: endpoint.clone(),
            node,
            guard,
        };
        (center_obs, source_obs)
    }

    pub fn on_subscriber_joined(
        &self,
        uuid: Uuid,
        protocol: &PlayProtocol,
        endpoint: &EndpointInfo,
        subs: &HashMap<Uuid, SubscribeHandler>,
    ) {
        self.node.topology.set(StreamTopologySnapshot::build(
            &self.publish_protocol,
            &self.publisher_endpoint,
            subs,
        ));
        let sub_proto_label = play_protocol_label(protocol);
        observability::obs_event!(
            info,
            node = %self.stream_key,
            stream = %self.stream_key,
            domain = "streamcenter",
            kind = "stream.subscriber_joined",
            subscribe_id = %uuid,
            protocol = %sub_proto_label,
            session_id = ?endpoint.session_id,
        );
    }

    pub fn on_subscriber_left(&self, uuid: Uuid, subs: &HashMap<Uuid, SubscribeHandler>) {
        self.node.topology.set(StreamTopologySnapshot::build(
            &self.publish_protocol,
            &self.publisher_endpoint,
            subs,
        ));
        observability::obs_event!(
            info,
            node = %self.stream_key,
            stream = %self.stream_key,
            domain = "streamcenter",
            kind = "stream.subscriber_left",
            subscribe_id = %uuid,
        );
    }

    pub fn close(self, reason: &str) {
        let proto_label = publish_protocol_label(&self.publish_protocol).to_owned();
        observability::gauge!("yams.streams.active", "protocol" => proto_label.clone())
            .decrement(1.0);
        observability::obs_event!(
            info,
            node = %self.stream_key,
            stream = %self.stream_key,
            domain = "streamcenter",
            kind = "stream.unpublished",
            protocol = %proto_label,
        );
        self.guard.close_with(reason);
    }
}

/// Domain probe owned by `StreamSource` for frame ingestion, codec config updates,
/// GOP/A-V sync sampling, and fan-out telemetry.
#[derive(Debug)]
pub struct StreamSourceObs {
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
    stall_threshold_ms: u64,
    prev_non_kf_drops: u64,
    prev_sync_adj_total: u64,
    kf_requests_forwarded: u64,
    kf_requests_throttled: u64,
    ingest_queue_peak: usize,
    mix_queue_peak: usize,
    last_topology_sample: Instant,
}

impl StreamSourceObs {
    pub fn new(
        node: Arc<StreamNode>,
        stream_key: String,
        publish_protocol: PublishProtocol,
        publisher_endpoint: EndpointInfo,
    ) -> Self {
        let now = Instant::now();
        Self {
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
            stall_threshold_ms: 200,
            prev_non_kf_drops: 0,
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
            observability::counter!(
                "yams.streamcenter.frames_dropped_total",
                "reason" => "av_sync"
            )
            .increment(delta);
            observability::obs_event!(
                warn,
                node = %self.stream_key,
                stream = %self.stream_key,
                domain = "streamcenter",
                kind = "stream.av_sync_adjusted",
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
            info,
            node = %self.stream_key,
            stream = %self.stream_key,
            domain = "streamcenter",
            kind = "stream.keyframe_requested",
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
                    info,
                    node = %self.stream_key,
                    stream = %self.stream_key,
                    domain = "streamcenter",
                    kind = "stream.audio_config_updated",
                    codec = %snap.codec,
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
                if let Some(fps) = snap.fps_from_sps
                    && fps > 1.0
                {
                    self.stall_threshold_ms = ((3000.0 / fps).round() as u64).clamp(150, 1000);
                }
                observability::obs_event!(
                    info,
                    node = %self.stream_key,
                    stream = %self.stream_key,
                    domain = "streamcenter",
                    kind = "stream.video_config_updated",
                    codec = %snap.codec,
                    profile = %snap.profile_name,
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
                self.node.video_fps.add_at(1, now);
                self.node
                    .video_bytes
                    .add_at(frame.payload_bytes_len() as u64, now);
                self.node.ingest_stall.beat_at(now, self.stall_threshold_ms);
                let is_kf = frame.is_video_key_frame();
                let elapsed_ms =
                    (now.saturating_duration_since(self.started_at).as_secs_f64() * 1000.0 * 10.0)
                        .round()
                        / 10.0;
                if !self.first_video_seen {
                    self.first_video_seen = true;
                    self.node.first_video_frame_ms.set(elapsed_ms);
                    observability::obs_event!(
                        info,
                        node = %self.stream_key,
                        stream = %self.stream_key,
                        domain = "streamcenter",
                        kind = "stream.first_video_frame",
                        elapsed_ms = elapsed_ms,
                        keyframe = is_kf,
                    );
                    if let Some(ref sid) = self.publisher_endpoint.session_id {
                        observability::obs_event!(
                            info,
                            node = %sid,
                            stream = %self.stream_key,
                            domain = "media",
                            kind = "session.first_video_frame",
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
                        info,
                        node = %self.stream_key,
                        stream = %self.stream_key,
                        domain = "streamcenter",
                        kind = "stream.first_audio_frame",
                        elapsed_ms = elapsed_ms,
                    );
                    if let Some(ref sid) = self.publisher_endpoint.session_id {
                        observability::obs_event!(
                            info,
                            node = %sid,
                            stream = %self.stream_key,
                            domain = "media",
                            kind = "session.first_audio_frame",
                            role = "publish",
                            elapsed_ms = elapsed_ms,
                        );
                    }
                }
            }
        }
    }

    pub fn on_gop_cache_updated(
        &mut self,
        gop_cache: &GopQueue,
        mix_queue: &MixQueue,
        ingest_queue_len: usize,
        ingest_queue_capacity: usize,
        sub_max_backlog: usize,
        now: Instant,
    ) {
        if ingest_queue_len > self.ingest_queue_peak {
            self.ingest_queue_peak = ingest_queue_len;
        }
        let cur_mix_len = mix_queue.len();
        if cur_mix_len > self.mix_queue_peak {
            self.mix_queue_peak = cur_mix_len;
        }
        let cur_non_kf_drops = gop_cache.get_non_keyframe_drops_cnt();
        if cur_non_kf_drops > self.prev_non_kf_drops {
            let delta = cur_non_kf_drops - self.prev_non_kf_drops;
            self.prev_non_kf_drops = cur_non_kf_drops;
            observability::counter!(
                "yams.streamcenter.frames_dropped_total",
                "reason" => "not_keyframe"
            )
            .increment(delta);
            observability::obs_event!(
                warn,
                node = %self.stream_key,
                stream = %self.stream_key,
                domain = "streamcenter",
                kind = "stream.non_keyframe_dropped",
                dropped_total = cur_non_kf_drops,
            );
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
                    buffered_audio_frames: gop_cache.get_audio_frame_cut(),
                    current_gop_duration_ms: gop_cache.current_gop_duration_ms(),
                    last_keyframe_ms_ago: last_kf
                        .map(|t| now.saturating_duration_since(t).as_millis() as u64),
                    av_skew_ms: mix_queue.current_av_skew_ms(),
                    mix_queue_len: cur_mix_len,
                    mix_queue_peak: mix_peak,
                    ingest_queue_len,
                    ingest_queue_capacity,
                    ingest_queue_peak: in_peak,
                    subscriber_queue_max_backlog: sub_max_backlog,
                    av_sync_adjustments_video: adj_v,
                    av_sync_adjustments_audio: adj_a,
                    non_keyframe_drops: gop_cache.get_non_keyframe_drops_cnt(),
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
        if force || now.duration_since(self.last_topology_sample) >= OBS_SAMPLE_INTERVAL {
            self.last_topology_sample = now;
            true
        } else {
            false
        }
    }

    pub fn refresh_topology(&self, subs: &HashMap<Uuid, SubscribeHandler>) {
        self.node.topology.set(StreamTopologySnapshot::build(
            &self.publish_protocol,
            &self.publisher_endpoint,
            subs,
        ));
    }
}
