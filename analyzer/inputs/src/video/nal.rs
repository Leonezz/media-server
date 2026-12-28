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
/// A reconstructed NAL has no contiguous indexed unit to navigate to.
pub struct AvcUnit<'a> {
    pub frame_id: crate::FrameId,
    pub unit: Option<SubUnitId>,
    pub bytes: Bytes,
    pub parameters: &'a codec_h264::slice::AvcParameterSets,
}

/// The reader owns NAL order and byte ranges. Raw and reassembled entries
/// use the same operations for indexing, reconstruction and SEI verification.
#[derive(Clone, Copy)]
pub struct IndexedNal<'a> {
    pub unit: &'a SubUnit,
    source: &'a crate::ByteSource,
    projected: Option<&'a crate::SourceUnit>,
}

impl<'a> IndexedNal<'a> {
    pub(crate) fn checked_unit(
        units: &'a SnapshotVec<SubUnit>,
        owner: FrameId,
        id: SubUnitId,
    ) -> Result<&'a SubUnit, MissingNal> {
        units
            .get(id.0 as usize)
            .filter(|u| u.id == id && u.frame_id == owner)
            .ok_or(MissingNal(id))
    }

    pub(crate) fn contiguous(unit: &'a SubUnit, source: &'a crate::ByteSource) -> Self {
        Self {
            unit,
            source,
            projected: None,
        }
    }

    pub fn byte_len(self) -> usize {
        self.projected
            .map_or_else(|| self.unit.byte_range.len(), |p| p.backing.byte_len())
    }

    /// Record-local ordering only. These are not source byte coordinates.
    pub fn position(self) -> std::ops::Range<usize> {
        self.projected
            .map_or_else(|| self.unit.byte_range.clone(), |p| p.before..p.after)
    }

    pub fn bytes(self) -> crate::AnalyzerResult<Bytes> {
        self.prefix(self.byte_len())
    }

    pub fn prefix(self, limit: usize) -> crate::AnalyzerResult<Bytes> {
        if let Some(projected) = self.projected {
            return projected.backing.source_prefix(self.source, limit);
        }
        let range = &self.unit.byte_range;
        self.source
            .slice_bytes(range.start..range.end.min(range.start.saturating_add(limit)))
    }

    pub(crate) fn hevc_header(self) -> Option<HevcNaluHeader> {
        let bytes = self.prefix(HevcNaluHeader::LEN).ok()?;
        HevcNaluHeader::from_prefix(&bytes).ok()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("missing indexed NAL unit")]
pub struct MissingNal(pub SubUnitId);

impl yams_diagnostics::Diagnostic for MissingNal {
    fn diagnostic(&self) -> Option<yams_diagnostics::Reason> {
        Some(yams_diagnostics::reason!(
            "analyzer.missing_nal",
            unit_id = self.0.0
        ))
    }
}

pub(crate) fn ordered_nals<'a>(
    frame: &'a crate::MediaFrame,
    continuation: Option<&'a crate::MediaFrame>,
    units: &'a SnapshotVec<SubUnit>,
    source: &'a crate::ByteSource,
    projected: Option<&'a [crate::SourceUnit]>,
) -> impl Iterator<Item = Result<IndexedNal<'a>, MissingNal>> {
    let raw = projected
        .is_none()
        .then_some(&frame.sub_units)
        .into_iter()
        .flatten()
        .map(move |&id| (id, frame.id, None));
    let assembled = projected
        .into_iter()
        .flatten()
        .filter_map(move |p| Some((p.unit?, frame.id, Some(p))));
    let trailing = continuation
        .into_iter()
        .flat_map(|next| next.sub_units.iter().map(|&id| (id, next.id, None)));
    raw.chain(assembled)
        .chain(trailing)
        .map(|(id, owner, projected)| {
            let unit = IndexedNal::checked_unit(units, owner, id)?;
            Ok(IndexedNal {
                unit,
                source,
                projected,
            })
        })
}

/// Keep a single projection for an entire pass over an access unit,
/// regardless of the number of slices and suffix messages.
pub struct HevcAccessUnit<'a> {
    frame: &'a crate::MediaFrame,
    units: &'a SnapshotVec<SubUnit>,
    source: &'a crate::ByteSource,
    projected: Option<Vec<crate::SourceUnit>>,
}

impl<'a> HevcAccessUnit<'a> {
    pub fn read(session: &'a crate::AnalysisSession, id: FrameId) -> crate::AnalyzerResult<Self> {
        let frame = hevc_frame(session, id)?;
        if let Some(index) = session.builtin()
            && index.container_configs.packet_units.is_some()
            && frame.kind == crate::FrameKind::VideoDelta
            && let Some(key) = session.nearest_keyframe_before(id)
        {
            let epoch = |id| {
                index
                    .container_configs
                    .metadata(id)
                    .binding
                    .and_then(|b| b.discontinuity)
            };
            if epoch(key) != epoch(id) {
                return Err(crate::AnalyzerError::InvalidRange(
                    "Missing HEVC reference after a discontinuity".into(),
                ));
            }
        }
        Ok(Self {
            frame,
            units: &session.sub_units,
            source: &session.source,
            projected: crate::ingest::projected_units(session, frame).transpose()?,
        })
    }

    pub fn ordered(&self) -> impl Iterator<Item = Result<IndexedNal<'_>, MissingNal>> {
        ordered_nals(
            self.frame,
            None,
            self.units,
            self.source,
            self.projected.as_deref(),
        )
    }
}

fn hevc_frame(
    session: &crate::AnalysisSession,
    id: FrameId,
) -> crate::AnalyzerResult<&crate::MediaFrame> {
    session
        .frame(id)
        .filter(|f| f.codec == codecs::HEVC)
        .ok_or_else(|| crate::AnalyzerError::InvalidRange("Missing HEVC access unit".into()))
}

/// Unit inspection remains available independently of the replay epoch.
pub fn hevc_unit_backing(
    session: &crate::AnalysisSession,
    frame_id: FrameId,
    unit_id: SubUnitId,
) -> crate::AnalyzerResult<crate::ByteBacking> {
    let frame = hevc_frame(session, frame_id)?;
    let unit = session
        .sub_unit(unit_id)
        .filter(|u| u.frame_id == frame_id)
        .ok_or_else(|| crate::AnalyzerError::InvalidRange("Missing HEVC segment".into()))?;
    if let Some(units) = crate::ingest::projected_units(session, frame).transpose()? {
        return units
            .into_iter()
            .find(|p| p.unit == Some(unit_id))
            .map(|p| p.backing)
            .ok_or_else(|| {
                crate::AnalyzerError::InvalidRange("Missing projected HEVC segment".into())
            });
    }
    Ok(crate::ByteBacking::StreamSlice {
        outer_range: unit.byte_range.clone(),
        layer_range: unit.byte_range.clone(),
    })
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
            let unit = session.sub_unit(id)?;
            matches!(
                unit.kind,
                SubUnitKind::Tagged {
                    schema: u::H264_NALU,
                    ..
                }
            )
            .then(|| {
                (
                    Some(id),
                    session.unit_parameters(unit),
                    session.source.slice_bytes(unit.byte_range.clone()),
                )
            })
        });
    let assembled = projection.into_iter().flatten().map(move |unit| {
        (
            unit.unit,
            session.video_parameters(Some(frame.id), unit.before),
            unit.backing.bytes(session),
        )
    });
    Ok(indexed
        .chain(assembled)
        .map(move |(unit, parameters, bytes)| {
            Ok(AvcUnit {
                frame_id: frame.id,
                unit,
                bytes: bytes?,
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
            } else if sample.hevc.is_random_access(false) {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            };
            let mut result = Outcome::new(kind, sample.damaged);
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
