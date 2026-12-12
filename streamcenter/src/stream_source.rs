use std::{
    collections::HashMap,
    fmt,
    time::{Duration, Instant, SystemTime},
};

use codec_common::video::VideoCodecCommon;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{
    control::StreamControl,
    errors::{StreamCenterError, StreamCenterResult},
    events::{EndpointInfo, LayerSelectionResult, TrackSnapshot},
    gop::{Admission, GopQueue, MediaFrame},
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
    /// A layer switch must stay within the encoding selected at subscription.
    pub codec: Option<VideoCodecCommon>,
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
    pub backtrack_gop_cnt: usize,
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
                .and_then(|s| s.parse().ok())
                .unwrap_or(1)
                .max(1),
            preferred_layer,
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
    fn new() -> Self {
        Self {
            gop_cache: GopQueue::new(60_000, 4000),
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
    subscribers: HashMap<Uuid, SubscribeHandler>,
    snapshot: TrackSnapshot,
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
    obs: StreamSourceObs,
}

impl StreamSource {
    pub fn new(
        identifier: StreamIdentifier,
        data_receiver: mpsc::Receiver<MediaFrame>,
        signal_receiver: mpsc::Receiver<StreamSignal>,
        subscriber_control_receiver: mpsc::Receiver<StreamControl>,
        publisher_control_sender: mpsc::Sender<StreamControl>,
        snapshot: TrackSnapshot,
        obs: StreamSourceObs,
    ) -> Self {
        Self {
            identifier,
            publish_start_time: SystemTime::now(),
            data_receiver,
            subscribers: HashMap::new(),
            snapshot,
            gop_cache: GopQueue::new(60_000, 8000),
            status: StreamStatus::NotStarted,
            signal_receiver,
            subscriber_control_receiver,
            publisher_control_sender,
            last_keyframe_request: None,
            last_layer_keyframe_request: HashMap::new(),
            declared_simulcast_rids: Vec::new(),
            layer_caches: HashMap::new(),
            mix_queue: MixQueue::new(600, 50)
                .with_drain_timeout(Duration::from_millis(500))
                .with_av_sync_tolerance(Duration::from_millis(80)),
            obs,
        }
    }

    pub fn with_simulcast_rids(mut self, rids: Vec<String>) -> Self {
        for rid in &rids {
            self.layer_caches
                .entry(rid.clone())
                .or_insert_with(SimulcastLayerCache::new);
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

    fn handle_select_layer(
        &mut self,
        subscribe_id: Uuid,
        target_layer: Option<String>,
    ) -> StreamCenterResult<LayerSelectionResult> {
        let Some(current) = self.subscribers.get(&subscribe_id) else {
            return Err(StreamCenterError::SubscriberNotFound(subscribe_id));
        };
        let mut available = self.ordered_layers();
        if let Some(codec) = current.layer_state.codec {
            available.retain(|rid| {
                self.snapshot
                    .for_layer(Some(rid))
                    .codec()
                    .is_none_or(|other| codec == other)
            });
        }
        if let Some(ref req_rid) = target_layer
            && !available.iter().any(|r| r == req_rid)
        {
            return Err(StreamCenterError::InvalidLayer(req_rid.clone()));
        }

        let now = Instant::now();
        let resolved_target = target_layer.clone().or_else(|| {
            self.best_active_layer(now)
                .filter(|rid| available.contains(rid))
                .or_else(|| available.first().cloned())
        });

        let Some(handler) = self.subscribers.get_mut(&subscribe_id) else {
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
            let deadline = self.mix_queue.poll_timeout();
            tokio::select! {
                signal = self.signal_receiver.recv() => match signal {
                    Some(StreamSignal::Stop) | None => {
                        // Unpublish uses a different channel. Close ingress before draining
                        // to include accepted frames even if Stop won the select.
                        self.data_receiver.close();
                        while let Ok(frame) = self.data_receiver.try_recv() {
                            self.ingest(frame)?;
                        }
                        break;
                    }
                    Some(StreamSignal::Describe { responder }) => {
                        let now = Instant::now();
                        let primary = self.best_active_layer(now);
                        let video = primary.as_ref().and_then(|rid| self.layer_caches.get(rid))
                            .map_or(&self.gop_cache, |layer| &layer.gop_cache);
                        let mut snapshot = self.snapshot.clone();
                        snapshot.video = snapshot.for_layer(primary.as_deref());
                        let _ = responder.send(StreamSourceDynamicInfo {
                            snapshot,
                            subscribers: self.subscribers.iter().map(|(id, handler)| (*id, handler.into())).collect(),
                            video_config: video.video_config.clone(),
                            audio_config: self.gop_cache.audio_config.as_ref().map(|(cfg, _)| cfg.clone()),
                        });
                    }
                    Some(StreamSignal::Unsubscribe { uuid, result_sender }) => {
                        if self.subscribers.remove(&uuid).is_some() {
                            self.obs.on_subscriber_left(uuid, &self.subscribers);
                        }
                        if let Some(sender) = result_sender { let _ = sender.send(Ok(())); }
                    }
                    Some(StreamSignal::Subscribe { handler, responder }) => {
                        let result = self.subscribe(*handler);
                        let _ = responder.send(result);
                    }
                    Some(StreamSignal::SelectLayer { subscribe_id, target_layer, responder }) => {
                        let res = self.handle_select_layer(subscribe_id, target_layer);
                        let _ = responder.send(res);
                    }
                },
                Some(control) = self.subscriber_control_receiver.recv() => self.on_subscriber_control(control),
                frame = self.data_receiver.recv() => match frame {
                    Some(frame) => self.ingest(frame)?,
                    None => break,
                },
                _ = async { tokio::time::sleep_until(deadline.unwrap().into()).await }, if deadline.is_some() => {
                    let ready = self.mix_queue.drain_ready(tokio::time::Instant::now().into_std());
                    self.dispatch(ready)?;
                }
            }
        }
        let pending = self.mix_queue.flush();
        self.dispatch(pending)?;
        self.status = StreamStatus::Stopped;
        Ok(())
    }

    fn dispatch(&mut self, frames: Vec<MediaFrame>) -> StreamCenterResult<()> {
        self.obs.on_mix_queue_dump(&self.mix_queue);
        for frame in frames {
            self.on_media_frame(frame)?;
        }
        Ok(())
    }

    fn ingest(&mut self, frame: MediaFrame) -> StreamCenterResult<()> {
        if frame.is_sequence_header() {
            let changes = match frame.video_layer() {
                Some(rid) => self
                    .layer_caches
                    .get(rid)
                    .is_none_or(|layer| layer.gop_cache.changes_decoder(&frame)),
                None => self.gop_cache.changes_decoder(&frame),
            };
            // Config timestamps may be zero. Complete the preceding DTS window before
            // changing decoder state, without discarding another track's buffered data.
            if changes {
                let pending = self.mix_queue.flush_before_config(&frame);
                self.dispatch(pending)?;
            }
        } else if frame.is_audio() || frame.is_video() {
            let now = tokio::time::Instant::now().into_std();
            self.mix_queue.push(frame, now)?;
            let ready = self.mix_queue.drain_ready(now);
            return self.dispatch(ready);
        }
        self.on_media_frame(frame)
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

    fn on_media_frame(&mut self, frame: MediaFrame) -> StreamCenterResult<()> {
        let now = Instant::now();
        let frame_layer = frame.video_layer().map(str::to_owned);

        let (admission, primary) = if let Some(ref rid) = frame_layer {
            let layer = self
                .layer_caches
                .entry(rid.clone())
                .or_insert_with(SimulcastLayerCache::new);
            if let MediaFrame::VideoConfig { config, .. } = &frame {
                layer.pixel_area = config
                    .dimensions()
                    .map_or(0, |(w, h)| u64::from(w) * u64::from(h));
            }
            let admission = layer.gop_cache.append_frame(frame.clone());
            if admission == Admission::Drop {
                return Ok(());
            }
            if !frame.is_sequence_header() {
                layer.last_frame_at = Some(now);
            }
            let primary = self.best_active_layer(now).as_deref() == Some(rid);
            if primary {
                self.gop_cache.append_frame(frame.clone());
            }
            (admission, primary)
        } else {
            (self.gop_cache.append_frame(frame.clone()), true)
        };
        if admission == Admission::Drop {
            return Ok(());
        }
        let changed = admission == Admission::NewConfig;
        if changed || frame.is_audio() || frame.is_video() {
            match &frame {
                MediaFrame::AudioConfig { config, .. } => {
                    self.snapshot.audio.observe(config.as_ref().into(), changed);
                }
                MediaFrame::VideoConfig { config, .. } => {
                    let codec = VideoCodecCommon::from(config.as_ref());
                    if let Some(rid) = &frame_layer {
                        self.snapshot
                            .layers
                            .entry(rid.clone())
                            .or_default()
                            .observe(codec, changed);
                    }
                    if primary {
                        self.snapshot.video.observe(codec, changed);
                    }
                }
                MediaFrame::Video { frame_info, .. } => {
                    if let Some(rid) = &frame_layer {
                        self.snapshot
                            .layers
                            .entry(rid.clone())
                            .or_default()
                            .observe(frame_info.codec_id, false);
                    }
                    if primary {
                        self.snapshot.video.observe(frame_info.codec_id, false);
                    }
                }
                MediaFrame::Audio { frame_info, .. } => {
                    self.snapshot.audio.observe(frame_info.codec_id, false)
                }
                _ => {}
            }
        }
        if primary {
            self.obs.on_frame_arrived(&frame, now);
        }

        let ingest_q_len = self.data_receiver.len();
        let ingest_q_cap = self.data_receiver.max_capacity();
        let sub_max_backlog = {
            self.subscribers
                .values()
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

        if self.gop_cache.metadata_frame.is_none() {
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

        if self.subscribers.is_empty() {
            return Ok(());
        }
        let best_alive_rid = if self.is_simulcast() {
            self.best_active_layer(now)
        } else {
            None
        };

        let mut invalid_ids = vec![];
        let mut pending_pli_layers: Vec<String> = Vec::new();
        for (key, handler) in &mut self.subscribers {
            if handler.parsed_context.audio_only && frame.is_video() {
                continue;
            }
            if handler.parsed_context.video_only && frame.is_audio() {
                continue;
            }

            if let Some(ref rid) = frame_layer {
                if let Some(codec) = handler.layer_state.codec
                    && self
                        .snapshot
                        .for_layer(Some(rid))
                        .codec()
                        .is_some_and(|actual| actual != codec)
                {
                    continue;
                }
                // 1. Stall fallback: if the subscriber's active layer stopped producing frames,
                // schedule a switch to `best_alive_rid`.
                if let Some(ref active_rid) = handler.layer_state.active_layer
                    && handler.layer_state.pending_layer.is_none()
                {
                    let active_stalled = self.layer_caches.get(active_rid).is_none_or(|c| {
                        c.last_frame_at
                            .is_none_or(|t| now.saturating_duration_since(t) >= LAYER_STALL_TIMEOUT)
                    });
                    if active_stalled
                        && let Some(ref fallback) = best_alive_rid
                        && fallback != active_rid
                        && handler.layer_state.codec.is_none_or(|codec| {
                            self.snapshot.for_layer(Some(fallback)).codec() == Some(codec)
                        })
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
                    let Some(layer_cfg) = self
                        .layer_caches
                        .get(rid)
                        .and_then(|c| c.gop_cache.video_config.as_ref())
                    else {
                        continue;
                    };
                    let cfg = MediaFrame::VideoConfig {
                        timestamp_nano: frame.get_presentation_timestamp_ns(),
                        config: Box::new(layer_cfg.clone()),
                        layer_id: Some(rid.clone()),
                    };
                    if handler.data_sender.capacity() < 2 {
                        StreamSourceObs::on_subscriber_send_fail();
                        invalid_ids.push(*key);
                        continue;
                    }
                    if !handler.deliver(&self.identifier, &cfg, now)
                        || !handler.deliver(&self.identifier, &frame, now)
                    {
                        invalid_ids.push(*key);
                        continue;
                    }
                    if handler
                        .layer_state
                        .active_layer
                        .as_deref()
                        .is_some_and(|prev| prev != rid.as_str())
                    {
                        handler.layer_state.switch_count += 1;
                    }
                    handler.layer_state.codec = Some(layer_cfg.into());
                    handler.layer_state.active_layer = Some(rid.clone());
                    handler.layer_state.pending_layer = None;
                    continue;
                }

                // 3. Only forward video frames belonging to this subscriber's active `rid`.
                if handler.layer_state.active_layer.as_deref() != Some(rid.as_str()) {
                    continue;
                }
            }

            if !handler.deliver(&self.identifier, &frame, now) {
                invalid_ids.push(*key);
            }
        }

        for pli_rid in pending_pli_layers {
            self.send_layer_keyframe_request(&pli_rid, false);
        }

        let removed = !invalid_ids.is_empty();
        for id in invalid_ids {
            self.subscribers.remove(&id);
        }
        if self.obs.should_refresh_topology(now, removed) {
            self.obs.refresh_topology(&self.subscribers);
        }

        Ok(())
    }

    /// The source serializes registration with ingest. Replay precedes all later live
    /// frames, including when the publisher is quiet. No shared lock is needed.
    fn subscribe(
        &mut self,
        mut handler: SubscribeHandler,
    ) -> StreamCenterResult<(TrackSnapshot, Option<String>)> {
        let now = Instant::now();
        let rid = if self.is_simulcast() && !handler.parsed_context.audio_only {
            handler
                .layer_state
                .preferred_layer
                .clone()
                .or_else(|| self.best_active_layer(now))
        } else {
            None
        };
        let video = match &rid {
            Some(rid) => {
                &self
                    .layer_caches
                    .get(rid)
                    .ok_or_else(|| StreamCenterError::InvalidLayer(rid.clone()))?
                    .gop_cache
            }
            None => &self.gop_cache,
        };
        let count = handler.parsed_context.backtrack_gop_cnt;
        let audio_only = handler.parsed_context.audio_only;
        let video_only = handler.parsed_context.video_only;
        let mut send = |frame: &MediaFrame| -> StreamCenterResult<()> {
            let mut frame = frame.clone();
            frame.set_ingested_at(now);
            if handler.deliver(&self.identifier, &frame, now) {
                Ok(())
            } else {
                Err(StreamCenterError::SubscriberNotFound(handler.id))
            }
        };
        if let Some(metadata) = &self.gop_cache.metadata_frame {
            send(metadata)?;
        }
        if !audio_only && let Some(config) = &video.video_config {
            send(&MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(config.clone()),
                layer_id: rid.clone(),
            })?;
        }
        if !video_only && let Some((config, audio_format)) = &self.gop_cache.audio_config {
            send(&MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: *audio_format,
                config: Box::new(config.clone()),
            })?;
        }
        if rid.is_some() {
            if video.video_config.is_some() && video.get_video_frame_cnt() > 0 {
                for frame in video.replay(count) {
                    send(frame)?;
                }
            }
            if !video_only {
                for frame in self.gop_cache.replay(1).filter(|f| f.is_audio()) {
                    send(frame)?;
                }
            }
        } else {
            for frame in video.replay(count) {
                if (frame.is_video() && !audio_only) || (frame.is_audio() && !video_only) {
                    send(frame)?;
                }
            }
        }
        if let Some(ref rid) = rid {
            handler.layer_state.codec = self.snapshot.for_layer(Some(rid)).codec();
        }
        if handler.stat.first_key_frame_sent {
            handler.layer_state.active_layer = rid.clone();
        } else {
            handler.layer_state.pending_layer = rid.clone();
        }
        if let Some(pending) = &handler.layer_state.pending_layer {
            self.send_layer_keyframe_request(pending, false);
        }
        let id = handler.id;
        self.subscribers.insert(id, handler);
        let joined = &self.subscribers[&id];
        self.obs.on_subscriber_joined(
            id,
            &joined.play_protocol,
            &joined.endpoint,
            &self.subscribers,
        );
        let mut snapshot = self.snapshot.clone();
        snapshot.video = snapshot.for_layer(rid.as_deref());
        Ok((snapshot, rid))
    }
}

impl SubscribeHandler {
    fn deliver(&mut self, stream_key: &StreamIdentifier, frame: &MediaFrame, now: Instant) -> bool {
        let fail = self.data_sender.try_send(frame.clone()).is_err();
        if !fail {
            self.stat.first_key_frame_sent |= frame.is_video_key_frame();
            self.stat.video_sh_sent |= frame.is_video() && frame.is_sequence_header();
            self.stat.audio_sh_sent |= frame.is_audio() && frame.is_sequence_header();
        }
        let stat = &mut self.stat;
        let ep = &self.endpoint;
        let proto = &self.play_protocol;
        if fail {
            StreamSourceObs::on_subscriber_send_fail();
        }
        if frame.is_video() {
            stat.video_frame_send_fail_cnt += <bool as Into<u64>>::into(fail);
            stat.video_frames_sent += <bool as Into<u64>>::into(!fail);
            if !fail && !frame.is_sequence_header() && stat.first_video_ms.is_none() {
                let ms =
                    (now.saturating_duration_since(stat.joined_at).as_secs_f64() * 1000.0 * 10.0)
                        .round()
                        / 10.0;
                stat.first_video_ms = Some(ms);
                if let Some(ref sid) = ep.session_id {
                    observability::obs_event!(
                        info,
                        node = %sid,
                        stream = %stream_key,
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
                let ms =
                    (now.saturating_duration_since(stat.joined_at).as_secs_f64() * 1000.0 * 10.0)
                        .round()
                        / 10.0;
                stat.first_audio_ms = Some(ms);
                if let Some(ref sid) = ep.session_id {
                    observability::obs_event!(
                        info,
                        node = %sid,
                        stream = %stream_key,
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

        !fail
    }
}
