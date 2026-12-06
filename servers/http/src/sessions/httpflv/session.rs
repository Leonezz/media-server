use std::io;

use byteorder::{BigEndian, WriteBytesExt};
use codec_common::{
    audio::{AudioCodecCommon, AudioConfig},
    video::{H264VideoConfig, VideoConfig},
};
use flv_formats::{header::FLVHeader, tag::flv_tag_header::FLVTagHeader};
use num::ToPrimitive;
use server_utils::stream_properities::StreamProperties;
use stream_center::{
    control::StreamControl,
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

use super::{errors::HttpFlvSessionResult, obs::HttpFlvSessionObs};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HttpFlvSessionConfig {
    pub chunk_size: u32,
    pub write_timeout_ms: u64,
    pub read_timeout_ms: u64,
}

#[derive(Debug)]
pub struct HttpFlvSession {
    _config: HttpFlvSessionConfig,
    stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    stream_properties: StreamProperties,
    play_id: Option<Uuid>,
    http_response_bytes_sender: mpsc::UnboundedSender<BytesMut>,
    nalu_length_size: Option<u8>,

    has_video: bool,
    has_audio: bool,
    obs: HttpFlvSessionObs,
}

impl HttpFlvSession {
    pub fn new(
        config: HttpFlvSessionConfig,
        stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
        stream_properties: StreamProperties,
        http_response_bytes_sender: mpsc::UnboundedSender<BytesMut>,
    ) -> Self {
        Self {
            _config: config,
            nalu_length_size: None,
            stream_center_event_sender,
            stream_properties,
            play_id: None,
            http_response_bytes_sender,
            has_audio: true,
            has_video: true,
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

        self.obs.on_connected(
            &stream_key,
            response.subscribe_id,
            self.has_video,
            self.has_audio,
        );

        let mut bytes = Vec::with_capacity(self._config.chunk_size as usize * 2);

        {
            let flv_file_header = FLVHeader::new(self.has_audio, self.has_video);
            bytes.reserve(9 + 4);
            flv_file_header.write_to(&mut bytes)?;
            bytes.write_u32::<BigEndian>(0)?;
        }

        // Proactively request an IDR keyframe so WebRTC/RTP publishers without a recent cached GOP
        // emit SPS/PPS + IDR immediately for fast HTTP-FLV startup.
        let _ = response
            .control_sender
            .try_send(StreamControl::RequestKeyFrame);

        let mut close_reason = "stream_closed";
        let mut has_video_sequence_header = !self.has_video;
        let mut has_audio_sequence_header = !self.has_audio;
        let mut first_video_frame_flushed = false;
        loop {
            match response.media_receiver.recv().await {
                None => {
                    break;
                }
                Some(mut frame) => {
                    // Legacy FLV (`video/x-flv`) does not carry Opus audio; skip Opus frames cleanly
                    // so WebRTC WHIP (H.264 + Opus) streams can be pulled via HTTP-FLV seamlessly.
                    match &mut frame {
                        MediaFrame::AudioConfig { config, .. }
                            if !self.has_audio
                                || matches!(config.as_ref(), AudioConfig::Opus(_)) =>
                        {
                            has_audio_sequence_header = true;
                            continue;
                        }
                        MediaFrame::Audio { frame_info, .. }
                            if !self.has_audio || frame_info.codec_id == AudioCodecCommon::OPUS =>
                        {
                            continue;
                        }
                        MediaFrame::Metadata { metadata, .. } => {
                            if !self.has_audio
                                || metadata.audio_codec == Some(AudioCodecCommon::OPUS)
                            {
                                metadata.audio_codec = None;
                                metadata.audio_sample_rate = None;
                                metadata.audio_sample_size = None;
                                metadata.audio_channels = None;
                            }
                        }
                        _ => {}
                    }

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

                    let (
                        ingested_at,
                        is_video_seq,
                        is_audio_seq,
                        is_video,
                        is_audio,
                        is_coded_video,
                    ) = HttpFlvSessionObs::inspect_frame_meta(&frame);

                    self.write_flv_tag(frame, &mut bytes)?;
                    self.obs
                        .on_tag_written(is_video_seq, is_audio_seq, is_video, is_audio);

                    let force_initial_flush = !first_video_frame_flushed && is_coded_video;
                    if !force_initial_flush && bytes.len() < self._config.chunk_size as usize {
                        continue;
                    }
                    if is_coded_video {
                        first_video_frame_flushed = true;
                    }

                    let chunk_len = bytes.len() as u64;
                    let res = self
                        .http_response_bytes_sender
                        .send(BytesMut::from(&bytes[..]));
                    bytes.clear();
                    if res.is_err() {
                        self.obs.on_channel_closed();
                        close_reason = "client_disconnected";
                        tracing::error!(
                            "send http response bytes to http request handler failed: {:?}, stream: {:?}",
                            res,
                            self.stream_properties
                        );
                        break;
                    }

                    self.obs
                        .on_chunk_flushed(chunk_len, ingested_at, is_coded_video);
                }
            };
        }
        if !bytes.is_empty() {
            let chunk_len = bytes.len() as u64;
            if self
                .http_response_bytes_sender
                .send(BytesMut::from(&bytes[..]))
                .is_ok()
            {
                self.obs.on_trailing_bytes_flushed(chunk_len);
            }
        }

        self.obs.close(&stream_key, close_reason);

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
            ..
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
            EndpointInfo::new(Some(self.obs.session_id().to_owned()), None),
            &self.stream_properties.stream_context,
        )
        .await
        .map_err(|err| err.into())
    }
}
