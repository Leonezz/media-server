use bytes::Bytes;
use codec_h264::{nalu_header::NaluHeader, nalu_type::NALUType, sps::Sps};
use codec_hevc::{
    nalu::{HevcNaluHeader, HevcNaluType},
    params::HevcSps,
};
use codec_vp8::{
    frame::{Vp8Frame, Vp8FrameHeader},
    vpcc::{VpCodec, VpCodecConfigurationRecord},
};
use codec_vp9::{
    config::{visit_vp9_sample, vpcc_from_vp9_intra_info},
    errors::Vp9CodecResult,
    header::{Vp9FrameHeader, Vp9FrameHeaderKind},
};
use wire_codec::{
    ByteReader, NaluPackaging, WireDecode,
    nalu::{
        find_annexb_nalu_ranges, has_annexb_prefix, split_annexb_nalus, split_length_prefixed_nalus,
    },
};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::errors::{CodecCommonError, CodecCommonResult};

use super::{VideoCodecCommon, VideoConfig, VideoFrameUnit, Vp8VideoConfig, Vp9VideoConfig};

/// A configuration record and a frame header carry complementary facts.
/// Only the frame header supplies display dimensions when a container carries
/// bare vpcC. Keep declarations distinct from values inferred in-band.
#[derive(Debug, Clone, Copy)]
pub struct VpTrack {
    codec: VpCodec,
    source: VpSource,
}

#[derive(Debug, Clone, Copy)]
enum VpSource {
    Declared {
        record: VpCodecConfigurationRecord,
        dimensions: Option<(u32, u32)>,
    },
    InBand(Option<(VpCodecConfigurationRecord, (u32, u32))>),
}

pub enum VpSample {
    AwaitingKeyframe,
    Frame {
        config: Option<VideoConfig>,
        keyframe: bool,
        payload: VideoFrameUnit,
    },
}

impl VpTrack {
    pub fn in_band(codec: VpCodec) -> Self {
        Self {
            codec,
            source: VpSource::InBand(None),
        }
    }

    pub fn from_config(config: &VideoConfig) -> Option<Self> {
        let (codec, record) = match config {
            VideoConfig::Vp8(c) => (VpCodec::Vp8, c.vpcc),
            VideoConfig::Vp9(c) => (VpCodec::Vp9, c.vpcc),
            _ => return None,
        };
        Some(Self {
            codec,
            source: VpSource::Declared {
                record,
                dimensions: config.dimensions().filter(|&(w, h)| w > 0 && h > 0),
            },
        })
    }

    pub fn codec_id(&self) -> VideoCodecCommon {
        match self.codec {
            VpCodec::Vp8 => VideoCodecCommon::VP8,
            VpCodec::Vp9 => VideoCodecCommon::VP9,
        }
    }

    pub fn ready(&self) -> bool {
        matches!(
            self.source,
            VpSource::Declared {
                dimensions: Some(_),
                ..
            } | VpSource::InBand(Some(_))
        )
    }

    /// Validate the whole sample first, including every indexed VP9 frame.
    /// Send one effective configuration immediately before its first dependent
    /// picture. A container sync flag alone cannot establish a restart point.
    pub fn decode(&mut self, bytes: Bytes) -> CodecCommonResult<VpSample> {
        let declared = match self.source {
            VpSource::Declared { record, .. } => Some(record),
            VpSource::InBand(_) => None,
        };
        let (payload, picture) = match self.codec {
            VpCodec::Vp8 => {
                let header = vp8_header(&bytes)?;
                let picture = header.keyframe().map(|kf| {
                    let record =
                        declared.unwrap_or_else(|| Vp8VideoConfig::from_keyframe_header(kf).vpcc);
                    (record, kf.display_dimensions())
                });
                (VideoFrameUnit::Vp8 { frame: bytes }, picture)
            }
            VpCodec::Vp9 => {
                // A leading keyframe can replace an in-band configuration.
                // Keep it provisional until every indexed header agrees.
                let mut effective = match self.source {
                    VpSource::Declared { record, .. } => Some(record),
                    VpSource::InBand(previous) => previous.map(|(record, _)| record),
                };
                let mut picture = None;
                vp9_headers(&bytes, |index, header| {
                    if index == 0
                        && let Vp9FrameHeaderKind::KeyFrame { info, .. } = &header.kind
                    {
                        let record = match declared {
                            Some(record) => record,
                            None => vpcc_from_vp9_intra_info(header.profile, info, None)?,
                        };
                        effective = Some(record);
                        picture =
                            Some((record, (info.render_width.get(), info.render_height.get())));
                    }
                    if let Some(record) = &effective {
                        header.validate_vpcc(record)?;
                    }
                    Ok(())
                })?;
                (VideoFrameUnit::Vp9 { frame: bytes }, picture)
            }
        };
        if picture.is_none() && !self.ready() {
            return Ok(VpSample::AwaitingKeyframe);
        }
        let config = picture.and_then(|(vpcc, dims)| {
            let changed = match &mut self.source {
                VpSource::Declared { dimensions, .. } => dimensions.replace(dims) != Some(dims),
                VpSource::InBand(prev) => prev.replace((vpcc, dims)) != Some((vpcc, dims)),
            };
            let (width, height) = (Some(dims.0), Some(dims.1));
            changed.then(|| match self.codec {
                VpCodec::Vp8 => VideoConfig::Vp8(Vp8VideoConfig {
                    width,
                    height,
                    vpcc,
                }),
                VpCodec::Vp9 => VideoConfig::Vp9(Vp9VideoConfig {
                    width,
                    height,
                    vpcc,
                }),
            })
        });
        Ok(VpSample::Frame {
            config,
            keyframe: picture.is_some(),
            payload,
        })
    }
}

fn vp8_header(bytes: &Bytes) -> CodecCommonResult<Vp8FrameHeader> {
    Ok(Vp8Frame::decode_exact(bytes.clone())
        .ctx(CodecCommonError::Vp8Codec, |e| {
            frame!("codec.decode_sample", codec = "VP8", bytes = bytes.len())
                .with_reason(e.diagnostic())
        })?
        .header)
}

fn vp9_headers(
    bytes: &Bytes,
    check: impl FnMut(usize, &Vp9FrameHeader) -> Vp9CodecResult<()>,
) -> CodecCommonResult<()> {
    visit_vp9_sample(bytes, |_, _| {}, check).ctx(CodecCommonError::Vp9Codec, |e| {
        frame!("codec.decode_sample", codec = "VP9", bytes = bytes.len())
            .with_reason(e.diagnostic())
    })?;
    Ok(())
}

/// Candidates for unlabelled Annex B video. A start code alone is shared
/// with other elementary streams, including MPEG-2 Video, AVS and VVC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnexBCodec {
    Avc,
    Hevc,
}

impl AnnexBCodec {
    const PROBE_BYTES: usize = 64 * 1024;
    const PROBE_UNITS: usize = 32;

    /// A previously established elementary stream can omit its SPS between
    /// random access points. Never infer a new codec from a slice header alone.
    pub fn accepts_continuation(self, bytes: &[u8]) -> bool {
        let head = &bytes[..bytes.len().min(Self::PROBE_BYTES)];
        if !has_annexb_prefix(head) {
            return false;
        }
        let mut matched = false;
        for (packet, range) in find_annexb_nalu_ranges(head).take(Self::PROBE_UNITS) {
            let nal = &head[range];
            let cut = packet.end == head.len() && head.len() < bytes.len();
            // The probe can end in a header. An actual truncated header,
            // including one after the first VCL, contradicts the candidate.
            if cut && (nal.is_empty() || (self == Self::Hevc && nal.len() < HevcNaluHeader::LEN)) {
                break;
            }
            matched |= match self {
                Self::Avc => {
                    let Ok(header) = NaluHeader::decode(&mut ByteReader::new(nal)) else {
                        return false;
                    };
                    header.nal_unit_type.is_vcl()
                        || matches!(
                            header.nal_unit_type,
                            NALUType::PPS
                                | NALUType::AccessUnitDelimiter
                                | NALUType::SEI
                                | NALUType::EndOfSequence
                                | NALUType::EndOfStream
                                | NALUType::FillerData
                        )
                }
                Self::Hevc => {
                    let Ok(header) = HevcNaluHeader::from_prefix(nal) else {
                        return false;
                    };
                    header.is_base_vcl()
                        || matches!(
                            header.nal_unit_type,
                            HevcNaluType::PpsNut
                                | HevcNaluType::VpsNut
                                | HevcNaluType::AudNut
                                | HevcNaluType::PrefixSeiNut
                                | HevcNaluType::SuffixSeiNut
                                | HevcNaluType::EosNut
                                | HevcNaluType::EobNut
                                | HevcNaluType::FdNut
                        )
                }
            };
        }
        matched
    }

    /// Look past delimiters and SEI for positive evidence from the codec's
    /// SPS parser. This is a bounded format hint, not a decodability check.
    pub fn has_sequence_header(self, bytes: &[u8]) -> bool {
        let head = &bytes[..bytes.len().min(Self::PROBE_BYTES)];
        if !has_annexb_prefix(head) {
            return false;
        }
        for (packet, range) in find_annexb_nalu_ranges(head).take(Self::PROBE_UNITS) {
            // A cut at the budget is not a known NAL boundary.
            if packet.end == head.len() && head.len() < bytes.len() {
                break;
            }
            let nal = &head[range];
            let Some((&first, body)) = nal.split_first() else {
                continue;
            };
            // A PES or MPEG sequence header can precede an embedded SPS.
            // Its start code belongs to the outer format, not this reader.
            if codec_h26x::forbidden_zero_bit(first) {
                return false;
            }
            let complete = match self {
                Self::Avc => {
                    NaluHeader::try_from(first).is_ok_and(|header| {
                        header.nal_unit_type == NALUType::SPS && header.nal_ref_idc != 0
                    }) && Sps::from_complete_ebsp(body).is_ok()
                }
                Self::Hevc => {
                    HevcNaluHeader::from_prefix(nal)
                        .is_ok_and(|header| header == HevcNaluHeader::new(HevcNaluType::SpsNut))
                        && HevcSps::from_complete_ebsp(&nal[HevcNaluHeader::LEN..]).is_ok()
                }
            };
            if complete {
                return true;
            }
        }
        false
    }
}

pub fn parse_to_avc_nal_units(
    bytes: Vec<Bytes>,
) -> CodecCommonResult<Vec<codec_h264::nalu::NalUnit>> {
    let mut nal_units = Vec::with_capacity(bytes.len());
    for (nalu_index, nalu_bytes) in bytes.into_iter().enumerate() {
        let size_bytes = nalu_bytes.len();
        nal_units.push(codec_h264::nalu::NalUnit::decode_exact(nalu_bytes).ctx(
            CodecCommonError::ParseH264NaluFailed,
            |error| {
                frame!("codec.decode_nalu", codec = "AVC", nalu_index, size_bytes)
                    .with_reason(error.diagnostic())
            },
        )?);
    }
    Ok(nal_units)
}

pub fn parse_to_hevc_nal_units(
    bytes: Vec<Bytes>,
) -> CodecCommonResult<Vec<codec_hevc::nalu::HevcNalUnit>> {
    let mut nal_units = Vec::with_capacity(bytes.len());
    for (nalu_index, nalu_bytes) in bytes.into_iter().enumerate() {
        let size_bytes = nalu_bytes.len();
        nal_units.push(codec_hevc::nalu::HevcNalUnit::decode_exact(nalu_bytes).ctx(
            CodecCommonError::HevcCodec,
            |error| {
                frame!("codec.decode_nalu", codec = "HEVC", nalu_index, size_bytes)
                    .with_reason(error.diagnostic())
            },
        )?);
    }
    Ok(nal_units)
}

fn split_nalu_payload(bytes: Bytes, packaging: NaluPackaging) -> CodecCommonResult<Vec<Bytes>> {
    match packaging {
        NaluPackaging::AnnexB { .. } => Ok(split_annexb_nalus(bytes)),
        NaluPackaging::LengthPrefixed { len_bytes } => {
            if !matches!(len_bytes, 1 | 2 | 4) {
                return Err(CodecCommonError::InvalidNaluSizeLengthMinueOne(
                    len_bytes.wrapping_sub(1),
                ));
            }
            let mut reader = ByteReader::from_bytes(bytes);
            let payload_bytes = reader.remaining();
            split_length_prefixed_nalus(&mut reader, len_bytes).ctx(
                CodecCommonError::SplitNalus,
                |error| {
                    frame!(
                        "codec.split_nalus",
                        len_bytes,
                        payload_bytes,
                        byte_offset = payload_bytes - reader.remaining()
                    )
                    .with_reason(error.diagnostic())
                },
            )
        }
    }
}

/// Stateless input must contain one independently resolvable picture. Stateful
/// consumers feed the per-stream assembler instead, retaining its parameters.
fn vvc_picture(bytes: Bytes, packaging: NaluPackaging) -> CodecCommonResult<VideoFrameUnit> {
    use codec_vvc::{VvcAccessUnitAssembler, VvcAnnexB, VvcNalUnit};

    let mut assembler = VvcAccessUnitAssembler::default();
    let mut push = |nal| -> CodecCommonResult<()> {
        if assembler.push(nal, ())?.is_some() {
            return Err(CodecCommonError::ExpectedSingleVideoUnit("VVC access"));
        }
        Ok(())
    };
    match packaging {
        NaluPackaging::AnnexB { .. } => {
            for record in VvcAnnexB::decode_exact(bytes)?.units() {
                push(record.nal.clone())?;
            }
        }
        NaluPackaging::LengthPrefixed { len_bytes } => {
            if !matches!(len_bytes, 1 | 2 | 4) {
                return Err(CodecCommonError::InvalidNaluSizeLengthMinueOne(
                    len_bytes.wrapping_sub(1),
                ));
            }
            let mut reader = ByteReader::from_bytes(bytes);
            while !reader.is_empty() {
                let len = wire_codec::nalu::read_nalu_length(&mut reader, len_bytes)?;
                push(VvcNalUnit::decode_exact(reader.read_bytes(len)?)?)?;
            }
        }
    }
    let unit = assembler
        .finish()?
        .ok_or(CodecCommonError::ExpectedSingleVideoUnit("VVC access"))?;
    Ok(VideoFrameUnit::Vvc {
        unit: Box::new(unit),
    })
}

fn av2_temporal_unit(bytes: Bytes) -> CodecCommonResult<VideoFrameUnit> {
    use codec_av2::{assembly::Av2TemporalAssembler, obu::Av2Obu};

    let mut assembler = Av2TemporalAssembler::default();
    let total = bytes.len();
    let mut reader = ByteReader::from_bytes(bytes);
    while !reader.is_empty() {
        let offset = total - reader.remaining();
        if assembler
            .push(offset, Av2Obu::decode(&mut reader)?)?
            .is_some()
        {
            return Err(CodecCommonError::ExpectedSingleVideoUnit("AV2 temporal"));
        }
    }
    let unit = assembler
        .finish()?
        .ok_or(CodecCommonError::ExpectedSingleVideoUnit("AV2 temporal"))?;
    Ok(VideoFrameUnit::Av2 {
        unit: Box::new(unit),
    })
}

/// Zero-copy parse of [`Bytes`] payload into a [`VideoFrameUnit`] according to [`NaluPackaging`].
pub fn parse_nal_units_zero_copy(
    bytes: Bytes,
    codec_id: VideoCodecCommon,
    packaging: NaluPackaging,
) -> CodecCommonResult<VideoFrameUnit> {
    match codec_id {
        VideoCodecCommon::AVC => {
            let nalu_bytes = split_nalu_payload(bytes, packaging)?;
            let nal_units = parse_to_avc_nal_units(nalu_bytes)?;
            Ok(VideoFrameUnit::H264 { nal_units })
        }
        VideoCodecCommon::HEVC => {
            let nalu_bytes = split_nalu_payload(bytes, packaging)?;
            let nal_units = parse_to_hevc_nal_units(nalu_bytes)?;
            Ok(VideoFrameUnit::Hevc { nal_units })
        }
        VideoCodecCommon::VVC => vvc_picture(bytes, packaging),
        VideoCodecCommon::AV2 => av2_temporal_unit(bytes),
        VideoCodecCommon::VP8 => {
            vp8_header(&bytes)?;
            Ok(VideoFrameUnit::Vp8 { frame: bytes })
        }
        VideoCodecCommon::VP9 => {
            vp9_headers(&bytes, |_, _| Ok(()))?;
            Ok(VideoFrameUnit::Vp9 { frame: bytes })
        }
        VideoCodecCommon::AV1 => {
            codec_av1::seq::inspect_av1_sample(bytes.clone()).ctx(
                CodecCommonError::Av1Codec,
                |e| {
                    frame!("codec.decode_sample", codec = "AV1", bytes = bytes.len())
                        .with_reason(e.diagnostic())
                },
            )?;
            Ok(VideoFrameUnit::Av1 { frame: bytes })
        }
        _ => Err(CodecCommonError::InvalidCodecId(0)),
    }
}

pub fn parse_to_nal_units(
    bytes: &[u8],
    codec_id: VideoCodecCommon,
    nalu_size_length: Option<u8>,
) -> CodecCommonResult<VideoFrameUnit> {
    let packaging = match nalu_size_length {
        Some(len_bytes) => NaluPackaging::LengthPrefixed { len_bytes },
        None => NaluPackaging::AnnexB {
            four_byte_start_code: false,
        },
    };
    parse_nal_units_zero_copy(Bytes::copy_from_slice(bytes), codec_id, packaging)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;
    use wire_codec::WireEncode;

    #[test]
    fn vp9_track_checks_every_indexed_header_without_restricting_raw_syntax() {
        use codec_vp9::{config::inspect_vp9_sample, superframe::Vp9Superframe};
        use yams_diagnostics::DiagnosticReport;

        // Two show_existing_frame headers, profiles 0 then 1. Both are
        // individually legal and the index describes both extents.
        let raw = Bytes::from_static(&[0x88, 0xa8, 0xc1, 1, 1, 0xc1]);
        assert!(inspect_vp9_sample(&raw).is_ok());
        let report = Vp9Superframe::inspect_sample(raw.clone());
        assert!(report.parsed.is_ok());
        assert_eq!(
            report
                .tree
                .find_by_path("frames[1].vp9_frame.header_bits.profile_low_bit")
                .unwrap()
                .span
                .byte_range(),
            1..2
        );
        let mut track = VpTrack::from_config(&VideoConfig::Vp9(Vp9VideoConfig::default())).unwrap();
        let Err(error) = track.decode(raw) else {
            panic!("second profile conflicts with vpcC")
        };
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "vp9.configuration_mismatch");
        assert!(report.to_string().contains("frame_index=1"), "{report}");
        assert!(!track.ready());
    }

    #[test]
    fn vp9_in_band_switches_only_after_the_whole_keyframe_sample_validates() {
        use codec_vp9::{
            header::{Vp9FrameHeaderKind, Vp9Profile},
            superframe::pack_superframe,
        };
        // libvpx 64x48 profile 0 keyframe prefix.
        let first =
            Bytes::from_static(&[0x82, 0x49, 0x83, 0x42, 0, 3, 0xf0, 2, 0xf6, 6, 0x38, 0x24]);
        let mut header = Vp9FrameHeader::inspect(&first).unwrap();
        header.profile = Vp9Profile::Profile1;
        let Vp9FrameHeaderKind::KeyFrame { info, .. } = &mut header.kind else {
            unreachable!()
        };
        info.color_config.subsampling_x = false;
        info.color_config.subsampling_y = false;
        let second = Bytes::from(header.encode_prefix_with_tail(&[0]).unwrap());
        let p0 = Bytes::from_static(&[0x88]);
        let p1 = Bytes::from_static(&[0xa8]);
        let mut track = VpTrack::in_band(VpCodec::Vp9);
        assert!(matches!(
            track.decode(first.clone()).unwrap(),
            VpSample::Frame {
                config: Some(_),
                ..
            }
        ));
        assert!(track.decode(p1.clone()).is_err());
        let mixed = pack_superframe(&[second.clone(), p0.clone()]).unwrap();
        assert!(track.decode(mixed).is_err());
        assert!(matches!(
            track.decode(first).unwrap(),
            VpSample::Frame { config: None, .. }
        ));
        let switched = pack_superframe(&[second, p1.clone()]).unwrap();
        assert!(matches!(track.decode(switched).unwrap(), VpSample::Frame {
            keyframe: true, config: Some(VideoConfig::Vp9(cfg)), ..
        } if cfg.vpcc.profile.as_u8() == 1));
        assert!(track.decode(p0).is_err());
        assert!(matches!(
            track.decode(p1).unwrap(),
            VpSample::Frame {
                config: None,
                keyframe: false,
                ..
            }
        ));
    }

    #[test]
    fn continuation_checks_the_entire_visible_window_but_not_a_cut_header() {
        for (codec, slice, sei, other) in [
            (
                AnnexBCodec::Avc,
                &[0x41, 0x9a][..],
                &[6, 0x80][..],
                &[0xb3, 1][..],
            ),
            (
                AnnexBCodec::Hevc,
                &[2, 1, 0x61][..],
                &[0x4e, 1, 0x80][..],
                &[0x26][..],
            ),
        ] {
            let prefix = &[0, 0, 1][..];
            assert!(!codec.accepts_continuation(&[prefix, slice, prefix, other].concat()));
            assert!(codec.accepts_continuation(&[prefix, sei].concat()));
            let mut data = [prefix, sei].concat();
            let boundary = AnnexBCodec::PROBE_BYTES - prefix.len();
            for cut in [boundary, boundary - 1] {
                data.resize(cut, 0xff);
                let header = [data.as_slice(), prefix, slice].concat();
                assert!(codec.accepts_continuation(&header));
            }
        }
    }

    #[test]
    fn annex_b_probe_requires_framing_and_respects_both_limits() {
        let dim = NonZeroU32::new(64).unwrap();
        let sps = HevcSps::minimal_main(dim, dim, Default::default())
            .to_nalu()
            .encode_to_bytes()
            .unwrap();
        let probe = |mut prefix: Vec<u8>| {
            prefix.extend_from_slice(&[0, 0, 1]);
            prefix.extend_from_slice(&sps);
            AnnexBCodec::Hevc.has_sequence_header(&prefix)
        };
        assert!(probe(Vec::new()));
        assert!(!probe(vec![0xff]));
        let aud = [0, 0, 1, 0x46, 1, 0x10];
        assert!(probe(aud.repeat(AnnexBCodec::PROBE_UNITS - 1)));
        assert!(!probe(aud.repeat(AnnexBCodec::PROBE_UNITS)));
        assert!(!probe(vec![0; AnnexBCodec::PROBE_BYTES]));

        // At true EOF the last NAL is complete. The same visible prefix
        // ending at the byte budget cannot prove a boundary in a longer AU.
        let start = [0, 0, 1];
        let mut exact = vec![0; AnnexBCodec::PROBE_BYTES - start.len() - sps.len()];
        exact.extend_from_slice(&start);
        exact.extend_from_slice(&sps);
        assert!(AnnexBCodec::Hevc.has_sequence_header(&exact));
        exact.push(0x80);
        assert!(!AnnexBCodec::Hevc.has_sequence_header(&exact));
    }
}
