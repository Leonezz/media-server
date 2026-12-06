pub mod reader;
pub mod writer;
use crate::{FrameType, MediaFrameTimestamp};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu_type::NALUType,
};
use utils::traits::dynamic_sized_packet::DynamicSizedPacket;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodecCommon {
    SorensonH263,
    ScreenVideo,
    On2VP6,
    On2VP6WithAlpha,
    ScreenVideoV2,
    AVC,
    HEVC,
    VP8,
    VP9,
    AV1,
}

impl VideoCodecCommon {
    pub fn get_codec_name(&self) -> &'static str {
        match self {
            Self::SorensonH263 => "SorensonH263",
            Self::ScreenVideo => "ScreenVideo",
            Self::On2VP6 => "On2VP6",
            Self::On2VP6WithAlpha => "On2VP6WithAlpha",
            Self::ScreenVideoV2 => "ScreenVideoV2",
            Self::AVC => "AVC",
            Self::HEVC => "HEVC",
            Self::VP8 => "VP8",
            Self::VP9 => "VP9",
            Self::AV1 => "AV1",
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoFrameInfo {
    pub codec_id: VideoCodecCommon,
    pub frame_type: FrameType,
    pub timestamp: MediaFrameTimestamp,
    pub ingested_at: std::time::Instant,
    /// Optional Simulcast `rid` layer identifier (`None` for single-layer streams).
    pub layer_id: Option<String>,
}

impl VideoFrameInfo {
    pub fn new(
        codec_id: VideoCodecCommon,
        frame_type: FrameType,
        timestamp: MediaFrameTimestamp,
    ) -> Self {
        Self {
            codec_id,
            frame_type,
            timestamp,
            ingested_at: std::time::Instant::now(),
            layer_id: None,
        }
    }

    pub fn with_layer(mut self, layer_id: Option<String>) -> Self {
        self.layer_id = layer_id;
        self
    }
}

#[derive(Debug, Clone)]
pub struct H264VideoConfig {
    pub sps: Option<codec_h264::sps::Sps>,
    pub pps: Option<codec_h264::pps::Pps>,
    pub sps_ext: Option<codec_h264::sps_ext::SpsExt>,
    pub avc_decoder_configuration_record:
        Option<codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord>,
}

#[derive(Debug, Clone)]
pub enum VideoConfig {
    H264(H264VideoConfig),
    // TODO
}

impl VideoConfig {
    /// Extract `(width, height)` from codec sequence parameters when available.
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        match self {
            Self::H264(H264VideoConfig { sps: Some(sps), .. }) => {
                Some((sps.get_video_width() as u32, sps.get_video_height() as u32))
            }
            Self::H264(_) => None,
        }
    }
}

impl From<AvcDecoderConfigurationRecord> for VideoConfig {
    fn from(value: AvcDecoderConfigurationRecord) -> Self {
        let sps = value
            .sequence_parameter_sets
            .first()
            .map(|v| v.parameter_set.clone());
        let pps = value
            .picture_parameter_sets
            .first()
            .map(|v| v.parameter_set.clone());

        VideoConfig::H264(H264VideoConfig {
            sps,
            pps,
            sps_ext: value
                .sps_ext_related
                .as_ref()
                .map(|v| v.sequence_parameter_set_ext.first())
                .unwrap_or_default()
                .map(|v| v.parameter_set.clone()),
            avc_decoder_configuration_record: Some(value),
        })
    }
}

impl From<&VideoConfig> for VideoCodecCommon {
    fn from(value: &VideoConfig) -> Self {
        match value {
            VideoConfig::H264 { .. } => VideoCodecCommon::AVC,
            // TODO
        }
    }
}

#[derive(Debug, Clone)]
pub enum VideoFrameUnit {
    H264 {
        nal_units: Vec<codec_h264::nalu::NalUnit>,
    },
    // TODO
}

impl VideoFrameUnit {
    pub fn units_cnt(&self) -> usize {
        match self {
            Self::H264 { nal_units } => nal_units.len(),
        }
    }

    pub fn bytes_cnt(&self, delimiter_size: usize) -> usize {
        match self {
            Self::H264 { nal_units } => nal_units
                .iter()
                .fold(0, |prev, item| prev + item.get_packet_bytes_count()),
        }
        .checked_add(self.units_cnt().checked_mul(delimiter_size).unwrap())
        .unwrap()
    }

    pub fn has_idr(&self) -> bool {
        match self {
            Self::H264 { nal_units } => nal_units
                .iter()
                .any(|v| matches!(v.header.nal_unit_type, NALUType::IDRSlice)),
        }
    }
}
