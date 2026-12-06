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
    obs::{StreamSourceObs, play_protocol_label},
    signal::StreamSignal,
    stream_center::StreamSourceDynamicInfo,
};

const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_millis(500);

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
        let identifier = StreamIdentifier {
            stream_name: stream_name.to_string(),
            app: app.to_string(),
        };
        Self {
            identifier,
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
                self.obs.on_synthesized_metadata(&metadata);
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
                update_stat(
                    &mut handler.stat,
                    &handler.endpoint,
                    &handler.play_protocol,
                    &frame,
                    res.is_err(),
                );
            }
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
        update_stat: F,
    ) -> StreamCenterResult<()>
    where
        F: Fn(&mut PlayStat, &EndpointInfo, &PlayProtocol, &MediaFrame, bool),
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
        Ok(())
    }
}
