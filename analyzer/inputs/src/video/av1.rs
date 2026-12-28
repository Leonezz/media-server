//! Sequence OBUs can be declared out of band or carried by a sample.
//! Keep their original coordinates in both cases.
use super::*;
use crate::{
    AnalysisSession, codecs,
    ingest::{
        av1::Av1Index,
        presentation::{Av1, Producers},
    },
    targets as t, units as u,
};
use analyzer_core::{Key, model::PreviewLimit};
use codec_av1::{
    av1c::Av1CodecConfigurationRecord,
    frame::{Av1FrameContext, Av1FrameHeaderPrefix},
    obu::{Av1Obu, Av1ObuStream, Av1ObuType},
    seq::Av1SequenceHeader,
};
use wire_codec::{WireDecode, WireInspect, WireInspectWith};

pub(super) const AV1: Binding = Binding {
    codec: codecs::AV1,
    common: Some(VideoCodecCommon::AV1),
    install: |into, id, options| into.register_video(id, Producers::<Av1>::new(options.av1)),
    create: create::<Av1Index>,
    limit: Some(|config| {
        let VideoConfig::Av1(av1) = config else {
            return None;
        };
        sampling_limit(&av1.av1c)
    }),
    configuration: Some(Syntax {
        embeds_units: true,
        ..Syntax::new(
            t::AV1_CONFIG,
            "av1C",
            RecordRole::Configuration,
            |raw, _| trace(Av1CodecConfigurationRecord::inspect_checked(raw)),
        )
    }),
    syntax: &[
        Syntax {
            embeds_units: true,
            ..Syntax::new(t::AV1_OBU, "OBU", RecordRole::Video, |raw, _| {
                trace(Av1Obu::inspect_bytes(raw))
            })
        },
        Syntax::new(
            t::AV1_SEQUENCE_HEADER,
            "AV1-SEQ",
            RecordRole::Configuration,
            |raw, _| trace(Av1SequenceHeader::inspect_bytes(raw)),
        ),
    ],
    unit: |kind| match kind {
        SubUnitKind::Tagged {
            schema: u::AV1_OBU, ..
        } => Some(UnitProfile {
            badge: "AV1",
            role: UnitRole::Obu,
        }),
        u::AV1_SEQUENCE_HEADER => Some(UnitProfile {
            badge: "SEQ",
            role: UnitRole::Configuration,
        }),
        u::AV1_DECODER_CONFIG => Some(UnitProfile {
            badge: "av1C",
            role: UnitRole::Configuration,
        }),
        _ => None,
    },
    roots: &[
        "sample_data",
        "av1_codec_configuration_record",
        "av1_obu",
        "obu",
        "av1_obu_stream",
    ],
    sample: |raw, _, _| trace(Av1ObuStream::inspect_bytes(raw)),
    contextual,
    mount: Some(mount_frame_headers),
};

fn sampling_limit(config: &Av1CodecConfigurationRecord) -> Option<TrackCapabilityReason> {
    (!config.has_valid_sampling()).then(|| {
        TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
            Key::literal("unsupported_av1_format"),
            "Unsupported AV1 profile, bit depth or chroma sampling",
        ))
    })
}

impl AccessUnits for Av1Index {
    fn negotiated(&mut self, config: &VideoConfig) {
        if let VideoConfig::Av1(av1) = config
            && let Some(sequence) = av1.sequence_header.as_ref()
        {
            self.install(sequence);
        }
    }
    fn read(&mut self, mut packet: Packet<'_>) -> Outcome {
        if packet.kind == FrameKind::Config {
            packet.append(u::AV1_DECODER_CONFIG, t::AV1_CONFIG, "av1C");
            let start = packet.start;
            let len = packet.bytes.len();
            let Ok(record) = Av1CodecConfigurationRecord::decode_exact(packet.bytes) else {
                return Outcome::new(packet.kind, true);
            };
            let offset = start + len - record.config_obus.len();
            let parsed = self.collect_payload(
                record.config_obus.clone(),
                offset,
                packet.id,
                packet.units,
                packet.children,
            );
            let mut result = Outcome::new(
                packet.kind,
                parsed.is_err() || record.parse_sequence_header().is_err(),
            );
            result.preview_limit = sampling_limit(&record);
            return result;
        }
        let parsed = self.collect_payload(
            packet.bytes,
            packet.start,
            packet.id,
            packet.units,
            packet.children,
        );
        let damaged = parsed.is_err();
        Outcome::new(parsed.unwrap_or(FrameKind::VideoDelta), damaged)
    }
    fn invalidate(&mut self) {
        Av1Index::invalidate(self);
    }
}

fn contextual(_: &SyntaxNode, node: &SyntaxNode, _: &[u8]) -> Option<SubUnitKind> {
    let f = &Av1Obu::F;
    let kind = if node.desc == f.frame_payload.descriptor() {
        Av1ObuType::Frame
    } else if node.desc == f.header_payload.descriptor() {
        Av1ObuType::FrameHeader
    } else if node.desc == f.redundant_payload.descriptor() {
        Av1ObuType::RedundantFrameHeader
    } else if node.desc == f.tile_payload.descriptor() {
        Av1ObuType::TileGroup
    } else {
        return None;
    };
    Some(crate::SubUnitKind::Tagged {
        schema: crate::units::AV1_OBU,
        code: kind.as_u8(),
    })
}
/// Only the sequence active at the selected unit can establish its
/// conditional header fields. A later sequence must not change this view.
fn mount_frame_headers(
    session: &AnalysisSession,
    frame: &crate::MediaFrame,
    base: usize,
    raw: &Bytes,
    tree: &mut SyntaxTree,
) -> Option<String> {
    let payloads: std::collections::HashMap<_, _> = tree
        .nodes
        .iter()
        .filter(|n| n.name() == "payload")
        .map(|n| (n.span.byte_range(), n.id))
        .collect();
    let mut error = None;
    for &id in &frame.sub_units {
        let Some(unit) = session.sub_unit(id) else {
            continue;
        };
        if !matches!(
            unit.kind,
            crate::SubUnitKind::Tagged {
                schema: crate::units::AV1_OBU,
                code: 3 | 6
            }
        ) || unit.byte_range.start < base
            || unit.byte_range.end - base > raw.len()
        {
            continue;
        }
        let Some(seq) = session
            .presentation()
            .action_for_unit(id)
            .and_then(|a| a.configuration)
            .and_then(|c| crate::ingest::av1::sequence(session, c))
        else {
            continue;
        };
        let end = unit.byte_range.end - base;
        let Ok(obu) = Av1Obu::decode_exact(raw.slice(unit.byte_range.start - base..end)) else {
            // The outer OBU inspector owns a framing failure.
            continue;
        };
        if !matches!(
            obu.header.obu_type,
            Av1ObuType::Frame | Av1ObuType::FrameHeader
        ) {
            continue;
        }
        let start = end - obu.payload.len();
        let Some(&parent) = payloads.get(&(start..end)) else {
            continue;
        };
        let (report, _) = Av1FrameHeaderPrefix::inspect_prefix_with(
            obu.payload,
            Av1FrameContext {
                sequence: seq,
                obu_type: obu.header.obu_type,
                extension: obu.header.extension,
            },
        );
        if let Err(e) = report.parsed {
            error.get_or_insert_with(|| e.to_string());
        }
        // Keep the same field paths before and after the full contextual
        // read. The standalone prefix root is outside the OBU grammar.
        let roots: Vec<_> = report
            .tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(wire_codec::NodeId(0)))
            .map(|n| n.id)
            .collect();
        if let Err(e) = tree.try_graft(
            parent,
            wire_codec::Graft::Selected {
                tree: &report.tree,
                roots: &roots,
                byte_shift: start as u32,
            },
        ) {
            error.get_or_insert_with(|| e.to_string());
        }
    }
    error
}
