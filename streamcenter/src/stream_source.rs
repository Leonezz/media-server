use std::{
    cmp::{max, min},
    collections::HashMap,
    fmt,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use codec_common::video::{H264VideoConfig, VideoCodecCommon};
use tokio::sync::{RwLock, mpsc};
use tracing::trace_span;
use utils::traits::buffer::GenericSequencer;
use uuid::Uuid;

use crate::{
    control::StreamControl,
    errors::StreamCenterResult,
    events::EndpointInfo,
    gop::{GopQueue, MediaFrame},
    metadata::StreamMetadata,
    mix_queue::MixQueue,
    obs::{
        AudioConfigSnapshot, GopSyncSnapshot, MetadataSnapshot, StreamNode, StreamTopologySnapshot,
        VideoConfigSnapshot,
    },
    signal::StreamSignal,
    stream_center::StreamSourceDynamicInfo,
};

const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_millis(500);
const OBS_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, PartialEq, Eq)]
enum StreamStatus {
    NotStarted,
    Running,
    Stopped,
}

#[derive(Debug, Hash, Clone, PartialEq, Eq)]
pub enum PublishProtocol {
    RTMP,
    RTSP,
    WebRTC,
    Custom(String),
}

#[derive(Debug, Hash, Clone, PartialEq, Eq)]
pub enum PlayProtocol {
    RTMP,
    HTTPFLV,
    RTSP,
    WebRTC,
    Custom(String),
}

#[derive(Debug, Hash, Clone, PartialEq, Eq)]
pub struct StreamIdentifier {
    pub stream_name: String,
    pub app: String,
}

impl fmt::Display for StreamIdentifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.app, self.stream_name)
    }
}

#[derive(Debug, Clone)]
pub enum ConsumeGopCache {
    None,
    All,
    GopCount(u64),
}

#[derive(Debug, Default, Clone)]
pub struct PlayStat {
    pub video_sh_sent: bool,
    pub audio_sh_sent: bool,
    pub first_key_frame_sent: bool,
    pub video_frames_sent: u64,
    pub audio_frames_sent: u64,
    pub script_frames_sent: u64,

    pub video_frame_send_fail_cnt: u64,
    pub audio_frame_send_fail_cnt: u64,
    pub script_frame_send_fail_cnt: u64,
}

#[derive(Debug)]
pub struct SubscribeHandler {
    pub id: Uuid,
    pub endpoint: EndpointInfo,
    pub context: HashMap<String, String>,
    pub parsed_context: ParsedContext,
    pub data_sender: mpsc::Sender<MediaFrame>,
    pub stat: PlayStat,
    pub play_protocol: PlayProtocol,
}

#[derive(Debug, Clone)]
pub struct ParsedContext {
    // videoOnly
    pub video_only: bool,
    // audioOnly
    pub audio_only: bool,
    // backtrackGopCnt
    pub backtrack_gop_cnt: ConsumeGopCache,
}

impl From<&HashMap<String, String>> for ParsedContext {
    fn from(value: &HashMap<String, String>) -> Self {
        Self {
            video_only: value.contains_key("videoOnly"),
            audio_only: value.contains_key("audioOnly"),
            backtrack_gop_cnt: value.get("backtraceGopCnt").map_or_else(
                || ConsumeGopCache::GopCount(1),
                |s| ConsumeGopCache::GopCount(s.parse().unwrap_or(0)),
            ),
        }
    }
}

#[derive(Debug)]
pub struct StreamSource {
    pub(crate) identifier: StreamIdentifier,
    pub(crate) publish_protocol: PublishProtocol,
    pub(crate) publisher_endpoint: EndpointInfo,
    pub(crate) publish_start_time: SystemTime,

    data_receiver: mpsc::Receiver<MediaFrame>,
    data_distributer: Arc<RwLock<HashMap<Uuid, SubscribeHandler>>>,
    stream_dynamic_info: Arc<RwLock<StreamSourceDynamicInfo>>,
    status: StreamStatus,
    signal_receiver: mpsc::Receiver<StreamSignal>,
    subscriber_control_receiver: mpsc::Receiver<StreamControl>,
    publisher_control_sender: mpsc::Sender<StreamControl>,
    last_keyframe_request: Option<Instant>,
    gop_cache: GopQueue,
    mix_queue: MixQueue,

    // Observability state
    obs: Arc<StreamNode>,
    stream_key: String,
    video_config_updates: u64,
    audio_config_updates: u64,
    last_keyframe_at: Option<Instant>,
    stall_threshold_ms: u64,
    prev_non_kf_drops: u64,
    prev_sync_adj_total: u64,
    kf_requests_forwarded: u64,
    kf_requests_throttled: u64,
    last_topology_sample: Instant,
}

impl StreamSource {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        stream_name: &str,
        app: &str,
        publish_protocol: PublishProtocol,
        publisher_endpoint: EndpointInfo,
        data_receiver: mpsc::Receiver<MediaFrame>,
        signal_receiver: mpsc::Receiver<StreamSignal>,
        subscriber_control_receiver: mpsc::Receiver<StreamControl>,
        publisher_control_sender: mpsc::Sender<StreamControl>,
        data_distributer: Arc<RwLock<HashMap<Uuid, SubscribeHandler>>>,
        stream_dynamic_info: Arc<RwLock<StreamSourceDynamicInfo>>,
        obs: Arc<StreamNode>,
    ) -> Self {
        let identifier = StreamIdentifier {
            stream_name: stream_name.to_string(),
            app: app.to_string(),
        };
        let stream_key = identifier.to_string();
        Self {
            identifier,
            publish_protocol,
            publisher_endpoint,
            publish_start_time: SystemTime::now(),
            data_receiver,
            data_distributer,
            stream_dynamic_info,
            gop_cache: GopQueue::new(6_0000, 8000),
            status: StreamStatus::NotStarted,
            signal_receiver,
            subscriber_control_receiver,
            publisher_control_sender,
            last_keyframe_request: None,
            mix_queue: MixQueue::new(200, 50)
                .with_drain_timeout(Duration::from_millis(500))
                .with_av_sync_tolerance(Duration::from_millis(80)),
            obs,
            stream_key,
            video_config_updates: 0,
            audio_config_updates: 0,
            last_keyframe_at: None,
            stall_threshold_ms: 200,
            prev_non_kf_drops: 0,
            prev_sync_adj_total: 0,
            kf_requests_forwarded: 0,
            kf_requests_throttled: 0,
            last_topology_sample: Instant::now(),
        }
    }

    pub async fn run(&mut self) -> StreamCenterResult<()> {
        if self.status == StreamStatus::Running {
            return Ok(());
        }
        self.status = StreamStatus::Running;
        tracing::info!("stream is running, stream id: {:?}", self.identifier);
        loop {
            tokio::select! {
                signal = self.signal_receiver.recv() => {
                    match signal {
                        Some(StreamSignal::Stop) | None => {
                            self.status = StreamStatus::Stopped;
                            return Ok(());
                        }
                    }
                }
                Some(control) = self.subscriber_control_receiver.recv() => {
                    self.on_subscriber_control(control);
                }
                frame = self.data_receiver.recv() => {
                    match frame {
                        None => {
                            self.status = StreamStatus::Stopped;
                            return Ok(());
                        }
                        Some(frame) => {
                            if (frame.is_video() || frame.is_audio()) && !frame.is_sequence_header() {
                                let _ = self.mix_queue.enqueue(frame).inspect_err(|err| {
                                    tracing::error!("enqueue frame to mix queue failed: {:?}", err);
                                });

                                let dumped = self.mix_queue.try_dump();
                                self.observe_mix_queue_adjustments();
                                for frame in dumped {
                                    if let Err(err) = self.on_media_frame(frame).await {
                                        tracing::error!("on media frame failed: {:?}", err);
                                        return Err(err);
                                    }
                                }
                            } else if let Err(err) = self.on_media_frame(frame).await {
                                tracing::error!("on media frame failed: {:?}", err);
                                return Err(err);
                            }
                        }
                    }
                }
            }
        }
    }

    fn observe_mix_queue_adjustments(&mut self) {
        let (adj_v, adj_a) = self.mix_queue.sync_adjustments();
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

    fn on_subscriber_control(&mut self, control: StreamControl) {
        match &control {
            StreamControl::RequestKeyFrame => {
                let now = Instant::now();
                if let Some(last) = self.last_keyframe_request
                    && now.duration_since(last) < KEYFRAME_REQUEST_COOLDOWN
                {
                    self.kf_requests_throttled += 1;
                    observability::obs_event!(
                        info,
                        node = %self.stream_key,
                        stream = %self.stream_key,
                        domain = "streamcenter",
                        kind = "stream.keyframe_requested",
                        throttled = true,
                    );
                    tracing::trace!(
                        "throttled duplicate keyframe request for stream {:?}",
                        self.identifier
                    );
                    return;
                }
                self.last_keyframe_request = Some(now);
                self.kf_requests_forwarded += 1;
                observability::obs_event!(
                    info,
                    node = %self.stream_key,
                    stream = %self.stream_key,
                    domain = "streamcenter",
                    kind = "stream.keyframe_requested",
                    throttled = false,
                );
            }
            StreamControl::Opaque(opaque) => {
                tracing::trace!(
                    "forwarding opaque control (domain={}) to publisher of {:?}",
                    opaque.domain,
                    self.identifier
                );
            }
        }

        // Ignore Closed/Full errors gracefully: publishers that don't support reverse
        // control (e.g., RTMP) may drop their control_receiver.
        let _ = self.publisher_control_sender.try_send(control);
    }

    async fn on_media_frame(&mut self, frame: MediaFrame) -> StreamCenterResult<()> {
        let now = Instant::now();
        match &frame {
            MediaFrame::AudioConfig { config, .. } => {
                self.stream_dynamic_info.write().await.audio_config = Some(*config.clone());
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
                self.obs.audio_config.set(snap);
            }
            MediaFrame::VideoConfig { config, .. } => {
                self.stream_dynamic_info.write().await.video_config = Some(*config.clone());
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
                self.obs.video_config.set(snap);
            }
            MediaFrame::Metadata { metadata, .. } => {
                self.obs
                    .metadata
                    .set(MetadataSnapshot::from(metadata.as_ref()));
            }
            MediaFrame::Video { .. } => {
                self.obs.video_fps.add_at(1, now);
                self.obs
                    .video_bytes
                    .add_at(frame.payload_bytes_len() as u64, now);
                self.obs.ingest_stall.beat_at(now, self.stall_threshold_ms);
                if frame.is_video_key_frame() {
                    self.last_keyframe_at = Some(now);
                }
            }
            MediaFrame::Audio { .. } => {
                self.obs.audio_fps.add_at(1, now);
                self.obs
                    .audio_bytes
                    .add_at(frame.payload_bytes_len() as u64, now);
            }
        }

        if let Err(err) = self.gop_cache.append_frame(frame.clone()) {
            tracing::error!("append frame to gop cache failed: {:?}", err);
        }

        let cur_non_kf_drops = self.gop_cache.get_non_keyframe_drops_cnt();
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

        // Rate-gated projection of GopQueue & MixQueue state into `StreamNode`
        let gop_cache = &self.gop_cache;
        let mix_queue = &self.mix_queue;
        let last_kf = self.last_keyframe_at;
        let kf_fwd = self.kf_requests_forwarded;
        let kf_thr = self.kf_requests_throttled;
        self.obs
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
                    mix_queue_len: mix_queue.len(),
                    av_sync_adjustments_video: adj_v,
                    av_sync_adjustments_audio: adj_a,
                    non_keyframe_drops: gop_cache.get_non_keyframe_drops_cnt(),
                    keyframe_requests_forwarded: kf_fwd,
                    keyframe_requests_throttled: kf_thr,
                }
            });

        if self.data_distributer.read().await.is_empty() {
            return Ok(());
        }

        let update_stat = |stat: &mut PlayStat, frame: &MediaFrame, fail: bool| {
            if fail {
                observability::counter!(
                    "yams.streamcenter.frames_dropped_total",
                    "reason" => "send_fail"
                )
                .increment(1);
            }
            if frame.is_video() {
                stat.video_frame_send_fail_cnt += <bool as Into<u64>>::into(fail);
                stat.video_frames_sent += <bool as Into<u64>>::into(!fail);
            } else if frame.is_audio() {
                stat.audio_frame_send_fail_cnt += <bool as Into<u64>>::into(fail);
                stat.audio_frames_sent += <bool as Into<u64>>::into(!fail);
            } else {
                stat.script_frame_send_fail_cnt += <bool as Into<u64>>::into(fail);
                stat.script_frames_sent += <bool as Into<u64>>::into(!fail);
            }
        };

        if !self.data_distributer.read().await.is_empty() && self.gop_cache.metadata_frame.is_none()
        {
            let audio_info = self
                .gop_cache
                .audio_config
                .as_ref()
                .map(|(v, fmt)| (v.into(), *fmt));
            if let Some((video_codec, video_height, video_width)) =
                self.gop_cache.video_config.as_ref().map(|v| match v {
                    codec_common::video::VideoConfig::H264(H264VideoConfig {
                        sps,
                        pps: _,
                        sps_ext: _,
                        avc_decoder_configuration_record: _,
                    }) => (
                        VideoCodecCommon::AVC,
                        sps.as_ref().map_or(0, |v| v.get_video_height() as u32),
                        sps.as_ref().map_or(0, |v| v.get_video_width() as u32),
                    ),
                })
                && let Some((audio_codec, audio_fmt)) = audio_info
            {
                let metadata = StreamMetadata {
                    video_codec: Some(video_codec),
                    audio_codec: Some(audio_codec),
                    width: Some(video_width),
                    height: Some(video_height),
                    audio_sample_rate: Some(audio_fmt.sample_rate.as_hz()),
                    audio_sample_size: Some(audio_fmt.sample_format.bit_depth()),
                    audio_channels: Some(audio_fmt.channels.count()),
                    ..Default::default()
                };
                tracing::info!("synthesize stream metadata: {:?}", metadata);
                self.obs.metadata.set(MetadataSnapshot::from(&metadata));
                self.gop_cache.metadata_frame = Some(MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(metadata),
                });
            }
        }

        let mut invalid_ids = vec![];
        for (key, handler) in &mut self.data_distributer.write().await.iter_mut() {
            if (!handler.stat.audio_sh_sent && !handler.parsed_context.video_only)
                || (!handler.stat.video_sh_sent && !handler.parsed_context.audio_only)
            {
                self.on_new_consumer(key, handler, update_stat).await?;
            } else {
                if handler.parsed_context.audio_only && frame.is_video() {
                    continue;
                }
                if handler.parsed_context.video_only && frame.is_audio() {
                    continue;
                }
                let res = handler.data_sender.try_send(frame.clone());
                if res.is_err() {
                    tracing::error!("distribute frame data to {} failed: {:?}", key, res);
                    invalid_ids.push(*key);
                }
                if frame.is_video_key_frame() {
                    handler.stat.first_key_frame_sent = true;
                }
                update_stat(&mut handler.stat, &frame, res.is_err());
            }
        }

        if !invalid_ids.is_empty()
            || now.duration_since(self.last_topology_sample) >= OBS_SAMPLE_INTERVAL
        {
            self.last_topology_sample = now;
            let mut dist = self.data_distributer.write().await;
            if !invalid_ids.is_empty() {
                dist.retain(|key, value| {
                    if invalid_ids.contains(key) {
                        tracing::info!("remove invalid subscriber: {}, {:?}", key, value);
                        return false;
                    }
                    true
                });
            }
            self.obs.topology.set(StreamTopologySnapshot::build(
                &self.publish_protocol,
                &self.publisher_endpoint,
                &dist,
            ));
        }

        Ok(())
    }

    async fn on_new_consumer<F>(
        &self,
        key: &Uuid,
        handler: &mut SubscribeHandler,
        update_stat: F,
    ) -> StreamCenterResult<()>
    where
        F: Fn(&mut PlayStat, &MediaFrame, bool),
    {
        let span = trace_span!(
            "new comsumer dump gop cache",
            play_id = ?key,
            gops_cnt=self.gop_cache.gops.len(),
            video_cnt=self.gop_cache.get_video_frame_cnt(),
            audio_cnt=self.gop_cache.get_audio_frame_cut()
        );
        let _enter = span.enter();
        if self.gop_cache.gops.len() > 2 {
            self.stream_dynamic_info.write().await.has_audio =
                self.gop_cache.get_audio_frame_cut() > 0;
            self.stream_dynamic_info.write().await.has_video =
                self.gop_cache.get_video_frame_cnt() > 0;
        }

        if let Some(metadata) = &self.gop_cache.metadata_frame {
            let res = handler.data_sender.try_send(metadata.clone());
            if res.is_err() {
                tracing::error!(
                    "distribute metadata frame data to {} failed: {:?}",
                    key,
                    res
                );
                handler.stat.script_frame_send_fail_cnt += 1;
            } else {
                tracing::info!("distribute metadata frame data to {} succeed", key);
                handler.stat.script_frames_sent += 1;
            }
        }

        if let Some(video_sh) = &self.gop_cache.video_config {
            if !handler.parsed_context.audio_only {
                let res = handler.data_sender.try_send(MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(video_sh.clone()),
                });
                if res.is_err() {
                    tracing::error!(
                        "distribute video sh frame data to {} failed: {:?}",
                        key,
                        res
                    );
                    handler.stat.video_frame_send_fail_cnt += 1;
                } else {
                    handler.stat.video_sh_sent = true;
                    handler.stat.video_frames_sent += 1;
                    tracing::info!("distribute video sh frame to {} succeed", key);
                }
            }
        } else {
            handler.stat.video_sh_sent = true;
        }

        if let Some(audio_sh) = &self.gop_cache.audio_config {
            if !handler.parsed_context.video_only {
                let res = handler.data_sender.try_send(MediaFrame::AudioConfig {
                    timestamp_nano: 0,
                    audio_format: audio_sh.1,
                    config: Box::new(audio_sh.0.clone()),
                });
                if res.is_err() {
                    tracing::error!(
                        "distribute audio sh frame data to {} failed: {:?}",
                        key,
                        res
                    );
                    handler.stat.audio_frame_send_fail_cnt += 1;
                } else {
                    handler.stat.audio_sh_sent = true;
                    handler.stat.audio_frames_sent += 1;
                    tracing::info!("distribute audio sh frame to {} succeed", key);
                }
            }
        } else {
            handler.stat.audio_sh_sent = true;
        }

        let total_gop_cnt = self.gop_cache.get_gops_cnt();

        if total_gop_cnt == 0 {
            tracing::info!("got new consumer {} but no gop cached", key);
            return Ok(());
        }

        let gop_consumer_cnt = min(
            max(
                match handler.parsed_context.backtrack_gop_cnt {
                    ConsumeGopCache::All => total_gop_cnt,
                    ConsumeGopCache::GopCount(cnt) => cnt as usize,
                    ConsumeGopCache::None => 0,
                },
                1,
            ),
            total_gop_cnt,
        );

        tracing::info!("dump {} gops", gop_consumer_cnt);
        let dispatch_ts = Instant::now();

        for index in (total_gop_cnt - gop_consumer_cnt)..total_gop_cnt {
            let gop = self.gop_cache.gops.get(index).expect("this cannot be none");

            let span = tracing::trace_span!(
                "dump gop",
                gop_index = index,
                frame_cnt = gop.media_frames.len()
            );
            let _enter = span.enter();
            tracing::info!("start dump");
            for frame in &gop.media_frames {
                if handler.parsed_context.audio_only && frame.is_video() {
                    continue;
                }
                if handler.parsed_context.video_only && frame.is_audio() {
                    continue;
                }
                let mut out_frame = frame.clone();
                out_frame.set_ingested_at(dispatch_ts);
                let res = handler.data_sender.try_send(out_frame);
                if let Err(err) = &res {
                    tracing::error!(
                        "distribute cached gop frame data to {} failed: {:?}",
                        key,
                        err
                    );
                }
                update_stat(&mut handler.stat, frame, res.is_err());
            }

            handler.stat.first_key_frame_sent = true;
        }
        Ok(())
    }
}
