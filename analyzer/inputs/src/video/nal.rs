//! AVC and HEVC share length-delimited access units but retain distinct
//! parameter-set contexts and independent decoder requirements.
use super::*;
use crate::codecs::avc_format;
use crate::{
    codecs,
    index::video::NalVideo,
    ingest::{NaluSample, extract_avcc_ps_subunits, split_length_prefixed_sub_units},
    targets as t, units as u,
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    avcc::{AvccNaluStream, AvccSampleParameters},
    nalu::NalUnit,
    nalu_header::NaluHeader,
    sps::Sps,
};
use codec_hevc::{
    hvcc::{HevcDecoderConfigurationRecord, HvccNaluStream},
    nalu::{HevcLayerId, HevcNalUnit, HevcNaluHeader},
};
use wire_codec::{FieldSpec, WireDecode, WireInspect, WireInspectWith};

const AVC_WIDTH: FieldSpec = AvcDecoderConfigurationRecord::F.length_size_minus_one;
const HEVC_WIDTH: FieldSpec = HevcDecoderConfigurationRecord::F.length_size;

/// The length declaration belongs to the configuration grammar, regardless
/// of whether it was supplied as a media record or a sample description.
pub(crate) fn length_width_field(codec: VideoCodecCommon) -> Option<FieldSpec> {
    match codec {
        VideoCodecCommon::AVC => Some(AVC_WIDTH),
        VideoCodecCommon::HEVC => Some(HEVC_WIDTH),
        _ => None,
    }
}

/// An AVC NAL with the parameter sets used to interpret that unit.
/// A packet projection may own several physical fragments or, for a
/// synthesized header such as FU-A, have no indexed unit at all.
pub struct AvcUnit<'a> {
    pub frame_id: crate::FrameId,
    pub unit: Option<SubUnitId>,
    pub bytes: Bytes,
    /// Original coordinates for exactly the bytes given to the decoder.
    pub backing: crate::ByteBacking,
    pub parameters: &'a codec_h264::slice::AvcParameterSets,
}

pub fn hevc_unit_bytes(
    session: &crate::AnalysisSession,
    frame_id: crate::FrameId,
    unit_id: SubUnitId,
) -> crate::AnalyzerResult<Bytes> {
    let frame = session
        .frame(frame_id)
        .filter(|frame| frame.codec == codecs::HEVC)
        .ok_or_else(|| crate::AnalyzerError::InvalidRange("Missing HEVC access unit".into()))?;
    let unit = session
        .sub_unit(unit_id)
        .filter(|u| u.frame_id == frame_id)
        .ok_or_else(|| crate::AnalyzerError::InvalidRange("Missing HEVC segment".into()))?;
    if let Some(projection) = crate::ingest::projected_units(session, frame).transpose()? {
        if frame.kind == FrameKind::VideoDelta
            && let Some(key) = session.nearest_keyframe_before(frame_id)
            && let Some(index) = session.builtin()
        {
            let epoch = |id| {
                index
                    .container_configs
                    .metadata(id)
                    .binding
                    .and_then(|binding| binding.discontinuity)
            };
            if epoch(key) != epoch(frame_id) {
                return Err(crate::AnalyzerError::InvalidRange(
                    "Missing HEVC reference after a discontinuity".into(),
                ));
            }
        }
        if let Some(entry) = projection.iter().find(|entry| entry.unit == Some(unit_id)) {
            return entry.backing.bytes(session);
        }
    }
    session.source.slice_bytes(unit.byte_range.clone())
}

pub fn avc_units(
    session: &crate::AnalysisSession,
    id: crate::FrameId,
) -> crate::AnalyzerResult<impl Iterator<Item = crate::AnalyzerResult<AvcUnit<'_>>>> {
    use crate::index::parameters::ParameterQuery;
    let frame = session
        .frame(id)
        .filter(|frame| frame.codec == codecs::AVC)
        .ok_or_else(|| crate::AnalyzerError::InvalidRange("Missing AVC access unit".into()))?;
    let projection = crate::ingest::projected_units(session, frame).transpose()?;
    if projection.is_some()
        && frame.kind == FrameKind::VideoDelta
        && let Some(key) = session.nearest_keyframe_before(id)
        && let Some(index) = session.builtin()
    {
        // Repeating parameter sets does not recover reference pictures lost
        // when the reader crossed a discontinuity.
        let epoch = |frame| {
            index
                .container_configs
                .metadata(frame)
                .binding
                .and_then(|binding| binding.discontinuity)
        };
        if epoch(key) != epoch(id) {
            return Err(crate::AnalyzerError::InvalidRange(
                "Missing AVC reference after a discontinuity".into(),
            ));
        }
    }
    let indexed = projection
        .is_none()
        .then_some(&frame.sub_units)
        .into_iter()
        .flatten()
        .filter_map(|&id| {
            let Some(unit) = session.sub_unit(id).filter(|u| u.frame_id == frame.id) else {
                return Some(Err(crate::AnalyzerError::InvalidRange(
                    "Missing indexed AVC unit".into(),
                )));
            };
            matches!(
                unit.kind,
                SubUnitKind::Tagged {
                    schema: u::H264_NALU,
                    ..
                }
            )
            .then(|| {
                Ok((
                    Some(id),
                    session.unit_parameters(unit),
                    crate::ByteBacking::StreamSlice {
                        outer_range: unit.byte_range.clone(),
                        layer_range: unit.byte_range.clone(),
                    },
                ))
            })
        });
    let assembled = projection.into_iter().flatten().map(move |unit| {
        Ok((
            unit.unit,
            session.video_parameters(Some(frame.id), unit.before),
            unit.backing,
        ))
    });
    Ok(indexed.chain(assembled).map(move |entry| {
        let (unit, parameters, backing) = entry?;
        Ok(AvcUnit {
            frame_id: frame.id,
            unit,
            bytes: backing.bytes(session)?,
            backing,
            parameters: parameters.avc(),
        })
    }))
}

pub(crate) const NAL_WATCHES: &[&str] = &[
    "nal_unit_type",
    "slice_type",
    "frame_num",
    "slice_qp_y",
    "slice_pic_order_cnt_lsb",
];
pub(super) const AVC: Binding = Binding {
    codec: codecs::AVC,
    common: Some(VideoCodecCommon::AVC),
    install: install::<NalVideo>,
    create: create::<Avc>,
    limit: Some(avc_limit),
    configuration: Some(Syntax {
        embeds_units: true,
        watches: &["AVCProfileIndication"],
        ..Syntax::new(
            t::H264_AVCC_CONFIG,
            "avcC",
            RecordRole::Configuration,
            |raw, _| trace(AvcDecoderConfigurationRecord::inspect_bytes(raw)),
        )
    }),
    syntax: &[
        Syntax {
            payload: PayloadKind::EbspNal,
            embeds_units: true,
            watches: NAL_WATCHES,
            ..Syntax::new(t::H264_NALU, "AVC", RecordRole::Video, |raw, p| {
                trace(NalUnit::inspect_bytes_with(raw, p.avc()))
            })
        },
        Syntax {
            payload: PayloadKind::EbspNal,
            prefix: NalUnit::HEADER_LEN,
            ..Syntax::new(t::H264_SPS, "SPS", RecordRole::Configuration, |raw, _| {
                trace(Sps::inspect_bytes(raw))
            })
        },
        Syntax {
            payload: PayloadKind::EbspNal,
            prefix: NalUnit::HEADER_LEN,
            ..Syntax::new(t::H264_PPS, "PPS", RecordRole::Configuration, |raw, p| {
                trace(p.avc().inspect_pps(raw))
            })
        },
    ],
    unit: |kind| match kind {
        SubUnitKind::Tagged {
            schema: u::H264_NALU,
            ..
        } => Some(UnitProfile {
            badge: "AVC",
            role: UnitRole::Nal,
        }),
        u::AVC_DECODER_CONFIG => Some(UnitProfile {
            badge: "avcC",
            role: UnitRole::Configuration,
        }),
        _ => None,
    },
    roots: &[
        "sample_data",
        "avcc_nalu_stream",
        "avc_decoder_configuration_record",
        "nalu",
        "nal_unit",
        "avc_nalu",
    ],
    sample: |raw, framing, p| match (framing, p) {
        (Framing::Unit, _) => trace(NalUnit::inspect_bytes_with(raw, p.current().avc())),
        (Framing::Sample(width), SampleContext::Committed { picture, deferred }) => {
            let sets = AvccSampleParameters {
                picture: picture.avc(),
                deferred: deferred.map(|(first, tail)| (first, tail.avc())),
            };
            trace(AvccNaluStream::inspect_bytes_with(
                raw,
                (width.unwrap_or(0), sets),
            ))
        }
        (Framing::Sample(width), SampleContext::Sequential(sets)) => trace(
            AvccNaluStream::inspect_bytes_with(raw, (width.unwrap_or(0), sets.avc())),
        ),
    },
    contextual: |_, node, bytes| {
        if node.desc != NalUnit::F.body.descriptor() {
            return None;
        }
        let Ok(header) = NaluHeader::try_from(*bytes.first()?) else {
            return None;
        };
        header
            .nal_unit_type
            .is_vcl()
            .then_some(SubUnitKind::Tagged {
                schema: u::H264_NALU,
                code: header.nal_unit_type.into(),
            })
    },
    mount: None,
};
pub(super) const HEVC: Binding = Binding {
    codec: codecs::HEVC,
    common: Some(VideoCodecCommon::HEVC),
    install: install::<NalVideo>,
    create: create::<Hevc>,
    limit: Some(hevc_limit),
    configuration: Some(Syntax {
        embeds_units: true,
        ..Syntax::new(
            t::HEVC_HVCC_CONFIG,
            "hvcC",
            RecordRole::Configuration,
            |raw, _| trace(HevcDecoderConfigurationRecord::inspect_bytes(raw)),
        )
    }),
    syntax: &[Syntax {
        payload: PayloadKind::EbspNal,
        embeds_units: true,
        watches: NAL_WATCHES,
        ..Syntax::new(t::HEVC_NALU, "HEVC", RecordRole::Video, |raw, p| {
            trace(HevcNalUnit::inspect_bytes_with(raw, p.hevc()))
        })
    }],
    unit: |kind| match kind {
        SubUnitKind::Tagged {
            schema: u::HEVC_NALU,
            ..
        } => Some(UnitProfile {
            badge: "HEVC",
            role: UnitRole::Nal,
        }),
        u::HEVC_DECODER_CONFIG => Some(UnitProfile {
            badge: "hvcC",
            role: UnitRole::Configuration,
        }),
        _ => None,
    },
    roots: &[
        "sample_data",
        "hvcc_nalu_stream",
        "hevc_decoder_configuration_record",
        "nalu",
        "nal_unit",
        "hevc_nalu",
    ],
    sample: |raw, framing, p| match framing {
        Framing::Unit => trace(HevcNalUnit::inspect_bytes_with(raw, p.current().hevc())),
        Framing::Sample(width) => trace(HvccNaluStream::inspect_bytes_with(
            raw,
            (width.unwrap_or(0), p.current().hevc()),
        )),
    },
    contextual: |_, node, bytes| {
        if node.desc != HevcNalUnit::F.payload.descriptor() {
            return None;
        }
        let Ok(header) = HevcNaluHeader::from_bytes(*bytes.first_chunk()?) else {
            return None;
        };
        (header.layer_id == HevcLayerId::BASE && header.nal_unit_type.is_vcl()).then_some(
            SubUnitKind::Tagged {
                schema: u::HEVC_NALU,
                code: header.nal_unit_type.as_u8(),
            },
        )
    },
    mount: None,
};
/// A lossless stream can use a High 4:4:4 Predictive profile with 4:2:0
/// samples. Use the actual format for both track and picture eligibility.
pub fn supports_avc_preview_format(sps: &Sps) -> bool {
    sps.supports_reconstruction()
}

fn avc_limit(c: &VideoConfig) -> Option<TrackCapabilityReason> {
    let VideoConfig::H264(avc) = c else {
        return None;
    };
    (!supports_avc_preview_format(avc.sps.as_ref()?)).then(avc_format)
}
fn hevc_limit(c: &VideoConfig) -> Option<TrackCapabilityReason> {
    let VideoConfig::Hevc(hevc) = c else {
        return None;
    };
    let base = hevc
        .vps
        .as_ref()
        .is_none_or(|v| codec_hevc::slice::BaseLayer::from_vps(v).present());
    codecs::hevc_limit(base, hevc.sps.as_ref())
}
/// Use the indexed sample's actual NAL boundaries, including the active
/// length width. The enclosing reader must have accepted the entire sample.
pub(crate) fn avc_picture_access(
    payload: &[u8],
    start: usize,
    units: &SnapshotVec<SubUnit>,
    children: &[SubUnitId],
) -> Option<codec_h264::nalu::PictureAccess<SubUnitId>> {
    codec_h264::nalu::picture_access(children.iter().map(|&id| {
        let unit = &units[id.0 as usize];
        let SubUnitKind::Tagged {
            schema: u::H264_NALU,
            code,
        } = unit.kind
        else {
            unreachable!("complete AVC sample contains only indexed NAL units")
        };
        let body = unit.byte_range.start - start + NalUnit::HEADER_LEN..unit.byte_range.end - start;
        (
            id,
            codec_h264::nalu_type::NALUType::from_header_byte(code),
            &payload[body],
        )
    }))
}

fn index_sample(packet: Packet<'_>, hevc: bool) -> Outcome {
    match packet.framing {
        Framing::Unit if !packet.bytes.is_empty() => {
            let child = SubUnitId(packet.units.len() as u32);
            let mut sample = NaluSample::default();
            let (unit, kind) = sample.index(child, packet.id, packet.start, &packet.bytes, hevc);
            packet.units.push(unit);
            packet.children.push(child);
            Outcome::new(kind, sample.damaged)
        }
        Framing::Sample(Some(width)) => {
            let sample = split_length_prefixed_sub_units(
                packet.start,
                &packet.bytes,
                width,
                hevc,
                packet.id,
                packet.units,
                packet.children,
            );
            // The source retains its container flags. Only a layer-zero
            // picture may participate in the reconstructed video timeline.
            let kind = if !sample.hevc.is_layered() {
                packet.kind
            } else if sample.hevc.base_vcl().is_none() {
                FrameKind::Unit
            } else if sample.hevc.is_random_access() {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            };
            let mut result = Outcome::new(kind, sample.damaged);
            result.hevc_base_vcl = sample.hevc_base_vcl.zip(sample.hevc.base_vcl());
            result.prefix = Some(PrefixRead::Sample {
                field: if hevc {
                    HvccNaluStream::F.nalu_length
                } else {
                    AvccNaluStream::F.nalu_length
                },
                failures: sample.failures,
            });
            result
        }
        Framing::Unit | Framing::Sample(None) => Outcome::new(packet.kind, true),
    }
}
#[derive(Debug, Default)]
struct Avc;
impl AccessUnits for Avc {
    fn read(&mut self, mut packet: Packet<'_>) -> Outcome {
        if packet.kind != FrameKind::Config {
            return index_sample(packet, false);
        }
        packet.append(u::AVC_DECODER_CONFIG, t::H264_AVCC_CONFIG, "avcC");
        extract_avcc_ps_subunits(
            packet.start,
            &packet.bytes,
            packet.id,
            packet.units,
            packet.children,
        );
        let mut result = Outcome::new(packet.kind, false);
        let decoded = AvcDecoderConfigurationRecord::decode_exact(packet.bytes);
        result.prefix = Some(PrefixRead::Declaration {
            field: AVC_WIDTH,
            width: decoded
                .as_ref()
                .ok()
                .map(|cfg| cfg.length_size_minus_one + 1),
        });
        match decoded {
            Ok(cfg) => {
                result.dimensions = cfg
                    .primary_sps()
                    .map(|sps| (sps.get_video_width() as u32, sps.get_video_height() as u32));
                result.preview_limit = avc_limit(&VideoConfig::from(cfg));
            }
            Err(_) => result.damaged = true,
        }
        result
    }
}
#[derive(Debug, Default)]
struct Hevc;
impl AccessUnits for Hevc {
    fn read(&mut self, mut packet: Packet<'_>) -> Outcome {
        if packet.kind != FrameKind::Config {
            return index_sample(packet, true);
        }
        packet.append(u::HEVC_DECODER_CONFIG, t::HEVC_HVCC_CONFIG, "hvcC");
        let mut result = Outcome::new(packet.kind, false);
        let decoded = HevcDecoderConfigurationRecord::decode_exact(packet.bytes);
        result.prefix = Some(PrefixRead::Declaration {
            field: HEVC_WIDTH,
            width: decoded.as_ref().ok().map(|cfg| cfg.length_size.byte_len()),
        });
        match decoded {
            Ok(cfg) => {
                result.preview_limit = match VideoConfig::try_from(cfg) {
                    Ok(config) => hevc_limit(&config),
                    Err(_) => Some(TrackCapabilityReason::InvalidDecoderConfig {
                        code: "invalid_hvcc".into(),
                    }),
                };
            }
            Err(_) => result.damaged = true,
        }
        result
    }
}
