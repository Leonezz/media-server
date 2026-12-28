//! One independently decodable record is a presentation frame, including
//! when the two stored pictures represent complementary fields.
use codec_prores::{Framing as ProResFraming, ProResFrame};
use wire_codec::{WireDecodeWith, WireInspectWith};

use super::*;
use crate::{
    codecs,
    ingest::presentation::{IntraVideo, Producers},
    targets as t, units as u,
};

pub(super) const PRORES: Binding = Binding {
    codec: codecs::PRORES,
    common: None,
    install: install::<Producers<IntraVideo>>,
    create: create::<Reader>,
    limit: Some(|_| None),
    configuration: None,
    syntax: &[
        Syntax::new(t::PRORES_FRAME, "ProRes", RecordRole::Video, |raw, _| {
            inspect(raw, ProResFraming::Frame)
        }),
        Syntax::new(t::PRORES_BODY, "ProRes", RecordRole::Video, |raw, _| {
            inspect(raw, ProResFraming::Body)
        }),
    ],
    unit: |kind| {
        (kind == u::PRORES_FRAME).then_some(UnitProfile {
            badge: "ProRes",
            role: UnitRole::Video,
        })
    },
    roots: &["sample_data", "prores_frame"],
    sample: |raw, framing, _| inspect(raw, shape(framing)),
    contextual: |root, node, _| {
        (root.desc == ProResFrame::SCHEMA.root.descriptor()
            && node.desc == ProResFrame::F.body.descriptor())
        .then_some(u::PRORES_FRAME)
    },
    mount: None,
};

fn inspect(bytes: Bytes, framing: ProResFraming) -> Trace {
    trace(ProResFrame::inspect_bytes_with(bytes, framing))
}

/// File bindings choose the physical representation at indexing time.
pub fn prores_framing(unit: &crate::SubUnit) -> Option<ProResFraming> {
    if unit.kind != u::PRORES_FRAME {
        return None;
    }
    match unit.inspect_target {
        t::PRORES_FRAME => Some(ProResFraming::Frame),
        t::PRORES_BODY => Some(ProResFraming::Body),
        _ => None,
    }
}

/// Read the bounded header using the representation chosen by the file reader.
/// A sample split into multiple units cannot be submitted as one picture.
pub fn indexed_prores_header(
    session: &crate::AnalysisSession,
    id: FrameId,
) -> Option<(ProResFraming, codec_prores::FrameHeader)> {
    let frame = session.frame(id)?;
    let units = session.sub_units_of(id);
    let [unit] = units.as_slice() else {
        return None;
    };
    if frame.codec != codecs::PRORES || unit.byte_range != frame.payload_range {
        return None;
    }
    let framing = prores_framing(unit)?;
    let raw = session.source.slice_bytes(unit.byte_range.clone()).ok()?;
    let header = ProResFrame::header_from_record(&raw, framing).ok()?;
    Some((framing, header))
}

fn shape(framing: Framing) -> ProResFraming {
    match framing {
        Framing::Unit => ProResFraming::Body,
        Framing::Sample(_) => ProResFraming::Frame,
    }
}

#[derive(Debug, Default)]
struct Reader;

impl AccessUnits for Reader {
    fn read(&mut self, mut packet: Packet<'_>) -> Outcome {
        let framing = shape(packet.framing);
        let target = match framing {
            ProResFraming::Frame => t::PRORES_FRAME,
            ProResFraming::Body => t::PRORES_BODY,
        };
        packet.append(u::PRORES_FRAME, target, "ProRes");
        match ProResFrame::decode_with_exact(packet.bytes, framing) {
            Ok(frame) => Outcome {
                dimensions: Some((
                    frame.header.horizontal_size.into(),
                    frame.header.vertical_size.into(),
                )),
                ..Outcome::new(FrameKind::VideoKey, false)
            },
            Err(_) => Outcome::new(FrameKind::VideoDelta, true),
        }
    }
}
