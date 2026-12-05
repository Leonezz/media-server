use std::{io, sync::atomic::Ordering, time::Instant};

use byteorder::{BigEndian, WriteBytesExt};
use codec_common::video::{H264VideoConfig, VideoConfig};
use flv_formats::{header::FLVHeader, tag::flv_tag_header::FLVTagHeader};
use num::ToPrimitive;
use observability::NodeGuard;
use server_utils::stream_properities::StreamProperties;
use stream_center::{
    events::{EndpointInfo, StreamCenterEvent, SubscribeResponse},
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::{PlayProtocol, StreamIdentifier},
};
use tokio::sync::mpsc;
use tokio_util::bytes::BytesMut;
use utils::traits::{fixed_packet::FixedPacket, writer::WriteTo};
use uuid::Uuid;

use crate::routes::params::{AUDIO_ONLY_KEY, VIDEO_ONLY_KEY};

use super::{errors::HttpFlvSessionResult, obs::HttpFlvSessionNode};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HttpFlvSessionConfig {
    pub chunk_size: u32,
    pub write_timeout_ms: u64,
    pub read_timeout_ms: u64,
}

#[derive(Debug)]
pub struct HttpFlvSession {
    session_id: String,
    _config: HttpFlvSessionConfig,
    stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    stream_properties: StreamProperties,
    play_id: Option<Uuid>,
    http_response_bytes_sender: mpsc::UnboundedSender<BytesMut>,
    nalu_length_size: Option<u8>,

    has_video: bool,
    has_audio: bool,
    obs: Option<NodeGuard<HttpFlvSessionNode>>,
}

impl HttpFlvSession {
    pub fn new(
        config: HttpFlvSessionConfig,
        stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
        stream_properties: StreamProperties,
        http_response_bytes_sender: mpsc::UnboundedSender<BytesMut>,
    ) -> Self {
        Self {
            session_id: Uuid::now_v7().to_string(),
            _config: config,
            nalu_length_size: None,
            stream_center_event_sender,
            stream_properties,
            play_id: None,
            http_response_bytes_sender,
            has_audio: true,
            has_video: true,
            obs: None,
        }
    }

    pub fn with_observability(
        mut self,
        session_id: String,
        obs: NodeGuard<HttpFlvSessionNode>,
    ) -> Self {
        self.session_id = session_id;
        self.obs = Some(obs);
        self
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub async fn serve_pull_request(
        &mut self,
        mut response: SubscribeResponse,
    ) -> HttpFlvSessionResult<()> {
        let stream_key = format!(
            "{}/{}",
            self.stream_properties.app, self.stream_properties.stream_name
        );
        self.play_id = Some(response.subscribe_id);
        self.has_video = !self
            .stream_properties
            .stream_context
            .contains_key(AUDIO_ONLY_KEY)
            && response.has_video;
        self.has_audio = !self
            .stream_properties
            .stream_context
            .contains_key(VIDEO_ONLY_KEY)
            && response.has_audio;

        if let Some(ref obs) = self.obs {
            obs.subscribe_info.set((
                response.subscribe_id.to_string(),
                self.has_video,
                self.has_audio,
            ));
        }

        observability::gauge!(
            "yams.sessions.active",
            "protocol" => "httpflv",
            "role" => "play"
        )
        .increment(1.0);
        observability::obs_event!(
            info,
            node = %self.session_id,
            stream = %stream_key,
            domain = "httpflv",
            kind = "httpflv.connected",
            subscribe_id = %response.subscribe_id,
        );

        let mut bytes = Vec::with_capacity(self._config.chunk_size as usize * 2);

        {
            let flv_file_header = FLVHeader::new(self.has_audio, self.has_video);
            bytes.reserve(9 + 4);
            flv_file_header.write_to(&mut bytes)?;
            bytes.write_u32::<BigEndian>(0)?;
        }

        let mut close_reason = "stream_closed";
        let mut has_video_sequence_header = !self.has_video;
        let mut has_audio_sequence_header = !self.has_audio;
        loop {
            match response.media_receiver.recv().await {
                None => {
                    break;
                }
                Some(frame) => {
                    if !has_audio_sequence_header {
                        has_audio_sequence_header = frame.is_audio() && frame.is_sequence_header();
                    }
                    if !has_video_sequence_header {
                        has_video_sequence_header = frame.is_video() && frame.is_sequence_header();
                    }

                    if !has_audio_sequence_header
                        && !has_video_sequence_header
                        && !frame.is_metadata()
                    {
                        continue;
                    }

                    let ingested_at = frame.ingested_at();
                    let is_video_seq = matches!(frame, MediaFrame::VideoConfig { .. });
                    let is_audio_seq = matches!(frame, MediaFrame::AudioConfig { .. });
                    let is_video = frame.is_video();
                    let is_audio = frame.is_audio();
                    let is_coded_video = is_video && !frame.is_sequence_header();

                    self.write_flv_tag(frame, &mut bytes)?;

                    if let Some(ref obs) = self.obs {
                        if is_video_seq {
                            obs.video_sh_sent.store(true, Ordering::Relaxed);
                        }
                        if is_audio_seq {
                            obs.audio_sh_sent.store(true, Ordering::Relaxed);
                        }
                        if is_video {
                            obs.video_tags.inc();
                        } else if is_audio {
                            obs.audio_tags.inc();
                        } else {
                            obs.script_tags.inc();
                        }
                    }

                    if bytes.len() < self._config.chunk_size as usize {
                        continue;
                    }

                    let chunk_len = bytes.len() as u64;
                    let res = self
                        .http_response_bytes_sender
                        .send(BytesMut::from(&bytes[..]));
                    bytes.clear();
                    if res.is_err() {
                        if let Some(ref obs) = self.obs {
                            obs.channel_closed_errors.inc();
                        }
                        close_reason = "client_disconnected";
                        tracing::error!(
                            "send http response bytes to http request handler failed: {:?}, stream: {:?}",
                            res,
                            self.stream_properties
                        );
                        break;
                    }

                    let now = Instant::now();
                    if let Some(ref obs) = self.obs {
                        obs.tx_bytes.add_at(chunk_len, now);
                        if let Some(t0) = ingested_at {
                            obs.pipeline_latency
                                .record(now.saturating_duration_since(t0));
                        }
                        if is_coded_video {
                            obs.delivery_stall.beat_at(now, 250);
                        }
                    }
                }
            };
        }
        if !bytes.is_empty() {
            let chunk_len = bytes.len() as u64;
            if self
                .http_response_bytes_sender
                .send(BytesMut::from(&bytes[..]))
                .is_ok()
                && let Some(ref obs) = self.obs
            {
                obs.tx_bytes.add(chunk_len);
            }
        }

        observability::gauge!(
            "yams.sessions.active",
            "protocol" => "httpflv",
            "role" => "play"
        )
        .decrement(1.0);
        observability::obs_event!(
            info,
            node = %self.session_id,
            stream = %stream_key,
            domain = "httpflv",
            kind = "httpflv.disconnected",
            reason = close_reason,
        );
        if let Some(guard) = self.obs.take() {
            guard.close_with(close_reason);
        }

        Ok(())
    }

    pub fn write_flv_tag<W: io::Write>(
        &mut self,
        frame: MediaFrame,
        bytes_buffer: &mut W,
    ) -> HttpFlvSessionResult<()> {
        if let MediaFrame::VideoConfig {
            timestamp_nano: _,
            config,
        } = &frame
        {
            self.nalu_length_size = match config.as_ref() {
                VideoConfig::H264(H264VideoConfig {
                    sps: _,
                    pps: _,
                    sps_ext: _,
                    avc_decoder_configuration_record,
                }) => avc_decoder_configuration_record
                    .as_ref()
                    .map(|v| v.length_size_minus_one.checked_add(1).unwrap()),
            }
        }
        let tag = flv_adapter::media_frame_to_flv_tag(&frame, self.nalu_length_size.unwrap_or(4))?;
        tag.write_to(bytes_buffer)?;
        bytes_buffer.write_u32::<BigEndian>(
            tag.tag_header
                .data_size
                .checked_add(FLVTagHeader::bytes_count().to_u32().unwrap())
                .unwrap(),
        )?;
        Ok(())
    }

    pub async fn unsubscribe_from_stream_center(&self) -> HttpFlvSessionResult<()> {
        if self.play_id.is_none() {
            return Ok(());
        }
        StreamCenter::unsubscribe(
            &self.stream_center_event_sender,
            self.play_id.unwrap(),
            &StreamIdentifier {
                stream_name: self.stream_properties.stream_name.clone(),
                app: self.stream_properties.app.clone(),
            },
        )
        .await
        .map_err(|err| err.into())
    }

    pub async fn subscribe_from_stream_center(&self) -> HttpFlvSessionResult<SubscribeResponse> {
        StreamCenter::subscribe_with_endpoint(
            &self.stream_center_event_sender,
            PlayProtocol::HTTPFLV,
            &StreamIdentifier {
                stream_name: self.stream_properties.stream_name.clone(),
                app: self.stream_properties.app.clone(),
            },
            EndpointInfo::new(Some(self.session_id.clone()), None),
            &self.stream_properties.stream_context,
        )
        .await
        .map_err(|err| err.into())
    }
}
