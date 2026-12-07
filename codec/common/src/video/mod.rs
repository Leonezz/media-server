pub mod reader;
pub mod writer;

use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu_type::NALUType,
};
use codec_vp8::{
    frame::{Vp8FrameHeader, Vp8KeyFrameHeader},
    vpcc::VpCodecConfigurationRecord,
};
use codec_vp9::{
    config::{DEFAULT_VP9_LEVEL, inspect_vp9_sample, vpcc_from_vp9_intra_info},
    header::{Vp9IntraFrameInfo, Vp9Profile},
};
use tokio_util::bytes::Bytes;

use crate::{FrameType, MediaFrameTimestamp};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Vp8VideoConfig {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub vpcc: VpCodecConfigurationRecord,
}

impl Vp8VideoConfig {
    pub fn from_keyframe_header(kf: &Vp8KeyFrameHeader) -> Self {
        let (w, h) = kf.display_dimensions();
        Self {
            width: Some(w),
            height: Some(h),
            vpcc: VpCodecConfigurationRecord::vp8_default(),
        }
    }

    pub const fn from_vpcc(vpcc: VpCodecConfigurationRecord) -> Self {
        Self {
            width: None,
            height: None,
            vpcc,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vp9VideoConfig {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub vpcc: VpCodecConfigurationRecord,
}

impl Default for Vp9VideoConfig {
    fn default() -> Self {
        let mut vpcc = VpCodecConfigurationRecord::vp8_default();
        vpcc.level = DEFAULT_VP9_LEVEL;
        Self {
            width: None,
            height: None,
            vpcc,
        }
    }
}

impl Vp9VideoConfig {
    pub fn from_intra_info(profile: Vp9Profile, info: &Vp9IntraFrameInfo) -> Self {
        Self {
            width: Some(info.render_width.get()),
            height: Some(info.render_height.get()),
            vpcc: vpcc_from_vp9_intra_info(profile, info, None),
        }
    }

    pub const fn from_vpcc(vpcc: VpCodecConfigurationRecord) -> Self {
        Self {
            width: None,
            height: None,
            vpcc,
        }
    }
}

#[derive(Debug, Clone)]
pub enum VideoConfig {
    H264(Box<H264VideoConfig>),
    Vp8(Vp8VideoConfig),
    Vp9(Vp9VideoConfig),
}

impl VideoConfig {
    /// Extract `(width, height)` from codec sequence parameters when available.
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        match self {
            Self::H264(cfg) => cfg
                .sps
                .as_ref()
                .map(|sps| (sps.get_video_width() as u32, sps.get_video_height() as u32)),
            Self::Vp8(Vp8VideoConfig {
                width: Some(w),
                height: Some(h),
                ..
            })
            | Self::Vp9(Vp9VideoConfig {
                width: Some(w),
                height: Some(h),
                ..
            }) => Some((*w, *h)),
            Self::Vp8(_) | Self::Vp9(_) => None,
        }
    }

    /// Return the length-prefixed NALU size field byte width (`1`, `2`, or `4`) for NALU-based
    /// codecs (H.264 / HEVC), or `None` for frame-based codecs (VP8 / VP9 / AV1).
    pub fn nalu_length_size(&self) -> Option<u8> {
        match self {
            Self::H264(cfg) => cfg
                .avc_decoder_configuration_record
                .as_ref()
                .and_then(|rec| rec.length_size_minus_one.checked_add(1)),
            Self::Vp8(_) | Self::Vp9(_) => None,
        }
    }
}

impl From<H264VideoConfig> for VideoConfig {
    fn from(value: H264VideoConfig) -> Self {
        Self::H264(Box::new(value))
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

        Self::from(H264VideoConfig {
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

impl From<Vp8VideoConfig> for VideoConfig {
    fn from(value: Vp8VideoConfig) -> Self {
        Self::Vp8(value)
    }
}

impl From<Vp9VideoConfig> for VideoConfig {
    fn from(value: Vp9VideoConfig) -> Self {
        Self::Vp9(value)
    }
}

impl From<&VideoConfig> for VideoCodecCommon {
    fn from(value: &VideoConfig) -> Self {
        match value {
            VideoConfig::H264(_) => VideoCodecCommon::AVC,
            VideoConfig::Vp8(_) => VideoCodecCommon::VP8,
            VideoConfig::Vp9(_) => VideoCodecCommon::VP9,
        }
    }
}

#[derive(Debug, Clone)]
pub enum VideoFrameUnit {
    H264 {
        nal_units: Vec<codec_h264::nalu::NalUnit>,
    },
    Vp8 {
        frame: Bytes,
    },
    Vp9 {
        frame: Bytes,
    },
}

impl VideoFrameUnit {
    pub fn units_cnt(&self) -> usize {
        match self {
            Self::H264 { nal_units } => nal_units.len(),
            Self::Vp8 { .. } | Self::Vp9 { .. } => 1,
        }
    }

    pub fn bytes_cnt(&self, delimiter_size: usize) -> usize {
        match self {
            Self::H264 { nal_units } => nal_units
                .iter()
                .map(|item| item.encoded_len())
                .sum::<usize>()
                .checked_add(nal_units.len().checked_mul(delimiter_size).unwrap())
                .unwrap(),
            Self::Vp8 { frame } | Self::Vp9 { frame } => frame.len(),
        }
    }

    pub fn has_idr(&self) -> bool {
        match self {
            Self::H264 { nal_units } => nal_units
                .iter()
                .any(|v| matches!(v.header.nal_unit_type, NALUType::IDRSlice)),
            Self::Vp8 { frame } => Vp8FrameHeader::inspect(frame).is_ok_and(|h| h.is_keyframe()),
            Self::Vp9 { frame } => inspect_vp9_sample(frame).is_ok_and(|h| h.is_keyframe()),
        }
    }
}
