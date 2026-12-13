//! Protocol-neutral encoded media. Shared payloads can be cloned without copying their bytes.

pub mod delivery;

use std::time::Instant;

use bytes::Bytes;
use codec_common::{
    FrameType,
    audio::{AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo},
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};

#[derive(Debug, Clone)]
pub enum MediaFrame {
    VideoConfig {
        timestamp_nano: u64,
        config: Box<VideoConfig>,
        layer_id: Option<String>,
    },
    Video {
        frame_info: VideoFrameInfo,
        payload: VideoFrameUnit,
    },
    AudioConfig {
        timestamp_nano: u64,
        audio_format: AudioFormat,
        config: Box<AudioConfig>,
    },
    Audio {
        frame_info: AudioFrameInfo,
        payload: Bytes,
    },
    Metadata {
        timestamp_nano: u64,
        metadata: Box<StreamMetadata>,
    },
}

impl AsRef<MediaFrame> for MediaFrame {
    fn as_ref(&self) -> &MediaFrame {
        self
    }
}

impl MediaFrame {
    /// Logical memory retained by one consumer. Count shared payloads once per
    /// holder, including the descriptor storage of fragmented access units.
    pub fn retained_bytes(&self) -> usize {
        let heap = match self {
            Self::VideoConfig { config, .. } => {
                size_of::<VideoConfig>()
                    + match config.as_ref() {
                        VideoConfig::H264(c) => {
                            size_of_val(c.as_ref())
                                + c.avc_decoder_configuration_record.as_ref().map_or(0, |r| {
                                    r.sequence_parameter_sets
                                        .iter()
                                        .map(|s| {
                                            size_of_val(s)
                                                + usize::from(s.sequence_parameter_set_length)
                                        })
                                        .sum::<usize>()
                                        + r.picture_parameter_sets
                                            .iter()
                                            .map(|s| {
                                                size_of_val(s)
                                                    + usize::from(s.sequence_parameter_set_length)
                                            })
                                            .sum::<usize>()
                                })
                        }
                        VideoConfig::Hevc(c) => {
                            size_of_val(c.as_ref())
                                + c.hvcc.as_ref().map_or(0, |h| {
                                    h.arrays
                                        .iter()
                                        .map(|a| {
                                            size_of_val(a)
                                                + a.nalus
                                                    .iter()
                                                    .map(|b| size_of_val(b) + b.len())
                                                    .sum::<usize>()
                                        })
                                        .sum()
                                })
                        }
                        VideoConfig::Av1(c) => size_of_val(c.as_ref()) + c.av1c.config_obus.len(),
                        VideoConfig::Vp8(_) | VideoConfig::Vp9(_) => 0,
                    }
            }
            Self::AudioConfig { config, .. } => {
                size_of::<AudioConfig>()
                    + match config.as_ref() {
                        AudioConfig::AAC(c) => size_of_val(c.as_ref()),
                        AudioConfig::Opus(c) => c
                            .channel_mapping
                            .as_ref()
                            .map_or(0, |_| usize::from(c.channels.count())),
                    }
            }
            Self::Metadata { metadata, .. } => size_of_val(metadata.as_ref()),
            Self::Audio { payload, .. } => payload.len(),
            Self::Video { payload, .. } => {
                payload.bytes_cnt(0)
                    + match payload {
                        VideoFrameUnit::H264 { nal_units } => size_of_val(nal_units.as_slice()),
                        VideoFrameUnit::Hevc { nal_units } => size_of_val(nal_units.as_slice()),
                        _ => 0,
                    }
            }
        };
        size_of::<Self>()
            .saturating_add(self.video_layer().map_or(0, str::len))
            .saturating_add(heap)
    }

    #[inline]
    pub fn is_video(&self) -> bool {
        matches!(self, Self::Video { .. } | Self::VideoConfig { .. })
    }

    #[inline]
    pub fn get_codec_name(&self) -> &'static str {
        match self {
            Self::Video { frame_info, .. } => frame_info.codec_id.get_codec_name(),
            Self::Audio { frame_info, .. } => frame_info.codec_id.get_codec_name(),
            Self::VideoConfig { config, .. } => {
                VideoCodecCommon::from(config.as_ref()).get_codec_name()
            }
            Self::AudioConfig { config, .. } => {
                AudioCodecCommon::from(config.as_ref()).get_codec_name()
            }
            Self::Metadata { .. } => "metadata",
        }
    }

    #[inline]
    pub fn is_audio(&self) -> bool {
        matches!(self, Self::Audio { .. } | Self::AudioConfig { .. })
    }

    #[inline]
    pub fn is_metadata(&self) -> bool {
        matches!(self, MediaFrame::Metadata { .. })
    }

    pub fn get_presentation_timestamp_ns(&self) -> u64 {
        match self {
            Self::Audio {
                frame_info: AudioFrameInfo { timestamp_nano, .. },
                ..
            }
            | Self::AudioConfig { timestamp_nano, .. }
            | Self::VideoConfig { timestamp_nano, .. }
            | Self::Metadata { timestamp_nano, .. } => *timestamp_nano,
            Self::Video {
                frame_info: VideoFrameInfo { timestamp, .. },
                ..
            } => timestamp.pts(),
        }
    }

    pub fn get_presentation_timestamp_ms(&self) -> u64 {
        self.get_presentation_timestamp_ns() / 1_000_000
    }

    pub fn get_decode_timestamp_ns(&self) -> u64 {
        match self {
            Self::Audio {
                frame_info: AudioFrameInfo { timestamp_nano, .. },
                ..
            }
            | Self::AudioConfig { timestamp_nano, .. }
            | Self::VideoConfig { timestamp_nano, .. }
            | Self::Metadata { timestamp_nano, .. } => *timestamp_nano,
            Self::Video {
                frame_info: VideoFrameInfo { timestamp, .. },
                ..
            } => timestamp.dts(),
        }
    }

    pub fn get_decode_timestamp_ms(&self) -> u64 {
        self.get_decode_timestamp_ns() / 1_000_000
    }

    pub fn set_presentation_timestamp_ns(&mut self, pts_nano: u64) {
        match self {
            Self::Audio {
                frame_info: AudioFrameInfo { timestamp_nano, .. },
                ..
            }
            | Self::AudioConfig { timestamp_nano, .. }
            | Self::VideoConfig { timestamp_nano, .. }
            | Self::Metadata { timestamp_nano, .. } => *timestamp_nano = pts_nano,
            Self::Video {
                frame_info: VideoFrameInfo { timestamp, .. },
                ..
            } => {
                timestamp.set_pts(pts_nano);
            }
        }
    }

    pub fn set_presentation_timestamp_ms(&mut self, pts_ms: u64) {
        let ts = pts_ms.checked_mul(1_000_000).unwrap();
        self.set_presentation_timestamp_ns(ts);
    }

    pub fn set_decode_timestamp_ns(&mut self, dts_nano: u64) {
        match self {
            Self::Audio {
                frame_info: AudioFrameInfo { timestamp_nano, .. },
                ..
            }
            | Self::AudioConfig { timestamp_nano, .. }
            | Self::VideoConfig { timestamp_nano, .. }
            | Self::Metadata { timestamp_nano, .. } => *timestamp_nano = dts_nano,
            Self::Video {
                frame_info: VideoFrameInfo { timestamp, .. },
                ..
            } => {
                timestamp.set_dts(dts_nano);
            }
        }
    }

    pub fn set_decode_timestamp_ms(&mut self, dts_ms: u64) {
        let ts = dts_ms.checked_mul(1_000_000).unwrap();
        self.set_decode_timestamp_ns(ts);
    }

    #[inline]
    pub fn is_sequence_header(&self) -> bool {
        matches!(
            self,
            MediaFrame::AudioConfig { .. } | MediaFrame::VideoConfig { .. }
        )
    }

    #[inline]
    pub fn is_video_key_frame(&self) -> bool {
        match self {
            MediaFrame::Video {
                frame_info,
                payload: _,
            } => frame_info.frame_type == FrameType::KeyFrame,
            _ => false,
        }
    }

    pub fn video_codec_id(&self) -> Option<VideoCodecCommon> {
        match self {
            Self::Video {
                frame_info,
                payload: _,
            } => Some(frame_info.codec_id),
            _ => None,
        }
    }

    pub fn audio_codec_id(&self) -> Option<AudioCodecCommon> {
        match self {
            Self::Audio {
                frame_info,
                payload: _,
            } => Some(frame_info.codec_id),
            _ => None,
        }
    }

    #[inline]
    pub fn ingested_at(&self) -> Option<Instant> {
        match self {
            Self::Video { frame_info, .. } => Some(frame_info.ingested_at),
            Self::Audio { frame_info, .. } => Some(frame_info.ingested_at),
            _ => None,
        }
    }

    #[inline]
    pub fn set_ingested_at(&mut self, ts: Instant) {
        match self {
            Self::Video { frame_info, .. } => frame_info.ingested_at = ts,
            Self::Audio { frame_info, .. } => frame_info.ingested_at = ts,
            _ => {}
        }
    }

    #[inline]
    pub fn payload_bytes_len(&self) -> usize {
        match self {
            Self::Video { payload, .. } => payload.bytes_cnt(4),
            Self::Audio { payload, .. } => payload.len(),
            _ => 0,
        }
    }

    #[inline]
    pub fn video_layer(&self) -> Option<&str> {
        match self {
            Self::Video { frame_info, .. } => frame_info.layer_id.as_deref(),
            Self::VideoConfig { layer_id, .. } => layer_id.as_deref(),
            _ => None,
        }
    }

    #[inline]
    pub fn with_video_layer(mut self, layer: Option<String>) -> Self {
        match &mut self {
            Self::Video { frame_info, .. } => frame_info.layer_id = layer,
            Self::VideoConfig { layer_id, .. } => *layer_id = layer,
            _ => {}
        }
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamMetadata {
    pub video_codec: Option<VideoCodecCommon>,
    pub audio_codec: Option<AudioCodecCommon>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f64>,
    pub video_data_rate: Option<f64>,
    pub audio_data_rate: Option<f64>,
    pub audio_sample_rate: Option<u32>,
    pub audio_sample_size: Option<u8>,
    pub audio_channels: Option<u8>,
    pub duration: Option<f64>,
}
