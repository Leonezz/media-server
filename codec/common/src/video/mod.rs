mod parameter_sets;
pub use codec_h26x::{
    ParameterCommit, ParameterEffect, ParameterKey, ParameterKind, ParameterPhase,
};
pub use parameter_sets::{
    InbandAvcParameterSets, InbandParameterSets, ParameterEvent, ParameterSetsRef,
};
pub mod reader;
pub mod writer;

use bytes::Bytes;
use codec_av1::{
    av1c::Av1CodecConfigurationRecord,
    seq::{Av1Profile, Av1SequenceHeader, inspect_av1_sample},
};
use codec_av2::assembly::{Av2FrameConfig, Av2TemporalUnit};
use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord,
    nalu::{HevcAccessUnitHeaders, HevcNaluType},
    params::{HevcPps, HevcSps, HevcVps},
};
use codec_vp8::{
    frame::{Vp8Frame, Vp8KeyFrameHeader},
    vpcc::{VpCodecConfigurationRecord, VpLevel},
};
use codec_vp9::{
    config::{inspect_vp9_sample, vpcc_from_vp9_intra_info},
    header::{Vp9IntraFrameInfo, Vp9Profile},
};
use codec_vvc::{VvcAccessUnit, VvcConfig};
use wire_codec::{WireDecode, WireEncode};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    FrameType, MediaFrameTimestamp,
    errors::{CodecCommonError, CodecCommonResult},
};

pub use codec_identity::VideoCodecCommon;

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
                h.first_base_nalu_of_type(HevcNaluType::VpsNut)
                    .is_ok_and(|v| v.is_some())
            })
    }

    pub fn has_pps(&self) -> bool {
        self.pps.is_some()
            || self.hvcc.as_ref().is_some_and(|h| {
                h.first_base_nalu_of_type(HevcNaluType::PpsNut)
                    .is_ok_and(|v| v.is_some())
            })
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
            vpcc: VpCodecConfigurationRecord {
                level: VpLevel::estimate_for_picture(kf.width.get().into(), kf.height.get().into()),
                ..VpCodecConfigurationRecord::vp8_default()
            },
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
pub struct Vp9VideoConfig {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub vpcc: VpCodecConfigurationRecord,
}

impl Vp9VideoConfig {
    pub fn from_intra_info(
        profile: Vp9Profile,
        info: &Vp9IntraFrameInfo,
    ) -> CodecCommonResult<Self> {
        Ok(Self {
            width: Some(info.render_width.get()),
            height: Some(info.render_height.get()),
            vpcc: vpcc_from_vp9_intra_info(profile, info, None)?,
        })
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
    pub fn from_sequence_header(
        seq: &Av1SequenceHeader,
        config_obus: Option<Bytes>,
    ) -> CodecCommonResult<Self> {
        let av1c = if let Some(raw) = config_obus.filter(|raw| !raw.is_empty()) {
            let av1c = Av1CodecConfigurationRecord::from_sequence_header(seq, raw);
            if Self::parse_header(&av1c)?.as_ref() != Some(seq) {
                return Err(CodecCommonError::InvalidParameterSets(
                    "conflicting AV1 sequence header",
                ));
            }
            av1c
        } else {
            Av1CodecConfigurationRecord::from_parsed_sequence_header(seq).ctx(
                CodecCommonError::Av1Codec,
                |e| {
                    frame!(
                        "codec.synthesize_av1_config",
                        width = seq.max_frame_width.get(),
                        height = seq.max_frame_height.get()
                    )
                    .with_reason(e.diagnostic())
                },
            )?
        };
        Ok(Self::new(av1c, Some(seq.clone())))
    }

    pub fn from_av1c(av1c: Av1CodecConfigurationRecord) -> CodecCommonResult<Self> {
        let seq = Self::parse_header(&av1c)?;
        Ok(Self::new(av1c, seq))
    }

    fn parse_header(
        av1c: &Av1CodecConfigurationRecord,
    ) -> CodecCommonResult<Option<Av1SequenceHeader>> {
        av1c.parse_sequence_header()
            .ctx(CodecCommonError::Av1Codec, |e| {
                frame!("codec.read_av1_config", bytes = av1c.config_obus.len())
                    .with_reason(e.diagnostic())
            })
    }

    fn new(av1c: Av1CodecConfigurationRecord, sequence_header: Option<Av1SequenceHeader>) -> Self {
        Self {
            width: sequence_header.as_ref().map(|s| s.max_frame_width.get()),
            height: sequence_header.as_ref().map(|s| s.max_frame_height.get()),
            sequence_header,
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
    Vvc(Box<VvcConfig>),
    Av1(Box<Av1VideoConfig>),
    Av2(Box<Av2FrameConfig>),
    Vp8(Vp8VideoConfig),
    Vp9(Vp9VideoConfig),
}

impl VideoConfig {
    /// VVC APS updates and AV2 MFH selections can keep the earlier pictures
    /// of the same GOP usable while changing the active decoder state.
    /// This does not imply that the two configuration snapshots are equal.
    pub fn is_inband_update(&self, next: &Self) -> bool {
        match (self, next) {
            (Self::Vvc(old), Self::Vvc(new)) => old.same_base_sets(new) && old != new,
            (Self::Av2(old), Self::Av2(new)) => old.is_inband_mfh_update(new),
            _ => false,
        }
    }

    /// Restore each sample's in-band state when replaying a GOP, including
    /// VVC APS timing and the AV2 MFH actually selected by that sample.
    pub fn update_for_sample(&self, sample: &VideoFrameUnit) -> Option<Self> {
        match (self, sample) {
            (Self::Vvc(prior), VideoFrameUnit::Vvc { unit })
                if prior.as_ref() != unit.config() && prior.same_base_sets(unit.config()) =>
            {
                Some(Self::from(unit.config().clone()))
            }
            (Self::Av2(prior), VideoFrameUnit::Av2 { unit }) => unit
                .config()
                .filter(|next| prior.is_inband_mfh_update(next))
                .cloned()
                .map(Self::from),
            _ => None,
        }
    }

    /// Decoder equivalence is stricter than matching dimensions and codec names.
    pub fn same_decoder_config(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::H264(a), Self::H264(b)) => {
                use parameter_sets::same_avc_bits;
                fn same<T: WireEncode>(a: Option<&T>, b: Option<&T>) -> bool {
                    match (a, b) {
                        (None, None) => true,
                        (Some(a), Some(b)) => {
                            matches!((a.encode_to_bytes(), b.encode_to_bytes()), (Ok(a), Ok(b)) if a == b)
                        }
                        _ => false,
                    }
                }
                same(
                    a.avc_decoder_configuration_record.as_ref(),
                    b.avc_decoder_configuration_record.as_ref(),
                ) && same_avc_bits(&a.sps, &b.sps)
                    && same_avc_bits(&a.pps, &b.pps)
                    && same_avc_bits(&a.sps_ext, &b.sps_ext)
            }
            (Self::Hevc(a), Self::Hevc(b)) => a == b,
            (Self::Vvc(a), Self::Vvc(b)) => a == b,
            (Self::Av2(a), Self::Av2(b)) => a.same_decoder_config(b),
            (Self::Vp8(a), Self::Vp8(b)) => a == b,
            (Self::Vp9(a), Self::Vp9(b)) => a == b,
            (Self::Av1(a), Self::Av1(b)) => a == b,
            _ => false,
        }
    }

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
            Self::Vvc(cfg) => Some((cfg.width(), cfg.height())),
            // Sequence maxima can differ from every displayed picture.
            Self::Av2(_) => None,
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
    /// codecs with a supported length declaration. An elementary VVC
    /// configuration carries no container-specific length field.
    pub fn nalu_length_size(&self) -> Option<u8> {
        match self {
            Self::H264(cfg) => cfg
                .avc_decoder_configuration_record
                .as_ref()
                .and_then(|rec| rec.length_size_minus_one.checked_add(1)),
            Self::Hevc(cfg) => cfg.hvcc.as_ref().map(|rec| rec.length_size.byte_len()),
            Self::Vvc(_) | Self::Av1(_) | Self::Av2(_) | Self::Vp8(_) | Self::Vp9(_) => None,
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
        let pps = value
            .picture_parameter_sets
            .first()
            .map(|v| v.parameter_set.clone());
        let sps = value.primary_sps().cloned();
        let sps_ext = value
            .sps_ext_related
            .as_ref()
            .and_then(|ext| {
                ext.extensions().iter().find(|e| {
                    sps.as_ref().is_some_and(|s| {
                        e.seq_parameter_set_id == u64::from(s.seq_parameter_set_id)
                    })
                })
            })
            .cloned();

        Self::from(H264VideoConfig {
            sps,
            pps,
            sps_ext,
            avc_decoder_configuration_record: Some(value),
        })
    }
}

impl From<HevcVideoConfig> for VideoConfig {
    fn from(value: HevcVideoConfig) -> Self {
        Self::Hevc(Box::new(value))
    }
}

impl From<VvcConfig> for VideoConfig {
    fn from(value: VvcConfig) -> Self {
        Self::Vvc(Box::new(value))
    }
}

impl From<Av2FrameConfig> for VideoConfig {
    fn from(value: Av2FrameConfig) -> Self {
        Self::Av2(Box::new(value))
    }
}

impl From<Av1VideoConfig> for VideoConfig {
    fn from(value: Av1VideoConfig) -> Self {
        Self::Av1(Box::new(value))
    }
}

impl TryFrom<Av1CodecConfigurationRecord> for VideoConfig {
    type Error = CodecCommonError;

    fn try_from(value: Av1CodecConfigurationRecord) -> CodecCommonResult<Self> {
        Ok(Self::from(Av1VideoConfig::from_av1c(value)?))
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
            VideoConfig::Vvc(_) => VideoCodecCommon::VVC,
            VideoConfig::Av1(_) => VideoCodecCommon::AV1,
            VideoConfig::Av2(_) => VideoCodecCommon::AV2,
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
    /// An assembled picture with its active parameter sets.
    Vvc {
        unit: Box<VvcAccessUnit<()>>,
    },
    /// A temporal unit may carry several coded frames for one output time.
    Av2 {
        unit: Box<Av2TemporalUnit>,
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
    /// The codec of the payload, independent of the declared frame metadata.
    pub const fn codec_id(&self) -> VideoCodecCommon {
        match self {
            Self::H264 { .. } => VideoCodecCommon::AVC,
            Self::Hevc { .. } => VideoCodecCommon::HEVC,
            Self::Vvc { .. } => VideoCodecCommon::VVC,
            Self::Av2 { .. } => VideoCodecCommon::AV2,
            Self::Av1 { .. } => VideoCodecCommon::AV1,
            Self::Vp8 { .. } => VideoCodecCommon::VP8,
            Self::Vp9 { .. } => VideoCodecCommon::VP9,
        }
    }

    pub fn units_cnt(&self) -> usize {
        match self {
            Self::H264 { nal_units } => nal_units.len(),
            Self::Hevc { nal_units } => nal_units.len(),
            Self::Vvc { unit } => unit.units().len(),
            Self::Av2 { unit } => unit.obus().len(),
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
            Self::Vvc { unit } => {
                unit.units()
                    .iter()
                    .enumerate()
                    .fold(0usize, |size, (index, (nal, ()))| {
                        let zero = delimiter_size
                            == codec_vvc::VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN - 1
                            && nal.header().nal_unit_type.requires_zero_byte(index == 0);
                        size.saturating_add(delimiter_size)
                            .saturating_add(usize::from(zero))
                            .saturating_add(nal.encoded_len())
                    })
            }
            Self::Av2 { unit } => unit.encoded_len(),
            Self::Av1 { frame } | Self::Vp8 { frame } | Self::Vp9 { frame } => frame.len(),
        }
    }

    /// Decide from the coded picture. Container and transport flags can be
    /// absent, stale, or describe a recovery interval that still needs preroll.
    pub fn is_random_access(&self) -> bool {
        match self {
            Self::Hevc { nal_units } => {
                HevcAccessUnitHeaders::from_nalus(nal_units).is_random_access()
            }
            Self::Vvc { unit } => unit.can_start_stream(),
            Self::Av2 { unit } => unit.is_closed_random_access(),
            Self::H264 { nal_units } => codec_h264::nalu::is_random_access(nal_units),
            Self::Av1 { frame } => {
                inspect_av1_sample(frame.clone()).is_ok_and(|info| info.is_keyframe)
            }
            Self::Vp8 { frame } => {
                Vp8Frame::decode_exact(frame.clone()).is_ok_and(|f| f.header.is_keyframe())
            }
            Self::Vp9 { frame } => inspect_vp9_sample(frame).is_ok_and(|h| h.is_keyframe()),
        }
    }
}

#[cfg(test)]
mod tests {
    use codec_h264::{
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use wire_codec::WireDecode;

    use super::*;

    #[test]
    fn vvc_idr_requiring_an_earlier_suffix_aps_is_not_a_replay_boundary() {
        use codec_vvc::{VvcAccessUnit, VvcAnnexB, VvcNalUnit, VvcNaluHeader, VvcNaluType};
        let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
            "../../../../analyzer/inputs/tests/vtm.vvc"
        )))
        .unwrap();
        let mut idr: Vec<_> = stream.units()[..7]
            .iter()
            .map(|entry| entry.nal.clone())
            .collect();
        let suffix = VvcNalUnit::try_new(
            VvcNaluHeader::new(VvcNaluType::SuffixApsNut),
            idr[3].payload().clone(),
        )
        .unwrap();
        let mut first = idr.clone();
        first.push(suffix);
        let prior = VvcAccessUnit::try_new(None, first)
            .unwrap()
            .config_after_picture()
            .unwrap();
        idr.remove(3);
        let unit = VvcAccessUnit::try_new(Some(prior), idr).unwrap();
        assert!(unit.is_random_access());
        let sample = VideoFrameUnit::Vvc {
            unit: Box::new(unit),
        };
        assert!(!sample.is_random_access());
    }

    #[test]
    fn vvc_sample_round_trips_only_one_assembled_picture() {
        use bytes::BytesMut;
        use wire_codec::{ByteWriter, NaluPackaging, WireEncodeWith};
        let source =
            Bytes::from_static(include_bytes!("../../../../analyzer/inputs/tests/vtm.vvc"));
        let stream = codec_vvc::VvcAnnexB::decode_exact(source.clone()).unwrap();
        let first = source.slice(..stream.units()[7].packet.start);
        let annex_b = NaluPackaging::AnnexB {
            four_byte_start_code: false,
        };
        let parse = |bytes, packaging| {
            reader::parse_nal_units_zero_copy(bytes, VideoCodecCommon::VVC, packaging)
        };
        let picture = parse(first, annex_b).unwrap();
        let VideoFrameUnit::Vvc { unit } = &picture else {
            panic!()
        };
        assert!(picture.is_random_access());
        assert_eq!(picture.units_cnt(), 7);
        let cfg = VideoConfig::from(unit.config().clone());
        assert_eq!(cfg.dimensions(), Some((128, 96)));
        assert_eq!(cfg.nalu_length_size(), None);
        assert_eq!(VideoCodecCommon::from(&cfg), VideoCodecCommon::VVC);
        assert!(parse(source, annex_b).is_err());
        for format in [
            annex_b,
            NaluPackaging::AnnexB {
                four_byte_start_code: true,
            },
            NaluPackaging::LengthPrefixed { len_bytes: 2 },
            NaluPackaging::LengthPrefixed { len_bytes: 4 },
        ] {
            let bytes = picture.encode_with_to_bytes(format).unwrap();
            assert_eq!(bytes.len(), picture.encoded_size_hint_with(&format));
            let VideoFrameUnit::Vvc { unit: read } = parse(bytes, format).unwrap() else {
                panic!()
            };
            assert_eq!(read.units(), unit.units());
            assert!(cfg.same_decoder_config(&VideoConfig::from(read.config().clone())));
        }
        let mut prefix = BytesMut::from(&b"prefix"[..]);
        assert!(
            picture
                .encode_with(
                    &mut ByteWriter::new(&mut prefix),
                    NaluPackaging::LengthPrefixed { len_bytes: 3 }
                )
                .is_err()
        );
        assert_eq!(prefix.as_ref(), b"prefix");
    }

    #[test]
    fn av2_sample_counts_and_replays_the_original_length_fields() {
        use wire_codec::NaluPackaging;
        let data = Bytes::from_static(include_bytes!(
            "../../../../analyzer/inputs/tests/svt-av2.ivf"
        ));
        let parse = |bytes| {
            reader::parse_nal_units_zero_copy(
                bytes,
                VideoCodecCommon::AV2,
                NaluPackaging::AnnexB {
                    four_byte_start_code: false,
                },
            )
        };
        let first = data.slice(44..286);
        let picture = parse(first.clone()).unwrap();
        let VideoFrameUnit::Av2 { unit } = &picture else {
            panic!()
        };
        assert_eq!(picture.units_cnt(), 3);
        assert_eq!(picture.bytes_cnt(4), first.len());
        assert_eq!(picture.encode_to_bytes().unwrap(), first);
        let cfg = VideoConfig::from(unit.config().unwrap().clone());
        assert_eq!(VideoCodecCommon::from(&cfg), VideoCodecCommon::AV2);
        assert_eq!(cfg.dimensions(), None);
        assert!(cfg.same_decoder_config(&cfg.clone()));
        assert!(parse([first.as_ref(), first.as_ref()].concat().into()).is_err());
        assert!(parse(data.slice(298..551)).is_err());
    }

    #[test]
    fn layered_hvcc_keeps_the_wire_arrays_and_only_installs_layer_zero() {
        use codec_hevc::{nalu::HevcLayerId, params::HevcVps};
        use std::num::NonZeroU32;

        let dim = NonZeroU32::new(64).unwrap();
        let sps = HevcSps::minimal_main(dim, dim, Default::default());
        let mut other = sps.clone();
        other.pic_width_in_luma_samples = NonZeroU32::new(128).unwrap();
        let upper = |mut n: codec_hevc::nalu::HevcNalUnit| {
            n.header.layer_id = HevcLayerId::try_new(1).unwrap();
            n.encode_to_bytes().unwrap()
        };
        let foreign_pps = upper(HevcPps::default().to_nalu());
        let foreign_vps = upper(HevcVps::default().to_nalu());
        let mut record = HevcDecoderConfigurationRecord::try_from_parameter_sets(
            vec![foreign_vps.clone()],
            vec![
                upper(other.to_nalu()),
                sps.to_nalu().encode_to_bytes().unwrap(),
            ],
            vec![foreign_pps.clone()],
            &sps,
        )
        .unwrap();
        let VideoConfig::Hevc(active) = VideoConfig::try_from(record.clone()).unwrap() else {
            unreachable!()
        };
        assert_eq!(active.sps.as_ref(), Some(&sps));
        assert_eq!(active.hvcc.as_ref(), Some(&record));
        assert!(!active.has_vps());
        assert!(!active.has_pps());
        assert!(
            VideoConfig::from_inband_hevc(
                &[],
                &[sps.to_nalu().encode_to_bytes().unwrap()],
                &[foreign_pps]
            )
            .unwrap()
            .is_none()
        );

        // Layer filtering must never bypass the declared array type.
        record.arrays[1].nalus[0] = foreign_vps;
        assert!(VideoConfig::try_from(record).is_err());
    }

    #[test]
    fn layered_access_units_only_restart_at_a_base_picture() {
        use codec_hevc::nalu::{HevcLayerId, HevcNalUnit, HevcNaluHeader};
        let nal = |kind, layer| {
            let mut header = HevcNaluHeader::new(kind);
            header.layer_id = HevcLayerId::try_new(layer).unwrap();
            HevcNalUnit::new(header, Bytes::from_static(&[0x80]))
        };
        let upper = nal(HevcNaluType::IdrWRadl, 1);
        let unit = |nal_units| VideoFrameUnit::Hevc { nal_units };
        assert!(!unit(vec![upper.clone()]).is_random_access());
        assert!(!unit(vec![nal(HevcNaluType::TrailR, 0)]).is_random_access());
        assert!(!unit(vec![upper.clone(), nal(HevcNaluType::TrailR, 0)]).is_random_access());
        assert!(unit(vec![upper, nal(HevcNaluType::IdrWRadl, 0)]).is_random_access());
    }

    #[test]
    fn hvcc_installs_the_pps_chain_without_skipping_other_broken_entries() {
        use codec_hevc::{errors::HevcCodecError, params::HevcSpsId};
        use std::num::NonZeroU32;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let dim = NonZeroU32::new(192).unwrap();
        let sps = HevcSps::minimal_main(dim, dim, Default::default());
        let mut other = sps.clone();
        other.sps_id = HevcSpsId::try_new(1).unwrap();
        other.pic_width_in_luma_samples = NonZeroU32::new(384).unwrap();
        let mut record = HevcDecoderConfigurationRecord::try_from_parameter_sets(
            vec![],
            vec![
                other.to_nalu().encode_to_bytes().unwrap(),
                sps.to_nalu().encode_to_bytes().unwrap(),
            ],
            vec![HevcPps::default().to_nalu().encode_to_bytes().unwrap()],
            &sps,
        )
        .unwrap();
        record.length_size = codec_hevc::hvcc::HevcNaluLengthSize::TwoBytes;
        let value = VideoConfig::try_from(record.clone()).unwrap();
        assert_eq!(value.dimensions(), Some((192, 192)));
        let VideoConfig::Hevc(cfg) = value else {
            unreachable!()
        };
        assert_eq!(cfg.hvcc.as_ref(), Some(&record));
        assert!(cfg.vps.is_none());

        let mut broken = record.clone();
        broken.arrays[1].nalus.push(Bytes::from_static(&[0x44, 1]));
        let raw = broken.encode_to_bytes().unwrap();
        let parsed = HevcDecoderConfigurationRecord::decode_exact(raw).unwrap();
        assert_eq!(parsed, broken);
        let error = VideoConfig::try_from(parsed).unwrap_err();
        assert!(find_source::<HevcCodecError>(&error).is_some());
        let report = DiagnosticReport::capture(&error).to_string();
        for part in [
            "codec.read_hvcc",
            "length_size=2",
            "codec.hevc_parameter",
            "kind=pps",
            "array=1",
            "index=1",
        ] {
            assert!(report.contains(part), "{report}");
        }

        let mut conflict = record.clone();
        other.sps_id = HevcSpsId::ZERO;
        conflict.arrays[0].nalus[0] = other.to_nalu().encode_to_bytes().unwrap();
        let error = VideoConfig::try_from(conflict).unwrap_err();
        assert_eq!(
            DiagnosticReport::capture(&error).code(),
            "codec.hevc_conflict"
        );
        record.arrays[0].nalus.pop();
        let error = VideoConfig::try_from(record.clone()).unwrap_err();
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "codec.hevc_reference");
        assert!(report.to_string().contains("target_id=0"));
        record.arrays.clear();
        let empty = VideoConfig::try_from(record).unwrap();
        assert_eq!(empty.dimensions(), None);
        assert_eq!(empty.nalu_length_size(), Some(2));
    }

    #[test]
    fn av1_configuration_keeps_absence_corruption_and_synthesis_errors_distinct() {
        use codec_av1::{
            errors::Av1CodecError,
            seq::{Av1ColorConfig, Av1Level, Av1Tier},
        };
        use std::num::NonZeroU32;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let empty = VideoConfig::try_from(Av1CodecConfigurationRecord::default()).unwrap();
        assert_eq!(empty.dimensions(), None);
        let mut seq = Av1SequenceHeader {
            seq_profile: Av1Profile::Main,
            still_picture: false,
            reduced_still_picture_header: true,
            seq_level_idx_0: Av1Level::LEVEL_4_0,
            seq_tier_0: Av1Tier::Main,
            initial_display_delay_minus_1_0: None,
            max_frame_width: NonZeroU32::new(640).unwrap(),
            max_frame_height: NonZeroU32::new(360).unwrap(),
            color_config: Av1ColorConfig::default(),
            film_grain_params_present: false,
            tools: Default::default(),
        };
        let err = Av1VideoConfig::from_sequence_header(&seq, None).unwrap_err();
        assert!(matches!(
            find_source::<Av1CodecError>(&err),
            Some(Av1CodecError::InvalidSequenceHeader { .. })
        ));
        assert_eq!(
            DiagnosticReport::capture(&err).frames()[0].operation(),
            "codec.synthesize_av1_config"
        );

        seq.still_picture = true;
        let mut config = Av1VideoConfig::from_sequence_header(&seq, None).unwrap();
        let raw = config.av1c.config_obus.clone();
        seq.max_frame_width = NonZeroU32::new(1280).unwrap();
        assert!(matches!(
            Av1VideoConfig::from_sequence_header(&seq, Some(raw)),
            Err(CodecCommonError::InvalidParameterSets(_))
        ));
        config.av1c.config_obus = Bytes::from_static(&[0x0a, 1, 0xe0]);
        let record = config.av1c.clone();
        for error in [
            VideoConfig::from(config)
                .validate_parameter_sets()
                .unwrap_err(),
            VideoConfig::try_from(record.clone()).unwrap_err(),
            reader::parse_to_nal_units(&record.config_obus, VideoCodecCommon::AV1, None)
                .unwrap_err(),
        ] {
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "av1.profile");
            assert_eq!(report.frames().len(), 2);
            assert_eq!(report.frames()[1].operation(), "av1.decode_obu");
        }
    }

    #[test]
    fn full_video_samples_reject_truncated_vp8_and_damaged_later_vp9_frames() {
        use codec_vp8::errors::Vp8CodecError;
        use codec_vp9::errors::Vp9CodecError;
        use yams_diagnostics::{Diagnostic, find_source};

        let vp8 = reader::parse_to_nal_units(&[0x51, 0, 0, 0x55], VideoCodecCommon::VP8, None)
            .unwrap_err();
        assert!(matches!(
            find_source::<Vp8CodecError>(&vp8),
            Some(Vp8CodecError::TruncatedPartition0 {
                declared: 2,
                actual: 1,
                ..
            })
        ));
        assert_eq!(vp8.diagnostic().unwrap().code(), "vp8.truncated_partition");
        let vp9 =
            reader::parse_to_nal_units(&[0x8b, 0, 0xc1, 1, 1, 0xc1], VideoCodecCommon::VP9, None)
                .unwrap_err();
        assert!(
            matches!(find_source::<Vp9CodecError>(&vp9), Some(Vp9CodecError::FrameHeader { index: 1, source }) if matches!(**source, Vp9CodecError::InvalidFrameMarker(0)))
        );
        assert_eq!(vp9.diagnostic().unwrap().code(), "vp9.frame_marker");
        let report = yams_diagnostics::DiagnosticReport::capture(&vp9);
        assert_eq!(report.code(), "vp9.frame_marker");
        assert!(report.to_string().contains("frame_index=1"));
        assert_eq!(report.frames()[0].operation(), "codec.decode_sample");
        assert!(report.frames()[0].location().file().ends_with("reader.rs"));
    }

    pub(super) fn avc_pair() -> (NalUnit, NalUnit) {
        let sps = NalUnit::decode_exact(Bytes::from_static(&[
            0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
            0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
        ]))
        .unwrap();
        let pps =
            NalUnit::decode_exact(Bytes::from_static(&[0x68, 0xCB, 0x83, 0xCB, 0x20])).unwrap();
        (sps, pps)
    }

    #[test]
    fn avc_rolls_back_a_broken_batch_and_defers_sets_after_the_first_slice() {
        let (sps, pps) = avc_pair();
        let mut updated = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
        updated.pic_init_qp_minus26 += 1;
        let replacement = updated.try_to_nalu().unwrap();
        let bad = NalUnit::decode_exact(Bytes::from_static(&[0x68])).unwrap();
        let picture = NalUnit::decode_exact(Bytes::from_static(&[0x65, 0x88])).unwrap();
        let mut sets = InbandAvcParameterSets::default();
        assert!(sets.observe(None, &[pps.clone(), sps]).unwrap().is_some());
        assert!(sets.observe(None, &[replacement.clone(), bad]).is_err());
        assert!(sets.observe(None, &[pps]).unwrap().is_none());
        assert!(
            sets.observe(None, &[picture.clone(), replacement])
                .unwrap()
                .is_none()
        );
        let next = sets
            .observe(None, std::slice::from_ref(&picture))
            .unwrap()
            .unwrap();
        assert_eq!(
            next.picture_parameter_sets[0]
                .parameter_set
                .pic_init_qp_minus26,
            updated.pic_init_qp_minus26
        );
        assert!(sets.observe(None, &[picture]).unwrap().is_none());
    }

    #[test]
    fn avc_events_preserve_input_ordinals_and_snapshot_before_a_delayed_replacement() {
        use ParameterEffect::{Installed, Unchanged};
        use ParameterPhase::{Description, Prefix, Tail};

        let (sps, pps) = avc_pair();
        let mut p = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
        let s = Sps::try_from(&sps).unwrap();
        let base = VideoConfig::from(AvcDecoderConfigurationRecord::try_from((&s, &p)).unwrap());
        let initial = p.try_to_nalu().unwrap();
        p.pic_init_qp_minus26 += 1;
        let replacement = p.try_to_nalu().unwrap();
        let picture = NalUnit::decode_exact(Bytes::from_static(&[0x65, 0x88])).unwrap();
        let sample = VideoFrameUnit::H264 {
            nal_units: vec![
                replacement.clone(),
                s.try_to_nalu().unwrap(),
                picture.clone(),
                initial.clone(),
            ],
        };
        let next = VideoFrameUnit::H264 {
            nal_units: vec![picture],
        };

        let mut changes = Vec::new();
        let mut snapshots = Vec::new();
        let mut record = |event: ParameterEvent<'_>| match event {
            ParameterEvent::Change {
                phase,
                ordinal,
                effect,
            } => changes.push((phase, ordinal, effect)),
            ParameterEvent::Snapshot {
                phase,
                sets: ParameterSetsRef::Avc(sets),
            } => snapshots.push((phase, changes.len(), sets.clone())),
            _ => panic!("wrong codec"),
        };
        let mut observed = InbandParameterSets::from_config_with(&base, &mut record).unwrap();
        let mut plain = InbandParameterSets::from_config(&base).unwrap();
        for unit in [&sample, &next] {
            let actual = observed
                .observe_with(&base, unit, &mut record)
                .unwrap()
                .unwrap();
            assert!(actual.same_decoder_config(&plain.observe(&base, unit).unwrap().unwrap()));
        }
        assert!(
            observed
                .observe_with(&base, &next, |_| panic!("no pending changes"))
                .unwrap()
                .is_none()
        );
        let sps = ParameterKey::new(ParameterKind::Sps, 0);
        let pps = ParameterKey::new(ParameterKind::Pps, 0);
        assert_eq!(
            changes,
            [
                (Description, 0, Installed(sps)),
                (Description, 1, Installed(pps)),
                (Prefix, 1, Unchanged(sps)),
                (Prefix, 0, Installed(pps)),
                (Tail, 3, Installed(pps)),
            ]
        );
        let pictures: Vec<_> = snapshots
            .iter()
            .map(|(phase, count, sets)| (*phase, *count, sets.decoder_ebsp(0).unwrap().1))
            .collect();
        assert_eq!(
            pictures,
            [
                (Description, 2, initial.body.as_ref()),
                (Prefix, 4, replacement.body.as_ref()),
                (Tail, 5, initial.body.as_ref()),
                (Prefix, 5, initial.body.as_ref()),
            ]
        );
    }

    #[test]
    fn failed_avc_tail_keeps_the_previous_slot_and_reports_the_original_index() {
        let (sps, pps) = avc_pair();
        let mut p = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
        let s = Sps::try_from(&sps).unwrap();
        let base = VideoConfig::from(AvcDecoderConfigurationRecord::try_from((&s, &p)).unwrap());
        let initial = p.try_to_nalu().unwrap();
        p.pic_init_qp_minus26 += 1;
        let sample = VideoFrameUnit::H264 {
            nal_units: vec![
                p.try_to_nalu().unwrap(),
                NalUnit::decode_exact(Bytes::from_static(&[0x65, 0x88])).unwrap(),
                NalUnit::decode_exact(Bytes::from_static(&[0x68])).unwrap(),
            ],
        };
        let mut observed = InbandParameterSets::from_config(&base).unwrap();
        let mut plain = observed.clone();
        let mut changes = Vec::new();
        let error = observed
            .observe_with(&base, &sample, |event| {
                if let ParameterEvent::Change {
                    phase,
                    ordinal,
                    effect,
                } = event
                {
                    changes.push((phase, ordinal, effect));
                }
            })
            .unwrap_err();
        let expected = plain.observe(&base, &sample).unwrap_err();
        assert_eq!(error.to_string(), expected.to_string());
        assert_eq!(
            changes,
            [
                (
                    ParameterPhase::Prefix,
                    0,
                    ParameterEffect::Installed(ParameterKey::new(ParameterKind::Pps, 0))
                ),
                (
                    ParameterPhase::Tail,
                    2,
                    ParameterEffect::Rejected {
                        kind: ParameterKind::Pps,
                        id: None
                    }
                ),
            ]
        );
        let repeat = VideoFrameUnit::H264 {
            nal_units: vec![initial],
        };
        assert!(observed.observe(&base, &repeat).unwrap().is_none());
        assert!(plain.observe(&base, &repeat).unwrap().is_none());
    }

    pub(super) fn hevc_recovery() -> (VideoConfig, VideoFrameUnit, VideoFrameUnit) {
        use codec_hevc::nalu::{HevcLayerId, HevcNalUnit};
        use std::num::NonZeroU32;

        let dim = NonZeroU32::new(64).unwrap();
        let sps = HevcSps::minimal_main(dim, dim, Default::default());
        let pps = HevcPps::default().to_nalu();
        let record = HevcDecoderConfigurationRecord::try_from_parameter_sets(
            vec![],
            vec![sps.to_nalu().encode_to_bytes().unwrap()],
            vec![pps.encode_to_bytes().unwrap()],
            &sps,
        )
        .unwrap();
        let base = VideoConfig::try_from(record).unwrap();
        let picture =
            HevcNalUnit::decode_exact(Bytes::from_static(&[0x26, 1, 0xef, 0xca, 0xba])).unwrap();
        let mut upper = picture.clone();
        upper.header.layer_id = HevcLayerId::try_new(1).unwrap();
        // PPS 0 with an unsupported POC reset extension.
        let unsupported = HevcNalUnit::decode_exact(Bytes::from_static(&[
            0x44, 1, 0xc5, 0xf5, 0x81, 0x15, 2, 0xa0,
        ]))
        .unwrap();
        let sample = VideoFrameUnit::Hevc {
            nal_units: vec![upper, unsupported, picture.clone(), pps],
        };
        let next = VideoFrameUnit::Hevc {
            nal_units: vec![picture],
        };
        (base, sample, next)
    }

    #[test]
    fn hevc_invalidation_and_delayed_recovery_follow_the_first_base_picture() {
        use ParameterPhase::{Description, Prefix, Tail};

        let (base, sample, next) = hevc_recovery();
        let mut changes = Vec::new();
        let mut snapshots = Vec::new();
        let mut capture = |event: ParameterEvent<'_>| match event {
            ParameterEvent::Change {
                phase,
                ordinal,
                effect,
            } => changes.push((phase, ordinal, effect)),
            ParameterEvent::Snapshot {
                phase,
                sets: ParameterSetsRef::Hevc(sets),
            } => snapshots.push((phase, sets.decoder_parameters(0).is_some())),
            _ => panic!("wrong codec"),
        };
        let mut observed = InbandParameterSets::from_config_with(&base, &mut capture).unwrap();
        let mut plain = InbandParameterSets::from_config(&base).unwrap();
        assert!(
            observed
                .observe_with(&base, &sample, &mut capture)
                .unwrap()
                .is_none()
        );
        assert!(plain.observe(&base, &sample).unwrap().is_none());
        let config = observed
            .observe_with(&base, &next, &mut capture)
            .unwrap()
            .unwrap();
        assert!(config.same_decoder_config(&plain.observe(&base, &next).unwrap().unwrap()));
        let slot = ParameterKey::new(ParameterKind::Pps, 0);
        assert_eq!(
            changes,
            [
                (
                    Description,
                    0,
                    ParameterEffect::Installed(ParameterKey::new(ParameterKind::Sps, 0))
                ),
                (Description, 1, ParameterEffect::Installed(slot)),
                (Prefix, 1, ParameterEffect::Invalidated(slot)),
                (Tail, 3, ParameterEffect::Installed(slot)),
            ]
        );
        assert_eq!(
            snapshots,
            [
                (Description, true),
                (Prefix, false),
                (Tail, true),
                (Prefix, true)
            ]
        );
    }

    #[test]
    fn h264_decoder_equality_checks_inband_sps_and_pps_at_fixed_dimensions() {
        let (sps, pps) = avc_pair();
        let config = |level, pps_id| {
            let mut sps = Sps::try_from(&sps).unwrap();
            let mut pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
            sps.level_idc = level;
            pps.pic_parameter_set_id = pps_id;
            VideoConfig::from(H264VideoConfig {
                sps: Some(sps),
                pps: Some(pps),
                sps_ext: None,
                avc_decoder_configuration_record: None,
            })
        };
        let mut malformed = config(30, 0);
        let VideoConfig::H264(ref mut raw) = malformed else {
            unreachable!()
        };
        raw.pps.as_mut().unwrap().weighted_bipred_idc = 4;
        assert!(!malformed.same_decoder_config(&malformed));
        let error = malformed.validate_parameter_sets().unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<wire_codec::WireCodecError>(&error),
            Some(wire_codec::WireCodecError::LengthOverflow { value: 4, max: 3 })
        ));
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "wire.length_overflow");
        assert!(report.to_string().contains("kind=pps"));
        let original = config(30, 0);
        assert!(original.dimensions().is_some());
        assert!(original.same_decoder_config(&config(30, 0)));
        for changed in [config(31, 0), config(30, 1)] {
            assert_eq!(original.dimensions(), changed.dimensions());
            assert!(!original.same_decoder_config(&changed));
        }
    }
}
