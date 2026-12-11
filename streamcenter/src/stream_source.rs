use std::{
    cmp::{max, min},
    collections::HashMap,
    fmt,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use codec_common::video::VideoCodecCommon;
use tokio::sync::{RwLock, mpsc};
use tracing::trace_span;
use utils::traits::buffer::GenericSequencer;
use uuid::Uuid;

use crate::{
    control::StreamControl,
    errors::{StreamCenterError, StreamCenterResult},
    events::{EndpointInfo, LayerSelectionResult},
    gop::{GopQueue, MediaFrame},
    metadata::StreamMetadata,
    mix_queue::MixQueue,
    obs::{StreamSourceObs, play_protocol_label},
    signal::StreamSignal,
    stream_center::StreamSourceDynamicInfo,
};

const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_millis(500);
const LAYER_STALL_TIMEOUT: Duration = Duration::from_millis(1500);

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
    MoQ,
    Custom(String),
}

#[derive(Debug, Hash, Clone, PartialEq, Eq)]
pub enum PlayProtocol {
    RTMP,
    HTTPFLV,
    RTSP,
    WebRTC,
    MoQ,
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

#[derive(Debug, Clone)]
pub struct PlayStat {
    pub joined_at: Instant,
    pub video_sh_sent: bool,
    pub audio_sh_sent: bool,
    pub first_key_frame_sent: bool,
    pub first_video_ms: Option<f64>,
    pub first_audio_ms: Option<f64>,
    pub video_frames_sent: u64,
    pub audio_frames_sent: u64,
    pub script_frames_sent: u64,

    pub video_frame_send_fail_cnt: u64,
    pub audio_frame_send_fail_cnt: u64,
    pub script_frame_send_fail_cnt: u64,
}

impl Default for PlayStat {
    fn default() -> Self {
        Self {
            joined_at: Instant::now(),
            video_sh_sent: false,
            audio_sh_sent: false,
            first_key_frame_sent: false,
            first_video_ms: None,
            first_audio_ms: None,
            video_frames_sent: 0,
            audio_frames_sent: 0,
            script_frames_sent: 0,
            video_frame_send_fail_cnt: 0,
            audio_frame_send_fail_cnt: 0,
            script_frame_send_fail_cnt: 0,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct SubscriberLayerState {
    /// `None` means `auto` (prefer highest active layer); `Some(rid)` pins `rid`.
    pub preferred_layer: Option<String>,
    /// Currently forwarded Simulcast `rid` layer (`None` for single-layer streams).
    pub active_layer: Option<String>,
    /// Target Simulcast `rid` awaiting its next IDR keyframe before switching cleanly.
    pub pending_layer: Option<String>,
    /// Completed seamless layer switches for this subscriber.
    pub switch_count: u64,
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
    pub layer_state: SubscriberLayerState,
}

#[derive(Debug, Clone)]
pub struct ParsedContext {
    // videoOnly
    pub video_only: bool,
    // audioOnly
    pub audio_only: bool,
    // backtrackGopCnt
    pub backtrack_gop_cnt: ConsumeGopCache,
    /// Optional Simulcast `rid` requested via `?layer=<rid>` (`None` for `"auto"` or absent).
    pub preferred_layer: Option<String>,
}

impl From<&HashMap<String, String>> for ParsedContext {
    fn from(value: &HashMap<String, String>) -> Self {
        let preferred_layer = value
            .get("layer")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
            .map(str::to_owned);
        Self {
            video_only: value.contains_key("videoOnly"),
            audio_only: value.contains_key("audioOnly"),
            backtrack_gop_cnt: value
                .get("backtraceGopCnt")
                .map_or(ConsumeGopCache::GopCount(1), |s| {
                    ConsumeGopCache::GopCount(s.parse().unwrap_or(0))
                }),
            preferred_layer,
        }
    }
}

/// Configurable buffer/retention limits for a [`StreamSource`].
#[derive(Debug, Clone)]
pub struct StreamSourceLimits {
    pub gop_max_duration_ms: u64,
    pub gop_max_frames: usize,
    pub layer_gop_max_frames: usize,
    pub mix_queue_max_frames: usize,
    pub mix_queue_max_audio_only: usize,
}

impl Default for StreamSourceLimits {
    fn default() -> Self {
        Self {
            gop_max_duration_ms: 60_000,
            gop_max_frames: 8_000,
            layer_gop_max_frames: 4_000,
            mix_queue_max_frames: 600,
            mix_queue_max_audio_only: 50,
        }
    }
}

#[derive(Debug)]
struct SimulcastLayerCache {
    gop_cache: GopQueue,
    last_frame_at: Option<Instant>,
    pixel_area: u64,
}

impl SimulcastLayerCache {
    fn new(gop_max_duration_ms: u64, layer_gop_max_frames: usize) -> Self {
        Self {
            gop_cache: GopQueue::new(gop_max_duration_ms, layer_gop_max_frames.max(1) as u64),
            last_frame_at: None,
            pixel_area: 0,
        }
    }
}

#[derive(Debug)]
pub struct StreamSource {
    pub(crate) identifier: StreamIdentifier,
    pub(crate) publish_start_time: SystemTime,

    data_receiver: mpsc::Receiver<MediaFrame>,
    data_distributer: Arc<RwLock<HashMap<Uuid, SubscribeHandler>>>,
    stream_dynamic_info: Arc<RwLock<StreamSourceDynamicInfo>>,
    status: StreamStatus,
    signal_receiver: mpsc::Receiver<StreamSignal>,
    subscriber_control_receiver: mpsc::Receiver<StreamControl>,
    publisher_control_sender: mpsc::Sender<StreamControl>,
    last_keyframe_request: Option<Instant>,
    last_layer_keyframe_request: HashMap<String, Instant>,
    declared_simulcast_rids: Vec<String>,
    layer_caches: HashMap<String, SimulcastLayerCache>,
    gop_cache: GopQueue,
    mix_queue: MixQueue,
    limits: StreamSourceLimits,
    obs: StreamSourceObs,
}

impl StreamSource {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        stream_name: &str,
        app: &str,
        data_receiver: mpsc::Receiver<MediaFrame>,
        signal_receiver: mpsc::Receiver<StreamSignal>,
        subscriber_control_receiver: mpsc::Receiver<StreamControl>,
        publisher_control_sender: mpsc::Sender<StreamControl>,
        data_distributer: Arc<RwLock<HashMap<Uuid, SubscribeHandler>>>,
        stream_dynamic_info: Arc<RwLock<StreamSourceDynamicInfo>>,
        obs: StreamSourceObs,
    ) -> Self {
        Self::new_with_limits(
            stream_name,
            app,
            data_receiver,
            signal_receiver,
            subscriber_control_receiver,
            publisher_control_sender,
            data_distributer,
            stream_dynamic_info,
            StreamSourceLimits::default(),
            obs,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_limits(
        stream_name: &str,
        app: &str,
        data_receiver: mpsc::Receiver<MediaFrame>,
        signal_receiver: mpsc::Receiver<StreamSignal>,
        subscriber_control_receiver: mpsc::Receiver<StreamControl>,
        publisher_control_sender: mpsc::Sender<StreamControl>,
        data_distributer: Arc<RwLock<HashMap<Uuid, SubscribeHandler>>>,
        stream_dynamic_info: Arc<RwLock<StreamSourceDynamicInfo>>,
        limits: StreamSourceLimits,
        obs: StreamSourceObs,
    ) -> Self {
        let identifier = StreamIdentifier {
            stream_name: stream_name.to_string(),
            app: app.to_string(),
        };
        let gop_cache = GopQueue::new(
            limits.gop_max_duration_ms,
            limits.gop_max_frames.max(1) as u64,
        );
        let mix_queue = MixQueue::new(
            limits.mix_queue_max_frames.max(1),
            limits.mix_queue_max_audio_only.max(1),
        )
        .with_drain_timeout(Duration::from_millis(500))
        .with_av_sync_tolerance(Duration::from_millis(80));
        Self {
            identifier,
            publish_start_time: SystemTime::now(),
            data_receiver,
            data_distributer,
            stream_dynamic_info,
            gop_cache,
            status: StreamStatus::NotStarted,
            signal_receiver,
            subscriber_control_receiver,
            publisher_control_sender,
            last_keyframe_request: None,
            last_layer_keyframe_request: HashMap::new(),
            declared_simulcast_rids: Vec::new(),
            layer_caches: HashMap::new(),
            mix_queue,
            limits,
            obs,
        }
    }

    pub fn with_simulcast_rids(mut self, rids: Vec<String>) -> Self {
        for rid in &rids {
            self.layer_caches.entry(rid.clone()).or_insert_with(|| {
                SimulcastLayerCache::new(
                    self.limits.gop_max_duration_ms,
                    self.limits.layer_gop_max_frames,
                )
            });
        }
        self.declared_simulcast_rids = rids;
        self
    }

    fn is_simulcast(&self) -> bool {
        !self.declared_simulcast_rids.is_empty() || !self.layer_caches.is_empty()
    }

    fn ordered_layers(&self) -> Vec<String> {
        let mut layers = self.declared_simulcast_rids.clone();
        for k in self.layer_caches.keys() {
            if !layers.contains(k) {
                layers.push(k.clone());
            }
        }
        let decl = &self.declared_simulcast_rids;
        let caches = &self.layer_caches;
        layers.sort_by(|a, b| {
            let area_a = caches.get(a).map_or(0, |c| c.pixel_area);
            let area_b = caches.get(b).map_or(0, |c| c.pixel_area);
            match area_b.cmp(&area_a) {
                std::cmp::Ordering::Equal => {
                    let pos_a = decl.iter().position(|r| r == a).unwrap_or(usize::MAX);
                    let pos_b = decl.iter().position(|r| r == b).unwrap_or(usize::MAX);
                    pos_a.cmp(&pos_b)
                }
                ord => ord,
            }
        });
        layers
    }

    fn best_active_layer(&self, now: Instant) -> Option<String> {
        let ordered = self.ordered_layers();
        if let Some(alive) = ordered.iter().find(|rid| {
            self.layer_caches.get(*rid).is_some_and(|c| {
                c.last_frame_at
                    .is_some_and(|t| now.saturating_duration_since(t) < LAYER_STALL_TIMEOUT)
            })
        }) {
            return Some(alive.clone());
        }
        if let Some(any_seen) = ordered.iter().find(|rid| {
            self.layer_caches
                .get(*rid)
                .is_some_and(|c| c.last_frame_at.is_some() || c.gop_cache.video_config.is_some())
        }) {
            return Some(any_seen.clone());
        }
        ordered.into_iter().next()
    }

    fn send_layer_keyframe_request(&mut self, layer_id: &str, force: bool) {
        let now = Instant::now();
        if !force
            && let Some(&last) = self.last_layer_keyframe_request.get(layer_id)
            && now.duration_since(last) < KEYFRAME_REQUEST_COOLDOWN
        {
            self.obs.on_keyframe_request(true);
            return;
        }
        self.last_layer_keyframe_request
            .insert(layer_id.to_owned(), now);
        self.obs.on_keyframe_request(false);
        let _ = self
            .publisher_control_sender
            .try_send(StreamControl::RequestLayerKeyFrame {
                layer_id: layer_id.to_owned(),
            });
    }

    async fn handle_select_layer(
        &mut self,
        subscribe_id: Uuid,
        target_layer: Option<String>,
    ) -> StreamCenterResult<LayerSelectionResult> {
        let available = self.ordered_layers();
        if let Some(ref req_rid) = target_layer
            && !available.iter().any(|r| r == req_rid)
        {
            return Err(StreamCenterError::InvalidLayer(req_rid.clone()));
        }

        let now = Instant::now();
        let resolved_target = target_layer.clone().or_else(|| self.best_active_layer(now));

        let mut dist = self.data_distributer.write().await;
        let Some(handler) = dist.get_mut(&subscribe_id) else {
            return Err(StreamCenterError::SubscriberNotFound(subscribe_id));
        };

        handler.layer_state.preferred_layer = target_layer;
        let need_pli_for = match &resolved_target {
            Some(target_rid) => {
                if handler.layer_state.active_layer.as_deref() == Some(target_rid.as_str()) {
                    handler.layer_state.pending_layer = None;
                    None
                } else {
                    handler.layer_state.pending_layer = Some(target_rid.clone());
                    Some(target_rid.clone())
                }
            }
            None => {
                handler.layer_state.pending_layer = None;
                None
            }
        };
        let result = LayerSelectionResult {
            active_layer: handler.layer_state.active_layer.clone(),
            target_layer: handler.layer_state.preferred_layer.clone(),
            available_layers: available,
            switch_count: handler.layer_state.switch_count,
        };
        drop(dist);

        if let Some(pli_rid) = need_pli_for {
            self.send_layer_keyframe_request(&pli_rid, true);
        }
        Ok(result)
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
                        Some(StreamSignal::SelectLayer {
                            subscribe_id,
                            target_layer,
                            responder,
                        }) => {
                            let res = self.handle_select_layer(subscribe_id, target_layer).await;
                            let _ = responder.send(res);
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
                                self.obs.on_mix_queue_dump(&self.mix_queue);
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

    fn on_subscriber_control(&mut self, control: StreamControl) {
        match &control {
            StreamControl::RequestKeyFrame => {
                let now = Instant::now();
                if let Some(last) = self.last_keyframe_request
                    && now.duration_since(last) < KEYFRAME_REQUEST_COOLDOWN
                {
                    self.obs.on_keyframe_request(true);
                    tracing::trace!(
                        "throttled duplicate keyframe request for stream {:?}",
                        self.identifier
                    );
                    return;
                }
                self.last_keyframe_request = Some(now);
                self.obs.on_keyframe_request(false);
            }
            StreamControl::RequestLayerKeyFrame { layer_id } => {
                let lid = layer_id.clone();
                self.send_layer_keyframe_request(&lid, false);
                return;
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
        let frame_layer = frame.video_layer().map(str::to_owned);

        let is_primary_or_non_layered = if let Some(ref rid) = frame_layer {
            let entry = self.layer_caches.entry(rid.clone()).or_insert_with(|| {
                SimulcastLayerCache::new(
                    self.limits.gop_max_duration_ms,
                    self.limits.layer_gop_max_frames,
                )
            });
            match &frame {
                MediaFrame::VideoConfig { config, .. } => {
                    if let Some((w, h)) = config.dimensions() {
                        entry.pixel_area = (w as u64) * (h as u64);
                    }
                    if let Err(err) = entry.gop_cache.append_frame(frame.clone()) {
                        tracing::error!("append video config to layer {} failed: {:?}", rid, err);
                    }
                }
                MediaFrame::Video { .. } => {
                    entry.last_frame_at = Some(now);
                    if let Err(err) = entry.gop_cache.append_frame(frame.clone()) {
                        tracing::error!("append video frame to layer {} failed: {:?}", rid, err);
                    }
                }
                _ => {}
            }
            self.best_active_layer(now).as_deref() == Some(rid.as_str())
        } else {
            true
        };

        if is_primary_or_non_layered {
            match &frame {
                MediaFrame::AudioConfig { config, .. } => {
                    self.stream_dynamic_info.write().await.audio_config = Some(*config.clone());
                }
                MediaFrame::VideoConfig { config, .. } => {
                    self.stream_dynamic_info.write().await.video_config = Some(*config.clone());
                }
                _ => {}
            }
            self.obs.on_frame_arrived(&frame, now);
            if let Err(err) = self.gop_cache.append_frame(frame.clone()) {
                tracing::error!("append frame to gop cache failed: {:?}", err);
            }
        }

        let ingest_q_len = self.data_receiver.len();
        let ingest_q_cap = self.data_receiver.max_capacity();
        let sub_max_backlog = {
            let dist = self.data_distributer.read().await;
            dist.values()
                .map(|h| {
                    h.data_sender
                        .max_capacity()
                        .saturating_sub(h.data_sender.capacity())
                })
                .max()
                .unwrap_or(0)
        };
        self.obs.on_gop_cache_updated(
            &self.gop_cache,
            &self.mix_queue,
            ingest_q_len,
            ingest_q_cap,
            sub_max_backlog,
            now,
        );

        if self.data_distributer.read().await.is_empty() {
            return Ok(());
        }

        let stream_key_str = self.identifier.to_string();
        let update_stat = |stat: &mut PlayStat,
                           ep: &EndpointInfo,
                           proto: &PlayProtocol,
                           frame: &MediaFrame,
                           fail: bool| {
            if fail {
                StreamSourceObs::on_subscriber_send_fail();
            }
            if frame.is_video() {
                stat.video_frame_send_fail_cnt += <bool as Into<u64>>::into(fail);
                stat.video_frames_sent += <bool as Into<u64>>::into(!fail);
                if !fail && !frame.is_sequence_header() && stat.first_video_ms.is_none() {
                    let ms = (now.saturating_duration_since(stat.joined_at).as_secs_f64()
                        * 1000.0
                        * 10.0)
                        .round()
                        / 10.0;
                    stat.first_video_ms = Some(ms);
                    if let Some(ref sid) = ep.session_id {
                        observability::obs_event!(
                            info,
                            node = %sid,
                            stream = %stream_key_str,
                            domain = "media",
                            kind = "session.first_video_frame",
                            role = "play",
                            protocol = %play_protocol_label(proto),
                            elapsed_ms = ms,
                            keyframe = frame.is_video_key_frame(),
                        );
                    }
                }
            } else if frame.is_audio() {
                stat.audio_frame_send_fail_cnt += <bool as Into<u64>>::into(fail);
                stat.audio_frames_sent += <bool as Into<u64>>::into(!fail);
                if !fail && !frame.is_sequence_header() && stat.first_audio_ms.is_none() {
                    let ms = (now.saturating_duration_since(stat.joined_at).as_secs_f64()
                        * 1000.0
                        * 10.0)
                        .round()
                        / 10.0;
                    stat.first_audio_ms = Some(ms);
                    if let Some(ref sid) = ep.session_id {
                        observability::obs_event!(
                            info,
                            node = %sid,
                            stream = %stream_key_str,
                            domain = "media",
                            kind = "session.first_audio_frame",
                            role = "play",
                            protocol = %play_protocol_label(proto),
                            elapsed_ms = ms,
                        );
                    }
                }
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
                self.gop_cache.video_config.as_ref().map(|v| {
                    let (w, h) = v.dimensions().unwrap_or((0, 0));
                    (VideoCodecCommon::from(v), h, w)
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
                self.obs.on_synthesized_metadata(&metadata);
                self.gop_cache.metadata_frame = Some(MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(metadata),
                });
            }
        }

        let best_alive_rid = if self.is_simulcast() {
            self.best_active_layer(now)
        } else {
            None
        };

        let mut invalid_ids = vec![];
        let mut pending_pli_layers: Vec<String> = Vec::new();
        let mut pending_new_consumers: Vec<(Uuid, SubscribeHandler)> = Vec::new();
        {
            let mut dist = self.data_distributer.write().await;
            for (key, handler) in dist.iter_mut() {
                if (!handler.stat.audio_sh_sent && !handler.parsed_context.video_only)
                    || (!handler.stat.video_sh_sent && !handler.parsed_context.audio_only)
                {
                    pending_new_consumers.push((
                        *key,
                        SubscribeHandler {
                            id: handler.id,
                            endpoint: handler.endpoint.clone(),
                            context: HashMap::new(),
                            parsed_context: handler.parsed_context.clone(),
                            data_sender: handler.data_sender.clone(),
                            stat: handler.stat.clone(),
                            play_protocol: handler.play_protocol.clone(),
                            layer_state: handler.layer_state.clone(),
                        },
                    ));
                } else {
                    if handler.parsed_context.audio_only && frame.is_video() {
                        continue;
                    }
                    if handler.parsed_context.video_only && frame.is_audio() {
                        continue;
                    }

                    if let Some(ref rid) = frame_layer {
                        // 1. Stall fallback: if the subscriber's active layer stopped producing frames,
                        // schedule a switch to `best_alive_rid`.
                        if let Some(ref active_rid) = handler.layer_state.active_layer
                            && handler.layer_state.pending_layer.is_none()
                        {
                            let active_stalled =
                                self.layer_caches.get(active_rid).is_none_or(|c| {
                                    c.last_frame_at.is_none_or(|t| {
                                        now.saturating_duration_since(t) >= LAYER_STALL_TIMEOUT
                                    })
                                });
                            if active_stalled
                                && let Some(ref fallback) = best_alive_rid
                                && fallback != active_rid
                            {
                                handler.layer_state.pending_layer = Some(fallback.clone());
                                if !pending_pli_layers.contains(fallback) {
                                    pending_pli_layers.push(fallback.clone());
                                }
                            } else if handler.layer_state.preferred_layer.is_none()
                                && best_alive_rid.as_deref() == Some(rid.as_str())
                                && active_rid != rid
                                && frame.is_video_key_frame()
                            {
                                // Auto mode: opportunistically upgrade to higher primary layer on keyframe!
                                handler.layer_state.pending_layer = Some(rid.clone());
                            }
                        }

                        // 2. Complete pending Simulcast layer switch cleanly on IDR keyframe boundary!
                        if frame.is_video_key_frame()
                            && handler.layer_state.pending_layer.as_deref() == Some(rid.as_str())
                        {
                            if let Some(layer_cfg) = self
                                .layer_caches
                                .get(rid)
                                .and_then(|c| c.gop_cache.video_config.as_ref())
                            {
                                let cfg_frame = MediaFrame::VideoConfig {
                                    timestamp_nano: frame.get_presentation_timestamp_ns(),
                                    config: Box::new(layer_cfg.clone()),
                                    layer_id: Some(rid.clone()),
                                };
                                let cfg_res = handler.data_sender.try_send(cfg_frame.clone());
                                update_stat(
                                    &mut handler.stat,
                                    &handler.endpoint,
                                    &handler.play_protocol,
                                    &cfg_frame,
                                    cfg_res.is_err(),
                                );
                            }
                            if handler
                                .layer_state
                                .active_layer
                                .as_deref()
                                .is_some_and(|prev| prev != rid.as_str())
                            {
                                handler.layer_state.switch_count += 1;
                            }
                            handler.layer_state.active_layer = Some(rid.clone());
                            handler.layer_state.pending_layer = None;
                        }

                        // 3. Only forward video frames belonging to this subscriber's active `rid`.
                        if handler.layer_state.active_layer.as_deref() != Some(rid.as_str()) {
                            continue;
                        }
                    }

                    let res = handler.data_sender.try_send(frame.clone());
                    if res.is_err() {
                        tracing::error!("distribute frame data to {} failed: {:?}", key, res);
                        invalid_ids.push(*key);
                    }
                    if frame.is_video_key_frame() {
                        handler.stat.first_key_frame_sent = true;
                    }
                    update_stat(
                        &mut handler.stat,
                        &handler.endpoint,
                        &handler.play_protocol,
                        &frame,
                        res.is_err(),
                    );
                }
            }
        }

        // Replay GOP cache / initial sequence headers outside `data_distributer` write lock so
        // concurrent subscribe/unsubscribe/describe operations are never blocked.
        let mut replayed_updates: Vec<(Uuid, PlayStat, SubscriberLayerState)> =
            Vec::with_capacity(pending_new_consumers.len());
        for (key, mut handler) in pending_new_consumers {
            if let Some(pli_rid) = self
                .on_new_consumer(&key, &mut handler, now, update_stat)
                .await?
                && !pending_pli_layers.contains(&pli_rid)
            {
                pending_pli_layers.push(pli_rid);
            }
            replayed_updates.push((key, handler.stat, handler.layer_state));
        }

        if !replayed_updates.is_empty() {
            let mut dist = self.data_distributer.write().await;
            for (key, stat, layer_state) in replayed_updates {
                if let Some(handler) = dist.get_mut(&key) {
                    handler.stat = stat;
                    handler.layer_state = layer_state;
                }
            }
        }

        for pli_rid in pending_pli_layers {
            self.send_layer_keyframe_request(&pli_rid, false);
        }

        if self
            .obs
            .should_refresh_topology(now, !invalid_ids.is_empty())
        {
            let mut dist = self.data_distributer.write().await;
            if !invalid_ids.is_empty() {
                dist.retain(|key, value| {
                    if invalid_ids.contains(key) {
                        tracing::info!("remove invalid subscriber: {}, {:?}", key, value);
                        let node_id = value
                            .endpoint
                            .session_id
                            .clone()
                            .unwrap_or_else(|| key.to_string());
                        observability::obs_event!(
                            warn,
                            node = %node_id,
                            stream = %stream_key_str,
                            domain = "media",
                            kind = "subscriber.kicked",
                            reason = "send_failed",
                            protocol = %play_protocol_label(&value.play_protocol),
                        );
                        return false;
                    }
                    true
                });
            }
            self.obs.refresh_topology(&dist);
        }

        Ok(())
    }

    async fn on_new_consumer<F>(
        &self,
        key: &Uuid,
        handler: &mut SubscribeHandler,
        now: Instant,
        update_stat: F,
    ) -> StreamCenterResult<Option<String>>
    where
        F: Fn(&mut PlayStat, &EndpointInfo, &PlayProtocol, &MediaFrame, bool),
    {
        let span = trace_span!(
            "new comsumer dump gop cache",
            play_id = ?key,
            gops_cnt = self.gop_cache.gops.len(),
            video_cnt = self.gop_cache.get_video_frame_cnt(),
            audio_cnt = self.gop_cache.get_audio_frame_cut()
        );
        let _enter = span.enter();
        if self.gop_cache.gops.len() > 2 {
            self.stream_dynamic_info.write().await.has_audio =
                self.gop_cache.get_audio_frame_cut() > 0;
            self.stream_dynamic_info.write().await.has_video =
                self.gop_cache.get_video_frame_cnt() > 0 || self.is_simulcast();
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

        // Resolve target video GOP cache (either selected Simulcast `rid` or single-stream `self.gop_cache`).
        let chosen_rid = if self.is_simulcast() && !handler.parsed_context.audio_only {
            handler
                .layer_state
                .preferred_layer
                .clone()
                .filter(|r| self.layer_caches.contains_key(r))
                .or_else(|| self.best_active_layer(now))
        } else {
            None
        };
        let video_gop_source: &GopQueue = chosen_rid
            .as_ref()
            .and_then(|r| self.layer_caches.get(r).map(|c| &c.gop_cache))
            .unwrap_or(&self.gop_cache);

        if let Some(video_sh) = &video_gop_source.video_config {
            if !handler.parsed_context.audio_only {
                let res = handler.data_sender.try_send(MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(video_sh.clone()),
                    layer_id: chosen_rid.clone(),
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

        let dispatch_ts = Instant::now();
        let mut need_pli_for = None;

        if let Some(ref rid) = chosen_rid {
            // Simulcast mode: dump cached video GOP(s) from `chosen_rid` + cached audio from `self.gop_cache`.
            let layer_gop_cnt = video_gop_source.get_gops_cnt();
            if layer_gop_cnt == 0 {
                handler.layer_state.active_layer = None;
                handler.layer_state.pending_layer = Some(rid.clone());
                need_pli_for = Some(rid.clone());
            } else {
                handler.layer_state.active_layer = Some(rid.clone());
                handler.layer_state.pending_layer = None;
                let gop_consumer_cnt = min(
                    max(
                        match handler.parsed_context.backtrack_gop_cnt {
                            ConsumeGopCache::All => layer_gop_cnt,
                            ConsumeGopCache::GopCount(cnt) => cnt as usize,
                            ConsumeGopCache::None => 0,
                        },
                        1,
                    ),
                    layer_gop_cnt,
                );
                for index in (layer_gop_cnt - gop_consumer_cnt)..layer_gop_cnt {
                    let gop = video_gop_source.gops.get(index).expect("gop exists");
                    for frame in &gop.media_frames {
                        if !frame.is_video() {
                            continue;
                        }
                        let mut out_frame = frame.clone();
                        out_frame.set_ingested_at(dispatch_ts);
                        let res = handler.data_sender.try_send(out_frame);
                        update_stat(
                            &mut handler.stat,
                            &handler.endpoint,
                            &handler.play_protocol,
                            frame,
                            res.is_err(),
                        );
                    }
                    handler.stat.first_key_frame_sent = true;
                }
            }

            if !handler.parsed_context.video_only
                && let Some(audio_gop) = self.gop_cache.gops.back()
            {
                for frame in &audio_gop.media_frames {
                    if !frame.is_audio() {
                        continue;
                    }
                    let mut out_frame = frame.clone();
                    out_frame.set_ingested_at(dispatch_ts);
                    let res = handler.data_sender.try_send(out_frame);
                    update_stat(
                        &mut handler.stat,
                        &handler.endpoint,
                        &handler.play_protocol,
                        frame,
                        res.is_err(),
                    );
                }
            }
            return Ok(need_pli_for);
        }

        let total_gop_cnt = self.gop_cache.get_gops_cnt();

        if total_gop_cnt == 0 {
            tracing::info!("got new consumer {} but no gop cached", key);
            return Ok(None);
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
                update_stat(
                    &mut handler.stat,
                    &handler.endpoint,
                    &handler.play_protocol,
                    frame,
                    res.is_err(),
                );
            }

            handler.stat.first_key_frame_sent = true;
        }
        Ok(None)
    }
}
