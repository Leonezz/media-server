pub mod reader;
pub mod writer;

use codec_av1::{
    av1c::Av1CodecConfigurationRecord,
    obu::encode_av1_obus,
    seq::{Av1Profile, Av1SequenceHeader, inspect_av1_sample},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu_type::NALUType,
};
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord,
    nalu::HevcNaluType,
    params::{HevcPps, HevcSps, HevcVps},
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
use wire_codec::WireEncode;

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
pub struct HevcVideoConfig {
    pub vps: Option<HevcVps>,
    pub sps: Option<HevcSps>,
    pub pps: Option<HevcPps>,
    pub hvcc: Option<HevcDecoderConfigurationRecord>,
}

impl HevcVideoConfig {
    pub fn has_vps(&self) -> bool {
        self.vps.is_some()
            || self.hvcc.as_ref().is_some_and(|h| {
                h.arrays
                    .iter()
                    .any(|a| a.nal_unit_type == HevcNaluType::VpsNut)
            })
    }

    pub fn has_pps(&self) -> bool {
        self.pps.is_some()
            || self.hvcc.as_ref().is_some_and(|h| {
                h.arrays
                    .iter()
                    .any(|a| a.nal_unit_type == HevcNaluType::PpsNut)
            })
    }

    /// Return the stored `HEVCDecoderConfigurationRecord`, or synthesize one from `(vps, sps, pps)` if `sps` is present.
    pub fn to_or_get_hvcc(&self) -> Option<HevcDecoderConfigurationRecord> {
        if let Some(ref hvcc) = self.hvcc {
            return Some(hvcc.clone());
        }
        let sps = self.sps.as_ref()?;
        let vps_nalus = self
            .vps
            .as_ref()
            .and_then(|v| v.to_nalu().ok())
            .and_then(|n| n.encode_to_bytes().ok())
            .into_iter()
            .collect();
        let sps_nalus = sps
            .to_nalu()
            .ok()
            .and_then(|n| n.encode_to_bytes().ok())
            .into_iter()
            .collect();
        let pps_nalus = self
            .pps
            .as_ref()
            .and_then(|p| p.to_nalu().ok())
            .and_then(|n| n.encode_to_bytes().ok())
            .into_iter()
            .collect();
        Some(HevcDecoderConfigurationRecord::from_parameter_sets(
            vps_nalus, sps_nalus, pps_nalus, sps,
        ))
    }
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

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Av1VideoConfig {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub sequence_header: Option<Av1SequenceHeader>,
    pub av1c: Av1CodecConfigurationRecord,
}

impl Av1VideoConfig {
    pub fn from_sequence_header(seq: &Av1SequenceHeader, config_obus: Option<Bytes>) -> Self {
        let obus = config_obus.unwrap_or_else(|| {
            seq.to_obu()
                .map(|o| encode_av1_obus(&[o]))
                .unwrap_or_default()
        });
        let av1c = Av1CodecConfigurationRecord::from_sequence_header(seq, obus);
        Self {
            width: Some(seq.max_frame_width.get()),
            height: Some(seq.max_frame_height.get()),
            sequence_header: Some(seq.clone()),
            av1c,
        }
    }

    pub fn from_av1c(av1c: Av1CodecConfigurationRecord) -> Self {
        let seq = av1c.parse_sequence_header();
        let (width, height) = seq.as_ref().map_or((None, None), |s| {
            (
                Some(s.max_frame_width.get()),
                Some(s.max_frame_height.get()),
            )
        });
        Self {
            width,
            height,
            sequence_header: seq,
            av1c,
        }
    }

    pub const fn profile_name(&self) -> &'static str {
        match self.av1c.seq_profile {
            Av1Profile::Main => "Main",
            Av1Profile::High => "High",
            Av1Profile::Professional => "Professional",
        }
    }

    pub const fn chroma_format_name(&self) -> &'static str {
        match (
            self.av1c.mono_chrome,
            self.av1c.chroma_subsampling_x,
            self.av1c.chroma_subsampling_y,
        ) {
            (true, _, _) => "Monochrome",
            (false, true, true) => "Chroma420",
            (false, true, false) => "Chroma422",
            (false, false, _) => "Chroma444",
        }
    }
}

#[derive(Debug, Clone)]
pub enum VideoConfig {
    H264(Box<H264VideoConfig>),
    Hevc(Box<HevcVideoConfig>),
    Av1(Box<Av1VideoConfig>),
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
            Self::Hevc(cfg) => cfg
                .sps
                .as_ref()
                .map(|sps| (sps.cropped_width(), sps.cropped_height())),
            Self::Av1(cfg) => cfg.width.zip(cfg.height).or_else(|| {
                cfg.sequence_header
                    .as_ref()
                    .map(|s| (s.max_frame_width.get(), s.max_frame_height.get()))
            }),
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
            Self::Hevc(cfg) => cfg.hvcc.as_ref().map(|rec| rec.length_size.byte_len()),
            Self::Av1(_) | Self::Vp8(_) | Self::Vp9(_) => None,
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

impl From<HevcVideoConfig> for VideoConfig {
    fn from(value: HevcVideoConfig) -> Self {
        Self::Hevc(Box::new(value))
    }
}

impl From<HevcDecoderConfigurationRecord> for VideoConfig {
    fn from(value: HevcDecoderConfigurationRecord) -> Self {
        let vps = value
            .first_nalu_of_type(HevcNaluType::VpsNut)
            .and_then(|n| HevcVps::from_nalu(&n).ok());
        let sps = value
            .first_nalu_of_type(HevcNaluType::SpsNut)
            .and_then(|n| HevcSps::from_nalu(&n).ok());
        let pps = value
            .first_nalu_of_type(HevcNaluType::PpsNut)
            .and_then(|n| HevcPps::from_nalu(&n).ok());
        Self::from(HevcVideoConfig {
            vps,
            sps,
            pps,
            hvcc: Some(value),
        })
    }
}

impl From<Av1VideoConfig> for VideoConfig {
    fn from(value: Av1VideoConfig) -> Self {
        Self::Av1(Box::new(value))
    }
}

impl From<Av1CodecConfigurationRecord> for VideoConfig {
    fn from(value: Av1CodecConfigurationRecord) -> Self {
        Self::from(Av1VideoConfig::from_av1c(value))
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
            VideoConfig::Hevc(_) => VideoCodecCommon::HEVC,
            VideoConfig::Av1(_) => VideoCodecCommon::AV1,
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
    Hevc {
        nal_units: Vec<codec_hevc::nalu::HevcNalUnit>,
    },
    Av1 {
        frame: Bytes,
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
            Self::Hevc { nal_units } => nal_units.len(),
            Self::Av1 { .. } | Self::Vp8 { .. } | Self::Vp9 { .. } => 1,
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
            Self::Hevc { nal_units } => nal_units
                .iter()
                .map(|item| item.encoded_len())
                .sum::<usize>()
                .checked_add(nal_units.len().checked_mul(delimiter_size).unwrap())
                .unwrap(),
            Self::Av1 { frame } | Self::Vp8 { frame } | Self::Vp9 { frame } => frame.len(),
        }
    }

    pub fn has_idr(&self) -> bool {
        match self {
            Self::H264 { nal_units } => nal_units
                .iter()
                .any(|v| matches!(v.header.nal_unit_type, NALUType::IDRSlice)),
            Self::Hevc { nal_units } => nal_units.iter().any(|v| v.header.nal_unit_type.is_irap()),
            Self::Av1 { frame } => {
                inspect_av1_sample(frame.clone()).is_ok_and(|info| info.is_keyframe)
            }
            Self::Vp8 { frame } => Vp8FrameHeader::inspect(frame).is_ok_and(|h| h.is_keyframe()),
            Self::Vp9 { frame } => inspect_vp9_sample(frame).is_ok_and(|h| h.is_keyframe()),
        }
    }
}
