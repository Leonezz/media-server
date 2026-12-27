//! Physical header inspection. The elementary readers project only completed
//! codec assemblies into the presentation index.
//! Raw and enveloped AV2 share the same length-delimited OBU grammar.
mod av2;
use super::*;
use crate::{
    codecs,
    ingest::presentation::{Algorithm, Producers, RecordProducer},
    targets as t, units as u,
};
use analyzer_core::{AnalyzerResult, Key, RecordContext, ViewDescriptor, ViewKind};
use av2::trace_av2_indexed;
pub(crate) use av2::trace_av2_ivf;
use codec_av2::obu::{Av2Obu, Av2ObuStream};
use codec_vvc::{VvcNalUnit, VvcSyntax};
mod vvc;
pub(crate) use vvc::trace_vvc_annex_b;
use wire_codec::WireDecode;

const PICTURES: ViewDescriptor = ViewDescriptor {
    key: Key::literal("assembled-pictures"),
    title: "Picture assembly and output",
    kind: ViewKind::Presentation,
};

#[derive(Debug, Clone, Default)]
struct Assembled<const REFERENCES: bool>;

impl<const REFERENCES: bool> Algorithm for Assembled<REFERENCES> {
    const VIEWS: &'static [ViewDescriptor] = if REFERENCES {
        &[
            PICTURES,
            ViewDescriptor {
                key: Key::literal("reference-lists"),
                title: "Reference lists",
                kind: ViewKind::References,
            },
        ]
    } else {
        &[PICTURES]
    };

    fn process(_: &mut RecordProducer<'_, Self>, _: RecordContext<'_>) -> AnalyzerResult<()> {
        // AssemblyIndex projects the reader's committed groups immediately
        // after Producers has bound the sample and any container description.
        Ok(())
    }
}

pub(super) const VVC: Binding = Binding {
    codec: codecs::VVC,
    common: Some(VideoCodecCommon::VVC),
    install: install::<Producers<Assembled<true>>>,
    create: create::<Vvc>,
    limit: Some(|_| None),
    configuration: None,
    syntax: &[Syntax {
        payload: PayloadKind::EbspNal,
        indexed: Some(vvc::trace_indexed),
        embeds_units: true,
        watches: &[
            "nal_unit_type",
            "nuh_layer_id",
            "nuh_temporal_id_plus1",
            "ph_pic_parameter_set_id",
        ],
        ..Syntax::new(t::VVC_NALU, "VVC", RecordRole::Video, |raw, _| {
            vvc::trace_unresolved(raw)
        })
    }],
    unit: |kind| match kind {
        SubUnitKind::Tagged {
            schema: u::VVC_NALU,
            ..
        } => Some(UnitProfile {
            badge: "VVC",
            role: UnitRole::Nal,
        }),
        _ => None,
    },
    roots: &["vvc_nalu"],
    sample: |raw, _, _| vvc::trace_unresolved(raw),
    contextual: |_, _, _| None,
    mount: None,
};

pub(super) const AV2: Binding = Binding {
    codec: codecs::AV2,
    common: Some(VideoCodecCommon::AV2),
    install: install::<Producers<Assembled<false>>>,
    create: create::<Av2>,
    limit: Some(|_| None),
    configuration: None,
    syntax: &[Syntax {
        indexed: Some(trace_av2_indexed),
        embeds_units: true,
        watches: &[
            "num_bytes_in_obu",
            "obu_type",
            "obu_tlayer_id",
            "seq_header_id",
            "order_hint",
            "base_q_idx",
            "tg_start",
            "tg_end",
        ],
        ..Syntax::new(t::AV2_OBU, "AV2", RecordRole::Video, |raw, _| {
            av2::trace_unresolved(raw)
        })
    }],
    unit: |kind| match kind {
        SubUnitKind::Tagged {
            schema: u::AV2_OBU, ..
        } => Some(UnitProfile {
            badge: "AV2",
            role: UnitRole::Obu,
        }),
        _ => None,
    },
    roots: &["av2_obu_stream", "av2_obu", "obu"],
    sample: |raw, framing, _| match framing {
        Framing::Unit => av2::trace_unresolved(raw),
        Framing::Sample(_) => av2::trace_stream_unresolved(raw),
    },
    contextual: |_, _, _| None,
    mount: None,
};

#[derive(Debug, Default)]
struct Vvc;

impl AccessUnits for Vvc {
    fn read(&mut self, mut packet: Packet<'_>) -> Outcome {
        let nal = match VvcNalUnit::decode_exact(packet.bytes.clone()) {
            Ok(nal) => nal,
            Err(error) => {
                if !packet.bytes.is_empty() {
                    packet.append(
                        SubUnitKind::RawPayload,
                        t::VVC_NALU,
                        &format!("Invalid VVC NAL: {error}"),
                    );
                }
                return Outcome::new(FrameKind::Unit, true);
            }
        };
        let header = nal.header();
        let ty = header.nal_unit_type;
        let mut label = format!(
            "{} L{} T{}",
            ty.label(),
            header.nuh_layer_id.get(),
            header.temporal_id()
        );
        if let Some(id) = nal.parameter_set_id() {
            label.push_str(&format!(" id={id}"));
        }
        if let Some(ph) = nal.picture_header() {
            label.push_str(&format!(" PPS={}", ph.ph_pic_parameter_set_id));
        }
        let result = Outcome::new(FrameKind::Unit, false);
        match nal.syntax() {
            VvcSyntax::Sps(sps) => label.push_str(&format!(
                " max {}×{}",
                sps.sps_pic_width_max_in_luma_samples, sps.sps_pic_height_max_in_luma_samples
            )),
            VvcSyntax::Pps(pps) => {
                let width = pps.pps_pic_width_in_luma_samples;
                let height = pps.pps_pic_height_in_luma_samples;
                label.push_str(&format!(
                    " SPS={} {width}×{height}",
                    pps.pps_seq_parameter_set_id
                ));
            }
            _ => {}
        }
        packet.append(
            SubUnitKind::Tagged {
                schema: u::VVC_NALU,
                code: ty.code(),
            },
            t::VVC_NALU,
            &label,
        );
        result
    }
}

#[derive(Debug, Default)]
struct Av2;

/// A complete length delimits even an invalid OBU. Without a usable length,
/// retain the remainder of this record and never search inside its payload.
pub(crate) fn av2_unit_len(bytes: &[u8]) -> usize {
    Av2Obu::recovery_len(bytes).unwrap_or(bytes.len())
}

impl AccessUnits for Av2 {
    fn read(&mut self, mut packet: Packet<'_>) -> Outcome {
        let mut result = Outcome::new(FrameKind::Unit, packet.bytes.is_empty());
        let mut count = 0;
        while !packet.bytes.is_empty() {
            if count == Av2ObuStream::MAX_OBUS {
                packet.append(
                    u::UNINSPECTED_TAIL,
                    InspectTarget::RawBytes,
                    "AV2 OBU inspection limit reached",
                );
                break;
            }
            count += 1;
            let (obu, rest) = match Av2Obu::decode_prefix(packet.bytes.clone()) {
                Ok(parsed) => parsed,
                Err(error) => {
                    let len = av2_unit_len(&packet.bytes);
                    let rest = packet.bytes.split_off(len);
                    packet.append(
                        SubUnitKind::RawPayload,
                        t::AV2_OBU,
                        &format!("Invalid AV2 OBU: {error}"),
                    );
                    packet.start += len;
                    packet.bytes = rest;
                    result.damaged = true;
                    continue;
                }
            };
            let header = obu.header();
            let mut label = format!(
                "{} T{} M{} X{}",
                header.obu_type.name(),
                header.tlayer_id(),
                header.mlayer_id(),
                header.xlayer_id()
            );
            if let Some(seq) = obu.sequence_header() {
                let width = seq.max_frame_width();
                let height = seq.max_frame_height();
                label.push_str(&format!(
                    " id={} max {width}×{height} {}-bit",
                    seq.seq_header_id,
                    seq.bit_depth()
                ));
            } else if obu.starts_frame() {
                label.push_str(" frame start");
            }
            let len = obu.encoded_len();
            packet.bytes.truncate(len);
            packet.append(
                SubUnitKind::Tagged {
                    schema: u::AV2_OBU,
                    code: header.obu_type.as_u8(),
                },
                t::AV2_OBU,
                &label,
            );
            packet.start += len;
            packet.bytes = rest;
        }
        result
    }
}
